//! # TimerTask — Wait-Then-Transition Processing Model
//!
//! **Availability:** since `0.15.0` · **wasm-supported**
//!
//! A [`TimerTask`] sleeps for a [`Duration`](std::time::Duration) (or until a monotonic
//! [`Instant`](std::time::Instant) is reached) and then transitions to the next state. It
//! replaces the manual `PollTask + sleep + check` boilerplate users write when all they actually
//! need is "pause here, then continue": a [`PollTask`](crate::task::PollTask) re-evaluates a
//! condition on every wake-up, whereas a `TimerTask` schedules **a single** timer sleep
//! and wakes exactly once.
//!
//! ## When to use `TimerTask`
//!
//! - **Cool-down / debounce**: wait a fixed delay before the next step (rate-pacing, backoff
//!   between externally-triggered phases).
//! - **Deferred hand-off**: resume after a known delay via [`TimerOutcome::Until`].
//! - **Deliberate pauses** in a workflow that don't depend on polling an external condition.
//!
//! If you need to *re-check a condition* while waiting, use a
//! [`PollTask`](crate::task::PollTask) instead.
//!
//! Every [`TimerTask`] automatically implements [`Task`](crate::task::Task) via a per-impl-site
//! companion `impl Task<S> for T` emitted by the `#[task::timer]` macro, so you register one with
//! [`Workflow::register`](crate::workflow::Workflow::register) exactly like any other task.
//!
//! ## Recovery: durable wall-clock deadlines
//!
//! When a [`CheckpointStore`](crate::checkpoint::CheckpointStore) is attached, the engine
//! resolves the outcome returned by `wait()` into an absolute Unix epoch millisecond
//! deadline and appends a
//! [`RowKind::TimerDeadline`](crate::checkpoint::RowKind::TimerDeadline) row before
//! sleeping. On [`Workflow::resume_from`](crate::workflow::Workflow::resume_from), the
//! engine skips `wait()` and sleeps only the remaining time (firing immediately if the
//! deadline has already passed). Use [`TimerOutcome::UntilUnixMillis`] or
//! `TimerOutcome::until_utc` (feature `scheduler`) to specify an explicit wall-clock
//! target. Without a checkpoint store, a crashed timer re-runs `wait()` from scratch.
//!
//! ## Quick Start
//!
//! ```rust
//! use cano::prelude::*;
//! use std::time::Duration;
//!
//! #[derive(Debug, Clone, PartialEq, Eq, Hash)]
//! enum Step { Wait, Done }
//!
//! struct CoolDown;
//!
//! #[task::timer(state = Step)]
//! impl CoolDown {
//!     async fn wait(&self, _res: &Resources) -> Result<TimerOutcome, CanoError> {
//!         Ok(TimerOutcome::Duration(Duration::from_millis(50)))
//!     }
//!
//!     async fn after_wait(&self, _res: &Resources) -> Result<Step, CanoError> {
//!         Ok(Step::Done)
//!     }
//! }
//!
//! # #[tokio::main]
//! # async fn main() -> Result<(), CanoError> {
//! let workflow = Workflow::bare()
//!     .register(Step::Wait, CoolDown)
//!     .add_exit_state(Step::Done);
//!
//! let result = workflow.orchestrate(Step::Wait).await?;
//! assert_eq!(result, Step::Done);
//! # Ok(())
//! # }
//! ```
//!
//! ## Bounding the wait
//!
//! A `TimerTask` runs as a single dispatch attempt, so an `attempt_timeout` from
//! [`TimerTask::config`] caps the whole wait. If the timer hasn't fired by then, the workflow
//! receives [`CanoError::Timeout`]:
//!
//! ```rust
//! use cano::prelude::*;
//! use std::time::Duration;
//!
//! #[derive(Debug, Clone, PartialEq, Eq, Hash)]
//! enum Step { Wait, Done }
//!
//! struct BoundedTimer;
//!
//! #[task::timer(state = Step)]
//! impl BoundedTimer {
//!     fn config(&self) -> TaskConfig {
//!         TaskConfig::new().with_attempt_timeout(Duration::from_secs(5))
//!     }
//!
//!     async fn wait(&self, _res: &Resources) -> Result<TimerOutcome, CanoError> {
//!         Ok(TimerOutcome::Duration(Duration::from_millis(10)))
//!     }
//!
//!     async fn after_wait(&self, _res: &Resources) -> Result<Step, CanoError> {
//!         Ok(Step::Done)
//!     }
//! }
//! ```
//!
//! ## The trait-impl form
//!
//! You can also write the full `impl TimerTask<S> for T` header explicitly:
//!
//! ```rust
//! use cano::prelude::*;
//! use std::time::Duration;
//!
//! #[derive(Debug, Clone, PartialEq, Eq, Hash)]
//! enum Step { Wait, Done }
//!
//! struct TraitTimer;
//!
//! #[task::timer]
//! impl TimerTask<Step> for TraitTimer {
//!     async fn wait(&self, _res: &Resources) -> Result<TimerOutcome, CanoError> {
//!         Ok(TimerOutcome::Duration(Duration::from_millis(10)))
//!     }
//!     async fn after_wait(&self, _res: &Resources) -> Result<Step, CanoError> {
//!         Ok(Step::Done)
//!     }
//! }
//! ```

