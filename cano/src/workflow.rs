//! # Workflow API - Build Workflows with Split/Join Support
//!
//! **Availability:** since `0.1.0` (Split/Join since `0.7.0`) · **wasm-supported**
//!
//! This module provides the core [`Workflow`] type for building async workflow systems
//! with support for parallel task execution through split/join patterns.
//!
//! ## Core Concepts
//!
//! ### Split/Join Workflows
//!
//! The [`Workflow`] API supports splitting into multiple parallel tasks:
//! - Define your workflow states using custom enums
//! - Register tasks for each state
//! - Use `register_split()` to execute multiple tasks in parallel
//! - Configure join strategies to control when workflow continues
//! - Set timeouts at both workflow and state level
//!
//! ### Join Strategies
//!
//! - **All**: Wait for all tasks to complete successfully
//! - **Any**: Continue after any single task completes
//! - **Quorum**: Wait for a specific number of tasks to complete successfully
//! - **Percentage**: Wait for a percentage of tasks to complete successfully
//! - **PartialResults**: Accept partial results after minimum tasks complete successfully,
//!   cancel remaining tasks, and track both successes and errors
//! - **PartialTimeout**: Accept whatever completes before timeout, cancel incomplete tasks,
//!   and proceed with completed tasks (requires timeout configuration)
//!
//! ## Partial Results Strategy
//!
//! The `PartialResults` strategy is designed for scenarios where you want to:
//! - Optimize for latency by cancelling slow tasks
//! - Handle both successes and failures gracefully
//! - Implement fault-tolerant systems with redundancy
//! - Get results as soon as a minimum threshold is met
//!
//! ### Key Features
//!
//! - **Early Cancellation**: Once the minimum number of tasks complete successfully,
//!   remaining tasks are cancelled
//! - **Result Tracking**: Tracks successful, failed, and cancelled tasks separately
//! - **Flexible Thresholds**: Configure minimum number of completions needed
//!
//! ### Example
//!
//! ```rust
//! use cano::prelude::*;
//!
//! # #[derive(Debug, Clone, PartialEq, Eq, Hash)]
//! # enum State { Start, Process, Complete }
//! # #[derive(Clone)]
//! # struct MyTask;
//! # #[task]
//! # impl Task<State> for MyTask {
//! #     async fn run(&self) -> Result<State, CanoError> {
//! #         Ok(State::Complete)
//! #     }
//! # }
//! # async fn example() -> Result<(), CanoError> {
//! let tasks = vec![MyTask, MyTask, MyTask, MyTask];
//!
//! // Wait for 2 tasks to complete, then cancel the rest
//! let join_config = JoinConfig::new(
//!     JoinStrategy::PartialResults(2),
//!     State::Process
//! );
//!
//! let workflow = Workflow::bare()
//!     .register_split(State::Start, tasks, join_config)
//!     .add_exit_state(State::Complete);
//! # Ok(())
//! # }
//! ```

use std::borrow::Cow;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::CancellationToken;
use crate::checkpoint::CheckpointStore;
use crate::error::CanoError;
use crate::hash::FxHashMap;
use crate::observer::WorkflowObserver;
use crate::resource::Resources;
use crate::saga::ErasedCompensatable;
use crate::task::Task;

#[cfg(feature = "tracing")]
use tracing::{Instrument, Span, info_span};

mod compensation;
mod execution;
mod join;
mod subworkflow;
#[cfg(all(test, feature = "runtime-tokio"))]
pub(crate) mod test_support;

pub use execution::StateEntry;
use execution::{Entry, SplitBranch, StateSlot};
pub use join::{JoinConfig, JoinStrategy, SplitTasks};
pub use subworkflow::SubWorkflow;

/// A task that [`Workflow::register`] accepts.
///
/// The task macros implement it for every model (`#[task]`, `#[task::router]`,
/// `#[task::poll]`, `#[task::timer]`, `#[task::batch]`, `#[task::stepped]`,
/// `#[task::stream]`, `#[task::suspend]`, `#[saga::task]`), choosing the engine path
/// for the model. A hand-written [`Task`] impl (no macro) adds
/// `impl Registrable<S> for T { fn into_entry(self) -> StateEntry<S> { StateEntry::single(self) } }`.
pub trait Registrable<TState> {
    /// The state entry this task registers as.
    fn into_entry(self) -> StateEntry<TState>;
}

/// Compute `now + d` without panicking on overflow (for example `Duration::MAX`).
#[inline]
pub(crate) fn deadline_after(d: Duration) -> crate::rt::Instant {
    crate::rt::deadline_after(d)
}

/// Invoke `f` for each observer in `observers`. Used at every workflow event site;
/// a no-op when the list is empty (the common case — observers are opt-in).
///
/// Each dispatch is wrapped in `catch_unwind` so a panicking observer cannot
/// abort the runtime worker. Observer panics are converted to a `tracing::error!`
/// event (when the `tracing` feature is on) and, regardless of features, a one-line
/// stderr notice so a panic isn't silent in a default-features build — observers
/// are expected to be infallible, and surfacing the bug to the operator without
/// coupling it to the workflow's result requires *some* channel.
#[inline]
pub(crate) fn notify_observers(
    observers: &[Arc<dyn WorkflowObserver>],
    f: impl Fn(&dyn WorkflowObserver),
) {
    for observer in observers {
        let observer_ref = observer.as_ref();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(observer_ref)));
        if let Err(payload) = result {
            let msg = panic_payload_message(&*payload);
            #[cfg(feature = "tracing")]
            tracing::error!(panic = %msg, "workflow observer panicked");
            // Even with `tracing` disabled the panic deserves a signal — a
            // default-features build would otherwise drop it on the floor and
            // mask test/regression observers that use `panic!` as an assertion.
            // We rate-limit by emitting at most one message per process via an
            // atomic flag so a panicky observer fired thousands of times can't
            // flood stderr.
            #[cfg(not(feature = "tracing"))]
            observer_panic_notice(&msg);
        }
    }
}

#[cfg(not(feature = "tracing"))]
fn observer_panic_notice(msg: &str) {
    #[cfg(not(all(target_arch = "wasm32", panic = "abort")))]
    {
        use std::sync::atomic::{AtomicBool, Ordering};
        static EMITTED: AtomicBool = AtomicBool::new(false);
        // Compare-exchange so only the first panic prints; further panics are silent
        // (avoids drowning stderr in a loop) but the operator still sees one line.
        if EMITTED
            .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            eprintln!(
                "cano: workflow observer panicked (further panics will be silent until process restart): {msg}"
            );
        }
    }
    #[cfg(all(target_arch = "wasm32", panic = "abort"))]
    let _ = msg;
}

/// Best-effort extraction of a human-readable message from a panic payload.
pub(crate) fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic payload>".to_string()
    }
}

/// Drive `fut` under `catch_unwind`, converting a panic payload into a
/// `CanoError::TaskExecution("panic: <msg>")`. Use when the caller is
/// running user code (a task body, a compensate closure) and must not
/// let an unhandled panic propagate to the runtime worker.
///
/// `panic_label` is used for the `tracing::error!` event (`"{label}
/// panicked"`) when the `tracing` feature is enabled. Five call sites
/// across `workflow/execution.rs` and `workflow/compensation.rs` share
/// this shape; centralising it ensures the message format and panic-log
/// event are uniform.
///
/// Callers that need a different return shape (split-task tuples, the
/// drain's per-entry error list, the saga inline-compensate flattened
/// envelope) inline their own `catch_unwind` — see the plan's "out of
/// scope" notes for S2.
pub(crate) async fn catch_panic_to_error<T, F>(
    fut: F,
    panic_label: &'static str,
) -> Result<T, CanoError>
where
    F: std::future::Future<Output = Result<T, CanoError>>,
{
    use futures_util::FutureExt;
    use std::panic::AssertUnwindSafe;
    match AssertUnwindSafe(fut).catch_unwind().await {
        Ok(inner) => inner,
        Err(payload) => {
            let msg = panic_payload_message(&*payload);
            #[cfg(feature = "tracing")]
            tracing::error!(panic = %msg, "{} panicked", panic_label);
            #[cfg(not(feature = "tracing"))]
            let _ = panic_label;
            Err(CanoError::task_execution(format!("panic: {msg}")))
        }
    }
}

/// Per-run overrides passed to [`Workflow::orchestrate_with`] or
/// [`Workflow::resume_from_with`] so a single built and validated `Workflow`
/// can execute many concurrent runs with isolated state.
#[must_use]
#[derive(Default)]
pub struct RunOptions {
    pub(crate) workflow_id: Option<Arc<str>>,
    pub(crate) resources: Option<Resources>,
    pub(crate) fallback_resources: Option<Resources>,
    pub(crate) token: Option<CancellationToken>,
    pub(crate) total_timeout: Option<Duration>,
    pub(crate) base_lifecycle: Option<bool>,
    pub(crate) metadata: std::collections::BTreeMap<String, String>,
    pub(crate) fencing_token: Option<u64>,
}

impl RunOptions {
    /// Create empty run options (inherits everything from the `Workflow`).
    pub fn new() -> Self {
        Self::default()
    }

    /// Override the workflow id for this run.
    pub fn with_workflow_id(mut self, workflow_id: impl Into<Arc<str>>) -> Self {
        self.workflow_id = Some(workflow_id.into());
        self
    }

    /// Attach per-run overlay resources. Lookups check these first and fall back
    /// to the workflow's shared base resources without cloning them.
    ///
    /// When overlay resources are provided, the workflow's base resource lifecycle
    /// (`setup_all` / `teardown_all`) is skipped by default so shared pools stay
    /// alive across concurrent runs; call [`Workflow::setup_resources`] /
    /// [`Workflow::teardown_resources`] at service startup/shutdown, or override
    /// with [`with_base_lifecycle`](Self::with_base_lifecycle).
    pub fn with_resources(mut self, resources: Resources) -> Self {
        self.resources = Some(resources);
        self
    }

    /// Attach a cooperative [`CancellationToken`] for this run.
    pub fn with_token(mut self, token: CancellationToken) -> Self {
        self.token = Some(token);
        self
    }

    /// Override the workflow's total wall-clock timeout for this run.
    pub fn with_total_timeout(mut self, timeout: Duration) -> Self {
        self.total_timeout = Some(timeout);
        self
    }

    /// Explicitly control whether base workflow resources run `setup` / `teardown`
    /// around this call. Defaults to `false` when overlay resources are provided
    /// and `true` otherwise.
    pub fn with_base_lifecycle(mut self, run: bool) -> Self {
        self.base_lifecycle = Some(run);
        self
    }

    /// Attach a metadata key-value pair for this run (merged on top of
    /// [`Workflow::with_checkpoint_metadata`]).
    pub fn with_metadata(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.metadata.insert(key.into(), value.into());
        self
    }

    /// Attach a monotonic lease fencing token exposed to tasks via
    /// [`RunContext::fencing_token`](crate::RunContext::fencing_token).
    pub fn with_fencing_token(mut self, token: u64) -> Self {
        self.fencing_token = Some(token);
        self
    }
}

