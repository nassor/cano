//! # Circuit Breaker — Fail-Fast Protection for Flaky Dependencies
//!
//! **Availability:** since `0.11.0` · **wasm-supported**
//!
//! A [`CircuitBreaker`] short-circuits calls to a failing dependency so the system
//! degrades gracefully instead of hammering a broken backend with retries.
//!
//! State machine:
//!
//! - **`Closed`** — calls flow through. Each consecutive failure increments a counter;
//!   when the counter reaches `failure_threshold` the breaker trips to `Open`.
//!   A success resets the counter.
//! - **`Open { until }`** — every call is rejected with [`CanoError::CircuitOpen`]
//!   without invoking the underlying task. After `reset_timeout` elapses the next
//!   `try_acquire` call lazily transitions the breaker into `HalfOpen`.
//! - **`HalfOpen`** — at most `half_open_max_calls` trial calls are admitted concurrently.
//!   Each trial that returns success bumps a success counter; once that counter
//!   reaches `half_open_max_calls` the breaker closes. Any failure during HalfOpen
//!   immediately reopens the breaker (with a fresh `until = now + reset_timeout`).
//!
//! ## Default integration: wire into `TaskConfig`
//!
//! The recommended path is to attach the breaker to a [`crate::task::TaskConfig`] via
//! [`crate::task::TaskConfig::with_circuit_breaker`]. The retry loop in
//! [`crate::task::run_with_retries`] then:
//!
//! 1. Calls [`CircuitBreaker::try_acquire`] **before** each attempt — an open breaker
//!    short-circuits the entire retry loop with [`CanoError::CircuitOpen`] (no retries
//!    consumed, no task body invocation).
//! 2. Records the attempt's outcome **after** it returns — so the breaker observes the
//!    call's success/failure before the workflow propagates it.
//!
//! ```rust
//! use std::time::Duration;
//! use cano::prelude::*;
//!
//! let breaker = CircuitBreaker::new(CircuitPolicy {
//!     failure_threshold: 5,
//!     reset_timeout: Duration::from_secs(30),
//!     half_open_max_calls: 1,
//! });
//!
//! // Clones share one state machine.
//! let config = TaskConfig::new().with_circuit_breaker(breaker.clone());
//! # let _ = config;
//! ```
//!
//! Sharing one breaker across multiple tasks lets the trip from any task protect every
//! task that depends on the same flaky resource.
//!
//! ## Advanced: register as a `Resource`
//!
//! [`CircuitBreaker`] also implements [`Resource`] (no-op lifecycle) so it can be
//! registered in [`Resources`] and looked up by type inside a task body. **This bypasses
//! the retry-loop integration**: callers must invoke [`try_acquire`](CircuitBreaker::try_acquire),
//! [`record_success`](CircuitBreaker::record_success), and
//! [`record_failure`](CircuitBreaker::record_failure) themselves, and they lose both
//! (a) the automatic retry-loop short-circuit on `CircuitOpen` and (b) the
//! before-call/after-call ordering guarantee that `with_circuit_breaker` provides. Use
//! this only for advanced cases where one task body needs to share one breaker across
//! several internal sub-calls.
//!
//! [`Resources`]: crate::resource::Resources
//! [`Resource`]: crate::resource::Resource

use crate::error::CanoError;
use crate::resource::Resource;
use crate::sync::Mutex;
use cano_macros::resource;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[cfg(feature = "tracing")]
use tracing::info;

const TAG_MASK: u64 = 0b11;
const TAG_CLOSED: u64 = 0;
const TAG_OPEN: u64 = 1;
const TAG_HALF_OPEN: u64 = 2;
const HAS_FAILURES_BIT: u64 = 1u64 << 2;
const EPOCH_SHIFT: u32 = 3;
const EPOCH_MASK: u64 = (1u64 << 61) - 1;

#[inline]
const fn pack_state(epoch: u64, has_failures: bool, tag: u64) -> u64 {
    let fail_bit = if has_failures { HAS_FAILURES_BIT } else { 0 };
    ((epoch & EPOCH_MASK) << EPOCH_SHIFT) | fail_bit | (tag & TAG_MASK)
}

/// Policy parameters controlling [`CircuitBreaker`] state transitions.
#[derive(Debug, Clone)]
pub struct CircuitPolicy {
    /// Consecutive failures in `Closed` that trip the breaker into `Open`.
    pub failure_threshold: u32,
    /// Time spent in `Open` before the next `try_acquire` lazily promotes to `HalfOpen`.
    pub reset_timeout: Duration,
    /// Cap on concurrent trial calls admitted while `HalfOpen`, **and** the number of
    /// consecutive trial successes required to close the breaker.
    ///
    /// These two roles are intentionally fused: any failure during `HalfOpen`
    /// immediately reopens the breaker, so to reach the close-threshold every admitted
    /// trial must succeed. Setting this to `N > 1` therefore means "admit up to `N`
    /// concurrent probes; close only after `N` of them have all succeeded". The
    /// default is `1` — one probe, one success closes — which is the right choice for
    /// almost every workload.
    pub half_open_max_calls: u32,
}

impl Default for CircuitPolicy {
    fn default() -> Self {
        Self {
            failure_threshold: 5,
            reset_timeout: Duration::from_secs(30),
            half_open_max_calls: 1,
        }
    }
}

/// The current state of a [`CircuitBreaker`].
///
/// Returned from [`CircuitBreaker::state`] for inspection / observability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircuitState {
    /// Calls flow through. Failures are counted toward the trip threshold.
    Closed,
    /// All calls are rejected until `until`.
    Open {
        /// The earliest instant at which the breaker may transition to `HalfOpen`.
        until: Instant,
    },
    /// A bounded number of trial calls are admitted to probe the dependency.
    HalfOpen,
}

#[derive(Debug)]
struct Inner {
    state: CircuitState,
    consecutive_failures: u32,
    half_open_in_flight: u32,
    half_open_successes: u32,
    /// Monotonic epoch bumped on every state transition. Permits capture the
    /// epoch at issuance; outcomes from a stale epoch are ignored at
    /// consumption time. This prevents a slow caller — whose call straddles
    /// one or more `Open ↔ HalfOpen ↔ Closed` transitions — from corrupting
    /// the *next* state-machine session by bumping its counters.
    epoch: u64,
}