use crate::error::CanoError;
use crate::resource::Resources;
use crate::task::TaskConfig;
use std::borrow::Cow;
use std::fmt;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// TimerOutcome — how long to wait before transitioning
// ---------------------------------------------------------------------------

/// The outcome returned by [`TimerTask::wait`]: how long the engine should sleep before
/// calling [`after_wait`](TimerTask::after_wait).
///
/// - [`TimerOutcome::Duration`] — sleep for a relative duration from now.
/// - [`TimerOutcome::Until`] — sleep until a monotonic [`Instant`]. An instant in the past fires
///   immediately (no sleep).
///
/// Note that [`Instant`] is a **monotonic, process-relative** clock reading — not a
/// wall-clock/calendar time, and not meaningful across a process restart. When a
/// checkpoint store is attached, the engine persists the resolved epoch deadline so a
/// resumed run sleeps only the remaining time; see the
/// [module-level recovery note](self#recovery-durable-wall-clock-deadlines).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimerOutcome {
    /// Sleep for this duration, then transition. `Duration::ZERO` transitions immediately.
    Duration(Duration),
    /// Sleep until this monotonic [`Instant`], then transition. A past instant fires immediately.
    Until(Instant),
    /// Sleep until this absolute Unix epoch timestamp (milliseconds), then transition.
    /// Survives process restarts when a checkpoint store is attached.
    UntilUnixMillis(u64),
}

impl TimerOutcome {
    /// Build a durable wall-clock deadline from a `chrono::DateTime<Utc>`.
    #[cfg(feature = "scheduler")]
    #[must_use]
    pub fn until_utc(dt: chrono::DateTime<chrono::Utc>) -> Self {
        let ms = u64::try_from(dt.timestamp_millis()).unwrap_or(0);
        Self::UntilUnixMillis(ms)
    }

