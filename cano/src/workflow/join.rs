//! Join strategies and configuration for parallel split tasks.
//!
//! **Availability:** since `0.7.0` (`bulkhead` since `0.12.0`) · **wasm-supported**
//!
//! [`Workflow::register_split`] runs several tasks in parallel; a [`JoinConfig`]
//! decides when the workflow may proceed past them and which state to enter next.
//!
//! [`Workflow::register_split`]: crate::workflow::Workflow::register_split

use std::time::Duration;

use crate::task::Task;

/// Builder for a heterogeneous list of parallel branches passed to
/// [`Workflow::register_split`](crate::workflow::Workflow::register_split).
///
/// Accepts different concrete [`Task`] types (including `PollTask`, `TimerTask`,
/// `BatchTask`, `RouterTask`, `SteppedTask`, and `StreamTask` via their companion
/// `Task` impls, plus [`SubWorkflow`](crate::SubWorkflow)) without needing a manual
/// enum wrapper. Each branch preserves its own [`Task::config`] and [`Task::name`].
///
/// # Example
///
/// ```rust
/// use cano::prelude::*;
///
/// #[derive(Debug, Clone, PartialEq, Eq, Hash)]
/// enum State { Fanout, Join, Done }
///
/// struct FetchProfile;
/// #[task(state = State)]
/// impl FetchProfile {
///     async fn run(&self, res: &Resources) -> Result<State, CanoError> {
///         res.get::<Blackboard>()?.put("profile", true);
///         Ok(State::Join)
///     }
/// }
///
/// struct CheckCredit;
/// #[task(state = State)]
/// impl CheckCredit {
///     async fn run(&self, res: &Resources) -> Result<State, CanoError> {
///         res.get::<Blackboard>()?.put("credit", true);
///         Ok(State::Join)
///     }
/// }
///
/// struct JoinTask;
/// #[task(state = State)]
/// impl JoinTask {
///     async fn run(&self, res: &Resources) -> Result<State, CanoError> {
///         let board = res.get::<Blackboard>()?;
///         assert!(board.get::<bool>("profile")? && board.get::<bool>("credit")?);
///         Ok(State::Done)
///     }
/// }
///
/// # #[tokio::main]
/// # async fn main() -> Result<(), CanoError> {
/// let branches = SplitTasks::new()
///     .with(FetchProfile)
///     .with(CheckCredit);
/// let wf = Workflow::new(Resources::new().insert(Blackboard::new()))
///     .register_split(State::Fanout, branches, JoinConfig::new(JoinStrategy::All, State::Join))
///     .register(State::Join, JoinTask)
///     .add_exit_state(State::Done);
/// assert_eq!(wf.orchestrate(State::Fanout).await?, State::Done);
/// # Ok(())
/// # }
/// ```
pub struct SplitTasks<TState>(Vec<Box<dyn Task<TState>>>)
where
    TState: Clone + std::fmt::Debug + Send + Sync + 'static;

impl<TState> Default for SplitTasks<TState>
where
    TState: Clone + std::fmt::Debug + Send + Sync + 'static,
{
    fn default() -> Self {
        Self::new()
    }
}