impl Inner {
    fn new() -> Self {
        Self {
            state: CircuitState::Closed,
            consecutive_failures: 0,
            half_open_in_flight: 0,
            half_open_successes: 0,
            epoch: 0,
        }
    }

    fn reset_half_open(&mut self) {
        self.half_open_in_flight = 0;
        self.half_open_successes = 0;
    }

    fn bump_epoch(&mut self) {
        self.epoch = self.epoch.wrapping_add(1) & EPOCH_MASK;
    }

    /// Apply a state transition: install the new state, reset the half-open
    /// counters, and bump the epoch so any in-flight permits from the prior
    /// session are filtered as stale.
    fn transition(&mut self, new_state: CircuitState) {
        self.state = new_state;
        self.reset_half_open();
        self.bump_epoch();
    }
}

#[derive(Debug)]
struct BreakerInner {
    policy: CircuitPolicy,
    created_at: Instant,
    /// Packed `(epoch << 3) | (has_failures << 2) | state_tag` for lock-free
    /// `Closed` / `Open` fast paths and single-load stale-epoch filtering.
    packed: AtomicU64,
    /// `Open` expiry as nanoseconds since `created_at` (`u64::MAX` when saturated).
    open_until_nanos: AtomicU64,
    state: Mutex<Inner>,
}

impl BreakerInner {
    fn sync_open_deadline(&self, until: Instant) {
        let nanos = until
            .saturating_duration_since(self.created_at)
            .as_nanos()
            .min(u128::from(u64::MAX)) as u64;
        self.open_until_nanos.store(nanos, Ordering::Release);
    }

    fn try_acquire_raw(&self) -> Result<(bool, u64), CanoError> {
        let p = self.packed.load(Ordering::Acquire);
        let tag = p & TAG_MASK;
        if tag == TAG_CLOSED {
            #[cfg(feature = "metrics")]
            crate::metrics::circuit_acquire("acquired");
            return Ok((false, p >> EPOCH_SHIFT));
        }
        if tag == TAG_OPEN {
            let until_ns = self.open_until_nanos.load(Ordering::Acquire);
            if self.created_at.elapsed().as_nanos() < u128::from(until_ns)
                && self.packed.load(Ordering::Acquire) == p
            {
                #[cfg(feature = "metrics")]
                crate::metrics::circuit_acquire("rejected");
                return Err(CanoError::circuit_open(
                    "circuit breaker open: rejecting call",
                ));
            }
        }

        let mut inner = self.state.lock();

        // Lazy Open -> HalfOpen transition. We only flip when a caller actually
        // tries to acquire; no background task is required. The epoch bump
        // here invalidates any still-in-flight permits issued during the prior
        // Open / Closed session, so their outcomes won't corrupt this probe.
        if let CircuitState::Open { until } = inner.state
            && Instant::now() >= until
        {
            inner.transition(CircuitState::HalfOpen);
            self.packed.store(
                pack_state(inner.epoch, false, TAG_HALF_OPEN),
                Ordering::Release,
            );
            #[cfg(feature = "tracing")]
            info!(
                half_open_max_calls = self.policy.half_open_max_calls,
                "circuit breaker transition: Open -> HalfOpen"
            );
            #[cfg(feature = "metrics")]
            crate::metrics::circuit_transition("open_to_halfopen");
        }

        let epoch = inner.epoch;
        let result = match inner.state {
            CircuitState::Closed => Ok((false, epoch)),
            CircuitState::Open { .. } => Err(CanoError::circuit_open(
                "circuit breaker open: rejecting call",
            )),
            CircuitState::HalfOpen => {
                if inner.half_open_in_flight >= self.policy.half_open_max_calls {
                    Err(CanoError::circuit_half_open_busy(
                        "circuit breaker half-open: trial slot exhausted",
                    ))
                } else {
                    inner.half_open_in_flight += 1;
                    Ok((true, epoch))
                }
            }
        };
        drop(inner);
        #[cfg(feature = "metrics")]
        crate::metrics::circuit_acquire(if result.is_ok() {
            "acquired"
        } else {
            "rejected"
        });
        result
    }

    fn record_success_raw(&self, was_half_open: bool, permit_epoch: u64) {
        let p = self.packed.load(Ordering::Acquire);
        if permit_epoch != (p >> EPOCH_SHIFT) {
            // Stale outcome from a prior epoch — skip accounting and metrics.
            return;
        }
        if !was_half_open && (p & (HAS_FAILURES_BIT | TAG_MASK)) == TAG_CLOSED {
            #[cfg(feature = "metrics")]
            crate::metrics::circuit_outcome("success");
            return;
        }

        let mut inner = self.state.lock();

        // Re-check under the lock in case a transition raced past the fast path.
        if permit_epoch != inner.epoch {
            return;
        }
        #[cfg(feature = "metrics")]
        crate::metrics::circuit_outcome("success");

        if was_half_open && inner.half_open_in_flight > 0 {
            inner.half_open_in_flight -= 1;
        }

        match inner.state {
            CircuitState::Closed => {
                if inner.consecutive_failures != 0 {
                    inner.consecutive_failures = 0;
                    self.packed.store(
                        pack_state(inner.epoch, false, TAG_CLOSED),
                        Ordering::Release,
                    );
                }
            }
            CircuitState::HalfOpen => {
                inner.half_open_successes = inner.half_open_successes.saturating_add(1);
                if inner.half_open_successes >= self.policy.half_open_max_calls {
                    inner.consecutive_failures = 0;
                    inner.transition(CircuitState::Closed);
                    self.packed.store(
                        pack_state(inner.epoch, false, TAG_CLOSED),
                        Ordering::Release,
                    );
                    #[cfg(feature = "tracing")]
                    info!(
                        successes = self.policy.half_open_max_calls,
                        "circuit breaker transition: HalfOpen -> Closed"
                    );
                    #[cfg(feature = "metrics")]
                    crate::metrics::circuit_transition("halfopen_to_closed");
                }
            }
            CircuitState::Open { .. } => {
                // Unreachable when epoch is current — any transition out of
                // Closed/HalfOpen would have bumped the epoch.
                debug_assert!(
                    false,
                    "record_success on Open with current epoch is unreachable; epoch tracking should have filtered the stale outcome"
                );
            }
        }
    }

