//! Saga compensation drain and crash-recovery resume.
//!
//! When the forward FSM loop in [`execution`](super::execution) hits a terminal
//! failure it calls [`run_compensations`](Workflow::run_compensations) to undo
//! the work recorded on the compensation stack (LIFO). [`resume_from`](Workflow::resume_from)
//! is the entry point in the other direction: replay a checkpointed run from its
//! last recorded state, rehydrating the compensation stack from the log.

use std::collections::{HashMap, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures_util::FutureExt;

use crate::checkpoint::{CheckpointRow, RowKind};
use crate::error::CanoError;
use crate::resource::Resources;
use crate::saga::{CompensationEntry, ErasedCompensatable};
use crate::task::{ObserverCtx, TaskConfig, run_with_retries_observed};
use tokio_util::sync::CancellationToken;

use super::{Entry, RunOptions, Workflow, notify_observers, panic_payload_message};

#[cfg(feature = "tracing")]
use tracing::{Instrument, debug, info, info_span};

enum ResumeSource<'a> {
    Rows {
        workflow_id: Arc<str>,
        rows: Vec<CheckpointRow>,
        just_claimed_expired: bool,
        token: Option<&'a CancellationToken>,
        total_timeout: Option<std::time::Duration>,
        fencing_token: Option<u64>,
    },
    Store {
        workflow_id: Arc<str>,
        store: Arc<dyn crate::checkpoint::CheckpointStore>,
        input: Option<Vec<u8>>,
        token: Option<&'a CancellationToken>,
        total_timeout: Option<std::time::Duration>,
        fencing_token: Option<u64>,
    },
}

/// Resolve the per-drain compensation deadline.
///
/// Precedence: the user-set [`with_compensation_timeout`](crate::workflow::Workflow::with_compensation_timeout)
/// wins outright. Otherwise the budget is derived as `total_limit / 2`, capped at 30s.
///
/// `total_limit` is the workflow's [`with_total_timeout`](crate::workflow::Workflow::with_total_timeout)
/// (not the remaining-after-trip budget, which is effectively zero at the moment a
/// timeout fires). Scaling against the configured total keeps the compensation budget
/// proportional to the user's intent: `with_total_timeout(100ms)` gets a 50 ms
/// compensation budget by default, not a 30 s grace.
pub(super) fn resolve_compensation_deadline(
    total_limit: std::time::Duration,
    override_: Option<std::time::Duration>,
) -> std::time::Duration {
    if let Some(d) = override_ {
        return d;
    }
    let cap = std::time::Duration::from_secs(30);
    (total_limit / 2).min(cap)
}

/// Single-pass rehydration of a checkpoint log into the four pieces of state
/// `execute_workflow_from` needs to resume: the LIFO compensation stack, the
/// per-state step cursors, the pre-crash transition path, and the cutoff
/// sequence used to avoid double-counting the resume state in the path.
///
/// Replaces five separate filter+collect passes over `rows`; rows are
/// touched once in the main walk and a second time only to apply the
/// `resume_state_entry_cutoff` (which is only known after the walk completes,
/// since the *highest* sequence row for `resume_label` is the cutoff).
///
/// Observer fan-outs and `tracing` warns are emitted **inline** so the
/// behavior is identical to the previous multi-pass code:
///
/// - **F3**: mixed-version rows (older `workflow_version` than expected)
///   emit a `tracing::warn!` per row — the version mismatch on `last` is
///   already validated upstream by the caller, so the walk only warns.
/// - **F4**: when no `StateEntry` row exists for `resume_label`, the cutoff
///   falls back to `resume_sequence + 1` (with a tracing warn).
/// - **F11**: `StateEntry` rows whose label doesn't resolve via
///   `resolve_state` are dropped from `prior_transitions` and reported
///   via `on_unknown_resume_state` on every observer.
pub(super) struct RehydratedRun<TState> {
    pub(super) compensation_stack: Vec<CompensationEntry>,
    pub(super) resume_cursors: HashMap<String, Vec<u8>>,
    pub(super) resume_deadlines: HashMap<String, u64>,
    pub(super) prior_transitions: Vec<TState>,
    pub(super) prior_transition_count: usize,
    pub(super) latest_state_snapshot: Option<Vec<u8>>,
    pub(super) rollback_original_error: Option<String>,
}

impl<TState> RehydratedRun<TState>
where
    TState: Clone,
{
    /// Build a `RehydratedRun` from the ascending-by-sequence `rows` slice.
    ///
    /// `resolve_state` maps a stored state label (the `Debug` rendering of
    /// `TState`) back to a `TState`; returns `None` when the label is no
    /// longer registered on the current workflow (renamed/removed states).
    ///
    /// `observers` and `workflow_id` are threaded through so the F11
    /// `on_unknown_resume_state` hook can fire inline; the caller does
    /// not need a second pass.
    pub(super) fn from_rows(
        rows: &[crate::checkpoint::CheckpointRow],
        resume_label: &str,
        resume_sequence: u64,
        expected_workflow_version: u32,
        observers: &[Arc<dyn crate::observer::WorkflowObserver>],
        workflow_id: &str,
        mut resolve_state: impl FnMut(&str) -> Option<TState>,
    ) -> Self {
        // Anti-bind unused params on no-tracing builds so the per-row warn
        // arm doesn't fail to compile.
        #[cfg(not(feature = "tracing"))]
        let _ = (expected_workflow_version, workflow_id);

        let mut compensation_stack: Vec<CompensationEntry> = Vec::new();
        let mut resume_cursors: HashMap<String, Vec<u8>> = HashMap::new();
        let mut resume_deadlines: HashMap<String, u64> = HashMap::new();
        // Buffer of (sequence, &state_label) for StateEntry rows. We defer
        // the resolve_state call until after the walk so we know the final
        // cutoff and can drop rows whose sequence >= cutoff without a second
        // ascending walk over `rows`.
        let mut state_entries: Vec<(u64, &str)> = Vec::new();
        let mut resume_state_entry_cutoff: Option<u64> = None;
        let mut active_state: Option<&str> = None;
        let mut latest_state_snapshot: Option<Vec<u8>> = None;
        let mut rollback_original_error: Option<String> = None;
        let mut forward_row_matches_resume = false;

        for r in rows {
            #[cfg(feature = "tracing")]
            if r.workflow_version != expected_workflow_version {
                tracing::warn!(
                    workflow_id = %workflow_id,
                    sequence = r.sequence,
                    stored_version = r.workflow_version,
                    expected_version = expected_workflow_version,
                    "checkpoint row stamps a workflow version older than the current one — keeping the row but flagging the mixed log"
                );
            }
            if let Some(snap) = r.state_snapshot.as_ref() {
                latest_state_snapshot = Some(snap.clone());
            }
            match r.kind {
                RowKind::StateEntry => {
                    // Always clear persisted step cursors and timer deadlines on every
                    // `StateEntry` so a looping workflow (including an `S -> S` self-loop)
                    // never leaks a stale cursor or deadline into a new visit. Repeated
                    // crash-resumes emit `RowKind::ResumeEntry`, which preserves them.
                    resume_cursors.clear();
                    resume_deadlines.clear();
                    active_state = Some(r.state.as_str());
                    if r.state == resume_label {
                        // `rows` is ascending — overwriting with each match
                        // yields the highest-sequence row, which is the cutoff.
                        resume_state_entry_cutoff = Some(r.sequence);
                    }
                    state_entries.push((r.sequence, r.state.as_str()));
                }
                RowKind::ResumeEntry => {
                    // Fencing row written on `resume_from` re-entry: does not clear
                    // step cursors/deadlines and does not count as a new transition.
                    if active_state.is_none() {
                        active_state = Some(r.state.as_str());
                    }
                }
                RowKind::CompensationCompletion => {
                    // Legacy self-stamped rows (where `r.state == active_state`) at
                    // `resume_sequence` are skipped because the resumed state re-runs
                    // and re-pushes its compensation entry. New `next_state`-stamped
                    // rows (`r.state != active_state`) represent completed work: push
                    // them and advance the path cutoff so the completed state stays in
                    // `prior_transitions`.
                    let is_legacy_self_stamped =
                        r.sequence == resume_sequence && active_state == Some(r.state.as_str());
                    if !is_legacy_self_stamped && let Some(blob) = r.output_blob.as_ref() {
                        compensation_stack.push(CompensationEntry {
                            task_id: Arc::from(r.task_id.as_str()),
                            output_blob: blob.clone(),
                            completion_sequence: Some(r.sequence),
                        });
                        if r.sequence == resume_sequence && r.state == resume_label {
                            forward_row_matches_resume = true;
                        }
                    }
                }
                RowKind::CompensationStarted => {
                    let msg = r
                        .output_blob
                        .as_deref()
                        .map(|b| String::from_utf8_lossy(b).into_owned())
                        .unwrap_or_else(|| "rollback resumed after crash".to_string());
                    rollback_original_error = Some(msg);
                }
                RowKind::CompensationClaim => {
                    if rollback_original_error.is_none() {
                        rollback_original_error = Some("rollback resumed after crash".to_string());
                    }
                }
                RowKind::Compensated => {
                    if rollback_original_error.is_none() {
                        rollback_original_error = Some("rollback resumed after crash".to_string());
                    }
                    let target_seq = r
                        .output_blob
                        .as_deref()
                        .and_then(|b| <[u8; 8]>::try_from(b).ok())
                        .map(u64::from_le_bytes);
                    let pos = match target_seq {
                        Some(seq) => compensation_stack
                            .iter()
                            .rposition(|e| e.completion_sequence == Some(seq)),
                        None => compensation_stack
                            .iter()
                            .rposition(|e| e.task_id.as_ref() == r.task_id),
                    };
                    if let Some(idx) = pos {
                        compensation_stack.remove(idx);
                    }
                }
                RowKind::StepCursor => {
                    // Last-write-wins per state label; `rows` ascending order
                    // guarantees the final insert wins for each state.
                    if let Some(blob) = r.output_blob.as_ref() {
                        resume_cursors.insert(r.state.clone(), blob.clone());
                    }
                }
                RowKind::StateSnapshot => {
                    if let Some(blob) = r.output_blob.as_ref() {
                        latest_state_snapshot = Some(blob.clone());
                    }
                    if r.sequence == resume_sequence && r.state == resume_label {
                        forward_row_matches_resume = true;
                    }
                }
                RowKind::TimerDeadline => {
                    if let Some(deadline_ms) = r.deadline_ms() {
                        resume_deadlines.insert(r.state.clone(), deadline_ms);
                    }
                }
                RowKind::Suspended | RowKind::ResumeInput | RowKind::SuspendExpired => {}
            }
        }

        let cutoff = if forward_row_matches_resume && active_state != Some(resume_label) {
            resume_sequence.saturating_add(1)
        } else {
            resume_state_entry_cutoff.unwrap_or_else(|| {
                #[cfg(feature = "tracing")]
                tracing::warn!(
                    workflow_id = %workflow_id,
                    resume_state = %resume_label,
                    "no StateEntry row found for resume state — using last.sequence + 1 as cutoff for the rehydrated path"
                );
                resume_sequence.saturating_add(1)
            })
        };

        let mut prior_transitions: VecDeque<TState> =
            VecDeque::with_capacity(super::execution::MAX_TRANSITION_PATH);
        let mut prior_transition_count: usize = 0;
        for (seq, label) in state_entries {
            if seq < cutoff {
                prior_transition_count = prior_transition_count.saturating_add(1);
                match resolve_state(label) {
                    Some(state) => {
                        if prior_transitions.len() == super::execution::MAX_TRANSITION_PATH {
                            prior_transitions.pop_front();
                        }
                        prior_transitions.push_back(state);
                    }
                    None => {
                        #[cfg(feature = "tracing")]
                        tracing::warn!(
                            workflow_id = %workflow_id,
                            sequence = seq,
                            state = %label,
                            "checkpoint row's state label is not registered on the current workflow — dropped from rehydrated path"
                        );
                        super::notify_observers(observers, |o| {
                            o.on_unknown_resume_state(workflow_id, seq, label)
                        });
                    }
                }
            }
        }

        Self {
            compensation_stack,
            resume_cursors,
            resume_deadlines,
            prior_transitions: prior_transitions.into(),
            prior_transition_count,
            latest_state_snapshot,
            rollback_original_error,
        }
    }
}

