//! # Checkpoint: append-only checkpoint storage
//!
//! **Availability:** `CheckpointStore`, `CheckpointRow`, and `RowKind` since `0.12.0`
//! (`RowKind::Suspended` and `RowKind::ResumeInput` since `0.17.0`) · **wasm-supported**
//!
//! This module defines the [`CheckpointStore`] trait: a pluggable, append-only
//! log of FSM transitions that lets a workflow be resumed after a crash. Each
//! transition is recorded as one [`CheckpointRow`] — a monotonically increasing
//! sequence number, the state that was entered, the task that produced it, an
//! optional output blob for compensatable tasks, and a [`RowKind`] discriminant
//! that identifies why the row was written.
//!
//! ## Design
//!
//! - **Append-only.** A run is a sequence of rows; the store never mutates a row
//!   in place. Reconstructing a run is "load every row for this workflow id, in
//!   sequence order".
//! - **Pluggable.** Implement [`CheckpointStore`] over any backend (an embedded
//!   KV store, a database, an HTTP service). The trait has three required methods:
//!   [`append`](CheckpointStore::append), [`load_run`](CheckpointStore::load_run),
//!   [`clear`](CheckpointStore::clear), plus two optional methods with default
//!   unsupported errors: [`list_runs`](CheckpointStore::list_runs) and
//!   [`prune_older_than`](CheckpointStore::prune_older_than). With the `testing` feature,
//!   `cano::testing::assert_checkpoint_store_contract` checks an implementation against
//!   the contract below.
//! - **Built-in backends** are the stores in [`crate::store`], each behind its own feature:
//!   `RedbStore` (`store-redb`, on by default), `PostgresStore` (`store-postgres`) and
//!   `NatsStore` (`store-nats`).
//! - **Versioned.** Each [`CheckpointRow`] carries a user-stamped
//!   [`workflow_version`](CheckpointRow::workflow_version) tag (default `0`); set it via
//!   [`Workflow::with_workflow_version`](crate::workflow::Workflow::with_workflow_version)
//!   and [`resume_from`](crate::workflow::Workflow::resume_from) will reject any row
//!   whose stored version disagrees. Rows written by builds that predate this field
//!   decode as `workflow_version = 0`, so existing checkpoint databases keep replaying
//!   under a workflow that hasn't opted in to a non-zero version.
//!
//! ## Example
//!
//! ```rust
//! use cano::checkpoint::{CheckpointRow, CheckpointStore};
//! use cano::CanoError;
//! use std::collections::HashMap;
//! use std::sync::Mutex;
//!
//! /// A trivial in-memory store, useful for tests.
//! #[derive(Default)]
//! struct MapStore(Mutex<HashMap<String, Vec<CheckpointRow>>>);
//!
//! // `#[cano::checkpoint_store]` on an inherent `impl` builds the
//! // `impl CheckpointStore for MapStore` header for you. (Or write that header
//! // yourself: `#[cano::checkpoint_store] impl CheckpointStore for MapStore { … }`.)
//! #[cano::checkpoint_store]
//! impl MapStore {
//!     async fn append(&self, workflow_id: &str, row: CheckpointRow) -> Result<(), CanoError> {
//!         let mut runs = self.0.lock().unwrap();
//!         let rows = runs.entry(workflow_id.to_string()).or_default();
//!         if rows.iter().any(|r| r.sequence == row.sequence) {
//!             return Err(CanoError::checkpoint_store(format!(
//!                 "checkpoint conflict: {workflow_id:?} already has sequence {}", row.sequence
//!             )));
//!         }
//!         rows.push(row);
//!         Ok(())
//!     }
//!     async fn load_run(&self, workflow_id: &str) -> Result<Vec<CheckpointRow>, CanoError> {
//!         let mut rows = self.0.lock().unwrap().get(workflow_id).cloned().unwrap_or_default();
//!         rows.sort_by_key(|r| r.sequence); // contract: ascending by `sequence`
//!         Ok(rows)
//!     }
//!     async fn clear(&self, workflow_id: &str) -> Result<(), CanoError> {
//!         self.0.lock().unwrap().remove(workflow_id);
//!         Ok(())
//!     }
//! }
//!
//! # #[tokio::main]
//! # async fn main() -> Result<(), CanoError> {
//! let checkpoint_store = MapStore::default();
//! checkpoint_store.append("run-1", CheckpointRow::new(0, "Start", "fetch")).await?;
//! checkpoint_store.append("run-1", CheckpointRow::new(1, "Done", "process")).await?;
//! assert_eq!(checkpoint_store.load_run("run-1").await?.len(), 2);
//! # Ok(())
//! # }
//! ```

use std::collections::BTreeMap;

use crate::error::CanoError;
use cano_macros::checkpoint_store;