    fn do_record_failure(&self, was_half_open: bool, permit_epoch: u64) {
        if permit_epoch != (self.packed.load(Ordering::Acquire) >> EPOCH_SHIFT) {
            return;
        }

        let mut inner = self.state.lock();

        // Stale outcome from a prior epoch — see `record_success_raw` for rationale.
        // Skip the metric too, so stale permits can't inflate the totals.
        if permit_epoch != inner.epoch {
            return;
        }
        #[cfg(feature = "metrics")]
        crate::metrics::circuit_outcome("failure");

        if was_half_open && inner.half_open_in_flight > 0 {
            inner.half_open_in_flight -= 1;
        }

        match inner.state {
            CircuitState::Closed => {
                inner.consecutive_failures = inner.consecutive_failures.saturating_add(1);
                if inner.consecutive_failures >= self.policy.failure_threshold {
                    let until = open_deadline(self.policy.reset_timeout);
                    inner.transition(CircuitState::Open { until });
                    self.sync_open_deadline(until);
                    self.packed
                        .store(pack_state(inner.epoch, false, TAG_OPEN), Ordering::Release);
                    #[cfg(feature = "tracing")]
                    info!(
                        failure_threshold = self.policy.failure_threshold,
                        reset_timeout_ms = self.policy.reset_timeout.as_millis() as u64,
                        "circuit breaker transition: Closed -> Open"
                    );
                    #[cfg(feature = "metrics")]
                    crate::metrics::circuit_transition("closed_to_open");
                } else if inner.consecutive_failures == 1 {
                    self.packed
                        .store(pack_state(inner.epoch, true, TAG_CLOSED), Ordering::Release);
                }
            }
            CircuitState::HalfOpen => {
                // `consecutive_failures` is only read in the Closed arm; the path back
                // to Closed (via HalfOpen -> Closed) resets it. No write needed here.
                let until = open_deadline(self.policy.reset_timeout);
                inner.transition(CircuitState::Open { until });
                self.sync_open_deadline(until);
                self.packed
                    .store(pack_state(inner.epoch, false, TAG_OPEN), Ordering::Release);
                #[cfg(feature = "tracing")]
                info!(
                    reset_timeout_ms = self.policy.reset_timeout.as_millis() as u64,
                    "circuit breaker transition: HalfOpen -> Open"
                );
                #[cfg(feature = "metrics")]
                crate::metrics::circuit_transition("halfopen_to_open");
            }
            CircuitState::Open { .. } => {
                // Unreachable when epoch is current; the epoch check above filters
                // stale outcomes from prior state-machine sessions.
                debug_assert!(
                    false,
                    "record_failure on Open with current epoch is unreachable; epoch tracking should have filtered the stale outcome"
                );
            }
        }
    }
}

/// A reusable circuit breaker.
///
/// **Availability:** since `0.11.0` · **wasm-supported**
///
/// Cheap to clone (`Arc` internally). Share one breaker across every task that
/// depends on the same external resource so a trip from any caller protects every
/// caller. See the [module documentation](self) for the state-machine semantics.
#[derive(Debug, Clone)]
pub struct CircuitBreaker {
    inner: Arc<BreakerInner>,
}

/// Upper bound on `CircuitPolicy::half_open_max_calls`.
///
/// Pathological values (very close to [`u32::MAX`]) would either silently never close
/// the breaker — once `half_open_successes` reaches its `saturating_add` ceiling no
/// further increment can land — or just take effectively forever to do so. Either way
/// it's a configuration mistake, so we reject it at construction.
const HALF_OPEN_MAX_CALLS_LIMIT: u32 = u32::MAX / 2;

/// Compute the `Open` cool-down deadline, saturating on overflow.
///
/// `Instant + Duration` panics when the addition would overflow the platform's
/// time representation, so a pathological `reset_timeout` (e.g. `Duration::MAX`)
/// must never take the process down. On overflow we fall back to the longest
/// representable offset *below* the requested timeout, which keeps the breaker
/// open for all practical purposes.
fn open_deadline(reset_timeout: Duration) -> Instant {
    let now = Instant::now();
    match now.checked_add(reset_timeout) {
        Some(until) => until,
        None => {
            // Bisect the timeout to find the longest prefix that still fits the
            // platform's time representation. Runs only on the overflow path;
            // normal operation pays nothing.
            let mut fit = Duration::ZERO;
            let mut probe = reset_timeout;
            while !probe.is_zero() {
                let candidate = fit.saturating_add(probe);
                if candidate <= reset_timeout && now.checked_add(candidate).is_some() {
                    fit = candidate;
                }
                probe /= 2;
            }
            now + fit
        }
    }
}

impl CircuitBreaker {
    /// Construct a breaker in the `Closed` state.
    ///
    /// # Panics
    ///
    /// Panics if `policy.failure_threshold == 0`,
    /// `policy.half_open_max_calls == 0`, or
    /// `policy.half_open_max_calls > u32::MAX / 2`:
    ///
    /// - `failure_threshold == 0` is nonsensical: every failed call would meet the
    ///   trip threshold before any positive failure count exists.
    /// - `0` would deadlock the breaker permanently in `HalfOpen` (no probe could ever
    ///   be admitted, so the success counter could never advance).
    /// - Values approaching `u32::MAX` interact badly with the `saturating_add` on
    ///   `half_open_successes` — either the counter saturates before the threshold is
    ///   reached and the breaker never closes, or recovery takes effectively forever.
    ///
    /// Misconfigured policies are programmer errors caught at construction, before any
    /// task runs — consistent with the panic in `Resources::insert` for duplicate keys.
    pub fn new(policy: CircuitPolicy) -> Self {
        assert!(
            policy.failure_threshold >= 1,
            "CircuitPolicy::failure_threshold must be >= 1; 0 would make the breaker trip semantics nonsensical"
        );
        assert!(
            policy.half_open_max_calls >= 1,
            "CircuitPolicy::half_open_max_calls must be >= 1; 0 deadlocks the breaker in HalfOpen (no trial would ever be admitted)"
        );
        assert!(
            policy.half_open_max_calls <= HALF_OPEN_MAX_CALLS_LIMIT,
            "CircuitPolicy::half_open_max_calls must be <= {HALF_OPEN_MAX_CALLS_LIMIT}; got {} (values near u32::MAX may prevent the breaker from ever closing)",
            policy.half_open_max_calls
        );
        Self {
            inner: Arc::new(BreakerInner {
                policy,
                created_at: Instant::now(),
                packed: AtomicU64::new(pack_state(0, false, TAG_CLOSED)),
                open_until_nanos: AtomicU64::new(0),
                state: Mutex::new(Inner::new()),
            }),
        }
    }

