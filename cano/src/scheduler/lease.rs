//! Multi-instance coordination for a [`Scheduler`](super::Scheduler) built with
//! [`with_store`](super::Scheduler::with_store): the stored flow record, the run
//! lease, and the claim, renew and release protocol over a [`SchedulerStore`].
//!
//! The store only keeps opaque bytes per flow id. Every decision (is the flow due,
//! is it tripped, who holds the lease) is made here from the decoded [`FlowRecord`],
//! and every change is one compare-and-swap from the version that was read.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures_util::FutureExt;
use serde::{Deserialize, Deserializer, Serialize};
use tokio_util::sync::CancellationToken;

use crate::error::{CanoError, CanoResult};

use super::{BackoffPolicy, CasOutcome, FlowCell, FlowRuntime, SchedulerStore, Status};

/// Swaps attempted per claim, release or reset while other instances keep winning.
const CAS_ATTEMPTS: usize = 5;
/// Store errors tolerated, after the first, while releasing a lease.
const RELEASE_RETRIES: u32 = 3;
/// Retry `n` of a release waits `n` times this.
const RELEASE_BACKOFF: Duration = Duration::from_millis(100);
/// Maximum length (in UTF-8 bytes) stored in `FlowRecord::last_error` and
/// standalone `Status::Backoff`/`Tripped::last_error`.
pub(super) const MAX_LAST_ERROR_BYTES: usize = 4096;
/// Maximum number of unresolved unstarted claims remembered on a `Coordinator`
/// so store recovery cleanup never grows without bound.
const MAX_UNSTARTED_LEASES: usize = 1024;
/// Upper bound on `abort_claim` cleanup so a hung store cannot stall callers.
const MAX_ABORT_CLAIM_BUDGET: Duration = Duration::from_secs(5);

/// Truncate `msg` to at most [`MAX_LAST_ERROR_BYTES`] bytes on a UTF-8 char
/// boundary, appending `"..."` when truncated.
pub(super) fn truncate_error(msg: &str) -> String {
    if msg.len() <= MAX_LAST_ERROR_BYTES {
        return msg.to_string();
    }
    const SUFFIX: &str = "...";
    let mut end = MAX_LAST_ERROR_BYTES - SUFFIX.len();
    while !msg.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + SUFFIX.len());
    out.push_str(&msg[..end]);
    out.push_str(SUFFIX);
    out
}

/// Deserialize a present JSON field (`null` -> `Some(None)`, `"ts"` -> `Some(Some(ts))`)
/// while `#[serde(default)]` supplies `None` when the key is absent.
fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
}

/// `t + d`, saturating at the far future instead of panicking.
pub(super) fn plus(t: DateTime<Utc>, d: Duration) -> DateTime<Utc> {
    chrono::Duration::from_std(d)
        .ok()
        .and_then(|d| t.checked_add_signed(d))
        .unwrap_or(DateTime::<Utc>::MAX_UTC)
}

/// What one more failure does to a flow whose streak is `streak`: the new streak and,
/// unless `policy` trips the flow, the end of the backoff window.
pub(super) fn after_failure(
    policy: &BackoffPolicy,
    streak: u32,
    now: DateTime<Utc>,
) -> (u32, Option<DateTime<Utc>>) {
    let streak = streak.saturating_add(1);
    if policy.is_tripped(streak) {
        return (streak, None);
    }
    (streak, Some(plus(now, policy.compute_delay(streak))))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum FlowState {
    #[default]
    Idle,
    Completed,
    Backoff,
    Tripped,
    Paused,
}

/// The right of one instance to run a flow until `expires_at`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Lease {
    pub(super) owner: String,
    /// Per-process `Coordinator` session token so a crashed and fast-restarted process
    /// sharing a static `instance_id` does not treat its pre-crash lease as its own.
    #[serde(default)]
    pub(super) session: u64,
    /// Monotonic per-claim lease id so a thawed zombie or dropped claim cleanup can never
    /// renew or release a newer run's lease on the same instance.
    #[serde(default)]
    pub(super) id: u64,
    pub(super) expires_at: DateTime<Utc>,
    /// Pre-claim `run_count`, `last_run` and `last_tick` captured right before `claim()`
    /// bumps them, so an unstarted claim (lost ACK, pre-run shutdown, dropped trigger)
    /// can restore the record without losing or double-counting scheduled ticks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) prev_run_count: Option<u64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub(super) prev_last_run: Option<Option<DateTime<Utc>>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub(super) prev_last_tick: Option<Option<DateTime<Utc>>>,
    /// If this lease was claimed for a `Due::OnceAt(run_at)` tick, records that
    /// instant so conflict-reloaded releases still stamp `once_completed_for`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) claimed_once_at: Option<DateTime<Utc>>,
}

impl Lease {
    fn restore_into(&self, record: &mut FlowRecord) {
        if let Some(prev) = self.prev_run_count {
            record.run_count = prev;
        }
        if let Some(prev) = self.prev_last_run {
            record.last_run = prev;
        }
        if let Some(prev) = self.prev_last_tick {
            record.last_tick = prev;
        }
    }
}

/// Everything the cluster knows about one flow; the bytes behind a store key.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct FlowRecord {
    pub(super) run_count: u64,
    /// Start of the last claimed run.
    pub(super) last_run: Option<DateTime<Utc>>,
    /// The cron firing the last claimed run belongs to.
    pub(super) last_tick: Option<DateTime<Utc>>,
    /// Timestamp of the last completed `once_at` run (legacy fallback for older records
    /// lacking `once_completed_for`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) once_ran_at: Option<DateTime<Utc>>,
    /// The exact `OnceAt(run_at)` instant that finished with `Ok(())`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) once_completed_for: Option<DateTime<Utc>>,
    /// Strictly increasing fencing token bumped on every successful lease claim.
    #[serde(default)]
    pub(super) fencing_token: u64,
    pub(super) failure_streak: u32,
    pub(super) next_eligible: Option<DateTime<Utc>>,
    pub(super) last_error: Option<String>,
    pub(super) state: FlowState,
    pub(super) lease: Option<Lease>,
    /// Persisted pause flag so pausing a flow mid-run preserves `Paused` when the run ends
    /// and prevents `Due::Trigger` from bypassing pause.
    #[serde(default)]
    pub(super) paused: bool,
    /// When set to the active lease's `(session, id)`, the lease holder cancels its
    /// in-flight run on the next renewal round (`RunningScheduler::cancel_flow_cluster`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) cancel_requested_lease_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) cancel_requested_session: Option<u64>,
    /// Writer, session, write time and per-coordinator counter: two writes never have
    /// equal bytes, even within one clock tick or across processes sharing an instance
    /// id, so a store retrying an ambiguous swap can tell its own write from a rival's.
    pub(super) written_by: String,
    #[serde(default)]
    pub(super) written_session: u64,
    pub(super) written_at: DateTime<Utc>,
    pub(super) write_seq: u64,
}