impl<TState> Workflow<TState>
where
    TState: Clone + std::fmt::Debug + std::hash::Hash + Eq + Send + Sync + 'static,
{
    /// Like `run_compensations` but bounded by an optional
    /// wall-clock deadline and optional durable rollback logging `(next_sequence, state_label, already_rolling_back)`.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_compensations_bounded(
        &self,
        resources: &crate::resource::Resources,
        workflow_id: Option<&str>,
        mut stack: Vec<CompensationEntry>,
        original: CanoError,
        comp_deadline: Option<crate::rt::Instant>,
        mut rollback_log: Option<(u64, &str, bool)>,
    ) -> Result<TState, CanoError> {
        if stack.is_empty() {
            return Err(original);
        }
        // Require a durable fencing row before invoking any compensator so two
        // concurrent callers cannot both drain the same saga log.
        let mut last_written_row: Option<CheckpointRow> = None;
        if self.checkpoint_store.is_some()
            && let Some(wf_id) = workflow_id
            && let Some((ref mut seq, state_label, already_rolling_back)) = rollback_log
        {
            let (mut row, what) = if !already_rolling_back {
                (
                    CheckpointRow::new(*seq, state_label, "")
                        .compensation_started(original.to_string())
                        .with_workflow_version(self.workflow_version),
                    "compensation started",
                )
            } else {
                (
                    CheckpointRow::new(*seq, state_label, "")
                        .compensation_claim()
                        .with_workflow_version(self.workflow_version),
                    "compensation claim",
                )
            };
            row.fencing_token = resources.run_context().and_then(|c| c.fencing_token());
            let row_copy = row.clone();
            if let Err(e) = self
                .append_row(wf_id, seq, row, what, resources.metadata())
                .await
            {
                if e.is_checkpoint_conflict() {
                    return Err(e);
                }
                return Err(CanoError::compensation_failed(vec![original, e]));
            }
            last_written_row = Some(row_copy);
        }
        let mut errors = vec![original];
        while let Some(entry) = stack.pop() {
            // Once the wall-clock deadline has passed, every remaining entry would only
            // produce another "exceeded compensation deadline" error if we kept iterating.
            // Preserve each remaining entry's `task_id` + `output_blob` as an
            // `OrphanedCompensation` so an operator can decode the persisted output
            // and manually undo the side effect. Surface a single summary timeout
            // error so the overall failure is still clearly attributable to the
            // budget. Without the per-entry preservation the bounded drain
            // would silently drop blobs the new `OrphanedCompensation` variant
            // was specifically introduced to keep.
            if let Some(d) = comp_deadline
                && crate::rt::is_elapsed(d)
            {
                let remaining_count = stack.len() + 1; // +1 for the just-popped entry
                // Push the just-popped entry back so every entry (including it)
                // is drained in LIFO order into `OrphanedCompensation`. The
                // `errors` vector will contain orphans in the reverse of the
                // original completion order (LIFO), matching the order in which
                // the compensators *would* have been called if the deadline had
                // not elapsed. This is the natural compensation drain order.
                stack.push(entry);
                while let Some(CompensationEntry {
                    task_id,
                    output_blob,
                    ..
                }) = stack.pop()
                {
                    #[cfg(feature = "metrics")]
                    crate::metrics::compensation_run(false);
                    errors.push(CanoError::orphaned_compensation(task_id, output_blob));
                }
                errors.push(CanoError::timeout(format!(
                    "compensation deadline elapsed; {remaining_count} entries left unprocessed"
                )));
                break;
            }
            // Look up the compensator under a short-lived borrow of `entry.task_id`
            // (the `Arc` clone is cheap and ends the borrow). The None arm can
            // then destructure `entry` and move its blob into the orphan error
            // rather than cloning a potentially-large Vec<u8>.
            let compensator = self.compensators.get(&entry.task_id).cloned();
            match compensator {
                None => {
                    let CompensationEntry {
                        task_id,
                        output_blob,
                        ..
                    } = entry;
                    errors.push(CanoError::orphaned_compensation(task_id, output_blob));
                }
                Some(compensator) => {
                    #[cfg(feature = "tracing")]
                    debug!(task_id = %entry.task_id, "compensating");
                    // Resolve the compensation retry/timeout config (default: no retries).
                    // Inherit the forward `attempt_timeout` when `compensate_config` leaves
                    // it unset.
                    let mut comp_cfg = compensator.compensate_config();
                    if comp_cfg.attempt_timeout.is_none() {
                        comp_cfg.attempt_timeout = compensator.config().attempt_timeout;
                    }
                    let use_retry_loop =
                        !matches!(comp_cfg.retry_mode, crate::task::RetryMode::None)
                            || comp_cfg.circuit_breaker.is_some();
                    let obs = ObserverCtx::from_parts(
                        &self.observers,
                        &entry.task_id,
                        resources.attempt_counter(),
                    );
                    let inner = async {
                        if use_retry_loop {
                            run_with_retries_observed(&comp_cfg, obs.as_ref(), || {
                                compensator.compensate(resources, &entry.output_blob)
                            })
                            .await
                        } else {
                            if let Some(counter) = resources.attempt_counter() {
                                counter.store(1, std::sync::atomic::Ordering::Relaxed);
                            }
                            let compensate_fut =
                                compensator.compensate(resources, &entry.output_blob);
                            match comp_cfg.attempt_timeout {
                                Some(d) => crate::rt::timeout(d, compensate_fut)
                                    .await
                                    .unwrap_or_else(|_| {
                                        Err(CanoError::timeout(format!(
                                            "compensate for {:?} exceeded attempt_timeout {d:?}",
                                            entry.task_id
                                        )))
                                    }),
                                None => compensate_fut.await,
                            }
                        }
                    };
                    let task_id_for_deadline = entry.task_id.clone();
                    let with_deadline = async move {
                        match comp_deadline {
                            Some(d) => match crate::rt::timeout_at(d, inner).await {
                                Ok(inner_result) => inner_result,
                                Err(_) => Err(CanoError::timeout(format!(
                                    "compensate for {task_id_for_deadline:?} exceeded compensation deadline"
                                ))),
                            },
                            None => inner.await,
                        }
                    };
                    #[cfg_attr(not(feature = "metrics"), allow(unused_variables))]
                    let compensate_ok = match AssertUnwindSafe(with_deadline).catch_unwind().await {
                        Ok(Ok(())) => true,
                        Ok(Err(e)) => {
                            #[cfg(feature = "tracing")]
                            tracing::error!(task_id = %entry.task_id, error = %e, "compensation failed");
                            errors.push(e);
                            false
                        }
                        Err(payload) => {
                            let msg = panic_payload_message(&*payload);
                            #[cfg(feature = "tracing")]
                            tracing::error!(task_id = %entry.task_id, panic = %msg, "compensation panicked");
                            errors.push(CanoError::task_execution(format!(
                                "compensate for {:?} panicked: {msg}",
                                entry.task_id
                            )));
                            false
                        }
                    };
                    if compensate_ok
                        && entry.completion_sequence.is_some()
                        && self.checkpoint_store.is_some()
                        && let Some(wf_id) = workflow_id
                        && let Some((ref mut seq, state_label, _)) = rollback_log
                    {
                        let mut row = CheckpointRow::new(*seq, state_label, &*entry.task_id)
                            .compensated(entry.completion_sequence)
                            .with_workflow_version(self.workflow_version);
                        row.fencing_token = resources.run_context().and_then(|c| c.fencing_token());
                        let row_copy = row.clone();
                        if let Err(e) = self
                            .append_row(wf_id, seq, row, "compensated", resources.metadata())
                            .await
                        {
                            #[cfg(feature = "tracing")]
                            tracing::warn!(workflow_id = %wf_id, task_id = %entry.task_id, error = %e, "failed to record Compensated marker");
                            if e.is_checkpoint_conflict() {
                                errors.push(e);
                                #[cfg(feature = "metrics")]
                                crate::metrics::compensation_drain(false);
                                return Err(CanoError::compensation_failed(errors));
                            }
                            let mut reconciled = false;
                            if e.category() == "checkpoint_store"
                                && let Some(store) = self.checkpoint_store.as_ref()
                                && let Ok(mut rows) = store.load_run(wf_id).await
                            {
                                rows.sort_by_key(|r| r.sequence);
                                if let Some(max_row) = rows.last() {
                                    let max_seq = max_row.sequence;
                                    let at_seq = rows.iter().find(|r| r.sequence == *seq);
                                    if max_seq == *seq
                                        && let Some(r) = at_seq
                                        && r.matches_head(&row_copy)
                                    {
                                        if let Some(next) = max_seq.checked_add(1) {
                                            *seq = next;
                                        }
                                        last_written_row = Some(row_copy);
                                        reconciled = true;
                                    } else if max_seq >= *seq {
                                        errors.push(CanoError::checkpoint_conflict(wf_id, *seq));
                                        #[cfg(feature = "metrics")]
                                        crate::metrics::compensation_drain(false);
                                        return Err(CanoError::compensation_failed(errors));
                                    }
                                }
                            }
                            if !reconciled {
                                errors.push(e);
                            }
                        } else {
                            last_written_row = Some(row_copy);
                        }
                    }
                    #[cfg(feature = "metrics")]
                    crate::metrics::compensation_run(compensate_ok);
                }
            }
        }
        if errors.len() == 1 {
            // Clean rollback — clear the log conditionally (best-effort), surface the original error.
            #[cfg(feature = "metrics")]
            crate::metrics::compensation_drain(true);
            self.clear_checkpoint_log_if_head(workflow_id, last_written_row.as_ref())
                .await;
            Err(errors
                .into_iter()
                .next()
                .expect("errors has exactly one element"))
        } else {
            #[cfg(feature = "metrics")]
            crate::metrics::compensation_drain(false);
            Err(CanoError::compensation_failed(errors))
        }
    }

    /// Best-effort conditional clear on the checkpoint store: clears only when the
    /// persisted head row still matches `expected_head`, preventing a finished run
    /// from wiping a rival's newer run at the same sequence. Falls back to `clear`
    /// when `expected_head` is `None`.
    pub(super) async fn clear_checkpoint_log_if_head(
        &self,
        workflow_id: Option<&str>,
        expected_head: Option<&CheckpointRow>,
    ) {
        let Some((store, wf_id)) = self.checkpoint_store.as_ref().zip(workflow_id) else {
            return;
        };
        let clear_result = match expected_head {
            Some(head) => store.clear_if_head(wf_id, head).await.map(|_| ()),
            None => store.clear(wf_id).await,
        };
        #[cfg(feature = "metrics")]
        crate::metrics::checkpoint_clear(clear_result.is_ok());
        if let Err(e) = &clear_result {
            #[cfg(feature = "tracing")]
            tracing::warn!(workflow_id = %wf_id, error = %e, "failed to clear checkpoint log");
            notify_observers(&self.observers, |o| o.on_checkpoint_clear_failed(wf_id, e));
        }
        #[cfg(not(feature = "tracing"))]
        let _ = clear_result;
    }

    /// Best-effort `clear` on the checkpoint store: a successful run, or a run that was
    /// fully rolled back, shouldn't leave a recovery log behind — but a hiccup cleaning
    /// it up shouldn't turn the run's result into an error, so a `clear` failure is logged
    /// and swallowed. No-op when no store or no workflow id is in play.
    ///
    /// The `on_checkpoint_clear_failed` observer hook fires on failure so the silent
    /// swallow is still observable through the user-supplied pipeline — without this
    /// the stranded log would only show up later as a duplicate-sequence conflict on
    /// a fresh run, or as duplicate compensation on a subsequent `resume_from`.
    #[allow(dead_code)]
    pub(super) async fn clear_checkpoint_log(&self, workflow_id: Option<&str>) {
        self.clear_checkpoint_log_if_head(workflow_id, None).await;
    }

    /// Run a compensatable task under `config`. The entry's config has
    /// `attempt_timeout` stripped at registration (see `StateEntry::compensatable`):
    /// the adapter bounds only the forward call, so a timeout never drops the inline
    /// compensate path with the typed output lost.
    pub(super) async fn execute_compensatable_task(
        &self,
        resources: &crate::resource::Resources,
        task: &dyn ErasedCompensatable<TState>,
        config: &TaskConfig,
        task_name: &str,
    ) -> Result<(TState, Vec<u8>), CanoError> {
        let obs = ObserverCtx::from_parts(&self.observers, task_name, resources.attempt_counter());
        notify_observers(&self.observers, |o| o.on_task_start(task_name));

        #[cfg(feature = "tracing")]
        let task_span = if tracing::enabled!(tracing::Level::INFO) {
            info_span!("compensatable_task_execution")
        } else {
            tracing::Span::none()
        };

        let run_future = run_with_retries_observed(config, obs.as_ref(), || task.run(resources));

        let run = super::catch_panic_to_error(run_future, "Compensatable task");
        // Attach with `Instrument`, never `Span::enter()`: a guard held across `.await` stays
        // entered on this thread while other tasks run here (or exits on the wrong thread after
        // a migration), corrupting every trace on the runtime.
        #[cfg(feature = "tracing")]
        let run = run.instrument(task_span);
        let outcome: Result<(TState, Vec<u8>), CanoError> = run.await;

        match &outcome {
            Ok(_) => notify_observers(&self.observers, |o| o.on_task_success(task_name)),
            Err(e) => notify_observers(&self.observers, |o| o.on_task_failure(task_name, e)),
        }
        outcome
    }

    /// Iterate over every registered state followed by every exit state.
    ///
    /// Shared by [`state_from_label`](Self::state_from_label) and the
    /// `label_index` construction in `resume_from` — both map checkpoint state
    /// labels (the `Debug` rendering of each state) back to a `TState` and used
    /// to duplicate this exact chain.
    pub(super) fn all_states(&self) -> impl Iterator<Item = &TState> {
        self.states.keys().chain(self.exit_states.iter())
    }

    /// Map a checkpoint state label (the `Debug` rendering of a `TState`) back to
    /// the matching registered or exit state, or `None` if no state has that label.
    pub(super) fn state_from_label(&self, label: &str) -> Option<TState> {
        self.all_states()
            .find(|s| format!("{s:?}") == label)
            .cloned()
    }

    /// Resume a previously checkpointed run.
    ///
    /// Loads every [`CheckpointRow`](crate::checkpoint::CheckpointRow) recorded for
    /// `workflow_id` from the attached [`CheckpointStore`](crate::checkpoint::CheckpointStore),
    /// takes the highest-`sequence` row, maps its state label back to a registered (or exit)
    /// state, and re-enters the FSM loop from there — re-running that state's task. **Tasks
    /// at and after the resume point must be idempotent**: the workflow has no way to know
    /// whether the resumed state's side effects already completed before the crash.
    ///
    /// If the run's last recorded state is an exit state, this returns it immediately
    /// (the run had already completed).
    ///
    /// Resources' `setup`/`teardown` run around the resumed execution, exactly as in
    /// [`orchestrate`](Self::orchestrate). Subsequent checkpoint rows are recorded
    /// under the same `workflow_id` and continue the sequence.
    ///
    /// The [compensation stack](crate::saga) is rehydrated from the loaded rows: every
    /// row whose [`kind`](crate::checkpoint::CheckpointRow::kind) is
    /// [`RowKind::CompensationCompletion`] becomes a stack entry (in sequence order), so a
    /// failure after the resume point can still compensate work done before the crash.
    /// Rows with other kinds — ordinary [`RowKind::StateEntry`] rows and
    /// [`RowKind::StepCursor`] rows — are ignored by the rehydration.
    ///
    /// A run parked at a [`SuspendTask`](crate::SuspendTask) state (last row
    /// [`RowKind::Suspended`]) is returned as `Ok(parked_state)` at once: no row is
    /// appended, no task runs and `on_resume` does not fire. Deliver its input with
    /// [`resume_with`](Self::resume_with). A run whose input was recorded but whose
    /// `resume` did not finish (last row [`RowKind::ResumeInput`]) re-delivers that input.
    ///
    /// The resumed run cannot be cancelled from outside; use
    /// [`resume_from_with_token`](Self::resume_from_with_token) for that.
    ///
    /// # Errors
    ///
    /// - [`CanoError::Configuration`] — no checkpoint store attached, or the workflow
    ///   shape is invalid (see [`validate`](Self::validate)).
    /// - [`CanoError::CheckpointStore`] — the store failed, or there are no recorded
    ///   rows for `workflow_id`.
    /// - [`CanoError::Workflow`] — the recorded state label doesn't match any state of
    ///   this workflow (e.g. resuming against a different workflow definition).
    /// - Any [`CanoError`] propagated from a task during the resumed execution.
    /// - The error from a failed resource `teardown` after a *successful* run —
    ///   the run's own error (if any) always takes precedence, and teardown
    ///   errors on a failed run are logged but not surfaced.
    pub async fn resume_from(&self, workflow_id: impl Into<Arc<str>>) -> Result<TState, CanoError> {
        self.resume_from_inner(workflow_id.into(), None, None).await
    }

    /// [`resume_from`](Self::resume_from), cancellable through `token` with the same
    /// semantics as [`orchestrate_with_token`](Self::orchestrate_with_token): the resumed run
    /// stops at the next await point and drains the rehydrated compensation stack.
    ///
    /// # Errors
    ///
    /// As [`resume_from`](Self::resume_from), plus [`CanoError::Cancelled`] when the resumed
    /// run was cancelled via `token`.
    pub async fn resume_from_with_token(
        &self,
        workflow_id: impl Into<Arc<str>>,
        token: &CancellationToken,
    ) -> Result<TState, CanoError> {
        self.resume_from_inner(workflow_id.into(), None, Some(token))
            .await
    }

    /// Deliver `input` to a run parked at a [`SuspendTask`](crate::SuspendTask) state and
    /// continue it.
    ///
    /// The input is serialized to JSON, checked against the task's `Input` type, and
    /// recorded as a [`RowKind::ResumeInput`] row before the task's `resume` runs with it.
    /// The FSM then continues from the state `resume` returns, exactly as in
    /// [`resume_from`](Self::resume_from): the compensation stack is rehydrated from the
    /// log, and the call returns the exit state, or the next suspend state the run parks at.
    ///
    /// If `resume` fails and the compensation stack is empty, the recorded input is kept:
    /// [`resume_from`](Self::resume_from) delivers it again. Two concurrent calls for one
    /// run both try to append the same sequence; the store's duplicate-sequence rejection
    /// lets one input win.
    ///
    /// The resumed run cannot be cancelled from outside; use
    /// [`resume_with_token`](Self::resume_with_token) for that.
    ///
    /// # Errors
    ///
    /// As [`resume_from`](Self::resume_from), plus:
    /// - [`CanoError::Workflow`] — the run is not parked at a suspend state (its last row
    ///   is not [`RowKind::Suspended`]), or `input` does not serialize.
    /// - [`CanoError::TaskExecution`] — `input` does not deserialize as the task's `Input`
    ///   type; nothing is recorded.
    /// - [`CanoError::CheckpointStore`] — the input row could not be appended (including a
    ///   concurrent `resume_with` that won).
    pub async fn resume_with<I: serde::Serialize + ?Sized>(
        &self,
        workflow_id: impl Into<Arc<str>>,
        input: &I,
    ) -> Result<TState, CanoError> {
        let bytes = serde_json::to_vec(input)
            .map_err(|e| CanoError::workflow(format!("serialize resume input: {e}")))?;
        self.resume_from_inner(workflow_id.into(), Some(bytes), None)
            .await
    }

    /// [`resume_with`](Self::resume_with), cancellable through `token` with the same
    /// semantics as [`resume_from_with_token`](Self::resume_from_with_token).
    ///
    /// # Errors
    ///
    /// As [`resume_with`](Self::resume_with), plus [`CanoError::Cancelled`] when the resumed
    /// run was cancelled via `token`.
    pub async fn resume_with_token<I: serde::Serialize + ?Sized>(
        &self,
        workflow_id: impl Into<Arc<str>>,
        input: &I,
        token: &CancellationToken,
    ) -> Result<TState, CanoError> {
        let bytes = serde_json::to_vec(input)
            .map_err(|e| CanoError::workflow(format!("serialize resume input: {e}")))?;
        self.resume_from_inner(workflow_id.into(), Some(bytes), Some(token))
            .await
    }

    /// Deliver `input` to a parked [`SuspendTask`](crate::SuspendTask) run with per-run
    /// [`RunOptions`] overlays (metadata, resources, token, timeout).
    ///
    /// Note that `options.workflow_id` is ignored in favor of the explicit `workflow_id`
    /// parameter.
    pub async fn resume_with_options<I: serde::Serialize + ?Sized>(
        &self,
        workflow_id: impl Into<Arc<str>>,
        input: &I,
        options: RunOptions,
    ) -> Result<TState, CanoError> {
        let bytes = serde_json::to_vec(input)
            .map_err(|e| CanoError::workflow(format!("serialize resume input: {e}")))?;
        self.resume_from_with_input(workflow_id.into(), Some(bytes), options)
            .await
    }

    async fn resume_from_inner(
        &self,
        workflow_id: Arc<str>,
        input: Option<Vec<u8>>,
        token: Option<&CancellationToken>,
    ) -> Result<TState, CanoError> {
        #[cfg(feature = "tracing")]
        let workflow_span = self.tracing_span.clone().unwrap_or_else(|| {
            if tracing::enabled!(tracing::Level::INFO) {
                // `workflow_id` is recorded so the `metrics-tracing-context` bridge can
                // attach it as a label to Cano metrics emitted during the resumed run.
                info_span!("workflow_resume", workflow_id = workflow_id.as_ref())
            } else {
                tracing::Span::none()
            }
        });

        let run = self.resume_from_body(workflow_id, input, token);
        // Attach with `Instrument`, never `Span::enter()`: a guard held across `.await` stays
        // entered on this thread while other tasks run here (or exits on the wrong thread after
        // a migration), corrupting every trace on the runtime.
        #[cfg(feature = "tracing")]
        let run = run.instrument(workflow_span);
        run.await
    }

    /// Body of [`resume_from`](Self::resume_from), run inside the workflow span (the
    /// `with_tracing_span` span if set, else `workflow_resume`).
    async fn resume_from_body(
        &self,
        workflow_id: Arc<str>,
        input: Option<Vec<u8>>,
        token: Option<&CancellationToken>,
    ) -> Result<TState, CanoError> {
        let store = self.checkpoint_store.clone().ok_or_else(|| {
            CanoError::configuration(
                "resume_from requires a checkpoint store (call with_checkpoint_store)",
            )
        })?;

        self.validate_cached()?;

        // Resources are set up before any rehydration work, so a setup failure leaves
        // the on-disk log unchanged and `on_resume` unfired; `with_lifecycle` tears them
        // down on every exit path of the rehydration + run.
        self.with_lifecycle(|| self.execute_resume_inner(workflow_id, store, input, token))
            .await
    }

    /// The body of `resume_from` between `setup_all` and the unconditional
    /// teardown. Extracted so every `?`/`return Err` early-return is still
    /// followed by `teardown_range` in the caller — without this, an error
    /// path between `load_run` and `execute_workflow_from` (e.g. unknown
    /// workflow_id, version mismatch, corrupt log) would leak the
    /// freshly-set-up resources.
    /// If `workflow_id` is parked at a [`SuspendTask`](crate::SuspendTask) whose
    /// [`deadline`](crate::SuspendTask::deadline) has elapsed, run its
    /// [`on_timeout`](crate::SuspendTask::on_timeout) handler and continue the FSM.
    ///
    /// Returns `Ok(None)` if the run does not exist, is not parked, has no deadline,
    /// or has not expired yet.
    pub async fn resume_expired(
        &self,
        workflow_id: impl Into<Arc<str>>,
    ) -> Result<Option<TState>, CanoError> {
        self.resume_expired_with(workflow_id, RunOptions::new())
            .await
    }

    /// [`resume_expired`](Self::resume_expired) with per-run [`RunOptions`] overlays.
    ///
    /// Note that `options.workflow_id` is ignored in favor of the explicit `workflow_id`
    /// parameter.
    pub async fn resume_expired_with(
        &self,
        workflow_id: impl Into<Arc<str>>,
        options: RunOptions,
    ) -> Result<Option<TState>, CanoError> {
        let workflow_id = workflow_id.into();
        let store = self.checkpoint_store.clone().ok_or_else(|| {
            CanoError::configuration(
                "resume_expired requires a checkpoint store (call with_checkpoint_store)",
            )
        })?;
        self.validate_cached()?;

        let RunOptions {
            resources: overlay,
            fallback_resources,
            token,
            total_timeout,
            base_lifecycle,
            metadata,
            fencing_token,
            ..
        } = options;
        let run_base = base_lifecycle.unwrap_or(overlay.is_none());
        let has_per_run = overlay.is_some();
        let effective = match (overlay, fallback_resources) {
            (Some(per_run), _) => Some(Resources::overlay(&self.resources, per_run)),
            (None, Some(fallback)) => Some(Resources::with_fallback(&self.resources, fallback)),
            (None, None) => None,
        };
        if run_base {
            self.resources.setup_all().await?;
        }
        let base_res = effective.as_ref().unwrap_or(&self.resources);
        let setup_res = if has_per_run {
            base_res.setup_all().await
        } else {
            Ok(())
        };
        let result = match setup_res {
            Ok(()) => {
                let mut merged_meta = self.checkpoint_metadata.clone();
                merged_meta.extend(metadata.iter().map(|(k, v)| (k.clone(), v.clone())));
                let meta_view = (!merged_meta.is_empty() || fencing_token.is_some()).then(|| {
                    base_res.with_run_context(Arc::new(
                        crate::resource::RunContext::with_metadata(
                            None,
                            None,
                            None,
                            Arc::new(merged_meta.clone()),
                        )
                        .with_fencing_token(fencing_token),
                    ))
                });
                let run_res = meta_view.as_ref().unwrap_or(base_res);
                let inner = async {
                    let mut rows = store.load_run(&workflow_id).await.map_err(|e| {
                        CanoError::checkpoint_store(format!(
                            "load checkpoint run {workflow_id:?}: {e}"
                        ))
                    })?;
                    rows.sort_by_key(|r| r.sequence);
                    let Some(last) = rows.last() else {
                        return Ok(None);
                    };
                    if last.kind != RowKind::Suspended {
                        return Ok(None);
                    }
                    let Some(deadline_ms) = last.deadline_ms() else {
                        return Ok(None);
                    };
                    let now_ms = store.now_ms().await?;
                    if deadline_ms > now_ms {
                        return Ok(None);
                    }
                    if last.workflow_version != self.workflow_version {
                        return Err(CanoError::workflow_version_mismatch(
                            last.workflow_version,
                            self.workflow_version,
                        ));
                    }
                    let resume_state = self.state_from_label(&last.state).ok_or_else(|| {
                        CanoError::workflow(format!(
                            "checkpoint state {:?} is not a registered or exit state of this workflow",
                            last.state
                        ))
                    })?;
                    let name = match self.states.get(&resume_state).map(|s| &s.entry) {
                        Some(Entry::Suspend { name, .. }) => name.clone(),
                        _ => {
                            return Err(CanoError::workflow(format!(
                                "checkpoint state {:?} has a Suspended row but is not registered as a suspend task",
                                last.state
                            )));
                        }
                    };
                    let mut sequence = last.sequence.checked_add(1).ok_or_else(|| {
                        CanoError::checkpoint_store("checkpoint sequence overflow")
                    })?;

                    // Atomically claim expiration AFTER resource setup succeeded so a setup
                    // failure never burns the `SuspendExpired` claim.
                    let mut claim_row = CheckpointRow::new(sequence, &last.state, &*name)
                        .suspend_expired()
                        .with_workflow_version(self.workflow_version);
                    claim_row.fencing_token = fencing_token;
                    self.append_row(
                        &workflow_id,
                        &mut sequence,
                        claim_row,
                        "suspend expired claim",
                        (!merged_meta.is_empty()).then_some(&merged_meta),
                    )
                    .await?;

                    let mut claim = CheckpointRow::new(sequence - 1, &last.state, &*name)
                        .suspend_expired()
                        .with_workflow_version(self.workflow_version);
                    claim.fencing_token = fencing_token;
                    claim.metadata = merged_meta;
                    rows.push(claim);

                    Box::pin(self.execute_resume_from_rows_with(
                        run_res,
                        workflow_id,
                        rows,
                        None,
                        true,
                        token.as_ref(),
                        total_timeout,
                        fencing_token,
                    ))
                    .await
                    .map(Some)
                }
                .await;
                if has_per_run {
                    let td = base_res.teardown_all_result().await;
                    match (inner, td) {
                        (Err(e), _) | (Ok(_), Err(e)) => Err(e),
                        (Ok(s), Ok(())) => Ok(s),
                    }
                } else {
                    inner
                }
            }
            Err(e) => Err(e),
        };
        if run_base {
            let base_td = self.resources.teardown_all_result().await;
            match (result, base_td) {
                (Err(e), _) | (Ok(_), Err(e)) => Err(e),
                (Ok(s), Ok(())) => Ok(s),
            }
        } else {
            result
        }
    }

    /// Scan the attached checkpoint store for expired suspended runs belonging to this
    /// workflow and drive each through [`resume_expired`](Self::resume_expired).
    ///
    /// Runs from other workflows sharing the same store (different `workflow_version`
    /// or unregistered `Suspend` state label) are skipped cleanly. A run concurrently
    /// claimed by another sweeper is skipped as well.
    pub async fn sweep_expired(
        &self,
    ) -> Result<Vec<(String, Result<TState, CanoError>)>, CanoError> {
        let store = self.checkpoint_store.as_ref().ok_or_else(|| {
            CanoError::configuration(
                "sweep_expired requires a checkpoint store (call with_checkpoint_store)",
            )
        })?;
        let now_ms = store.now_ms().await?;
        let filter = crate::checkpoint::RunFilter::new()
            .with_status(crate::checkpoint::RunStatus::Suspended);
        let summaries = store.list_runs(&filter).await?;
        let mut results = Vec::new();
        for summary in summaries {
            if !summary.suspend_deadline_ms.is_some_and(|d| d <= now_ms) {
                continue;
            }
            if summary.workflow_version != self.workflow_version {
                continue;
            }
            let Some(state) = self.state_from_label(&summary.last_state) else {
                continue;
            };
            if !matches!(
                self.states.get(&state).map(|s| &s.entry),
                Some(Entry::Suspend { .. })
            ) {
                continue;
            }
            match self.resume_expired(summary.workflow_id.clone()).await {
                Ok(Some(state)) => results.push((summary.workflow_id, Ok(state))),
                Ok(None) => {}
                Err(e) if e.is_checkpoint_conflict() => {}
                Err(e) => results.push((summary.workflow_id, Err(e))),
            }
        }
        Ok(results)
    }

    /// Resume a previously checkpointed run using per-run [`RunOptions`].
    ///
    /// Note that `options.workflow_id` is ignored in favor of the explicit `workflow_id`
    /// parameter.
    pub async fn resume_from_with(
        &self,
        workflow_id: impl Into<Arc<str>>,
        options: RunOptions,
    ) -> Result<TState, CanoError> {
        self.resume_from_with_input(workflow_id.into(), None, options)
            .await
    }

    pub(crate) async fn resume_from_rows_with(
        &self,
        workflow_id: Arc<str>,
        rows: Vec<CheckpointRow>,
        options: RunOptions,
    ) -> Result<TState, CanoError> {
        let RunOptions {
            resources: overlay,
            fallback_resources,
            token,
            total_timeout,
            base_lifecycle,
            metadata,
            fencing_token,
            ..
        } = options;
        let run_base = base_lifecycle.unwrap_or(overlay.is_none());

        #[cfg(feature = "tracing")]
        let workflow_span = self.tracing_span.clone().unwrap_or_else(|| {
            if tracing::enabled!(tracing::Level::INFO) {
                info_span!("workflow_resume", workflow_id = workflow_id.as_ref())
            } else {
                tracing::Span::none()
            }
        });

        let run = async move {
            self.validate_cached()?;
            self.run_with_overlay(
                overlay,
                fallback_resources,
                run_base,
                &metadata,
                ResumeSource::Rows {
                    workflow_id,
                    rows,
                    just_claimed_expired: false,
                    token: token.as_ref(),
                    total_timeout,
                    fencing_token,
                },
            )
            .await
        };
        #[cfg(feature = "tracing")]
        let run = run.instrument(workflow_span);
        run.await
    }

    async fn resume_from_with_input(
        &self,
        workflow_id: Arc<str>,
        input: Option<Vec<u8>>,
        options: RunOptions,
    ) -> Result<TState, CanoError> {
        let RunOptions {
            resources: overlay,
            fallback_resources,
            token,
            total_timeout,
            base_lifecycle,
            metadata,
            fencing_token,
            ..
        } = options;
        let run_base = base_lifecycle.unwrap_or(overlay.is_none());

        #[cfg(feature = "tracing")]
        let workflow_span = self.tracing_span.clone().unwrap_or_else(|| {
            if tracing::enabled!(tracing::Level::INFO) {
                info_span!("workflow_resume", workflow_id = workflow_id.as_ref())
            } else {
                tracing::Span::none()
            }
        });

        let run = async move {
            let store = self.checkpoint_store.clone().ok_or_else(|| {
                CanoError::configuration(
                    "resume_from requires a checkpoint store (call with_checkpoint_store)",
                )
            })?;
            self.validate_cached()?;
            self.run_with_overlay(
                overlay,
                fallback_resources,
                run_base,
                &metadata,
                ResumeSource::Store {
                    workflow_id,
                    store,
                    input,
                    token: token.as_ref(),
                    total_timeout,
                    fencing_token,
                },
            )
            .await
        };
        #[cfg(feature = "tracing")]
        let run = run.instrument(workflow_span);
        run.await
    }

    async fn dispatch_resume_source(
        &self,
        run_res: &Resources,
        src: ResumeSource<'_>,
    ) -> Result<TState, CanoError> {
        match src {
            ResumeSource::Rows {
                workflow_id,
                rows,
                just_claimed_expired,
                token,
                total_timeout,
                fencing_token,
            } => {
                Box::pin(self.execute_resume_from_rows_with(
                    run_res,
                    workflow_id,
                    rows,
                    None,
                    just_claimed_expired,
                    token,
                    total_timeout,
                    fencing_token,
                ))
                .await
            }
            ResumeSource::Store {
                workflow_id,
                store,
                input,
                token,
                total_timeout,
                fencing_token,
            } => {
                Box::pin(self.execute_resume_inner_with(
                    run_res,
                    workflow_id,
                    store,
                    input,
                    token,
                    total_timeout,
                    fencing_token,
                ))
                .await
            }
        }
    }

    async fn run_with_overlay(
        &self,
        overlay: Option<Resources>,
        fallback_resources: Option<Resources>,
        run_base: bool,
        metadata: &std::collections::BTreeMap<String, String>,
        src: ResumeSource<'_>,
    ) -> Result<TState, CanoError> {
        let merged_meta =
            (!metadata.is_empty() || !self.checkpoint_metadata.is_empty()).then(|| {
                let mut merged = self.checkpoint_metadata.clone();
                for (k, v) in metadata {
                    merged.insert(k.clone(), v.clone());
                }
                Arc::new(merged)
            });
        let has_per_run = overlay.is_some();
        let effective = match (overlay, fallback_resources) {
            (Some(per_run), _) => Some(Resources::overlay(&self.resources, per_run)),
            (None, Some(fallback)) => Some(Resources::with_fallback(&self.resources, fallback)),
            (None, None) => None,
        };
        if run_base {
            self.resources.setup_all().await?;
        }
        let base_res = effective.as_ref().unwrap_or(&self.resources);
        let setup_res = if has_per_run {
            base_res.setup_all().await
        } else {
            Ok(())
        };
        let result = match setup_res {
            Ok(()) => {
                let meta_view = merged_meta.as_ref().map(|meta| {
                    base_res.with_run_context(Arc::new(crate::resource::RunContext::with_metadata(
                        None,
                        None,
                        None,
                        Arc::clone(meta),
                    )))
                });
                let run_res = meta_view.as_ref().unwrap_or(base_res);
                let r = self.dispatch_resume_source(run_res, src).await;
                if has_per_run {
                    let td = base_res.teardown_all_result().await;
                    match (r, td) {
                        (Err(e), _) | (Ok(_), Err(e)) => Err(e),
                        (Ok(s), Ok(())) => Ok(s),
                    }
                } else {
                    r
                }
            }
            Err(e) => Err(e),
        };
        if run_base {
            let base_td = self.resources.teardown_all_result().await;
            match (result, base_td) {
                (Err(e), _) | (Ok(_), Err(e)) => Err(e),
                (Ok(s), Ok(())) => Ok(s),
            }
        } else {
            result
        }
    }

    async fn execute_resume_inner(
        &self,
        workflow_id: Arc<str>,
        store: Arc<dyn crate::checkpoint::CheckpointStore>,
        input: Option<Vec<u8>>,
        token: Option<&CancellationToken>,
    ) -> Result<TState, CanoError> {
        self.execute_resume_inner_with(
            &self.resources,
            workflow_id,
            store,
            input,
            token,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_resume_inner_with(
        &self,
        resources: &crate::resource::Resources,
        workflow_id: Arc<str>,
        store: Arc<dyn crate::checkpoint::CheckpointStore>,
        input: Option<Vec<u8>>,
        token: Option<&CancellationToken>,
        total_timeout_override: Option<std::time::Duration>,
        fencing_token: Option<u64>,
    ) -> Result<TState, CanoError> {
        let mut rows = store.load_run(&workflow_id).await.map_err(|e| {
            CanoError::checkpoint_store(format!("load checkpoint run {workflow_id:?}: {e}"))
        })?;
        rows.sort_by_key(|r| r.sequence);
        self.execute_resume_from_rows_with(
            resources,
            workflow_id,
            rows,
            input,
            false,
            token,
            total_timeout_override,
            fencing_token,
        )
        .await
    }

    /// Resume a scheduled workflow directly from preloaded, sequence-sorted
    /// checkpoint rows without repeating resource `setup`/`teardown` (owned by
    /// the scheduler).
    #[cfg(feature = "scheduler")]
    pub(super) async fn resume_scheduled_from_rows(
        &self,
        workflow_id: Arc<str>,
        rows: Vec<CheckpointRow>,
        token: Option<&CancellationToken>,
    ) -> Result<TState, CanoError> {
        self.execute_resume_from_rows_with(
            &self.resources,
            workflow_id,
            rows,
            None,
            false,
            token,
            None,
            None,
        )
        .await
    }

    /// Resume a scheduled workflow with custom resources overlay and optional timeout override.
    #[cfg(feature = "scheduler")]
    pub(super) async fn resume_scheduled_from_rows_with(
        &self,
        resources: &crate::resource::Resources,
        workflow_id: Arc<str>,
        rows: Vec<CheckpointRow>,
        token: Option<&CancellationToken>,
        total_timeout_override: Option<std::time::Duration>,
    ) -> Result<TState, CanoError> {
        let fencing_token = resources
            .run_context()
            .and_then(crate::resource::RunContext::fencing_token);
        self.execute_resume_from_rows_with(
            resources,
            workflow_id,
            rows,
            None,
            false,
            token,
            total_timeout_override,
            fencing_token,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_resume_from_rows_with(
        &self,
        resources: &crate::resource::Resources,
        workflow_id: Arc<str>,
        rows: Vec<CheckpointRow>,
        input: Option<Vec<u8>>,
        just_claimed_expired: bool,
        token: Option<&CancellationToken>,
        total_timeout_override: Option<std::time::Duration>,
        fencing_token: Option<u64>,
    ) -> Result<TState, CanoError> {
        let last = rows.last().ok_or_else(|| {
            CanoError::checkpoint_store(format!(
                "no checkpoint rows for workflow id {workflow_id:?}"
            ))
        })?;
        // Validate the *last* row's version — the one that determines which
        // workflow definition the resume continues against. Older rows in the
        // log may legitimately stamp earlier versions when a workflow was
        // bumped mid-run (e.g. the operator deployed a new version after the
        // last checkpoint of a v0 run was written, then resumed under v1).
        // Rejecting on a per-row scan would refuse exactly the migration
        // scenario `workflow_version` was meant to support; a `tracing::warn!`
        // for older mixed rows keeps the operator informed without aborting.
        if last.workflow_version != self.workflow_version {
            return Err(CanoError::workflow_version_mismatch(
                last.workflow_version,
                self.workflow_version,
            ));
        }
        let resume_state = self.state_from_label(&last.state).ok_or_else(|| {
            CanoError::workflow(format!(
                "checkpoint state {:?} is not a registered or exit state of this workflow",
                last.state
            ))
        })?;
        let mut sequence = last
            .sequence
            .checked_add(1)
            .ok_or_else(|| CanoError::checkpoint_store("checkpoint sequence overflow"))?;
        let resume_sequence = last.sequence;

        // Suspend states: the last row's kind decides whether the run is parked
        // (`Suspended`), has a recorded input whose `resume` did not finish
        // (`ResumeInput`), or is not suspended at all. `check_input` runs before the
        // append so a wrongly typed input never becomes a durable row; an append
        // failure (a concurrent `resume_with` that won) returns without a drain.
        let suspend_task = match self.states.get(&resume_state).map(|s| &s.entry) {
            Some(Entry::Suspend { task, .. }) => Some(task),
            _ => None,
        };
        let just_committed_resume_input = matches!(
            (&last.kind, &suspend_task, &input),
            (RowKind::Suspended, Some(_), Some(_))
        );
        let (resume_input, is_resume_expired): (Option<Vec<u8>>, bool) = match (
            last.kind,
            suspend_task,
            input,
        ) {
            (RowKind::Suspended | RowKind::ResumeInput | RowKind::SuspendExpired, None, _) => {
                return Err(CanoError::workflow(format!(
                    "checkpoint state {:?} has a {:?} row but is not registered as a suspend task",
                    last.state, last.kind
                )));
            }
            (RowKind::Suspended, Some(_), None) => return Ok(resume_state),
            (RowKind::Suspended, Some(task), Some(bytes)) => {
                task.check_input(&bytes)?;
                let mut row =
                    CheckpointRow::new(sequence, last.state.clone(), last.task_id.clone())
                        .with_resume_input(bytes.clone())
                        .with_workflow_version(self.workflow_version);
                row.fencing_token = fencing_token;
                self.append_row(
                    &workflow_id,
                    &mut sequence,
                    row,
                    "resume input",
                    resources.metadata(),
                )
                .await?;
                (Some(bytes), false)
            }
            (RowKind::ResumeInput, Some(_), None) => (
                Some(last.output_blob.clone().ok_or_else(|| {
                    CanoError::checkpoint_store(format!(
                        "resume input row {} of workflow {workflow_id:?} has no payload",
                        last.sequence
                    ))
                })?),
                false,
            ),
            (RowKind::SuspendExpired, Some(_), None) => (None, true),
            (RowKind::ResumeEntry, Some(_), None) => {
                // Recover a pending `ResumeInput` or `SuspendExpired` written before an
                // earlier `resume_from` fencing `ResumeEntry` row.
                let mut found_input = None;
                let mut found_expired = false;
                for r in rows.iter().rev() {
                    match r.kind {
                        RowKind::ResumeInput => {
                            found_input = Some(r.output_blob.clone().ok_or_else(|| {
                                CanoError::checkpoint_store(format!(
                                    "resume input row {} of workflow {workflow_id:?} has no payload",
                                    r.sequence
                                ))
                            })?);
                            break;
                        }
                        RowKind::SuspendExpired => {
                            found_expired = true;
                            break;
                        }
                        RowKind::StateEntry | RowKind::Suspended => break,
                        _ => {}
                    }
                }
                (found_input, found_expired)
            }
            (_, _, Some(_)) => {
                return Err(CanoError::workflow(format!(
                    "workflow {workflow_id:?} is not suspended: last checkpoint row is {:?} at state {:?}",
                    last.kind, last.state
                )));
            }
            (_, _, None) => (None, false),
        };
        let skip_entry_row = just_committed_resume_input || just_claimed_expired;
        let is_resume_reentry = !skip_entry_row;

        // Exit-state short-circuit: the run already reached a terminal exit state
        // before `clear_checkpoint_log` completed. Return immediately after best-effort
        // cleanup without rehydrating the compensation stack or checking `token`, so a
        // cancelled token or transient store-append error can never roll back an
        // already-completed saga. Never short-circuit a mid-rollback run whose
        // `CompensationStarted`/`CompensationClaim`/`Compensated` row happens to carry
        // an exit state label.
        if resume_input.is_none()
            && !is_resume_expired
            && !matches!(
                last.kind,
                RowKind::CompensationStarted | RowKind::CompensationClaim | RowKind::Compensated
            )
            && self.exit_states.contains(&resume_state)
        {
            let started = cfg!(feature = "metrics").then(std::time::Instant::now);
            #[cfg(feature = "tracing")]
            info!(
                workflow_id = %workflow_id,
                resume_state = ?resume_state,
                last_sequence = last.sequence,
                "Workflow already reached exit state; clearing checkpoint log"
            );
            notify_observers(&self.observers, |o| {
                o.on_resume(&workflow_id, last.sequence);
            });
            if !self.observers.is_empty() {
                let label = format!("{resume_state:?}");
                notify_observers(&self.observers, |o| o.on_state_enter(&label));
            }
            if !self.retain_completed_checkpoints {
                self.clear_checkpoint_log_if_head(Some(&workflow_id), Some(last))
                    .await;
            }
            let result = Ok(resume_state);
            self.record_run_outcome(&result, started);
            return result;
        }

        // Resolve checkpoint state labels (the `Debug` rendering of each state)
        // back to a `TState` in O(1). `from_rows` invokes the closure below once
        // per `StateEntry` row; building this index once keeps resume O(states)
        // instead of the O(rows × states) `format!` scan a per-row
        // `state_from_label` would do.
        let label_index: HashMap<String, TState> = self
            .all_states()
            .map(|s| (format!("{s:?}"), s.clone()))
            .collect();

        // Single-pass rehydration. See `RehydratedRun::from_rows` for the
        // walk semantics + F3/F4/F11 warning emission; the multi-pass
        // version this replaced did the same work in five separate filter
        // chains over `rows`.
        let resume_label = last.state.clone();
        let RehydratedRun {
            compensation_stack,
            resume_cursors,
            resume_deadlines,
            prior_transitions,
            prior_transition_count,
            latest_state_snapshot,
            rollback_original_error,
        } = RehydratedRun::<TState>::from_rows(
            &rows,
            &resume_label,
            resume_sequence,
            self.workflow_version,
            &self.observers,
            &workflow_id,
            |label| label_index.get(label).cloned(),
        );

        let board_version = if resources.has_local::<crate::blackboard::DurableBlackboard>()
            && let Ok(board) = resources.get::<crate::blackboard::DurableBlackboard>()
        {
            if let Some(snapshot) = latest_state_snapshot {
                board.restore_snapshot(&snapshot)?
            } else {
                0
            }
        } else {
            0
        };

        // If the log already entered durable rollback, finish draining only the
        // remaining uncompensated entries instead of re-entering forward execution.
        if let Some(orig_msg) = rollback_original_error {
            #[cfg(feature = "metrics")]
            let _active = crate::metrics::WorkflowActiveGuard::new();
            let effective_timeout = total_timeout_override.or(self.total_timeout);
            let started: Option<std::time::Instant> =
                if cfg!(feature = "metrics") || effective_timeout.is_some() {
                    Some(std::time::Instant::now())
                } else {
                    None
                };
            let total_budget = started.zip(effective_timeout);
            let mut merged_meta = self.checkpoint_metadata.clone();
            if let Some(extra) = resources.metadata() {
                merged_meta.extend(extra.iter().map(|(k, v)| (k.clone(), v.clone())));
            }
            let rollback_ctx = Arc::new(
                crate::resource::RunContext::with_metadata(
                    Some(Arc::clone(&workflow_id)),
                    token.cloned(),
                    total_budget,
                    Arc::new(merged_meta),
                )
                .with_fencing_token(fencing_token),
            );
            let rollback_res = resources.with_run_context(rollback_ctx);
            notify_observers(&self.observers, |o| {
                o.on_resume(&workflow_id, last.sequence)
            });
            let result = if compensation_stack.is_empty() {
                let mut claim = CheckpointRow::new(sequence, &resume_label, "")
                    .compensation_claim()
                    .with_workflow_version(self.workflow_version);
                claim.fencing_token = fencing_token;
                let claim_copy = claim.clone();
                if let Err(e) = self
                    .append_row(
                        &workflow_id,
                        &mut sequence,
                        claim,
                        "compensation claim",
                        rollback_res.metadata(),
                    )
                    .await
                {
                    Err(e)
                } else {
                    self.clear_checkpoint_log_if_head(Some(&workflow_id), Some(&claim_copy))
                        .await;
                    Err(CanoError::workflow(orig_msg))
                }
            } else {
                let comp_deadline = effective_timeout.map(|limit| {
                    super::deadline_after(resolve_compensation_deadline(
                        limit,
                        self.compensation_timeout,
                    ))
                });
                self.run_compensations_bounded(
                    &rollback_res,
                    Some(&workflow_id),
                    compensation_stack,
                    CanoError::workflow(orig_msg),
                    comp_deadline,
                    Some((sequence, &resume_label, true)),
                )
                .await
            };
            self.record_run_outcome(&result, started);
            return result;
        }

        #[cfg(feature = "tracing")]
        info!(workflow_id = %workflow_id, resume_state = ?resume_state, last_sequence = last.sequence, compensation_entries = compensation_stack.len(), cursor_states = resume_cursors.len(), "Resuming workflow from checkpoint");
        notify_observers(&self.observers, |o| {
            o.on_resume(&workflow_id, last.sequence)
        });

        // Resources were set up at the top of `resume_from` so a setup
        // failure is surfaced before any rehydration runs — we don't repeat
        // the call here.
        #[cfg(feature = "metrics")]
        let _active = crate::metrics::WorkflowActiveGuard::new();
        let effective_timeout = total_timeout_override.or(self.total_timeout);
        let started: Option<std::time::Instant> =
            if cfg!(feature = "metrics") || effective_timeout.is_some() {
                Some(std::time::Instant::now())
            } else {
                None
            };
        let total_budget = started.zip(effective_timeout);
        let exec = self.execute_workflow_from(
            resources,
            resume_state,
            sequence,
            Some(workflow_id),
            compensation_stack,
            resume_cursors,
            resume_deadlines,
            resume_input,
            is_resume_expired,
            skip_entry_row,
            is_resume_reentry,
            prior_transitions,
            prior_transition_count,
            board_version,
            total_budget,
            token,
            fencing_token,
        );
        // Teardown happens in the outer `resume_from` after this function
        // returns, so this branch only produces the error value and lets
        // the caller clean up. Emit the workflow-run outcome metric here, the
        // same way `run_workflow` does for the forward direction.
        let result = exec.await;
        self.record_run_outcome(&result, started);
        result
    }
}

#[cfg(all(test, feature = "runtime-tokio"))]
mod tests {
    use super::*;
    use crate::resource::Resources;
    use crate::saga;
    use crate::saga::CompensatableTask;
    use crate::task as task_mod;
    use crate::task::{Task, TaskConfig};
    use crate::workflow::test_support::*;
    use crate::workflow::{JoinConfig, JoinStrategy};
    use cano_macros::task;
    use std::borrow::Cow;
    use std::collections::HashMap;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    // ---- Checkpoint / resume ----

    use crate::checkpoint::{CheckpointRow, CheckpointStore};
    use std::sync::Mutex;

    // A task `Output` type whose `Serialize` impl always errors, so the saga
    // adapter cannot persist it and must run `compensate` inline instead. Used by
    // the inline-compensate tests below.
    #[derive(Debug, serde::Deserialize)]
    struct NeverSerialize;
    impl serde::Serialize for NeverSerialize {
        fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("intentional serialize failure"))
        }
    }

    #[tokio::test]
    async fn checkpoint_row_written_for_each_state_entered() {
        let store = Arc::new(InMemoryCheckpointStore::new());
        let workflow = Workflow::bare()
            .register(TestState::Start, SimpleTask::new(TestState::Process))
            .register(TestState::Process, SimpleTask::new(TestState::Complete))
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone())
            .with_workflow_id("run-1");

        assert_eq!(
            workflow.orchestrate(TestState::Start).await.unwrap(),
            TestState::Complete
        );

        // One row per state entered, in order — including the terminal exit state.
        assert_eq!(
            audit_states(&store, "run-1"),
            vec![
                (0, "Start".to_string()),
                (1, "Process".to_string()),
                (2, "Complete".to_string()),
            ]
        );
        let rows = audit_rows(&store, "run-1");
        assert!(
            !rows[0].task_id.is_empty() && !rows[1].task_id.is_empty(),
            "rows for registered states carry the task name"
        );
        assert!(
            rows[2].task_id.is_empty(),
            "the exit state has no task, so its row's task_id is empty"
        );
        // A successful run clears its live log.
        assert!(store.rows("run-1").is_empty());
    }

    #[tokio::test]
    async fn no_checkpoint_store_means_no_rows_and_resume_is_rejected() {
        // A store-free workflow runs exactly as before — nothing to assert beyond
        // "it still works"; the interesting bit is that resume_from refuses.
        let workflow = Workflow::bare()
            .register(TestState::Start, SimpleTask::new(TestState::Complete))
            .add_exit_state(TestState::Complete);
        assert_eq!(
            workflow.orchestrate(TestState::Start).await.unwrap(),
            TestState::Complete
        );
        let err = workflow.resume_from("whatever").await.unwrap_err();
        assert_eq!(err.category(), "configuration");
        assert!(err.message().contains("checkpoint store"));
    }

    #[tokio::test]
    async fn resume_continues_from_last_checkpointed_state() {
        let store = Arc::new(InMemoryCheckpointStore::new());
        // Seed: the run got as far as entering `Process` before "crashing".
        store
            .append("run-2", CheckpointRow::new(0, "Start", ""))
            .await
            .unwrap();
        store
            .append("run-2", CheckpointRow::new(1, "Process", ""))
            .await
            .unwrap();

        let start_task = SimpleTask::new(TestState::Process);
        let process_task = SimpleTask::new(TestState::Complete);
        let (observer, rec) = EventLog::new();
        let workflow = Workflow::bare()
            .register(TestState::Start, start_task.clone())
            .register(TestState::Process, process_task.clone())
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone())
            .with_observer(Arc::new(observer));

        assert_eq!(
            workflow.resume_from("run-2").await.unwrap(),
            TestState::Complete
        );
        assert_eq!(
            start_task.count(),
            0,
            "state before the resume point never runs"
        );
        assert_eq!(
            process_task.count(),
            1,
            "the resumed state's task re-runs once"
        );

        // Continuation appended rows from sequence 2 onward (re-entering `Process`, then `Complete`).
        assert_eq!(
            audit_states(&store, "run-2"),
            vec![
                (0, "Start".to_string()),
                (1, "Process".to_string()),
                (2, "Process".to_string()),
                (3, "Complete".to_string()),
            ]
        );
        assert_eq!(rec.resumes(), vec![("run-2".to_string(), 1)]);
        assert_eq!(
            rec.checkpoints(),
            vec![("run-2".to_string(), 2), ("run-2".to_string(), 3)]
        );
    }

    #[tokio::test]
    async fn resume_from_exit_state_returns_immediately() {
        let store = Arc::new(InMemoryCheckpointStore::new());
        store
            .append("done-run", CheckpointRow::new(0, "Start", ""))
            .await
            .unwrap();
        store
            .append("done-run", CheckpointRow::new(1, "Complete", ""))
            .await
            .unwrap();
        let work = SimpleTask::new(TestState::Complete);
        let workflow = Workflow::bare()
            .register(TestState::Start, work.clone())
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone());

        assert_eq!(
            workflow.resume_from("done-run").await.unwrap(),
            TestState::Complete
        );
        assert_eq!(
            work.count(),
            0,
            "no task runs when resuming into an exit state"
        );
    }

    #[tokio::test]
    async fn split_state_writes_a_single_checkpoint_row() {
        let store = Arc::new(InMemoryCheckpointStore::new());
        let tasks: Vec<SimpleTask> = (0..5)
            .map(|_| SimpleTask::new(TestState::Complete))
            .collect();
        let join_config = JoinConfig::new(JoinStrategy::All, TestState::Complete);
        let workflow = Workflow::bare()
            .register_split(TestState::Start, tasks, join_config)
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone())
            .with_workflow_id("split-run");

        assert_eq!(
            workflow.orchestrate(TestState::Start).await.unwrap(),
            TestState::Complete
        );

        // The 5-way split is one state ⇒ one entry row, not five.
        let rows = audit_rows(&store, "split-run");
        assert_eq!(
            rows.iter().filter(|r| r.state == "Start").count(),
            1,
            "the split state is checkpointed exactly once"
        );
        assert_eq!(
            audit_states(&store, "split-run"),
            vec![(0, "Start".to_string()), (1, "Complete".to_string())]
        );
        assert!(
            rows[0].task_id.is_empty(),
            "a split state's checkpoint row has no single task id"
        );
    }

    #[tokio::test]
    async fn checkpoint_requires_workflow_id_on_orchestrate() {
        let store = Arc::new(InMemoryCheckpointStore::new());
        // Store attached but no workflow id — orchestrate must error at the first checkpoint write.
        let workflow = Workflow::bare()
            .register(TestState::Start, SimpleTask::new(TestState::Complete))
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone());
        let err = workflow.orchestrate(TestState::Start).await.unwrap_err();
        // Errors raised inside `execute_workflow_from` are wrapped with state context;
        // `.inner()` peels one layer back to the underlying checkpoint_store error.
        assert_eq!(err.inner().category(), "checkpoint_store");
        assert!(err.message().contains("workflow id"));
    }

    #[tokio::test]
    async fn resume_unknown_workflow_id_errors() {
        let store = Arc::new(InMemoryCheckpointStore::new());
        let workflow = Workflow::bare()
            .register(TestState::Start, SimpleTask::new(TestState::Complete))
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone());
        let err = workflow.resume_from("never-ran").await.unwrap_err();
        assert_eq!(err.category(), "checkpoint_store");
        assert!(err.message().contains("no checkpoint rows"));
    }

    #[tokio::test]
    async fn resume_with_unrecognized_state_label_errors() {
        let store = Arc::new(InMemoryCheckpointStore::new());
        store
            .append(
                "wrong-defn",
                CheckpointRow::new(0, "NotAStateOfThisWorkflow", ""),
            )
            .await
            .unwrap();
        let workflow = Workflow::bare()
            .register(TestState::Start, SimpleTask::new(TestState::Complete))
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone());
        let err = workflow.resume_from("wrong-defn").await.unwrap_err();
        assert_eq!(err.category(), "workflow");
        assert!(err.message().contains("is not a registered or exit state"));
    }

    // ---- Router checkpoint-skipping ----

    #[tokio::test]
    async fn router_state_produces_no_checkpoint_row_and_sequences_are_dense() {
        // Note: inside the `cano` crate the inherent `#[task::router(state = S)]` form emits
        // `::cano::RouterTask<...>` paths that don't resolve. Use the trait-impl form instead.
        use crate::task::RouterTask;

        struct RouteToWork;

        #[task_mod::router]
        impl RouterTask<TestState> for RouteToWork {
            async fn route(&self, _res: &Resources) -> Result<TestState, CanoError> {
                Ok(TestState::Process)
            }
        }

        let store = Arc::new(InMemoryCheckpointStore::new());
        // One `EventLog` observes both on_state_enter and on_checkpoint, to verify the
        // router fires the former but NOT the latter.
        let (obs, rec) = EventLog::new();

        // Route (router) → Process (single) → Complete (exit)
        let workflow = Workflow::bare()
            .register(TestState::Start, RouteToWork)
            .register(TestState::Process, SimpleTask::new(TestState::Complete))
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone())
            .with_workflow_id("router-run")
            .with_observer(Arc::new(obs));

        assert_eq!(
            workflow.orchestrate(TestState::Start).await.unwrap(),
            TestState::Complete
        );

        // `on_state_enter` fires for ALL states (including the router).
        assert_eq!(
            rec.state_enters(),
            vec!["Start", "Process", "Complete"],
            "on_state_enter fires for every state including the router"
        );

        // No router row: only Process (seq 0) and Complete (seq 1).
        assert_eq!(
            audit_states(&store, "router-run"),
            vec![(0, "Process".to_string()), (1, "Complete".to_string())],
            "router state leaves no checkpoint row; sequences are dense from 0"
        );

        // `on_checkpoint` must not have fired for the Start/router state.
        assert_eq!(
            rec.checkpoints(),
            vec![("router-run".to_string(), 0), ("router-run".to_string(), 1)],
            "on_checkpoint fires only for non-router states"
        );
    }

    #[tokio::test]
    async fn resume_from_skips_router_rows_not_present_in_checkpoint_log() {
        // Seed a run that was interrupted after `Process` (sequence 0). No Route row exists
        // because `Start` was a router state (skipped). `resume_from` should re-enter at
        // `Process` and finish normally.
        use crate::task::RouterTask;

        struct RouteToWork;

        #[task_mod::router]
        impl RouterTask<TestState> for RouteToWork {
            async fn route(&self, _res: &Resources) -> Result<TestState, CanoError> {
                Ok(TestState::Process)
            }
        }

        let store = Arc::new(InMemoryCheckpointStore::new());
        // Only the Process row exists — as if the run crashed right after entering Process
        // (the Start router left no row).
        store
            .append("router-resume", CheckpointRow::new(0, "Process", ""))
            .await
            .unwrap();

        let process_task = SimpleTask::new(TestState::Complete);
        let workflow = Workflow::bare()
            .register(TestState::Start, RouteToWork)
            .register(TestState::Process, process_task.clone())
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone());

        assert_eq!(
            workflow.resume_from("router-resume").await.unwrap(),
            TestState::Complete
        );
        assert_eq!(
            process_task.count(),
            1,
            "Process task re-runs once on resume"
        );
        // Continuation wrote Process (seq 1) and Complete (seq 2).
        assert_eq!(
            audit_states(&store, "router-resume"),
            vec![
                (0, "Process".to_string()),
                (1, "Process".to_string()),
                (2, "Complete".to_string()),
            ]
        );
    }

    // ---- Saga / compensation ----

    // `CompLog` and `CompTask` (with `fail_forward` / `fail_compensate` flags)
    // live in `workflow::test_support` so both the saga unit tests here and
    // the metrics test mod can share them.

    #[tokio::test]
    async fn compensations_run_in_reverse_on_terminal_failure() {
        let log: CompLog = Arc::new(Mutex::new(Vec::new()));
        let workflow = Workflow::bare()
            .register(
                TestState::Start,
                CompTask::ok("A", 1, TestState::Process, &log),
            )
            .register(
                TestState::Process,
                CompTask::ok("B", 2, TestState::Split, &log),
            )
            .register(
                TestState::Split,
                CompTask::ok("C", 3, TestState::Join, &log),
            )
            .register(
                TestState::Join,
                CompTask {
                    name: "D",
                    value: 4,
                    next_state: TestState::Complete,
                    log: log.clone(),
                    fail_forward: true,
                    fail_compensate: false,
                },
            )
            .add_exit_state(TestState::Complete);

        let err = workflow.orchestrate(TestState::Start).await.unwrap_err();
        // Clean rollback → the original failure is surfaced, wrapped with state context.
        assert_eq!(err.inner().category(), "task_execution");
        assert_eq!(err.message(), "D forward failed");
        // A, B, C were compensated in reverse registration order. D failed forward, so it
        // never produced an output and is not on the stack.
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                ("C".to_string(), 3),
                ("B".to_string(), 2),
                ("A".to_string(), 1),
            ]
        );
    }

    #[tokio::test]
    async fn only_compensatable_tasks_are_compensated() {
        let log: CompLog = Arc::new(Mutex::new(Vec::new()));
        let workflow = Workflow::bare()
            .register(
                TestState::Start,
                CompTask::ok("A", 10, TestState::Process, &log),
            )
            // Plain task — produces no compensation-stack entry.
            .register(TestState::Process, SimpleTask::new(TestState::Split))
            .register(
                TestState::Split,
                CompTask::ok("C", 30, TestState::Join, &log),
            )
            .register(
                TestState::Join,
                CompTask {
                    name: "D",
                    value: 40,
                    next_state: TestState::Complete,
                    log: log.clone(),
                    fail_forward: true,
                    fail_compensate: false,
                },
            )
            .add_exit_state(TestState::Complete);

        let err = workflow.orchestrate(TestState::Start).await.unwrap_err();
        assert_eq!(err.message(), "D forward failed");
        // Only the two compensatable tasks rolled back — the plain `Process` task didn't.
        assert_eq!(
            *log.lock().unwrap(),
            vec![("C".to_string(), 30), ("A".to_string(), 10)]
        );
    }

    #[tokio::test]
    async fn compensation_failure_aggregates_errors_and_keeps_going() {
        let log: CompLog = Arc::new(Mutex::new(Vec::new()));
        let workflow = Workflow::bare()
            .register(
                TestState::Start,
                CompTask::ok("A", 1, TestState::Process, &log),
            )
            .register(
                TestState::Process,
                CompTask {
                    name: "B",
                    value: 2,
                    next_state: TestState::Split,
                    log: log.clone(),
                    fail_forward: false,
                    fail_compensate: true, // B's compensate errors
                },
            )
            .register(
                TestState::Split,
                CompTask::ok("C", 3, TestState::Join, &log),
            )
            .register(
                TestState::Join,
                CompTask {
                    name: "D",
                    value: 4,
                    next_state: TestState::Complete,
                    log: log.clone(),
                    fail_forward: true,
                    fail_compensate: false,
                },
            )
            .add_exit_state(TestState::Complete);

        let err = workflow.orchestrate(TestState::Start).await.unwrap_err();
        match err {
            CanoError::CompensationFailed { errors } => {
                // [original (D forward failed, wrapped with state context), B's compensate failure].
                assert_eq!(errors.len(), 2);
                assert_eq!(errors[0].message(), "D forward failed");
                assert!(errors[1].message().contains("B compensate failed"));
            }
            other => panic!("expected CompensationFailed, got {other:?}"),
        }
        // All three compensations ran (C, B, A) even though B's errored.
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                ("C".to_string(), 3),
                ("B".to_string(), 2),
                ("A".to_string(), 1),
            ]
        );
    }

    #[tokio::test]
    async fn compensation_failed_errors_first_is_state_context_wrapped() {
        // S1 (Start, "A") commits a compensation entry; S2 (Process, "B") fails forward;
        // S1's compensate also fails on rollback. The resulting CompensationFailed must have
        // errors[0] = WithStateContext { state = "Process", source = original task failure }
        // and errors[1] = A's compensate failure.
        let log: CompLog = Arc::new(Mutex::new(Vec::new()));
        let workflow = Workflow::bare()
            .register(
                TestState::Start,
                CompTask {
                    name: "A",
                    value: 1,
                    next_state: TestState::Process,
                    log: log.clone(),
                    fail_forward: false,
                    fail_compensate: true,
                },
            )
            .register(
                TestState::Process,
                CompTask {
                    name: "B",
                    value: 2,
                    next_state: TestState::Complete,
                    log: log.clone(),
                    fail_forward: true,
                    fail_compensate: false,
                },
            )
            .add_exit_state(TestState::Complete);

        let err = workflow.orchestrate(TestState::Start).await.unwrap_err();
        match err {
            CanoError::CompensationFailed { errors } => {
                assert!(
                    errors.len() >= 2,
                    "original + at least one comp failure, got {errors:?}"
                );
                match &errors[0] {
                    CanoError::WithStateContext {
                        state,
                        attempt,
                        transitions_so_far,
                        source,
                    } => {
                        assert_eq!(state, "Process");
                        assert_eq!(*attempt, 1);
                        assert_eq!(
                            *transitions_so_far,
                            vec!["Start".to_string(), "Process".to_string()]
                        );
                        assert!(
                            matches!(**source, CanoError::TaskExecution(_)),
                            "expected inner TaskExecution, got {source:?}"
                        );
                    }
                    other => panic!("errors[0] should be WithStateContext, got {other:?}"),
                }
                assert!(errors[1].message().contains("A compensate failed"));
            }
            other => panic!("expected CompensationFailed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn resume_rehydrates_compensation_stack_and_rolls_back() {
        let store = Arc::new(InMemoryCheckpointStore::new());
        let log: CompLog = Arc::new(Mutex::new(Vec::new()));

        // Seed a log as if a previous process: entered Start, ran compensatable A (output 7),
        // entered Process, ran compensatable B (output 8), entered Split — then crashed
        // before C ran.
        store
            .append("saga-run", CheckpointRow::new(0, "Start", "A"))
            .await
            .unwrap();
        store
            .append(
                "saga-run",
                CheckpointRow::new(1, "Start", "A").with_output(serde_json::to_vec(&7u32).unwrap()),
            )
            .await
            .unwrap();
        store
            .append("saga-run", CheckpointRow::new(2, "Process", "B"))
            .await
            .unwrap();
        store
            .append(
                "saga-run",
                CheckpointRow::new(3, "Process", "B")
                    .with_output(serde_json::to_vec(&8u32).unwrap()),
            )
            .await
            .unwrap();
        store
            .append("saga-run", CheckpointRow::new(4, "Split", "C"))
            .await
            .unwrap();

        let workflow = Workflow::bare()
            .register(
                TestState::Start,
                CompTask::ok("A", 7, TestState::Process, &log),
            )
            .register(
                TestState::Process,
                CompTask::ok("B", 8, TestState::Split, &log),
            )
            .register(
                TestState::Split,
                CompTask {
                    name: "C",
                    value: 9,
                    next_state: TestState::Join,
                    log: log.clone(),
                    fail_forward: true, // C fails when re-run on resume
                    fail_compensate: false,
                },
            )
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone());

        let err = workflow.resume_from("saga-run").await.unwrap_err();
        assert_eq!(err.message(), "C forward failed");
        // The rehydrated stack [A=7, B=8] drains in reverse, using the outputs persisted
        // before the crash. C never produced an output (it failed forward).
        assert_eq!(
            *log.lock().unwrap(),
            vec![("B".to_string(), 8), ("A".to_string(), 7)]
        );
    }

    /// Regression test: a `StepCursor` row (which also carries an `output_blob`) must NOT
    /// be mistaken for a `CompensationCompletion` entry during compensation-stack rehydration.
    /// Plain `StateEntry` rows must also be ignored. Only `CompensationCompletion` rows seed
    /// the stack — everything else passes through silently.
    #[tokio::test]
    async fn resume_step_cursor_row_is_not_added_to_compensation_stack() {
        use crate::checkpoint::RowKind;

        let store = Arc::new(InMemoryCheckpointStore::new());
        let log: CompLog = Arc::new(Mutex::new(Vec::new()));

        // Seed a mixed log:
        //  seq 0 — StateEntry for A          (kind = StateEntry,            no output_blob)
        //  seq 1 — CompensationCompletion A  (kind = CompensationCompletion, output = 101)
        //  seq 2 — StateEntry for B          (kind = StateEntry,            no output_blob)
        //  seq 3 — CompensationCompletion B  (kind = CompensationCompletion, output = 202)
        //  seq 4 — StateEntry for C          (kind = StateEntry — the engine always writes
        //                                     this before any other row for the state)
        //  seq 5 — StepCursor for C          (kind = StepCursor,            cursor = [9,9])
        //
        // The highest-sequence row (seq 5) is the resume point → C is the resume state.
        // Rehydration must produce exactly [A=101, B=202] (in that order), not [A, B, StepCursor-C].
        store
            .append("mixed-run", CheckpointRow::new(0, "Start", "A"))
            .await
            .unwrap();
        store
            .append(
                "mixed-run",
                CheckpointRow::new(1, "Start", "A")
                    .with_output(serde_json::to_vec(&101u32).unwrap()),
            )
            .await
            .unwrap();
        store
            .append("mixed-run", CheckpointRow::new(2, "Process", "B"))
            .await
            .unwrap();
        store
            .append(
                "mixed-run",
                CheckpointRow::new(3, "Process", "B")
                    .with_output(serde_json::to_vec(&202u32).unwrap()),
            )
            .await
            .unwrap();
        store
            .append("mixed-run", CheckpointRow::new(4, "Split", "C"))
            .await
            .unwrap();
        // StepCursor row for the Split state — has output_blob but is NOT a CompensationCompletion.
        let cursor_row = CheckpointRow::new(5, "Split", "C").with_cursor(vec![9, 9]);
        assert_eq!(
            cursor_row.kind,
            RowKind::StepCursor,
            "sanity: with_cursor sets RowKind::StepCursor"
        );
        store.append("mixed-run", cursor_row).await.unwrap();

        // C (Split state) is the resume point; configure it to fail forward so the compensation
        // stack drains and we can inspect which entries were rehydrated.
        let workflow = Workflow::bare()
            .register(
                TestState::Start,
                CompTask::ok("A", 101, TestState::Process, &log),
            )
            .register(
                TestState::Process,
                CompTask::ok("B", 202, TestState::Split, &log),
            )
            .register(
                TestState::Split,
                CompTask {
                    name: "C",
                    value: 999,
                    next_state: TestState::Complete,
                    log: log.clone(),
                    fail_forward: true, // C fails when re-run → triggers rollback
                    fail_compensate: false,
                },
            )
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone());

        let err = workflow.resume_from("mixed-run").await.unwrap_err();
        // C failed forward (original error is "C forward failed").
        assert_eq!(err.message(), "C forward failed");

        // Only B and A were in the rehydrated stack (in LIFO order: B first, then A).
        // The StepCursor row for C must NOT appear — and C failed forward so it never
        // pushed its own entry either.
        assert_eq!(
            *log.lock().unwrap(),
            vec![("B".to_string(), 202), ("A".to_string(), 101)],
            "StepCursor and StateEntry rows must not become compensation entries"
        );
    }

    #[test]
    fn re_registering_a_state_drops_the_stale_compensator() {
        let log: CompLog = Arc::new(Mutex::new(Vec::new()));
        // Replacing a compensatable state with a different compensatable task.
        let workflow = Workflow::bare()
            .register(
                TestState::Start,
                CompTask::ok("A", 1, TestState::Process, &log),
            )
            .register(
                TestState::Start,
                CompTask::ok("A2", 2, TestState::Process, &log),
            );
        assert!(
            !workflow.compensators.contains_key("A"),
            "the replaced task's compensator must not linger"
        );
        assert!(workflow.compensators.contains_key("A2"));

        // Replacing a compensatable state with a plain `register` also drops it.
        let workflow = Workflow::bare()
            .register(
                TestState::Start,
                CompTask::ok("B", 1, TestState::Process, &log),
            )
            .register(TestState::Start, SimpleTask::new(TestState::Process));
        assert!(!workflow.compensators.contains_key("B"));
    }

    // ---- hardening: concurrency & high-error scenarios ----

    fn three_state_checkpointed(
        store: Arc<InMemoryCheckpointStore>,
        id: impl Into<Arc<str>>,
    ) -> Workflow<TestState> {
        Workflow::bare()
            .register(TestState::Start, SimpleTask::new(TestState::Process))
            .register(TestState::Process, SimpleTask::new(TestState::Complete))
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store)
            .with_workflow_id(id)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn many_workflows_share_one_store_without_cross_talk() {
        let store = Arc::new(InMemoryCheckpointStore::new());
        const RUNS: usize = 16;

        let mut handles = Vec::new();
        for i in 0..RUNS {
            let s = Arc::clone(&store);
            handles.push(tokio::spawn(async move {
                three_state_checkpointed(s, format!("run-{i}"))
                    .orchestrate(TestState::Start)
                    .await
            }));
        }
        for h in handles {
            assert_eq!(h.await.unwrap().unwrap(), TestState::Complete);
        }

        for i in 0..RUNS {
            let id = format!("run-{i}");
            assert_eq!(
                audit_states(&store, &id),
                vec![
                    (0, "Start".to_string()),
                    (1, "Process".to_string()),
                    (2, "Complete".to_string()),
                ],
                "{id}: exactly its own three rows, in order"
            );
            assert!(
                store.rows(&id).is_empty(),
                "{id}: a successful run clears its live log"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn racing_runs_of_one_id_never_corrupt_and_at_least_one_completes() {
        let store = Arc::new(InMemoryCheckpointStore::new());
        let mut handles = Vec::new();
        for _ in 0..2 {
            let s = Arc::clone(&store);
            handles.push(tokio::spawn(async move {
                three_state_checkpointed(s, "dup")
                    .orchestrate(TestState::Start)
                    .await
            }));
        }
        let mut completed = 0;
        for h in handles {
            match h.await.unwrap() {
                Ok(TestState::Complete) => completed += 1,
                Ok(other) => panic!("unexpected success state {other:?}"),
                // The loser of the seq-0 race fails fast with a conflict, not corruption.
                Err(e) => {
                    assert_eq!(
                        e.inner().category(),
                        "checkpoint_store",
                        "unexpected error: {e}"
                    );
                }
            }
        }
        assert!(
            completed >= 1,
            "whichever run wins sequence 0 must run to completion"
        );
    }

    #[tokio::test]
    async fn fresh_run_over_an_uncleared_log_is_rejected() {
        let store = Arc::new(InMemoryCheckpointStore::new());
        // A previous run that failed left rows behind (no `clear`).
        store
            .append("run", CheckpointRow::new(0, "Start", "SimpleTask"))
            .await
            .unwrap();
        store
            .append("run", CheckpointRow::new(1, "Process", "SimpleTask"))
            .await
            .unwrap();

        let err = three_state_checkpointed(store.clone(), "run")
            .orchestrate(TestState::Start)
            .await
            .unwrap_err();
        assert_eq!(err.inner().category(), "checkpoint_store");
        assert!(err.message().contains("conflict"), "got: {err}");
        // The leftover log is intact — the run can still be resumed.
        assert_eq!(store.rows("run").len(), 2);
    }

    #[tokio::test]
    async fn append_failure_mid_run_rolls_back_and_keeps_the_log() {
        // A store that errors on one specific append (index 2, the `Process` entry) while
        // allowing the subsequent durable `CompensationStarted` fencing row to commit.
        struct FailOnNth {
            inner: InMemoryCheckpointStore,
            fail_index: usize,
            count: std::sync::atomic::AtomicUsize,
        }
        #[cano_macros::checkpoint_store]
        impl CheckpointStore for FailOnNth {
            async fn append(&self, workflow_id: &str, row: CheckpointRow) -> Result<(), CanoError> {
                let idx = self.count.fetch_add(1, Ordering::SeqCst);
                if idx == self.fail_index {
                    return Err(CanoError::checkpoint_store("simulated disk failure"));
                }
                self.inner.append(workflow_id, row).await
            }
            async fn load_run(&self, id: &str) -> Result<Vec<CheckpointRow>, CanoError> {
                self.inner.load_run(id).await
            }
            async fn clear(&self, id: &str) -> Result<(), CanoError> {
                self.inner.clear(id).await
            }
        }

        let log: CompLog = Arc::new(Mutex::new(Vec::new()));
        let store = Arc::new(FailOnNth {
            inner: InMemoryCheckpointStore::new(),
            // Allow: Start entry (0), Start completion (1). Fail on Process entry (2).
            fail_index: 2,
            count: std::sync::atomic::AtomicUsize::new(0),
        });
        let workflow = Workflow::bare()
            .register(
                TestState::Start,
                // A's compensate *also* fails → dirty rollback → log left for manual recovery.
                CompTask {
                    name: "A",
                    value: 1,
                    next_state: TestState::Process,
                    log: log.clone(),
                    fail_forward: false,
                    fail_compensate: true,
                },
            )
            .register(
                TestState::Process,
                CompTask::ok("B", 2, TestState::Complete, &log),
            )
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone())
            .with_workflow_id("disk");

        let err = workflow.orchestrate(TestState::Start).await.unwrap_err();
        match err {
            CanoError::CompensationFailed { errors } => {
                // [the append failure that ended the run (now wrapped with state context),
                // then A's compensate failure].
                assert_eq!(errors[0].inner().category(), "checkpoint_store");
                assert!(errors[1].message().contains("A compensate failed"));
            }
            other => panic!("expected CompensationFailed, got {other:?}"),
        }
        assert_eq!(*log.lock().unwrap(), vec![("A".to_string(), 1)]);
        // B never ran (its checkpoint append is the one that failed). The durable prefix
        // (Start entry + completion + CompensationStarted) is NOT cleared — a dirty
        // rollback leaves it for recovery.
        assert_eq!(store.inner.rows("disk").len(), 3);
    }

    // -- saga hardening --

    /// A compensatable task that succeeds forward (→ `next`, output `value`) and then,
    /// on `compensate`, either panics or hangs forever (the latter bounded by `attempt_timeout`).
    #[derive(Clone)]
    struct CompFault {
        name: &'static str,
        value: u32,
        next: TestState,
        on_compensate: CompFaultKind,
        attempt_timeout: Option<Duration>,
    }
    #[derive(Clone, Copy)]
    enum CompFaultKind {
        Panic,
        Hang,
        /// Sleep for the given duration inside `compensate`, then return `Ok(())`.
        /// Used to exercise the bounded-deadline drain path.
        Sleep(Duration),
    }
    #[saga::task]
    impl CompensatableTask<TestState> for CompFault {
        type Output = u32;
        fn config(&self) -> TaskConfig {
            let cfg = TaskConfig::new();
            match self.attempt_timeout {
                Some(d) => cfg.with_attempt_timeout(d),
                None => cfg,
            }
        }
        fn name(&self) -> Cow<'static, str> {
            Cow::Borrowed(self.name)
        }
        async fn run(&self, _res: &Resources) -> Result<(TestState, u32), CanoError> {
            Ok((self.next.clone(), self.value))
        }
        async fn compensate(&self, _res: &Resources, _output: u32) -> Result<(), CanoError> {
            match self.on_compensate {
                CompFaultKind::Panic => panic!("{} compensate exploded", self.name),
                CompFaultKind::Hang => {
                    std::future::pending::<()>().await;
                    unreachable!()
                }
                CompFaultKind::Sleep(d) => {
                    tokio::time::sleep(d).await;
                    Ok(())
                }
            }
        }
    }

    #[tokio::test]
    async fn panicking_compensator_is_caught_and_the_drain_continues() {
        let log: CompLog = Arc::new(Mutex::new(Vec::new()));
        let workflow = Workflow::bare()
            .register(
                TestState::Start,
                CompTask::ok("A", 1, TestState::Process, &log),
            )
            .register(
                TestState::Process,
                CompFault {
                    name: "B",
                    value: 2,
                    next: TestState::Split,
                    on_compensate: CompFaultKind::Panic,
                    attempt_timeout: None,
                },
            )
            .register(
                TestState::Split,
                CompTask {
                    name: "C",
                    value: 3,
                    next_state: TestState::Complete,
                    log: log.clone(),
                    fail_forward: true,
                    fail_compensate: false,
                },
            )
            .add_exit_state(TestState::Complete);

        let err = workflow.orchestrate(TestState::Start).await.unwrap_err();
        match err {
            CanoError::CompensationFailed { errors } => {
                assert_eq!(errors[0].message(), "C forward failed");
                assert!(
                    errors[1..].iter().any(|e| e.message().contains("panicked")),
                    "the caught panic must be one of the collected errors: {errors:?}"
                );
            }
            other => panic!("expected CompensationFailed, got {other:?}"),
        }
        // The drain didn't stop at B's panic — A was still compensated.
        assert_eq!(*log.lock().unwrap(), vec![("A".to_string(), 1)]);
    }

    #[tokio::test]
    async fn hanging_compensator_is_bounded_by_attempt_timeout() {
        let log: CompLog = Arc::new(Mutex::new(Vec::new()));
        let workflow = Workflow::bare()
            .register(
                TestState::Start,
                CompTask::ok("A", 1, TestState::Process, &log),
            )
            .register(
                TestState::Process,
                CompFault {
                    name: "H",
                    value: 2,
                    next: TestState::Split,
                    on_compensate: CompFaultKind::Hang,
                    attempt_timeout: Some(Duration::from_millis(50)),
                },
            )
            .register(
                TestState::Split,
                CompTask {
                    name: "C",
                    value: 3,
                    next_state: TestState::Complete,
                    log: log.clone(),
                    fail_forward: true,
                    fail_compensate: false,
                },
            )
            .add_exit_state(TestState::Complete);

        let started = std::time::Instant::now();
        let err = workflow.orchestrate(TestState::Start).await.unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "a hanging compensator must be bounded, not block the drain forever"
        );
        match err {
            CanoError::CompensationFailed { errors } => {
                assert_eq!(errors[0].message(), "C forward failed");
                assert!(
                    errors[1..]
                        .iter()
                        .any(|e| matches!(e, CanoError::Timeout(_))),
                    "H's compensate must time out: {errors:?}"
                );
            }
            other => panic!("expected CompensationFailed, got {other:?}"),
        }
        // A (registered before H) was still compensated after H timed out.
        assert_eq!(*log.lock().unwrap(), vec![("A".to_string(), 1)]);
    }

    #[tokio::test]
    async fn run_compensations_bounded_aborts_slow_compensations_and_reports_them() {
        // Drive `run_compensations_bounded` directly. Build a workflow with two compensators
        // (Fast + Slow), hand-craft the compensation stack with serialized outputs, and pass
        // a 50ms deadline. Slow sleeps ~1s in `compensate` — the deadline must abort it and
        // surface a `CompensationFailed` whose collected errors mention the compensation
        // deadline. The drain must NOT block on Slow for the full second.
        let log: CompLog = Arc::new(Mutex::new(Vec::new()));
        let workflow = Workflow::bare()
            .register(
                TestState::Start,
                CompTask::ok("Fast", 1, TestState::Process, &log),
            )
            .register(
                TestState::Process,
                CompFault {
                    name: "Slow",
                    value: 2,
                    next: TestState::Complete,
                    on_compensate: CompFaultKind::Sleep(Duration::from_secs(1)),
                    attempt_timeout: None,
                },
            )
            .add_exit_state(TestState::Complete);

        // Hand-build the stack: Fast registered first, Slow registered second, so a LIFO
        // drain pops Slow first.
        let stack = vec![
            CompensationEntry {
                task_id: Arc::from("Fast"),
                output_blob: serde_json::to_vec(&1u32).unwrap(),
                completion_sequence: None,
            },
            CompensationEntry {
                task_id: Arc::from("Slow"),
                output_blob: serde_json::to_vec(&2u32).unwrap(),
                completion_sequence: None,
            },
        ];
        let original = CanoError::task_execution("forward boom");

        let started = std::time::Instant::now();
        let res = Resources::new();
        let result = workflow
            .run_compensations_bounded(
                &res,
                None,
                stack,
                original,
                Some(tokio::time::Instant::now() + Duration::from_millis(50)),
                None,
            )
            .await;
        assert!(
            started.elapsed() < Duration::from_millis(800),
            "bounded drain must abort Slow well under its 1s sleep"
        );

        let err = result.unwrap_err();
        match err {
            CanoError::CompensationFailed { errors } => {
                assert_eq!(errors[0].message(), "forward boom");
                assert!(
                    errors[1..]
                        .iter()
                        .any(|e| e.message().contains("compensation deadline")),
                    "at least one error must mention the compensation deadline: {errors:?}"
                );
            }
            other => panic!("expected CompensationFailed, got {other:?}"),
        }
        // Fast was registered before Slow on the stack. With a 50ms deadline that's already
        // elapsed by the time the second iteration starts, Fast is also aborted — and even
        // if it managed to squeak through, the test passes as long as Slow surfaced a
        // deadline error. We only assert the deadline-error shape above.
    }

    #[tokio::test]
    async fn pre_dispatch_failure_honors_bounded_compensation_deadline() {
        // Regression for F1: previously, pre-dispatch failure arms (missing
        // workflow id, checkpoint append failure, missing handler,
        // compensation-completion append failure) called the *unbounded*
        // `run_compensations`, silently bypassing `with_compensation_timeout`
        // even when `with_total_timeout` was set. A long-running compensator
        // could blow past the user's configured wall-clock cap. Every
        // drain entry point now routes through `drain_for_budget` and
        // honors the bounded budget consistently.

        // No-op compensator that sleeps long enough to *exceed* the
        // bounded comp deadline. Without the fix this would block the
        // whole drain; with the fix it is aborted by `tokio::time::timeout_at`.
        #[derive(Clone)]
        struct SlowCompensate {
            log: CompLog,
            name: &'static str,
            value: u32,
            next_state: TestState,
        }
        #[saga::task]
        impl CompensatableTask<TestState> for SlowCompensate {
            type Output = u32;

            fn name(&self) -> Cow<'static, str> {
                Cow::Borrowed(self.name)
            }
            async fn run(&self, _res: &Resources) -> Result<(TestState, u32), CanoError> {
                Ok((self.next_state.clone(), self.value))
            }
            async fn compensate(&self, _res: &Resources, output: u32) -> Result<(), CanoError> {
                tokio::time::sleep(Duration::from_secs(1)).await;
                self.log
                    .lock()
                    .unwrap()
                    .push((self.name.to_string(), output));
                Ok(())
            }
        }

        let log: CompLog = Arc::new(Mutex::new(Vec::new()));
        // Build a workflow whose dispatch reaches `Process` and then finds
        // no registered handler for it — triggering the pre-dispatch
        // "no task registered" arm. Before the fix this called the
        // unbounded drain.
        let workflow = Workflow::bare()
            .with_total_timeout(Duration::from_secs(10))
            .with_compensation_timeout(Duration::from_millis(50))
            .register(
                TestState::Start,
                SlowCompensate {
                    log: log.clone(),
                    name: "A",
                    value: 1,
                    next_state: TestState::Process,
                },
            )
            // `Process` deliberately has no registered task — its dispatch
            // hits the "no task registered" arm at execution.rs.
            .add_exit_state(TestState::Complete);

        let started = std::time::Instant::now();
        let err = workflow.orchestrate(TestState::Start).await.unwrap_err();
        let elapsed = started.elapsed();

        // With the bounded drain (50ms cap) the test finishes well under
        // SlowCompensate's 1s sleep. Without the fix this would have taken
        // ~1s as the unbounded drain awaits the compensator's full sleep.
        assert!(
            elapsed < Duration::from_millis(500),
            "bounded compensation timeout must bound the drain even on pre-dispatch failures; took {elapsed:?}"
        );
        // The surfaced error should carry the deadline summary among the
        // collected compensation errors.
        match err {
            CanoError::CompensationFailed { errors } => {
                assert!(
                    errors
                        .iter()
                        .any(|e| e.message().contains("compensation deadline")
                            || e.message().contains("exceeded compensation")),
                    "expected a deadline-related error in the compensation failure, got: {errors:?}"
                );
            }
            other => panic!("expected CompensationFailed, got: {other:?}"),
        }
        // SlowCompensate's compensate body was aborted before reaching the
        // log push — proving the bounded drain dropped the future.
        assert!(
            log.lock().unwrap().is_empty(),
            "compensate body must have been aborted before completion: {:?}",
            log.lock().unwrap()
        );
    }

    #[tokio::test]
    async fn run_compensations_bounded_preserves_blobs_when_deadline_already_elapsed() {
        // Regression for F2: the pre-iteration deadline check used to drop the
        // just-popped entry on the floor (`break` after a generic "N entries
        // left unprocessed" string) — silently discarding the persisted
        // `output_blob` operators need for manual rollback. The popped entry
        // and every remaining one must now be preserved as
        // `OrphanedCompensation` errors carrying the blob.
        let log: CompLog = Arc::new(Mutex::new(Vec::new()));
        let workflow = Workflow::bare()
            .register(
                TestState::Start,
                CompTask::ok("A", 1, TestState::Process, &log),
            )
            .register(
                TestState::Process,
                CompTask::ok("B", 2, TestState::Complete, &log),
            )
            .add_exit_state(TestState::Complete);

        let stack = vec![
            CompensationEntry {
                task_id: Arc::from("A"),
                output_blob: serde_json::to_vec(&111u32).unwrap(),
                completion_sequence: None,
            },
            CompensationEntry {
                task_id: Arc::from("B"),
                output_blob: serde_json::to_vec(&222u32).unwrap(),
                completion_sequence: None,
            },
        ];
        let original = CanoError::task_execution("forward boom");
        // Deadline already in the past — the very first iteration trips it.
        let already_elapsed = tokio::time::Instant::now() - Duration::from_millis(1);
        let res = Resources::new();
        let result = workflow
            .run_compensations_bounded(&res, None, stack, original, Some(already_elapsed), None)
            .await;
        let err = result.unwrap_err();
        let errors = match err {
            CanoError::CompensationFailed { errors } => errors,
            other => panic!("expected CompensationFailed, got {other:?}"),
        };
        // errors[0] = original failure. The middle errors[1..n-1] must be
        // OrphanedCompensation entries (one per stack entry, both preserving
        // their blob). The final error is the timeout summary.
        assert_eq!(errors[0].message(), "forward boom");
        let blobs: Vec<(String, Vec<u8>)> = errors
            .iter()
            .filter_map(|e| match e {
                CanoError::OrphanedCompensation {
                    task_id,
                    output_blob,
                } => Some((task_id.to_string(), output_blob.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            blobs.len(),
            2,
            "both stack entries must be surfaced as OrphanedCompensation (got: {errors:?})"
        );
        // LIFO drain → B popped first, then A. Both blobs must carry the
        // correct serialized payload so an operator can decode and manually
        // undo the side effect.
        let by_id: HashMap<String, Vec<u8>> = blobs.into_iter().collect();
        assert_eq!(by_id["B"], serde_json::to_vec(&222u32).unwrap());
        assert_eq!(by_id["A"], serde_json::to_vec(&111u32).unwrap());
        assert!(
            errors
                .iter()
                .any(|e| e.message().contains("compensation deadline")),
            "summary timeout error must still be present: {errors:?}"
        );
        // No compensator should have actually run — deadline tripped on the
        // first pop, both entries were preserved without running compensate.
        assert!(log.lock().unwrap().is_empty());
    }

    #[test]
    fn resolve_compensation_deadline_uses_override_when_set() {
        use crate::workflow::compensation::resolve_compensation_deadline;
        let d =
            resolve_compensation_deadline(Duration::from_secs(60), Some(Duration::from_secs(7)));
        assert_eq!(d, Duration::from_secs(7));
    }

    #[test]
    fn resolve_compensation_deadline_caps_at_thirty_seconds() {
        use crate::workflow::compensation::resolve_compensation_deadline;
        let d = resolve_compensation_deadline(Duration::from_secs(120), None);
        assert_eq!(d, Duration::from_secs(30));
    }

    #[test]
    fn resolve_compensation_deadline_uses_half_remaining() {
        use crate::workflow::compensation::resolve_compensation_deadline;
        let d = resolve_compensation_deadline(Duration::from_secs(10), None);
        assert_eq!(d, Duration::from_secs(5));
    }

    #[test]
    fn resolve_compensation_deadline_zero_total_limit_yields_zero() {
        // A pathological `with_total_timeout(0)` collapses the drain budget to
        // zero — every compensator times out immediately. Callers must set
        // `with_compensation_timeout` explicitly to opt back into a grace period.
        use crate::workflow::compensation::resolve_compensation_deadline;
        let d = resolve_compensation_deadline(Duration::from_secs(0), None);
        assert_eq!(d, Duration::from_secs(0));
    }

    #[tokio::test]
    async fn double_compensate_on_resume_is_avoided() {
        let store = Arc::new(InMemoryCheckpointStore::new());
        let log: CompLog = Arc::new(Mutex::new(Vec::new()));

        // Seed a log that crashed *after* B's completion row but *before* the next state's
        // entry row — so `Process` (B) is the resume point and re-runs.
        store
            .append("crash-after-b", CheckpointRow::new(0, "Start", "A"))
            .await
            .unwrap();
        store
            .append(
                "crash-after-b",
                CheckpointRow::new(1, "Start", "A").with_output(serde_json::to_vec(&1u32).unwrap()),
            )
            .await
            .unwrap();
        store
            .append("crash-after-b", CheckpointRow::new(2, "Process", "B"))
            .await
            .unwrap();
        store
            .append(
                "crash-after-b",
                CheckpointRow::new(3, "Process", "B")
                    .with_output(serde_json::to_vec(&2u32).unwrap()),
            )
            .await
            .unwrap();

        let workflow = Workflow::bare()
            .register(
                TestState::Start,
                CompTask::ok("A", 1, TestState::Process, &log),
            )
            .register(
                TestState::Process,
                CompTask::ok("B", 2, TestState::Split, &log),
            )
            .register(
                TestState::Split,
                CompTask {
                    name: "C",
                    value: 3,
                    next_state: TestState::Complete,
                    log: log.clone(),
                    fail_forward: true,
                    fail_compensate: false,
                },
            )
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone());

        let err = workflow.resume_from("crash-after-b").await.unwrap_err();
        assert_eq!(err.message(), "C forward failed");
        // B re-ran on resume and re-pushed its entry; the persisted B-completion row at the
        // resume point must NOT be replayed too, or B would compensate twice. Expect exactly
        // one B compensation, then A's (rehydrated).
        assert_eq!(
            *log.lock().unwrap(),
            vec![("B".to_string(), 2), ("A".to_string(), 1)],
            "B compensated exactly once"
        );
    }

    #[tokio::test]
    async fn resume_from_honors_total_timeout() {
        // `resume_from` must thread `total_timeout` into the FSM loop the same way the
        // forward `run`/`orchestrate` path does. Without it, a slow resumed task would
        // run to completion regardless of the configured budget.
        let store = Arc::new(InMemoryCheckpointStore::new());
        // Seed: run got as far as entering `Process` before crashing — resume re-runs Process.
        store
            .append("resume-budget", CheckpointRow::new(0, "Process", ""))
            .await
            .unwrap();

        // SlowProcess sleeps well past the total budget so the only way the test passes
        // is if the engine-level timeout fires.
        #[derive(Clone)]
        struct SlowProcess;
        #[task]
        impl Task<TestState> for SlowProcess {
            async fn run(&self) -> Result<TestState, CanoError> {
                tokio::time::sleep(Duration::from_millis(500)).await;
                Ok(TestState::Complete)
            }
        }

        let (obs, rec) = EventLog::new();

        let workflow = Workflow::bare()
            .with_total_timeout(Duration::from_millis(40))
            .with_observer(Arc::new(obs))
            .register(TestState::Start, SimpleTask::new(TestState::Process))
            .register(TestState::Process, SlowProcess)
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone());

        let started = std::time::Instant::now();
        let err = workflow.resume_from("resume-budget").await.unwrap_err();
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_millis(300),
            "resume_from should not wait for the slow task: {elapsed:?}"
        );

        assert!(
            matches!(err.inner(), CanoError::WorkflowTimeout { .. }),
            "got: {err}"
        );

        let events = rec.timeouts();
        assert_eq!(events.len(), 1, "on_workflow_timeout should fire once");
        let (elapsed_hook, limit_hook) = events[0];
        assert_eq!(limit_hook, Duration::from_millis(40));
        assert!(elapsed_hook >= limit_hook);
    }

    // ---- Cross-model interoperability ----

    /// Chain all four processing models (router → poll → batch → stepped → done)
    /// in one workflow and assert:
    ///
    /// 1. The workflow completes at `Done`.
    /// 2. The `Route` router state never writes a `CheckpointRow` (router rows are skipped).
    /// 3. Sequence numbers are dense — no gap where `Route` would have been.
    /// 4. `Wait`, `Crunch`, `Grind` (entry + cursor rows), and `Done` each appear in the
    ///    audit log under `RowKind::StateEntry` / `RowKind::StepCursor`.
    #[tokio::test]
    async fn cross_model_chain_router_poll_batch_stepped_interop() {
        use crate::PollOutcome;
        use crate::checkpoint::RowKind;
        use crate::task::{BatchTask, PollTask, RouterTask, StepOutcome, SteppedTask};
        use serde::{Deserialize, Serialize};
        use std::sync::atomic::AtomicU32;

        // --- local state enum ---
        #[derive(Debug, Clone, PartialEq, Eq, Hash)]
        enum TourStage {
            Route,
            Wait,
            Crunch,
            Grind,
            Done,
        }

        // --- Route (RouterTask) ---
        // Reads nothing meaningful, unconditionally routes to Wait.
        struct TourRouter;

        #[task_mod::router]
        impl RouterTask<TourStage> for TourRouter {
            async fn route(&self, _res: &Resources) -> Result<TourStage, CanoError> {
                Ok(TourStage::Wait)
            }
        }

        // --- Wait (PollTask) ---
        // Shares an AtomicU32. Returns Ready after 2 polls (counter becomes ≥ 2).
        struct TourPoller {
            counter: Arc<AtomicU32>,
        }

        #[task_mod::poll]
        impl PollTask<TourStage> for TourPoller {
            async fn poll(&self, _res: &Resources) -> Result<PollOutcome<TourStage>, CanoError> {
                let n = self.counter.fetch_add(1, Ordering::Relaxed) + 1;
                if n >= 2 {
                    Ok(PollOutcome::Ready(TourStage::Crunch))
                } else {
                    Ok(PollOutcome::Pending { delay_ms: 0 })
                }
            }
        }

        // --- Crunch (BatchTask) ---
        // Fan-out over [1,2,3]: each item → item * item. finish sums them.
        struct TourBatch;

        #[task_mod::batch]
        impl BatchTask<TourStage> for TourBatch {
            type Item = u32;
            type ItemOutput = u32;

            fn concurrency(&self) -> usize {
                4
            }
            async fn load(&self, _res: &Resources) -> Result<Vec<u32>, CanoError> {
                Ok(vec![1, 2, 3])
            }
            async fn process_item(&self, item: &u32) -> Result<u32, CanoError> {
                Ok(item * item)
            }
            async fn finish(
                &self,
                _res: &Resources,
                outputs: Vec<Result<u32, CanoError>>,
            ) -> Result<TourStage, CanoError> {
                let sum: u32 = outputs.into_iter().filter_map(|r| r.ok()).sum();
                assert_eq!(sum, 1 + 4 + 9, "1²+2²+3² = 14");
                Ok(TourStage::Grind)
            }
        }

        // --- Grind (SteppedTask) ---
        // Counts 0 → 3 (3 steps total: More(1), More(2), More(3), Done).
        struct TourStepper;

        #[derive(Clone, Serialize, Deserialize)]
        struct GrindCursor(u32);

        #[task_mod::stepped]
        impl SteppedTask<TourStage> for TourStepper {
            type Cursor = GrindCursor;

            async fn step(
                &self,
                _res: &Resources,
                cursor: Option<GrindCursor>,
            ) -> Result<StepOutcome<GrindCursor, TourStage>, CanoError> {
                let n = cursor.map(|c| c.0).unwrap_or(0);
                if n >= 3 {
                    Ok(StepOutcome::Done(TourStage::Done))
                } else {
                    Ok(StepOutcome::More(GrindCursor(n + 1)))
                }
            }
        }

        // --- build workflow ---
        let store = Arc::new(InMemoryCheckpointStore::new());
        let poll_counter = Arc::new(AtomicU32::new(0));

        let workflow = Workflow::bare()
            .register(TourStage::Route, TourRouter)
            .register(
                TourStage::Wait,
                TourPoller {
                    counter: Arc::clone(&poll_counter),
                },
            )
            .register(TourStage::Crunch, TourBatch)
            .register(TourStage::Grind, TourStepper)
            .add_exit_state(TourStage::Done)
            .with_checkpoint_store(store.clone())
            .with_workflow_id("tour-interop");

        let result = workflow.orchestrate(TourStage::Route).await.unwrap();
        assert_eq!(result, TourStage::Done);

        // --- assertions on the audit log ---
        let audit = audit_rows(&store, "tour-interop");

        // (1) No row whose state label is "Route" (the router skips the checkpoint).
        assert!(
            audit.iter().all(|r| r.state != "Route"),
            "router state must leave no checkpoint row; got: {audit:?}"
        );

        // (2) Sequence numbers are dense from 0 (no gap where Route would have been).
        for (idx, row) in audit.iter().enumerate() {
            assert_eq!(
                row.sequence, idx as u64,
                "sequence gap at index {idx}: got {} expected {idx}",
                row.sequence
            );
        }

        // (3) The StateEntry rows, in order, must be: Wait, Crunch, Grind, Done.
        let state_entry_states: Vec<&str> = audit
            .iter()
            .filter(|r| r.kind == RowKind::StateEntry)
            .map(|r| r.state.as_str())
            .collect();
        assert_eq!(
            state_entry_states,
            vec!["Wait", "Crunch", "Grind", "Done"],
            "StateEntry rows must cover all non-router states in order"
        );

        // (4) At least one StepCursor row exists for Grind.
        assert!(
            audit
                .iter()
                .any(|r| r.kind == RowKind::StepCursor && r.state == "Grind"),
            "Grind stepped task must produce at least one StepCursor row"
        );
    }

    #[tokio::test]
    async fn resume_then_advance_then_fail_rolls_back_mixed_outputs_and_clears() {
        let store = Arc::new(InMemoryCheckpointStore::new());
        let log: CompLog = Arc::new(Mutex::new(Vec::new()));

        // Crash mid-A (entry written, no completion) — A is the resume point and re-runs.
        store
            .append("mid-a", CheckpointRow::new(0, "Start", "A"))
            .await
            .unwrap();

        let workflow = Workflow::bare()
            .register(
                TestState::Start,
                CompTask::ok("A", 11, TestState::Process, &log),
            )
            .register(
                TestState::Process,
                CompTask::ok("B", 22, TestState::Split, &log),
            )
            .register(
                TestState::Split,
                CompTask {
                    name: "C",
                    value: 33,
                    next_state: TestState::Complete,
                    log: log.clone(),
                    fail_forward: true,
                    fail_compensate: false,
                },
            )
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone());

        let err = workflow.resume_from("mid-a").await.unwrap_err();
        assert_eq!(err.message(), "C forward failed");
        // A re-ran (fresh output 11), B ran (22), C failed → drain B then A.
        assert_eq!(
            *log.lock().unwrap(),
            vec![("B".to_string(), 22), ("A".to_string(), 11)]
        );
        // Clean rollback ⇒ the recovery log is cleared.
        assert!(store.rows("mid-a").is_empty());
    }

    #[tokio::test]
    async fn empty_compensation_stack_failure_keeps_the_log_for_resume() {
        // A plain, retry-free failing task — nothing ever lands on the compensation stack.
        #[derive(Clone)]
        struct FailFast;
        #[task]
        impl Task<TestState> for FailFast {
            async fn run(&self) -> Result<TestState, CanoError> {
                Err(CanoError::task_execution("boom"))
            }
        }

        let store = Arc::new(InMemoryCheckpointStore::new());
        let workflow = Workflow::bare()
            .register(TestState::Start, FailFast)
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone())
            .with_workflow_id("nope");
        let err = workflow.orchestrate(TestState::Start).await.unwrap_err();
        assert_eq!(err.inner().category(), "task_execution");
        // The Start checkpoint row is kept (empty stack ⇒ original error, no `clear`) —
        // so the run can still be resumed.
        assert_eq!(store.rows("nope").len(), 1);
    }

    #[tokio::test]
    async fn deep_compensation_stack_drains_all_in_reverse() {
        const N: u32 = 60;
        let log = Arc::new(Mutex::new(Vec::<u32>::new()));

        #[derive(Clone)]
        struct NumComp {
            idx: u32,
            fail: bool,
            log: Arc<Mutex<Vec<u32>>>,
        }
        #[saga::task]
        impl CompensatableTask<u32> for NumComp {
            type Output = u32;

            fn name(&self) -> Cow<'static, str> {
                Cow::Owned(format!("n{}", self.idx))
            }
            async fn run(&self, _res: &Resources) -> Result<(u32, u32), CanoError> {
                if self.fail {
                    return Err(CanoError::task_execution(format!("n{} failed", self.idx)));
                }
                Ok((self.idx + 1, self.idx))
            }
            async fn compensate(&self, _res: &Resources, output: u32) -> Result<(), CanoError> {
                self.log.lock().unwrap().push(output);
                Ok(())
            }
        }

        let mut workflow = Workflow::<u32>::bare().add_exit_state(N);
        for i in 0..N {
            workflow = workflow.register(
                i,
                NumComp {
                    idx: i,
                    fail: i == N - 1,
                    log: Arc::clone(&log),
                },
            );
        }

        let err = workflow.orchestrate(0).await.unwrap_err();
        assert_eq!(err.message(), format!("n{} failed", N - 1));
        // States 0..N-1 succeeded forward (the last one failed), so 0..N-1 compensate in reverse.
        let expected: Vec<u32> = (0..N - 1).rev().collect();
        assert_eq!(*log.lock().unwrap(), expected);
    }

    #[tokio::test]
    async fn failure_at_every_step_compensates_exactly_the_completed_prefix() {
        // For each possible failure point k in 0..=N (k == N means "no failure"), the run
        // either completes (k == N) or rolls back states 0..k in reverse, cleanly.
        const N: u32 = 5;

        #[derive(Clone)]
        struct Step {
            idx: u32,
            fail_at: u32,
            log: Arc<Mutex<Vec<u32>>>,
        }
        #[saga::task]
        impl CompensatableTask<u32> for Step {
            type Output = u32;

            fn name(&self) -> Cow<'static, str> {
                Cow::Owned(format!("s{}", self.idx))
            }
            async fn run(&self, _res: &Resources) -> Result<(u32, u32), CanoError> {
                if self.idx == self.fail_at {
                    return Err(CanoError::task_execution(format!("s{} failed", self.idx)));
                }
                Ok((self.idx + 1, self.idx))
            }
            async fn compensate(&self, _res: &Resources, output: u32) -> Result<(), CanoError> {
                self.log.lock().unwrap().push(output);
                Ok(())
            }
        }

        for fail_at in 0..=N {
            let log = Arc::new(Mutex::new(Vec::<u32>::new()));
            let mut workflow = Workflow::<u32>::bare().add_exit_state(N);
            for i in 0..N {
                workflow = workflow.register(
                    i,
                    Step {
                        idx: i,
                        fail_at,
                        log: Arc::clone(&log),
                    },
                );
            }
            let result = workflow.orchestrate(0).await;
            if fail_at == N {
                assert_eq!(result.unwrap(), N, "no failure ⇒ run completes");
                assert!(
                    log.lock().unwrap().is_empty(),
                    "completed run compensates nothing"
                );
            } else {
                let err = result.unwrap_err();
                assert_eq!(err.message(), format!("s{fail_at} failed"));
                let expected: Vec<u32> = (0..fail_at).rev().collect();
                assert_eq!(
                    *log.lock().unwrap(),
                    expected,
                    "fail at {fail_at}: states 0..{fail_at} compensate in reverse"
                );
            }
        }
    }

    // ---- SteppedTask with checkpoint store ----

    use crate::checkpoint::RowKind;
    use crate::task::stepped::{StepOutcome, SteppedTask};
    use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};

    /// A counting stepper: each step increments the cursor by 1 until it hits `target`.
    struct CountStepper {
        target: u32,
        /// Counts how many `step` calls were made (for retry/resume assertions).
        calls: Arc<AtomicU32>,
    }

    impl CountStepper {
        fn new(target: u32) -> (Self, Arc<AtomicU32>) {
            let calls = Arc::new(AtomicU32::new(0));
            (
                Self {
                    target,
                    calls: Arc::clone(&calls),
                },
                calls,
            )
        }
    }

    #[task_mod::stepped]
    impl SteppedTask<TestState> for CountStepper {
        type Cursor = u32;

        async fn step(
            &self,
            _res: &Resources,
            cursor: Option<u32>,
        ) -> Result<StepOutcome<u32, TestState>, CanoError> {
            self.calls.fetch_add(1, AtomicOrdering::Relaxed);
            let n = cursor.unwrap_or(0) + 1;
            if n >= self.target {
                Ok(StepOutcome::Done(TestState::Complete))
            } else {
                Ok(StepOutcome::More(n))
            }
        }
    }

    #[tokio::test]
    async fn stepped_forward_run_writes_cursor_rows_and_clears_on_success() {
        let store = Arc::new(InMemoryCheckpointStore::new());
        let (stepper, calls) = CountStepper::new(4); // steps: None→1, 1→2, 2→3, 3→Done

        let workflow = Workflow::bare()
            .register(TestState::Start, stepper)
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone())
            .with_workflow_id("step-fwd");

        assert_eq!(
            workflow.orchestrate(TestState::Start).await.unwrap(),
            TestState::Complete
        );
        assert_eq!(calls.load(AtomicOrdering::Relaxed), 4);

        // Audit: Start (seq 0), cursor 1 (seq 1), cursor 2 (seq 2), cursor 3 (seq 3),
        // Complete (seq 4). Live rows must be empty on success.
        let audit = audit_rows(&store, "step-fwd");
        assert_eq!(audit.len(), 5, "start + 3 cursors + exit = 5 rows");
        assert_eq!(audit[0].kind, RowKind::StateEntry);
        assert_eq!(audit[0].state, "Start");
        assert_eq!(audit[1].kind, RowKind::StepCursor);
        assert_eq!(audit[2].kind, RowKind::StepCursor);
        assert_eq!(audit[3].kind, RowKind::StepCursor);
        assert_eq!(audit[4].kind, RowKind::StateEntry);
        assert_eq!(audit[4].state, "Complete");
        // cursor values are serde_json-encoded u32 bytes
        assert_eq!(
            serde_json::from_slice::<u32>(audit[1].output_blob.as_ref().unwrap()).unwrap(),
            1
        );
        assert_eq!(
            serde_json::from_slice::<u32>(audit[3].output_blob.as_ref().unwrap()).unwrap(),
            3
        );
        assert!(
            store.rows("step-fwd").is_empty(),
            "live log cleared on success"
        );
    }

    #[tokio::test]
    async fn stepped_resume_continues_from_last_cursor() {
        let store = Arc::new(InMemoryCheckpointStore::new());

        // Seed: the run had entered Start (seq 0), written cursor=1 (seq 1), cursor=2 (seq 2),
        // then crashed. Resume should start from cursor=2, not from None.
        store
            .append(
                "step-resume",
                CheckpointRow::new(0, "Start", "CountStepper"),
            )
            .await
            .unwrap();
        store
            .append(
                "step-resume",
                CheckpointRow::new(1, "Start", "CountStepper")
                    .with_cursor(serde_json::to_vec(&1u32).unwrap()),
            )
            .await
            .unwrap();
        store
            .append(
                "step-resume",
                CheckpointRow::new(2, "Start", "CountStepper")
                    .with_cursor(serde_json::to_vec(&2u32).unwrap()),
            )
            .await
            .unwrap();

        // target=4 → steps: cursor=2→3, 3→Done (only 2 more calls, not 4).
        let (stepper, calls) = CountStepper::new(4);

        let workflow = Workflow::bare()
            .register(TestState::Start, stepper)
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone());

        assert_eq!(
            workflow.resume_from("step-resume").await.unwrap(),
            TestState::Complete
        );
        // Only 2 step calls: cursor=2→More(3), cursor=3→Done.
        assert_eq!(
            calls.load(AtomicOrdering::Relaxed),
            2,
            "resumed run must not restart from None"
        );
    }

    #[tokio::test]
    async fn stepped_sequences_are_dense_after_cursors() {
        // Verify that cursor rows consume sequence numbers and subsequent state rows
        // (e.g. the exit state) continue at the right sequence.
        let store = Arc::new(InMemoryCheckpointStore::new());
        let (stepper, _) = CountStepper::new(3); // 2 cursor rows (1 and 2), then Done

        let workflow = Workflow::bare()
            .register(TestState::Start, stepper)
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone())
            .with_workflow_id("dense");

        workflow.orchestrate(TestState::Start).await.unwrap();

        let audit = audit_rows(&store, "dense");
        // seq 0: Start (StateEntry), seq 1: cursor=1, seq 2: cursor=2, seq 3: Complete (exit)
        assert_eq!(audit[0].sequence, 0);
        assert_eq!(audit[1].sequence, 1);
        assert_eq!(audit[2].sequence, 2);
        assert_eq!(audit[3].sequence, 3);
        for (i, row) in audit.iter().enumerate() {
            assert_eq!(
                row.sequence, i as u64,
                "sequences must be contiguous, gap at {i}"
            );
        }
    }

    #[tokio::test]
    async fn stepped_resume_without_cursor_rows_restarts_from_none() {
        // If the run crashed before any cursor was persisted (only the StateEntry row exists),
        // resume should start from None (same as a fresh run).
        let store = Arc::new(InMemoryCheckpointStore::new());
        store
            .append(
                "step-fresh-resume",
                CheckpointRow::new(0, "Start", "CountStepper"),
            )
            .await
            .unwrap();

        let (stepper, calls) = CountStepper::new(3); // needs 2 successful steps

        let workflow = Workflow::bare()
            .register(TestState::Start, stepper)
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone());

        assert_eq!(
            workflow.resume_from("step-fresh-resume").await.unwrap(),
            TestState::Complete
        );
        // Full 2 steps: None→1, 1→2, 2→Done = 3 calls
        assert_eq!(calls.load(AtomicOrdering::Relaxed), 3);
    }

    #[tokio::test]
    async fn stepped_no_store_path_unchanged() {
        // Without a checkpoint store a stepped task writes no rows.
        let (stepper, calls) = CountStepper::new(3);

        let result = Workflow::bare()
            .register(TestState::Start, stepper)
            .add_exit_state(TestState::Complete)
            .orchestrate(TestState::Start)
            .await
            .unwrap();
        assert_eq!(result, TestState::Complete);
        assert_eq!(calls.load(AtomicOrdering::Relaxed), 3);
    }

    #[tokio::test]
    async fn stepped_cursor_rows_do_not_become_compensation_entries() {
        // Verifies the existing regression test still passes with the full engine path
        // (StepCursor rows from a stepped task must not pollute the compensation stack).
        let store = Arc::new(InMemoryCheckpointStore::new());
        let log: CompLog = Arc::new(Mutex::new(Vec::new()));

        // Seed: A (compensatable, seq 0+1), Process StateEntry (seq 2 — the engine
        // always writes one before any other row for the state), cursor for the
        // stepped state (seq 3), then crash.
        store
            .append("mixed-stepped", CheckpointRow::new(0, "Start", "A"))
            .await
            .unwrap();
        store
            .append(
                "mixed-stepped",
                CheckpointRow::new(1, "Start", "A")
                    .with_output(serde_json::to_vec(&42u32).unwrap()),
            )
            .await
            .unwrap();
        store
            .append(
                "mixed-stepped",
                CheckpointRow::new(2, "Process", "CountStepper"),
            )
            .await
            .unwrap();
        store
            .append(
                "mixed-stepped",
                CheckpointRow::new(3, "Process", "CountStepper")
                    .with_cursor(serde_json::to_vec(&1u32).unwrap()),
            )
            .await
            .unwrap();

        // Process is a Stepped state; it's the resume point. Make the stepper fail so
        // the compensation stack (rehydrated A) drains and we can inspect it.
        struct FailingStepper;
        #[task_mod::stepped]
        impl SteppedTask<TestState> for FailingStepper {
            type Cursor = u32;

            async fn step(
                &self,
                _res: &Resources,
                _cursor: Option<u32>,
            ) -> Result<StepOutcome<u32, TestState>, CanoError> {
                Err(CanoError::task_execution("stepper failed"))
            }
        }

        let workflow = Workflow::bare()
            .register(
                TestState::Start,
                CompTask::ok("A", 42, TestState::Process, &log),
            )
            .register(TestState::Process, FailingStepper)
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone());

        let err = workflow.resume_from("mixed-stepped").await.unwrap_err();
        assert_eq!(err.message(), "stepper failed");
        // A must have been compensated with value 42 from the rehydrated stack.
        assert_eq!(
            *log.lock().unwrap(),
            vec![("A".to_string(), 42u32)],
            "StepCursor row must not become a compensation entry"
        );
    }

    #[tokio::test]
    async fn workflow_version_is_stamped_on_every_appended_row() {
        let store = Arc::new(InMemoryCheckpointStore::new());
        let workflow = Workflow::bare()
            .register(TestState::Start, SimpleTask::new(TestState::Process))
            .register(TestState::Process, SimpleTask::new(TestState::Complete))
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone())
            .with_workflow_id("ver-run")
            .with_workflow_version(7);
        workflow.orchestrate(TestState::Start).await.unwrap();
        let rows = audit_rows(&store, "ver-run");
        assert!(rows.iter().all(|r| r.workflow_version == 7));
        assert!(!rows.is_empty(), "expected at least one appended row");
    }

    #[tokio::test]
    async fn resume_from_rejects_workflow_version_mismatch() {
        let store = Arc::new(InMemoryCheckpointStore::new());
        store
            .append(
                "ver-mismatch",
                CheckpointRow::new(0, "Start", "").with_workflow_version(1),
            )
            .await
            .unwrap();
        let workflow = Workflow::bare()
            .register(TestState::Start, SimpleTask::new(TestState::Complete))
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone())
            .with_workflow_version(2);
        let err = workflow.resume_from("ver-mismatch").await.unwrap_err();
        assert_eq!(err, CanoError::workflow_version_mismatch(1, 2));
    }

    #[tokio::test]
    async fn resume_from_falls_back_when_no_state_entry_for_resume_label() {
        // Regression for F4: a strict `.ok_or_else(...)` requirement on a
        // `StateEntry` row for the resume label refused to resume legitimate
        // logs whose StateEntry was lost (corrupted backend, coalesced
        // writes, older schema). The resume should still succeed when there
        // are still rehydrate-able earlier rows; the rehydrated path is
        // best-effort, so missing it is not a fatal corruption.
        let store = Arc::new(InMemoryCheckpointStore::new());
        // Only a single `StepCursor` row exists for the resume state — no
        // leading `StateEntry`. Previously this configuration was rejected.
        store
            .append(
                "wf-no-se",
                CheckpointRow::new(0, "Start", "S")
                    .with_cursor(b"cursor".to_vec())
                    .with_workflow_version(0),
            )
            .await
            .unwrap();
        let workflow = Workflow::bare()
            .register(TestState::Start, SimpleTask::new(TestState::Complete))
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone());
        let out = workflow
            .resume_from("wf-no-se")
            .await
            .expect("resume should fall back instead of refusing on missing StateEntry");
        assert_eq!(out, TestState::Complete);
    }

    #[tokio::test]
    async fn resume_from_accepts_mixed_version_log_when_last_row_matches() {
        // Regression for F3: previously the per-row version check refused any
        // mid-run version bump — exactly the scenario `with_workflow_version`
        // was meant to support. A log with older v0 rows plus a newer v1 row
        // at the tail must now resume cleanly; the only authoritative version
        // is the latest one, since that determines which workflow definition
        // continues. Older rows just inform the rehydrated path.
        let store = Arc::new(InMemoryCheckpointStore::new());
        // Older rows under workflow_version=0.
        store
            .append(
                "mixed-ver",
                CheckpointRow::new(0, "Start", "S").with_workflow_version(0),
            )
            .await
            .unwrap();
        // Final row stamped with the new workflow_version=1 — this is what
        // we resume from.
        store
            .append(
                "mixed-ver",
                CheckpointRow::new(1, "Process", "P").with_workflow_version(1),
            )
            .await
            .unwrap();
        let workflow = Workflow::bare()
            .register(TestState::Start, SimpleTask::new(TestState::Process))
            .register(TestState::Process, SimpleTask::new(TestState::Complete))
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone())
            .with_workflow_version(1);
        let out = workflow
            .resume_from("mixed-ver")
            .await
            .expect("mixed-version log with matching tail must resume cleanly");
        assert_eq!(out, TestState::Complete);
    }

    // A backend that violates the `load_run` ascending-by-sequence contract.
    // Used only to verify the engine's defensive sort.
    #[derive(Default)]
    struct UnsortedStore(InMemoryCheckpointStore);

    #[cano_macros::checkpoint_store]
    impl CheckpointStore for UnsortedStore {
        async fn append(&self, workflow_id: &str, row: CheckpointRow) -> Result<(), CanoError> {
            self.0.append(workflow_id, row).await
        }
        async fn load_run(&self, workflow_id: &str) -> Result<Vec<CheckpointRow>, CanoError> {
            // Deliberately return rows in REVERSE sequence order.
            let mut rows = self.0.load_run(workflow_id).await?;
            rows.reverse();
            Ok(rows)
        }
        async fn clear(&self, workflow_id: &str) -> Result<(), CanoError> {
            self.0.clear(workflow_id).await
        }
    }

    #[tokio::test]
    async fn resume_from_sorts_unsorted_load_run_results() {
        // A backend that returns rows out of order must not corrupt the LIFO
        // compensation drain. The trait contract requires ascending-by-sequence,
        // but the engine sorts defensively in `resume_from` so a buggy custom
        // store can't silently invert the rollback order.
        let log: CompLog = Arc::new(Mutex::new(Vec::new()));
        let store = Arc::new(UnsortedStore::default());
        // Build a log with three compensatable completions, then a final
        // StateEntry that fails the resumed task (forcing a drain).
        store
            .append(
                "unsorted",
                CheckpointRow::new(0, "Start", "A").with_workflow_version(0),
            )
            .await
            .unwrap();
        store
            .append(
                "unsorted",
                CheckpointRow::new(1, "Start", "A")
                    .with_output(serde_json::to_vec(&1u32).unwrap())
                    .with_workflow_version(0),
            )
            .await
            .unwrap();
        store
            .append(
                "unsorted",
                CheckpointRow::new(2, "Process", "B").with_workflow_version(0),
            )
            .await
            .unwrap();
        store
            .append(
                "unsorted",
                CheckpointRow::new(3, "Process", "B")
                    .with_output(serde_json::to_vec(&2u32).unwrap())
                    .with_workflow_version(0),
            )
            .await
            .unwrap();
        store
            .append(
                "unsorted",
                CheckpointRow::new(4, "Error", "FailFast").with_workflow_version(0),
            )
            .await
            .unwrap();

        let workflow = Workflow::bare()
            .register(
                TestState::Start,
                CompTask::ok("A", 1, TestState::Process, &log),
            )
            .register(
                TestState::Process,
                CompTask::ok("B", 2, TestState::Error, &log),
            )
            .register(TestState::Error, FailTask::new(true))
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone());

        let _ = workflow.resume_from("unsorted").await.unwrap_err();
        // LIFO drain: B compensates first (output 2), then A (output 1).
        // Without the engine-side sort, the rehydrated stack would have been
        // built in reverse and `A` would have compensated before `B`.
        assert_eq!(
            *log.lock().unwrap(),
            vec![("B".to_string(), 2u32), ("A".to_string(), 1u32)],
        );
    }

    #[tokio::test]
    async fn compensation_attempt_timeout_drops_compensate_future_mid_await() {
        // The compensation drain bounds each `compensate()` with
        // `attempt_timeout` via `tokio::time::timeout`. When it fires the
        // in-flight future is dropped — work past the await point does NOT
        // run. The drain records the timeout and moves on; the timed-out
        // compensator is NOT retried. This pins the documented cancellation
        // contract on `CompensatableTask::compensate`.
        use std::sync::atomic::{AtomicBool, Ordering};

        #[derive(Clone)]
        struct HangingCompensator {
            began: Arc<AtomicBool>,
            finished: Arc<AtomicBool>,
        }
        #[saga::task]
        impl CompensatableTask<TestState> for HangingCompensator {
            type Output = u32;
            fn config(&self) -> TaskConfig {
                TaskConfig::new().with_attempt_timeout(Duration::from_millis(30))
            }
            fn name(&self) -> Cow<'static, str> {
                Cow::Borrowed("HangingCompensator")
            }
            async fn run(&self, _res: &Resources) -> Result<(TestState, u32), CanoError> {
                Ok((TestState::Process, 1))
            }
            async fn compensate(&self, _res: &Resources, _o: u32) -> Result<(), CanoError> {
                self.began.store(true, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(500)).await;
                self.finished.store(true, Ordering::SeqCst);
                Ok(())
            }
        }

        let began = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let workflow = Workflow::bare()
            .register(
                TestState::Start,
                HangingCompensator {
                    began: began.clone(),
                    finished: finished.clone(),
                },
            )
            // A forward state that fails to trigger the drain.
            .register(TestState::Process, FailTask::new(true))
            .add_exit_state(TestState::Complete);

        let err = workflow.orchestrate(TestState::Start).await.unwrap_err();
        // The drain ran compensate (it started) but timed out before finishing.
        assert!(began.load(Ordering::SeqCst), "compensate must have started");
        assert!(
            !finished.load(Ordering::SeqCst),
            "compensate future MUST be dropped at attempt_timeout — finished must NOT be set"
        );
        // The drain surfaces a CompensationFailed with the compensator timeout in errors.
        match err {
            CanoError::CompensationFailed { errors } => {
                let timeout_present = errors.iter().any(|e| {
                    let msg = e.message();
                    msg.contains("attempt_timeout") || msg.contains("compensation deadline")
                });
                assert!(timeout_present, "expected timeout error in: {errors:?}");
            }
            other => panic!("expected CompensationFailed, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn attempt_timeout_drops_task_future_mid_await() {
        // `tokio::time::timeout` cancels the in-flight task body. A task that
        // begins side-effect work then yields gets its future dropped — the
        // side effect's "after" handler does NOT run. This pins the
        // documented cancellation contract on `with_attempt_timeout` so a
        // regression that quietly switches to a cancellation-safe wrapper
        // would be caught.
        use std::sync::atomic::{AtomicBool, Ordering};

        #[derive(Clone)]
        struct YieldingTask {
            started: Arc<AtomicBool>,
            finished: Arc<AtomicBool>,
        }
        #[crate::task]
        impl Task<TestState> for YieldingTask {
            fn config(&self) -> TaskConfig {
                TaskConfig::new().with_attempt_timeout(Duration::from_millis(30))
            }
            async fn run(&self) -> Result<TestState, CanoError> {
                self.started.store(true, Ordering::SeqCst);
                // Yield well past the attempt_timeout — the future is dropped
                // here and the `finished` flip below never executes.
                tokio::time::sleep(Duration::from_millis(500)).await;
                self.finished.store(true, Ordering::SeqCst);
                Ok(TestState::Complete)
            }
        }

        let started = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let workflow = Workflow::bare()
            .register(
                TestState::Start,
                YieldingTask {
                    started: started.clone(),
                    finished: finished.clone(),
                },
            )
            .add_exit_state(TestState::Complete);

        let err = workflow.orchestrate(TestState::Start).await.unwrap_err();
        assert!(
            started.load(Ordering::SeqCst),
            "task body must have started"
        );
        assert!(
            !finished.load(Ordering::SeqCst),
            "task future MUST be dropped mid-await — finished flag must NOT be set"
        );
        assert_eq!(err.inner().category(), "timeout");
    }

    #[tokio::test]
    async fn compensatable_panic_after_commit_does_not_push_entry() {
        // The saga safety rule says compensatable tasks must not commit side
        // effects before returning `Ok((next, output))`. This pins what
        // happens when the rule is violated — a panic mid-task surfaces as a
        // failure but no compensation entry was ever pushed, so the side
        // effect leaks. Future work that auto-recovers from mid-task panics
        // must explicitly update this expectation.
        use std::sync::atomic::{AtomicBool, Ordering};

        #[derive(Clone)]
        struct LeakyTask {
            committed: Arc<AtomicBool>,
            compensated: Arc<AtomicBool>,
        }
        #[saga::task]
        impl CompensatableTask<TestState> for LeakyTask {
            type Output = u32;

            fn name(&self) -> Cow<'static, str> {
                Cow::Borrowed("LeakyTask")
            }
            async fn run(&self, _res: &Resources) -> Result<(TestState, u32), CanoError> {
                // Simulate the contract violation: commit FIRST, panic SECOND.
                self.committed.store(true, Ordering::SeqCst);
                panic!("commit happened, never reached Ok");
            }
            async fn compensate(&self, _res: &Resources, _o: u32) -> Result<(), CanoError> {
                self.compensated.store(true, Ordering::SeqCst);
                Ok(())
            }
        }

        let committed = Arc::new(AtomicBool::new(false));
        let compensated = Arc::new(AtomicBool::new(false));
        let workflow = Workflow::bare()
            .register(
                TestState::Start,
                LeakyTask {
                    committed: committed.clone(),
                    compensated: compensated.clone(),
                },
            )
            .add_exit_state(TestState::Complete);

        let err = workflow.orchestrate(TestState::Start).await.unwrap_err();
        assert!(
            committed.load(Ordering::SeqCst),
            "commit must have happened"
        );
        // Documented behavior: the contract violation produces an uncompensated leak.
        // The engine catches the panic and surfaces it, but does NOT call compensate.
        assert!(
            !compensated.load(Ordering::SeqCst),
            "compensate must NOT run when commit happens before Ok((state, output)) returns — \
             this pins the documented saga safety contract; a future fix that auto-compensates \
             panic-mid-commit must explicitly update this test"
        );
        assert!(err.message().contains("panic"), "got: {err}");
    }

    #[tokio::test]
    async fn checkpoint_clear_failure_fires_observer_hook() {
        // A `clear` failure on the success path is best-effort by design and
        // does not turn a successful run into an error — but the failure must
        // still be observable, otherwise a stranded log would later block a
        // fresh run with a duplicate-sequence error. The
        // `on_checkpoint_clear_failed` hook surfaces it through the standard
        // observer pipeline.

        // A store that succeeds on append but always errors on clear.
        struct ClearFailsStore(InMemoryCheckpointStore);
        #[cano_macros::checkpoint_store]
        impl CheckpointStore for ClearFailsStore {
            async fn append(&self, workflow_id: &str, row: CheckpointRow) -> Result<(), CanoError> {
                self.0.append(workflow_id, row).await
            }
            async fn load_run(&self, workflow_id: &str) -> Result<Vec<CheckpointRow>, CanoError> {
                self.0.load_run(workflow_id).await
            }
            async fn clear(&self, _workflow_id: &str) -> Result<(), CanoError> {
                Err(CanoError::checkpoint_store("clear deliberately fails"))
            }
        }

        let store = Arc::new(ClearFailsStore(InMemoryCheckpointStore::new()));
        let (obs, rec) = EventLog::new();

        let workflow = Workflow::bare()
            .register(TestState::Start, SimpleTask::new(TestState::Complete))
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone())
            .with_workflow_id("clear-test")
            .with_observer(Arc::new(obs));

        // Successful run that triggers the clear-on-success path.
        workflow.orchestrate(TestState::Start).await.unwrap();

        let calls = rec.clear_failures();
        assert_eq!(calls.len(), 1, "expected one clear-failure event");
        assert_eq!(calls[0].0, "clear-test");
        assert!(
            calls[0].1.contains("clear deliberately fails"),
            "got: {}",
            calls[0].1
        );
    }

    #[tokio::test]
    async fn inline_compensate_runs_to_completion_ignoring_attempt_timeout() {
        // Regression for F7: previously the inline-compensate path applied the
        // task's `attempt_timeout` to its compensate future. Because that
        // future has already consumed the typed `output` value, dropping it
        // mid-await destroyed `output` with no recovery path (the compensation
        // entry was never persisted on this path — it runs before the FSM
        // pushes anything onto the stack). The fix removes the timeout: the
        // inline compensate runs to completion and the operator gets a
        // coherent rollback, bounded by the workflow-level total timeout if
        // they want a wall-clock cap.
        #[derive(Clone)]
        struct CountingCompensate {
            ran: Arc<std::sync::atomic::AtomicBool>,
        }
        #[saga::task]
        impl CompensatableTask<TestState> for CountingCompensate {
            type Output = NeverSerialize;
            fn config(&self) -> TaskConfig {
                // Configure a per-attempt timeout that USED to cancel inline
                // compensate. The fix is that compensate ignores it.
                TaskConfig::new().with_attempt_timeout(Duration::from_millis(30))
            }
            async fn run(
                &self,
                _res: &Resources,
            ) -> Result<(TestState, NeverSerialize), CanoError> {
                Ok((TestState::Complete, NeverSerialize))
            }
            async fn compensate(
                &self,
                _res: &Resources,
                _o: NeverSerialize,
            ) -> Result<(), CanoError> {
                // Sleep well past the configured `attempt_timeout` to prove
                // it isn't applied to the inline path. ~80ms keeps the test
                // fast while exceeding the 30ms attempt_timeout 2x.
                tokio::time::sleep(Duration::from_millis(80)).await;
                self.ran.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
        }

        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let workflow = Workflow::bare()
            .register(TestState::Start, CountingCompensate { ran: ran.clone() })
            .add_exit_state(TestState::Complete);

        let started = std::time::Instant::now();
        let err = workflow.orchestrate(TestState::Start).await.unwrap_err();
        let elapsed = started.elapsed();
        assert!(
            ran.load(std::sync::atomic::Ordering::SeqCst),
            "compensate must run to completion despite attempt_timeout"
        );
        assert!(
            elapsed >= Duration::from_millis(70),
            "compensate slept ~80ms; orchestrate elapsed should reflect that, got {elapsed:?}"
        );
        // Surfaces the original serialize error (compensate succeeded). The
        // pre-fix path would have surfaced `CompensationFailed` because the
        // attempt_timeout fired before compensate finished.
        assert!(
            err.message().contains("serialize"),
            "inline compensate ran cleanly; surfaced error should be the original serialize_err, got: {err}"
        );
    }

    #[tokio::test]
    async fn inline_compensate_catches_panic_and_preserves_original_error() {
        // A panicking `compensate` called inline must not abort the workflow,
        // and must NOT lose the serialize_err that explains why the inline
        // path triggered.
        #[derive(Clone)]
        struct PanickyCompensate;
        #[saga::task]
        impl CompensatableTask<TestState> for PanickyCompensate {
            type Output = NeverSerialize;

            async fn run(
                &self,
                _res: &Resources,
            ) -> Result<(TestState, NeverSerialize), CanoError> {
                Ok((TestState::Complete, NeverSerialize))
            }
            async fn compensate(
                &self,
                _res: &Resources,
                _o: NeverSerialize,
            ) -> Result<(), CanoError> {
                panic!("compensate boom");
            }
        }

        let workflow = Workflow::bare()
            .register(TestState::Start, PanickyCompensate)
            .add_exit_state(TestState::Complete);

        let err = workflow.orchestrate(TestState::Start).await.unwrap_err();
        match err.inner() {
            CanoError::CompensationFailed { errors } => {
                assert!(
                    errors.iter().any(|e| e.message().contains("serialize")),
                    "serialize_err must be preserved: {errors:?}"
                );
                assert!(
                    errors.iter().any(|e| e.message().contains("panic")),
                    "panic must surface alongside serialize_err: {errors:?}"
                );
            }
            other => panic!("expected CompensationFailed, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn inline_compensate_failure_wraps_errors_0_in_with_state_context() {
        // Regression for F6: when the saga adapter falls back to
        // `run_inline_compensate` (Split return or non-serializable Output)
        // and the inline compensate ALSO fails, the resulting
        // `CompensationFailed` was previously surfaced with a bare
        // `TaskExecution` at `errors[0]` — violating the documented
        // invariant that "errors[0] is the original failure as wrapped by
        // the FSM in WithStateContext". The constructor now wraps
        // `errors[0]` so the invariant holds regardless of which path
        // produced the aggregate.
        #[derive(Clone)]
        struct InlineFailingCompensate;
        #[saga::task]
        impl CompensatableTask<TestState> for InlineFailingCompensate {
            type Output = NeverSerialize;

            async fn run(
                &self,
                _res: &Resources,
            ) -> Result<(TestState, NeverSerialize), CanoError> {
                Ok((TestState::Complete, NeverSerialize))
            }
            async fn compensate(
                &self,
                _res: &Resources,
                _o: NeverSerialize,
            ) -> Result<(), CanoError> {
                Err(CanoError::task_execution("compensate failed too"))
            }
        }

        let workflow = Workflow::bare()
            .register(TestState::Start, InlineFailingCompensate)
            .add_exit_state(TestState::Complete);
        let err = workflow.orchestrate(TestState::Start).await.unwrap_err();
        let errors = match err {
            CanoError::CompensationFailed { errors } => errors,
            other => panic!("expected CompensationFailed, got: {other:?}"),
        };
        assert_eq!(errors.len(), 2, "got: {errors:?}");
        match &errors[0] {
            CanoError::WithStateContext {
                state,
                attempt: _,
                transitions_so_far,
                source,
            } => {
                assert_eq!(state, "Start");
                assert!(transitions_so_far.contains(&"Start".to_string()));
                assert!(
                    source.message().contains("serialize"),
                    "wrapped source must still surface the serialize error: {source:?}"
                );
            }
            other => panic!(
                "errors[0] must be WithStateContext per the documented invariant; got: {other:?}"
            ),
        }
        // errors[1] is the inline-compensate failure — left bare, since the
        // wrap only annotates the original failure that triggered rollback.
        assert!(
            errors[1].message().contains("compensate failed too"),
            "errors[1] should still be the compensate failure: {:?}",
            errors[1]
        );
    }

    #[tokio::test]
    async fn compensation_failed_constructor_flattens_nested() {
        // The constructor flattens nested CompensationFailed so the drain
        // never produces a `CompensationFailed { errors: [CompensationFailed { ... }, ...] }`.
        let nested = CanoError::compensation_failed(vec![
            CanoError::task_execution("a"),
            CanoError::task_execution("b"),
        ]);
        let outer = CanoError::compensation_failed(vec![nested, CanoError::task_execution("c")]);
        match outer {
            CanoError::CompensationFailed { errors } => {
                assert_eq!(errors.len(), 3);
                assert_eq!(errors[0].message(), "a");
                assert_eq!(errors[1].message(), "b");
                assert_eq!(errors[2].message(), "c");
            }
            other => panic!("expected CompensationFailed, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn compensatable_serialize_failure_runs_inline_compensate() {
        // When the adapter cannot serialize `Output` into a checkpoint blob,
        // the forward `run` has already executed and any committed side effect
        // is on the wire. The adapter therefore calls `compensate(output)`
        // inline with the typed value before surfacing the failure, so the
        // rollback still happens even when persistence isn't possible.
        type SideEffect = Arc<Mutex<Vec<&'static str>>>;

        #[derive(Clone)]
        struct LeakyCharge {
            log: SideEffect,
        }
        #[saga::task]
        impl CompensatableTask<TestState> for LeakyCharge {
            type Output = NeverSerialize;

            fn name(&self) -> Cow<'static, str> {
                Cow::Borrowed("LeakyCharge")
            }
            async fn run(
                &self,
                _res: &Resources,
            ) -> Result<(TestState, NeverSerialize), CanoError> {
                // Simulated commit of an external side effect.
                self.log.lock().unwrap().push("charged");
                Ok((TestState::Complete, NeverSerialize))
            }
            async fn compensate(
                &self,
                _res: &Resources,
                _output: NeverSerialize,
            ) -> Result<(), CanoError> {
                self.log.lock().unwrap().push("refunded");
                Ok(())
            }
        }

        let log: SideEffect = Arc::new(Mutex::new(Vec::new()));
        let workflow = Workflow::bare()
            .register(TestState::Start, LeakyCharge { log: log.clone() })
            .add_exit_state(TestState::Complete);

        let err = workflow.orchestrate(TestState::Start).await.unwrap_err();
        // The serialize error is what surfaces (wrapped with state context).
        assert!(err.message().contains("serialize"), "got: {err}");

        // Crucial: compensate ran inline — the side effect is undone even
        // though it could not be persisted for crash-recovery rollback.
        assert_eq!(
            *log.lock().unwrap(),
            vec!["charged", "refunded"],
            "compensate must run inline when serialize fails"
        );
    }

    #[tokio::test]
    async fn resume_from_setup_failure_leaves_checkpoint_log_untouched() {
        // `setup_all` runs before any rehydration work, so a setup failure
        // surfaces the resource error without firing `on_resume` and without
        // silently dropping the rehydratable compensation stack.
        use crate::resource::{Resource, Resources};
        use std::sync::atomic::{AtomicBool, Ordering};

        struct FailingResource {
            triggered: Arc<AtomicBool>,
        }
        #[crate::resource]
        impl Resource for FailingResource {
            async fn setup(&self) -> Result<(), CanoError> {
                self.triggered.store(true, Ordering::SeqCst);
                Err(CanoError::generic("db unavailable"))
            }
        }

        let log: CompLog = Arc::new(Mutex::new(Vec::new()));
        let store = Arc::new(InMemoryCheckpointStore::new());
        // Pre-existing CompCompletion row so there's something to rehydrate.
        store
            .append(
                "f3",
                CheckpointRow::new(0, "Start", "A").with_workflow_version(0),
            )
            .await
            .unwrap();
        store
            .append(
                "f3",
                CheckpointRow::new(1, "Start", "A")
                    .with_output(serde_json::to_vec(&1u32).unwrap())
                    .with_workflow_version(0),
            )
            .await
            .unwrap();
        store
            .append(
                "f3",
                CheckpointRow::new(2, "Process", "B").with_workflow_version(0),
            )
            .await
            .unwrap();
        let rows_before = audit_rows(&store, "f3").len();

        let triggered = Arc::new(AtomicBool::new(false));
        let resources = Resources::new().insert(FailingResource {
            triggered: triggered.clone(),
        });

        // Observer that records every on_resume call.
        let (obs, rec) = EventLog::new();

        let workflow = Workflow::new(resources)
            .register(
                TestState::Start,
                CompTask::ok("A", 1, TestState::Process, &log),
            )
            .register(TestState::Process, FailTask::new(true))
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone())
            .with_observer(Arc::new(obs));

        let err = workflow.resume_from("f3").await.unwrap_err();
        // Setup ran and failed.
        assert!(triggered.load(Ordering::SeqCst));
        // The resource error surfaces (not wrapped in WithStateContext, not
        // mistaken for a CompensationFailed).
        assert!(err.message().contains("db unavailable"), "got: {err}");
        // The checkpoint log is unchanged — no new rows appended.
        assert_eq!(
            audit_rows(&store, "f3").len(),
            rows_before,
            "checkpoint log must be untouched on setup failure"
        );
        // on_resume must NOT have fired — the resume didn't actually start.
        assert!(
            rec.resumes().is_empty(),
            "on_resume must not fire when setup_all fails"
        );
    }

    #[tokio::test]
    async fn orphan_compensator_surfaces_structured_error_with_blob() {
        // A missing compensator must surface as the structured
        // `OrphanedCompensation { task_id, output_blob }` variant so operators
        // can match on it and decode the blob for manual recovery — a bare
        // string error would lose the data needed to undo the side effect.
        let store = Arc::new(InMemoryCheckpointStore::new());
        // Build a log: CompCompletion for a renamed task `ghost_v1`, then a
        // StateEntry for the resume point whose task fails forward.
        let blob = serde_json::to_vec(&99u32).unwrap();
        store
            .append(
                "orphan",
                CheckpointRow::new(0, "Start", "ghost_v1").with_workflow_version(0),
            )
            .await
            .unwrap();
        store
            .append(
                "orphan",
                CheckpointRow::new(1, "Start", "ghost_v1")
                    .with_output(blob.clone())
                    .with_workflow_version(0),
            )
            .await
            .unwrap();
        // The resume row: a StateEntry for `Process` whose task always fails.
        store
            .append(
                "orphan",
                CheckpointRow::new(2, "Process", "FailTask").with_workflow_version(0),
            )
            .await
            .unwrap();

        // Workflow with no `ghost_v1` compensator — only `Process` which fails
        // forward, triggering a drain over the orphan ghost entry.
        let workflow = Workflow::bare()
            .register(TestState::Process, FailTask::new(true))
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone());

        let err = workflow.resume_from("orphan").await.unwrap_err();
        // The drain produced two errors (original + orphan) → CompensationFailed.
        let inner = match &err {
            CanoError::CompensationFailed { errors } => errors.clone(),
            other => panic!("expected CompensationFailed, got: {other:?}"),
        };
        assert!(inner.len() >= 2, "expected at least 2 errors: {inner:?}");
        // The second error must be the structured orphan variant, with the
        // blob intact for the operator.
        match &inner[1] {
            CanoError::OrphanedCompensation {
                task_id,
                output_blob,
            } => {
                assert_eq!(task_id.as_ref(), "ghost_v1");
                assert_eq!(output_blob, &blob);
                // Round-trip decode to confirm the operator can recover.
                let decoded: u32 = serde_json::from_slice(output_blob).unwrap();
                assert_eq!(decoded, 99);
            }
            other => panic!("expected OrphanedCompensation, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn resume_from_does_not_duplicate_resume_state_in_path() {
        // The resume state must appear exactly once in `transitions_so_far`
        // even when the crash row is a `CompensationCompletion` (or
        // `StepCursor`): its own `StateEntry` lives at an earlier sequence
        // than the crash row, so a naive `sequence != resume_sequence` filter
        // would keep it AND the FSM would re-push it when the state re-runs.
        let log: CompLog = Arc::new(Mutex::new(Vec::new()));
        let store = Arc::new(InMemoryCheckpointStore::new());
        store
            .append(
                "f9",
                CheckpointRow::new(0, "Start", "A").with_workflow_version(0),
            )
            .await
            .unwrap();
        store
            .append(
                "f9",
                CheckpointRow::new(1, "Start", "A")
                    .with_output(serde_json::to_vec(&1u32).unwrap())
                    .with_workflow_version(0),
            )
            .await
            .unwrap();
        store
            .append(
                "f9",
                CheckpointRow::new(2, "Process", "B").with_workflow_version(0),
            )
            .await
            .unwrap();
        // Highest sequence is a CompCompletion row whose `state` matches the
        // seq-2 StateEntry — this is the case that exercises the duplicate path.
        store
            .append(
                "f9",
                CheckpointRow::new(3, "Process", "B")
                    .with_output(serde_json::to_vec(&2u32).unwrap())
                    .with_workflow_version(0),
            )
            .await
            .unwrap();

        let workflow = Workflow::bare()
            .register(
                TestState::Start,
                CompTask::ok("A", 1, TestState::Process, &log),
            )
            .register(
                TestState::Process,
                CompTask::ok("B", 2, TestState::Error, &log),
            )
            .register(TestState::Error, FailTask::new(true))
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone());

        let err = workflow.resume_from("f9").await.unwrap_err();
        // The drain ran two compensators (clean rollback) so the surfaced
        // error is just the original wrapped failure.
        let ctx = match &err {
            CanoError::WithStateContext {
                transitions_so_far,
                state,
                ..
            } => (state.clone(), transitions_so_far.clone()),
            other => panic!("expected WithStateContext, got: {other:?}"),
        };
        assert_eq!(ctx.0, "Error");
        // Expect [Start, Process, Error] — Process must appear exactly once
        // even though the rehydrated log contains both its StateEntry and a
        // CompensationCompletion at a higher sequence.
        assert_eq!(
            ctx.1,
            vec![
                "Start".to_string(),
                "Process".to_string(),
                "Error".to_string()
            ],
            "resume state must appear exactly once in transitions_so_far"
        );
    }

    #[tokio::test]
    async fn unknown_state_label_in_log_fires_observer_hook_during_resume() {
        // Regression for F11: previously `prior_transitions` rehydration used
        // `filter_map(state_from_label)` which silently dropped any row whose
        // label was no longer registered on the workflow (typical after a
        // rename without a `with_workflow_version` bump). Operators couldn't
        // see the gap. Now the engine fires `on_unknown_resume_state` per
        // unrecognized row so observers/metrics can surface the drift.
        let store = Arc::new(InMemoryCheckpointStore::new());
        // Pre-populate the log with a StateEntry referencing a state ("Charge")
        // the current workflow no longer registers, plus a registered state
        // ("Start") whose label IS valid. The resume must drop the Charge row
        // from the rehydrated path AND fire the observer hook for it.
        store
            .append(
                "f-rename",
                CheckpointRow::new(0, "Start", "S").with_workflow_version(0),
            )
            .await
            .unwrap();
        store
            .append(
                "f-rename",
                CheckpointRow::new(1, "Charge", "C").with_workflow_version(0),
            )
            .await
            .unwrap();
        // Resume row — the workflow re-enters this state. `Process` is the
        // resume label and is registered (it'll re-run and fail).
        store
            .append(
                "f-rename",
                CheckpointRow::new(2, "Process", "P").with_workflow_version(0),
            )
            .await
            .unwrap();

        let (obs, rec) = EventLog::new();
        let workflow = Workflow::bare()
            .register(TestState::Start, SimpleTask::new(TestState::Process))
            .register(TestState::Process, FailTask::new(true))
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone())
            .with_observer(Arc::new(obs));

        // Resume succeeds (label dropped from path; gap surfaced via observer).
        let _ = workflow.resume_from("f-rename").await;
        let recorded = rec.unknown_states();
        assert_eq!(
            recorded.len(),
            1,
            "exactly one unknown-state row should have fired the hook"
        );
        assert_eq!(recorded[0].0, "f-rename");
        assert_eq!(recorded[0].1, 1);
        assert_eq!(recorded[0].2, "Charge");
    }

    #[tokio::test]
    async fn resume_from_runs_teardown_on_every_post_setup_error_path() {
        // After setup_all succeeds, every early-return between rehydration
        // and execute_workflow_from must still run teardown. Without the
        // inner-fn refactor, a load_run failure or no-rows error leaked the
        // setup. Verify by counting setup/teardown calls.
        use crate::resource::{Resource, Resources};
        use std::sync::atomic::{AtomicU32, Ordering};

        #[derive(Default)]
        struct CountingResource {
            setups: Arc<AtomicU32>,
            teardowns: Arc<AtomicU32>,
        }
        #[crate::resource]
        impl Resource for CountingResource {
            async fn setup(&self) -> Result<(), CanoError> {
                self.setups.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            async fn teardown(&self) -> Result<(), CanoError> {
                self.teardowns.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        // Build a workflow with the counting resource attached, no checkpoint
        // store rows for the chosen id — `load_run` returns Ok(vec![]) and the
        // empty-rows check fails post-setup.
        let setups = Arc::new(AtomicU32::new(0));
        let teardowns = Arc::new(AtomicU32::new(0));
        let resources = Resources::new().insert(CountingResource {
            setups: setups.clone(),
            teardowns: teardowns.clone(),
        });
        let store = Arc::new(InMemoryCheckpointStore::new());
        let workflow = Workflow::new(resources)
            .register(TestState::Start, SimpleTask::new(TestState::Complete))
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone());

        // Case 1: no rows for the id — `load_run` returns empty.
        let err = workflow.resume_from("never-existed").await.unwrap_err();
        assert!(err.message().contains("no checkpoint rows"), "got: {err}");
        assert_eq!(setups.load(Ordering::SeqCst), 1, "setup must have run");
        assert_eq!(
            teardowns.load(Ordering::SeqCst),
            1,
            "teardown must run on empty-rows error path"
        );

        // Case 2: version mismatch — every-row version check rejects.
        store
            .append(
                "ver-mismatch",
                CheckpointRow::new(0, "Start", "x").with_workflow_version(42),
            )
            .await
            .unwrap();
        let err = workflow.resume_from("ver-mismatch").await.unwrap_err();
        assert!(matches!(err, CanoError::WorkflowVersionMismatch { .. }));
        assert_eq!(setups.load(Ordering::SeqCst), 2);
        assert_eq!(
            teardowns.load(Ordering::SeqCst),
            2,
            "teardown must run on version-mismatch error path"
        );

        // Case 3: state label doesn't map.
        store
            .append(
                "bad-label",
                CheckpointRow::new(0, "Unknown", "x").with_workflow_version(0),
            )
            .await
            .unwrap();
        let err = workflow.resume_from("bad-label").await.unwrap_err();
        assert!(err.message().contains("is not a registered or exit state"));
        assert_eq!(setups.load(Ordering::SeqCst), 3);
        assert_eq!(
            teardowns.load(Ordering::SeqCst),
            3,
            "teardown must run on unknown-state error path"
        );
    }

    #[tokio::test]
    async fn resume_from_falls_back_when_missing_resume_state_entry() {
        // F4 follow-up: previously `resume_from` *rejected* logs whose resume
        // row was a `CompensationCompletion`/`StepCursor` without a preceding
        // `StateEntry` for the same label (a backend that batched/coalesced
        // writes, or an older log written before the engine wrote
        // `StateEntry` rows for every non-router state). The engine now falls
        // back to `last.sequence + 1` as cutoff and lets the resume succeed
        // — losing the prior_transitions row is acceptable; refusing to
        // resume recoverable work is not.
        let store = Arc::new(InMemoryCheckpointStore::new());
        store
            .append(
                "missing-entry",
                CheckpointRow::new(0, "Start", "A").with_workflow_version(0),
            )
            .await
            .unwrap();
        // Resume row is a CompensationCompletion for `Process` with NO
        // StateEntry for `Process`. The pre-fix code refused to resume; the
        // post-fix code resumes (the absent prior `Process` row is just a
        // best-effort gap in the rehydrated path).
        store
            .append(
                "missing-entry",
                CheckpointRow::new(1, "Process", "B")
                    .with_output(serde_json::to_vec(&42u32).unwrap())
                    .with_workflow_version(0),
            )
            .await
            .unwrap();

        let workflow = Workflow::bare()
            .register(TestState::Start, SimpleTask::new(TestState::Process))
            .register(TestState::Process, SimpleTask::new(TestState::Complete))
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone());

        let out = workflow
            .resume_from("missing-entry")
            .await
            .expect("resume should fall back rather than refuse on missing StateEntry");
        assert_eq!(out, TestState::Complete);
    }

    #[tokio::test]
    async fn resume_from_exit_state_with_cancelled_token_never_compensates_completed_saga() {
        let store = Arc::new(InMemoryCheckpointStore::new());
        let log: CompLog = Arc::new(Mutex::new(Vec::new()));
        // Simulate a run whose saga committed AND reached the exit state `Complete`,
        // crashing right before `clear_checkpoint_log` deleted the rows.
        store
            .append("done-saga", CheckpointRow::new(0, "Start", "c1"))
            .await
            .unwrap();
        store
            .append(
                "done-saga",
                CheckpointRow::new(1, "Start", "c1")
                    .with_output(serde_json::to_vec(&99u32).unwrap()),
            )
            .await
            .unwrap();
        store
            .append("done-saga", CheckpointRow::new(2, "Complete", ""))
            .await
            .unwrap();

        let workflow = Workflow::bare()
            .register(
                TestState::Start,
                CompTask::ok("c1", 99, TestState::Complete, &log),
            )
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone());

        let token = CancellationToken::new();
        token.cancel();
        let out = workflow
            .resume_from_with_token("done-saga", &token)
            .await
            .expect(
                "already-completed workflow must return Ok(Complete) even with cancelled token",
            );
        assert_eq!(out, TestState::Complete);
        assert!(
            log.lock().unwrap().is_empty(),
            "completed saga must NEVER be rolled back on exit-state resume: {:?}",
            *log.lock().unwrap()
        );
        assert!(
            store.load_run("done-saga").await.unwrap().is_empty(),
            "exit-state resume should clear the stranded checkpoint log"
        );
    }

    #[tokio::test]
    async fn resume_from_accepts_mixed_version_log_with_matching_tail() {
        // F3 follow-up: only the last row's `workflow_version` is
        // authoritative — that determines which workflow definition the
        // resume continues against. Older rows in a mixed-version log are
        // kept (with a tracing warning) so a mid-run version bump can resume
        // cleanly. Rejecting on a per-row scan refused exactly the migration
        // path `workflow_version` was meant to support.
        let store = Arc::new(InMemoryCheckpointStore::new());
        store
            .append(
                "mixed-ver",
                CheckpointRow::new(0, "Start", "A").with_workflow_version(1), // older version
            )
            .await
            .unwrap();
        store
            .append(
                "mixed-ver",
                CheckpointRow::new(1, "Process", "B").with_workflow_version(2), // bumped after
            )
            .await
            .unwrap();

        let workflow = Workflow::bare()
            .register(TestState::Start, SimpleTask::new(TestState::Process))
            .register(TestState::Process, SimpleTask::new(TestState::Complete))
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone())
            .with_workflow_version(2);

        let out = workflow
            .resume_from("mixed-ver")
            .await
            .expect("post-F3, mixed-version log with matching tail must resume");
        assert_eq!(out, TestState::Complete);
    }
}

