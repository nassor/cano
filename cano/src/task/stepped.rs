//! # SteppedTask — Resumable-Iterative Processing Model
//!
//! **Availability:** since `0.12.0` · **wasm-supported**
//!
//! A [`SteppedTask`] processes work in discrete, resumable steps. Each call to
//! [`step`](SteppedTask::step) either advances the cursor (`StepOutcome::More(cursor)`) or signals
//! completion with a workflow state transition (`StepOutcome::Done(state)`). The cursor threading
//! enables crash-resume: when registered via
//! [`Workflow::register`](crate::workflow::Workflow::register) with a
//! checkpoint store attached, each `StepOutcome::More` persists the cursor as a
//! [`RowKind::StepCursor`](crate::checkpoint::RowKind::StepCursor) row so
//! [`Workflow::resume_from`](crate::workflow::Workflow::resume_from) can continue from the
//! last persisted cursor rather than restarting from `None`.
//!
//! ## When to use `SteppedTask`
//!
//! - **Large dataset processing**: scan a table page-by-page using a continuation token.
//! - **Chunked uploads or migrations**: advance an offset cursor through a large payload.
//! - **Progress-saving long jobs**: the cursor captures exactly where to resume after a
//!   restart.
//!
//! The `#[task::stepped]` macro also emits a companion `impl Task<S> for T` running the
//! step loop in memory (no cursor rows), which is what
//! [`Workflow::register_split`](crate::workflow::Workflow::register_split) uses.
//!
//! ## Quick Start
//!
//! ```rust
//! use cano::prelude::*;
//! use serde::{Serialize, Deserialize};
//!
//! #[derive(Debug, Clone, PartialEq, Eq, Hash)]
//! enum MyState { Process, Done }
//!
//! struct PageScanner { total_pages: u32 }
//!
//! #[task::stepped(state = MyState)]
//! impl PageScanner {
//!     async fn step(
//!         &self,
//!         _res: &Resources,
//!         cursor: Option<u32>,
//!     ) -> Result<StepOutcome<u32, MyState>, CanoError> {
//!         let page = cursor.unwrap_or(0);
//!         if page + 1 >= self.total_pages {
//!             Ok(StepOutcome::Done(MyState::Done))
//!         } else {
//!             Ok(StepOutcome::More(page + 1))
//!         }
//!     }
//! }
//!
//! # #[tokio::main]
//! # async fn main() -> Result<(), CanoError> {
//! let scanner = PageScanner { total_pages: 3 };
//! let workflow = Workflow::bare()
//!     .register(MyState::Process, scanner)
//!     .add_exit_state(MyState::Done);
//!
//! let result = workflow.orchestrate(MyState::Process).await?;
//! assert_eq!(result, MyState::Done);
//! # Ok(())
//! # }
//! ```
//!
//! ## The trait-impl form
//!
//! You can also write the full `impl SteppedTask<S> for T` header explicitly:
//!
//! ```rust
//! use cano::prelude::*;
//! use serde::{Serialize, Deserialize};
//!
//! #[derive(Debug, Clone, PartialEq, Eq, Hash)]
//! enum MyState { Process, Done }
//!
//! #[derive(Clone, Serialize, Deserialize)]
//! struct MyCursor { offset: u64 }
//!
//! struct TraitStepper;
//!
//! #[task::stepped]
//! impl SteppedTask<MyState> for TraitStepper {
//!     type Cursor = MyCursor;
//!
//!     async fn step(
//!         &self,
//!         _res: &Resources,
//!         cursor: Option<MyCursor>,
//!     ) -> Result<StepOutcome<MyCursor, MyState>, CanoError> {
//!         let _ = cursor;
//!         Ok(StepOutcome::Done(MyState::Done))
//!     }
//! }
//!
//! # #[tokio::main]
//! # async fn main() -> Result<(), CanoError> {
//! let workflow = Workflow::bare()
//!     .register(MyState::Process, TraitStepper)
//!     .add_exit_state(MyState::Done);
//!
//! let result = workflow.orchestrate(MyState::Process).await?;
//! assert_eq!(result, MyState::Done);
//! # Ok(())
//! # }
//! ```