/// Why a [`CheckpointRow`] was written — distinguishes ordinary state-entry rows
/// from saga compensation-completion rows, `SteppedTask` cursor rows and
/// `SuspendTask` park / input rows so `resume_from` can route each correctly.
///
/// Variants are stored by index: new variants go at the end.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum RowKind {
    /// An ordinary "the FSM entered this state" row (the common case).
    #[default]
    StateEntry,
    /// A saga compensatable task's completion row, carrying its serialized output in `output_blob`.
    CompensationCompletion,
    /// A `SteppedTask` iteration row, carrying the serialized cursor in `output_blob`.
    StepCursor,
    /// A `SuspendTask` finished `suspend` and the run is parked at this state;
    /// `output_blob` is `None`.
    Suspended,
    /// The input delivered by [`Workflow::resume_with`](crate::workflow::Workflow::resume_with),
    /// `serde_json` bytes in `output_blob`.
    ResumeInput,
    /// A JSON snapshot of a [`DurableBlackboard`](crate::DurableBlackboard),
    /// written after state mutations and restored on resume.
    StateSnapshot,
    /// An absolute Unix epoch millisecond deadline persisted for a `TimerTask`
    /// so a resumed run sleeps only the remaining time instead of restarting `wait()`.
    TimerDeadline,
    /// Marks the start of durable saga rollback for a run. `output_blob` carries
    /// the original failure message (UTF-8 bytes).
    CompensationStarted,
    /// Marks one compensation stack entry as successfully undone during durable rollback.
    /// `output_blob` optionally carries the 8-byte little-endian sequence of the matching
    /// [`RowKind::CompensationCompletion`] row.
    Compensated,
    /// Marks a parked [`SuspendTask`](crate::SuspendTask) run whose deadline expired as
    /// claimed for [`SuspendTask::on_timeout`](crate::SuspendTask::on_timeout). Prevents
    /// concurrent sweepers from double-firing `on_timeout` and lets `resume_from` re-run
    /// `on_timeout` after a crash.
    SuspendExpired,
    /// Fencing row written by `resume_from` before re-entering an already-entered state.
    /// Preserves step cursors / timer deadlines and does not count against `max_transitions`.
    ResumeEntry,
    /// Fencing row written by `resume_from` before draining a `Compensating` rollback.
    CompensationClaim,
}

/// One recorded FSM transition.
///
/// Rows are append-only and ordered within a run by [`sequence`](Self::sequence).
/// `output_blob` carries opaque bytes whose purpose is discriminated by [`kind`](Self::kind):
/// `None` for plain state-entry rows, `Some` for saga completion rows
/// ([`RowKind::CompensationCompletion`]) and `SteppedTask` cursor rows ([`RowKind::StepCursor`]).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CheckpointRow {
    /// Monotonically increasing position of this transition within its run.
    pub sequence: u64,
    /// The state that was entered at this transition.
    pub state: String,
    /// Identifier of the task that produced this transition (see `Task::name`).
    pub task_id: String,
    /// Optional opaque bytes payload; see [`kind`](Self::kind) for semantics.
    pub output_blob: Option<Vec<u8>>,
    /// Why this row was written; drives how [`resume_from`](crate::workflow::Workflow::resume_from)
    /// routes the row during replay.
    pub kind: RowKind,
    /// User-declared workflow version stamped at append time. Default `0` for rows
    /// written by a workflow that did not call `Workflow::with_workflow_version`.
    pub workflow_version: u32,
    /// Unix epoch timestamp in milliseconds when the row was created.
    /// Defaults to `0` when decoding older rows that predate this field.
    #[serde(default)]
    pub created_at_ms: u64,
    /// Arbitrary string key-value metadata propagated from workflow/run configuration
    /// (for example trace IDs, tenant IDs, or correlation tags).
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
    /// Optional [`DurableBlackboard`](crate::DurableBlackboard) JSON snapshot committed
    /// atomically alongside this row so cursor/deadline/suspend/completion state and
    /// blackboard mutations never tear on crash.
    #[serde(default)]
    pub state_snapshot: Option<Vec<u8>>,
    /// Optional monotonic scheduler lease fencing token attached to this row. When set,
    /// stores reject stale appends where an existing row holds a higher token or where
    /// `sequence > 0` targets an empty (already-cleared) run.
    #[serde(default)]
    pub fencing_token: Option<u64>,
}

impl CheckpointRow {
    /// Build a plain state-entry row: `kind = `[`RowKind::StateEntry`]`, `output_blob = None`.
    pub fn new(sequence: u64, state: impl Into<String>, task_id: impl Into<String>) -> Self {
        Self {
            sequence,
            state: state.into(),
            task_id: task_id.into(),
            output_blob: None,
            kind: RowKind::StateEntry,
            workflow_version: 0,
            created_at_ms: crate::rt::unix_millis_now(),
            metadata: BTreeMap::new(),
            state_snapshot: None,
            fencing_token: None,
        }
    }

