//! # Testing helpers — batteries-included fixtures for workflow tests
//!
//! **Availability:** since `0.15.0` (`assert_checkpoint_store_contract`, `InMemorySchedulerStore`,
//! and `assert_scheduler_store_contract` since `0.17.0`) · **wasm-supported** (scheduler store
//! fixtures are **not wasm-supported**)
//!
//! Everything in this module is gated behind the `testing` feature and is meant
//! to be pulled in wholesale from a test module:
//!
//! ```rust
//! use cano::testing::*;
//! ```
//!
//! It wraps existing public surface ([`WorkflowObserver`],
//! [`CheckpointStore`], [`Task`]) — it adds **no** new
//! traits and changes **no** existing public items, so a typical workflow test drops from a
//! pile of bespoke fixtures to a handful of lines.
//!
//! | helper | what it gives you |
//! |---|---|
//! | [`RecordingObserver`] | a [`WorkflowObserver`] that captures every lifecycle event into an inspectable [`Vec<RecordedEvent>`] (plus [`to_mermaid`](RecordingObserver::to_mermaid) / [`to_dot`](RecordingObserver::to_dot) trace export) |
//! | [`InMemoryCheckpointStore`] | a process-local [`CheckpointStore`] for resume/recovery tests, with no on-disk file needed |
//! | [`FailingCheckpointStore`] | wraps any [`CheckpointStore`] with configurable append/load/clear fault injection |
//! | [`StubTask`] | a reusable stub [`Task`] returning a fixed state, a sequence of states, or an error, with a call counter |
//! | [`FailNTimesTask`] | a [`Task`] that fails its first *N* invocations before returning the target state |
//! | [`panic_on_attempt`] | a [`PanicOnAttempt`] task factory that panics on its first *N* attempts — exercises the panic-safety path (panics fail fast, they are not retried) |
//! | [`assert_compensation_ran`] | a saga assertion that compares the recorded compensation order against an expected sequence |
//! | [`assert_checkpoint_store_contract`] | runs the [`CheckpointStore`] contract against any implementation, yours included |
//! | `InMemorySchedulerStore` (with `scheduler`) | a process-local `SchedulerStore`; share one between schedulers to test multi-instance runs |
//! | `assert_scheduler_store_contract` (with `scheduler`) | runs the `SchedulerStore` contract against any implementation |
//!
//! This module is **not** in the [`prelude`](crate::prelude) — import it explicitly with
//! `use cano::testing::*;` so production code never picks these up by accident.
//!
//! ## Example
//!
//! ```rust
//! use cano::prelude::*;
//! use cano::testing::*;
//! use std::sync::Arc;
//!
//! #[derive(Clone, Debug, PartialEq, Eq, Hash)]
//! enum S { Start, Done }
//!
//! struct OkTask;
//! #[task]
//! impl Task<S> for OkTask {
//!     async fn run(&self) -> Result<S, CanoError> {
//!         Ok(S::Done)
//!     }
//! }
//!
//! # #[tokio::main]
//! # async fn main() {
//! let observer = Arc::new(RecordingObserver::new());
//! let wf = Workflow::bare()
//!     .register(S::Start, OkTask)
//!     .add_exit_state(S::Done)
//!     .with_observer(observer.clone());
//! assert_eq!(wf.orchestrate(S::Start).await.unwrap(), S::Done);
//! observer.assert_path(&["Start", "Done"]);
//! # }
//! ```

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::time::Duration;

use crate::sync::Mutex;

use crate::checkpoint::{CheckpointRow, CheckpointStore, RunFilter, RunSummary};
use crate::error::CanoError;
use crate::observer::WorkflowObserver;
use crate::task::{Task, TaskConfig};

#[cfg(feature = "scheduler")]
mod scheduler_store;
#[cfg(feature = "scheduler")]
pub use scheduler_store::{InMemorySchedulerStore, assert_scheduler_store_contract};

/// A single event captured by [`RecordingObserver`].
///
/// Mirrors the [`WorkflowObserver`] hooks. It is
/// `#[non_exhaustive]` because the observer trait may grow more hooks — match with a
/// wildcard arm.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordedEvent {
    /// The FSM entered a state. Carries the `Debug` rendering of the state.
    StateEntered(String),
    /// A task began executing (before its retry loop).
    TaskStarted {
        /// The task's [`name`](crate::task::Task::name).
        state: String,
    },
    /// A task completed successfully.
    TaskSucceeded {
        /// The task's [`name`](crate::task::Task::name).
        state: String,
    },
    /// A task ultimately failed.
    TaskFailed {
        /// The task's [`name`](crate::task::Task::name).
        state: String,
        /// The failing error's `Display` rendering.
        error: String,
    },
    /// A retry was scheduled after a failed attempt.
    Retry {
        /// The task's [`name`](crate::task::Task::name).
        state: String,
        /// The 1-based number of the attempt that just failed.
        attempt: u32,
    },
    /// A circuit breaker rejected the call.
    CircuitOpen {
        /// The task's [`name`](crate::task::Task::name).
        state: String,
    },
    /// A checkpoint row was durably appended.
    Checkpoint {
        /// The workflow id the row was written for.
        workflow_id: String,
        /// The appended row's sequence.
        sequence: u64,
    },
    /// A run was resumed from a checkpoint log.
    Resume {
        /// The resumed workflow id.
        workflow_id: String,
        /// The sequence of the last persisted row.
        sequence: u64,
    },
    /// A run was cancelled via a [`CancellationToken`](crate::CancellationToken).
    Cancelled {
        /// The `Debug` rendering of the state cancellation was observed at.
        state: String,
    },
    /// The [`with_total_timeout`](crate::workflow::Workflow::with_total_timeout) budget
    /// was exceeded.
    WorkflowTimeout {
        /// Wall-clock time elapsed when the budget tripped.
        elapsed: Duration,
        /// The configured budget.
        limit: Duration,
    },
    /// Clearing the checkpoint log after a successful run failed.
    CheckpointClearFailed {
        /// The workflow id whose log could not be cleared.
        workflow_id: String,
        /// The store error's `Display` rendering.
        error: String,
    },
    /// A resumed run met a checkpoint row whose state label it does not know.
    UnknownResumeState {
        /// The resumed workflow id.
        workflow_id: String,
        /// The row's sequence.
        sequence: u64,
        /// The unrecognised state label.
        state: String,
    },
}

/// A [`WorkflowObserver`] that records every event it
/// receives into an inspectable list.
///
/// **Availability:** since `0.15.0` · **wasm-supported**
///
/// Wrap it in an `Arc`, attach it with
/// [`Workflow::with_observer`](crate::workflow::Workflow::with_observer), drive the
/// workflow, then assert against [`events`](Self::events) / [`states_entered`](Self::states_entered)
/// or use the [`assert_path`](Self::assert_path) / [`assert_completed_with`](Self::assert_completed_with)
/// convenience checks.
#[derive(Default, Debug)]
pub struct RecordingObserver {
    events: Mutex<Vec<RecordedEvent>>,
}

impl RecordingObserver {
    /// Create an empty `RecordingObserver`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Snapshot every recorded event, in arrival order.
    #[must_use]
    pub fn events(&self) -> Vec<RecordedEvent> {
        self.events.lock().clone()
    }