    /// Resolve this outcome to an absolute Unix epoch millisecond deadline relative to `now_ms`.
    pub(crate) fn to_unix_millis_from(&self, now_ms: u64) -> u64 {
        match self {
            Self::Duration(d) => {
                now_ms.saturating_add(u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            }
            Self::Until(i) => {
                let rem = i.saturating_duration_since(Instant::now());
                now_ms.saturating_add(u64::try_from(rem.as_millis()).unwrap_or(u64::MAX))
            }
            Self::UntilUnixMillis(ms) => *ms,
        }
    }

    /// Resolve this outcome to an absolute Unix epoch millisecond deadline.
    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn to_unix_millis(&self) -> u64 {
        self.to_unix_millis_from(crate::rt::unix_millis_now())
    }
}

// ---------------------------------------------------------------------------
// TimerTask trait
// ---------------------------------------------------------------------------

/// A "wait-then-transition" processing model that sleeps once for the
/// [`TimerOutcome`] returned by [`wait`](TimerTask::wait), then routes via
/// [`after_wait`](TimerTask::after_wait).
///
/// **Availability:** since `0.15.0` · **wasm-supported**
///
/// # Generic Types
///
/// - **`TState`**: The state enum used by the workflow (`Clone + Debug + Send + Sync`).
///
/// # Default config
///
/// Like [`PollTask`](crate::task::PollTask), `TimerTask` defaults to
/// [`TaskConfig::new()`] (no retries). A single scheduled sleep does not benefit from outer
/// retry wrapping; to bound the wait, attach an `attempt_timeout` instead.
///
/// # Implementing TimerTask
///
/// Prefer the inherent `#[task::timer(state = S)]` form:
///
/// ```rust
/// use cano::prelude::*;
/// use std::time::Duration;
///
/// #[derive(Debug, Clone, PartialEq, Eq, Hash)]
/// enum Step { Wait, Done }
///
/// struct MyTimer;
///
/// #[task::timer(state = Step)]
/// impl MyTimer {
///     async fn wait(&self, _res: &Resources) -> Result<TimerOutcome, CanoError> {
///         Ok(TimerOutcome::Duration(Duration::from_millis(10)))
///     }
///     async fn after_wait(&self, _res: &Resources) -> Result<Step, CanoError> {
///         Ok(Step::Done)
///     }
/// }
/// ```
#[crate::task::timer]
pub trait TimerTask<TState>: Send + Sync
where
    TState: Clone + fmt::Debug + Send + Sync + 'static,
{
    /// Get the task configuration that controls execution behaviour.
    ///
    /// Defaults to [`TaskConfig::new()`] (no retries, no timeout). Override to attach a
    /// per-attempt timeout that bounds the wait.
    fn config(&self) -> TaskConfig {
        TaskConfig::new()
    }

    /// Human-readable identifier for this timer, reported to [`WorkflowObserver`] hooks.
    ///
    /// Defaults to [`std::any::type_name`] of the implementing type. Override for a stable,
    /// friendly name.
    ///
    /// [`WorkflowObserver`]: crate::observer::WorkflowObserver
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed(std::any::type_name::<Self>())
    }

    /// Decide how long to wait. Called once, before the engine sleeps.
    ///
    /// Return [`TimerOutcome::Duration`] for a relative delay or [`TimerOutcome::Until`] for a
    /// monotonic [`Instant`](std::time::Instant) deadline.
    ///
    /// # Errors
    ///
    /// Returns [`CanoError`] to abort before sleeping (no [`after_wait`](Self::after_wait) call).
    async fn wait(&self, res: &Resources) -> Result<TimerOutcome, CanoError>;

    /// Decide the next state. Called once, after the sleep has elapsed.
    ///
    /// # Errors
    ///
    /// Returns [`CanoError`] propagated from the task logic.
    async fn after_wait(&self, res: &Resources) -> Result<TState, CanoError>;
}

// ---------------------------------------------------------------------------
// run_timer — the body called by the macro-synthesised Task::run
// ---------------------------------------------------------------------------

/// Run the [`TimerTask`] wait-then-transition sequence for `t`.
///
/// The synthesised `Task::run` method emitted by `#[task::timer]` delegates here so that the
/// sleep body (which needs `tokio::time`) lives in a single place. It calls `t.wait(res)`, sleeps
/// for the returned [`TimerOutcome`] (a `Duration::ZERO` or a past `Until` instant resolves
/// immediately), then returns `t.after_wait(res)`.
///
/// To cap the whole wait, return `TaskConfig::new().with_attempt_timeout(dur)` from
/// [`TimerTask::config`] and dispatch the task via
/// [`Workflow::orchestrate`](crate::workflow::Workflow::orchestrate).
#[doc(hidden)]
pub async fn run_timer<T, S>(t: &T, res: &Resources) -> Result<S, CanoError>
where
    T: TimerTask<S> + ?Sized,
    S: Clone + fmt::Debug + Send + Sync + 'static,
{
    match t.wait(res).await? {
        TimerOutcome::Duration(d) => crate::rt::sleep(d).await,
        // `sleep_until` resolves immediately for a deadline already in the past.
        TimerOutcome::Until(i) => crate::rt::sleep_until(crate::rt::instant_from_std(i)).await,
        TimerOutcome::UntilUnixMillis(ms) => {
            let rem = ms.saturating_sub(crate::rt::unix_millis_now());
            if rem > 0 {
                crate::rt::sleep(Duration::from_millis(rem)).await;
            }
        }
    }
    t.after_wait(res).await
}