impl<TState> SplitTasks<TState>
where
    TState: Clone + std::fmt::Debug + Send + Sync + 'static,
{
    /// Create an empty heterogeneous split task list.
    #[must_use]
    pub fn new() -> Self {
        Self(Vec::new())
    }

    /// Append a task branch and return `self` for chaining.
    #[must_use]
    pub fn with<T>(mut self, task: T) -> Self
    where
        T: Task<TState> + 'static,
    {
        self.0.push(Box::new(task));
        self
    }

    /// Append a task branch in place.
    pub fn push<T>(&mut self, task: T)
    where
        T: Task<TState> + 'static,
    {
        self.0.push(Box::new(task));
    }

    /// Number of branches currently added.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether no branches have been added yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl<TState> IntoIterator for SplitTasks<TState>
where
    TState: Clone + std::fmt::Debug + Send + Sync + 'static,
{
    type Item = Box<dyn Task<TState>>;
    type IntoIter = std::vec::IntoIter<Box<dyn Task<TState>>>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

/// Strategy for joining parallel tasks
///
/// **Availability:** since `0.7.0` · **wasm-supported**
#[derive(Clone, Debug, PartialEq)]
pub enum JoinStrategy {
    /// All tasks must complete successfully
    All,
    /// Any single task completion triggers join
    Any,
    /// Specific number of tasks must complete
    Quorum(usize),
    /// A fraction of tasks must complete successfully.
    ///
    /// The value must be in the range `(0.0, 1.0]`. A value of `1.0` means all tasks
    /// must succeed (equivalent to [`All`](JoinStrategy::All)). Values outside this
    /// range make [`Workflow::validate`](crate::workflow::Workflow::validate) (run before every
    /// `orchestrate` / `resume_from`) return [`CanoError::Configuration`](crate::CanoError::Configuration).
    Percentage(f64),
    /// Accept partial results - continues after minimum tasks complete successfully,
    /// cancels remaining tasks, and returns both successes and errors
    /// Parameter is the minimum number of tasks that must complete successfully
    PartialResults(usize),
    /// Accept whatever completes before the deadline, then cancel the rest.
    ///
    /// The join succeeds as long as at least one task (success **or** failure) finished
    /// before the timeout; the workflow continues with [`JoinConfig::join_state`].
    /// If zero tasks complete before the deadline, the workflow errors with
    /// [`CanoError::Workflow`](crate::CanoError::Workflow).
    ///
    /// Unlike [`PartialResults`](JoinStrategy::PartialResults), which waits for a
    /// minimum number of *successful* completions, `PartialTimeout` is purely
    /// time-bounded and accepts any mixture of successes and failures.
    ///
    /// **Requires** a timeout to be set via [`JoinConfig::with_timeout`]; configuring
    /// this strategy without a timeout fails validation with
    /// [`CanoError::Configuration`](crate::CanoError::Configuration).
    PartialTimeout,
}

impl JoinStrategy {
    /// Check if the join condition is met based on completed/total tasks
    pub fn is_satisfied(&self, completed: usize, total: usize) -> bool {
        match self {
            JoinStrategy::All => completed >= total,
            JoinStrategy::Any => completed >= 1,
            JoinStrategy::Quorum(n) => completed >= *n,
            JoinStrategy::Percentage(p) => {
                // Percentage must be in (0.0, 1.0] — validated at execute_split_join entry.
                // Saturate to usize::MAX rather than wrap; a task count large enough to
                // overflow f64→usize would OOM first anyway.
                let required_f = (total as f64 * p).ceil();
                let required = if required_f >= usize::MAX as f64 {
                    usize::MAX
                } else {
                    required_f as usize
                };
                completed >= required
            }
            JoinStrategy::PartialResults(min) => completed >= *min,
            JoinStrategy::PartialTimeout => completed >= 1, // At least one task must complete
        }
    }
}

/// Configuration for join behavior after split tasks
///
/// **Availability:** since `0.7.0` (`bulkhead` since `0.12.0`) · **wasm-supported**
#[must_use]
#[derive(Clone)]
pub struct JoinConfig<TState> {
    /// Strategy to determine when to proceed
    pub strategy: JoinStrategy,
    /// Optional timeout for the split execution
    pub timeout: Option<Duration>,
    /// State to transition to after join condition is met
    pub join_state: TState,
    /// Optional bulkhead: maximum number of split tasks allowed to run
    /// concurrently. When `None` (default) all tasks run as soon as the
    /// runtime can schedule them. When `Some(n)`, a `tokio::sync::Semaphore`
    /// with `n` permits gates each task body, so excess tasks queue until
    /// a permit is free. `Some(0)` fails validation with
    /// [`CanoError::Configuration`](crate::CanoError::Configuration).
    pub bulkhead: Option<usize>,
}

impl<TState> JoinConfig<TState>
where
    TState: Clone,
{
    /// Create a new join configuration
    pub fn new(strategy: JoinStrategy, join_state: TState) -> Self {
        Self {
            strategy,
            timeout: None,
            join_state,
            bulkhead: None,
        }
    }

    /// Set timeout for the split execution
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Cap concurrent split task execution at `n`. `0` is rejected when the
    /// split runs.
    pub fn with_bulkhead(mut self, n: usize) -> Self {
        self.bulkhead = Some(n);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_join_strategy_is_satisfied() {
        assert!(JoinStrategy::All.is_satisfied(3, 3));
        assert!(!JoinStrategy::All.is_satisfied(2, 3));

        assert!(JoinStrategy::Any.is_satisfied(1, 3));
        assert!(!JoinStrategy::Any.is_satisfied(0, 3));

        assert!(JoinStrategy::Quorum(2).is_satisfied(2, 3));
        assert!(JoinStrategy::Quorum(2).is_satisfied(3, 3));
        assert!(!JoinStrategy::Quorum(2).is_satisfied(1, 3));

        assert!(JoinStrategy::Percentage(0.5).is_satisfied(2, 4));
        assert!(JoinStrategy::Percentage(0.75).is_satisfied(3, 4));
        assert!(!JoinStrategy::Percentage(0.75).is_satisfied(2, 4));

        assert!(JoinStrategy::PartialResults(2).is_satisfied(2, 4));
        assert!(JoinStrategy::PartialResults(2).is_satisfied(3, 4));
        assert!(!JoinStrategy::PartialResults(2).is_satisfied(1, 4));

        assert!(JoinStrategy::PartialTimeout.is_satisfied(1, 4));
        assert!(JoinStrategy::PartialTimeout.is_satisfied(3, 4));
        assert!(!JoinStrategy::PartialTimeout.is_satisfied(0, 4));
    }

    // ----- edge cases: is_satisfied boundaries -----

    #[test]
    fn is_satisfied_boundary_cases() {
        // `All` over zero tasks is vacuously satisfied (the empty-split case).
        assert!(JoinStrategy::All.is_satisfied(0, 0));
        // `Any` needs >= 1 completion; zero tasks can never satisfy it.
        assert!(!JoinStrategy::Any.is_satisfied(0, 0));
        // `Quorum(0)` is always satisfied; a quorum larger than the task count never is.
        assert!(JoinStrategy::Quorum(0).is_satisfied(0, 3));
        assert!(!JoinStrategy::Quorum(5).is_satisfied(3, 3));
        // `PartialResults(0)` is always satisfied.
        assert!(JoinStrategy::PartialResults(0).is_satisfied(0, 4));
        // `PartialTimeout` is not satisfied with zero completions.
        assert!(!JoinStrategy::PartialTimeout.is_satisfied(0, 4));
    }

    #[test]
    fn percentage_uses_ceil_and_handles_one_and_zero_total() {
        // 1.0 == `All`: every task must complete.
        assert!(JoinStrategy::Percentage(1.0).is_satisfied(3, 3));
        assert!(!JoinStrategy::Percentage(1.0).is_satisfied(2, 3));
        // `ceil` rounding on an odd total: 50% of 3 -> ceil(1.5) = 2 required.
        assert!(!JoinStrategy::Percentage(0.5).is_satisfied(1, 3));
        assert!(JoinStrategy::Percentage(0.5).is_satisfied(2, 3));
        // Zero total -> required = ceil(0) = 0 -> vacuously satisfied.
        assert!(JoinStrategy::Percentage(0.5).is_satisfied(0, 0));
    }

    #[test]
    fn percentage_saturation_guard_does_not_overflow() {
        // The required-count computation saturates to `usize::MAX` rather than wrapping when
        // `total * p` would exceed the usize range. Exercise that guard with a huge total.
        assert!(JoinStrategy::Percentage(1.0).is_satisfied(usize::MAX, usize::MAX));
        assert!(!JoinStrategy::Percentage(1.0).is_satisfied(0, usize::MAX));
    }

    // ----- edge cases: JoinConfig builder -----

    #[test]
    fn join_config_builder_defaults_and_setters() {
        let base = JoinConfig::new(JoinStrategy::All, "done");
        assert_eq!(base.strategy, JoinStrategy::All);
        assert_eq!(base.join_state, "done");
        assert_eq!(base.timeout, None);
        assert_eq!(base.bulkhead, None);

        let tuned = JoinConfig::new(JoinStrategy::Any, "done")
            .with_timeout(Duration::from_millis(250))
            .with_bulkhead(4);
        assert_eq!(tuned.strategy, JoinStrategy::Any);
        assert_eq!(tuned.timeout, Some(Duration::from_millis(250)));
        assert_eq!(tuned.join_state, "done");
        assert_eq!(tuned.bulkhead, Some(4));
    }
}