    /// The `Debug`-rendered state labels, in the order they were entered.
    #[must_use]
    pub fn states_entered(&self) -> Vec<String> {
        self.events
            .lock()
            .iter()
            .filter_map(|e| match e {
                RecordedEvent::StateEntered(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    /// Drop every recorded event. Useful to reset between phases of a test that
    /// reuses one observer.
    pub fn clear(&self) {
        self.events.lock().clear();
    }

    /// Snapshot and drop every recorded event, returning the consumed `Vec`.
    ///
    /// Cheaper than [`events`](Self::events) + [`clear`](Self::clear) because it
    /// moves the buffer out in a single allocation-free swap rather than cloning
    /// and then clearing.
    pub fn take(&self) -> Vec<RecordedEvent> {
        std::mem::take(&mut self.events.lock())
    }

    /// Assert that the last state the FSM entered is `final_state`.
    ///
    /// # Panics
    ///
    /// Panics if no states were entered, or if the last differs from `final_state`.
    pub fn assert_completed_with(&self, final_state: &str) {
        let last = self.states_entered().last().cloned();
        assert_eq!(last.as_deref(), Some(final_state));
    }

    /// Assert the full sequence of states entered equals `expected`.
    ///
    /// # Panics
    ///
    /// Panics if the recorded path differs from `expected`.
    pub fn assert_path(&self, expected: &[&str]) {
        let actual = self.states_entered();
        let actual_refs: Vec<&str> = actual.iter().map(String::as_str).collect();
        assert_eq!(actual_refs.as_slice(), expected);
    }

    /// Assert that every state in `expected` was entered at least once during the
    /// workflow run this observer recorded. Returns `Err` listing the missing
    /// states (in the order they appear in `expected`, deduplicated) when one or
    /// more were never entered; `Ok(())` when all were visited.
    ///
    /// Unlike [`assert_path`](Self::assert_path) this returns a `Result` instead of
    /// panicking, so the caller can inspect the missing labels — `?`-propagate, or
    /// `.expect(..)` / `.unwrap_err()` in a test.
    ///
    /// The comparison is string-based on the `Debug` rendering of each state,
    /// matching what [`WorkflowObserver::on_state_enter`](crate::observer::WorkflowObserver::on_state_enter)
    /// received from the engine. `TState` therefore only needs `Debug`.
    pub fn assert_all_states_entered<TState: std::fmt::Debug>(
        &self,
        expected: &[TState],
    ) -> Result<(), Vec<String>> {
        let entered: std::collections::HashSet<String> =
            self.states_entered().into_iter().collect();

        let mut missing: Vec<String> = Vec::new();
        let mut seen_in_input: std::collections::HashSet<String> = std::collections::HashSet::new();
        for state in expected {
            let label = format!("{state:?}");
            if seen_in_input.insert(label.clone()) && !entered.contains(&label) {
                missing.push(label);
            }
        }

        if missing.is_empty() {
            Ok(())
        } else {
            Err(missing)
        }
    }

    /// Assert that every state with a registered handler in `workflow` was
    /// entered at least once during the run this observer recorded. Catches dead
    /// states — handlers that exist in the registration map but are never routed
    /// to.
    ///
    /// Exit states added via [`add_exit_state`](crate::workflow::Workflow::add_exit_state)
    /// *without* a handler are not required (they are not part of
    /// [`Workflow::registered_states`](crate::workflow::Workflow::registered_states)).
    /// Returns `Err` with the missing state labels, like
    /// [`assert_all_states_entered`](Self::assert_all_states_entered).
    pub fn assert_registered_states_entered<TState>(
        &self,
        workflow: &crate::workflow::Workflow<TState>,
    ) -> Result<(), Vec<String>>
    where
        TState: Clone + std::fmt::Debug + std::hash::Hash + Eq + Send + Sync + 'static,
    {
        let registered: Vec<TState> = workflow.registered_states().cloned().collect();
        self.assert_all_states_entered(&registered)
    }

    /// Render the observed state transitions as a Mermaid flowchart (`flowchart LR`).
    pub fn to_mermaid(&self) -> String {
        let states = self.states_entered();
        let mut out = String::from("flowchart LR\n");
        if states.is_empty() {
            return out;
        }
        let esc = |s: &str| s.replace('"', "&quot;").replace(['\r', '\n'], " ");
        let mut ids: HashMap<&str, String> = HashMap::new();
        fn node_id<'a>(ids: &mut HashMap<&'a str, String>, label: &'a str) -> String {
            if let Some(existing) = ids.get(label) {
                return existing.clone();
            }
            let sanitized: String = label
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '_' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            let id = format!("s{}_{}", ids.len(), sanitized);
            ids.insert(label, id.clone());
            id
        }
        if states.len() == 1 {
            let label = states[0].as_str();
            let id = node_id(&mut ids, label);
            let escaped = esc(label);
            out.push_str(&format!("    {id}[\"{escaped}\"]\n"));
            return out;
        }
        for pair in states.windows(2) {
            let from_label = pair[0].as_str();
            let to_label = pair[1].as_str();
            let from_id = node_id(&mut ids, from_label);
            let to_id = node_id(&mut ids, to_label);
            let from_esc = esc(from_label);
            let to_esc = esc(to_label);
            out.push_str(&format!(
                "    {from_id}[\"{from_esc}\"] --> {to_id}[\"{to_esc}\"]\n"
            ));
        }
        out
    }

    /// Render the observed state transitions as a Graphviz DOT directed graph.
    pub fn to_dot(&self) -> String {
        let states = self.states_entered();
        let mut out = String::from("digraph workflow {\n");
        let esc = |s: &str| {
            s.replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\r', "\\r")
                .replace('\n', "\\n")
        };
        if states.len() == 1 {
            out.push_str(&format!("    \"{}\";\n", esc(&states[0])));
        } else {
            for pair in states.windows(2) {
                out.push_str(&format!(
                    "    \"{}\" -> \"{}\";\n",
                    esc(&pair[0]),
                    esc(&pair[1])
                ));
            }
        }
        out.push_str("}\n");
        out
    }
}

impl WorkflowObserver for RecordingObserver {
    fn on_state_enter(&self, state: &str) {
        self.events
            .lock()
            .push(RecordedEvent::StateEntered(state.into()));
    }
    fn on_task_start(&self, task_id: &str) {
        self.events.lock().push(RecordedEvent::TaskStarted {
            state: task_id.into(),
        });
    }
    fn on_task_success(&self, task_id: &str) {
        self.events.lock().push(RecordedEvent::TaskSucceeded {
            state: task_id.into(),
        });
    }
    fn on_task_failure(&self, task_id: &str, err: &CanoError) {
        self.events.lock().push(RecordedEvent::TaskFailed {
            state: task_id.into(),
            error: err.to_string(),
        });
    }
    fn on_retry(&self, task_id: &str, attempt: u32) {
        self.events.lock().push(RecordedEvent::Retry {
            state: task_id.into(),
            attempt,
        });
    }
    fn on_circuit_open(&self, task_id: &str) {
        self.events.lock().push(RecordedEvent::CircuitOpen {
            state: task_id.into(),
        });
    }
    fn on_checkpoint(&self, workflow_id: &str, sequence: u64) {
        self.events.lock().push(RecordedEvent::Checkpoint {
            workflow_id: workflow_id.into(),
            sequence,
        });
    }
    fn on_resume(&self, workflow_id: &str, sequence: u64) {
        self.events.lock().push(RecordedEvent::Resume {
            workflow_id: workflow_id.into(),
            sequence,
        });
    }
    fn on_cancelled(&self, state: &str) {
        self.events.lock().push(RecordedEvent::Cancelled {
            state: state.into(),
        });
    }
    fn on_workflow_timeout(&self, elapsed: Duration, limit: Duration) {
        self.events
            .lock()
            .push(RecordedEvent::WorkflowTimeout { elapsed, limit });
    }
    fn on_checkpoint_clear_failed(&self, workflow_id: &str, error: &CanoError) {
        self.events
            .lock()
            .push(RecordedEvent::CheckpointClearFailed {
                workflow_id: workflow_id.into(),
                error: error.to_string(),
            });
    }
    fn on_unknown_resume_state(&self, workflow_id: &str, sequence: u64, state: &str) {
        self.events.lock().push(RecordedEvent::UnknownResumeState {
            workflow_id: workflow_id.into(),
            sequence,
            state: state.into(),
        });
    }
}

/// A process-local [`CheckpointStore`] for resume /
/// recovery tests.
///
/// **Availability:** since `0.15.0` · **wasm-supported**
///
/// It needs no on-disk file — a single
/// `Arc<InMemoryCheckpointStore>` can be shared across an
/// [`orchestrate`](crate::workflow::Workflow::orchestrate) run and a later
/// [`resume_from`](crate::workflow::Workflow::resume_from) to exercise the crash-recovery
/// path entirely in memory. It honors the full trait contract: duplicate
/// `(workflow_id, sequence)` is rejected, [`load_run`](Self::load_run) returns rows sorted by
/// sequence, and [`clear`](Self::clear) is per-id. Every appended row is also kept in
/// an append-order [`history`](Self::history) that `clear` never touches, so a test can
/// inspect what a successful (log-clearing) run wrote.
#[derive(Default, Debug)]
pub struct InMemoryCheckpointStore {
    inner: Mutex<HashMap<String, Vec<CheckpointRow>>>,
    history: Mutex<Vec<(String, CheckpointRow)>>,
}

impl InMemoryCheckpointStore {
    /// Create an empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The live rows for `workflow_id`, sorted by sequence (empty after a `clear`).
    pub fn rows(&self, workflow_id: &str) -> Vec<CheckpointRow> {
        let mut rows = self
            .inner
            .lock()
            .get(workflow_id)
            .cloned()
            .unwrap_or_default();
        rows.sort_by_key(|r| r.sequence);
        rows
    }

    /// Every row ever appended, with its workflow id, in append order. Survives `clear`.
    pub fn history(&self) -> Vec<(String, CheckpointRow)> {
        self.history.lock().clone()
    }
}

#[crate::checkpoint_store]
impl CheckpointStore for InMemoryCheckpointStore {
    async fn append(&self, workflow_id: &str, row: CheckpointRow) -> Result<(), CanoError> {
        let mut runs = self.inner.lock();
        let rows = runs.entry(workflow_id.to_string()).or_default();
        if let Some(ft) = row.fencing_token
            && ((row.sequence > 0 && rows.is_empty())
                || rows
                    .iter()
                    .any(|r| r.fencing_token.is_some_and(|existing| existing > ft)))
        {
            return Err(CanoError::checkpoint_conflict(workflow_id, row.sequence));
        }
        if rows.iter().any(|r| r.sequence == row.sequence) {
            return Err(CanoError::checkpoint_conflict(workflow_id, row.sequence));
        }
        self.history
            .lock()
            .push((workflow_id.to_string(), row.clone()));
        rows.push(row);
        Ok(())
    }

    async fn load_run(&self, workflow_id: &str) -> Result<Vec<CheckpointRow>, CanoError> {
        Ok(self.rows(workflow_id))
    }

    async fn clear(&self, workflow_id: &str) -> Result<(), CanoError> {
        self.inner.lock().remove(workflow_id);
        Ok(())
    }

    async fn clear_if_max_sequence(
        &self,
        workflow_id: &str,
        expected_max_sequence: u64,
    ) -> Result<bool, CanoError> {
        let mut runs = self.inner.lock();
        let matches = runs
            .get(workflow_id)
            .and_then(|rows| rows.iter().map(|r| r.sequence).max())
            == Some(expected_max_sequence);
        if matches {
            runs.remove(workflow_id);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    async fn clear_if_head(
        &self,
        workflow_id: &str,
        expected_head: &CheckpointRow,
    ) -> Result<bool, CanoError> {
        let mut runs = self.inner.lock();
        let matches = runs
            .get(workflow_id)
            .and_then(|rows| rows.iter().max_by_key(|r| r.sequence))
            .is_some_and(|head| head.matches_head(expected_head));
        if matches {
            runs.remove(workflow_id);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    async fn list_runs(&self, filter: &RunFilter) -> Result<Vec<RunSummary>, CanoError> {
        let runs = self.inner.lock();
        let mut results: Vec<RunSummary> = runs
            .iter()
            .filter_map(|(id, rows)| {
                if let Some(prefix) = &filter.prefix
                    && !id.starts_with(prefix)
                {
                    return None;
                }
                let summary = RunSummary::from_rows(id.clone(), rows)?;
                filter.matches(&summary).then_some(summary)
            })
            .collect();
        results.sort_by(|a, b| a.workflow_id.cmp(&b.workflow_id));
        if let Some(limit) = filter.limit {
            results.truncate(limit);
        }
        Ok(results)
    }

    async fn prune_older_than(&self, cutoff_ms: u64) -> Result<u64, CanoError> {
        let mut runs = self.inner.lock();
        let doomed: Vec<String> = runs
            .iter()
            .filter_map(|(id, rows)| {
                let summary = RunSummary::from_rows(id.clone(), rows)?;
                (summary.updated_at_ms > 0 && summary.updated_at_ms < cutoff_ms)
                    .then_some(id.clone())
            })
            .collect();
        let count = doomed.len() as u64;
        for id in doomed {
            runs.remove(&id);
        }
        Ok(count)
    }
}

/// Fault-injection wrapper around any [`CheckpointStore`] (defaults to
/// [`InMemoryCheckpointStore`]).
#[derive(Debug)]
pub struct FailingCheckpointStore<S = InMemoryCheckpointStore> {
    inner: S,
    next_append_err: Mutex<Option<String>>,
    fail_after_appends: Mutex<Option<(usize, String)>>,
    next_load_err: Mutex<Option<String>>,
    next_clear_err: Mutex<Option<String>>,
}

impl Default for FailingCheckpointStore<InMemoryCheckpointStore> {
    fn default() -> Self {
        Self::new()
    }
}

impl FailingCheckpointStore<InMemoryCheckpointStore> {
    /// Create a fault-injecting store wrapping a fresh [`InMemoryCheckpointStore`].
    pub fn new() -> Self {
        Self::wrapping(InMemoryCheckpointStore::new())
    }
}

impl<S: CheckpointStore> FailingCheckpointStore<S> {
    /// Wrap an existing [`CheckpointStore`] with fault-injection controls.
    pub fn wrapping(inner: S) -> Self {
        Self {
            inner,
            next_append_err: Mutex::new(None),
            fail_after_appends: Mutex::new(None),
            next_load_err: Mutex::new(None),
            next_clear_err: Mutex::new(None),
        }
    }

    /// Borrow the wrapped inner store.
    pub fn inner(&self) -> &S {
        &self.inner
    }

    /// Fail the very next `append` call with `message`.
    pub fn fail_next_append(&self, message: impl Into<String>) {
        *self.next_append_err.lock() = Some(message.into());
    }

    /// Allow `ok_count` subsequent `append` calls, then fail all later `append` calls
    /// with `message` until cleared by another call.
    pub fn fail_after_appends(&self, ok_count: usize, message: impl Into<String>) {
        *self.fail_after_appends.lock() = Some((ok_count, message.into()));
    }

    /// Fail the very next `load_run` call with `message`.
    pub fn fail_next_load(&self, message: impl Into<String>) {
        *self.next_load_err.lock() = Some(message.into());
    }

    /// Fail the very next `clear` call with `message`.
    pub fn fail_next_clear(&self, message: impl Into<String>) {
        *self.next_clear_err.lock() = Some(message.into());
    }

    /// Clear all pending fault-injection rules.
    pub fn clear_faults(&self) {
        *self.next_append_err.lock() = None;
        *self.fail_after_appends.lock() = None;
        *self.next_load_err.lock() = None;
        *self.next_clear_err.lock() = None;
    }
}

#[crate::checkpoint_store]
impl<S: CheckpointStore> CheckpointStore for FailingCheckpointStore<S> {
    async fn append(&self, workflow_id: &str, row: CheckpointRow) -> Result<(), CanoError> {
        if let Some(msg) = self.next_append_err.lock().take() {
            return Err(CanoError::checkpoint_store(msg));
        }
        {
            let mut guard = self.fail_after_appends.lock();
            if let Some((remaining, msg)) = guard.as_mut() {
                if *remaining == 0 {
                    return Err(CanoError::checkpoint_store(msg.clone()));
                }
                *remaining -= 1;
            }
        }
        self.inner.append(workflow_id, row).await
    }

    async fn load_run(&self, workflow_id: &str) -> Result<Vec<CheckpointRow>, CanoError> {
        if let Some(msg) = self.next_load_err.lock().take() {
            return Err(CanoError::checkpoint_store(msg));
        }
        self.inner.load_run(workflow_id).await
    }

    async fn clear(&self, workflow_id: &str) -> Result<(), CanoError> {
        if let Some(msg) = self.next_clear_err.lock().take() {
            return Err(CanoError::checkpoint_store(msg));
        }
        self.inner.clear(workflow_id).await
    }

    async fn clear_if_max_sequence(
        &self,
        workflow_id: &str,
        expected_max_sequence: u64,
    ) -> Result<bool, CanoError> {
        if let Some(msg) = self.next_clear_err.lock().take() {
            return Err(CanoError::checkpoint_store(msg));
        }
        self.inner
            .clear_if_max_sequence(workflow_id, expected_max_sequence)
            .await
    }

    async fn clear_if_head(
        &self,
        workflow_id: &str,
        expected_head: &CheckpointRow,
    ) -> Result<bool, CanoError> {
        if let Some(msg) = self.next_clear_err.lock().take() {
            return Err(CanoError::checkpoint_store(msg));
        }
        self.inner.clear_if_head(workflow_id, expected_head).await
    }

    async fn list_runs(&self, filter: &RunFilter) -> Result<Vec<RunSummary>, CanoError> {
        self.inner.list_runs(filter).await
    }

    async fn prune_older_than(&self, cutoff_ms: u64) -> Result<u64, CanoError> {
        self.inner.prune_older_than(cutoff_ms).await
    }
}

enum StubMode<TState> {
    Ok(TState),
    Sequence {
        states: Vec<TState>,
        cursor: Mutex<usize>,
    },
    Err(String),
}

/// Reusable stub [`Task`] returning a fixed state, a sequence of states (repeating the
/// last element once exhausted), or a fixed error, while counting invocations.
pub struct StubTask<TState> {
    mode: Arc<StubMode<TState>>,
    calls: Arc<AtomicUsize>,
    name: Cow<'static, str>,
    config: TaskConfig,
}

impl<TState> Clone for StubTask<TState> {
    fn clone(&self) -> Self {
        Self {
            mode: Arc::clone(&self.mode),
            calls: Arc::clone(&self.calls),
            name: self.name.clone(),
            config: self.config.clone(),
        }
    }
}

impl<TState> StubTask<TState> {
    /// Return `next` on every invocation.
    pub fn ok(next: TState) -> Self {
        Self::with_mode(StubMode::Ok(next))
    }

    /// Return each state from `states` in order, repeating the final state once exhausted.
    ///
    /// # Panics
    ///
    /// Panics if `states` is empty.
    pub fn sequence(states: impl IntoIterator<Item = TState>) -> Self {
        let states: Vec<TState> = states.into_iter().collect();
        assert!(
            !states.is_empty(),
            "StubTask::sequence requires at least one state"
        );
        Self::with_mode(StubMode::Sequence {
            states,
            cursor: Mutex::new(0),
        })
    }

    /// Fail every invocation with `CanoError::task_execution(message)`.
    pub fn err(message: impl Into<String>) -> Self {
        Self::with_mode(StubMode::Err(message.into()))
    }

    fn with_mode(mode: StubMode<TState>) -> Self {
        Self {
            mode: Arc::new(mode),
            calls: Arc::new(AtomicUsize::new(0)),
            name: Cow::Borrowed("StubTask"),
            config: TaskConfig::new(),
        }
    }

    /// Override the task's reported [`Task::name`].
    pub fn with_name(mut self, name: impl Into<Cow<'static, str>>) -> Self {
        self.name = name.into();
        self
    }

    /// Override the task's [`TaskConfig`].
    pub fn with_config(mut self, config: TaskConfig) -> Self {
        self.config = config;
        self
    }

    /// Number of times `run` has been called (shared across clones).
    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[crate::task]
impl<TState> Task<TState> for StubTask<TState>
where
    TState: Clone + std::fmt::Debug + Send + Sync + 'static,
{
    fn config(&self) -> TaskConfig {
        self.config.clone()
    }

    fn name(&self) -> Cow<'static, str> {
        self.name.clone()
    }

    async fn run(&self) -> Result<TState, CanoError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match self.mode.as_ref() {
            StubMode::Ok(next) => Ok(next.clone()),
            StubMode::Sequence { states, cursor } => {
                let mut idx = cursor.lock();
                let pos = (*idx).min(states.len() - 1);
                if *idx + 1 < states.len() {
                    *idx += 1;
                }
                Ok(states[pos].clone())
            }
            StubMode::Err(msg) => Err(CanoError::task_execution(msg.clone())),
        }
    }
}

/// A [`Task`] that returns `Err` on its first `failures` invocations before returning
/// `Ok(next)`. Useful for exercising retry policies and `resume_from`.
pub struct FailNTimesTask<TState> {
    failures: u32,
    next: TState,
    error_message: String,
    attempts: Arc<AtomicU32>,
    name: Cow<'static, str>,
    config: TaskConfig,
}

impl<TState: Clone> Clone for FailNTimesTask<TState> {
    fn clone(&self) -> Self {
        Self {
            failures: self.failures,
            next: self.next.clone(),
            error_message: self.error_message.clone(),
            attempts: Arc::clone(&self.attempts),
            name: self.name.clone(),
            config: self.config.clone(),
        }
    }
}

impl<TState> FailNTimesTask<TState> {
    /// Create a task that fails `failures` times before returning `next`.
    pub fn new(failures: u32, next: TState) -> Self {
        Self {
            failures,
            next,
            error_message: "injected transient failure".to_string(),
            attempts: Arc::new(AtomicU32::new(0)),
            name: Cow::Borrowed("FailNTimesTask"),
            config: TaskConfig::new(),
        }
    }

    /// Override the error message returned on failing attempts.
    pub fn with_error_message(mut self, message: impl Into<String>) -> Self {
        self.error_message = message.into();
        self
    }

    /// Override the task's reported [`Task::name`].
    pub fn with_name(mut self, name: impl Into<Cow<'static, str>>) -> Self {
        self.name = name.into();
        self
    }

    /// Override the task's [`TaskConfig`].
    pub fn with_config(mut self, config: TaskConfig) -> Self {
        self.config = config;
        self
    }

    /// Number of attempts executed so far (shared across clones).
    pub fn attempts(&self) -> u32 {
        self.attempts.load(Ordering::SeqCst)
    }
}

#[crate::task]
impl<TState> Task<TState> for FailNTimesTask<TState>
where
    TState: Clone + std::fmt::Debug + Send + Sync + 'static,
{
    fn config(&self) -> TaskConfig {
        self.config.clone()
    }

    fn name(&self) -> Cow<'static, str> {
        self.name.clone()
    }

    async fn run(&self) -> Result<TState, CanoError> {
        let prev = self.attempts.fetch_add(1, Ordering::SeqCst);
        if prev < self.failures {
            Err(CanoError::task_execution(format!(
                "{} (attempt {})",
                self.error_message,
                prev + 1
            )))
        } else {
            Ok(self.next.clone())
        }
    }
}

/// A [`Task`] that panics on its first `n` attempts, then transitions to a
/// fixed next state. Build it with [`panic_on_attempt`].
///
/// The engine converts a panicking task into a `CanoError`
/// ([`task_execution`](crate::error::CanoError::task_execution) whose message starts with
/// `"panic: "`) rather than unwinding the workflow loop — this is the helper for exercising
/// that **panic-safety** path.
///
/// Note that the engine wraps its catch-unwind around the *whole* retry loop, so a panic
/// **fails fast — panics are never retried** (only a returned `Err` is). A
/// [`with_config`](Self::with_config) retry policy therefore has no effect on a panicking
/// attempt; with `n >= 1` the run fails on the first attempt, and the `next_state` success
/// branch is only reached when `n == 0`.
pub struct PanicOnAttempt<TState> {
    panics: u32,
    next_state: TState,
    attempts: AtomicU32,
    config: TaskConfig,
}

impl<TState> PanicOnAttempt<TState> {
    /// Override the retry configuration (default: [`TaskConfig::new`], no retries).
    ///
    /// Mostly useful to assert that panics are *not* retried — the engine fails a panicking
    /// task fast regardless of the policy set here.
    #[must_use]
    pub fn with_config(mut self, config: TaskConfig) -> Self {
        self.config = config;
        self
    }

    /// Total number of attempts seen so far (panicking attempts included).
    #[must_use]
    pub fn attempts(&self) -> u32 {
        self.attempts.load(Ordering::SeqCst)
    }
}

/// Build a [`PanicOnAttempt`] task that panics on its first `panics` attempts, then
/// transitions to `next_state`.
///
/// With `panics >= 1` the first attempt panics and the run fails with a `"panic: ..."`
/// error — panics are never retried (see [`PanicOnAttempt`]). Pass `panics == 0` for a
/// task that simply transitions on its first attempt.
///
/// ```rust
/// use cano::prelude::*;
/// use cano::testing::panic_on_attempt;
///
/// # #[derive(Clone, Debug, PartialEq, Eq, Hash)] enum S { Start, Done }
/// // Panics on the first attempt; the run fails fast with a "panic: ..." error.
/// let task = panic_on_attempt(1, S::Done);
/// # let _ = task;
/// ```
pub fn panic_on_attempt<TState>(panics: u32, next_state: TState) -> PanicOnAttempt<TState> {
    PanicOnAttempt {
        panics,
        next_state,
        attempts: AtomicU32::new(0),
        config: TaskConfig::new(),
    }
}

#[crate::task]
impl<TState> Task<TState> for PanicOnAttempt<TState>
where
    TState: Clone + std::fmt::Debug + Send + Sync + 'static,
{
    fn config(&self) -> TaskConfig {
        self.config.clone()
    }

    fn name(&self) -> Cow<'static, str> {
        "PanicOnAttempt".into()
    }

    async fn run(&self) -> Result<TState, CanoError> {
        let attempt = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
        if attempt <= self.panics {
            panic!("panic_on_attempt: forced panic on attempt {attempt}");
        }
        Ok(self.next_state.clone())
    }
}

/// Assert that a saga's recorded compensation order matches `expected`.
///
/// Collect the names (or labels) of the compensations that ran — typically by having each
/// `compensate` push its identifier into a shared `Vec` in [`Resources`](crate::Resources) —
/// and pass that slice as `actual`. Compensations drain in reverse of completion order, so
/// `expected` should list them in the order you expect them to *undo*.
///
/// # Panics
///
/// Panics with a diff-style message when the orders differ.
///
/// ```rust
/// use cano::testing::assert_compensation_ran;
///
/// let ran = vec!["charge".to_string(), "reserve".to_string()];
/// assert_compensation_ran(&ran, &["charge", "reserve"]);
/// ```
pub fn assert_compensation_ran<S: AsRef<str>>(actual: &[S], expected: &[&str]) {
    let actual_refs: Vec<&str> = actual.iter().map(AsRef::as_ref).collect();
    assert_eq!(
        actual_refs.as_slice(),
        expected,
        "compensation order mismatch:\n  expected: {expected:?}\n  actual:   {actual_refs:?}"
    );
}

/// Run the [`CheckpointStore`] contract against `store`.
///
/// **Availability:** since `0.17.0` · **wasm-supported**
///
/// Use it to test your own backend, or a built-in one against a real server. It uses only
/// workflow ids of the form `{namespace}/{case}`, clears each of them before and after use,
/// and leaves every other id alone, so it can run against a shared database. Pick a
/// `namespace` no workflow uses.
///
/// The clauses: an unknown id loads empty and clears as a no-op; every [`CheckpointRow`]
/// field and [`RowKind`](crate::checkpoint::RowKind) round-trips exactly; rows load sorted by
/// sequence whatever the append order; a duplicate `(workflow_id, sequence)` is rejected with
/// a `checkpoint_store` error and leaves the first row in place; ids that share a prefix
/// (`a`, `a.b`, `a/b`, `ab`) stay isolated, including under `clear`; a cleared id accepts
/// sequence `0` again; ids with spaces, wildcards, non-ASCII and 200+ characters work;
/// concurrent appends of distinct sequences all land; of concurrent appends of one sequence
/// exactly one wins; a 256 KiB blob round-trips.
///
/// # Panics
///
/// Panics with a message naming the violated clause, or the store error that interrupted it.
///
/// ```rust
/// use cano::testing::{InMemoryCheckpointStore, assert_checkpoint_store_contract};
///
/// # #[tokio::main]
/// # async fn main() {
/// let store = InMemoryCheckpointStore::new();
/// assert_checkpoint_store_contract(&store, "contract").await;
/// # }
/// ```
pub async fn assert_checkpoint_store_contract(store: &dyn CheckpointStore, namespace: &str) {
    let id = |case: &str| format!("{namespace}/{case}");
    let isolated = ["a", "a.b", "a=2Eb", "a_b", "axb", "a/b", "ab"].map(id);
    let awkward = [
        id(" spaced id"),
        id("wild*card>"),
        id("ünï©ode-✓"),
        id("per%cent=eq"),
        id(".dot."),
        id("'quoted'"),
        id(&"x".repeat(200)),
    ];
    let mut ids: Vec<String> = [
        "unknown",
        "roundtrip",
        "order",
        "duplicate",
        "reuse",
        "concurrent",
        "race",
        "race-identical",
        "blob",
        "load-clear",
    ]
    .into_iter()
    .map(id)
    .collect();
    ids.extend(isolated.iter().cloned());
    ids.extend(awkward.iter().cloned());
    for workflow_id in &ids {
        must("setup", "clear", store.clear(workflow_id)).await;
    }

    // 1. Unknown id.
    let unknown = id("unknown");
    let rows = must("unknown id", "load_run", store.load_run(&unknown)).await;
    assert!(
        rows.is_empty(),
        "checkpoint store contract [unknown id]: load_run returned {rows:?}"
    );
    must("unknown id", "clear", store.clear(&unknown)).await;

    // 2. Every field and kind round-trips.
    let roundtrip = id("roundtrip");
    let expected = vec![
        CheckpointRow::new(0, "Start", "fetch"),
        CheckpointRow::new(1, "Pay", "charge").with_output(vec![0, 159, 146, 150, 255]),
        CheckpointRow::new(2, "Step", "stepper").with_cursor(vec![]),
        CheckpointRow::new(3, "Wait", "approval").suspended(),
        CheckpointRow::new(4, "Wait", "approval").with_resume_input(br#"{"ok":true}"#.to_vec()),
        CheckpointRow::new(5, "Board", "t5").with_state_snapshot(br#"{"k":1}"#.to_vec()),
        CheckpointRow::new(6, "Sleep", "timer").with_timer_deadline(123_456),
        CheckpointRow::new(7, "Pay", "charge").compensation_started("boom"),
        CheckpointRow::new(8, "Pay", "charge").compensated(Some(1)),
        CheckpointRow::new(9, "Wait", "approval").suspend_expired(),
        CheckpointRow::new(10, "Reenter", "stepper")
            .resume_entry()
            .with_attached_snapshot(br#"{"v":2}"#.to_vec()),
        CheckpointRow::new(11, "Pay", "charge").compensation_claim(),
        CheckpointRow::new(12, "ZeroTs", "t12").with_created_at_ms(0),
        CheckpointRow::new(13, "Ünïcode ✓ state", "task 'quoted' \"x\"")
            .with_workflow_version(u32::MAX),
    ];
    for row in &expected {
        must(
            "round trip",
            "append",
            store.append(&roundtrip, row.clone()),
        )
        .await;
    }
    let rows = must("round trip", "load_run", store.load_run(&roundtrip)).await;
    assert_eq!(
        rows, expected,
        "checkpoint store contract [round trip]: loaded rows differ from appended rows"
    );

    // 3. Sorted by numeric sequence whatever the append order (catches lexicographic sort).
    let order = id("order");
    for sequence in [10, 0, 2, 1, 100] {
        let row = CheckpointRow::new(sequence, format!("S{sequence}"), "t");
        must("sorted load", "append", store.append(&order, row)).await;
    }
    let rows = must("sorted load", "load_run", store.load_run(&order)).await;
    assert_eq!(
        rows.iter().map(|r| r.sequence).collect::<Vec<_>>(),
        [0, 1, 2, 10, 100],
        "checkpoint store contract [sorted load]: rows must load ascending by numeric sequence"
    );

    // 4. A duplicate sequence (distinct OR byte-identical) is rejected and changes nothing.
    let duplicate = id("duplicate");
    let first = CheckpointRow::new(0, "First", "t");
    must(
        "duplicate",
        "append",
        store.append(&duplicate, first.clone()),
    )
    .await;
    for candidate in [CheckpointRow::new(0, "Second", "t"), first.clone()] {
        match store.append(&duplicate, candidate).await {
            Err(e) => assert_eq!(
                e.category(),
                "checkpoint_store",
                "checkpoint store contract [duplicate]: wrong error category: {e}"
            ),
            Ok(()) => {
                panic!(
                    "checkpoint store contract [duplicate]: a second append at sequence 0 succeeded"
                )
            }
        }
    }
    let next = CheckpointRow::new(1, "Next", "t");
    must(
        "duplicate",
        "append after a conflict",
        store.append(&duplicate, next.clone()),
    )
    .await;
    let rows = must("duplicate", "load_run", store.load_run(&duplicate)).await;
    assert_eq!(
        rows,
        [first, next],
        "checkpoint store contract [duplicate]: the rejected append changed the log"
    );

    // 5. Ids sharing a prefix are isolated, including under `clear`.
    let mut iso_rows = Vec::with_capacity(isolated.len());
    for (n, workflow_id) in isolated.iter().enumerate() {
        let row = CheckpointRow::new(0, format!("isolated-{n}"), "t");
        must(
            "isolation",
            "append",
            store.append(workflow_id, row.clone()),
        )
        .await;
        iso_rows.push(row);
    }
    must("isolation", "clear", store.clear(&isolated[0])).await;
    for (n, workflow_id) in isolated.iter().enumerate() {
        let rows = must("isolation", "load_run", store.load_run(workflow_id)).await;
        let expected: Vec<CheckpointRow> = if n == 0 {
            Vec::new()
        } else {
            vec![iso_rows[n].clone()]
        };
        assert_eq!(
            rows, expected,
            "checkpoint store contract [isolation]: wrong rows for {workflow_id:?} after clearing {:?}",
            isolated[0]
        );
    }

    // 6. A cleared id accepts sequence 0 again.
    let reuse = id("reuse");
    must(
        "reuse after clear",
        "append",
        store.append(&reuse, CheckpointRow::new(0, "Old", "t")),
    )
    .await;
    must("reuse after clear", "clear", store.clear(&reuse)).await;
    let fresh = CheckpointRow::new(0, "New", "t");
    must(
        "reuse after clear",
        "append",
        store.append(&reuse, fresh.clone()),
    )
    .await;
    let rows = must("reuse after clear", "load_run", store.load_run(&reuse)).await;
    assert_eq!(
        rows,
        [fresh],
        "checkpoint store contract [reuse after clear]: wrong rows"
    );

    // 7. Awkward ids round-trip and stay isolated.
    let mut awkward_rows = Vec::with_capacity(awkward.len());
    for (n, workflow_id) in awkward.iter().enumerate() {
        let row = CheckpointRow::new(0, format!("awkward-{n}"), "t");
        must(
            "awkward ids",
            "append",
            store.append(workflow_id, row.clone()),
        )
        .await;
        awkward_rows.push(row);
    }
    for (n, workflow_id) in awkward.iter().enumerate() {
        let rows = must("awkward ids", "load_run", store.load_run(workflow_id)).await;
        assert_eq!(
            rows,
            [awkward_rows[n].clone()],
            "checkpoint store contract [awkward ids]: wrong rows for {workflow_id:?}"
        );
    }

    // 8. Concurrent appends of distinct sequences all land.
    let concurrent = id("concurrent");
    let expected: Vec<CheckpointRow> = (0..32)
        .map(|sequence| CheckpointRow::new(sequence, format!("S{sequence}"), "t"))
        .collect();
    let results = futures_util::future::join_all(
        expected
            .iter()
            .map(|row| store.append(&concurrent, row.clone())),
    )
    .await;
    for (sequence, result) in results.into_iter().enumerate() {
        if let Err(e) = result {
            panic!(
                "checkpoint store contract [concurrent appends]: append of sequence {sequence} failed: {e}"
            );
        }
    }
    let rows = must(
        "concurrent appends",
        "load_run",
        store.load_run(&concurrent),
    )
    .await;
    assert_eq!(
        rows, expected,
        "checkpoint store contract [concurrent appends]: wrong rows"
    );

    // 9. Of concurrent appends of one sequence, exactly one wins.
    let race = id("race");
    let racers: Vec<CheckpointRow> = (0..8)
        .map(|n| CheckpointRow::new(0, format!("racer-{n}"), "t"))
        .collect();
    let results =
        futures_util::future::join_all(racers.iter().map(|row| store.append(&race, row.clone())))
            .await;
    let mut winners = Vec::new();
    for (n, result) in results.into_iter().enumerate() {
        match result {
            Ok(()) => winners.push(n),
            Err(e) => assert_eq!(
                e.category(),
                "checkpoint_store",
                "checkpoint store contract [duplicate race]: wrong error category: {e}"
            ),
        }
    }
    assert_eq!(
        winners.len(),
        1,
        "checkpoint store contract [duplicate race]: {} of 8 appends at one sequence succeeded",
        winners.len()
    );
    let rows = must("duplicate race", "load_run", store.load_run(&race)).await;
    assert_eq!(
        rows,
        [racers[winners[0]].clone()],
        "checkpoint store contract [duplicate race]: the stored row is not the winner's"
    );

    let race_identical = id("race-identical");
    let identical_row = CheckpointRow::new(0, "Identical", "t");
    let results = futures_util::future::join_all(
        (0..8).map(|_| store.append(&race_identical, identical_row.clone())),
    )
    .await;
    let mut identical_wins = 0usize;
    for result in results {
        match result {
            Ok(()) => identical_wins += 1,
            Err(e) => assert_eq!(
                e.category(),
                "checkpoint_store",
                "checkpoint store contract [identical duplicate race]: wrong error category: {e}"
            ),
        }
    }
    assert_eq!(
        identical_wins, 1,
        "checkpoint store contract [identical duplicate race]: {identical_wins} of 8 identical seq-0 appends succeeded"
    );
    let rows = must(
        "identical duplicate race",
        "load_run",
        store.load_run(&race_identical),
    )
    .await;
    assert_eq!(
        rows,
        [identical_row],
        "checkpoint store contract [identical duplicate race]: wrong stored row"
    );

    // 10. A large blob round-trips.
    let blob = id("blob");
    let big = CheckpointRow::new(0, "Big", "t")
        .with_output((0..256 * 1024).map(|i| (i % 251) as u8).collect());
    must("large blob", "append", store.append(&blob, big.clone())).await;
    let rows = must("large blob", "load_run", store.load_run(&blob)).await;
    assert!(
        rows == [big],
        "checkpoint store contract [large blob]: the 256 KiB blob did not round-trip"
    );

    // 11. Concurrent `load_run` and `clear` neither error nor corrupt state.
    let load_clear = id("load-clear");
    for seq in 0..8 {
        must(
            "concurrent load+clear",
            "append",
            store.append(&load_clear, CheckpointRow::new(seq, format!("S{seq}"), "t")),
        )
        .await;
    }
    let (loaded, cleared) =
        futures_util::future::join(store.load_run(&load_clear), store.clear(&load_clear)).await;
    if let Err(e) = loaded {
        panic!("checkpoint store contract [concurrent load+clear]: load_run failed: {e}");
    }
    if let Err(e) = cleared {
        panic!("checkpoint store contract [concurrent load+clear]: clear failed: {e}");
    }
    let after = must(
        "concurrent load+clear",
        "load_run after clear",
        store.load_run(&load_clear),
    )
    .await;
    assert!(
        after.is_empty(),
        "checkpoint store contract [concurrent load+clear]: rows remained after clear: {after:?}"
    );

    // 12. list_runs filters by prefix, status, older_than_ms, and limit.
    let list_a = id("list/a");
    let list_b = id("list/b");
    let list_c = id("other/c");
    for wf in [&list_a, &list_b, &list_c] {
        must("list_runs setup", "clear", store.clear(wf)).await;
    }
    must(
        "list_runs",
        "append list/a",
        store.append(
            &list_a,
            CheckpointRow::new(0, "Wait", "t")
                .suspended()
                .with_created_at_ms(1_000),
        ),
    )
    .await;
    must(
        "list_runs",
        "append list/b",
        store.append(
            &list_b,
            CheckpointRow::new(0, "Work", "t").with_created_at_ms(5_000),
        ),
    )
    .await;
    must(
        "list_runs",
        "append other/c",
        store.append(
            &list_c,
            CheckpointRow::new(0, "Work", "t").with_created_at_ms(1_000),
        ),
    )
    .await;
    let prefix = format!("{namespace}/list/");
    match store
        .list_runs(&RunFilter::new().with_prefix(&prefix))
        .await
    {
        Err(e) if e.message().contains("not implemented") => {
            // Optional method not overridden by this store.
        }
        Err(e) => panic!("list_runs (prefix) failed: {e}"),
        Ok(listed) => {
            assert_eq!(
                listed
                    .iter()
                    .map(|s| s.workflow_id.as_str())
                    .collect::<Vec<_>>(),
                vec![list_a.as_str(), list_b.as_str()]
            );
            let suspended = must(
                "list_runs",
                "status",
                store.list_runs(
                    &RunFilter::new()
                        .with_prefix(&prefix)
                        .with_status(crate::checkpoint::RunStatus::Suspended),
                ),
            )
            .await;
            assert_eq!(suspended.len(), 1);
            assert_eq!(suspended[0].workflow_id, list_a);
            let older = must(
                "list_runs",
                "older_than_ms",
                store.list_runs(
                    &RunFilter::new()
                        .with_prefix(&prefix)
                        .with_older_than_ms(2_000),
                ),
            )
            .await;
            assert_eq!(older.len(), 1);
            assert_eq!(older[0].workflow_id, list_a);
            let limited = must(
                "list_runs",
                "limit",
                store.list_runs(&RunFilter::new().with_prefix(&prefix).with_limit(1)),
            )
            .await;
            assert_eq!(limited.len(), 1);
            let zero_limited = must(
                "list_runs",
                "limit(0)",
                store.list_runs(&RunFilter::new().with_prefix(&prefix).with_limit(0)),
            )
            .await;
            assert!(
                zero_limited.is_empty(),
                "limit(0) must return no runs, got {}",
                zero_limited.len()
            );
        }
    }
    for wf in [&list_a, &list_b, &list_c] {
        must("list_runs cleanup", "clear", store.clear(wf)).await;
    }

    // 13. CheckpointRow metadata round-trips through append/load_run, and prune_older_than
    //     removes only runs whose latest timestamp is > 0 and strictly older than cutoff_ms.
    let meta_id = id("meta");
    let old_id = id("prune/old");
    let new_id = id("prune/new");
    let legacy_id = id("prune/legacy");
    for wf in [&meta_id, &old_id, &new_id, &legacy_id] {
        must("metadata/prune setup", "clear", store.clear(wf)).await;
    }
    let meta_row = CheckpointRow::new(0, "Meta", "t")
        .with_created_at_ms(1_000)
        .with_metadata("trace_id", "t-123")
        .with_metadata("tenant", "acme");
    must(
        "metadata",
        "append",
        store.append(&meta_id, meta_row.clone()),
    )
    .await;
    let loaded_meta = must("metadata", "load_run", store.load_run(&meta_id)).await;
    assert_eq!(loaded_meta.len(), 1);
    assert_eq!(loaded_meta[0].metadata, meta_row.metadata);

    must(
        "prune",
        "append old",
        store.append(
            &old_id,
            CheckpointRow::new(0, "Old", "t").with_created_at_ms(1_000),
        ),
    )
    .await;
    must(
        "prune",
        "append new",
        store.append(
            &new_id,
            CheckpointRow::new(0, "New", "t").with_created_at_ms(5_000),
        ),
    )
    .await;
    must(
        "prune",
        "append legacy",
        store.append(
            &legacy_id,
            CheckpointRow::new(0, "Legacy", "t").with_created_at_ms(0),
        ),
    )
    .await;
    match store.prune_older_than(2_000).await {
        Err(e) if e.message().contains("not implemented") => {
            // Optional method not overridden by this store.
        }
        Err(e) => panic!("prune_older_than failed: {e}"),
        Ok(pruned) => {
            assert!(pruned >= 1, "prune_older_than must prune old runs");
            assert!(
                must("prune", "load old", store.load_run(&old_id))
                    .await
                    .is_empty()
            );
            assert_eq!(
                must("prune", "load new", store.load_run(&new_id))
                    .await
                    .len(),
                1
            );
            assert!(
                !must("prune", "load legacy", store.load_run(&legacy_id))
                    .await
                    .is_empty(),
                "legacy created_at_ms == 0 row must not be pruned"
            );
        }
    }

    // 14. Conditional clear_if_max_sequence clears only when the highest sequence matches.
    let cond_id = id("cond-clear");
    must("cond-clear", "clear", store.clear(&cond_id)).await;
    must(
        "cond-clear",
        "append 0",
        store.append(&cond_id, CheckpointRow::new(0, "A", "t")),
    )
    .await;
    must(
        "cond-clear",
        "append 1",
        store.append(&cond_id, CheckpointRow::new(1, "B", "t")),
    )
    .await;
    assert!(
        !must(
            "cond-clear",
            "clear_if_max_sequence wrong",
            store.clear_if_max_sequence(&cond_id, 0)
        )
        .await,
        "mismatched expected_max_sequence must return false"
    );
    assert_eq!(
        must("cond-clear", "load intact", store.load_run(&cond_id))
            .await
            .len(),
        2
    );
    assert!(
        must(
            "cond-clear",
            "clear_if_max_sequence match",
            store.clear_if_max_sequence(&cond_id, 1)
        )
        .await,
        "matching expected_max_sequence must return true"
    );
    assert!(
        must("cond-clear", "load cleared", store.load_run(&cond_id))
            .await
            .is_empty()
    );

    // 15. Conditional clear_if_head prevents cross-run ABA wipes at the same sequence.
    let aba_id = id("aba-clear");
    must("aba-clear", "clear", store.clear(&aba_id)).await;
    let run1_head = CheckpointRow::new(0, "Done", "t1").with_created_at_ms(1_700_000_000_001);
    let run2_head = CheckpointRow::new(0, "Work", "t2").with_created_at_ms(1_700_000_000_002);
    must(
        "aba-clear",
        "append run2 head",
        store.append(&aba_id, run2_head.clone()),
    )
    .await;
    assert!(
        !must(
            "aba-clear",
            "clear_if_head stale run1",
            store.clear_if_head(&aba_id, &run1_head)
        )
        .await,
        "stale clear_if_head must not wipe a new run at the same sequence"
    );
    assert_eq!(
        must("aba-clear", "load run2 intact", store.load_run(&aba_id)).await,
        vec![run2_head.clone()]
    );
    assert!(
        must(
            "aba-clear",
            "clear_if_head matching run2",
            store.clear_if_head(&aba_id, &run2_head)
        )
        .await,
        "matching clear_if_head must clear the run"
    );
    assert!(
        must("aba-clear", "load cleared", store.load_run(&aba_id))
            .await
            .is_empty()
    );

    // 16. Fenced appends reject stale tokens and seq > 0 writes into empty cleared runs.
    let fence_id = id("fencing");
    must("fencing", "clear", store.clear(&fence_id)).await;
    assert!(
        store
            .append(
                &fence_id,
                CheckpointRow::new(1, "Zombie", "t").with_fencing_token(1)
            )
            .await
            .is_err(),
        "checkpoint store contract [fencing]: seq > 0 append into empty run must be rejected"
    );
    let fenced_head = CheckpointRow::new(0, "Start", "t").with_fencing_token(2);
    must(
        "fencing",
        "append token 2",
        store.append(&fence_id, fenced_head.clone()),
    )
    .await;
    assert!(
        store
            .append(
                &fence_id,
                CheckpointRow::new(1, "Stale", "t").with_fencing_token(1)
            )
            .await
            .is_err(),
        "checkpoint store contract [fencing]: stale token < head token must be rejected"
    );
    assert_eq!(
        must("fencing", "load intact", store.load_run(&fence_id)).await,
        vec![fenced_head]
    );
    for wf in [
        &meta_id, &old_id, &new_id, &legacy_id, &cond_id, &aba_id, &fence_id,
    ] {
        must("metadata/prune cleanup", "clear", store.clear(wf)).await;
    }

    for workflow_id in &ids {
        must("cleanup", "clear", store.clear(workflow_id)).await;
    }
}

/// Await a store call inside the contract suite, panicking with the clause name on `Err`.
async fn must<T>(
    clause: &str,
    what: &str,
    call: impl std::future::Future<Output = Result<T, CanoError>>,
) -> T {
    call.await
        .unwrap_or_else(|e| panic!("checkpoint store contract [{clause}]: {what} failed: {e}"))
}

#[cfg(all(test, feature = "runtime-tokio"))]
mod tests {
    use super::*;
    use crate::prelude::*;
    use std::sync::Arc;
    use std::time::Duration;

    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    enum S {
        Start,
        Done,
        A,
        B,
        C,
    }

    struct OkTask;
    #[task]
    impl Task<S> for OkTask {
        async fn run(&self) -> Result<S, CanoError> {
            Ok(S::Done)
        }
        fn name(&self) -> Cow<'static, str> {
            "OkTask".into()
        }
    }

    /// Transitions unconditionally to a supplied next state.
    #[derive(Clone)]
    struct Go(S);
    #[task]
    impl Task<S> for Go {
        async fn run(&self) -> Result<S, CanoError> {
            Ok(self.0.clone())
        }
    }

    #[tokio::test]
    async fn recording_observer_captures_success_path() {
        let observer = Arc::new(RecordingObserver::default());
        let wf = Workflow::bare()
            .register(S::Start, OkTask)
            .add_exit_state(S::Done)
            .with_observer(observer.clone());
        assert_eq!(wf.orchestrate(S::Start).await.unwrap(), S::Done);
        observer.assert_path(&["Start", "Done"]);
        observer.assert_completed_with("Done");
        assert!(observer.events().contains(&RecordedEvent::TaskSucceeded {
            state: "OkTask".into()
        }));
    }

    #[tokio::test]
    async fn recording_observer_clear_resets_events() {
        let observer = Arc::new(RecordingObserver::new());
        let wf = Workflow::bare()
            .register(S::Start, OkTask)
            .add_exit_state(S::Done)
            .with_observer(observer.clone());
        wf.orchestrate(S::Start).await.unwrap();
        assert!(!observer.events().is_empty());
        observer.clear();
        assert!(observer.events().is_empty());
    }

    #[tokio::test]
    async fn in_memory_checkpoint_store_roundtrip() {
        let store = InMemoryCheckpointStore::new();
        store
            .append("run", CheckpointRow::new(0, "A", "t0"))
            .await
            .unwrap();
        store
            .append("run", CheckpointRow::new(1, "B", "t1"))
            .await
            .unwrap();
        let rows = store.load_run("run").await.unwrap();
        assert_eq!(
            rows.iter().map(|r| r.sequence).collect::<Vec<_>>(),
            vec![0, 1]
        );
    }

    #[tokio::test]
    async fn in_memory_checkpoint_store_sorts_on_load() {
        let store = InMemoryCheckpointStore::new();
        store
            .append("run", CheckpointRow::new(2, "C", "t2"))
            .await
            .unwrap();
        store
            .append("run", CheckpointRow::new(0, "A", "t0"))
            .await
            .unwrap();
        let rows = store.load_run("run").await.unwrap();
        assert_eq!(
            rows.iter().map(|r| r.sequence).collect::<Vec<_>>(),
            vec![0, 2]
        );
    }

    #[tokio::test]
    async fn in_memory_checkpoint_store_rejects_duplicate_sequence() {
        let store = InMemoryCheckpointStore::new();
        store
            .append("run", CheckpointRow::new(0, "A", "t0"))
            .await
            .unwrap();
        let err = store
            .append("run", CheckpointRow::new(0, "A2", "t0"))
            .await
            .expect_err("duplicate sequence must be rejected");
        assert_eq!(err.category(), "checkpoint_store");
    }

    #[tokio::test]
    async fn in_memory_checkpoint_store_clear_is_per_id() {
        let store = InMemoryCheckpointStore::new();
        store
            .append("a", CheckpointRow::new(0, "A", "t0"))
            .await
            .unwrap();
        store
            .append("b", CheckpointRow::new(0, "B", "t0"))
            .await
            .unwrap();
        store.clear("a").await.unwrap();
        assert!(store.load_run("a").await.unwrap().is_empty());
        assert_eq!(store.load_run("b").await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn panic_on_attempt_first_attempt_surfaces_as_error() {
        // No retries: the first attempt panics. The engine converts a task panic into a
        // CanoError whose message starts with "panic:" — assert that conversion here by
        // driving the task's future through the same `catch_panic_to_error` wrapper.
        let task = panic_on_attempt(1, S::Done);
        let err = crate::workflow::catch_panic_to_error(
            <PanicOnAttempt<S> as Task<S>>::run(&task, &crate::Resources::new()),
            "Single task",
        )
        .await
        .expect_err("expected the forced panic to surface as an error");
        assert!(err.to_string().contains("panic"), "{err}");
    }

    #[tokio::test]
    async fn panic_on_attempt_fails_fast_even_with_retries_configured() {
        // The engine wraps its catch-unwind around the *whole* retry loop, so a panicking
        // task fails fast — panics are never retried (only returned `Err`s are). Even with a
        // generous retry policy, the very first panic surfaces as a task failure with no
        // retry recorded.
        let observer = Arc::new(RecordingObserver::new());
        let task = panic_on_attempt(2, S::Done)
            .with_config(TaskConfig::new().with_fixed_retry(5, Duration::from_millis(1)));
        let wf = Workflow::bare()
            .register(S::Start, task)
            .add_exit_state(S::Done)
            .with_observer(observer.clone());
        let err = wf.orchestrate(S::Start).await.unwrap_err();
        assert!(err.to_string().contains("panic"), "{err}");
        let retries = observer
            .events()
            .into_iter()
            .filter(|e| matches!(e, RecordedEvent::Retry { .. }))
            .count();
        assert_eq!(retries, 0, "panics are not retried");
        assert!(
            observer
                .events()
                .iter()
                .any(|e| matches!(e, RecordedEvent::TaskFailed { .. }))
        );
    }

    #[tokio::test]
    async fn panic_on_attempt_zero_panics_transitions_immediately() {
        // `panics = 0` never panics: the success branch is reachable and the task
        // transitions to its next state on the first attempt.
        let wf = Workflow::bare()
            .register(S::Start, panic_on_attempt(0, S::Done))
            .add_exit_state(S::Done);
        assert_eq!(wf.orchestrate(S::Start).await.unwrap(), S::Done);
    }

    #[test]
    fn assert_compensation_ran_matches() {
        let ran = vec!["charge".to_string(), "reserve".to_string()];
        assert_compensation_ran(&ran, &["charge", "reserve"]);
    }

    #[test]
    #[should_panic(expected = "compensation order mismatch")]
    fn assert_compensation_ran_mismatch_panics() {
        let ran = vec!["reserve".to_string()];
        assert_compensation_ran(&ran, &["charge", "reserve"]);
    }

    #[tokio::test]
    async fn assert_all_states_entered_passes_when_all_visited() {
        let observer = Arc::new(RecordingObserver::new());
        let wf = Workflow::bare()
            .register(S::A, Go(S::B))
            .register(S::B, Go(S::Done))
            .add_exit_state(S::Done)
            .with_observer(observer.clone());
        wf.orchestrate(S::A).await.unwrap();
        observer
            .assert_all_states_entered(&[S::A, S::B, S::Done])
            .expect("all states visited");
    }

    #[tokio::test]
    async fn assert_all_states_entered_returns_missing_in_input_order() {
        let observer = Arc::new(RecordingObserver::new());
        let wf = Workflow::bare()
            .register(S::A, Go(S::Done))
            .add_exit_state(S::Done)
            .with_observer(observer.clone());
        wf.orchestrate(S::A).await.unwrap();
        let missing = observer
            .assert_all_states_entered(&[S::A, S::B, S::C, S::Done])
            .unwrap_err();
        assert_eq!(missing, vec!["B".to_string(), "C".to_string()]);
    }

    #[tokio::test]
    async fn assert_all_states_entered_handles_duplicates_in_input() {
        let observer = Arc::new(RecordingObserver::new());
        let wf = Workflow::bare()
            .register(S::A, Go(S::Done))
            .add_exit_state(S::Done)
            .with_observer(observer.clone());
        wf.orchestrate(S::A).await.unwrap();
        let missing = observer
            .assert_all_states_entered(&[S::A, S::A, S::B])
            .unwrap_err();
        assert_eq!(missing, vec!["B".to_string()]);
    }

    #[tokio::test]
    async fn assert_registered_states_entered_passes_for_full_path() {
        let observer = Arc::new(RecordingObserver::new());
        let wf = Workflow::bare()
            .register(S::A, Go(S::B))
            .register(S::B, Go(S::Done))
            .add_exit_state(S::Done)
            .with_observer(observer.clone());
        wf.orchestrate(S::A).await.unwrap();
        observer
            .assert_registered_states_entered(&wf)
            .expect("all registered states visited");
    }

    #[tokio::test]
    async fn assert_registered_states_entered_reports_dead_state() {
        let observer = Arc::new(RecordingObserver::new());
        let wf = Workflow::bare()
            .register(S::A, Go(S::Done))
            .register(S::C, Go(S::Done)) // never routed to
            .add_exit_state(S::Done)
            .with_observer(observer.clone());
        wf.orchestrate(S::A).await.unwrap();
        let missing = observer.assert_registered_states_entered(&wf).unwrap_err();
        assert!(missing.contains(&"C".to_string()), "missing={missing:?}");
    }

    #[tokio::test]
    async fn in_memory_store_meets_the_checkpoint_store_contract() {
        assert_checkpoint_store_contract(&InMemoryCheckpointStore::new(), "contract").await;
    }

    #[tokio::test]
    async fn minimal_three_method_store_passes_checkpoint_store_contract() {
        #[derive(Default)]
        struct MinimalStore(
            std::sync::Mutex<std::collections::HashMap<String, Vec<CheckpointRow>>>,
        );
        #[crate::checkpoint_store]
        impl MinimalStore {
            async fn append(&self, workflow_id: &str, row: CheckpointRow) -> Result<(), CanoError> {
                let mut map = self.0.lock().unwrap();
                let rows = map.entry(workflow_id.to_string()).or_default();
                if let Some(ft) = row.fencing_token
                    && ((row.sequence > 0 && rows.is_empty())
                        || rows
                            .iter()
                            .any(|r| r.fencing_token.is_some_and(|existing| existing > ft)))
                {
                    return Err(CanoError::checkpoint_conflict(workflow_id, row.sequence));
                }
                if rows.iter().any(|r| r.sequence == row.sequence) {
                    return Err(CanoError::checkpoint_store("duplicate sequence"));
                }
                rows.push(row);
                Ok(())
            }
            async fn load_run(&self, workflow_id: &str) -> Result<Vec<CheckpointRow>, CanoError> {
                let mut rows = self
                    .0
                    .lock()
                    .unwrap()
                    .get(workflow_id)
                    .cloned()
                    .unwrap_or_default();
                rows.sort_by_key(|r| r.sequence);
                Ok(rows)
            }
            async fn clear(&self, workflow_id: &str) -> Result<(), CanoError> {
                self.0.lock().unwrap().remove(workflow_id);
                Ok(())
            }
        }
        assert_checkpoint_store_contract(&MinimalStore::default(), "minimal").await;
    }

    #[test]
    fn to_mermaid_and_to_dot_escape_quotes_and_newlines() {
        let obs = RecordingObserver::new();
        obs.on_state_enter("a\"b\nc");
        obs.on_state_enter("d\re");
        let mermaid = obs.to_mermaid();
        assert!(mermaid.contains("&quot;"), "mermaid={mermaid}");
        assert!(!mermaid.contains("\nc"), "mermaid={mermaid}");
        let dot = obs.to_dot();
        assert!(!dot.contains('\r'), "dot={dot}");
        assert!(!dot.contains("a\"b\n"), "dot={dot}");
    }

    #[tokio::test]
    async fn in_memory_store_list_runs_limit_zero_returns_empty() {
        let store = InMemoryCheckpointStore::new();
        store
            .append("run-1", CheckpointRow::new(0, "Start", "t"))
            .await
            .unwrap();
        let listed = store
            .list_runs(&crate::checkpoint::RunFilter::new().with_limit(0))
            .await
            .unwrap();
        assert!(listed.is_empty());
    }
}