/// Edge-case unit tests for `RehydratedRun::from_rows`. Integration sentinels
/// (`resume_from_does_not_duplicate_resume_state_in_path`,
/// `resume_from_falls_back_when_missing_resume_state_entry`,
/// `resume_from_accepts_mixed_version_log_with_matching_tail`,
/// `unknown_state_label_in_log_fires_observer_hook_during_resume`,
/// `double_compensate_on_resume_is_avoided`) cover the builder end-to-end
/// through `execute_resume_inner`; this module pins down the boundary
/// behavior in isolation.
#[cfg(all(test, feature = "runtime-tokio"))]
mod rehydrated_run_tests {
    use super::*;
    use crate::checkpoint::CheckpointRow;
    use crate::observer::WorkflowObserver;
    use crate::workflow::test_support::{EventLog, TestState};

    /// Resolver that matches stored labels back to `TestState`. Returns None
    /// for any label not in this table — used to exercise the F11 fan-out.
    fn resolve_test_state(label: &str) -> Option<TestState> {
        match label {
            "Start" => Some(TestState::Start),
            "Process" => Some(TestState::Process),
            "Split" => Some(TestState::Split),
            "Join" => Some(TestState::Join),
            "Complete" => Some(TestState::Complete),
            "Error" => Some(TestState::Error),
            _ => None,
        }
    }