use crate::error::CanoError;
use crate::resource::Resources;
use crate::task::retry::{ObserverCtx, run_single_attempt_observed, run_with_retries_observed};
use crate::task::{RetryMode, TaskConfig};
use futures_util::future::BoxFuture;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::borrow::Cow;
use std::fmt;

// ---------------------------------------------------------------------------
// StepOutcome<TCursor, TState> — the outcome of a single step() call
// ---------------------------------------------------------------------------

/// The outcome returned by a single [`SteppedTask::step`] call.
///
/// - [`StepOutcome::More`] — more work remains; the cursor is threaded to the next call.
/// - [`StepOutcome::Done`] — processing is complete; carry the next state forward to the FSM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepOutcome<TCursor, TState> {
    /// More steps remain. The cursor will be passed to the next `step` call.
    More(TCursor),
    /// All steps are complete. The inner state is the FSM's next state.
    Done(TState),
}

// ---------------------------------------------------------------------------
// SteppedTask trait
// ---------------------------------------------------------------------------

/// A resumable-iterative processing model that advances work step by step via a cursor.
///
/// # Generic Types
///
/// - **`TState`**: The state enum used by the workflow (`Clone + Debug + Send + Sync`).
///
/// # Associated Types
///
/// - **`Cursor`**: Serialisable position marker threaded through each step call.
///   Must implement `Serialize + DeserializeOwned + Send + Sync + 'static` so it can be
///   persisted for crash-resume (Task 17).
///
/// # Default config
///
/// `SteppedTask` defaults to [`TaskConfig::new()`] (one attempt, no retries).
/// The step loop is the forward-progress mechanism; outer retry wrapping guards against
/// transient errors on individual step calls.
///
/// # Implementing SteppedTask
///
/// Resumable-iterative processing model (`step()` with a serializable cursor).
///
/// **Availability:** since `0.12.0` · **wasm-supported**
///
/// Prefer the inherent `#[task::stepped(state = S)]` form:
///
/// ```rust
/// use cano::prelude::*;
///
/// #[derive(Debug, Clone, PartialEq, Eq, Hash)]
/// enum MyState { Process, Done }
///
/// struct MyProcessor { limit: u32 }
///
/// #[task::stepped(state = MyState)]
/// impl MyProcessor {
///     async fn step(
///         &self,
///         _res: &Resources,
///         cursor: Option<u32>,
///     ) -> Result<StepOutcome<u32, MyState>, CanoError> {
///         let n = cursor.unwrap_or(0);
///         if n + 1 >= self.limit {
///             Ok(StepOutcome::Done(MyState::Done))
///         } else {
///             Ok(StepOutcome::More(n + 1))
///         }
///     }
/// }
/// ```
#[crate::task::stepped]
pub trait SteppedTask<TState>: Send + Sync
where
    TState: Clone + fmt::Debug + Send + Sync + 'static,
{
    /// The cursor type that tracks progress between steps.
    ///
    /// Must be serialisable so it can be persisted for crash-resume (Task 17).
    type Cursor: Serialize + DeserializeOwned + Clone + Send + Sync + 'static;

    /// Get the task configuration that controls execution behaviour.
    ///
    /// Defaults to [`TaskConfig::new()`] (one attempt, no retries).
    fn config(&self) -> TaskConfig {
        TaskConfig::new()
    }

    /// Human-readable identifier for this stepper, reported to [`WorkflowObserver`] hooks.
    ///
    /// Defaults to [`std::any::type_name`] of the implementing type. Override for a
    /// stable, friendly name.
    ///
    /// [`WorkflowObserver`]: crate::observer::WorkflowObserver
    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed(std::any::type_name::<Self>())
    }

    /// Execute one step of the task.
    ///
    /// - `cursor`: `None` on the first call; `Some(cursor)` on subsequent calls with
    ///   the value returned by the previous `step` via [`StepOutcome::More`].
    ///
    /// Return [`StepOutcome::More`] with an updated cursor to continue, or [`StepOutcome::Done`] with
    /// the next state when processing is complete.
    ///
    /// # Errors
    ///
    /// Returns [`CanoError`] on a non-recoverable error.
    async fn step(
        &self,
        res: &Resources,
        cursor: Option<Self::Cursor>,
    ) -> Result<StepOutcome<Self::Cursor, TState>, CanoError>;
}