impl FlowRecord {
    fn decode(flow_id: &str, bytes: &[u8]) -> Result<Self, CanoError> {
        serde_json::from_slice(bytes).map_err(|e| {
            CanoError::scheduler_store(format!("flow '{flow_id}': undecodable record: {e}"))
        })
    }

    /// The status instance `(me, session)` shows for this record at `now`.
    fn status(&self, me: &str, session: u64, now: DateTime<Utc>) -> Status {
        if let Some(lease) = &self.lease
            && (lease.owner != me || lease.session != session)
            && lease.expires_at > now
        {
            return Status::RunningElsewhere {
                owner: Arc::from(lease.owner.as_str()),
                lease_expires: lease.expires_at,
            };
        }
        let last_error = || Arc::<str>::from(self.last_error.as_deref().unwrap_or_default());
        match self.state {
            FlowState::Idle => Status::Idle,
            FlowState::Completed => Status::Completed,
            FlowState::Paused => Status::Paused,
            FlowState::Backoff => Status::Backoff {
                until: self.next_eligible.unwrap_or(self.written_at),
                streak: self.failure_streak,
                last_error: last_error(),
            },
            FlowState::Tripped => Status::Tripped {
                streak: self.failure_streak,
                last_error: last_error(),
            },
        }
    }

    fn in_backoff(&self, now: DateTime<Utc>) -> bool {
        self.next_eligible.is_some_and(|until| until > now)
    }

    /// A failed run: bump the streak, then trip or open a backoff window.
    fn fail(&mut self, policy: &BackoffPolicy, error: String, now: DateTime<Utc>) {
        let (streak, until) = after_failure(policy, self.failure_streak, now);
        self.failure_streak = streak;
        self.next_eligible = until;
        self.state = if until.is_some() {
            FlowState::Backoff
        } else {
            FlowState::Tripped
        };
        self.last_error = Some(truncate_error(&error));
    }

    fn succeed(&mut self) {
        self.failure_streak = 0;
        self.next_eligible = None;
        self.last_error = None;
        self.state = FlowState::Completed;
    }

    fn clear_cancel_request(&mut self) {
        self.cancel_requested_lease_id = None;
        self.cancel_requested_session = None;
    }

    fn cancel_matches(&self, session: u64, lease_id: u64) -> bool {
        self.cancel_requested_lease_id == Some(lease_id)
            && self.cancel_requested_session.is_none_or(|s| s == session)
    }

    /// A deliberate cancel is not a fault: leave streak and window untouched, restoring
    /// `Backoff` if an earlier backoff window is still active at `now`.
    fn cancelled(&mut self, now: DateTime<Utc>) {
        if self.paused {
            self.state = FlowState::Paused;
        } else if self.failure_streak > 0 && self.in_backoff(now) {
            self.state = FlowState::Backoff;
        } else {
            self.state = FlowState::Idle;
        }
    }

    fn apply_result(
        &mut self,
        policy: &BackoffPolicy,
        result: &CanoResult<()>,
        now: DateTime<Utc>,
        claimed_once_at: Option<DateTime<Utc>>,
    ) {
        match result {
            Ok(()) => {
                if let Some(run_at) = claimed_once_at {
                    self.once_completed_for = Some(run_at);
                    self.once_ran_at = Some(now.max(run_at));
                }
                self.succeed();
                if self.paused {
                    self.state = FlowState::Paused;
                }
            }
            Err(e) if e.is_cancelled() => {
                self.cancelled(now);
            }
            Err(e) => {
                self.fail(policy, e.to_string(), now);
                if self.paused && self.state != FlowState::Tripped {
                    self.state = FlowState::Paused;
                }
            }
        }
        self.lease = None;
        self.clear_cancel_request();
    }
}

#[cfg(feature = "metrics")]
fn count_failure(flow_id: &str, record: &FlowRecord) {
    if record.state == FlowState::Tripped {
        crate::metrics::scheduler_flow_tripped(flow_id);
    } else {
        crate::metrics::scheduler_flow_backoff(flow_id);
    }
}

/// When a dispatch attempt is allowed to claim the flow.
#[derive(Debug, Clone, Copy)]
pub(super) enum Due {
    /// `last_run + interval` has passed and no backoff window is open.
    Every(Duration),
    /// This cron firing has not been claimed yet and no backoff window is open.
    Cron(DateTime<Utc>),
    /// One-shot job due at or after `run_at` if it has not yet run for that instant.
    OnceAt(DateTime<Utc>),
    /// A manual trigger: always due, ignores backoff.
    Trigger,
}

impl Due {
    fn is_due(self, record: &FlowRecord, now: DateTime<Utc>) -> bool {
        match self {
            Due::Trigger => true,
            Due::Every(interval) => {
                !record.in_backoff(now)
                    && record
                        .last_run
                        .is_none_or(|last| plus(last, interval) <= now)
            }
            Due::Cron(tick) => {
                !record.in_backoff(now)
                    && now >= tick
                    && record.last_tick.is_none_or(|last| last < tick)
            }
            Due::OnceAt(run_at) => {
                let already_done = match record.once_completed_for {
                    Some(completed) => completed == run_at,
                    None => record.once_ran_at.is_some_and(|ran| ran >= run_at),
                };
                !record.in_backoff(now) && now >= run_at && !already_done
            }
        }
    }
}

/// Why a claim was not won.
#[derive(Debug, Clone)]
pub(super) enum Refusal {
    /// Another instance holds a live lease.
    Elsewhere {
        owner: Arc<str>,
        lease_expires: DateTime<Utc>,
    },
    Tripped,
    Paused,
    NotDue,
}

pub(super) enum Claim {
    /// This instance owns the run.
    Won(HeldLease),
    /// Not claimed; `record` is the latest state, for mirroring.
    Refused { reason: Refusal, record: FlowRecord },
}

/// A lease this instance holds, with the record version it was last written at
/// and the monotonic deadline by which it expires unless renewed.
pub(super) struct HeldLease {
    version: u64,
    id: u64,
    fencing_token: u64,
    claimed_once_at: Option<DateTime<Utc>>,
    record: FlowRecord,
    expires_mono: tokio::time::Instant,
    /// Last authoritative `(server_utc, local_monotonic)` pair observed for this lease.
    server_anchor: Option<(DateTime<Utc>, tokio::time::Instant)>,
}

impl HeldLease {
    pub(super) fn id(&self) -> u64 {
        self.id
    }

    pub(super) fn fencing_token(&self) -> u64 {
        self.fencing_token
    }