    fn no_observers() -> [Arc<dyn WorkflowObserver>; 0] {
        []
    }

    #[test]
    fn empty_rows_yields_default_struct() {
        // Caller errors before reaching the builder when `rows` is empty
        // (`last.ok_or_else` fires first), but the builder itself must not
        // panic if called with an empty slice and must produce default state.
        let rh = RehydratedRun::<TestState>::from_rows(
            &[],
            "Start",
            0,
            0,
            &no_observers(),
            "wf",
            resolve_test_state,
        );
        assert!(rh.compensation_stack.is_empty());
        assert!(rh.resume_cursors.is_empty());
        assert!(rh.prior_transitions.is_empty());
        // F4 fallback: resume_sequence + 1 when no StateEntry rows exist.
    }

    #[test]
    fn single_state_entry_matching_resume_label_has_empty_prior_transitions() {
        // The cutoff equals that row's sequence; nothing else is in the
        // log, so prior_transitions is empty.
        let rows = vec![CheckpointRow::new(5, "Start", "TaskA").with_workflow_version(0)];
        let rh = RehydratedRun::<TestState>::from_rows(
            &rows,
            "Start",
            5,
            0,
            &no_observers(),
            "wf",
            resolve_test_state,
        );
        assert!(rh.prior_transitions.is_empty());
        assert!(rh.compensation_stack.is_empty());
        assert!(rh.resume_cursors.is_empty());
    }