    /// Return the policy this breaker was constructed with.
    #[inline]
    pub fn policy(&self) -> &CircuitPolicy {
        &self.inner.policy
    }

    /// Inspect the current state. Useful for observability and tests.
    pub fn state(&self) -> CircuitState {
        let inner = self.inner.state.lock();
        inner.state
    }

    /// Attempt to acquire permission to make a call.
    ///
    /// Returns a [`Permit`] that the caller must consume by calling
    /// [`record_success`](Self::record_success) or [`record_failure`](Self::record_failure)
    /// once the call completes. If neither is called the permit's `Drop` impl treats
    /// the call as a failure — this keeps the in-flight counter accurate even on panic
    /// or early return.
    ///
    /// # Errors
    ///
    /// Returns [`CanoError::CircuitOpen`] when the breaker is `Open` (and the cool-down
    /// has not elapsed), or [`CanoError::CircuitHalfOpenBusy`] when `HalfOpen` already
    /// has `half_open_max_calls` trials in flight — the breaker has recovered but every
    /// probe slot is occupied, so callers can distinguish the two back-off strategies.
    pub fn try_acquire(&self) -> Result<Permit, CanoError> {
        self.inner.try_acquire_raw().map(|(was_half_open, epoch)| {
            Permit::new(Arc::clone(&self.inner), was_half_open, epoch)
        })
    }

    #[inline]
    pub(crate) fn try_acquire_borrowed(&self) -> Result<BorrowedPermit<'_>, CanoError> {
        self.inner
            .try_acquire_raw()
            .map(|(was_half_open, epoch)| BorrowedPermit {
                inner: &self.inner,
                was_half_open,
                consumed: false,
                epoch,
            })
    }

    /// Record a successful call, consuming the permit.
    ///
    /// In `Closed` this resets the consecutive-failure counter. In `HalfOpen` it bumps
    /// the success counter and closes the breaker once `half_open_max_calls` successes
    /// have been observed.
    pub fn record_success(&self, mut permit: Permit) {
        permit.consumed = true;
        self.inner
            .record_success_raw(permit.was_half_open, permit.epoch);
    }

    #[inline]
    pub(crate) fn record_success_borrowed(&self, mut permit: BorrowedPermit<'_>) {
        permit.consumed = true;
        self.inner
            .record_success_raw(permit.was_half_open, permit.epoch);
    }

    /// Record a failed call, consuming the permit.
    ///
    /// In `Closed` this increments the consecutive-failure counter and trips the breaker
    /// when the threshold is reached. In `HalfOpen` it immediately reopens the breaker
    /// with a fresh cool-down deadline.
    pub fn record_failure(&self, mut permit: Permit) {
        permit.consumed = true;
        self.inner
            .do_record_failure(permit.was_half_open, permit.epoch);
    }

    #[inline]
    pub(crate) fn record_failure_borrowed(&self, mut permit: BorrowedPermit<'_>) {
        permit.consumed = true;
        self.inner
            .do_record_failure(permit.was_half_open, permit.epoch);
    }
}

#[resource]
impl Resource for CircuitBreaker {}

/// A token that authorises one call against a [`CircuitBreaker`].
///
/// Consume it by passing it to [`CircuitBreaker::record_success`] or
/// [`CircuitBreaker::record_failure`]. If a `Permit` is dropped without being
/// consumed it is treated as a failure — this keeps the in-flight counter accurate
/// when the caller panics or returns early.
#[must_use = "drop a Permit only as a deliberate failure signal; pass it to record_success or record_failure to indicate the call outcome"]
pub struct Permit {
    inner: Arc<BreakerInner>,
    was_half_open: bool,
    consumed: bool,
    /// Epoch the permit was issued in. Used at consumption time to ignore
    /// outcomes whose state-machine session is no longer current.
    epoch: u64,
}

impl Permit {
    fn new(inner: Arc<BreakerInner>, was_half_open: bool, epoch: u64) -> Self {
        Self {
            inner,
            was_half_open,
            consumed: false,
            epoch,
        }
    }
}

impl std::fmt::Debug for Permit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Permit")
            .field("was_half_open", &self.was_half_open)
            .field("consumed", &self.consumed)
            .field("epoch", &self.epoch)
            .finish()
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        if !self.consumed {
            self.inner.do_record_failure(self.was_half_open, self.epoch);
        }
    }
}

/// Borrowed internal permit used by the retry loop to skip per-attempt `Arc` refcount RMWs.
pub(crate) struct BorrowedPermit<'a> {
    inner: &'a BreakerInner,
    was_half_open: bool,
    consumed: bool,
    epoch: u64,
}

impl Drop for BorrowedPermit<'_> {
    #[inline]
    fn drop(&mut self) {
        if !self.consumed {
            self.inner.do_record_failure(self.was_half_open, self.epoch);
        }
    }
}

#[cfg(all(test, feature = "runtime-tokio"))]
mod tests {
    use super::*;

    fn fast_policy() -> CircuitPolicy {
        CircuitPolicy {
            failure_threshold: 3,
            reset_timeout: Duration::from_millis(20),
            half_open_max_calls: 2,
        }
    }

    #[test]
    fn closed_initial_state() {
        let breaker = CircuitBreaker::new(fast_policy());
        assert_eq!(breaker.state(), CircuitState::Closed);
    }

    #[test]
    fn opens_after_threshold_failures() {
        let breaker = CircuitBreaker::new(fast_policy());
        for _ in 0..3 {
            let permit = breaker.try_acquire().unwrap();
            breaker.record_failure(permit);
        }
        assert!(matches!(breaker.state(), CircuitState::Open { .. }));

        let err = breaker.try_acquire().unwrap_err();
        assert_eq!(err.category(), "circuit_open");
    }

    #[test]
    fn success_resets_consecutive_failures() {
        let breaker = CircuitBreaker::new(fast_policy());
        for _ in 0..2 {
            let p = breaker.try_acquire().unwrap();
            breaker.record_failure(p);
        }
        // One success resets the counter, so two more failures should not trip yet.
        let p = breaker.try_acquire().unwrap();
        breaker.record_success(p);
        for _ in 0..2 {
            let p = breaker.try_acquire().unwrap();
            breaker.record_failure(p);
        }
        assert_eq!(breaker.state(), CircuitState::Closed);
    }