    pub(super) fn is_cancel_requested(&self, coord: &Coordinator) -> bool {
        self.record.cancel_matches(coord.session, self.id)
    }

    pub(super) fn record(&self) -> &FlowRecord {
        &self.record
    }

    /// Best estimate of the store server's current UTC clock derived from the last
    /// authoritative timestamp plus monotonic elapsed time.
    fn authoritative_now(&self, coord: &Coordinator) -> DateTime<Utc> {
        if let Some((anchor_utc, anchor_mono)) = self.server_anchor {
            plus(anchor_utc, anchor_mono.elapsed())
        } else {
            coord.estimated_now()
        }
    }

    /// Time left on the lease as measured strictly by monotonic time so local
    /// wall-clock skew or backward jumps cannot falsely expire or extend it.
    fn remaining(&self) -> Duration {
        self.expires_mono
            .saturating_duration_since(tokio::time::Instant::now())
    }
}

/// The result of recording a finished run.
pub(super) enum Release {
    /// The outcome was written and the lease cleared.
    Written(FlowRecord),
    /// The lease was no longer ours (it expired and was taken over, or the record is
    /// gone); nothing was written.
    NotHeld(Option<FlowRecord>),
    /// The store kept failing; the lease is left to expire.
    GaveUp,
}

enum ReleaseAttempt {
    Written(FlowRecord),
    NotHeld(Option<FlowRecord>),
    Conflict,
}

enum AbortAttempt {
    Resolved {
        record: Box<FlowRecord>,
        /// `false` when the record currently had no lease (a delayed commit might still land).
        confirmed_cleared: bool,
    },
    Conflict,
}

enum Renew {
    Renewed,
    Retry,
    CancelRequested,
    Lost(Option<Box<FlowRecord>>),
}

pub(super) enum KeepAliveEnd {
    Lost(Option<Box<FlowRecord>>),
    CancelRequested,
}

/// One scheduler instance's view of the shared store.
pub(super) struct Coordinator {
    store: Arc<dyn SchedulerStore>,
    instance_id: Arc<str>,
    session: u64,
    ttl: Duration,
    writes: AtomicU64,
    leases: AtomicU64,
    /// Last observed `server_now - local_utc_now` offset in milliseconds.
    clock_offset_ms: std::sync::atomic::AtomicI64,
    /// Whether the store has returned an authoritative `server_now` timestamp.
    has_server_clock: std::sync::atomic::AtomicBool,
    /// Bounded record of `(flow_id, lease_id, sent_at)` triples from unstarted claims
    /// whose `abort_claim` gave up (or saw `lease == None` while a delayed commit could
    /// still land), retained for `2 * ttl`.
    unstarted_leases: parking_lot::Mutex<VecDeque<(Arc<str>, u64, tokio::time::Instant)>>,
}

/// Run a store call so that a panic inside a custom store becomes an error instead of
/// ending the dispatch task with the flow stuck in `Running`, and a call that never
/// returns fails after `limit` (one lease TTL) instead of holding the flow forever.
/// A call that outlives a TTL could not have kept any lease it wrote anyway.
async fn guarded<T>(
    limit: Duration,
    call: impl Future<Output = Result<T, CanoError>>,
) -> Result<T, CanoError> {
    match tokio::time::timeout(limit, std::panic::AssertUnwindSafe(call).catch_unwind()).await {
        Ok(Ok(result)) => result,
        Ok(Err(payload)) => Err(CanoError::scheduler_store(format!(
            "scheduler store panicked: {}",
            crate::workflow::panic_payload_message(&*payload)
        ))),
        Err(_) => Err(CanoError::scheduler_store(format!(
            "scheduler store call timed out after {limit:?}"
        ))),
    }
}

#[cfg(feature = "tracing")]
fn log_store_failure(flow_id: &str, what: &str, error: &CanoError) {
    tracing::warn!(flow_id, error = %error, "scheduler store: {what}");
}

#[cfg(not(feature = "tracing"))]
fn log_store_failure(_flow_id: &str, _what: &str, _error: &CanoError) {}

fn contended(flow_id: &str, what: &str) -> CanoError {
    CanoError::scheduler_store(format!(
        "flow '{flow_id}': {what} lost {CAS_ATTEMPTS} compare-and-swap races in a row"
    ))
}

impl Coordinator {
    pub(super) fn new(
        store: Arc<dyn SchedulerStore>,
        instance_id: Arc<str>,
        ttl: Duration,
    ) -> Self {
        Self {
            store,
            instance_id,
            session: rand::random::<u64>().max(1),
            ttl,
            writes: AtomicU64::new(0),
            leases: AtomicU64::new(0),
            clock_offset_ms: std::sync::atomic::AtomicI64::new(0),
            has_server_clock: std::sync::atomic::AtomicBool::new(false),
            unstarted_leases: parking_lot::Mutex::new(VecDeque::new()),
        }
    }

    fn record_server_now(&self, server_now: Option<DateTime<Utc>>) {
        if let Some(sn) = server_now {
            let offset = sn
                .timestamp_millis()
                .saturating_sub(Utc::now().timestamp_millis());
            self.clock_offset_ms.store(offset, Ordering::Relaxed);
            self.has_server_clock.store(true, Ordering::Release);
        }
    }

    pub(super) fn estimated_now(&self) -> DateTime<Utc> {
        if self.has_server_clock.load(Ordering::Acquire) {
            let offset = self.clock_offset_ms.load(Ordering::Relaxed);
            let local_ms = Utc::now().timestamp_millis();
            DateTime::from_timestamp_millis(local_ms.saturating_add(offset))
                .unwrap_or_else(Utc::now)
        } else {
            Utc::now()
        }
    }

    fn make_anchor(&self, now: DateTime<Utc>) -> Option<(DateTime<Utc>, tokio::time::Instant)> {
        self.has_server_clock
            .load(Ordering::Acquire)
            .then_some((now, tokio::time::Instant::now()))
    }

    pub(super) fn ttl(&self) -> Duration {
        self.ttl
    }