/// State machine workflow orchestration with split/join support.
///
/// **Availability:** since `0.1.0` (Split/Join since `0.7.0`) · **wasm-supported**
#[must_use]
pub struct Workflow<TState>
where
    TState: Clone + std::fmt::Debug + std::hash::Hash + Eq + Send + Sync + 'static,
{
    /// What each state runs. `Arc`-wrapped so cloning a workflow shares the entries
    /// and lazily cached `Debug` labels.
    states: FxHashMap<TState, Arc<StateSlot<TState>>>,
    /// Shared resources for all tasks
    pub(crate) resources: Arc<Resources>,
    /// Total wall-clock budget for the entire `orchestrate` / `resume_from` call.
    /// When set, the FSM aborts the in-flight task at its next await point as soon
    /// as the budget elapses and drains the compensation stack against
    /// [`compensation_timeout`](Self::compensation_timeout) (or a sensible default).
    /// `None` by default — workflows without this budget keep their zero-cost behavior.
    pub(crate) total_timeout: Option<Duration>,
    /// Optional cap on non-exit state dispatches per run (guards against cyclic
    /// FSM loops). `None` by default — zero overhead when unset.
    max_transitions: Option<usize>,
    /// Optional bound on the saga compensation drain after a total-timeout trip.
    /// When unset, the engine derives a default from the remaining wall-clock budget.
    pub(crate) compensation_timeout: Option<Duration>,
    /// Exit states that terminate workflow. Stored as a Vec because typical
    /// workflows have ≤16 exit states; linear scan beats HashSet on cache locality.
    exit_states: Vec<TState>,
    /// Lazily cached `Debug` labels matching `exit_states` by index.
    exit_labels: Vec<OnceLock<Arc<str>>>,
    /// Cached result of `validate()`. Populated on the first `orchestrate` call;
    /// subsequent calls read this and skip the O(states + splits) validation walk.
    validated: OnceLock<Result<(), CanoError>>,
    /// Observers notified of lifecycle and failure events. Empty by default;
    /// each event is delivered to every observer in registration order.
    observers: Arc<[Arc<dyn WorkflowObserver>]>,
    /// Compensators for every state registered via [`register`](Self::register),
    /// keyed by the task's [`name`](crate::saga::CompensatableTask::name). Used to look a
    /// compensator up by id when draining the compensation stack — including a stack
    /// rehydrated from a checkpoint log, where only the `task_id` string is available.
    compensators: FxHashMap<Arc<str>, Arc<dyn ErasedCompensatable<TState>>>,
    /// Optional append-only checkpoint store. When set (alongside [`workflow_id`](Self::workflow_id)),
    /// every state entry writes a [`CheckpointRow`](crate::checkpoint::CheckpointRow) before the state's task runs, so a
    /// crashed run can be resumed via [`resume_from`](Self::resume_from). `None` by default —
    /// workflows without a store keep their zero-overhead behavior.
    checkpoint_store: Option<Arc<dyn CheckpointStore>>,
    /// Identifier under which checkpoint rows are recorded for the forward
    /// (`orchestrate`) direction. Required whenever [`checkpoint_store`](Self::checkpoint_store)
    /// is set on that path (the first checkpoint write errors if it's missing);
    /// [`resume_from`](Self::resume_from) takes the id explicitly.
    workflow_id: Option<Arc<str>>,
    /// Version stamped onto every [`CheckpointRow`](crate::checkpoint::CheckpointRow) the
    /// engine appends, and checked against the persisted version when
    /// [`resume_from`](Self::resume_from) replays a run. Defaults to `0`; set via
    /// [`with_workflow_version`](Self::with_workflow_version).
    workflow_version: u32,
    /// Metadata stamped onto every [`CheckpointRow`] and exposed via [`RunContext::metadata`].
    checkpoint_metadata: std::collections::BTreeMap<String, String>,
    /// When `true`, completed runs keep their checkpoint rows instead of clearing them,
    /// so `inspect_run` / `list_runs` report `RunStatus::Completed`.
    retain_completed_checkpoints: bool,
    /// Optional tracing span
    #[cfg(feature = "tracing")]
    tracing_span: Option<Span>,
}