    #[test]
    fn missing_state_entry_falls_back_to_resume_sequence_plus_one() {
        // F4: when the resume label has no StateEntry row, cutoff falls back
        // to `resume_sequence + 1` so all earlier rows count as "pre-crash".
        let rows = vec![
            CheckpointRow::new(0, "Start", "A").with_workflow_version(0),
            // Resume row is a StepCursor for `Process` with NO preceding
            // StateEntry for `Process`.
            CheckpointRow::new(1, "Process", "B")
                .with_cursor(b"cursor".to_vec())
                .with_workflow_version(0),
        ];
        let rh = RehydratedRun::<TestState>::from_rows(
            &rows,
            "Process",
            1,
            0,
            &no_observers(),
            "wf",
            resolve_test_state,
        );
        // The Start StateEntry survives (sequence 0 < cutoff 2).
        assert_eq!(rh.prior_transitions, vec![TestState::Start]);
        // The Process step cursor was rehydrated.
        assert_eq!(rh.resume_cursors.get("Process"), Some(&b"cursor".to_vec()));
    }

    #[test]
    fn mixed_version_rows_pass_through_when_caller_already_validated_last() {
        // F3: per-row workflow_version is logged but not enforced — that's
        // the caller's responsibility (it validates `last.workflow_version`
        // before invoking the builder). Older rows survive.
        let rows = vec![
            CheckpointRow::new(0, "Start", "A").with_workflow_version(0), // older
            CheckpointRow::new(1, "Process", "B").with_workflow_version(1), // matches
        ];
        let rh = RehydratedRun::<TestState>::from_rows(
            &rows,
            "Process",
            1,
            1,
            &no_observers(),
            "wf",
            resolve_test_state,
        );
        assert_eq!(rh.prior_transitions, vec![TestState::Start]);
    }