// ---------------------------------------------------------------------------
// drive_stepped — the one step loop
// ---------------------------------------------------------------------------

/// Persists one serialized cursor (the engine's checkpoint writer).
pub(crate) trait CursorSink: Send {
    /// Save `cursor_json`, the JSON encoding of the cursor just returned by
    /// [`StepOutcome::More`].
    fn save<'a>(&'a mut self, cursor_json: Vec<u8>) -> BoxFuture<'a, Result<(), CanoError>>;
}

/// The step loop shared by the engine path ([`ErasedSteppedTask::drive`]) and the
/// in-memory companion ([`run_stepped`]).
///
/// With `retry = Some(..)` each `step` call runs under that config's retry policy
/// (a retried step sees the same cursor again); with `None` a step error ends the
/// loop. Every `More` cursor is serialized and saved to `sink`, when present, before
/// the next step.
pub(crate) async fn drive_stepped<T, S>(
    task: &T,
    res: &Resources,
    retry: Option<(&TaskConfig, Option<ObserverCtx<'_>>)>,
    mut cursor: Option<T::Cursor>,
    mut sink: Option<&mut dyn CursorSink>,
) -> Result<S, CanoError>
where
    T: SteppedTask<S> + ?Sized,
    S: Clone + fmt::Debug + Send + Sync + 'static,
{
    loop {
        let outcome = match retry {
            Some((config, obs)) if matches!(config.retry_mode, RetryMode::None) => {
                run_single_attempt_observed(config, obs.as_ref(), || task.step(res, cursor.take()))
                    .await?
            }
            Some((config, obs)) => {
                run_with_retries_observed(config, obs.as_ref(), || task.step(res, cursor.clone()))
                    .await?
            }
            None => task.step(res, cursor.take()).await?,
        };
        match outcome {
            StepOutcome::More(next) => {
                #[cfg(feature = "metrics")]
                crate::metrics::step_iteration(false);
                if let Some(sink) = sink.as_deref_mut() {
                    let json = serde_json::to_vec(&next).map_err(|e| {
                        CanoError::task_execution(format!(
                            "serialize cursor for `{}`: {e}",
                            task.name()
                        ))
                    })?;
                    sink.save(json).await?;
                }
                cursor = Some(next);
            }
            StepOutcome::Done(next_state) => {
                #[cfg(feature = "metrics")]
                crate::metrics::step_iteration(true);
                return Ok(next_state);
            }
        }
    }
}

/// Run the [`SteppedTask`] step loop for `s` in memory: no cursor persistence and
/// no per-step retries (the caller's `run_with_retries` wraps the whole loop).
///
/// The synthesised `Task::run` emitted by `#[task::stepped]` delegates here; it
/// serves [`Workflow::register_split`](crate::workflow::Workflow::register_split).
/// `Workflow::register` uses the engine path, which persists each cursor as a
/// [`RowKind::StepCursor`](crate::checkpoint::RowKind::StepCursor) row.
#[doc(hidden)]
pub async fn run_stepped<S, S2>(s: &S, res: &Resources) -> Result<S2, CanoError>
where
    S: SteppedTask<S2> + ?Sized,
    S2: Clone + fmt::Debug + Send + Sync + 'static,
{
    drive_stepped(s, res, None, None, None).await
}

// ---------------------------------------------------------------------------
// Type-erased stepped-task infrastructure (for the engine's `Stepped` entry)
// ---------------------------------------------------------------------------

/// Object-safe, type-erased view of a [`SteppedTask`]; cursors cross the boundary
/// as JSON bytes.
pub(crate) trait ErasedSteppedTask<TState>: Send + Sync
where
    TState: Clone + Send + Sync + 'static,
{
    /// Run the step loop from `resume` (the last persisted cursor, if any), each step
    /// under `config`'s retry policy, saving every new cursor to `sink`.
    fn drive<'a>(
        &'a self,
        res: &'a Resources,
        config: &'a TaskConfig,
        obs: Option<ObserverCtx<'a>>,
        resume: Option<Vec<u8>>,
        sink: Option<&'a mut dyn CursorSink>,
    ) -> BoxFuture<'a, Result<TState, CanoError>>;
}