    #[tokio::test]
    async fn open_to_half_open_after_reset_timeout() {
        let breaker = CircuitBreaker::new(fast_policy());
        for _ in 0..3 {
            let p = breaker.try_acquire().unwrap();
            breaker.record_failure(p);
        }
        assert!(matches!(breaker.state(), CircuitState::Open { .. }));

        tokio::time::sleep(Duration::from_millis(40)).await;

        // Lazy transition: try_acquire flips Open -> HalfOpen.
        let permit = breaker.try_acquire().unwrap();
        assert_eq!(breaker.state(), CircuitState::HalfOpen);
        breaker.record_success(permit);
    }

    #[tokio::test]
    async fn half_open_full_success_closes() {
        let breaker = CircuitBreaker::new(fast_policy());
        for _ in 0..3 {
            let p = breaker.try_acquire().unwrap();
            breaker.record_failure(p);
        }
        tokio::time::sleep(Duration::from_millis(40)).await;

        // half_open_max_calls = 2, so two consecutive successes close the breaker.
        let p1 = breaker.try_acquire().unwrap();
        breaker.record_success(p1);
        let p2 = breaker.try_acquire().unwrap();
        breaker.record_success(p2);
        assert_eq!(breaker.state(), CircuitState::Closed);
    }

    #[tokio::test]
    async fn half_open_failure_reopens() {
        let breaker = CircuitBreaker::new(fast_policy());
        for _ in 0..3 {
            let p = breaker.try_acquire().unwrap();
            breaker.record_failure(p);
        }
        tokio::time::sleep(Duration::from_millis(40)).await;

        let p = breaker.try_acquire().unwrap();
        assert_eq!(breaker.state(), CircuitState::HalfOpen);
        breaker.record_failure(p);
        assert!(matches!(breaker.state(), CircuitState::Open { .. }));
    }

    #[tokio::test]
    async fn half_open_caps_concurrent_trials() {
        let breaker = CircuitBreaker::new(fast_policy());
        for _ in 0..3 {
            let p = breaker.try_acquire().unwrap();
            breaker.record_failure(p);
        }
        tokio::time::sleep(Duration::from_millis(40)).await;

        // half_open_max_calls = 2: two trial permits in flight, third must be rejected.
        let p1 = breaker.try_acquire().unwrap();
        let p2 = breaker.try_acquire().unwrap();
        let err = breaker.try_acquire().unwrap_err();
        // Distinct variant from a hard-open rejection: the breaker has recovered
        // but every trial slot is occupied.
        assert_eq!(err.category(), "circuit_half_open_busy");
        assert!(matches!(err, CanoError::CircuitHalfOpenBusy(_)));
        breaker.record_success(p1);
        breaker.record_success(p2);
    }

    #[test]
    fn dropped_permit_counts_as_failure() {
        let breaker = CircuitBreaker::new(fast_policy());
        for _ in 0..3 {
            let _p = breaker.try_acquire().unwrap();
            // _p drops here without consume → treated as failure.
        }
        assert!(matches!(breaker.state(), CircuitState::Open { .. }));
    }

    #[test]
    fn shared_breaker_trips_for_all_callers() {
        // Two callers share one breaker; failures from caller A trip it for caller B.
        let breaker = CircuitBreaker::new(fast_policy());
        let breaker_a = breaker.clone();
        let breaker_b = breaker.clone();

        for _ in 0..3 {
            let p = breaker_a.try_acquire().unwrap();
            breaker_a.record_failure(p);
        }

        let err = breaker_b.try_acquire().unwrap_err();
        assert_eq!(err.category(), "circuit_open");
    }

    #[test]
    #[should_panic(expected = "half_open_max_calls must be >= 1")]
    fn rejects_zero_half_open_max_calls() {
        // Misconfigured policy: zero trial slots would deadlock the breaker
        // permanently in HalfOpen. Construction must fail loudly.
        let _ = CircuitBreaker::new(CircuitPolicy {
            failure_threshold: 1,
            reset_timeout: Duration::from_millis(1),
            half_open_max_calls: 0,
        });
    }

    #[test]
    #[should_panic(expected = "failure_threshold must be >= 1")]
    fn rejects_zero_failure_threshold() {
        let _ = CircuitBreaker::new(CircuitPolicy {
            failure_threshold: 0,
            reset_timeout: Duration::from_millis(1),
            half_open_max_calls: 1,
        });
    }

    #[tokio::test]
    async fn stale_closed_permit_does_not_close_a_later_half_open() {
        // Reproduces the epoch-tracking concern: a Closed permit issued before
        // a trip is consumed during a later HalfOpen probe. Without epoch
        // tracking, `record_success` would see `state == HalfOpen` and bump
        // half_open_successes — closing the breaker on a stale outcome that
        // was never a probe call. With epoch tracking the stale outcome must
        // be ignored and the HalfOpen probe must still need its own success
        // to close the breaker.
        let breaker = CircuitBreaker::new(CircuitPolicy {
            failure_threshold: 2,
            reset_timeout: Duration::from_millis(20),
            half_open_max_calls: 1,
        });

        // Acquire a permit while still Closed — this is the "slow caller".
        let stale_permit = breaker.try_acquire().unwrap();
        assert_eq!(breaker.state(), CircuitState::Closed);

        // Trip the breaker via two other failures (independent of the stale permit).
        for _ in 0..2 {
            let p = breaker.try_acquire().unwrap();
            breaker.record_failure(p);
        }
        assert!(matches!(breaker.state(), CircuitState::Open { .. }));

        // Wait out the cool-down so the next try_acquire promotes to HalfOpen.
        tokio::time::sleep(Duration::from_millis(40)).await;
        // Provoke the lazy promotion without consuming the trial slot.
        let probe_permit = breaker.try_acquire().unwrap();
        assert_eq!(breaker.state(), CircuitState::HalfOpen);

        // Now consume the *stale* permit with a success. With epoch tracking
        // this is a no-op — it must NOT close the breaker.
        breaker.record_success(stale_permit);
        assert_eq!(
            breaker.state(),
            CircuitState::HalfOpen,
            "stale Closed-epoch success must not close a later HalfOpen"
        );

        // The actual probe still needs its own success to close.
        breaker.record_success(probe_permit);
        assert_eq!(breaker.state(), CircuitState::Closed);
    }