    /// Attach a saga compensation output blob and mark the row as
    /// [`RowKind::CompensationCompletion`].
    ///
    /// Used for compensatable tasks whose output must be retained for rollback so that
    /// [`resume_from`](crate::workflow::Workflow::resume_from) can rehydrate the
    /// compensation stack. Builder-style: `CheckpointRow::new(..).with_output(bytes)`.
    pub fn with_output(mut self, output_blob: Vec<u8>) -> Self {
        self.output_blob = Some(output_blob);
        self.kind = RowKind::CompensationCompletion;
        self
    }

    /// Attach a `SteppedTask` cursor blob and mark the row as [`RowKind::StepCursor`].
    ///
    /// Mark this row as a `SteppedTask` cursor checkpoint carrying the serialized cursor
    /// bytes. Builder-style: `CheckpointRow::new(..).with_cursor(bytes)`.
    pub fn with_cursor(mut self, cursor_blob: Vec<u8>) -> Self {
        self.output_blob = Some(cursor_blob);
        self.kind = RowKind::StepCursor;
        self
    }

    /// Mark this row as [`RowKind::Suspended`]: a `SuspendTask` parked the run at this
    /// state with no expiration deadline.
    pub fn suspended(mut self) -> Self {
        self.kind = RowKind::Suspended;
        self
    }

    /// Mark this row as [`RowKind::Suspended`] with an expiration deadline in Unix epoch
    /// milliseconds stored in `output_blob`.
    pub fn suspended_until(mut self, deadline_ms: u64) -> Self {
        self.kind = RowKind::Suspended;
        self.output_blob = Some(deadline_ms.to_le_bytes().to_vec());
        self
    }

    /// Mark this row as [`RowKind::TimerDeadline`] carrying an absolute Unix epoch
    /// millisecond deadline in `output_blob`.
    pub fn with_timer_deadline(mut self, deadline_ms: u64) -> Self {
        self.kind = RowKind::TimerDeadline;
        self.output_blob = Some(deadline_ms.to_le_bytes().to_vec());
        self
    }

    /// Mark this row as [`RowKind::CompensationStarted`] carrying the original error
    /// message that triggered saga rollback.
    pub fn compensation_started(mut self, original_error: impl Into<String>) -> Self {
        self.kind = RowKind::CompensationStarted;
        self.output_blob = Some(original_error.into().into_bytes());
        self
    }

    /// Mark this row as [`RowKind::Compensated`] for a successfully undone saga entry,
    /// optionally recording the sequence number of the matching
    /// [`RowKind::CompensationCompletion`] row.
    pub fn compensated(mut self, completion_sequence: Option<u64>) -> Self {
        self.kind = RowKind::Compensated;
        self.output_blob = completion_sequence.map(|seq| seq.to_le_bytes().to_vec());
        self
    }

    /// Mark this row as [`RowKind::SuspendExpired`]: an expired `SuspendTask` run has
    /// been claimed for `on_timeout` handling.
    pub fn suspend_expired(mut self) -> Self {
        self.kind = RowKind::SuspendExpired;
        self.output_blob = None;
        self
    }

    /// Mark this row as [`RowKind::ResumeEntry`]: a fencing row written when
    /// `resume_from` re-enters an already-entered state.
    pub fn resume_entry(mut self) -> Self {
        self.kind = RowKind::ResumeEntry;
        self.output_blob = None;
        self
    }

    /// Mark this row as [`RowKind::CompensationClaim`]: a fencing row written when
    /// `resume_from` claims an interrupted saga rollback.
    pub fn compensation_claim(mut self) -> Self {
        self.kind = RowKind::CompensationClaim;
        self.output_blob = None;
        self
    }

    /// Attach a [`DurableBlackboard`](crate::DurableBlackboard) JSON snapshot to be
    /// persisted atomically with this row without changing [`kind`](Self::kind).
    pub fn with_attached_snapshot(mut self, snapshot_blob: Vec<u8>) -> Self {
        self.state_snapshot = Some(snapshot_blob);
        self
    }

    /// Decode an 8-byte little-endian Unix epoch millisecond deadline from
    /// [`RowKind::TimerDeadline`] or [`RowKind::Suspended`] rows.
    #[must_use]
    pub fn deadline_ms(&self) -> Option<u64> {
        match self.kind {
            RowKind::TimerDeadline | RowKind::Suspended => self
                .output_blob
                .as_deref()
                .and_then(|b| <[u8; 8]>::try_from(b).ok())
                .map(u64::from_le_bytes),
            _ => None,
        }
    }

    /// Attach a `SuspendTask` input blob and mark the row as [`RowKind::ResumeInput`].
    /// Builder-style: `CheckpointRow::new(..).with_resume_input(bytes)`.
    pub fn with_resume_input(mut self, input_blob: Vec<u8>) -> Self {
        self.output_blob = Some(input_blob);
        self.kind = RowKind::ResumeInput;
        self
    }