/// Type-erased view of a [`TimerTask`] enabling the engine to persist
/// [`RowKind::TimerDeadline`](crate::checkpoint::RowKind::TimerDeadline) between
/// `wait()` and `after_wait()`.
pub(crate) trait ErasedTimerTask<TState>: Send + Sync
where
    TState: Clone + Send + Sync + 'static,
{
    fn wait<'a>(
        &'a self,
        res: &'a Resources,
    ) -> futures_util::future::BoxFuture<'a, Result<TimerOutcome, CanoError>>;

    fn after_wait<'a>(
        &'a self,
        res: &'a Resources,
    ) -> futures_util::future::BoxFuture<'a, Result<TState, CanoError>>;
}

pub(crate) struct TimerAdapter<T>(pub T);

impl<TState, T> ErasedTimerTask<TState> for TimerAdapter<T>
where
    TState: Clone + fmt::Debug + Send + Sync + 'static,
    T: TimerTask<TState> + 'static,
{
    fn wait<'a>(
        &'a self,
        res: &'a Resources,
    ) -> futures_util::future::BoxFuture<'a, Result<TimerOutcome, CanoError>> {
        Box::pin(self.0.wait(res))
    }

    fn after_wait<'a>(
        &'a self,
        res: &'a Resources,
    ) -> futures_util::future::BoxFuture<'a, Result<TState, CanoError>> {
        Box::pin(self.0.after_wait(res))
    }
}

// ---------------------------------------------------------------------------
// Type aliases
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(all(test, feature = "runtime-tokio"))]
mod tests {
    use super::*;
    use crate::resource::Resources;
    use crate::task;
    use crate::task::Task;
    use std::sync::Arc;

    // Note: like `poll.rs`, all `#[task::timer]` usages inside the `cano` crate use the
    // trait-impl form (`impl TimerTask<S> for T`), because the inherent form emits
    // `::cano::TimerTask<...>` paths that don't resolve inside this crate. The inherent
    // form is tested in `cano-macros/tests/timer_task_impl.rs` where `::cano` resolves.

    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    enum Step {
        Done,
    }

    // (a) Duration timer drives the wait-then-transition sequence.
    struct DurationTimer;

    #[task::timer]
    impl TimerTask<Step> for DurationTimer {
        async fn wait(&self, _res: &Resources) -> Result<TimerOutcome, CanoError> {
            Ok(TimerOutcome::Duration(Duration::ZERO))
        }
        async fn after_wait(&self, _res: &Resources) -> Result<Step, CanoError> {
            Ok(Step::Done)
        }
    }

    #[tokio::test]
    async fn test_timer_task_duration_via_run_timer() {
        let timer = DurationTimer;
        let res = Resources::new();
        let result = run_timer(&timer, &res).await.unwrap();
        assert_eq!(result, Step::Done);
    }

    #[tokio::test]
    async fn test_timer_task_duration_via_task_run() {
        let timer = DurationTimer;
        let res = Resources::new();
        let result = Task::run(&timer, &res).await.unwrap();
        assert_eq!(result, Step::Done);
    }

    // (b) Until a past instant — fires immediately (no sleep).
    struct PastInstantTimer;

    #[task::timer]
    impl TimerTask<Step> for PastInstantTimer {
        async fn wait(&self, _res: &Resources) -> Result<TimerOutcome, CanoError> {
            let past = Instant::now() - Duration::from_secs(60);
            Ok(TimerOutcome::Until(past))
        }
        async fn after_wait(&self, _res: &Resources) -> Result<Step, CanoError> {
            Ok(Step::Done)
        }
    }