    #[test]
    fn open_state_is_debug_loggable() {
        // Operators typically log breaker state via Debug; pin the format so
        // accidental refactors that drop the `Open { until }` shape are caught.
        let breaker = CircuitBreaker::new(fast_policy());
        for _ in 0..3 {
            let p = breaker.try_acquire().unwrap();
            breaker.record_failure(p);
        }
        let dbg = format!("{:?}", breaker.state());
        assert!(
            dbg.starts_with("Open { until:"),
            "expected Debug to start with `Open {{ until:`, got: {dbg}"
        );
    }

    #[test]
    #[should_panic(expected = "must be <=")]
    fn rejects_pathological_half_open_max_calls() {
        // Values near u32::MAX would either saturate half_open_successes before
        // crossing the threshold or take effectively forever — both classed as
        // misconfiguration and rejected at construction.
        let _ = CircuitBreaker::new(CircuitPolicy {
            failure_threshold: 1,
            reset_timeout: Duration::from_millis(1),
            half_open_max_calls: u32::MAX,
        });
    }

    #[tokio::test]
    async fn open_half_open_open_round_trip() {
        // Full lifecycle: trip → cool-down → HalfOpen → probe fails → re-Open
        // → cool-down → HalfOpen → probe succeeds → Closed.
        let breaker = CircuitBreaker::new(CircuitPolicy {
            failure_threshold: 2,
            reset_timeout: Duration::from_millis(20),
            half_open_max_calls: 1,
        });

        // 1. Trip from Closed.
        for _ in 0..2 {
            let p = breaker.try_acquire().unwrap();
            breaker.record_failure(p);
        }
        assert!(matches!(breaker.state(), CircuitState::Open { .. }));

        // 2. Cool-down → HalfOpen → failed probe → re-Open with fresh deadline.
        tokio::time::sleep(Duration::from_millis(40)).await;
        let p = breaker.try_acquire().unwrap();
        assert_eq!(breaker.state(), CircuitState::HalfOpen);
        breaker.record_failure(p);
        assert!(matches!(breaker.state(), CircuitState::Open { .. }));

        // 3. Second cool-down → HalfOpen → successful probe → Closed.
        tokio::time::sleep(Duration::from_millis(40)).await;
        let p = breaker.try_acquire().unwrap();
        assert_eq!(breaker.state(), CircuitState::HalfOpen);
        breaker.record_success(p);
        assert_eq!(breaker.state(), CircuitState::Closed);

        // 4. Sanity: the closed breaker once again admits calls and fresh
        //    failures count toward a new threshold (counters were reset).
        for _ in 0..2 {
            let p = breaker.try_acquire().unwrap();
            breaker.record_failure(p);
        }
        assert!(matches!(breaker.state(), CircuitState::Open { .. }));
    }

    // ----- edge cases -----

    #[test]
    fn policy_accessor_returns_configuration() {
        let breaker = CircuitBreaker::new(fast_policy());
        assert_eq!(breaker.policy().failure_threshold, 3);
        assert_eq!(breaker.policy().half_open_max_calls, 2);
    }

    #[test]
    fn default_policy_trips_after_five_failures() {
        // Default: failure_threshold 5, reset_timeout 30s, half_open_max_calls 1.
        let breaker = CircuitBreaker::new(CircuitPolicy::default());
        assert_eq!(breaker.state(), CircuitState::Closed);
        for _ in 0..5 {
            let p = breaker.try_acquire().unwrap();
            breaker.record_failure(p);
        }
        assert!(matches!(breaker.state(), CircuitState::Open { .. }));
    }

    #[test]
    fn closed_failures_below_threshold_do_not_trip() {
        let breaker = CircuitBreaker::new(fast_policy()); // threshold 3
        for _ in 0..2 {
            let p = breaker.try_acquire().unwrap();
            breaker.record_failure(p);
        }
        assert_eq!(breaker.state(), CircuitState::Closed); // 2 < 3
    }

    #[tokio::test]
    async fn dropped_half_open_trial_permit_reopens() {
        // An unconsumed trial permit dropped during HalfOpen is treated as a failure -> reopen
        // (the RAII failure path, exercised in HalfOpen rather than Closed).
        let breaker = CircuitBreaker::new(CircuitPolicy {
            failure_threshold: 1,
            reset_timeout: Duration::from_millis(20),
            half_open_max_calls: 1,
        });
        let p = breaker.try_acquire().unwrap();
        breaker.record_failure(p);
        assert!(matches!(breaker.state(), CircuitState::Open { .. }));
        tokio::time::sleep(Duration::from_millis(40)).await;
        {
            let _trial = breaker.try_acquire().unwrap();
            assert_eq!(breaker.state(), CircuitState::HalfOpen);
            // `_trial` drops here unconsumed -> recorded as a failure -> reopen.
        }
        assert!(matches!(breaker.state(), CircuitState::Open { .. }));
    }

    #[tokio::test]
    async fn consuming_a_half_open_trial_frees_a_slot() {
        // max_calls = 3: fill all three trial slots, the fourth is rejected; consuming one
        // (success) decrements the in-flight count so a fresh trial is admitted into the slot.
        let breaker = CircuitBreaker::new(CircuitPolicy {
            failure_threshold: 1,
            reset_timeout: Duration::from_millis(20),
            half_open_max_calls: 3,
        });
        let p = breaker.try_acquire().unwrap();
        breaker.record_failure(p);
        tokio::time::sleep(Duration::from_millis(40)).await;

        let p1 = breaker.try_acquire().unwrap(); // promotes to HalfOpen, slot 1
        let p2 = breaker.try_acquire().unwrap(); // slot 2
        let p3 = breaker.try_acquire().unwrap(); // slot 3 (full)
        assert_eq!(breaker.state(), CircuitState::HalfOpen);
        assert_eq!(
            breaker.try_acquire().unwrap_err().category(),
            "circuit_half_open_busy" // fourth rejected — slots exhausted
        );

        breaker.record_success(p1); // frees a slot; successes 1 of 3 -> still HalfOpen
        assert_eq!(breaker.state(), CircuitState::HalfOpen);
        let p4 = breaker
            .try_acquire()
            .expect("a slot freed by the consumed trial admits a fresh probe");

        // Close it out: the third success crosses the threshold.
        breaker.record_success(p2);
        breaker.record_success(p3);
        assert_eq!(breaker.state(), CircuitState::Closed);
        // p4 is now stale (the close bumped the epoch); consuming it is a no-op.
        breaker.record_success(p4);
        assert_eq!(breaker.state(), CircuitState::Closed);
    }