    /// Attach a [`DurableBlackboard`](crate::DurableBlackboard) JSON snapshot blob
    /// and mark the row as [`RowKind::StateSnapshot`].
    pub fn with_state_snapshot(mut self, snapshot_blob: Vec<u8>) -> Self {
        self.output_blob = Some(snapshot_blob);
        self.kind = RowKind::StateSnapshot;
        self
    }

    /// Stamp this row with the workflow's user-declared version. Chained with `new`
    /// (and optionally `with_output` / `with_cursor`) at append time so each row carries
    /// the version of the workflow definition that produced it.
    pub fn with_workflow_version(mut self, version: u32) -> Self {
        self.workflow_version = version;
        self
    }

    /// Override the row's Unix epoch timestamp in milliseconds.
    pub fn with_created_at_ms(mut self, created_at_ms: u64) -> Self {
        self.created_at_ms = created_at_ms;
        self
    }

    /// Attach a metadata key-value pair to this row.
    pub fn with_metadata(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.metadata.insert(key.into(), value.into());
        self
    }

    /// Attach a monotonic lease fencing token to this row so stores reject stale
    /// zombie-worker appends.
    pub fn with_fencing_token(mut self, token: u64) -> Self {
        self.fencing_token = Some(token);
        self
    }

    /// Whether `self` matches `expected` across every durable identity field
    /// (preventing cross-run ABA collisions when a reused `workflow_id` restarts at
    /// sequence `0`).
    pub(crate) fn matches_head(&self, expected: &CheckpointRow) -> bool {
        self.sequence == expected.sequence
            && self.state == expected.state
            && self.task_id == expected.task_id
            && self.kind == expected.kind
            && self.workflow_version == expected.workflow_version
            && self.created_at_ms == expected.created_at_ms
            && self.output_blob == expected.output_blob
            && self.state_snapshot == expected.state_snapshot
            && self.fencing_token == expected.fencing_token
    }

    /// Merge all entries from `metadata` into this row's metadata map.
    pub fn with_metadata_map(mut self, metadata: BTreeMap<String, String>) -> Self {
        self.metadata.extend(metadata);
        self
    }
}

/// High-level status of a checkpointed workflow run derived from its log rows.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum RunStatus {
    /// The run has persisted rows and is unfinished (neither suspended nor completed).
    InProgress,
    /// The run is parked at a `SuspendTask` waiting for `Workflow::resume_with`.
    Suspended,
    /// A resume input has been recorded but `SuspendTask::resume` has not finished.
    ResumePending,
    /// The run reached a terminal exit state (classified by `Workflow::inspect_run` / `list_runs`).
    Completed,
    /// The run entered saga rollback and has not finished draining.
    Compensating,
}

/// Summary metadata for a single checkpointed workflow run.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RunSummary {
    /// Identifier of the workflow run.
    pub workflow_id: String,
    /// Highest recorded sequence number in the run's log.
    pub last_sequence: u64,
    /// State label of the highest-sequence row.
    pub last_state: String,
    /// Kind of the highest-sequence row.
    pub last_kind: RowKind,
    /// Workflow version stamped on the highest-sequence row.
    pub workflow_version: u32,
    /// Earliest `created_at_ms` timestamp recorded in the run's log.
    pub created_at_ms: u64,
    /// Latest `created_at_ms` timestamp recorded in the run's log.
    pub updated_at_ms: u64,
    /// Total number of rows currently stored for this run.
    pub row_count: usize,
    /// Derived status of the run.
    pub status: RunStatus,
    /// Optional expiration deadline (Unix epoch ms) when parked at a `SuspendTask`.
    pub suspend_deadline_ms: Option<u64>,
}

/// Streaming O(1)-memory accumulator for building a [`RunSummary`] without
/// retaining every [`CheckpointRow`] (or its `output_blob`/`metadata`) in memory.
#[derive(Debug, Default)]
pub(crate) struct RunSummaryBuilder {
    last_sequence: u64,
    last_state: String,
    last_kind: RowKind,
    workflow_version: u32,
    created_at_ms: u64,
    updated_at_ms: u64,
    row_count: usize,
    suspend_deadline_ms: Option<u64>,
}

impl RunSummaryBuilder {
    pub(crate) fn push(&mut self, row: &CheckpointRow) {
        if self.row_count == 0 || row.sequence >= self.last_sequence {
            self.last_sequence = row.sequence;
            self.last_state.clone_from(&row.state);
            self.last_kind = row.kind;
            self.workflow_version = row.workflow_version;
            self.suspend_deadline_ms = if row.kind == RowKind::Suspended {
                row.deadline_ms()
            } else {
                None
            };
        }
        if self.row_count == 0 {
            self.created_at_ms = row.created_at_ms;
            self.updated_at_ms = row.created_at_ms;
        } else {
            if row.created_at_ms > 0
                && (self.created_at_ms == 0 || row.created_at_ms < self.created_at_ms)
            {
                self.created_at_ms = row.created_at_ms;
            }
            if row.created_at_ms > self.updated_at_ms {
                self.updated_at_ms = row.created_at_ms;
            }
        }
        self.row_count += 1;
    }