/// Bridges a concrete [`SteppedTask`] to the object-safe [`ErasedSteppedTask`].
pub(crate) struct SteppedAdapter<T>(pub T);

impl<TState, T> ErasedSteppedTask<TState> for SteppedAdapter<T>
where
    TState: Clone + fmt::Debug + Send + Sync + 'static,
    T: SteppedTask<TState> + 'static,
{
    fn drive<'a>(
        &'a self,
        res: &'a Resources,
        config: &'a TaskConfig,
        obs: Option<ObserverCtx<'a>>,
        resume: Option<Vec<u8>>,
        sink: Option<&'a mut dyn CursorSink>,
    ) -> BoxFuture<'a, Result<TState, CanoError>> {
        Box::pin(async move {
            let cursor: Option<T::Cursor> = match resume {
                None => None,
                Some(bytes) => Some(serde_json::from_slice(&bytes).map_err(|e| {
                    CanoError::task_execution(format!(
                        "deserialize cursor for `{}`: {e}",
                        self.0.name()
                    ))
                })?),
            };
            drive_stepped(&self.0, res, Some((config, obs)), cursor, sink).await
        })
    }
}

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
    use std::sync::atomic::{AtomicU32, Ordering};

    // Note: all `#[task::stepped]` usages inside the `cano` crate itself use the
    // trait-impl form (`impl SteppedTask<S> for T`), because the inherent form emits
    // `::cano::SteppedTask<...>` paths that don't resolve inside this crate. The
    // inherent form is tested in `cano-macros/tests/stepped_task_impl.rs` where
    // `::cano` resolves correctly.

    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    enum MyState {
        Work,
        Done,
        Next,
    }

    // ---------------------------------------------------------------------------
    // (a) SteppedTask that completes on the first step
    // ---------------------------------------------------------------------------

    struct ImmediateStepper;

    #[task::stepped]
    impl SteppedTask<MyState> for ImmediateStepper {
        type Cursor = u32;

        async fn step(
            &self,
            _res: &Resources,
            _cursor: Option<u32>,
        ) -> Result<StepOutcome<u32, MyState>, CanoError> {
            Ok(StepOutcome::Done(MyState::Done))
        }
    }

    #[tokio::test]
    async fn test_stepped_task_immediate_via_step() {
        let stepper = ImmediateStepper;
        let res = Resources::new();
        let result = SteppedTask::step(&stepper, &res, None).await.unwrap();
        assert_eq!(result, StepOutcome::Done(MyState::Done));
    }

    #[tokio::test]
    async fn test_stepped_task_immediate_via_task_run() {
        let stepper = ImmediateStepper;
        let res = Resources::new();
        let result = Task::run(&stepper, &res).await.unwrap();
        assert_eq!(result, MyState::Done);
    }

    // ---------------------------------------------------------------------------
    // (b) SteppedTask that takes multiple steps before Done
    // ---------------------------------------------------------------------------

    struct CountingStepper {
        target: u32,
    }

    impl CountingStepper {
        fn new(target: u32) -> Self {
            Self { target }
        }
    }

    #[task::stepped]
    impl SteppedTask<MyState> for CountingStepper {
        type Cursor = u32;

        async fn step(
            &self,
            _res: &Resources,
            cursor: Option<u32>,
        ) -> Result<StepOutcome<u32, MyState>, CanoError> {
            let n = cursor.unwrap_or(0) + 1;
            if n >= self.target {
                Ok(StepOutcome::Done(MyState::Done))
            } else {
                Ok(StepOutcome::More(n))
            }
        }
    }

    #[tokio::test]
    async fn test_stepped_task_multiple_steps() {
        let stepper = CountingStepper::new(5);
        let res = Resources::new();
        let result = Task::run(&stepper, &res).await.unwrap();
        assert_eq!(result, MyState::Done);
    }

    #[tokio::test]
    async fn test_stepped_task_cursor_threading() {
        // Verify that cursor is correctly threaded: starts at None, ends at target-1
        let stepper = CountingStepper::new(3);
        let res = Resources::new();

        // Step 1: cursor None → More(1)
        let r1 = SteppedTask::step(&stepper, &res, None).await.unwrap();
        assert_eq!(r1, StepOutcome::More(1));

        // Step 2: cursor Some(1) → More(2)
        let r2 = SteppedTask::step(&stepper, &res, Some(1)).await.unwrap();
        assert_eq!(r2, StepOutcome::More(2));

        // Step 3: cursor Some(2) → Done
        let r3 = SteppedTask::step(&stepper, &res, Some(2)).await.unwrap();
        assert_eq!(r3, StepOutcome::Done(MyState::Done));
    }

    // ---------------------------------------------------------------------------
    // (c) Error propagates immediately
    // ---------------------------------------------------------------------------

    struct ErrorStepper;

    #[task::stepped]
    impl SteppedTask<MyState> for ErrorStepper {
        type Cursor = u32;

        async fn step(
            &self,
            _res: &Resources,
            _cursor: Option<u32>,
        ) -> Result<StepOutcome<u32, MyState>, CanoError> {
            Err(CanoError::task_execution("step failed"))
        }
    }

    #[tokio::test]
    async fn test_stepped_task_error_propagates() {
        let stepper = ErrorStepper;
        let res = Resources::new();
        let err = Task::run(&stepper, &res).await.unwrap_err();
        assert!(matches!(err, CanoError::TaskExecution(_)));
    }

    // ---------------------------------------------------------------------------
    // (e) Config + name overrides
    // ---------------------------------------------------------------------------

    struct CustomStepper;

    #[task::stepped]
    impl SteppedTask<MyState> for CustomStepper {
        type Cursor = u32;

        fn name(&self) -> Cow<'static, str> {
            Cow::Borrowed("my-custom-stepper")
        }

        async fn step(
            &self,
            _res: &Resources,
            _cursor: Option<u32>,
        ) -> Result<StepOutcome<u32, MyState>, CanoError> {
            Ok(StepOutcome::Done(MyState::Done))
        }
    }

    #[test]
    fn test_stepped_task_config_override() {
        let stepper = CustomStepper;
        assert_eq!(
            SteppedTask::<MyState>::config(&stepper)
                .retry_mode
                .max_attempts(),
            1
        );
    }

    #[test]
    fn test_stepped_task_name_override() {
        let stepper = CustomStepper;
        assert_eq!(SteppedTask::<MyState>::name(&stepper), "my-custom-stepper");
    }

    #[test]
    fn test_companion_task_forwards_config_and_name() {
        let stepper = CustomStepper;
        assert_eq!(Task::config(&stepper).retry_mode.max_attempts(), 1);
        assert_eq!(Task::name(&stepper), "my-custom-stepper");
    }

    // ---------------------------------------------------------------------------
    // (f) Default config is TaskConfig::default() (exponential backoff)
    // ---------------------------------------------------------------------------

    struct DefaultConfigStepper;

    #[task::stepped]
    impl SteppedTask<MyState> for DefaultConfigStepper {
        type Cursor = u32;

        async fn step(
            &self,
            _res: &Resources,
            _cursor: Option<u32>,
        ) -> Result<StepOutcome<u32, MyState>, CanoError> {
            Ok(StepOutcome::Done(MyState::Done))
        }
    }

    #[test]
    fn test_stepped_task_default_config_runs_once() {
        let stepper = DefaultConfigStepper;
        assert_eq!(
            SteppedTask::<MyState>::config(&stepper)
                .retry_mode
                .max_attempts(),
            1,
            "SteppedTask default config must not retry"
        );
    }

    #[test]
    fn test_stepped_task_default_name_contains_type_name() {
        let stepper = DefaultConfigStepper;
        let name = SteppedTask::<MyState>::name(&stepper);
        assert!(
            name.contains("DefaultConfigStepper"),
            "default name should contain the type name, got: {name}",
        );
    }

    // ---------------------------------------------------------------------------
    // (g) Dynamic dispatch: Arc<dyn Task<S>>
    // ---------------------------------------------------------------------------

    #[tokio::test]
    async fn test_stepped_task_as_dyn_task() {
        let stepper: Arc<dyn Task<MyState>> = Arc::new(ImmediateStepper);
        let res = Resources::new();
        let result = Task::run(stepper.as_ref(), &res).await.unwrap();
        assert_eq!(result, MyState::Done);
    }

    // ---------------------------------------------------------------------------
    // (h) run_stepped with dyn SteppedTask (?Sized)
    // ---------------------------------------------------------------------------

    #[tokio::test]
    async fn test_run_stepped_dyn_dispatch() {
        let stepper: &dyn SteppedTask<MyState, Cursor = u32> = &ImmediateStepper;
        let res = Resources::new();
        let result = run_stepped(stepper, &res).await.unwrap();
        assert_eq!(result, MyState::Done);
    }

    // ---------------------------------------------------------------------------
    // (i) Step enum equality and clone
    // ---------------------------------------------------------------------------

    #[test]
    fn test_step_enum_more_clone_eq() {
        let s1: StepOutcome<u32, MyState> = StepOutcome::More(42);
        let s2 = s1.clone();
        assert_eq!(s1, s2);
    }

    #[test]
    fn test_step_enum_done_clone_eq() {
        let s1: StepOutcome<u32, MyState> = StepOutcome::Done(MyState::Done);
        let s2 = s1.clone();
        assert_eq!(s1, s2);
    }

    // ---------------------------------------------------------------------------
    // (j) Workflow integration
    // ---------------------------------------------------------------------------

    #[tokio::test]
    async fn test_stepped_task_in_workflow() {
        use crate::workflow::Workflow;
        use cano_macros::task;

        struct NextTask;

        #[task]
        impl Task<MyState> for NextTask {
            async fn run(&self) -> Result<MyState, CanoError> {
                Ok(MyState::Done)
            }
        }

        let stepper = CountingStepper::new(3);

        let workflow = Workflow::bare()
            .register(MyState::Work, stepper)
            .register(MyState::Next, NextTask)
            .add_exit_state(MyState::Done);

        let result = workflow.orchestrate(MyState::Work).await.unwrap();
        assert_eq!(result, MyState::Done);
    }

    // ---------------------------------------------------------------------------
    // (k) AtomicU32 step count verification
    // ---------------------------------------------------------------------------

    struct TrackedStepper {
        calls: Arc<AtomicU32>,
        target: u32,
    }

    impl TrackedStepper {
        fn new(target: u32) -> (Self, Arc<AtomicU32>) {
            let calls = Arc::new(AtomicU32::new(0));
            (
                Self {
                    calls: Arc::clone(&calls),
                    target,
                },
                calls,
            )
        }
    }

    #[task::stepped]
    impl SteppedTask<MyState> for TrackedStepper {
        type Cursor = u32;

        async fn step(
            &self,
            _res: &Resources,
            cursor: Option<u32>,
        ) -> Result<StepOutcome<u32, MyState>, CanoError> {
            let n = self.calls.fetch_add(1, Ordering::Relaxed);
            let pos = cursor.unwrap_or(0) + 1;
            if n + 1 >= self.target {
                Ok(StepOutcome::Done(MyState::Done))
            } else {
                Ok(StepOutcome::More(pos))
            }
        }
    }

    #[tokio::test]
    async fn test_stepped_task_step_count() {
        let (stepper, calls) = TrackedStepper::new(4);
        let res = Resources::new();
        let result = Task::run(&stepper, &res).await.unwrap();
        assert_eq!(result, MyState::Done);
        assert_eq!(calls.load(Ordering::Relaxed), 4);
    }

    #[tokio::test]
    async fn string_cursor_works_with_none_and_fixed_retry() {
        use crate::workflow::Workflow;
        use std::time::Duration;

        struct StringStepper {
            retries: bool,
            attempts_on_step1: Arc<AtomicU32>,
        }

        #[task::stepped]
        impl SteppedTask<MyState> for StringStepper {
            type Cursor = String;

            fn config(&self) -> TaskConfig {
                if self.retries {
                    TaskConfig::new().with_fixed_retry(2, Duration::from_millis(1))
                } else {
                    TaskConfig::new()
                }
            }

            async fn step(
                &self,
                _res: &Resources,
                cursor: Option<String>,
            ) -> Result<StepOutcome<String, MyState>, CanoError> {
                match cursor.as_deref() {
                    None => Ok(StepOutcome::More("step-1".to_string())),
                    Some("step-1") => {
                        let n = self.attempts_on_step1.fetch_add(1, Ordering::Relaxed);
                        if self.retries && n == 0 {
                            return Err(CanoError::task_execution("transient"));
                        }
                        Ok(StepOutcome::More("step-2".to_string()))
                    }
                    Some("step-2") => Ok(StepOutcome::Done(MyState::Done)),
                    Some(other) => panic!("unexpected cursor: {other}"),
                }
            }
        }

        let none_attempts = Arc::new(AtomicU32::new(0));
        let wf_none = Workflow::bare()
            .register(
                MyState::Work,
                StringStepper {
                    retries: false,
                    attempts_on_step1: Arc::clone(&none_attempts),
                },
            )
            .add_exit_state(MyState::Done);
        assert_eq!(
            wf_none.orchestrate(MyState::Work).await.unwrap(),
            MyState::Done
        );
        assert_eq!(none_attempts.load(Ordering::Relaxed), 1);

        let retry_attempts = Arc::new(AtomicU32::new(0));
        let wf_retry = Workflow::bare()
            .register(
                MyState::Work,
                StringStepper {
                    retries: true,
                    attempts_on_step1: Arc::clone(&retry_attempts),
                },
            )
            .add_exit_state(MyState::Done);
        assert_eq!(
            wf_retry.orchestrate(MyState::Work).await.unwrap(),
            MyState::Done
        );
        assert_eq!(retry_attempts.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn stepped_none_retry_open_breaker_never_invokes_step() {
        use crate::circuit::{CircuitBreaker, CircuitPolicy};
        use crate::observer::WorkflowObserver;
        use crate::workflow::Workflow;
        use std::future::Future;
        use std::pin::Pin;
        use std::time::Duration;

        struct OpenCounter(Arc<AtomicU32>);
        impl WorkflowObserver for OpenCounter {
            fn on_circuit_open(&self, _task_id: &str) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        struct SyncCountingStepper {
            breaker: CircuitBreaker,
            sync_calls: Arc<AtomicU32>,
        }

        impl SteppedTask<MyState> for SyncCountingStepper {
            type Cursor = u32;

            fn config(&self) -> TaskConfig {
                TaskConfig::new().with_circuit_breaker(self.breaker.clone())
            }

            fn step<'life0, 'life1, 'async_trait>(
                &'life0 self,
                _res: &'life1 Resources,
                _cursor: Option<Self::Cursor>,
            ) -> Pin<
                Box<
                    dyn Future<Output = Result<StepOutcome<Self::Cursor, MyState>, CanoError>>
                        + Send
                        + 'async_trait,
                >,
            >
            where
                'life0: 'async_trait,
                'life1: 'async_trait,
                Self: Sync + 'async_trait,
            {
                self.sync_calls.fetch_add(1, Ordering::Relaxed);
                Box::pin(async { Ok(StepOutcome::Done(MyState::Done)) })
            }
        }

        impl crate::workflow::Registrable<MyState> for SyncCountingStepper {
            fn into_entry(self) -> crate::workflow::StateEntry<MyState> {
                crate::workflow::StateEntry::stepped(self)
            }
        }

        let breaker = CircuitBreaker::new(CircuitPolicy {
            failure_threshold: 1,
            reset_timeout: Duration::from_secs(60),
            half_open_max_calls: 1,
        });
        let permit = breaker.try_acquire().unwrap();
        breaker.record_failure(permit);

        let sync_calls = Arc::new(AtomicU32::new(0));
        let circuit_open_events = Arc::new(AtomicU32::new(0));
        let wf = Workflow::bare()
            .register(
                MyState::Work,
                SyncCountingStepper {
                    breaker,
                    sync_calls: Arc::clone(&sync_calls),
                },
            )
            .add_exit_state(MyState::Done)
            .with_observer(Arc::new(OpenCounter(Arc::clone(&circuit_open_events))));

        let err = wf.orchestrate(MyState::Work).await.unwrap_err();
        assert!(matches!(err.inner(), CanoError::CircuitOpen(_)));
        assert_eq!(sync_calls.load(Ordering::Relaxed), 0);
        assert_eq!(circuit_open_events.load(Ordering::Relaxed), 1);
    }
}

#[cfg(all(test, feature = "metrics", feature = "runtime-tokio"))]
mod metrics_tests {
    use super::*;

    use crate::metrics::test_support::*;
    use crate::workflow::Workflow;

    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    enum St {
        Work,
        Done,
    }

    // SteppedTask: More twice, then Done
    struct TwoMoreOneDone;

    // Use the trait-impl form: inside cano the inherent form emits ::cano:: paths
    // that don't resolve; trait-impl form works everywhere.
    #[crate::task::stepped]
    impl SteppedTask<St> for TwoMoreOneDone {
        type Cursor = u32;

        async fn step(
            &self,
            _res: &Resources,
            cursor: Option<u32>,
        ) -> Result<StepOutcome<u32, St>, CanoError> {
            let n = cursor.unwrap_or(0) + 1;
            if n >= 3 {
                Ok(StepOutcome::Done(St::Done))
            } else {
                Ok(StepOutcome::More(n))
            }
        }
    }

    /// Test via run_stepped (the free fn used when registered via Workflow::register
    /// with the inherent macro form, and directly exercising the loop body in stepped.rs)
    #[test]
    fn step_iterations_counted_via_run_stepped() {
        let (result, rows) = run_with_recorder(|| async {
            let stepper = TwoMoreOneDone;
            let res = crate::resource::Resources::new();
            run_stepped(&stepper, &res).await
        });
        assert!(result.is_ok(), "run_stepped should succeed: {result:?}");
        assert_eq!(
            counter(&rows, "cano_step_iterations_total", &[("outcome", "more")]),
            2,
            "expected 2 more iterations (via run_stepped)"
        );
        assert_eq!(
            counter(&rows, "cano_step_iterations_total", &[("outcome", "done")]),
            1,
            "expected 1 done iteration (via run_stepped)"
        );
    }

    /// Test via Workflow::register (engine-owned step loop in execute_stepped_task)
    #[test]
    fn step_iterations_counted_via_register() {
        let (result, rows) = run_with_recorder(|| async {
            let workflow = Workflow::bare()
                .register(St::Work, TwoMoreOneDone)
                .add_exit_state(St::Done);
            workflow.orchestrate(St::Work).await
        });
        assert!(result.is_ok(), "workflow should succeed: {result:?}");
        assert_eq!(
            counter(&rows, "cano_step_iterations_total", &[("outcome", "more")]),
            2,
            "expected 2 more iterations (via register)"
        );
        assert_eq!(
            counter(&rows, "cano_step_iterations_total", &[("outcome", "done")]),
            1,
            "expected 1 done iteration (via register)"
        );
    }
}