    #[test]
    fn unknown_state_label_fires_observer_and_drops_row() {
        // F11: a label that doesn't resolve (e.g. renamed state) is dropped
        // from prior_transitions and the observer hook fires per drop.
        let rows = vec![
            CheckpointRow::new(0, "Start", "A").with_workflow_version(0),
            // "Charge" no longer maps to any current state.
            CheckpointRow::new(1, "Charge", "B").with_workflow_version(0),
            CheckpointRow::new(2, "Process", "C").with_workflow_version(0),
        ];
        let (obs, recorder) = EventLog::new();
        let observer_dyn: Arc<dyn WorkflowObserver> = Arc::new(obs);
        let observers = [observer_dyn];
        let rh = RehydratedRun::<TestState>::from_rows(
            &rows,
            "Process",
            2,
            0,
            &observers,
            "wf-rename",
            resolve_test_state,
        );
        // Only Start made it (Charge dropped, Process is the resume state).
        assert_eq!(rh.prior_transitions, vec![TestState::Start]);
        let events = recorder.unknown_states();
        assert_eq!(events.len(), 1, "Charge row must fire the hook once");
        assert_eq!(
            events[0],
            ("wf-rename".to_string(), 1, "Charge".to_string())
        );
    }

    #[test]
    fn multiple_step_cursors_for_same_state_keep_highest_sequence() {
        // The fold uses last-write-wins; ascending order guarantees the
        // highest-sequence cursor for each state survives.
        let rows = vec![
            CheckpointRow::new(0, "Start", "S")
                .with_cursor(b"old".to_vec())
                .with_workflow_version(0),
            CheckpointRow::new(1, "Start", "S")
                .with_cursor(b"newer".to_vec())
                .with_workflow_version(0),
            CheckpointRow::new(2, "Start", "S")
                .with_cursor(b"newest".to_vec())
                .with_workflow_version(0),
        ];
        let rh = RehydratedRun::<TestState>::from_rows(
            &rows,
            "Start",
            2,
            0,
            &no_observers(),
            "wf",
            resolve_test_state,
        );
        assert_eq!(rh.resume_cursors.get("Start"), Some(&b"newest".to_vec()));
    }