    #[tokio::test]
    async fn pathological_reset_timeout_does_not_panic_and_keeps_breaker_open() {
        // `Instant + Duration` panics on overflow, so a pathological reset_timeout
        // (Duration::MAX) must saturate instead of crashing the process — and the
        // saturated deadline must still keep the breaker open.
        let breaker = CircuitBreaker::new(CircuitPolicy {
            failure_threshold: 1,
            reset_timeout: Duration::MAX,
            half_open_max_calls: 1,
        });
        let p = breaker.try_acquire().unwrap();
        breaker.record_failure(p);
        assert!(matches!(breaker.state(), CircuitState::Open { .. }));

        // Still open after a generous sleep — the saturated deadline is far in the future.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            matches!(breaker.try_acquire(), Err(CanoError::CircuitOpen(_))),
            "saturated deadline must keep the breaker open"
        );
    }

    #[tokio::test]
    async fn half_open_partial_success_does_not_carry_across_a_reopen() {
        // max_calls = 2: one success then a failure reopens. The prior success must NOT persist,
        // so after the next promotion two FRESH successes are required to close.
        let breaker = CircuitBreaker::new(fast_policy()); // threshold 3, max_calls 2
        for _ in 0..3 {
            let p = breaker.try_acquire().unwrap();
            breaker.record_failure(p);
        }
        tokio::time::sleep(Duration::from_millis(40)).await;

        let p1 = breaker.try_acquire().unwrap(); // HalfOpen, slot 1
        let p2 = breaker.try_acquire().unwrap(); // slot 2
        breaker.record_success(p1); // successes 1 of 2
        breaker.record_failure(p2); // any failure reopens; the success counter is discarded
        assert!(matches!(breaker.state(), CircuitState::Open { .. }));

        tokio::time::sleep(Duration::from_millis(40)).await;
        let q1 = breaker.try_acquire().unwrap(); // fresh HalfOpen, successes start at 0
        breaker.record_success(q1);
        assert_eq!(
            breaker.state(),
            CircuitState::HalfOpen,
            "one fresh success must not close — the pre-reopen success did not carry over"
        );
        let q2 = breaker.try_acquire().unwrap();
        breaker.record_success(q2);
        assert_eq!(breaker.state(), CircuitState::Closed);
    }

    #[tokio::test]
    async fn stale_half_open_permit_ignored_after_reopen() {
        // Two trials in flight; one fails and reopens (epoch bumps). The other, consumed late, is
        // stale and must be ignored — it cannot close or otherwise mutate the reopened breaker.
        let breaker = CircuitBreaker::new(CircuitPolicy {
            failure_threshold: 1,
            reset_timeout: Duration::from_millis(20),
            half_open_max_calls: 2,
        });
        let p = breaker.try_acquire().unwrap();
        breaker.record_failure(p);
        tokio::time::sleep(Duration::from_millis(40)).await;

        let p1 = breaker.try_acquire().unwrap(); // HalfOpen
        let p2 = breaker.try_acquire().unwrap();
        breaker.record_failure(p1); // reopens; epoch bumps -> p2 is now stale
        assert!(matches!(breaker.state(), CircuitState::Open { .. }));
        breaker.record_success(p2); // stale -> no-op
        assert!(
            matches!(breaker.state(), CircuitState::Open { .. }),
            "a stale HalfOpen success must not mutate the reopened breaker"
        );
    }

    #[test]
    fn stale_closed_failure_ignored_after_trip() {
        // A Closed permit consumed *as a failure* after the breaker has already tripped (via other
        // failures) is stale and must be ignored — this also guards the `unreachable` Open-arm
        // debug_assert in do_record_failure from firing on a stale outcome.
        let breaker = CircuitBreaker::new(CircuitPolicy {
            failure_threshold: 2,
            reset_timeout: Duration::from_secs(60),
            half_open_max_calls: 1,
        });
        let stale = breaker.try_acquire().unwrap(); // Closed, epoch 0
        for _ in 0..2 {
            let p = breaker.try_acquire().unwrap();
            breaker.record_failure(p);
        }
        assert!(matches!(breaker.state(), CircuitState::Open { .. }));
        breaker.record_failure(stale); // epoch mismatch -> no-op, no panic
        assert!(matches!(breaker.state(), CircuitState::Open { .. }));
    }

    #[test]
    fn concurrent_failures_trip_without_corruption() {
        // Many threads hammer try_acquire + record_failure on one shared breaker. The state
        // machine (a std Mutex) must stay consistent: the breaker ends Open and never panics or
        // deadlocks. Plain threads (the breaker is synchronous) keep the load light.
        let breaker = CircuitBreaker::new(CircuitPolicy {
            failure_threshold: 5,
            reset_timeout: Duration::from_secs(60),
            half_open_max_calls: 1,
        });
        std::thread::scope(|s| {
            for _ in 0..6 {
                let b = breaker.clone();
                s.spawn(move || {
                    for _ in 0..30 {
                        if let Ok(permit) = b.try_acquire() {
                            b.record_failure(permit);
                        }
                    }
                });
            }
        });
        // 6 × 30 attempts ≫ threshold 5 -> Open; state() reads cleanly (no poison / deadlock).
        assert!(matches!(breaker.state(), CircuitState::Open { .. }));
    }

    #[test]
    fn circuit_breaker_size_is_single_arc() {
        assert_eq!(
            std::mem::size_of::<CircuitBreaker>(),
            std::mem::size_of::<Arc<()>>()
        );
    }

    #[test]
    fn borrowed_permit_success_failure_and_drop() {
        let breaker = CircuitBreaker::new(CircuitPolicy {
            failure_threshold: 2,
            reset_timeout: Duration::from_secs(60),
            half_open_max_calls: 1,
        });
        let p = breaker.try_acquire_borrowed().unwrap();
        breaker.record_success_borrowed(p);
        assert_eq!(breaker.state(), CircuitState::Closed);

        let p = breaker.try_acquire_borrowed().unwrap();
        breaker.record_failure_borrowed(p);
        assert_eq!(breaker.state(), CircuitState::Closed);

        {
            let _dropped = breaker.try_acquire_borrowed().unwrap();
        }
        assert!(matches!(breaker.state(), CircuitState::Open { .. }));
        assert!(matches!(
            breaker.try_acquire_borrowed(),
            Err(CanoError::CircuitOpen(_))
        ));
    }

    #[test]
    fn concurrent_transitions_under_atomic_fast_path() {
        let breaker = CircuitBreaker::new(CircuitPolicy {
            failure_threshold: 2,
            reset_timeout: Duration::from_millis(5),
            half_open_max_calls: 2,
        });
        std::thread::scope(|s| {
            for tid in 0..8 {
                let b = breaker.clone();
                s.spawn(move || {
                    for i in 0..200 {
                        match b.try_acquire() {
                            Ok(permit) => match (tid + i) % 5 {
                                0 => b.record_failure(permit),
                                1 => drop(permit),
                                _ => b.record_success(permit),
                            },
                            Err(CanoError::CircuitOpen(_) | CanoError::CircuitHalfOpenBusy(_)) => {
                                if i % 20 == 0 {
                                    std::thread::sleep(Duration::from_millis(6));
                                }
                            }
                            Err(other) => panic!("unexpected error: {other:?}"),
                        }
                    }
                });
            }
        });
        let _ = breaker.state();
    }

    #[test]
    fn packed_has_failures_bit_resets_and_filters_stale_epoch() {
        let breaker = CircuitBreaker::new(CircuitPolicy {
            failure_threshold: 2,
            reset_timeout: Duration::from_millis(5),
            half_open_max_calls: 1,
        });

        // One failure followed by a success resets the counter via the packed bit.
        let p = breaker.try_acquire().unwrap();
        breaker.record_failure(p);
        let p = breaker.try_acquire().unwrap();
        breaker.record_success(p);
        let p = breaker.try_acquire().unwrap();
        breaker.record_failure(p);
        assert_eq!(breaker.state(), CircuitState::Closed);

        // Reset back to a clean Closed state before testing stale-epoch filtering.
        let p = breaker.try_acquire().unwrap();
        breaker.record_success(p);

        // Hold an epoch-0 permit across Closed -> Open -> HalfOpen -> Closed.
        let stale = breaker.try_acquire().unwrap();
        let f1 = breaker.try_acquire().unwrap();
        let f2 = breaker.try_acquire().unwrap();
        breaker.record_failure(f1);
        breaker.record_failure(f2);
        assert!(matches!(breaker.state(), CircuitState::Open { .. }));

        std::thread::sleep(Duration::from_millis(10));
        let probe = breaker.try_acquire().unwrap();
        assert_eq!(breaker.state(), CircuitState::HalfOpen);
        breaker.record_success(probe);
        assert_eq!(breaker.state(), CircuitState::Closed);

        // Record 1 failure in the new Closed epoch; the stale epoch-0 success must not reset it.
        let new_fail1 = breaker.try_acquire().unwrap();
        breaker.record_failure(new_fail1);
        assert_eq!(breaker.state(), CircuitState::Closed);

        breaker.record_success(stale);
        assert_eq!(breaker.state(), CircuitState::Closed);

        let new_fail2 = breaker.try_acquire().unwrap();
        breaker.record_failure(new_fail2);
        assert!(matches!(breaker.state(), CircuitState::Open { .. }));
    }
}