    pub(super) fn next_lease_id(&self) -> u64 {
        self.leases.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn is_same_session(&self, lease: &Lease) -> bool {
        *lease.owner == *self.instance_id && lease.session == self.session
    }

    fn matches_lease(&self, lease: &Lease, lease_id: u64) -> bool {
        self.is_same_session(lease) && lease.id == lease_id
    }

    fn prune_unstarted(guard: &mut VecDeque<(Arc<str>, u64, tokio::time::Instant)>, ttl: Duration) {
        let max_age = ttl.saturating_mul(2);
        let now = tokio::time::Instant::now();
        guard.retain(|(_, _, sent_at)| now.saturating_duration_since(*sent_at) < max_age);
    }

    pub(super) fn record_unstarted(&self, flow_id: &str, lease_id: u64) {
        let mut guard = self.unstarted_leases.lock();
        Self::prune_unstarted(&mut guard, self.ttl);
        if guard
            .iter()
            .any(|(f, id, _)| &**f == flow_id && *id == lease_id)
        {
            return;
        }
        if guard.len() >= MAX_UNSTARTED_LEASES {
            guard.pop_front();
        }
        guard.push_back((Arc::from(flow_id), lease_id, tokio::time::Instant::now()));
    }

    fn is_unstarted(&self, flow_id: &str, lease_id: u64) -> bool {
        let mut guard = self.unstarted_leases.lock();
        Self::prune_unstarted(&mut guard, self.ttl);
        guard
            .iter()
            .any(|(f, id, _)| &**f == flow_id && *id == lease_id)
    }

    fn remove_unstarted(&self, flow_id: &str, lease_id: u64) {
        let mut guard = self.unstarted_leases.lock();
        Self::prune_unstarted(&mut guard, self.ttl);
        guard.retain(|(f, id, _)| !(&**f == flow_id && *id == lease_id));
    }

    #[cfg(feature = "tracing")]
    pub(super) fn instance_id(&self) -> &str {
        &self.instance_id
    }

    /// The record, its version, and the authoritative clock (`server_now` when supported,
    /// else local `Utc::now()`).
    async fn load_stamped(
        &self,
        flow_id: &str,
    ) -> Result<(Option<(u64, FlowRecord)>, DateTime<Utc>), CanoError> {
        let (stored, server_now) = guarded(self.ttl, self.store.load_stamped(flow_id)).await?;
        self.record_server_now(server_now);
        let now = server_now.unwrap_or_else(Utc::now);
        let decoded = stored
            .map(|stored| {
                FlowRecord::decode(flow_id, &stored.value).map(|record| (stored.version, record))
            })
            .transpose()?;
        Ok((decoded, now))
    }

    /// Best-effort read for mirroring; a failure reads as "unknown".
    pub(super) async fn snapshot(&self, flow_id: &str) -> Option<FlowRecord> {
        match self.load_stamped(flow_id).await {
            Ok((loaded, _)) => Some(loaded.map_or_else(FlowRecord::default, |(_, record)| record)),
            Err(error) => {
                log_store_failure(flow_id, "reading the record failed", &error);
                None
            }
        }
    }

    /// Read every flow's record once and mirror it into the flow's cell, so the first
    /// `status` call after `start` already shows the cluster's state. A flow whose read
    /// fails keeps its default status.
    pub(super) async fn preload(&self, flows: &[(Arc<str>, FlowRuntime)]) {
        let records =
            futures_util::future::join_all(flows.iter().map(|(id, _)| self.snapshot(id))).await;
        for ((_, rt), record) in flows.iter().zip(records) {
            if let Some(record) = record {
                rt.cell.send_modify(|cell| self.mirror(cell, &record));
            }
        }
    }

    /// Stamp and write `record` if the stored version is still `expected`.
    /// Returns `(Some(version), now)` when written, `(None, now)` on a conflict.
    async fn swap_stamped(
        &self,
        flow_id: &str,
        expected: Option<u64>,
        record: &mut FlowRecord,
    ) -> Result<(Option<u64>, DateTime<Utc>), CanoError> {
        record.written_by = self.instance_id.to_string();
        record.written_session = self.session;
        record.written_at = Utc::now();
        record.write_seq = self.writes.fetch_add(1, Ordering::Relaxed) + 1;
        let bytes = serde_json::to_vec(record).map_err(|e| {
            CanoError::scheduler_store(format!("flow '{flow_id}': record encoding failed: {e}"))
        })?;
        let (outcome, server_now) = guarded(
            self.ttl,
            self.store
                .compare_and_swap_stamped(flow_id, expected, bytes),
        )
        .await?;
        self.record_server_now(server_now);
        let now = server_now.unwrap_or_else(Utc::now);
        let ver = match outcome {
            CasOutcome::Written(version) => Some(version),
            CasOutcome::Conflict => None,
        };
        Ok((ver, now))
    }

    fn expires_mono_from(&self, swap_started: tokio::time::Instant) -> tokio::time::Instant {
        swap_started
            .checked_add(self.ttl)
            .unwrap_or_else(|| crate::workflow::deadline_after(self.ttl))
    }

    /// Try to take the flow for one run. See the module docs of
    /// [`Scheduler`](super::Scheduler) for the rules; each attempt is one compare-and-swap
    /// from the loaded version, re-loaded when another instance wins it.
    ///
    /// When `shutdown` is given (a scheduled loop), firing it before a claim swap starts
    /// aborts the attempt with `Ok(None)` so `stop` never waits on a hung read or starts
    /// a new swap after shutdown.
    pub(super) async fn claim(
        &self,
        flow_id: &str,
        lease_id: u64,
        policy: &BackoffPolicy,
        due: Due,
        shutdown: Option<&CancellationToken>,
        sent_lease: &std::sync::atomic::AtomicBool,
    ) -> Result<Option<Claim>, CanoError> {
        let deadline = crate::workflow::deadline_after(self.ttl);
        match tokio::time::timeout_at(
            deadline,
            self.claim_inner(flow_id, lease_id, policy, due, shutdown, sent_lease),
        )
        .await
        {
            Ok(res) => res,
            Err(_) => Err(CanoError::scheduler_store(format!(
                "flow '{flow_id}': claim timed out after {:?}",
                self.ttl
            ))),
        }
    }

    async fn claim_inner(
        &self,
        flow_id: &str,
        lease_id: u64,
        policy: &BackoffPolicy,
        due: Due,
        shutdown: Option<&CancellationToken>,
        sent_lease: &std::sync::atomic::AtomicBool,
    ) -> Result<Option<Claim>, CanoError> {
        let mut last_swap_started: Option<tokio::time::Instant> = None;
        let mut pending_unstarted_cleanup: Option<u64> = None;
        for _ in 0..CAS_ATTEMPTS {
            let (loaded, now) = match shutdown {
                Some(stop) => tokio::select! {
                    biased;
                    _ = stop.cancelled() => return Ok(None),
                    res = self.load_stamped(flow_id) => res?,
                },
                None => self.load_stamped(flow_id).await?,
            };
            if shutdown.is_some_and(CancellationToken::is_cancelled) {
                return Ok(None);
            }
            let (version, mut record) = match loaded {
                Some((version, record)) => (Some(version), record),
                None => (None, FlowRecord::default()),
            };

            if let Some(old_id) = pending_unstarted_cleanup
                && !record
                    .lease
                    .as_ref()
                    .is_some_and(|l| self.matches_lease(l, old_id))
            {
                self.remove_unstarted(flow_id, old_id);
                pending_unstarted_cleanup = None;
            }

            let mut abandoned = false;
            let mut resolved_unstarted: Option<u64> = None;
            if let Some(lease) = record.lease.clone() {
                if lease.expires_at > now {
                    if self.matches_lease(&lease, lease_id) {
                        // An earlier iteration of this same claim(lease_id) already
                        // committed (e.g. lost ACK + concurrent reset_flow).
                        let swap_started =
                            last_swap_started.unwrap_or_else(tokio::time::Instant::now);
                        let fencing_token = record.fencing_token;
                        let claimed_once_at = lease.claimed_once_at;
                        return Ok(Some(Claim::Won(HeldLease {
                            version: version.expect("loaded record with lease must have a version"),
                            id: lease_id,
                            fencing_token,
                            claimed_once_at,
                            record,
                            expires_mono: self.expires_mono_from(swap_started),
                            server_anchor: self.make_anchor(now),
                        })));
                    }
                    if !self.is_same_session(&lease) {
                        return Ok(Some(Claim::Refused {
                            reason: Refusal::Elsewhere {
                                owner: Arc::from(lease.owner.as_str()),
                                lease_expires: lease.expires_at,
                            },
                            record,
                        }));
                    }
                    if self.is_unstarted(flow_id, lease.id) {
                        // Prior unstarted claim on this session whose abort_claim gave up
                        // during store outage: restore pre-claim counters before due check.
                        lease.restore_into(&mut record);
                        record.cancelled(now);
                        record.lease = None;
                        record.clear_cancel_request();
                        resolved_unstarted = Some(lease.id);
                        pending_unstarted_cleanup = Some(lease.id);
                    } else {
                        // Same-session live lease not in `unstarted_leases` (e.g. a prior
                        // run whose release gave up): count it as an abandoned failure and
                        // clear it even if the flow is not currently due.
                        record.fail(
                            policy,
                            format!(
                                "lease abandoned: instance '{}' failed to release",
                                lease.owner
                            ),
                            now,
                        );
                        if record.paused && record.state != FlowState::Tripped {
                            record.state = FlowState::Paused;
                        }
                        record.lease = None;
                        record.clear_cancel_request();
                        abandoned = true;
                    }
                } else if self.is_same_session(&lease) && self.is_unstarted(flow_id, lease.id) {
                    lease.restore_into(&mut record);
                    record.cancelled(now);
                    record.lease = None;
                    record.clear_cancel_request();
                    resolved_unstarted = Some(lease.id);
                    pending_unstarted_cleanup = Some(lease.id);
                } else {
                    // The owner stopped renewing: count the lost run as a failure anchored
                    // at lease expiry, and write that even when the claim below is refused.
                    let failed_at = lease.expires_at.min(now);
                    record.fail(
                        policy,
                        format!("lease expired: instance '{}' stopped renewing", lease.owner),
                        failed_at,
                    );
                    if record.paused && record.state != FlowState::Tripped {
                        record.state = FlowState::Paused;
                    }
                    record.lease = None;
                    record.clear_cancel_request();
                    abandoned = true;
                }
            }

            let refusal = if record.state == FlowState::Tripped {
                Some(Refusal::Tripped)
            } else if record.state == FlowState::Paused || record.paused {
                Some(Refusal::Paused)
            } else if !due.is_due(&record, now) {
                Some(Refusal::NotDue)
            } else {
                None
            };

            if let Some(reason) = refusal {
                if !abandoned && resolved_unstarted.is_none() {
                    return Ok(Some(Claim::Refused { reason, record }));
                }
                if self
                    .swap_stamped(flow_id, version, &mut record)
                    .await?
                    .0
                    .is_some()
                {
                    if let Some(old_id) = resolved_unstarted {
                        self.remove_unstarted(flow_id, old_id);
                    }
                    #[cfg(feature = "metrics")]
                    if abandoned {
                        count_failure(flow_id, &record);
                    }
                    return Ok(Some(Claim::Refused { reason, record }));
                }
                continue;
            }

            let prev_run_count = Some(record.run_count);
            let prev_last_run = Some(record.last_run);
            let prev_last_tick = Some(record.last_tick);
            let claimed_once_at = match due {
                Due::OnceAt(run_at) => Some(run_at),
                _ => None,
            };

            record.fencing_token = record.fencing_token.saturating_add(1);
            let fencing_token = record.fencing_token;
            record.lease = Some(Lease {
                owner: self.instance_id.to_string(),
                session: self.session,
                id: lease_id,
                expires_at: plus(now, self.ttl),
                prev_run_count,
                prev_last_run,
                prev_last_tick,
                claimed_once_at,
            });
            record.run_count = record.run_count.saturating_add(1);
            record.last_run = Some(now);
            record.clear_cancel_request();
            if let Due::Cron(tick) = due {
                record.last_tick = Some(tick);
            }
            sent_lease.store(true, Ordering::Release);
            let swap_started = tokio::time::Instant::now();
            last_swap_started = Some(swap_started);
            if let (Some(version), swap_now) =
                self.swap_stamped(flow_id, version, &mut record).await?
            {
                if let Some(old_id) = resolved_unstarted {
                    self.remove_unstarted(flow_id, old_id);
                }
                #[cfg(feature = "metrics")]
                if abandoned {
                    count_failure(flow_id, &record);
                }
                return Ok(Some(Claim::Won(HeldLease {
                    version,
                    id: lease_id,
                    fencing_token,
                    claimed_once_at,
                    record,
                    expires_mono: self.expires_mono_from(swap_started),
                    server_anchor: self.make_anchor(swap_now),
                })));
            }
        }
        Err(contended(flow_id, "claim"))
    }

    /// Roll back an unstarted claim (`lease_id`): restores pre-claim `run_count`,
    /// `last_run` and `last_tick`, calls `cancelled(now)` and clears the lease if it still
    /// belongs to `(me, session, lease_id)`. Bounded by `min(ttl, 5s)`. If store failures
    /// prevent resolving it, remembers `(flow_id, lease_id)` for same-session recovery.
    pub(super) async fn abort_claim(&self, flow_id: &str, lease_id: u64) -> Option<FlowRecord> {
        let budget = self.ttl.min(MAX_ABORT_CLAIM_BUDGET);
        let deadline = crate::workflow::deadline_after(budget);
        let result = tokio::time::timeout_at(deadline, async {
            let mut conflicts = 0;
            let mut errors = 0u32;
            loop {
                match self.try_abort_claim(flow_id, lease_id).await {
                    Ok(AbortAttempt::Resolved {
                        record,
                        confirmed_cleared,
                    }) => return Some((*record, confirmed_cleared)),
                    Ok(AbortAttempt::Conflict) => {
                        conflicts += 1;
                        if conflicts >= CAS_ATTEMPTS {
                            return None;
                        }
                    }
                    Err(error) => {
                        errors += 1;
                        if errors > RELEASE_RETRIES {
                            log_store_failure(
                                flow_id,
                                "aborting unstarted claim failed; remembering lease",
                                &error,
                            );
                            return None;
                        }
                        log_store_failure(
                            flow_id,
                            "aborting unstarted claim failed; retrying",
                            &error,
                        );
                        let delay = (Duration::from_millis(50) * errors).min(budget / 4);
                        if !delay.is_zero() {
                            tokio::time::sleep(delay).await;
                        }
                    }
                }
            }
        })
        .await
        .unwrap_or(None);

        match result {
            Some((record, confirmed_cleared)) => {
                if confirmed_cleared {
                    self.remove_unstarted(flow_id, lease_id);
                } else {
                    // Retain for `2 * ttl` in case a timed-out claim swap commits late.
                    self.record_unstarted(flow_id, lease_id);
                }
                Some(record)
            }
            None => {
                self.record_unstarted(flow_id, lease_id);
                None
            }
        }
    }

    async fn try_abort_claim(
        &self,
        flow_id: &str,
        lease_id: u64,
    ) -> Result<AbortAttempt, CanoError> {
        let (loaded, now) = self.load_stamped(flow_id).await?;
        let Some((version, mut record)) = loaded else {
            return Ok(AbortAttempt::Resolved {
                record: Box::default(),
                confirmed_cleared: false,
            });
        };
        let Some(lease) = record.lease.take() else {
            return Ok(AbortAttempt::Resolved {
                record: Box::new(record),
                confirmed_cleared: false,
            });
        };
        if !self.matches_lease(&lease, lease_id) {
            record.lease = Some(lease);
            return Ok(AbortAttempt::Resolved {
                record: Box::new(record),
                confirmed_cleared: true,
            });
        }
        lease.restore_into(&mut record);
        record.cancelled(now);
        record.clear_cancel_request();
        Ok(
            match self
                .swap_stamped(flow_id, Some(version), &mut record)
                .await?
                .0
            {
                Some(_) => AbortAttempt::Resolved {
                    record: Box::new(record),
                    confirmed_cleared: true,
                },
                None => AbortAttempt::Conflict,
            },
        )
    }

    /// Renew `held` every `ttl / 3` for as long as it can; returns once the lease is
    /// lost, carrying the replacing record when another owner took it over (`None` when
    /// the record was removed or the lease ran out without an answer from the store). It
    /// runs alongside the flow and is dropped when the flow ends, so every await point
    /// keeps `held` consistent with what the store acknowledged or will be re-synchronised
    /// by the next conflict.
    pub(super) async fn keep_alive(&self, flow_id: &str, held: &mut HeldLease) -> KeepAliveEnd {
        let period = (self.ttl / 3).max(Duration::from_millis(1));
        loop {
            let remaining = held.remaining();
            if remaining.is_zero() {
                return KeepAliveEnd::Lost(None);
            }
            // Never sleep past the expiry: a lease that ran out is reported at once.
            tokio::time::sleep(period.min(remaining)).await;
            match self.renew_inner(flow_id, held, false).await {
                Renew::Renewed => {}
                Renew::Retry => {
                    let rem = held.remaining();
                    if rem.is_zero() {
                        return KeepAliveEnd::Lost(None);
                    }
                    let retry_wait = (rem / 2)
                        .clamp(Duration::from_millis(5), Duration::from_millis(200))
                        .min(rem);
                    tokio::time::sleep(retry_wait).await;
                }
                Renew::CancelRequested => return KeepAliveEnd::CancelRequested,
                Renew::Lost(record) => return KeepAliveEnd::Lost(record),
            }
        }
    }

    /// Continue renewing `held` after a cluster cancel was observed, so the run keeps
    /// ownership of its lease while draining saga compensations. Attempts an immediate
    /// renewal on entry before sleeping.
    pub(super) async fn keep_alive_after_cancel(
        &self,
        flow_id: &str,
        held: &mut HeldLease,
    ) -> Option<Box<FlowRecord>> {
        let period = (self.ttl / 3).max(Duration::from_millis(1));
        let mut first = true;
        loop {
            if !first {
                let remaining = held.remaining();
                if remaining.is_zero() {
                    return None;
                }
                tokio::time::sleep(period.min(remaining)).await;
            }
            first = false;
            match self.renew_inner(flow_id, held, true).await {
                Renew::Renewed | Renew::CancelRequested => {}
                Renew::Retry => {
                    let rem = held.remaining();
                    if rem.is_zero() {
                        return None;
                    }
                    let retry_wait = (rem / 2)
                        .clamp(Duration::from_millis(5), Duration::from_millis(200))
                        .min(rem);
                    tokio::time::sleep(retry_wait).await;
                }
                Renew::Lost(record) => return record,
            }
        }
    }

    #[cfg(test)]
    async fn renew(&self, flow_id: &str, held: &mut HeldLease) -> Renew {
        self.renew_inner(flow_id, held, false).await
    }

    /// One renewal round: `Lost` when the lease ran out or belongs to another owner (or
    /// no record is stored); `Renewed` when extended; `Retry` on a transient store
    /// problem while monotonic lease budget remains.
    async fn renew_inner(&self, flow_id: &str, held: &mut HeldLease, ignore_cancel: bool) -> Renew {
        let mut reextended = false;
        for _ in 0..CAS_ATTEMPTS {
            let remaining = held.remaining();
            if remaining.is_zero() {
                return Renew::Lost(None);
            }
            // No store call may outlive the lease it is renewing.
            let deadline = crate::workflow::deadline_after(remaining);

            let mut next = held.record.clone();
            if !ignore_cancel && next.cancel_matches(self.session, held.id) {
                return Renew::CancelRequested;
            }
            let est_now = held.authoritative_now(self);
            let prev_expires_at = held.record.lease.as_ref().map_or(est_now, |l| l.expires_at);
            let desired_expiry = plus(est_now, self.ttl).max(prev_expires_at);
            next.lease = Some(Lease {
                owner: self.instance_id.to_string(),
                session: self.session,
                id: held.id,
                expires_at: desired_expiry,
                prev_run_count: None,
                prev_last_run: None,
                prev_last_tick: None,
                claimed_once_at: held.claimed_once_at,
            });
            let swap_started = tokio::time::Instant::now();
            match tokio::time::timeout_at(
                deadline,
                self.swap_stamped(flow_id, Some(held.version), &mut next),
            )
            .await
            {
                Ok(Ok((Some(version), server_now))) => {
                    let server_remaining = (desired_expiry - server_now)
                        .to_std()
                        .unwrap_or(Duration::ZERO);
                    held.version = version;
                    held.record = next;
                    held.server_anchor = self.make_anchor(server_now);
                    held.expires_mono = self
                        .expires_mono_from(swap_started)
                        .min(crate::workflow::deadline_after(server_remaining));
                    if server_remaining.is_zero() {
                        return Renew::Lost(None);
                    }
                    if self.has_server_clock.load(Ordering::Acquire)
                        && server_remaining < self.ttl / 2
                        && !reextended
                    {
                        reextended = true;
                        continue;
                    }
                    return Renew::Renewed;
                }
                Ok(Ok((None, _))) => {}
                Ok(Err(error)) => {
                    log_store_failure(flow_id, "lease renewal failed", &error);
                    return if held.remaining().is_zero() {
                        Renew::Lost(None)
                    } else {
                        Renew::Retry
                    };
                }
                Err(_) => return Renew::Lost(None),
            }

            // Someone changed the record (`reset_flow` / `cancel_flow_cluster` on another
            // instance): follow it while this exact lease (`held.id`) is still ours,
            // keeping existing `held.expires_mono` since the lease was not extended here.
            match tokio::time::timeout_at(deadline, self.load_stamped(flow_id)).await {
                Ok(Ok((Some((version, record)), server_now)))
                    if record
                        .lease
                        .as_ref()
                        .is_some_and(|lease| self.matches_lease(lease, held.id)) =>
                {
                    let cancel_req = !ignore_cancel && record.cancel_matches(self.session, held.id);
                    held.version = version;
                    held.record = record;
                    held.server_anchor = self.make_anchor(server_now);
                    if cancel_req {
                        return Renew::CancelRequested;
                    }
                }
                Ok(Ok((other, _))) => {
                    return Renew::Lost(other.map(|(_, record)| Box::new(record)));
                }
                Ok(Err(error)) => {
                    log_store_failure(flow_id, "lease renewal failed", &error);
                    return if held.remaining().is_zero() {
                        Renew::Lost(None)
                    } else {
                        Renew::Retry
                    };
                }
                Err(_) => return Renew::Lost(None),
            }
        }
        if held.remaining().is_zero() {
            Renew::Lost(None)
        } else {
            Renew::Retry
        }
    }

    /// Record a finished run and clear the lease. Attempts an optimistic 1-RTT swap
    /// directly from `held` first, falling back to `load` + `matches_lease` + `swap` on
    /// conflict or error. Retries store errors a few times within one lease TTL before
    /// giving up.
    pub(super) async fn release(
        &self,
        flow_id: &str,
        held: &HeldLease,
        policy: &BackoffPolicy,
        result: &CanoResult<()>,
    ) -> Release {
        let deadline = crate::workflow::deadline_after(self.ttl);
        let mut conflicts = 0;
        let mut errors = 0;
        let mut try_optimistic = true;
        let mut last_write_seq: Option<u64> = None;
        loop {
            let fut = async {
                if try_optimistic {
                    self.try_release_optimistic(flow_id, held, policy, result, &mut last_write_seq)
                        .await
                } else {
                    self.try_release(
                        flow_id,
                        held.id,
                        held.claimed_once_at,
                        policy,
                        result,
                        &mut last_write_seq,
                    )
                    .await
                }
            };
            let attempt = match tokio::time::timeout_at(deadline, fut).await {
                Ok(attempt) => attempt,
                Err(_) => {
                    #[cfg(feature = "tracing")]
                    tracing::error!(
                        flow_id,
                        ttl = ?self.ttl,
                        "scheduler store: releasing the lease timed out; it will expire"
                    );
                    return Release::GaveUp;
                }
            };
            match attempt {
                Ok(ReleaseAttempt::Written(record)) => {
                    #[cfg(feature = "metrics")]
                    if matches!(result, Err(e) if !e.is_cancelled()) {
                        count_failure(flow_id, &record);
                    }
                    return Release::Written(record);
                }
                Ok(ReleaseAttempt::NotHeld(record)) => return Release::NotHeld(record),
                Ok(ReleaseAttempt::Conflict) => {
                    try_optimistic = false;
                    conflicts += 1;
                    if conflicts >= CAS_ATTEMPTS {
                        log_store_failure(
                            flow_id,
                            "releasing the lease lost every swap; it will expire",
                            &contended(flow_id, "release"),
                        );
                        return Release::GaveUp;
                    }
                }
                Err(error) => {
                    try_optimistic = false;
                    errors += 1;
                    if errors > RELEASE_RETRIES {
                        #[cfg(feature = "tracing")]
                        tracing::error!(
                            flow_id,
                            error = %error,
                            "scheduler store: releasing the lease failed; it will expire"
                        );
                        return Release::GaveUp;
                    }
                    log_store_failure(flow_id, "releasing the lease failed; retrying", &error);
                    if tokio::time::timeout_at(
                        deadline,
                        tokio::time::sleep(RELEASE_BACKOFF * errors),
                    )
                    .await
                    .is_err()
                    {
                        #[cfg(feature = "tracing")]
                        tracing::error!(
                            flow_id,
                            error = %error,
                            "scheduler store: releasing the lease failed before expiry; it will expire"
                        );
                        return Release::GaveUp;
                    }
                }
            }
        }
    }

    async fn try_release_optimistic(
        &self,
        flow_id: &str,
        held: &HeldLease,
        policy: &BackoffPolicy,
        result: &CanoResult<()>,
        last_write_seq: &mut Option<u64>,
    ) -> Result<ReleaseAttempt, CanoError> {
        let mut record = held.record.clone();
        record.apply_result(
            policy,
            result,
            held.authoritative_now(self),
            held.claimed_once_at,
        );
        let swapped = self
            .swap_stamped(flow_id, Some(held.version), &mut record)
            .await;
        *last_write_seq = Some(record.write_seq);
        Ok(match swapped?.0 {
            Some(_) => ReleaseAttempt::Written(record),
            None => ReleaseAttempt::Conflict,
        })
    }

    async fn try_release(
        &self,
        flow_id: &str,
        lease_id: u64,
        claimed_once_at: Option<DateTime<Utc>>,
        policy: &BackoffPolicy,
        result: &CanoResult<()>,
        last_write_seq: &mut Option<u64>,
    ) -> Result<ReleaseAttempt, CanoError> {
        let (loaded, now) = self.load_stamped(flow_id).await?;
        let Some((version, mut record)) = loaded else {
            return Ok(ReleaseAttempt::NotHeld(None));
        };
        if !record
            .lease
            .as_ref()
            .is_some_and(|lease| self.matches_lease(lease, lease_id))
        {
            if record.lease.is_none()
                && let Some(seq) = *last_write_seq
                && record.written_by == *self.instance_id
                && record.written_session == self.session
                && record.write_seq == seq
            {
                return Ok(ReleaseAttempt::Written(record));
            }
            return Ok(ReleaseAttempt::NotHeld(Some(record)));
        }
        let once_at =
            claimed_once_at.or_else(|| record.lease.as_ref().and_then(|l| l.claimed_once_at));
        record.apply_result(policy, result, now, once_at);
        let swapped = self.swap_stamped(flow_id, Some(version), &mut record).await;
        *last_write_seq = Some(record.write_seq);
        Ok(match swapped?.0 {
            Some(_) => ReleaseAttempt::Written(record),
            None => ReleaseAttempt::Conflict,
        })
    }

    /// Clear the failure streak and backoff window in the shared record, and clear any
    /// expired lease while leaving a live lease intact. A flow with no record is already
    /// clean.
    pub(super) async fn reset(&self, flow_id: &str) -> Result<FlowRecord, CanoError> {
        let deadline = crate::workflow::deadline_after(self.ttl);
        tokio::time::timeout_at(deadline, async {
            for _ in 0..CAS_ATTEMPTS {
                let (loaded, now) = self.load_stamped(flow_id).await?;
                let Some((version, mut record)) = loaded else {
                    return Ok(FlowRecord::default());
                };
                let mut cleared_same_session = None;
                if let Some(lease) = record.lease.clone()
                    && lease.expires_at <= now
                {
                    if self.is_same_session(&lease) {
                        if self.is_unstarted(flow_id, lease.id) {
                            lease.restore_into(&mut record);
                        }
                        cleared_same_session = Some(lease.id);
                    }
                    record.lease = None;
                    record.clear_cancel_request();
                }
                record.failure_streak = 0;
                record.next_eligible = None;
                record.last_error = None;
                record.state = if record.paused {
                    FlowState::Paused
                } else {
                    FlowState::Idle
                };
                if self
                    .swap_stamped(flow_id, Some(version), &mut record)
                    .await?
                    .0
                    .is_some()
                {
                    if let Some(lease_id) = cleared_same_session {
                        self.remove_unstarted(flow_id, lease_id);
                    }
                    return Ok(record);
                }
            }
            Err(contended(flow_id, "reset"))
        })
        .await
        .unwrap_or_else(|_| {
            Err(CanoError::scheduler_store(format!(
                "flow '{flow_id}': reset timed out after {:?}",
                self.ttl
            )))
        })
    }

    /// Ask the current lease holder (possibly another instance) to cancel its in-flight run.
    /// Returns `Ok(true)` if a live lease was marked for cancellation, `Ok(false)` if idle.
    pub(super) async fn request_cancel(&self, flow_id: &str) -> Result<bool, CanoError> {
        let deadline = crate::workflow::deadline_after(self.ttl);
        tokio::time::timeout_at(deadline, async {
            for _ in 0..CAS_ATTEMPTS {
                let (loaded, now) = self.load_stamped(flow_id).await?;
                let Some((version, mut record)) = loaded else {
                    return Ok(false);
                };
                let Some(lease) = record.lease.as_ref().filter(|l| l.expires_at > now) else {
                    return Ok(false);
                };
                record.cancel_requested_lease_id = Some(lease.id);
                record.cancel_requested_session = Some(lease.session);
                if self
                    .swap_stamped(flow_id, Some(version), &mut record)
                    .await?
                    .0
                    .is_some()
                {
                    return Ok(true);
                }
            }
            Err(contended(flow_id, "request_cancel"))
        })
        .await
        .unwrap_or_else(|_| {
            Err(CanoError::scheduler_store(format!(
                "flow '{flow_id}': request_cancel timed out after {:?}",
                self.ttl
            )))
        })
    }

    /// Persist `Paused` (or clear it back to `Idle`) in the shared record.
    pub(super) async fn set_paused(
        &self,
        flow_id: &str,
        paused: bool,
    ) -> Result<FlowRecord, CanoError> {
        let deadline = crate::workflow::deadline_after(self.ttl);
        tokio::time::timeout_at(deadline, async {
            for _ in 0..CAS_ATTEMPTS {
                let (loaded, now) = self.load_stamped(flow_id).await?;
                let (version, mut record) = match loaded {
                    Some((v, r)) => (Some(v), r),
                    None => (None, FlowRecord::default()),
                };
                record.paused = paused;
                if paused {
                    if record.state != FlowState::Tripped {
                        record.state = FlowState::Paused;
                    }
                } else if record.state == FlowState::Paused {
                    if record.failure_streak > 0 && record.in_backoff(now) {
                        record.state = FlowState::Backoff;
                    } else {
                        record.state = FlowState::Idle;
                    }
                }
                if self
                    .swap_stamped(flow_id, version, &mut record)
                    .await?
                    .0
                    .is_some()
                {
                    return Ok(record);
                }
            }
            Err(contended(flow_id, "set_paused"))
        })
        .await
        .unwrap_or_else(|_| {
            Err(CanoError::scheduler_store(format!(
                "flow '{flow_id}': set_paused timed out after {:?}",
                self.ttl
            )))
        })
    }

    /// Copy `record` into the local cell. The status is left alone while a local run
    /// is in flight: `Running` always wins over what the store says.
    pub(super) fn mirror(&self, cell: &mut FlowCell, record: &FlowRecord) {
        cell.mirrored = Some(record.clone());
        cell.paused = record.paused;
        let info = &mut cell.info;
        info.run_count = record.run_count;
        info.last_run = record.last_run;
        info.failure_streak = record.failure_streak;
        info.next_eligible = record.next_eligible;
        if info.status != Status::Running {
            info.status = record.status(&self.instance_id, self.session, self.estimated_now());
        }
    }

    /// Compute the status of `cell` at `now` from its last mirrored record, used when a
    /// cached `RunningElsewhere` lease has expired locally.
    pub(super) fn normalized_status(&self, cell: &FlowCell, now: DateTime<Utc>) -> Status {
        cell.mirrored.as_ref().map_or(Status::Idle, |record| {
            record.status(&self.instance_id, self.session, now)
        })
    }

    /// End the local run: drop its token, leave `Running`, then mirror `record` when
    /// there is one (otherwise the flow is `Idle`).
    pub(super) fn settle(&self, cell: &mut FlowCell, record: Option<&FlowRecord>) {
        cell.claiming = false;
        cell.run_token = None;
        cell.info.status = Status::Idle;
        if let Some(record) = record {
            self.mirror(cell, record);
        }
    }
}

#[cfg(test)]
mod tests;