    #[test]
    fn compensation_at_resume_sequence_is_excluded() {
        // Pairs with `double_compensate_on_resume_is_avoided` — the resume
        // row itself, when a CompensationCompletion, must NOT make it into
        // the rehydrated compensation_stack (the resumed task re-runs and
        // re-pushes its own entry, so keeping the persisted one would
        // double-compensate later).
        let rows = vec![
            CheckpointRow::new(0, "Start", "A").with_workflow_version(0),
            CheckpointRow::new(1, "Start", "A")
                .with_output(serde_json::to_vec(&1u32).unwrap())
                .with_workflow_version(0),
            CheckpointRow::new(2, "Process", "B").with_workflow_version(0),
            // This is the resume row at sequence 3 — must be excluded.
            CheckpointRow::new(3, "Process", "B")
                .with_output(serde_json::to_vec(&2u32).unwrap())
                .with_workflow_version(0),
        ];
        let rh = RehydratedRun::<TestState>::from_rows(
            &rows,
            "Process",
            3,
            0,
            &no_observers(),
            "wf",
            resolve_test_state,
        );
        // Only Start's comp completion at sequence 1 must be on the stack;
        // Process's at sequence 3 (== resume_sequence) is excluded.
        assert_eq!(rh.compensation_stack.len(), 1);
        assert_eq!(&*rh.compensation_stack[0].task_id, "A");
        // Path cutoff = highest Process StateEntry = sequence 2; prior
        // transitions are Start (sequence 0). Sequence 2 itself (the
        // Process StateEntry) sits AT the cutoff so is excluded too.
        assert_eq!(rh.prior_transitions, vec![TestState::Start]);
    }