#[cfg(all(test, feature = "metrics", feature = "runtime-tokio"))]
mod metrics_tests {
    use super::*;
    use crate::metrics::test_support::*;
    use std::time::Duration;

    #[test]
    fn closed_to_open_and_outcomes_are_recorded() {
        let ((), rows) = run_with_recorder(|| async {
            let b = CircuitBreaker::new(CircuitPolicy {
                failure_threshold: 2,
                reset_timeout: Duration::from_secs(60),
                half_open_max_calls: 1,
            });
            let p = b.try_acquire().unwrap();
            b.record_success(p);
            let p = b.try_acquire().unwrap();
            b.record_failure(p);
            let p = b.try_acquire().unwrap();
            b.record_failure(p);
            assert!(b.try_acquire().is_err());
        });
        assert_eq!(
            counter(
                &rows,
                "cano_circuit_acquires_total",
                &[("result", "acquired")]
            ),
            3
        );
        assert_eq!(
            counter(
                &rows,
                "cano_circuit_acquires_total",
                &[("result", "rejected")]
            ),
            1
        );
        assert_eq!(
            counter(
                &rows,
                "cano_circuit_outcomes_total",
                &[("outcome", "success")]
            ),
            1
        );
        assert_eq!(
            counter(
                &rows,
                "cano_circuit_outcomes_total",
                &[("outcome", "failure")]
            ),
            2
        );
        assert_eq!(
            counter(
                &rows,
                "cano_circuit_transitions_total",
                &[("transition", "closed_to_open")]
            ),
            1
        );
    }

    #[test]
    fn dropped_unconsumed_permit_counts_as_failure() {
        let ((), rows) = run_with_recorder(|| async {
            let b = CircuitBreaker::new(CircuitPolicy::default());
            let _p = b.try_acquire().unwrap();
        });
        assert_eq!(
            counter(
                &rows,
                "cano_circuit_outcomes_total",
                &[("outcome", "failure")]
            ),
            1
        );
    }

    #[test]
    fn half_open_transitions_are_recorded() {
        // Exercise the recovery-side transitions the closed_to_open test doesn't reach:
        // open_to_halfopen (lazy promotion) and halfopen_to_closed (successful probe).
        let ((), rows) = run_with_recorder(|| async {
            let b = CircuitBreaker::new(CircuitPolicy {
                failure_threshold: 1,
                reset_timeout: Duration::from_millis(20),
                half_open_max_calls: 1,
            });
            let p = b.try_acquire().unwrap();
            b.record_failure(p); // closed -> open
            tokio::time::sleep(Duration::from_millis(40)).await;
            let p = b.try_acquire().unwrap(); // open -> halfopen (lazy)
            b.record_success(p); // halfopen -> closed
        });
        assert_eq!(
            counter(
                &rows,
                "cano_circuit_transitions_total",
                &[("transition", "closed_to_open")]
            ),
            1
        );
        assert_eq!(
            counter(
                &rows,
                "cano_circuit_transitions_total",
                &[("transition", "open_to_halfopen")]
            ),
            1
        );
        assert_eq!(
            counter(
                &rows,
                "cano_circuit_transitions_total",
                &[("transition", "halfopen_to_closed")]
            ),
            1
        );
    }
}