    pub(crate) fn finish(self, workflow_id: impl Into<String>) -> Option<RunSummary> {
        if self.row_count == 0 {
            return None;
        }
        let status = match self.last_kind {
            RowKind::Suspended => RunStatus::Suspended,
            RowKind::ResumeInput | RowKind::SuspendExpired => RunStatus::ResumePending,
            RowKind::CompensationStarted | RowKind::Compensated | RowKind::CompensationClaim => {
                RunStatus::Compensating
            }
            _ => RunStatus::InProgress,
        };
        Some(RunSummary {
            workflow_id: workflow_id.into(),
            last_sequence: self.last_sequence,
            last_state: self.last_state,
            last_kind: self.last_kind,
            workflow_version: self.workflow_version,
            created_at_ms: self.created_at_ms,
            updated_at_ms: self.updated_at_ms,
            row_count: self.row_count,
            status,
            suspend_deadline_ms: self.suspend_deadline_ms,
        })
    }
}

impl RunSummary {
    /// Compute a [`RunSummary`] from a run's rows. Returns `None` if `rows` is empty.
    #[must_use]
    pub fn from_rows(workflow_id: impl Into<String>, rows: &[CheckpointRow]) -> Option<Self> {
        if rows.is_empty() {
            return None;
        }
        let mut builder = RunSummaryBuilder::default();
        for row in rows {
            builder.push(row);
        }
        builder.finish(workflow_id)
    }
}

/// Filter criteria passed to [`CheckpointStore::list_runs`] and
/// [`Workflow::list_runs`](crate::workflow::Workflow::list_runs).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunFilter {
    /// Match only runs with this status.
    pub status: Option<RunStatus>,
    /// Match only runs whose `workflow_id` starts with this prefix.
    pub prefix: Option<String>,
    /// Match only runs whose `updated_at_ms` is strictly less than this cutoff.
    pub older_than_ms: Option<u64>,
    /// Maximum number of summaries to return.
    pub limit: Option<usize>,
}

impl RunFilter {
    /// Create an empty filter that matches every run.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Filter to runs with the given [`RunStatus`].
    #[must_use]
    pub fn with_status(mut self, status: RunStatus) -> Self {
        self.status = Some(status);
        self
    }

    /// Filter to runs whose `workflow_id` starts with `prefix`.
    #[must_use]
    pub fn with_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefix = Some(prefix.into());
        self
    }

    /// Filter to runs whose `updated_at_ms` is strictly less than `cutoff_ms`.
    #[must_use]
    pub fn with_older_than_ms(mut self, cutoff_ms: u64) -> Self {
        self.older_than_ms = Some(cutoff_ms);
        self
    }

    /// Cap the number of returned summaries.
    #[must_use]
    pub fn with_limit(mut self, limit: usize) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Whether `summary` satisfies `prefix`, `older_than_ms`, and `status`.
    #[must_use]
    pub fn matches(&self, summary: &RunSummary) -> bool {
        if let Some(prefix) = &self.prefix
            && !summary.workflow_id.starts_with(prefix)
        {
            return false;
        }
        if let Some(cutoff) = self.older_than_ms
            && summary.updated_at_ms >= cutoff
        {
            return false;
        }
        if let Some(status) = self.status
            && summary.status != status
        {
            return false;
        }
        true
    }
}