    #[tokio::test]
    async fn test_timer_task_until_past_instant_fires_immediately() {
        let timer = PastInstantTimer;
        let res = Resources::new();
        let start = Instant::now();
        let result = run_timer(&timer, &res).await.unwrap();
        assert_eq!(result, Step::Done);
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "past Until should not sleep"
        );
    }

    // (d) Config + name defaults / overrides.
    struct CustomTimer;

    #[task::timer]
    impl TimerTask<Step> for CustomTimer {
        fn name(&self) -> Cow<'static, str> {
            Cow::Borrowed("my-custom-timer")
        }
        async fn wait(&self, _res: &Resources) -> Result<TimerOutcome, CanoError> {
            Ok(TimerOutcome::Duration(Duration::ZERO))
        }
        async fn after_wait(&self, _res: &Resources) -> Result<Step, CanoError> {
            Ok(Step::Done)
        }
    }

    #[test]
    fn test_timer_task_default_config_is_minimal() {
        let timer = DurationTimer;
        assert_eq!(
            TimerTask::<Step>::config(&timer).retry_mode.max_attempts(),
            1,
            "TimerTask default config must be minimal (no retries)"
        );
    }

    #[test]
    fn test_timer_task_default_name_contains_type_name() {
        let timer = DurationTimer;
        let name = TimerTask::<Step>::name(&timer);
        assert!(
            name.contains("DurationTimer"),
            "default name should contain the type name, got: {name}",
        );
    }

    #[test]
    fn test_timer_task_name_override_forwarded_to_task() {
        let timer = CustomTimer;
        assert_eq!(TimerTask::<Step>::name(&timer), "my-custom-timer");
        assert_eq!(Task::name(&timer), "my-custom-timer");
    }

    // (e) Dynamic dispatch: Arc<dyn Task<S>>.
    #[tokio::test]
    async fn test_timer_task_as_dyn_task() {
        let timer: Arc<dyn Task<Step>> = Arc::new(DurationTimer);
        let res = Resources::new();
        let result = Task::run(timer.as_ref(), &res).await.unwrap();
        assert_eq!(result, Step::Done);
    }

    // (f) Errors from wait / after_wait propagate.
    struct WaitErrorTimer;

    #[task::timer]
    impl TimerTask<Step> for WaitErrorTimer {
        async fn wait(&self, _res: &Resources) -> Result<TimerOutcome, CanoError> {
            Err(CanoError::task_execution("wait failed"))
        }
        async fn after_wait(&self, _res: &Resources) -> Result<Step, CanoError> {
            Ok(Step::Done)
        }
    }

    #[tokio::test]
    async fn test_wait_error_propagates() {
        let timer = WaitErrorTimer;
        let res = Resources::new();
        let err = Task::run(&timer, &res).await.unwrap_err();
        assert!(matches!(err, CanoError::TaskExecution(_)));
    }

    struct AfterWaitErrorTimer;

    #[task::timer]
    impl TimerTask<Step> for AfterWaitErrorTimer {
        async fn wait(&self, _res: &Resources) -> Result<TimerOutcome, CanoError> {
            Ok(TimerOutcome::Duration(Duration::ZERO))
        }
        async fn after_wait(&self, _res: &Resources) -> Result<Step, CanoError> {
            Err(CanoError::task_execution("after_wait failed"))
        }
    }

    #[tokio::test]
    async fn test_after_wait_error_propagates() {
        let timer = AfterWaitErrorTimer;
        let res = Resources::new();
        let err = Task::run(&timer, &res).await.unwrap_err();
        assert!(matches!(err, CanoError::TaskExecution(_)));
    }

    // (g) run_timer with a dyn TimerTask (?Sized).
    #[tokio::test]
    async fn test_run_timer_dyn_dispatch() {
        let timer: &dyn TimerTask<Step> = &DurationTimer;
        let res = Resources::new();
        let result = run_timer(timer, &res).await.unwrap();
        assert_eq!(result, Step::Done);
    }
}