impl<TState> Workflow<TState>
where
    TState: Clone + std::fmt::Debug + std::hash::Hash + Eq + Send + Sync + 'static,
{
    /// Create a new workflow with the given resources
    pub fn new(resources: Resources) -> Self {
        Self {
            states: FxHashMap::default(),
            resources: Arc::new(resources),
            total_timeout: None,
            max_transitions: None,
            compensation_timeout: None,
            exit_states: Vec::new(),
            exit_labels: Vec::new(),
            validated: OnceLock::new(),
            observers: Arc::new([]),
            compensators: FxHashMap::default(),
            checkpoint_store: None,
            workflow_id: None,
            workflow_version: 0,
            checkpoint_metadata: std::collections::BTreeMap::new(),
            retain_completed_checkpoints: false,
            #[cfg(feature = "tracing")]
            tracing_span: None,
        }
    }

    /// Construct a workflow with no resources.
    ///
    /// Use when the workflow needs no external dependencies.
    /// Equivalent to `Workflow::new(Resources::new())`.
    ///
    /// # Example
    ///
    /// ```rust
    /// use cano::prelude::*;
    ///
    /// #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    /// enum Step { Start, Done }
    ///
    /// struct NoopTask;
    ///
    /// #[task]
    /// impl Task<Step> for NoopTask {
    ///     async fn run(&self) -> Result<Step, CanoError> {
    ///         Ok(Step::Done)
    ///     }
    /// }
    ///
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), CanoError> {
    /// let result = Workflow::bare()
    ///     .register(Step::Start, NoopTask)
    ///     .add_exit_state(Step::Done)
    ///     .orchestrate(Step::Start)
    ///     .await?;
    /// assert_eq!(result, Step::Done);
    /// # Ok(())
    /// # }
    /// ```
    pub fn bare() -> Self {
        Self::new(Resources::new())
    }

    /// Set a wall-clock budget for the entire `orchestrate` (or `resume_from`) call.
    ///
    /// When the budget elapses, the in-flight task is aborted at its next await
    /// point, the compensation stack is drained against a bounded budget (see
    /// [`with_compensation_timeout`](Self::with_compensation_timeout)), and the call
    /// returns [`CanoError::WorkflowTimeout`](crate::CanoError::WorkflowTimeout)
    /// — or [`CanoError::CompensationFailed`](crate::CanoError::CompensationFailed)
    /// if rollback itself fails. Contrast with
    /// [`TaskConfig::with_attempt_timeout`](crate::task::TaskConfig::with_attempt_timeout),
    /// which bounds each individual task attempt.
    ///
    /// # Example
    ///
    /// ```rust
    /// use cano::prelude::*;
    /// use std::time::Duration;
    ///
    /// # #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    /// # enum Step { Start, Done }
    /// # #[derive(Clone)]
    /// # struct Slow;
    /// # #[task]
    /// # impl Task<Step> for Slow {
    /// #     async fn run(&self) -> Result<Step, CanoError> {
    /// #         tokio::time::sleep(Duration::from_millis(50)).await;
    /// #         Ok(Step::Done)
    /// #     }
    /// # }
    /// #
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), CanoError> {
    /// let workflow = Workflow::bare()
    ///     .with_total_timeout(Duration::from_millis(10))
    ///     .register(Step::Start, Slow)
    ///     .add_exit_state(Step::Done);
    ///
    /// let err = workflow
    ///     .orchestrate(Step::Start)
    ///     .await
    ///     .expect_err("budget elapses before Done");
    /// // The engine wraps task errors with state context; `.inner()` peels one layer.
    /// assert!(matches!(err.inner(), CanoError::WorkflowTimeout { .. }));
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_total_timeout(mut self, timeout: Duration) -> Self {
        self.total_timeout = Some(timeout);
        self
    }

    /// Cap the number of non-exit state dispatches allowed in a single run.
    ///
    /// Guards cyclic workflows (or AI agent loops) from running indefinitely.
    /// When the limit is exceeded, the engine drains the saga compensation stack
    /// and returns [`CanoError::MaxTransitionsExceeded`] wrapped in
    /// [`CanoError::WithStateContext`]. On [`resume_from`](Self::resume_from),
    /// prior persisted `StateEntry` rows count toward the same limit.
    ///
    /// `limit` must be greater than `0`; [`validate`](Self::validate) rejects `0`
    /// with [`CanoError::Configuration`].
    pub fn with_max_transitions(mut self, limit: usize) -> Self {
        self.max_transitions = Some(limit);
        self.validated = OnceLock::new();
        self
    }

    /// Override the wall-clock budget for the saga compensation drain after a
    /// failure under [`with_total_timeout`](Self::with_total_timeout). Defaults
    /// to `min(total_timeout / 2, 30s)` — half of the user's configured total,
    /// capped at 30 seconds. Set explicitly to give compensations a known ceiling.
    ///
    /// Applies whenever `with_total_timeout` is set, regardless of failure
    /// cause: a per-attempt timeout, a circuit-open burst, a checkpoint-store
    /// error, or the engine-fired workflow timeout all drain under the same
    /// bounded budget.
    ///
    /// # Example
    ///
    /// ```rust
    /// # use cano::prelude::*;
    /// # use std::time::Duration;
    /// # #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    /// # enum Step { Start, Done }
    /// # #[derive(Clone)]
    /// # struct Noop;
    /// # #[task]
    /// # impl Task<Step> for Noop {
    /// #     async fn run(&self) -> Result<Step, CanoError> {
    /// #         Ok(Step::Done)
    /// #     }
    /// # }
    /// let workflow = Workflow::bare()
    ///     .with_total_timeout(Duration::from_secs(30))
    ///     .with_compensation_timeout(Duration::from_secs(5))
    ///     .register(Step::Start, Noop)
    ///     .add_exit_state(Step::Done);
    /// # let _ = workflow;
    /// ```
    pub fn with_compensation_timeout(mut self, timeout: Duration) -> Self {
        self.compensation_timeout = Some(timeout);
        self
    }

    /// Register the task that runs when the workflow enters `state`.
    ///
    /// Accepts any [`Registrable`] task; the task macros (`#[task]`, `#[task::router]`,
    /// `#[task::poll]`, `#[task::timer]`, `#[task::batch]`, `#[task::stepped]`,
    /// `#[task::stream]`, `#[task::suspend]`, `#[saga::task]`) implement it and pick the
    /// engine path for the model:
    ///
    /// - **Router** tasks are dispatched like any task but **skipped by the checkpoint
    ///   writer**: no [`CheckpointRow`](crate::checkpoint::CheckpointRow) is appended and
    ///   no sequence number is consumed (`on_state_enter` still fires). If the *initial*
    ///   state is a router and the run crashes before any other state is checkpointed,
    ///   `resume_from` finds zero rows and errors; restarting is safe, routers have no
    ///   side effects.
    /// - **Stepped** tasks run each `step` under the task's retry policy and, with a
    ///   [checkpoint store](Self::with_checkpoint_store) and
    ///   [workflow id](Self::with_workflow_id), persist every cursor as a
    ///   [`RowKind::StepCursor`](crate::checkpoint::RowKind::StepCursor) row;
    ///   [`resume_from`](Self::resume_from) continues from the last one.
    /// - **Stream** tasks are windowed by the engine, observe the run's
    ///   [`CancellationToken`](crate::CancellationToken) (flushing the in-flight window)
    ///   and, with a store and workflow id, persist each flushed window's cursor.
    /// - **Suspend** tasks park the run: `suspend` runs on entry, the engine appends a
    ///   [`RowKind::Suspended`](crate::checkpoint::RowKind::Suspended) row and returns
    ///   `Ok(state)` without clearing the log; [`resume_with`](Self::resume_with) delivers
    ///   typed external input and continues from `resume`.
    /// - **Compensatable** (saga) tasks push `(task name, serialized output)` onto the
    ///   run's compensation stack on success; if a later state fails, the stack drains
    ///   in reverse and each [`compensate`](crate::saga::CompensatableTask::compensate) runs. With a
    ///   store the output is persisted too, so a resumed run can still compensate it.
    ///   Compensation covers single-task states only.
    ///
    /// Replaces any handler previously registered for `state`. Infallible.
    pub fn register<T: Registrable<TState>>(mut self, state: TState, task: T) -> Self {
        let entry = task.into_entry().0;
        self.states.insert(state, Arc::new(StateSlot::new(entry)));
        self.rebuild_compensators();
        self.validated = OnceLock::new();
        self
    }

    /// Register multiple tasks that execute in parallel with a join configuration.
    ///
    /// `tasks` accepts any [`IntoIterator`] (a `Vec`, an array, a `(0..n).map(…)` chain,
    /// etc.); the tasks are collected eagerly at registration time. To mix different task
    /// types or task models in one split, pass a [`SplitTasks`] builder (or a collection of
    /// `Box<dyn Task<TState>>` / `Arc<dyn Task<TState>>`). Every task model's macro except
    /// `SuspendTask` and `CompensatableTask` emits a [`Task`] impl (and [`SubWorkflow`]
    /// implements [`Task`]), so stepped, stream and other model tasks run their in-memory
    /// loops here (no cursor persistence).
    pub fn register_split<T>(
        mut self,
        state: TState,
        tasks: impl IntoIterator<Item = T>,
        join_config: JoinConfig<TState>,
    ) -> Self
    where
        T: Task<TState> + 'static,
    {
        let mut branches: Vec<SplitBranch<TState>> = Vec::new();
        let mut names: Vec<Cow<'static, str>> = Vec::new();
        for t in tasks {
            let mut slot = Some(t);
            let boxed: Box<dyn Task<TState>> = if let Some(already) = (&mut slot
                as &mut dyn std::any::Any)
                .downcast_mut::<Option<Box<dyn Task<TState>>>>()
            {
                already.take().expect("slot just initialized to Some")
            } else {
                Box::new(slot.take().expect("slot just initialized to Some"))
            };
            let config = boxed.config();
            names.push(boxed.name());
            branches.push(SplitBranch {
                task: boxed,
                config,
            });
        }

        self.states.insert(
            state,
            Arc::new(StateSlot::new(Entry::Split {
                branches: Arc::from(branches),
                names,
                join_config,
            })),
        );
        self.rebuild_compensators();
        self.validated = OnceLock::new();
        self
    }

    /// Rebuild `compensators` from the currently registered `states`, ensuring
    /// replacing a state handler never drops another state's compensator or leaves
    /// a stale compensator reachable by name.
    fn rebuild_compensators(&mut self) {
        self.compensators.clear();
        for slot in self.states.values() {
            if let Entry::Compensatable { task, name, .. } = &slot.entry {
                self.compensators
                    .entry(Arc::clone(name))
                    .or_insert_with(|| Arc::clone(task));
            }
        }
    }

    /// Add exit state
    pub fn add_exit_state(mut self, state: TState) -> Self {
        if !self.exit_states.contains(&state) {
            self.exit_states.push(state);
            self.exit_labels.push(OnceLock::new());
        }
        self.validated = OnceLock::new();
        self
    }

    /// Add multiple exit states.
    ///
    /// `states` accepts any [`IntoIterator`] (a `Vec`, an array, a `.map(…)` chain, etc.);
    /// duplicates already present are skipped.
    pub fn add_exit_states(mut self, states: impl IntoIterator<Item = TState>) -> Self {
        for state in states {
            if !self.exit_states.contains(&state) {
                self.exit_states.push(state);
                self.exit_labels.push(OnceLock::new());
            }
        }
        self.validated = OnceLock::new();
        self
    }

    /// Iterate over every state that has a registered handler — every key in the
    /// internal state map populated by [`register`](Self::register) and
    /// [`register_split`](Self::register_split). **Exit-only states** added via
    /// [`add_exit_state`](Self::add_exit_state) without a handler are *not* yielded.
    ///
    /// Iteration order is unspecified (backing storage is a `HashMap`).
    pub fn registered_states(&self) -> impl Iterator<Item = &TState> {
        self.states.keys()
    }

    /// Register a [`WorkflowObserver`] to receive lifecycle and failure events.
    ///
    /// May be called more than once; every observer receives every event in
    /// registration order. Observers are additive — they do not replace or
    /// suppress the engine's `tracing` instrumentation. Registration is O(1).
    ///
    /// # Example
    ///
    /// ```rust
    /// use cano::prelude::*;
    /// use std::sync::Arc;
    /// use std::sync::atomic::{AtomicUsize, Ordering};
    ///
    /// #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    /// enum Step { Start, Done }
    ///
    /// struct NoopTask;
    /// #[task]
    /// impl Task<Step> for NoopTask {
    ///     async fn run(&self) -> Result<Step, CanoError> {
    ///         Ok(Step::Done)
    ///     }
    /// }
    ///
    /// #[derive(Default)]
    /// struct Counter(AtomicUsize);
    /// impl WorkflowObserver for Counter {
    ///     fn on_task_success(&self, _task_id: &str) {
    ///         self.0.fetch_add(1, Ordering::Relaxed);
    ///     }
    /// }
    ///
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), CanoError> {
    /// let counter = Arc::new(Counter::default());
    /// let workflow = Workflow::bare()
    ///     .register(Step::Start, NoopTask)
    ///     .add_exit_state(Step::Done)
    ///     .with_observer(counter.clone());
    /// workflow.orchestrate(Step::Start).await?;
    /// assert_eq!(counter.0.load(Ordering::Relaxed), 1);
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_observer(mut self, observer: Arc<dyn WorkflowObserver>) -> Self {
        self.observers = self.observers.iter().cloned().chain([observer]).collect();
        self
    }

    /// Attach an append-only [`CheckpointStore`] so the workflow records its FSM
    /// progress and can be resumed after a crash via [`resume_from`](Self::resume_from).
    ///
    /// When set, every state entry writes one [`CheckpointRow`](crate::checkpoint::CheckpointRow) *before* the state's
    /// task runs: the sequence, the state's `Debug` label, and `task_id` — the
    /// [`Task::name`] for a single-task state, or `""` for a split state or a pure
    /// exit state. Split states write exactly one row — the entry row — not one per
    /// parallel task.
    ///
    /// You must also call [`with_workflow_id`](Self::with_workflow_id) to name the run
    /// (for the forward direction); [`orchestrate`](Self::orchestrate) errors on the first
    /// checkpoint write if a store is attached without an id. [`resume_from`](Self::resume_from)
    /// takes the id explicitly and doesn't need the builder.
    ///
    /// Workflows without a checkpoint store are unaffected — there is zero per-transition
    /// cost when no store is attached.
    ///
    /// State labels are the `Debug` rendering of `TState`; resume relies on each registered
    /// (or exit) state having a distinct `Debug` form, which holds for any `#[derive(Debug)]`
    /// enum.
    pub fn with_checkpoint_store(mut self, checkpoint_store: Arc<dyn CheckpointStore>) -> Self {
        self.checkpoint_store = Some(checkpoint_store);
        self.validated = OnceLock::new();
        self
    }

    /// Set the identifier under which this run's [`CheckpointRow`](crate::checkpoint::CheckpointRow)s are recorded.
    ///
    /// Required whenever a [`checkpoint_store`](Self::with_checkpoint_store) is attached.
    /// [`resume_from`](Self::resume_from) takes the id explicitly, so this builder is only
    /// needed for the forward (`orchestrate`) direction.
    ///
    /// Accepts `impl Into<Arc<str>>` — `String`, `&str`, and `Arc<str>` all
    /// satisfy this. Generic wrappers should bound their parameter on
    /// `T: Into<Arc<str>>` to pass through cleanly.
    pub fn with_workflow_id(mut self, workflow_id: impl Into<Arc<str>>) -> Self {
        self.workflow_id = Some(workflow_id.into());
        self
    }

    /// Stamp this version onto every [`CheckpointRow`](crate::checkpoint::CheckpointRow)
    /// the engine appends, and reject [`resume_from`](Self::resume_from) when the
    /// persisted version differs. Defaults to `0`.
    ///
    /// Bump the version whenever the FSM shape changes between deploys (added or
    /// removed states, cursor schema, compensation output layout) so a resumed run
    /// can't silently land on an incompatible workflow definition — the mismatch
    /// surfaces as [`CanoError::WorkflowVersionMismatch`](crate::CanoError::WorkflowVersionMismatch).
    ///
    /// # Example
    ///
    /// ```rust
    /// use cano::prelude::*;
    ///
    /// # #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    /// # enum State { Start, Done }
    /// # #[derive(Clone)]
    /// # struct MyTask;
    /// # #[task]
    /// # impl Task<State> for MyTask {
    /// #     async fn run(&self) -> Result<State, CanoError> {
    /// #         Ok(State::Done)
    /// #     }
    /// # }
    /// let workflow = Workflow::bare()
    ///     .register(State::Start, MyTask)
    ///     .add_exit_state(State::Done)
    ///     .with_workflow_version(2);
    ///
    /// assert!(workflow.validate().is_ok());
    /// ```
    pub fn with_workflow_version(mut self, version: u32) -> Self {
        self.workflow_version = version;
        self
    }

    /// Attach a metadata key-value pair stamped onto every appended
    /// [`CheckpointRow`](crate::checkpoint::CheckpointRow) and exposed inside tasks
    /// via [`RunContext::metadata`](crate::RunContext::metadata).
    pub fn with_checkpoint_metadata(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.checkpoint_metadata.insert(key.into(), value.into());
        self
    }

    /// Retain checkpoint rows after normal completion instead of clearing them.
    ///
    /// When enabled, [`inspect_run`](Self::inspect_run) and [`list_runs`](Self::list_runs)
    /// report completed runs as [`RunStatus::Completed`](crate::checkpoint::RunStatus::Completed).
    /// Pair with [`CheckpointStore::prune_older_than`](crate::checkpoint::CheckpointStore::prune_older_than)
    /// for retention cleanup.
    pub fn with_retain_completed_checkpoints(mut self, retain: bool) -> Self {
        self.retain_completed_checkpoints = retain;
        self
    }

    /// Whether `label` matches one of this workflow's cached exit-state labels.
    fn is_exit_label(&self, label: &str) -> bool {
        self.exit_states
            .iter()
            .zip(self.exit_labels.iter())
            .any(|(state, cached)| {
                cached
                    .get_or_init(|| Arc::from(format!("{state:?}")))
                    .as_ref()
                    == label
            })
    }

    /// Inspect the persisted checkpoint summary for `workflow_id`.
    ///
    /// Returns `Ok(None)` when no rows exist for `workflow_id`. Runs whose latest
    /// row is a terminal exit state are reported as [`RunStatus::Completed`].
    pub async fn inspect_run(
        &self,
        workflow_id: &str,
    ) -> Result<Option<crate::checkpoint::RunSummary>, CanoError> {
        let store = self.checkpoint_store.as_ref().ok_or_else(|| {
            CanoError::configuration(
                "inspect_run requires a checkpoint store (call with_checkpoint_store)",
            )
        })?;
        let mut rows = store.load_run(workflow_id).await.map_err(|e| {
            CanoError::checkpoint_store(format!("load checkpoint run {workflow_id:?}: {e}"))
        })?;
        rows.sort_by_key(|r| r.sequence);
        let Some(mut summary) = crate::checkpoint::RunSummary::from_rows(workflow_id, &rows) else {
            return Ok(None);
        };
        if summary.workflow_version == self.workflow_version
            && !matches!(
                summary.last_kind,
                crate::checkpoint::RowKind::Suspended
                    | crate::checkpoint::RowKind::ResumeInput
                    | crate::checkpoint::RowKind::SuspendExpired
                    | crate::checkpoint::RowKind::CompensationStarted
                    | crate::checkpoint::RowKind::Compensated
                    | crate::checkpoint::RowKind::CompensationClaim
            )
            && self.is_exit_label(&summary.last_state)
        {
            summary.status = crate::checkpoint::RunStatus::Completed;
        }
        Ok(Some(summary))
    }

    /// List summaries of checkpointed runs matching `filter`.
    ///
    /// Upgrades runs whose latest row matches one of this workflow's exit states
    /// to [`RunStatus::Completed`].
    pub async fn list_runs(
        &self,
        filter: &crate::checkpoint::RunFilter,
    ) -> Result<Vec<crate::checkpoint::RunSummary>, CanoError> {
        let store = self.checkpoint_store.as_ref().ok_or_else(|| {
            CanoError::configuration(
                "list_runs requires a checkpoint store (call with_checkpoint_store)",
            )
        })?;
        let store_filter = if matches!(
            filter.status,
            Some(
                crate::checkpoint::RunStatus::Completed | crate::checkpoint::RunStatus::InProgress
            )
        ) {
            crate::checkpoint::RunFilter {
                status: Some(crate::checkpoint::RunStatus::InProgress),
                limit: None,
                prefix: filter.prefix.clone(),
                older_than_ms: filter.older_than_ms,
            }
        } else {
            filter.clone()
        };
        let mut summaries = store.list_runs(&store_filter).await?;
        for summary in &mut summaries {
            if summary.workflow_version == self.workflow_version
                && !matches!(
                    summary.last_kind,
                    crate::checkpoint::RowKind::Suspended
                        | crate::checkpoint::RowKind::ResumeInput
                        | crate::checkpoint::RowKind::SuspendExpired
                        | crate::checkpoint::RowKind::CompensationStarted
                        | crate::checkpoint::RowKind::Compensated
                        | crate::checkpoint::RowKind::CompensationClaim
                )
                && self.is_exit_label(&summary.last_state)
            {
                summary.status = crate::checkpoint::RunStatus::Completed;
            }
        }
        summaries.retain(|s| filter.matches(s));
        if let Some(limit) = filter.limit {
            summaries.truncate(limit);
        }
        Ok(summaries)
    }

    /// Set a tracing span for this workflow (requires "tracing" feature)
    #[cfg(feature = "tracing")]
    pub fn with_tracing_span(mut self, span: Span) -> Self {
        self.tracing_span = Some(span);
        self
    }

    fn validate_join_config(join_config: &JoinConfig<TState>) -> Result<(), CanoError> {
        if matches!(join_config.strategy, JoinStrategy::PartialTimeout)
            && join_config.timeout.is_none()
        {
            return Err(CanoError::configuration(
                "PartialTimeout strategy requires a timeout to be configured",
            ));
        }
        if let JoinStrategy::Percentage(p) = join_config.strategy
            && (!p.is_finite() || p <= 0.0 || p > 1.0)
        {
            return Err(CanoError::configuration(format!(
                "Percentage strategy requires a finite value in (0.0, 1.0], got {p}"
            )));
        }
        if let Some(0) = join_config.bulkhead {
            return Err(CanoError::configuration(
                "bulkhead requires a positive permit count, got 0",
            ));
        }

        Ok(())
    }

    pub(crate) fn has_suspend_states(&self) -> bool {
        self.states
            .values()
            .any(|s| matches!(s.entry, Entry::Suspend { .. }))
    }

    /// Validate the workflow configuration.
    ///
    /// Checks:
    /// - At least one exit state is defined
    /// - The workflow has at least one registered state handler
    /// - No two registered compensatable states share the same task name
    /// - A workflow with a [`SuspendTask`](crate::SuspendTask) state has a checkpoint store
    /// - With a checkpoint store attached, all distinct states format to unique `Debug` labels
    ///
    /// Call this after building the workflow to catch configuration errors early.
    ///
    /// # Errors
    ///
    /// Returns [`CanoError::Configuration`] if:
    /// - No state handlers have been registered
    /// - No exit states have been defined
    /// - Two compensatable states share a task name
    /// - A suspend task is registered without a checkpoint store
    /// - Two distinct states share a `Debug` label when a checkpoint store is attached
    ///
    /// # Example
    ///
    /// ```rust
    /// use cano::prelude::*;
    ///
    /// # #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    /// # enum State { Start, Done }
    /// # #[derive(Clone)]
    /// # struct MyTask;
    /// # #[task]
    /// # impl Task<State> for MyTask {
    /// #     async fn run(&self) -> Result<State, CanoError> {
    /// #         Ok(State::Done)
    /// #     }
    /// # }
    /// let workflow = Workflow::bare()
    ///     .register(State::Start, MyTask)
    ///     .add_exit_state(State::Done);
    ///
    /// assert!(workflow.validate().is_ok());
    /// ```
    pub fn validate(&self) -> Result<(), CanoError> {
        if self.max_transitions == Some(0) {
            return Err(CanoError::configuration(
                "max_transitions must be greater than 0",
            ));
        }
        if self.states.is_empty() {
            return Err(CanoError::configuration(
                "Workflow has no registered state handlers",
            ));
        }
        if self.exit_states.is_empty() {
            return Err(CanoError::configuration(
                "Workflow has no exit states defined — orchestration may loop forever",
            ));
        }
        // Check duplicate compensator names across currently registered states.
        let mut seen_comp_names: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let mut seen_subwf_names: std::collections::HashSet<&str> =
            std::collections::HashSet::new();
        for slot in self.states.values() {
            match &slot.entry {
                Entry::Compensatable { name, .. } => {
                    if !seen_comp_names.insert(name.as_ref()) {
                        return Err(CanoError::configuration(format!(
                            "two compensatable states share the task name {name:?}; \
                             override `name()` on one of them"
                        )));
                    }
                }
                Entry::SubWorkflow { task, name, .. } => {
                    if task.has_suspend_states() {
                        return Err(CanoError::configuration(format!(
                            "subworkflow {name:?} contains suspend states; nested SuspendTask is not supported inside SubWorkflow"
                        )));
                    }
                    if task.has_checkpoint_store() {
                        if name.contains('/') {
                            return Err(CanoError::configuration(format!(
                                "checkpointed subworkflow name {name:?} must not contain '/'"
                            )));
                        }
                        if !seen_subwf_names.insert(name.as_ref()) {
                            return Err(CanoError::configuration(format!(
                                "two checkpointed subworkflow states share the name {name:?}; \
                                 call `with_name(...)` on one of them"
                            )));
                        }
                    }
                }
                Entry::Split {
                    branches, names, ..
                } => {
                    for (branch, name) in branches.iter().zip(names.iter()) {
                        if branch.task.__cano_subworkflow_has_suspend() {
                            return Err(CanoError::configuration(format!(
                                "subworkflow {name:?} contains suspend states; nested SuspendTask is not supported inside SubWorkflow"
                            )));
                        }
                        if branch.task.__cano_checkpointed_subworkflow() {
                            if name.contains('/') {
                                return Err(CanoError::configuration(format!(
                                    "checkpointed subworkflow name {name:?} must not contain '/'"
                                )));
                            }
                            if !seen_subwf_names.insert(name.as_ref()) {
                                return Err(CanoError::configuration(format!(
                                    "two checkpointed subworkflow states share the name {name:?}; \
                                     call `with_name(...)` on one of them"
                                )));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if self.checkpoint_store.is_none() && self.has_suspend_states() {
            return Err(CanoError::configuration(
                "a suspend task requires a checkpoint store (call with_checkpoint_store)",
            ));
        }
        if self.checkpoint_store.is_some() {
            let mut seen_labels: std::collections::HashMap<String, &TState> =
                std::collections::HashMap::new();
            for state in self.all_states() {
                let label = format!("{state:?}");
                if let Some(prev) = seen_labels.insert(label.clone(), state)
                    && prev != state
                {
                    return Err(CanoError::configuration(format!(
                        "two distinct states format to the same Debug label {label:?}; \
                         checkpoint resume requires each state to have a unique Debug form"
                    )));
                }
            }
        }
        // Each join_state in a Split entry must either be registered or an exit state;
        // otherwise orchestration will always error at runtime after the split completes.
        for slot in self.states.values() {
            if let Entry::Split { join_config, .. } = &slot.entry {
                Self::validate_join_config(join_config)?;
                let js = &join_config.join_state;
                if !self.states.contains_key(js) && !self.exit_states.contains(js) {
                    return Err(CanoError::configuration(format!(
                        "Split join_state {:?} is neither registered nor an exit state",
                        js
                    )));
                }
            }
        }
        Ok(())
    }

    /// Validate that a specific state can be used as an initial state for orchestration.
    ///
    /// A valid initial state must either be registered as a handler or be an exit state.
    ///
    /// # Errors
    ///
    /// Returns [`CanoError::Configuration`] if the given state is neither registered
    /// as a handler nor declared as an exit state.
    ///
    /// # Example
    ///
    /// ```rust
    /// use cano::prelude::*;
    ///
    /// # #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    /// # enum State { Start, Done }
    /// # #[derive(Clone)]
    /// # struct MyTask;
    /// # #[task]
    /// # impl Task<State> for MyTask {
    /// #     async fn run(&self) -> Result<State, CanoError> {
    /// #         Ok(State::Done)
    /// #     }
    /// # }
    /// let workflow = Workflow::bare()
    ///     .register(State::Start, MyTask)
    ///     .add_exit_state(State::Done);
    ///
    /// assert!(workflow.validate_initial_state(&State::Start).is_ok());
    /// assert!(workflow.validate_initial_state(&State::Done).is_ok());
    /// ```
    pub fn validate_initial_state(&self, state: &TState) -> Result<(), CanoError> {
        if !self.states.contains_key(state) && !self.exit_states.contains(state) {
            return Err(CanoError::configuration(format!(
                "Initial state {:?} is neither registered nor an exit state",
                state
            )));
        }
        Ok(())
    }

    /// Explicitly run `setup` on the workflow's base resources.
    ///
    /// Use at startup when sharing one `Workflow` across concurrent
    /// [`orchestrate_with`](Self::orchestrate_with) calls carrying per-run overlay
    /// resources.
    pub async fn setup_resources(&self) -> Result<(), CanoError> {
        self.resources.setup_all().await
    }

    /// Explicitly run `teardown` on the workflow's base resources in reverse order.
    pub async fn teardown_resources(&self) -> Result<(), CanoError> {
        self.resources.teardown_all_result().await
    }

    /// Drive the workflow FSM from `initial_state` using per-run [`RunOptions`].
    ///
    /// Lets services build and validate a single `Workflow` (wrapped in `Arc`) once
    /// at startup and execute concurrent isolated runs with distinct `Blackboard`s,
    /// `workflow_id`s, cancellation tokens, or timeouts.
    pub async fn orchestrate_with(
        &self,
        initial_state: TState,
        options: RunOptions,
    ) -> Result<TState, CanoError> {
        let RunOptions {
            workflow_id,
            resources: overlay,
            fallback_resources,
            token,
            total_timeout,
            base_lifecycle,
            metadata,
            fencing_token,
        } = options;
        let run_base = base_lifecycle.unwrap_or(overlay.is_none());
        let wf_id = workflow_id.or_else(|| self.workflow_id.clone());
        let timeout_override = total_timeout;

        #[cfg(feature = "tracing")]
        let workflow_span = self.tracing_span.clone().unwrap_or_else(|| {
            if tracing::enabled!(tracing::Level::INFO) {
                info_span!("workflow_orchestrate", workflow_id = wf_id.as_deref())
            } else {
                tracing::Span::none()
            }
        });

        let run = async move {
            self.validate_cached()?;
            self.validate_initial_state(&initial_state)?;

            let with_meta = |base: &Resources| {
                if metadata.is_empty() && fencing_token.is_none() {
                    None
                } else {
                    Some(
                        base.with_run_context(Arc::new(
                            crate::resource::RunContext::with_metadata(
                                None,
                                None,
                                None,
                                Arc::new(metadata.clone()),
                            )
                            .with_fencing_token(fencing_token),
                        )),
                    )
                }
            };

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
                    let meta_view = with_meta(base_res);
                    let run_res = meta_view.as_ref().unwrap_or(base_res);
                    let r = self
                        .run_workflow_with_opts(
                            run_res,
                            initial_state,
                            wf_id,
                            token.as_ref(),
                            timeout_override,
                            fencing_token,
                        )
                        .await;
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
        };
        #[cfg(feature = "tracing")]
        let run = run.instrument(workflow_span);
        run.await
    }

    /// Drive the workflow FSM from `initial_state` until an exit state is reached.
    ///
    /// Runs lifecycle setup before execution and teardown after, regardless of outcome.
    /// The run cannot be cancelled from outside (it still honours
    /// [`with_total_timeout`](Self::with_total_timeout)); use
    /// [`orchestrate_with_token`](Self::orchestrate_with_token) to stop it on a signal.
    ///
    /// # Errors
    ///
    /// - [`CanoError::Configuration`] -- [`validate`](Self::validate) failed
    /// - [`CanoError::Workflow`] -- no handler is registered for the current state, or the
    ///   global workflow timeout was exceeded
    /// - Any [`CanoError`] variant propagated from a task during execution
    /// - The error from a failed resource `setup`, or from a failed `teardown` after a
    ///   *successful* run (the run's own error always takes precedence)
    pub async fn orchestrate(&self, initial_state: TState) -> Result<TState, CanoError> {
        self.orchestrate_inner(initial_state, None).await
    }

    /// [`orchestrate`](Self::orchestrate), cancellable through `token`.
    ///
    /// When `token` (or any clone of it) is cancelled, the in-flight cancellable task is
    /// dropped, the saga compensation stack is drained, and the call returns
    /// [`CanoError::Cancelled`] wrapped in [`CanoError::WithStateContext`] (check with
    /// [`CanoError::is_cancelled`]); a dirty rollback yields [`CanoError::CompensationFailed`]
    /// whose `errors[0]` is the wrapped cancel. Three rules govern it:
    ///
    /// - **Cooperative**: the running task is dropped at its next `.await`, so a task doing
    ///   uninterrupted synchronous work is not interrupted until it next yields.
    /// - **Saga-safe**: a [`CompensatableTask`](crate::saga::CompensatableTask) is never
    ///   interrupted mid-run (that would orphan a committed side effect with no entry to roll
    ///   back); it completes and the cancel is honoured at the next state boundary.
    /// - **Uncancellable drain**: the compensation drain itself always runs to completion.
    ///
    /// If the [`with_total_timeout`](Self::with_total_timeout) budget and the token fire
    /// together, the cancellation wins.
    ///
    /// # Errors
    ///
    /// As [`orchestrate`](Self::orchestrate), plus [`CanoError::Cancelled`] when the run was
    /// cancelled via `token`.
    pub async fn orchestrate_with_token(
        &self,
        initial_state: TState,
        token: &CancellationToken,
    ) -> Result<TState, CanoError> {
        self.orchestrate_inner(initial_state, Some(token)).await
    }

    async fn orchestrate_inner(
        &self,
        initial_state: TState,
        token: Option<&CancellationToken>,
    ) -> Result<TState, CanoError> {
        #[cfg(feature = "tracing")]
        let workflow_span = self.tracing_span.clone().unwrap_or_else(|| {
            if tracing::enabled!(tracing::Level::INFO) {
                // `workflow_id` is recorded so that, when the `metrics-tracing-context`
                // bridge is wired up, every Cano metric emitted while this span is entered
                // inherits a `workflow_id` label. `Option<&str>` records nothing for `None`.
                info_span!(
                    "workflow_orchestrate",
                    workflow_id = self.workflow_id.as_deref()
                )
            } else {
                tracing::Span::none()
            }
        });

        let run = self.orchestrate_body(initial_state, token);
        // Attach with `Instrument`, never `Span::enter()`: a guard held across `.await` stays
        // entered on this thread while other tasks run here (or exits on the wrong thread after
        // a migration), corrupting every trace on the runtime.
        #[cfg(feature = "tracing")]
        let run = run.instrument(workflow_span);
        run.await
    }

    /// Body of [`orchestrate`](Self::orchestrate), run inside the workflow span (the
    /// `with_tracing_span` span if set, else `workflow_orchestrate`).
    async fn orchestrate_body(
        &self,
        initial_state: TState,
        token: Option<&CancellationToken>,
    ) -> Result<TState, CanoError> {
        self.validate_cached()?;
        // initial_state varies per call; this still runs every time, but it's O(1).
        self.validate_initial_state(&initial_state)?;

        self.with_lifecycle(|| self.run_workflow(initial_state, token))
            .await
    }

    /// Set up resources, run `run`, then tear resources down on every exit path.
    /// The run's error wins; a teardown error is returned only when the run
    /// succeeded, so a half-torn-down world is never reported as clean.
    ///
    /// Takes a closure, not a future, so the (large) FSM future is built in place
    /// after setup instead of being moved into this one.
    async fn with_lifecycle<F, Fut>(&self, run: F) -> Result<TState, CanoError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<TState, CanoError>>,
    {
        self.resources.setup_all().await?;
        let result = run().await;
        let teardown = self.resources.teardown_all_result().await;
        match (result, teardown) {
            (Err(e), _) | (Ok(_), Err(e)) => Err(e),
            (Ok(state), Ok(())) => Ok(state),
        }
    }

    /// Validate (cached) + validate the initial state + run the FSM. No resource
    /// setup/teardown: the scheduler owns its flows' resource lifecycle.
    ///
    /// When a [`CheckpointStore`] is attached, self-heals across crashes,
    /// cancellations and failovers: empty logs run fresh, completed exit-state
    /// logs are cleared before starting a fresh run, and unfinished logs resume
    /// from their last checkpointed state without re-running resource setup.
    #[cfg(feature = "scheduler")]
    pub(crate) async fn run_once(
        &self,
        initial_state: TState,
        fallback_workflow_id: &str,
        token: Option<&CancellationToken>,
    ) -> Result<TState, CanoError> {
        self.validate_cached()?;
        self.validate_initial_state(&initial_state)?;
        let run = async move {
            let Some(store) = self.checkpoint_store.as_ref() else {
                return self.run_workflow(initial_state, token).await;
            };
            let wf_id = self
                .workflow_id
                .clone()
                .unwrap_or_else(|| Arc::from(fallback_workflow_id));
            let mut rows = store.load_run(&wf_id).await.map_err(|e| {
                CanoError::checkpoint_store(format!("load checkpoint run {wf_id:?}: {e}"))
            })?;
            rows.sort_by_key(|r| r.sequence);
            if let Some(last) = rows.last() {
                let is_completed_exit = last.workflow_version == self.workflow_version
                    && !matches!(
                        last.kind,
                        crate::checkpoint::RowKind::Suspended
                            | crate::checkpoint::RowKind::ResumeInput
                            | crate::checkpoint::RowKind::SuspendExpired
                            | crate::checkpoint::RowKind::CompensationStarted
                            | crate::checkpoint::RowKind::Compensated
                            | crate::checkpoint::RowKind::CompensationClaim
                    )
                    && self.is_exit_label(&last.state);
                if is_completed_exit {
                    if !store.clear_if_max_sequence(&wf_id, last.sequence).await? {
                        let mut reloaded = store.load_run(&wf_id).await.map_err(|e| {
                            CanoError::checkpoint_store(format!(
                                "reload checkpoint run {wf_id:?}: {e}"
                            ))
                        })?;
                        reloaded.sort_by_key(|r| r.sequence);
                        if !reloaded.is_empty() {
                            return self
                                .resume_scheduled_from_rows(wf_id, reloaded, token)
                                .await;
                        }
                    }
                } else {
                    return self.resume_scheduled_from_rows(wf_id, rows, token).await;
                }
            }
            self.run_workflow_with_id(initial_state, Some(wf_id), token)
                .await
        };
        #[cfg(feature = "tracing")]
        if let Some(span) = self.tracing_span.clone() {
            return run.instrument(span).await;
        }
        run.await
    }

    /// Run a child workflow fresh or resume it from a single `load_run` check.
    /// Completed retained exit-state logs are cleared so revisited sub-workflows
    /// execute again instead of returning a stale exit state.
    pub(crate) async fn orchestrate_or_resume_with(
        &self,
        initial_state: TState,
        options: RunOptions,
    ) -> Result<TState, CanoError> {
        let mut resume_rows = None;
        if let Some(store) = self.checkpoint_store.clone()
            && let Some(id) = options
                .workflow_id
                .clone()
                .or_else(|| self.workflow_id.clone())
        {
            let mut rows = store.load_run(&id).await.map_err(|e| {
                CanoError::checkpoint_store(format!("load checkpoint run {id:?}: {e}"))
            })?;
            rows.sort_by_key(|r| r.sequence);
            if let Some(last) = rows.last() {
                let is_completed_exit = last.workflow_version == self.workflow_version
                    && !matches!(
                        last.kind,
                        crate::checkpoint::RowKind::Suspended
                            | crate::checkpoint::RowKind::ResumeInput
                            | crate::checkpoint::RowKind::SuspendExpired
                            | crate::checkpoint::RowKind::CompensationStarted
                            | crate::checkpoint::RowKind::Compensated
                            | crate::checkpoint::RowKind::CompensationClaim
                    )
                    && self.is_exit_label(&last.state);
                if is_completed_exit {
                    if !store.clear_if_max_sequence(&id, last.sequence).await? {
                        let mut reloaded = store.load_run(&id).await.map_err(|e| {
                            CanoError::checkpoint_store(format!(
                                "reload checkpoint run {id:?}: {e}"
                            ))
                        })?;
                        reloaded.sort_by_key(|r| r.sequence);
                        if !reloaded.is_empty() {
                            resume_rows = Some((id, reloaded));
                        }
                    }
                } else {
                    resume_rows = Some((id, rows));
                }
            }
        }
        match resume_rows {
            Some((id, rows)) => Box::pin(self.resume_from_rows_with(id, rows, options)).await,
            None => Box::pin(self.orchestrate_with(initial_state, options)).await,
        }
    }

    /// Like [`run_once`](Self::run_once), applying per-run [`RunOptions`] overlays
    /// without repeating base resource `setup`/`teardown` (owned by the scheduler).
    #[cfg(feature = "scheduler")]
    pub(crate) async fn run_once_with(
        &self,
        initial_state: TState,
        fallback_workflow_id: &str,
        token: Option<&CancellationToken>,
        options: RunOptions,
    ) -> Result<TState, CanoError> {
        let RunOptions {
            workflow_id: wf_id_override,
            resources: overlay,
            fallback_resources: _,
            token: opt_token,
            total_timeout,
            metadata,
            fencing_token,
            ..
        } = options;
        // Link both tokens when present so a user `RunOptions::with_token` can never
        // disable scheduler `cancel_flow`, `cancel_flow_cluster`, lease loss, or `stop`.
        struct AbortForwarder(tokio::task::JoinHandle<()>);
        impl Drop for AbortForwarder {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let linked: Option<(CancellationToken, AbortForwarder)> = match (token, opt_token.as_ref())
        {
            (Some(sched_tok), Some(user_tok)) => {
                let child = sched_tok.child_token();
                let u = user_tok.clone();
                let c = child.clone();
                let handle = tokio::spawn(async move {
                    u.cancelled().await;
                    c.cancel();
                });
                Some((child, AbortForwarder(handle)))
            }
            _ => None,
        };
        let effective_token = match &linked {
            Some((child, _)) => Some(child),
            None => opt_token.as_ref().or(token),
        };
        if overlay.is_none()
            && total_timeout.is_none()
            && wf_id_override.is_none()
            && metadata.is_empty()
            && fencing_token.is_none()
        {
            return self
                .run_once(initial_state, fallback_workflow_id, effective_token)
                .await;
        }
        self.validate_cached()?;
        self.validate_initial_state(&initial_state)?;
        let wf_id = wf_id_override
            .or_else(|| self.workflow_id.clone())
            .or_else(|| {
                self.checkpoint_store
                    .as_ref()
                    .map(|_| Arc::from(fallback_workflow_id))
            });
        let has_overlay = overlay.is_some();
        let effective = match overlay {
            Some(per_run) => {
                let eff = Resources::overlay(&self.resources, per_run);
                eff.setup_all().await?;
                Some(eff)
            }
            None => None,
        };
        let base = effective.as_ref().unwrap_or(&self.resources);
        let meta_view = (!metadata.is_empty() || fencing_token.is_some()).then(|| {
            base.with_run_context(Arc::new(
                crate::resource::RunContext::with_metadata(
                    None,
                    None,
                    None,
                    Arc::new(metadata.clone()),
                )
                .with_fencing_token(fencing_token),
            ))
        });
        let run_res = meta_view.as_ref().unwrap_or(base);
        let run = async {
            if let (Some(store), Some(id)) = (self.checkpoint_store.as_ref(), wf_id.as_ref()) {
                let mut rows = store.load_run(id).await.map_err(|e| {
                    CanoError::checkpoint_store(format!("load checkpoint run {id:?}: {e}"))
                })?;
                rows.sort_by_key(|r| r.sequence);
                if let Some(last) = rows.last() {
                    let is_completed_exit = last.workflow_version == self.workflow_version
                        && !matches!(
                            last.kind,
                            crate::checkpoint::RowKind::Suspended
                                | crate::checkpoint::RowKind::ResumeInput
                                | crate::checkpoint::RowKind::SuspendExpired
                                | crate::checkpoint::RowKind::CompensationStarted
                                | crate::checkpoint::RowKind::Compensated
                                | crate::checkpoint::RowKind::CompensationClaim
                        )
                        && self.is_exit_label(&last.state);
                    if is_completed_exit {
                        if !store.clear_if_max_sequence(id, last.sequence).await? {
                            let mut reloaded = store.load_run(id).await.map_err(|e| {
                                CanoError::checkpoint_store(format!(
                                    "reload checkpoint run {id:?}: {e}"
                                ))
                            })?;
                            reloaded.sort_by_key(|r| r.sequence);
                            if !reloaded.is_empty() {
                                return self
                                    .resume_scheduled_from_rows_with(
                                        run_res,
                                        Arc::clone(id),
                                        reloaded,
                                        effective_token,
                                        total_timeout,
                                    )
                                    .await;
                            }
                        }
                    } else {
                        return self
                            .resume_scheduled_from_rows_with(
                                run_res,
                                Arc::clone(id),
                                rows,
                                effective_token,
                                total_timeout,
                            )
                            .await;
                    }
                }
            }
            self.run_workflow_with_opts(
                run_res,
                initial_state,
                wf_id,
                effective_token,
                total_timeout,
                fencing_token,
            )
            .await
        };
        #[cfg(feature = "tracing")]
        let outcome = if let Some(span) = self.tracing_span.clone() {
            run.instrument(span).await
        } else {
            run.await
        };
        #[cfg(not(feature = "tracing"))]
        let outcome = run.await;
        if has_overlay && let Some(eff) = effective {
            let td = eff.teardown_all_result().await;
            match (outcome, td) {
                (Err(e), _) | (Ok(_), Err(e)) => Err(e),
                (Ok(s), Ok(())) => Ok(s),
            }
        } else {
            outcome
        }
    }

    /// `validate()`, computed once and cached: the workflow shape is immutable post-build.
    #[inline]
    pub(crate) fn validate_cached(&self) -> Result<(), CanoError> {
        match self.validated.get_or_init(|| self.validate()) {
            Ok(()) => Ok(()),
            Err(e) => Err(e.clone()),
        }
    }

    async fn run_workflow(
        &self,
        initial_state: TState,
        token: Option<&CancellationToken>,
    ) -> Result<TState, CanoError> {
        self.run_workflow_with_id(initial_state, self.workflow_id.clone(), token)
            .await
    }

    async fn run_workflow_with_id(
        &self,
        initial_state: TState,
        workflow_id: Option<Arc<str>>,
        token: Option<&CancellationToken>,
    ) -> Result<TState, CanoError> {
        self.run_workflow_with_opts(
            &self.resources,
            initial_state,
            workflow_id,
            token,
            None,
            None,
        )
        .await
    }

    async fn run_workflow_with_opts(
        &self,
        resources: &Resources,
        initial_state: TState,
        workflow_id: Option<Arc<str>>,
        token: Option<&CancellationToken>,
        total_timeout_override: Option<Duration>,
        fencing_token: Option<u64>,
    ) -> Result<TState, CanoError> {
        #[cfg(feature = "metrics")]
        let _active = crate::metrics::WorkflowActiveGuard::new();
        let effective_timeout = total_timeout_override.or(self.total_timeout);
        let started: Option<std::time::Instant> =
            if cfg!(feature = "metrics") || effective_timeout.is_some() {
                Some(std::time::Instant::now())
            } else {
                None
            };
        let total_budget = started.and_then(|s| {
            total_timeout_override
                .map(|d| (s, d))
                .or_else(|| self.resolve_total_budget(s))
        });
        let result = self
            .execute_workflow_from(
                resources,
                initial_state,
                0,
                workflow_id,
                Vec::new(),
                std::collections::HashMap::new(),
                std::collections::HashMap::new(),
                None,
                false,
                false,
                false,
                Vec::new(),
                0,
                0,
                total_budget,
                token,
                fencing_token,
            )
            .await;
        self.record_run_outcome(&result, started);
        result
    }

    /// Resolve the wall-clock budget for the entire FSM call: the
    /// [`with_total_timeout`](Self::with_total_timeout) duration, or `None`
    /// (the zero-cost path) when unset.
    pub(crate) fn resolve_total_budget(
        &self,
        started: std::time::Instant,
    ) -> Option<(std::time::Instant, Duration)> {
        self.total_timeout.map(|d| (started, d))
    }

    /// Emit the workflow-run outcome metric (`completed` / `suspended` / `cancelled` /
    /// `failed`) once per run. Called by both `run_workflow` (forward) and
    /// `execute_resume_inner` (resume) so the emission lives in one place. No-op
    /// without the `metrics` feature.
    #[cfg_attr(not(feature = "metrics"), allow(unused_variables))]
    pub(crate) fn record_run_outcome(
        &self,
        result: &Result<TState, CanoError>,
        started: Option<std::time::Instant>,
    ) {
        #[cfg(feature = "metrics")]
        crate::metrics::workflow_run(
            match result {
                Ok(state) if self.is_parked_at(state) => "suspended",
                Ok(_) => "completed",
                Err(e) if e.is_cancelled() => "cancelled",
                Err(_) => "failed",
            },
            started.map_or(Duration::ZERO, |s| s.elapsed()),
        );
    }

    /// Whether a run that returned `Ok(state)` is parked at a suspend state rather
    /// than finished at an exit state.
    #[cfg(feature = "metrics")]
    fn is_parked_at(&self, state: &TState) -> bool {
        !self.exit_states.contains(state)
            && matches!(
                self.states.get(state).map(|s| &s.entry),
                Some(Entry::Suspend { .. })
            )
    }
}

impl<TState> Clone for Workflow<TState>
where
    TState: Clone + std::fmt::Debug + std::hash::Hash + Eq + Send + Sync + 'static,
{
    fn clone(&self) -> Self {
        Self {
            states: self.states.clone(),
            resources: Arc::clone(&self.resources),
            total_timeout: self.total_timeout,
            max_transitions: self.max_transitions,
            compensation_timeout: self.compensation_timeout,
            exit_states: self.exit_states.clone(),
            exit_labels: self.exit_labels.clone(),
            validated: self.validated.clone(),
            observers: Arc::clone(&self.observers),
            compensators: self.compensators.clone(),
            checkpoint_store: self.checkpoint_store.clone(),
            workflow_id: self.workflow_id.clone(),
            workflow_version: self.workflow_version,
            checkpoint_metadata: self.checkpoint_metadata.clone(),
            retain_completed_checkpoints: self.retain_completed_checkpoints,
            #[cfg(feature = "tracing")]
            tracing_span: self.tracing_span.clone(),
        }
    }
}

impl<TState> std::fmt::Debug for Workflow<TState>
where
    TState: Clone + std::fmt::Debug + std::hash::Hash + Eq + Send + Sync + 'static,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Workflow")
            .field("states", &format!("{} states", self.states.len()))
            .field("exit_states", &self.exit_states)
            .field("total_timeout", &self.total_timeout)
            .field("max_transitions", &self.max_transitions)
            .field("compensation_timeout", &self.compensation_timeout)
            .field("workflow_id", &self.workflow_id)
            .field("workflow_version", &self.workflow_version)
            .field("checkpoint_store", &self.checkpoint_store.is_some())
            .field(
                "compensators",
                &format!("{} compensators", self.compensators.len()),
            )
            .finish()
    }
}

#[cfg(all(test, feature = "metrics", feature = "runtime-tokio"))]
mod metrics_tests {
    use crate::metrics::test_support::*;
    use crate::prelude::*;

    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    enum S {
        Start,
        Mid,
        Done,
    }
    struct GoTo(S);
    #[crate::task]
    impl Task<S> for GoTo {
        async fn run(&self) -> Result<S, CanoError> {
            Ok(self.0.clone())
        }
    }
    struct Boom;
    #[crate::task]
    impl Task<S> for Boom {
        async fn run(&self) -> Result<S, CanoError> {
            Err(CanoError::task_execution("boom"))
        }
    }
    fn ok_workflow() -> Workflow<S> {
        Workflow::bare()
            .register(S::Start, GoTo(S::Mid))
            .register(S::Mid, GoTo(S::Done))
            .add_exit_state(S::Done)
    }

    #[test]
    fn successful_run_records_outcome_duration_and_clears_active_gauge() {
        let (res, rows) = run_with_recorder(|| async { ok_workflow().orchestrate(S::Start).await });
        assert_eq!(res.unwrap(), S::Done);
        assert_eq!(
            counter(
                &rows,
                "cano_workflow_runs_total",
                &[("outcome", "completed")]
            ),
            1
        );
        assert_eq!(
            histogram_count(
                &rows,
                "cano_workflow_duration_seconds",
                &[("outcome", "completed")]
            ),
            1
        );
        assert_eq!(gauge(&rows, "cano_workflow_active", &[]), 0.0);
    }

    #[test]
    fn failed_run_records_failed_outcome() {
        let (res, rows) = run_with_recorder(|| async {
            Workflow::bare()
                .register(S::Start, Boom)
                .add_exit_state(S::Done)
                .orchestrate(S::Start)
                .await
        });
        assert!(res.is_err());
        assert_eq!(
            counter(&rows, "cano_workflow_runs_total", &[("outcome", "failed")]),
            1
        );
        assert_eq!(gauge(&rows, "cano_workflow_active", &[]), 0.0);
    }

    #[test]
    fn per_state_task_durations_are_recorded_single_and_split() {
        let (res, rows) = run_with_recorder(|| async { ok_workflow().orchestrate(S::Start).await });
        assert_eq!(res.unwrap(), S::Done);
        assert_eq!(
            histogram_count(
                &rows,
                "cano_task_duration_seconds",
                &[("state", "Start"), ("kind", "single")]
            ),
            1
        );
        assert_eq!(
            histogram_count(
                &rows,
                "cano_task_duration_seconds",
                &[("state", "Mid"), ("kind", "single")]
            ),
            1
        );
    }

    #[derive(Clone)]
    struct Branch {
        fail: bool,
    }
    #[crate::task]
    impl Task<S> for Branch {
        async fn run(&self) -> Result<S, CanoError> {
            if self.fail {
                Err(CanoError::task_execution("nope"))
            } else {
                Ok(S::Done)
            }
        }
    }

    #[test]
    fn split_records_branch_results_and_a_split_kind_duration() {
        let (res, rows) = run_with_recorder(|| async {
            Workflow::bare()
                .register_split(
                    S::Start,
                    vec![
                        Branch { fail: false },
                        Branch { fail: true },
                        Branch { fail: false },
                    ],
                    JoinConfig::new(JoinStrategy::PartialResults(2), S::Done),
                )
                .add_exit_state(S::Done)
                .orchestrate(S::Start)
                .await
        });
        assert_eq!(res.unwrap(), S::Done);
        assert_eq!(
            counter(
                &rows,
                "cano_split_branch_results_total",
                &[("result", "success")]
            ),
            2
        );
        assert_eq!(
            counter(
                &rows,
                "cano_split_branch_results_total",
                &[("result", "failure")]
            ),
            1
        );
        assert_eq!(
            counter_opt(
                &rows,
                "cano_split_branch_results_total",
                &[("result", "cancelled")]
            ),
            None
        );
        assert_eq!(
            histogram_count(
                &rows,
                "cano_task_duration_seconds",
                &[("state", "Start"), ("kind", "split")]
            ),
            1
        );
    }

    #[test]
    fn cancelled_run_records_cancelled_outcome() {
        let (res, rows) = run_with_recorder(|| async {
            let token = crate::CancellationToken::new();
            token.cancel();
            ok_workflow().orchestrate_with_token(S::Start, &token).await
        });
        assert!(res.unwrap_err().is_cancelled());
        assert_eq!(
            counter(
                &rows,
                "cano_workflow_runs_total",
                &[("outcome", "cancelled")]
            ),
            1
        );
        assert_eq!(
            counter_opt(&rows, "cano_workflow_runs_total", &[("outcome", "failed")]),
            None
        );
    }
}

#[cfg(all(test, feature = "runtime-tokio"))]
mod tests {
    use super::test_support::*;
    use super::*;
    use crate::resource::Resources;
    use crate::task;
    use crate::task::Task;
    use cano_macros::task as task_macro;
    use tokio;

    #[tokio::test]
    async fn test_workflow_creation() {
        let workflow = Workflow::<TestState>::bare();

        assert_eq!(workflow.states.len(), 0);
        assert_eq!(workflow.exit_states.len(), 0);
    }

    #[tokio::test]
    async fn test_simple_workflow() {
        let workflow = Workflow::bare()
            .register(TestState::Start, SimpleTask::new(TestState::Complete))
            .add_exit_state(TestState::Complete);

        let result = workflow.orchestrate(TestState::Start).await.unwrap();
        assert_eq!(result, TestState::Complete);
    }

    #[tokio::test]
    async fn test_multi_step_workflow() {
        let workflow = Workflow::bare()
            .register(TestState::Start, SimpleTask::new(TestState::Process))
            .register(TestState::Process, SimpleTask::new(TestState::Complete))
            .add_exit_state(TestState::Complete);

        let result = workflow.orchestrate(TestState::Start).await.unwrap();
        assert_eq!(result, TestState::Complete);
    }

    #[tokio::test]
    async fn test_workflow_with_data() {
        let board = crate::blackboard::Blackboard::new();
        let resources = Resources::new().insert(board.clone());
        let workflow = Workflow::new(resources)
            .register(
                TestState::Start,
                DataTask::new("test_key", "test_value", TestState::Complete),
            )
            .add_exit_state(TestState::Complete);

        let result = workflow.orchestrate(TestState::Start).await.unwrap();
        assert_eq!(result, TestState::Complete);

        let data: String = board.get("test_key").unwrap();
        assert_eq!(data, "test_value");
    }

    #[tokio::test]
    async fn test_unregistered_state_error() {
        // Workflow has no registered handlers — orchestrate should fail validation
        // upfront rather than reaching the FSM loop.
        let workflow = Workflow::<TestState>::bare().add_exit_state(TestState::Complete);

        let result = workflow.orchestrate(TestState::Start).await;
        let err = result.unwrap_err();
        assert_eq!(err.category(), "configuration");
        assert!(err.to_string().contains("no registered state handlers"));
    }

    // --- Validation tests ---

    #[test]
    fn test_validate_empty_workflow() {
        let workflow = Workflow::<TestState>::bare();
        let result = workflow.validate();
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("no registered state handlers")
        );
    }

    #[test]
    fn test_validate_no_exit_states() {
        let workflow =
            Workflow::bare().register(TestState::Start, SimpleTask::new(TestState::Complete));
        let result = workflow.validate();
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("no exit states defined")
        );
    }

    #[test]
    fn test_validate_valid_workflow() {
        let workflow = Workflow::bare()
            .register(TestState::Start, SimpleTask::new(TestState::Complete))
            .add_exit_state(TestState::Complete);
        assert!(workflow.validate().is_ok());
    }

    #[test]
    fn test_validate_split_join_state_unregistered() {
        // join_state points to a state that is neither registered nor an exit state
        let workflow = Workflow::bare()
            .register_split(
                TestState::Start,
                vec![SimpleTask::new(TestState::Join)],
                JoinConfig::new(JoinStrategy::All, TestState::Process), // Process not registered
            )
            .add_exit_state(TestState::Complete);
        let result = workflow.validate();
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("join_state"));
    }

    #[test]
    fn test_validate_split_join_state_as_exit_state() {
        // join_state that is an exit state (valid)
        let workflow = Workflow::bare()
            .register_split(
                TestState::Start,
                vec![SimpleTask::new(TestState::Complete)],
                JoinConfig::new(JoinStrategy::All, TestState::Complete),
            )
            .add_exit_state(TestState::Complete);
        assert!(workflow.validate().is_ok());
    }

    #[tokio::test]
    async fn test_register_split_accepts_array_input() {
        // An array literal is `IntoIterator<Item = T>` but not a `Vec`; it must
        // register and run through split/join just like a `Vec` does.
        let workflow = Workflow::bare()
            .register_split(
                TestState::Start,
                [
                    SimpleTask::new(TestState::Complete),
                    SimpleTask::new(TestState::Complete),
                ],
                JoinConfig::new(JoinStrategy::All, TestState::Complete),
            )
            .add_exit_state(TestState::Complete);

        let result = workflow.orchestrate(TestState::Start).await.unwrap();
        assert_eq!(result, TestState::Complete);
    }

    #[tokio::test]
    async fn test_register_split_accepts_lazy_iterator_input() {
        // A `Range::map` adapter is a lazy iterator with no `Vec` backing — it must
        // be consumed and materialized by `register_split` without a `.collect()`.
        let workflow = Workflow::bare()
            .register_split(
                TestState::Start,
                (0..3).map(|_| SimpleTask::new(TestState::Complete)),
                JoinConfig::new(JoinStrategy::All, TestState::Complete),
            )
            .add_exit_state(TestState::Complete);

        let result = workflow.orchestrate(TestState::Start).await.unwrap();
        assert_eq!(result, TestState::Complete);
    }

    #[tokio::test]
    async fn test_add_exit_states_accepts_array_input() {
        // An array literal is `IntoIterator` but not a `Vec`.
        let workflow = Workflow::bare()
            .register(TestState::Start, SimpleTask::new(TestState::Complete))
            .add_exit_states([TestState::Complete, TestState::Error]);
        let result = workflow.orchestrate(TestState::Start).await.unwrap();
        assert_eq!(result, TestState::Complete);
    }

    #[tokio::test]
    async fn test_add_exit_states_accepts_lazy_iterator_and_dedups() {
        // A lazy iterator (no Vec) carrying a duplicate — dedup must still hold.
        let workflow = Workflow::bare()
            .register(TestState::Start, SimpleTask::new(TestState::Complete))
            .add_exit_states([TestState::Complete, TestState::Complete].into_iter());
        let result = workflow.orchestrate(TestState::Start).await.unwrap();
        assert_eq!(result, TestState::Complete);
    }

    #[test]
    fn test_validate_rejects_partial_timeout_without_timeout() {
        let workflow = Workflow::bare()
            .register_split(
                TestState::Start,
                vec![SimpleTask::new(TestState::Complete)],
                JoinConfig::new(JoinStrategy::PartialTimeout, TestState::Complete),
            )
            .add_exit_state(TestState::Complete);

        let err = workflow
            .validate()
            .expect_err("PartialTimeout without timeout must fail validation");
        assert!(matches!(err, CanoError::Configuration(_)), "got {err:?}");
        assert!(err.to_string().contains("requires a timeout"));
    }

    #[test]
    fn test_validate_rejects_invalid_percentage() {
        for value in [0.0, 1.5, f64::NAN] {
            let workflow = Workflow::bare()
                .register_split(
                    TestState::Start,
                    vec![SimpleTask::new(TestState::Complete)],
                    JoinConfig::new(JoinStrategy::Percentage(value), TestState::Complete),
                )
                .add_exit_state(TestState::Complete);

            let err = workflow
                .validate()
                .expect_err("invalid Percentage strategy must fail validation");
            assert!(matches!(err, CanoError::Configuration(_)), "got {err:?}");
            assert!(err.to_string().contains("Percentage strategy"));
        }
    }

    #[test]
    fn test_validate_rejects_zero_bulkhead() {
        let workflow = Workflow::bare()
            .register_split(
                TestState::Start,
                vec![SimpleTask::new(TestState::Complete)],
                JoinConfig::new(JoinStrategy::All, TestState::Complete).with_bulkhead(0),
            )
            .add_exit_state(TestState::Complete);

        let err = workflow
            .validate()
            .expect_err("bulkhead=0 must fail validation");
        assert!(matches!(err, CanoError::Configuration(_)), "got {err:?}");
        assert!(err.to_string().contains("bulkhead"));
    }

    #[test]
    fn test_validate_initial_state() {
        let workflow = Workflow::bare()
            .register(TestState::Start, SimpleTask::new(TestState::Complete))
            .add_exit_state(TestState::Complete);

        // Registered handler is a valid initial state
        assert!(workflow.validate_initial_state(&TestState::Start).is_ok());

        // Exit state is also a valid initial state
        assert!(
            workflow
                .validate_initial_state(&TestState::Complete)
                .is_ok()
        );

        // Unregistered, non-exit state is invalid
        let result = workflow.validate_initial_state(&TestState::Process);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("neither registered nor an exit state")
        );
    }

    // Edge case coverage tests

    // ------------------------------------------------------------------
    // Workflow::bare() + resource-free `run(&self)` integration
    // ------------------------------------------------------------------

    struct BareWorkflowTask;

    #[task_macro]
    impl Task<TestState> for BareWorkflowTask {
        async fn run(&self) -> Result<TestState, CanoError> {
            Ok(TestState::Complete)
        }
    }

    #[tokio::test]
    async fn test_workflow_bare_runs_resource_free_task() {
        let result = Workflow::bare()
            .register(TestState::Start, BareWorkflowTask)
            .add_exit_state(TestState::Complete)
            .orchestrate(TestState::Start)
            .await
            .unwrap();
        assert_eq!(result, TestState::Complete);
    }

    // ------------------------------------------------------------------
    // router tests
    // ------------------------------------------------------------------

    // Note: inside the `cano` crate the inherent `#[task::router(state = S)]` form emits
    // `::cano::RouterTask<...>` paths that don't resolve. Use the trait-impl form instead.

    #[tokio::test]
    async fn test_router_orchestration_round_trip() {
        use crate::task::RouterTask;

        // A router that unconditionally routes Start → Process → Complete.
        struct RouteToProcess;

        #[task::router]
        impl RouterTask<TestState> for RouteToProcess {
            async fn route(&self, _res: &Resources) -> Result<TestState, CanoError> {
                Ok(TestState::Process)
            }
        }

        let result = Workflow::bare()
            .register(TestState::Start, RouteToProcess)
            .register(TestState::Process, SimpleTask::new(TestState::Complete))
            .add_exit_state(TestState::Complete)
            .orchestrate(TestState::Start)
            .await
            .unwrap();

        assert_eq!(result, TestState::Complete);
    }

    #[test]
    fn registered_states_returns_all_registered_keys() {
        use crate::task::RouterTask;

        struct GoRoute;
        #[task::router]
        impl RouterTask<TestState> for GoRoute {
            async fn route(&self, _res: &Resources) -> Result<TestState, CanoError> {
                Ok(TestState::Process)
            }
        }

        let wf = Workflow::bare()
            .register(TestState::Start, SimpleTask::new(TestState::Process))
            .register(TestState::Process, GoRoute)
            .register_split(
                TestState::Split,
                vec![SimpleTask::new(TestState::Join)],
                JoinConfig::new(JoinStrategy::All, TestState::Join),
            )
            .add_exit_state(TestState::Complete);

        let mut registered: Vec<TestState> = wf.registered_states().cloned().collect();
        registered.sort_by_key(|s| format!("{s:?}"));
        assert_eq!(
            registered,
            vec![TestState::Process, TestState::Split, TestState::Start]
        );
    }

    #[test]
    fn test_validate_passes_with_router_state() {
        use crate::task::RouterTask;

        struct RouteToComplete;

        #[task::router]
        impl RouterTask<TestState> for RouteToComplete {
            async fn route(&self, _res: &Resources) -> Result<TestState, CanoError> {
                Ok(TestState::Complete)
            }
        }

        let workflow = Workflow::bare()
            .register(TestState::Start, RouteToComplete)
            .add_exit_state(TestState::Complete);

        assert!(workflow.validate().is_ok());
    }

    // ------------------------------------------------------------------
    // with_total_timeout / with_compensation_timeout builder tests
    // ------------------------------------------------------------------

    #[test]
    fn test_with_total_timeout_stores_value_and_clones() {
        use std::time::Duration;
        let wf = Workflow::<TestState>::bare()
            .with_total_timeout(Duration::from_secs(5))
            .with_compensation_timeout(Duration::from_millis(750))
            .register(TestState::Start, SimpleTask::new(TestState::Complete))
            .add_exit_state(TestState::Complete);
        assert_eq!(wf.total_timeout, Some(Duration::from_secs(5)));
        assert_eq!(wf.compensation_timeout, Some(Duration::from_millis(750)));
        let cloned = wf.clone();
        assert_eq!(cloned.total_timeout, Some(Duration::from_secs(5)));
        assert_eq!(
            cloned.compensation_timeout,
            Some(Duration::from_millis(750))
        );
    }

    #[test]
    fn test_with_total_timeout_defaults_to_none() {
        let wf = Workflow::<TestState>::bare();
        assert_eq!(wf.total_timeout, None);
        assert_eq!(wf.compensation_timeout, None);
    }

    #[test]
    fn test_workflow_debug_includes_total_and_compensation_timeouts() {
        use std::time::Duration;
        let wf = Workflow::<TestState>::bare()
            .with_total_timeout(Duration::from_secs(5))
            .with_compensation_timeout(Duration::from_millis(750));
        let debug_str = format!("{wf:?}");
        assert!(debug_str.contains("total_timeout"), "got: {debug_str}");
        assert!(
            debug_str.contains("compensation_timeout"),
            "got: {debug_str}"
        );
    }

    #[tokio::test]
    async fn orchestrate_survives_observer_panic_via_notify_observers_catch_unwind() {
        // A panicking observer must NOT abort the orchestrate caller — the
        // scheduler had its own catch_unwind, but direct `orchestrate` users
        // relied on `notify_observers` being panic-safe. This test exercises
        // the orchestrate path directly with an observer that panics on
        // every state-enter call; the workflow should still complete.
        use crate::observer::WorkflowObserver;

        struct PanickyObserver;
        impl WorkflowObserver for PanickyObserver {
            fn on_state_enter(&self, _state: &str) {
                panic!("observer panic — must not abort the workflow");
            }
        }

        let result = Workflow::bare()
            .register(TestState::Start, SimpleTask::new(TestState::Complete))
            .add_exit_state(TestState::Complete)
            .with_observer(Arc::new(PanickyObserver))
            .orchestrate(TestState::Start)
            .await
            .expect("orchestrate must complete despite observer panic");
        assert_eq!(result, TestState::Complete);
    }

    #[tokio::test]
    async fn repeated_observer_panics_do_not_block_workflow_progress() {
        // Regression for F15: even with `tracing` disabled, the no-tracing
        // fallback (one-shot stderr) must NEVER block, deadlock, or otherwise
        // disrupt the FSM loop when the same observer panics many times.
        // The atomic rate-limit means only the first panic actually prints;
        // the remaining N-1 must still flow through the catch_unwind silently.
        use crate::observer::WorkflowObserver;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountThenPanic(Arc<AtomicUsize>);
        impl WorkflowObserver for CountThenPanic {
            fn on_state_enter(&self, _state: &str) {
                self.0.fetch_add(1, Ordering::SeqCst);
                panic!("repeated panic — must not block the FSM loop");
            }
        }

        let count = Arc::new(AtomicUsize::new(0));
        let result = Workflow::bare()
            .register(TestState::Start, SimpleTask::new(TestState::Process))
            .register(TestState::Process, SimpleTask::new(TestState::Complete))
            .add_exit_state(TestState::Complete)
            .with_observer(Arc::new(CountThenPanic(Arc::clone(&count))))
            .orchestrate(TestState::Start)
            .await
            .expect("orchestrate must complete despite repeated observer panics");
        assert_eq!(result, TestState::Complete);
        // Three state entries (Start, Process, Complete) — the panic fires per
        // entry; if any panic propagated, the FSM would not have completed.
        assert_eq!(count.load(Ordering::SeqCst), 3);
    }

    // ------------------------------------------------------------------
    // Edge cases: exit-state handling, runtime transition errors, builder semantics
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn orchestrate_with_exit_state_as_initial_returns_immediately() {
        // The exit-state check precedes the handler lookup, so starting *at* an exit state
        // returns it without running any task.
        let start = SimpleTask::new(TestState::Complete);
        let wf = Workflow::bare()
            .register(TestState::Start, start.clone())
            .add_exit_state(TestState::Complete);
        let result = wf.orchestrate(TestState::Complete).await.unwrap();
        assert_eq!(result, TestState::Complete);
        assert_eq!(
            start.count(),
            0,
            "no handler runs when the initial state is an exit state"
        );
    }

    #[tokio::test]
    async fn exit_state_takes_precedence_over_registered_handler() {
        // `Process` is BOTH a registered handler AND an exit state. Reaching it must exit
        // (the exit check at line ~357 runs before the handler lookup) — its task never runs.
        let process = SimpleTask::new(TestState::Start); // would loop back to Start if it ran
        let wf = Workflow::bare()
            .register(TestState::Start, SimpleTask::new(TestState::Process))
            .register(TestState::Process, process.clone())
            .add_exit_state(TestState::Process);
        let result = wf.orchestrate(TestState::Start).await.unwrap();
        assert_eq!(result, TestState::Process);
        assert_eq!(
            process.count(),
            0,
            "an exit state short-circuits before its handler runs"
        );
    }

    #[tokio::test]
    async fn transition_to_unregistered_state_errors_at_runtime() {
        // The workflow validates fine (has handlers + an exit state), but Start routes to
        // Process, which has no handler and isn't an exit state -> runtime "No task registered".
        let wf = Workflow::bare()
            .register(TestState::Start, SimpleTask::new(TestState::Process))
            .add_exit_state(TestState::Complete);
        let err = wf.orchestrate(TestState::Start).await.unwrap_err();
        assert!(err.to_string().contains("No task registered"), "got: {err}");
    }

    #[tokio::test]
    async fn orchestrate_from_unknown_initial_state_errors() {
        // Distinct from the empty-workflow case: the workflow is valid, but the *initial* state
        // is neither a registered handler nor an exit state -> validate_initial_state error.
        let wf = Workflow::bare()
            .register(TestState::Start, SimpleTask::new(TestState::Complete))
            .add_exit_state(TestState::Complete);
        let err = wf.orchestrate(TestState::Process).await.unwrap_err();
        assert_eq!(err.category(), "configuration");
        assert!(
            err.to_string()
                .contains("neither registered nor an exit state"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn register_replaces_a_prior_handler_for_the_same_state() {
        let first = SimpleTask::new(TestState::Process); // would route to an unregistered state
        let wf = Workflow::bare()
            .register(TestState::Start, first.clone())
            .register(TestState::Start, SimpleTask::new(TestState::Complete)) // replaces `first`
            .add_exit_state(TestState::Complete);
        let result = wf.orchestrate(TestState::Start).await.unwrap();
        assert_eq!(result, TestState::Complete); // the second handler ran
        assert_eq!(first.count(), 0, "the replaced handler must not run");
    }

    struct LoopUntil {
        limit: u32,
        count: Arc<std::sync::atomic::AtomicU32>,
    }
    #[task_macro]
    impl Task<TestState> for LoopUntil {
        async fn run(&self) -> Result<TestState, CanoError> {
            use std::sync::atomic::Ordering;
            let n = self.count.fetch_add(1, Ordering::SeqCst) + 1;
            if n >= self.limit {
                Ok(TestState::Complete)
            } else {
                Ok(TestState::Start) // self-loop
            }
        }
    }

    #[tokio::test]
    async fn self_looping_state_runs_until_it_routes_to_exit() {
        // A state whose task returns its own state re-runs each iteration until it routes to an
        // exit state — the FSM loop handles cycles, terminating only on an exit state.
        let count = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let wf = Workflow::bare()
            .register(
                TestState::Start,
                LoopUntil {
                    limit: 5,
                    count: Arc::clone(&count),
                },
            )
            .add_exit_state(TestState::Complete);
        let result = wf.orchestrate(TestState::Start).await.unwrap();
        assert_eq!(result, TestState::Complete);
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 5);
    }

    #[tokio::test]
    async fn empty_split_joins_to_its_join_state() {
        // A split with zero branches: the All-join is vacuously satisfied, so the engine
        // transitions straight to the join_state. A timeout guard turns a hang regression into a
        // failure instead of stalling the suite.
        let wf = Workflow::bare()
            .register_split(
                TestState::Start,
                Vec::<SimpleTask>::new(),
                JoinConfig::new(JoinStrategy::All, TestState::Complete),
            )
            .add_exit_state(TestState::Complete);
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            wf.orchestrate(TestState::Start),
        )
        .await
        .expect("orchestrate of an empty split must not hang");
        assert_eq!(result.unwrap(), TestState::Complete);
    }

    #[test]
    fn add_exit_state_and_add_exit_states_deduplicate() {
        let wf = Workflow::<TestState>::bare()
            .add_exit_state(TestState::Complete)
            .add_exit_state(TestState::Complete) // duplicate ignored
            .add_exit_states(vec![
                TestState::Complete, // duplicate ignored
                TestState::Error,
                TestState::Error, // duplicate ignored
            ]);
        assert_eq!(wf.exit_states.len(), 2);
        assert!(wf.exit_states.contains(&TestState::Complete));
        assert!(wf.exit_states.contains(&TestState::Error));
    }

    #[test]
    fn workflow_id_and_version_are_stored_defaulted_and_cloned() {
        let wf = Workflow::<TestState>::bare();
        assert_eq!(wf.workflow_version, 0); // default
        assert!(wf.workflow_id.is_none());

        let wf = wf.with_workflow_id("run-42").with_workflow_version(7);
        assert_eq!(wf.workflow_version, 7);
        assert_eq!(wf.workflow_id.as_deref(), Some("run-42"));

        let cloned = wf.clone();
        assert_eq!(cloned.workflow_version, 7);
        assert_eq!(cloned.workflow_id.as_deref(), Some("run-42"));
    }
}

/// Edge-case unit tests for `resolve_total_budget` — the budget is simply the
/// `with_total_timeout` duration (or `None`).
#[cfg(all(test, feature = "runtime-tokio"))]
mod resolve_total_budget_tests {
    use super::test_support::TestState;
    use super::*;
    use std::time::Duration;

    #[test]
    fn unset_returns_none() {
        let w = Workflow::<TestState>::bare();
        assert!(w.resolve_total_budget(std::time::Instant::now()).is_none());
    }

    #[test]
    fn total_timeout_set_returns_total() {
        let w = Workflow::<TestState>::bare().with_total_timeout(Duration::from_secs(7));
        let now = std::time::Instant::now();
        let (start, limit) = w.resolve_total_budget(now).unwrap();
        assert_eq!(start, now);
        assert_eq!(limit, Duration::from_secs(7));
    }

    #[tokio::test]
    async fn replacing_duplicate_compensatable_state_clears_error_and_preserves_first_compensator()
    {
        use super::test_support::{CompLog, CompTask, FailTask};
        use std::sync::Mutex;
        let log: CompLog = Arc::new(Mutex::new(Vec::new()));

        let wf = Workflow::bare()
            .register(
                TestState::Start,
                CompTask::ok("dup_comp", 10, TestState::Process, &log),
            )
            .register(
                TestState::Process,
                CompTask::ok("dup_comp", 20, TestState::Complete, &log),
            )
            .add_exit_state(TestState::Complete);
        assert!(
            wf.validate().is_err(),
            "duplicate compensator name must fail"
        );

        // Replacing `Process` with a failing plain task resolves the duplicate AND keeps
        // `Start`'s compensator intact for rollback!
        let fixed = wf.register(TestState::Process, FailTask::new(true));
        fixed
            .validate()
            .expect("overwriting duplicate must clear validation error");
        let err = fixed.orchestrate(TestState::Start).await.unwrap_err();
        assert!(err.to_string().contains("intentionally failed"), "{err}");
        assert_eq!(*log.lock().unwrap(), vec![("dup_comp".to_string(), 10)]);
    }

    #[test]
    fn validate_rejects_colliding_debug_labels_when_checkpoint_store_is_attached() {
        use crate::testing::InMemoryCheckpointStore;

        #[derive(Clone, PartialEq, Eq, Hash)]
        enum Colliding {
            First,
            Second,
        }
        impl std::fmt::Debug for Colliding {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("SameLabel")
            }
        }
        struct GoSecond;
        #[crate::task(state = Colliding)]
        impl GoSecond {
            async fn run(&self) -> Result<Colliding, CanoError> {
                Ok(Colliding::Second)
            }
        }

        let store = Arc::new(InMemoryCheckpointStore::new());
        let wf = Workflow::bare()
            .register(Colliding::First, GoSecond)
            .add_exit_state(Colliding::Second);
        assert!(
            wf.validate().is_ok(),
            "without checkpoint store, Debug label uniqueness is not required"
        );
        let with_store = wf.with_checkpoint_store(store);
        let err = with_store
            .validate()
            .expect_err("colliding Debug labels must fail validate with a checkpoint store");
        assert_eq!(err.category(), "configuration");
        assert!(err.to_string().contains("SameLabel"), "{err}");
    }
}

/// Edge-case unit tests for `catch_panic_to_error`. The integration-level
/// sentinels (every single/compensatable/stepped panic test) exercise the
/// helper end-to-end through the task dispatch; this module pins down the
/// helper's contract in isolation so a regression in panic-message
/// extraction or error shape lands here first.
#[cfg(all(test, feature = "runtime-tokio"))]
mod catch_panic_to_error_tests {
    use super::*;

    #[tokio::test]
    async fn passes_through_ok_result_unchanged() {
        let result =
            catch_panic_to_error(async { Ok::<u32, CanoError>(42) }, "non-panicking").await;
        assert_eq!(result.unwrap(), 42);
    }

    #[tokio::test]
    async fn passes_through_err_result_unchanged() {
        // A non-panicking future that returns `Err` must surface that error
        // verbatim — NOT convert it to "panic: ...".
        let result = catch_panic_to_error::<u32, _>(
            async { Err(CanoError::task_execution("explicit failure")) },
            "non-panicking",
        )
        .await;
        match result {
            Err(CanoError::TaskExecution(m)) => assert_eq!(m, "explicit failure"),
            other => panic!("expected explicit TaskExecution err, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn str_literal_panic_payload_yields_panic_prefixed_task_execution_err() {
        let result = catch_panic_to_error::<u32, _>(
            async {
                panic!("static literal");
            },
            "labelled",
        )
        .await;
        match result {
            Err(CanoError::TaskExecution(m)) => assert_eq!(m, "panic: static literal"),
            other => panic!("expected TaskExecution(\"panic: ...\"), got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn formatted_string_panic_payload_preserves_message() {
        let result = catch_panic_to_error::<u32, _>(
            async {
                let detail = 99;
                panic!("formatted message {detail}");
            },
            "labelled",
        )
        .await;
        match result {
            Err(CanoError::TaskExecution(m)) => assert_eq!(m, "panic: formatted message 99"),
            other => panic!("expected formatted TaskExecution, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn non_string_panic_payload_yields_fallback_message() {
        // `panic_any` with a non-string payload exercises the
        // `panic_payload_message` fallback ("<non-string panic payload>").
        let result = catch_panic_to_error::<u32, _>(
            async {
                std::panic::panic_any(42i32);
            },
            "labelled",
        )
        .await;
        match result {
            Err(CanoError::TaskExecution(m)) => {
                assert_eq!(m, "panic: <non-string panic payload>")
            }
            other => panic!("expected fallback TaskExecution, got: {other:?}"),
        }
    }
}