    #[test]
    fn perf_smoke_ten_thousand_rows_finishes_quickly() {
        // Sanity check that the single-pass builder scales linearly.
        let mut rows = Vec::with_capacity(10_000);
        for i in 0..10_000u64 {
            // Alternate state labels so we exercise multiple branches.
            let label = if i % 2 == 0 { "Start" } else { "Process" };
            rows.push(CheckpointRow::new(i, label, "T").with_workflow_version(0));
        }
        let started = std::time::Instant::now();
        let rh = RehydratedRun::<TestState>::from_rows(
            &rows,
            "Process",
            9_999,
            0,
            &no_observers(),
            "wf",
            resolve_test_state,
        );
        let elapsed = started.elapsed();
        // `prior_transitions` is capped inline at `MAX_TRANSITION_PATH` (64) so
        // rehydrating a long log never allocates O(rows) transient state history.
        assert_eq!(
            rh.prior_transitions.len(),
            super::super::execution::MAX_TRANSITION_PATH
        );
        assert_eq!(rh.prior_transitions.last(), Some(&TestState::Start));
        // Smoke check, not a benchmark: the assert exists to catch accidental
        // quadratic regressions (an O(n²) scan over 10k rows would blow far past
        // this), not to time-box legitimate debug-build variance on slow CI
        // machines — hence the generous 500ms ceiling.
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "10k-row rehydration should stay linear, took {elapsed:?}"
        );
    }
}

#[cfg(all(test, feature = "metrics", feature = "runtime-tokio"))]
mod metrics_tests {
    use crate::metrics::test_support::*;
    use crate::prelude::*;

    use crate::workflow::test_support::{
        CompLog, CompTask, InMemoryCheckpointStore, SimpleTask, TestState,
    };
    use std::sync::{Arc, Mutex};

    // ---- Recovery: checkpoint append + clear counters ----

    #[test]
    fn checkpoint_append_and_clear_counters_on_successful_run() {
        let (res, rows) = run_with_recorder(|| async {
            let store = Arc::new(InMemoryCheckpointStore::new());
            let workflow = Workflow::bare()
                .with_checkpoint_store(store.clone())
                .with_workflow_id("metrics-wf")
                .register(TestState::Start, SimpleTask::new(TestState::Process))
                .register(TestState::Process, SimpleTask::new(TestState::Complete))
                .add_exit_state(TestState::Complete);
            workflow.orchestrate(TestState::Start).await
        });
        assert_eq!(res.unwrap(), TestState::Complete);
        // At minimum one append per state entered (Start, Process, Complete = 3 rows)
        assert!(
            counter(&rows, "cano_checkpoint_appends_total", &[("result", "ok")]) >= 1,
            "expected at least one successful checkpoint append"
        );
        // A successful run clears its log exactly once
        assert_eq!(
            counter(&rows, "cano_checkpoint_clears_total", &[("result", "ok")]),
            1,
            "expected exactly one checkpoint clear on successful run"
        );
    }

    // ---- Saga: compensation run + drain counters ----

    // `CompLog` + `CompTask` live in `workflow::test_support` and are imported
    // above. Pre-consolidation this module defined its own simpler `CompTask`
    // (no `name` / `fail_*` fields); now it uses the shared fixture with
    // `name = "comp"` to preserve the prior log entries.

    struct AlwaysFailTask;

    #[crate::task]
    impl Task<TestState> for AlwaysFailTask {
        async fn run(&self) -> Result<TestState, CanoError> {
            Err(CanoError::task_execution(
                "intentional failure for saga test",
            ))
        }
    }

    #[test]
    fn compensation_run_and_drain_counters_on_clean_rollback() {
        let (res, rows) = run_with_recorder(|| async {
            let log: CompLog = Arc::new(Mutex::new(Vec::new()));
            // CompensatableTask succeeds (Start→Process), then AlwaysFailTask fails.
            // This triggers a LIFO drain with one compensate() call which succeeds.
            let workflow = Workflow::bare()
                .register(
                    TestState::Start,
                    CompTask::ok("comp", 42, TestState::Process, &log),
                )
                .register(TestState::Process, AlwaysFailTask)
                .add_exit_state(TestState::Complete);
            workflow.orchestrate(TestState::Start).await
        });
        // Clean rollback: the original error is returned (not CompensationFailed)
        assert!(res.is_err(), "expected workflow to fail");
        // compensate() was called once and succeeded
        assert_eq!(
            counter(&rows, "cano_compensations_run_total", &[("result", "ok")]),
            1,
            "expected one successful compensate() call"
        );
        // The drain was clean (all compensations ok)
        assert_eq!(
            counter(
                &rows,
                "cano_compensation_drains_total",
                &[("outcome", "clean")]
            ),
            1,
            "expected a clean compensation drain"
        );
    }

    #[tokio::test]
    async fn compensate_config_retries_transient_error_and_succeeds() {
        use std::borrow::Cow;
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        struct FlakyComp {
            attempts: Arc<std::sync::atomic::AtomicUsize>,
        }
        #[crate::saga::task]
        impl CompensatableTask<TestState> for FlakyComp {
            type Output = u32;
            fn name(&self) -> Cow<'static, str> {
                Cow::Borrowed("flaky_comp")
            }
            fn compensate_config(&self) -> TaskConfig {
                TaskConfig::new().with_fixed_retry(2, Duration::from_millis(1))
            }
            async fn run(&self, _res: &Resources) -> Result<(TestState, u32), CanoError> {
                Ok((TestState::Process, 10))
            }
            async fn compensate(&self, _res: &Resources, _out: u32) -> Result<(), CanoError> {
                let n = self.attempts.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    return Err(CanoError::task_execution("transient compensate error"));
                }
                Ok(())
            }
        }

        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wf = Workflow::bare()
            .register(
                TestState::Start,
                FlakyComp {
                    attempts: Arc::clone(&attempts),
                },
            )
            .register(TestState::Process, AlwaysFailTask)
            .add_exit_state(TestState::Complete);

        let err = wf.orchestrate(TestState::Start).await.unwrap_err();
        assert!(
            !matches!(err, CanoError::CompensationFailed { .. }),
            "expected clean rollback after retry, got {err:?}"
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn resume_finishes_interrupted_rollback_without_rerunning_compensated_or_forward() {
        use std::borrow::Cow;
        use std::sync::atomic::Ordering;
        let store = Arc::new(InMemoryCheckpointStore::new());
        let forward_a = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let forward_b = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let comp_a = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let comp_b = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        struct StepTask {
            id: &'static str,
            next: TestState,
            fwd: Arc<std::sync::atomic::AtomicUsize>,
            comp: Arc<std::sync::atomic::AtomicUsize>,
        }
        #[crate::saga::task]
        impl CompensatableTask<TestState> for StepTask {
            type Output = u32;
            fn name(&self) -> Cow<'static, str> {
                Cow::Borrowed(self.id)
            }
            async fn run(&self, _res: &Resources) -> Result<(TestState, u32), CanoError> {
                self.fwd.fetch_add(1, Ordering::SeqCst);
                Ok((self.next.clone(), 1))
            }
            async fn compensate(&self, _res: &Resources, _out: u32) -> Result<(), CanoError> {
                self.comp.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        // Seed log: A and B completed, rollback started, B already compensated, A pending.
        store
            .append("rb-1", CheckpointRow::new(0, "Start", "step_a"))
            .await
            .unwrap();
        store
            .append(
                "rb-1",
                CheckpointRow::new(1, "Start", "step_a")
                    .with_output(serde_json::to_vec(&1u32).unwrap()),
            )
            .await
            .unwrap();
        store
            .append("rb-1", CheckpointRow::new(2, "Process", "step_b"))
            .await
            .unwrap();
        store
            .append(
                "rb-1",
                CheckpointRow::new(3, "Process", "step_b")
                    .with_output(serde_json::to_vec(&1u32).unwrap()),
            )
            .await
            .unwrap();
        store
            .append(
                "rb-1",
                CheckpointRow::new(4, "Process", "").compensation_started("later boom"),
            )
            .await
            .unwrap();
        store
            .append(
                "rb-1",
                CheckpointRow::new(5, "Process", "step_b").compensated(Some(3)),
            )
            .await
            .unwrap();

        let rows = store.load_run("rb-1").await.unwrap();
        let summary = crate::checkpoint::RunSummary::from_rows("rb-1", &rows).unwrap();
        assert_eq!(summary.status, crate::checkpoint::RunStatus::Compensating);

        let wf = Workflow::bare()
            .register(
                TestState::Start,
                StepTask {
                    id: "step_a",
                    next: TestState::Process,
                    fwd: Arc::clone(&forward_a),
                    comp: Arc::clone(&comp_a),
                },
            )
            .register(
                TestState::Process,
                StepTask {
                    id: "step_b",
                    next: TestState::Complete,
                    fwd: Arc::clone(&forward_b),
                    comp: Arc::clone(&comp_b),
                },
            )
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone());

        let err = wf.resume_from("rb-1").await.unwrap_err();
        assert!(err.to_string().contains("later boom"), "got: {err}");
        assert_eq!(forward_a.load(Ordering::SeqCst), 0);
        assert_eq!(forward_b.load(Ordering::SeqCst), 0);
        assert_eq!(
            comp_b.load(Ordering::SeqCst),
            0,
            "B was already compensated"
        );
        assert_eq!(
            comp_a.load(Ordering::SeqCst),
            1,
            "A must be compensated on resume"
        );
        assert!(store.load_run("rb-1").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn resume_from_mid_rollback_at_exit_state_continues_rollback() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let store = Arc::new(InMemoryCheckpointStore::new());
        let comp_a = Arc::new(AtomicUsize::new(0));
        let seen_wf_id = Arc::new(std::sync::Mutex::new(None));

        struct CompA {
            comp: Arc<AtomicUsize>,
            seen_wf_id: Arc<std::sync::Mutex<Option<String>>>,
        }
        #[crate::saga::task]
        impl CompensatableTask<TestState> for CompA {
            type Output = u32;
            fn name(&self) -> std::borrow::Cow<'static, str> {
                std::borrow::Cow::Borrowed("comp_a")
            }
            async fn run(&self, _res: &Resources) -> Result<(TestState, u32), CanoError> {
                Ok((TestState::Complete, 7))
            }
            async fn compensate(&self, res: &Resources, _out: u32) -> Result<(), CanoError> {
                self.comp.fetch_add(1, Ordering::SeqCst);
                *self.seen_wf_id.lock().unwrap() = res
                    .run_context()
                    .and_then(|c| c.workflow_id().map(str::to_string));
                Ok(())
            }
        }

        store
            .append("rb-exit", CheckpointRow::new(0, "Start", "comp_a"))
            .await
            .unwrap();
        store
            .append(
                "rb-exit",
                CheckpointRow::new(1, "Start", "comp_a")
                    .with_output(serde_json::to_vec(&7u32).unwrap()),
            )
            .await
            .unwrap();
        // Last row sits at the exit state `Complete`, but kind is `Compensated` —
        // rollback MUST continue instead of returning Ok(Complete).
        store
            .append(
                "rb-exit",
                CheckpointRow::new(2, "Complete", "other").compensated(Some(99)),
            )
            .await
            .unwrap();

        let wf = Workflow::bare()
            .register(
                TestState::Start,
                CompA {
                    comp: Arc::clone(&comp_a),
                    seen_wf_id: Arc::clone(&seen_wf_id),
                },
            )
            .add_exit_state(TestState::Complete)
            .with_checkpoint_store(store.clone());

        let err = wf.resume_from("rb-exit").await.unwrap_err();
        assert!(err.to_string().contains("rollback"), "got: {err}");
        assert_eq!(comp_a.load(Ordering::SeqCst), 1);
        assert_eq!(seen_wf_id.lock().unwrap().as_deref(), Some("rb-exit"));
        assert!(store.load_run("rb-exit").await.unwrap().is_empty());
    }

    #[test]
    fn rehydrate_looping_second_visit_snapshot_uses_resume_sequence_plus_one() {
        let rows = vec![
            CheckpointRow::new(0, "Start", "s"),
            CheckpointRow::new(1, "Process", "p"),
            CheckpointRow::new(2, "Start", "s"),
            CheckpointRow::new(3, "Process", "p").with_state_snapshot(vec![1]),
        ];
        let rehydrated =
            super::RehydratedRun::from_rows(&rows, "Process", 3, 0, &[], "loop-wf", |label| {
                match label {
                    "Start" => Some(TestState::Start),
                    "Process" => Some(TestState::Process),
                    _ => None,
                }
            });
        // Must include seq 0, 1, 2 (cutoff = 4, not seq 1).
        assert_eq!(rehydrated.prior_transition_count, 3);
    }
}