/// Append-only checkpoint log keyed by workflow id.
///
/// **Availability:** since `0.12.0` · **wasm-supported**
///
/// Implementations record one [`CheckpointRow`] per FSM transition and can
/// replay them in sequence order to resume a crashed run. The contract:
///
/// - [`append`](Self::append) durably persists `row` for `workflow_id`. It **must
///   reject a duplicate `(workflow_id, row.sequence)`** with an `Err` rather than
///   overwriting the existing row — the engine assigns sequences densely from `0`, so a
///   collision means two runs are sharing a `workflow_id` (a misuse: resume the existing
///   run, or [`clear`](Self::clear) it first). When `row.fencing_token` is `Some(ft)`,
///   implementations also reject any append where an existing row in the run carries a
///   higher fencing token or where `row.sequence > 0` targets an empty (cleared) run,
///   preventing paused zombie workers from corrupting cleared or restarted runs. A
///   legitimate [`resume_from`] only ever appends sequences past the last persisted one,
///   so it never collides.
/// - [`load_run`](Self::load_run) returns every row ever appended for
///   `workflow_id`, **sorted ascending by `sequence`**, or an empty `Vec` if the
///   id is unknown.
/// - [`clear`](Self::clear) removes all rows for `workflow_id` and must not
///   affect any other id. Clearing an unknown id is a no-op (`Ok`).
///
/// Backends must be `Send + Sync + 'static` so a single store can be shared
/// (typically as `Arc<dyn CheckpointStore>`) across concurrent workflows; `append`,
/// `load_run` and `clear` may be called concurrently for the same or different ids.
///
/// [`resume_from`]: crate::workflow::Workflow::resume_from
#[checkpoint_store]
pub trait CheckpointStore: Send + Sync + 'static {
    /// Durably append `row` to the log for `workflow_id`. Returns an error if a row
    /// already exists at `(workflow_id, row.sequence)` (see the trait-level contract).
    async fn append(&self, workflow_id: &str, row: CheckpointRow) -> Result<(), CanoError>;

    /// Load every row for `workflow_id`, sorted ascending by `sequence`.
    async fn load_run(&self, workflow_id: &str) -> Result<Vec<CheckpointRow>, CanoError>;

    /// Remove all rows for `workflow_id`. No-op if the id is unknown.
    async fn clear(&self, workflow_id: &str) -> Result<(), CanoError>;

    /// Conditionally clear all rows for `workflow_id` only if its highest stored
    /// `sequence` equals `expected_max_sequence`. Returns `Ok(true)` if cleared,
    /// `Ok(false)` if absent or superseded by a newer row.
    ///
    /// Built-in stores execute this atomically. Custom stores inherit a default
    /// `load_run` + `clear` fallback.
    async fn clear_if_max_sequence(
        &self,
        workflow_id: &str,
        expected_max_sequence: u64,
    ) -> Result<bool, CanoError> {
        let rows = self.load_run(workflow_id).await?;
        let max_seq = rows.iter().map(|r| r.sequence).max();
        if max_seq == Some(expected_max_sequence) {
            self.clear(workflow_id).await?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Conditionally clear all rows for `workflow_id` only if its highest stored row
    /// matches `expected_head` across sequence, state, task id, kind, workflow version,
    /// timestamp, payload, and attached snapshot. Prevents cross-run ABA wipes when a
    /// reused `workflow_id` restarts from sequence `0`.
    ///
    /// Built-in stores execute this atomically. Custom stores inherit a default
    /// `load_run` + `clear` fallback.
    async fn clear_if_head(
        &self,
        workflow_id: &str,
        expected_head: &CheckpointRow,
    ) -> Result<bool, CanoError> {
        let rows = self.load_run(workflow_id).await?;
        if rows
            .iter()
            .max_by_key(|r| r.sequence)
            .is_some_and(|head| head.matches_head(expected_head))
        {
            self.clear(workflow_id).await?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Return an authoritative Unix epoch timestamp in milliseconds for deadline
    /// computation and expiration sweeps. Defaults to the local system clock.
    async fn now_ms(&self) -> Result<u64, CanoError> {
        Ok(crate::rt::unix_millis_now())
    }

    /// List summaries of stored runs matching `filter`, ordered by `workflow_id`.
    ///
    /// Backends that do not override this method return a `CanoError::CheckpointStore`
    /// explaining that `list_runs` is unsupported.
    async fn list_runs(&self, _filter: &RunFilter) -> Result<Vec<RunSummary>, CanoError> {
        Err(CanoError::checkpoint_store(
            "list_runs is not implemented by this CheckpointStore",
        ))
    }

    /// Delete every stored run whose latest row timestamp is strictly older than
    /// `cutoff_ms` (Unix epoch milliseconds). Returns the number of pruned runs.
    ///
    /// Runs whose latest row has `created_at_ms == 0` (legacy untimestamped rows)
    /// are skipped so upgrading does not wipe older in-flight or suspended logs.
    ///
    /// Backends that do not override this method return a `CanoError::CheckpointStore`
    /// explaining that `prune_older_than` is unsupported.
    async fn prune_older_than(&self, _cutoff_ms: u64) -> Result<u64, CanoError> {
        Err(CanoError::checkpoint_store(
            "prune_older_than is not implemented by this CheckpointStore",
        ))
    }
}

#[cfg(all(test, feature = "runtime-tokio"))]
mod tests {
    use super::*;
    use crate::testing::InMemoryCheckpointStore;

    #[test]
    fn checkpoint_store_is_dyn_compatible() {
        // `CheckpointStore` must stay object-safe so a single store can be shared
        // as `Arc<dyn CheckpointStore>` across concurrent workflows.
        let _erased: std::sync::Arc<dyn CheckpointStore> =
            std::sync::Arc::new(InMemoryCheckpointStore::new());
    }

    #[test]
    fn checkpoint_row_constructors() {
        let bare = CheckpointRow::new(3, "Process", "worker");
        assert_eq!(bare.sequence, 3);
        assert_eq!(bare.state, "Process");
        assert_eq!(bare.task_id, "worker");
        assert_eq!(bare.output_blob, None);
        assert_eq!(bare.kind, RowKind::StateEntry);

        let carried = CheckpointRow::new(4, "Done", "worker").with_output(vec![1, 2, 3]);
        assert_eq!(carried.sequence, 4);
        assert_eq!(carried.output_blob.as_deref(), Some(&[1u8, 2, 3][..]));
        assert_eq!(carried.kind, RowKind::CompensationCompletion);

        let cursor = CheckpointRow::new(5, "Step", "stepper").with_cursor(vec![9, 8, 7]);
        assert_eq!(cursor.sequence, 5);
        assert_eq!(cursor.output_blob.as_deref(), Some(&[9u8, 8, 7][..]));
        assert_eq!(cursor.kind, RowKind::StepCursor);
    }

    #[tokio::test]
    async fn trait_roundtrip_append_load_clear() {
        let store = InMemoryCheckpointStore::new();

        store
            .append("run", CheckpointRow::new(0, "A", "t0"))
            .await
            .unwrap();
        store
            .append("run", CheckpointRow::new(1, "B", "t1"))
            .await
            .unwrap();
        store
            .append("run", CheckpointRow::new(2, "C", "t2").with_output(vec![9]))
            .await
            .unwrap();

        let rows = store.load_run("run").await.unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows.iter().map(|r| r.sequence).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert_eq!(rows[2].output_blob.as_deref(), Some(&[9u8][..]));

        store.clear("run").await.unwrap();
        assert!(store.load_run("run").await.unwrap().is_empty());

        // Clearing an unknown id is a no-op.
        store.clear("never-existed").await.unwrap();
    }

    #[tokio::test]
    async fn load_run_unknown_id_is_empty() {
        let store = InMemoryCheckpointStore::new();
        assert!(store.load_run("nope").await.unwrap().is_empty());
    }

    #[test]
    fn checkpoint_row_default_workflow_version_is_zero() {
        let row = CheckpointRow::new(0, "Start", "task");
        assert_eq!(row.workflow_version, 0);
    }

    #[test]
    fn checkpoint_row_with_workflow_version_sets_field() {
        let row = CheckpointRow::new(0, "Start", "task").with_workflow_version(42);
        assert_eq!(row.workflow_version, 42);
    }

    #[tokio::test]
    async fn append_rejects_duplicate_sequence() {
        let store = InMemoryCheckpointStore::new();
        store
            .append("run", CheckpointRow::new(0, "A", "t0"))
            .await
            .unwrap();
        // Same `(workflow_id, sequence)` again — must be rejected, not overwrite.
        let err = store
            .append("run", CheckpointRow::new(0, "A-again", "t0"))
            .await
            .expect_err("duplicate sequence must be rejected");
        assert_eq!(err.category(), "checkpoint_store");
        // The original row is untouched and a *different* sequence still appends fine.
        store
            .append("run", CheckpointRow::new(1, "B", "t1"))
            .await
            .unwrap();
        let rows = store.load_run("run").await.unwrap();
        assert_eq!(
            rows.iter()
                .map(|r| (r.sequence, r.state.as_str()))
                .collect::<Vec<_>>(),
            vec![(0, "A"), (1, "B")]
        );
        // Distinct ids never collide.
        store
            .append("other", CheckpointRow::new(0, "A", "t0"))
            .await
            .unwrap();
    }

    // ----- edge cases: serialization round-trip (rows persist and reload across processes) -----

    #[test]
    fn checkpoint_row_json_roundtrip_preserves_all_fields() {
        // Crash recovery persists each row and reloads it (possibly in another process); a broken
        // serde derive would silently corrupt resume. Cover every RowKind + blob/version combo.
        let rows = [
            CheckpointRow::new(0, "Start", "t0"), // StateEntry, no blob, version 0
            CheckpointRow::new(1, "Pay", "charge").with_output(vec![1, 2, 3]), // CompensationCompletion
            CheckpointRow::new(2, "Step", "stepper").with_cursor(vec![]), // StepCursor, empty blob
            CheckpointRow::new(3, "Wait", "gate").suspended(),            // Suspended, no blob
            CheckpointRow::new(4, "Wait", "gate").with_resume_input(br#"{"ok":true}"#.to_vec()),
            CheckpointRow::new(5, "Start", "t0").with_workflow_version(99), // versioned StateEntry
        ];
        for row in rows {
            let bytes = serde_json::to_vec(&row).expect("serialize");
            let back: CheckpointRow = serde_json::from_slice(&bytes).expect("deserialize");
            assert_eq!(back, row, "JSON round-trip must preserve every field");
        }
    }

    #[cfg(any(feature = "store-redb", feature = "store-nats"))]
    #[test]
    fn checkpoint_row_postcard_roundtrip_preserves_all_fields() {
        // postcard is the on-disk format `RedbStore` and `NatsStore` use; validate the row types
        // survive it directly (a binary format with stricter expectations than JSON).
        let rows = [
            CheckpointRow::new(0, "Start", "t0"),
            CheckpointRow::new(1, "Pay", "charge").with_output(vec![1, 2, 3]),
            CheckpointRow::new(2, "Step", "stepper").with_cursor(vec![9, 8]),
            CheckpointRow::new(3, "Wait", "gate").suspended(),
            CheckpointRow::new(4, "Wait", "gate").with_resume_input(vec![7, 6]),
            CheckpointRow::new(5, "Start", "t0").with_workflow_version(99),
        ];
        for row in rows {
            let bytes = postcard::to_stdvec(&row).expect("serialize");
            let back: CheckpointRow = postcard::from_bytes(&bytes).expect("deserialize");
            assert_eq!(back, row, "postcard round-trip must preserve every field");
        }
    }

    // ----- edge cases: RowKind / CheckpointRow builder semantics -----

    #[test]
    fn rowkind_default_is_state_entry() {
        assert_eq!(RowKind::default(), RowKind::StateEntry);
    }

    #[test]
    fn with_output_then_with_workflow_version_is_order_independent() {
        let a = CheckpointRow::new(0, "S", "t")
            .with_created_at_ms(1000)
            .with_output(vec![7])
            .with_workflow_version(5);
        let b = CheckpointRow::new(0, "S", "t")
            .with_created_at_ms(1000)
            .with_workflow_version(5)
            .with_output(vec![7]);
        assert_eq!(a, b);
        assert_eq!(a.kind, RowKind::CompensationCompletion);
        assert_eq!(a.workflow_version, 5);
        assert_eq!(a.output_blob.as_deref(), Some(&[7u8][..]));
    }

    #[test]
    fn last_blob_builder_wins() {
        // The blob/kind builders overwrite: whichever of with_output / with_cursor runs last sets
        // both the blob and the kind.
        let cursor_wins = CheckpointRow::new(0, "S", "t")
            .with_output(vec![1])
            .with_cursor(vec![2]);
        assert_eq!(cursor_wins.kind, RowKind::StepCursor);
        assert_eq!(cursor_wins.output_blob.as_deref(), Some(&[2u8][..]));

        let output_wins = CheckpointRow::new(0, "S", "t")
            .with_cursor(vec![1])
            .with_output(vec![2]);
        assert_eq!(output_wins.kind, RowKind::CompensationCompletion);
        assert_eq!(output_wins.output_blob.as_deref(), Some(&[2u8][..]));
    }

    #[test]
    fn with_output_empty_blob_is_some_not_none() {
        // An empty payload is still a present blob (Some(vec![])), distinct from a plain
        // state-entry row's None — and the kind flips to CompensationCompletion.
        let row = CheckpointRow::new(0, "S", "t").with_output(vec![]);
        assert_eq!(row.output_blob, Some(vec![]));
        assert_eq!(row.kind, RowKind::CompensationCompletion);
    }

    // ----- edge cases: CheckpointStore contract -----

    #[tokio::test]
    async fn load_run_returns_rows_sorted_even_when_appended_out_of_order() {
        let store = InMemoryCheckpointStore::new();
        for seq in [2u64, 0, 1] {
            store
                .append("run", CheckpointRow::new(seq, "S", "t"))
                .await
                .unwrap();
        }
        let rows = store.load_run("run").await.unwrap();
        assert_eq!(
            rows.iter().map(|r| r.sequence).collect::<Vec<_>>(),
            vec![0, 1, 2],
            "load_run must return rows sorted ascending by sequence"
        );
    }

    #[tokio::test]
    async fn clear_isolates_by_workflow_id() {
        let store = InMemoryCheckpointStore::new();
        store
            .append("a", CheckpointRow::new(0, "S", "t"))
            .await
            .unwrap();
        store
            .append("b", CheckpointRow::new(0, "S", "t"))
            .await
            .unwrap();
        store.clear("a").await.unwrap();
        assert!(store.load_run("a").await.unwrap().is_empty());
        assert_eq!(
            store.load_run("b").await.unwrap().len(),
            1,
            "clearing one id must not affect another"
        );
    }

    #[tokio::test]
    async fn shared_store_accepts_appends_from_many_tasks() {
        // A single store shared as `Arc<dyn CheckpointStore>` across tasks: every distinct sequence
        // lands, and load_run returns them sorted (the contract concurrent callers rely on).
        let store: std::sync::Arc<dyn CheckpointStore> =
            std::sync::Arc::new(InMemoryCheckpointStore::new());
        let mut handles = Vec::new();
        for seq in 0..20u64 {
            let s = std::sync::Arc::clone(&store);
            handles.push(tokio::spawn(async move {
                s.append("run", CheckpointRow::new(seq, "S", "t"))
                    .await
                    .unwrap();
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        let rows = store.load_run("run").await.unwrap();
        assert_eq!(
            rows.iter().map(|r| r.sequence).collect::<Vec<_>>(),
            (0..20).collect::<Vec<_>>()
        );
    }
}
