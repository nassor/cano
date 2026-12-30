//! # Error Handling - Clear, Actionable Error Messages
//!
//! **Availability:** since `0.1.0` · **wasm-supported**
//!
//! This module provides comprehensive error handling for the Cano workflow engine.
//! It includes categorized error types that make it easy to understand what went wrong
//! and how to fix it.
//!
//! ## 🎯 Design Philosophy
//!
//! Cano's error handling is designed to be:
//! - **Clear**: Error messages explain what happened
//! - **Actionable**: Errors suggest how to fix the problem  
//! - **Categorized**: Different error types for different scenarios
//! - **Context-Rich**: Errors include relevant context information
//!
//! ## 🚀 Quick Start
//!
//! Use `CanoResult<T>` for functions that might fail and return different
//! `CanoError` variants to indicate specific failure types. Handle errors
//! with pattern matching to provide appropriate responses.
//!
//! ## Error Categories
//!
//! | Error Type | When It Occurs | How to Fix |
//! |------------|----------------|------------|
//! | `TaskExecution` | `Task::run` fails | Check your `run` method logic |
//! | `Blackboard` | Blackboard operations fail | Check blackboard state and keys |
//! | `Workflow` | Workflow orchestration fails | Verify task registration and routing |
//! | `Configuration` | Invalid task/workflow config | Check parameters and settings |
//! | `RetryExhausted` | All retries exhausted | Inspect `source` for the underlying cause; increase retries if transient |
//! | `Timeout` | Per-attempt timeout reached | Increase `attempt_timeout` or speed up the task |
//! | `WorkflowTimeout` | Workflow total budget exceeded (`Workflow::with_total_timeout`) | Increase the total timeout or speed up the workflow |
//! | `CircuitOpen` | Circuit breaker rejected the call while open | Wait for the breaker's `reset_timeout` or fix the upstream dependency |
//! | `CircuitHalfOpenBusy` | Breaker is probing the dependency but every trial slot is occupied | Retry shortly — a slot frees when an in-flight trial completes |
//! | `CheckpointStore` | Checkpoint persistence failed | Check the recovery store backend (disk, permissions, encoding) |
//! | `SchedulerStore` | Scheduler coordination store failed | Check the scheduler store backend (connectivity, table/bucket, encoding) |
//! | `WorkflowVersionMismatch` | Stored checkpoint version differs from `with_workflow_version` | Deploy matching workflow version or migrate stored checkpoints |
//! | `Cancelled` | Cooperative `CancellationToken` fired | Expected on cancel; inspect with `CanoError::is_cancelled()` |
//! | `RateLimited` | A `MultiRateLimiter` tier rejected `try_acquire` | Wait `retry_after` or use `acquire()` |
//! | `OrphanedCompensation` | Compensation skipped due to missing compensator or elapsed deadline | Decode `output_blob` for `task_id` to undo manually |
//! | `CompensationFailed` | A `compensate` run failed during rollback | Inspect the aggregated errors; the original failure is `errors[0]` |
//! | `WithStateContext` | A task failed during `Workflow::orchestrate` / `resume_from` | Read `state`, `attempt`, and `transitions_so_far`; inspect `source` for the underlying cause |
//! | `Generic` | General errors | Check the specific error message |
//!
//! ## Using Errors in Your Tasks
//!
//! In your custom tasks, return specific error types for different failures.
//! Use `CanoError::TaskExecution` for errors from a `Task::run` implementation,
//! and `CanoError::Blackboard` for blackboard-access failures.
//!
//! ## Blackboard Error Integration
//!
//! `CanoError` automatically converts `BlackboardError` instances via the `From` impl.
//! Blackboard operations propagate seamlessly into the broader error system:
//!
//! ```rust
//! use cano::{CanoResult, Blackboard};
//!
//! fn example_function() -> CanoResult<String> {
//!     let board = Blackboard::new();
//!     // BlackboardError is automatically converted to CanoError::Blackboard via From
//!     let value: String = board.get("key")?;
//!     Ok(value)
//! }
//! ```

/// Comprehensive error type for Cano workflows
///
/// This enum covers all the different ways things can go wrong in Cano workflows.
/// Each variant is designed to give you clear information about what happened
/// and how to fix it.
///
/// ## 🎯 Error Categories
///
/// ### TaskExecution
/// Something went wrong during a [`Task::run`](crate::task::Task::run) implementation.
///
/// **Common causes:**
/// - Failed blackboard write
/// - Business-logic validation rejected an input
/// - External API call failed
///
/// **How to fix:** Check your task's `run` method logic and blackboard writes.
///
/// ### Blackboard
/// Blackboard operations failed (get, put, remove, etc.).
///
/// **Common causes:**
/// - Type mismatches when retrieving data
/// - Blackboard issues
/// - Concurrent access problems
///
/// **How to fix:** Check blackboard keys and ensure type consistency.
///
/// ### Workflow
/// Workflow orchestration problems.
///
/// **Common causes:**
/// - Unregistered task references
/// - Invalid action routing
/// - Circular dependencies
///
/// **How to fix:** Verify task registration and action string routing.
///
/// ### Configuration
/// Invalid task or workflow configuration.
///
/// **Common causes:**
/// - Invalid concurrency settings
/// - Negative retry counts
/// - Conflicting settings
///
/// **How to fix:** Review task builder parameters and workflow setup.
///
/// ### RetryExhausted
/// All retry attempts have been exhausted.
///
/// **Common causes:**
/// - Persistent external failures
/// - Insufficient retry configuration
/// - Systemic issues
///
/// **How to fix:** Increase retry count, fix root cause, or add exponential backoff.
///
/// ## 💡 Usage Examples
///
/// Create specific error types with helpful messages. Use the appropriate
/// error variant (TaskExecution, Configuration, Blackboard, etc.) and provide
/// clear, actionable error messages that help users understand what went wrong.
///
/// ## 🔄 Converting from Other Errors
///
/// Cano errors can be created from various sources including standard library
/// errors, string slices, and owned strings. Use the appropriate constructor
/// method or the `Into` trait for convenient conversion.
///
/// # Compatibility
///
/// Marked `#[non_exhaustive]`: external `match` arms over `CanoError` must
/// include a wildcard so that future variants do not break downstream code at
/// compile time.
///
/// **Availability:** since `0.1.0` · **wasm-supported**
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CanoError {
    /// Error during task execution
    ///
    /// Use this when your task's `run` method encounters an error during
    /// execution.
    TaskExecution(String),

    /// Error in blackboard operations (get/put/remove)
    ///
    /// Use this for blackboard-related failures like missing keys, type mismatches,
    /// or other blackboard issues.
    Blackboard(String),

    /// Error in workflow orchestration (routing/registration)
    ///
    /// Use this for workflow-level problems like unregistered tasks,
    /// invalid action routing, or workflow configuration issues.
    Workflow(String),

    /// Error in task or workflow configuration (invalid settings)
    ///
    /// Use this for configuration problems like invalid parameters,
    /// conflicting settings, or constraint violations.
    Configuration(String),

    /// All retry attempts have been exhausted.
    ///
    /// This error is automatically generated when a task fails and
    /// all configured retry attempts have been used up. `source` carries
    /// the final attempt's underlying error structurally so callers can
    /// recover the bare cause via [`std::error::Error::source`].
    RetryExhausted {
        /// 1-based count of attempts made before giving up
        /// (initial attempt + retries).
        attempts: u32,
        /// The error from the last attempt.
        source: Box<CanoError>,
    },

    /// A bounded operation exceeded its deadline.
    ///
    /// Emitted by per-attempt task timeouts (see
    /// [`crate::task::TaskConfig::with_attempt_timeout`]). The retry loop treats
    /// this as a recoverable failure: each attempt that times out is retried
    /// (subject to the configured `RetryMode`), and if all attempts time out
    /// the loop wraps the final timeout error in
    /// [`CanoError::RetryExhausted`].
    Timeout(String),

    /// A workflow's total wall-clock budget was exceeded.
    ///
    /// Emitted by [`Workflow::orchestrate`](crate::workflow::Workflow::orchestrate)
    /// and [`resume_from`](crate::workflow::Workflow::resume_from) when the budget set
    /// by [`with_total_timeout`](crate::workflow::Workflow::with_total_timeout) elapses
    /// before the FSM reaches an exit state. The in-flight task is aborted at its next
    /// await point, and the compensation stack is drained (against its own bounded
    /// budget) before this error surfaces — except when compensation itself fails, in
    /// which case [`CanoError::CompensationFailed`] is returned instead.
    ///
    /// Surfaced through [`CanoError::WithStateContext`] — like every other task error
    /// from `orchestrate` / `resume_from` — so callers should unwrap one layer (or
    /// match on `source`) to pattern-match this variant. A dirty rollback yields
    /// [`CanoError::CompensationFailed`] instead, whose `errors[0]` carries the
    /// wrapped timeout.
    WorkflowTimeout {
        /// Total wall-clock elapsed when the budget tripped.
        elapsed: std::time::Duration,
        /// The budget set via `with_total_timeout`.
        limit: std::time::Duration,
    },

    /// A run was cancelled via a [`CancellationToken`](crate::CancellationToken).
    ///
    /// Emitted by [`orchestrate_with_token`](crate::workflow::Workflow::orchestrate_with_token)
    /// and [`resume_from_with_token`](crate::workflow::Workflow::resume_from_with_token) when
    /// the token is cancelled. The in-flight
    /// cancellable task is dropped at its next await point and the compensation stack is drained
    /// before this error surfaces. Like every task error from the FSM it is wrapped in
    /// [`CanoError::WithStateContext`] (clean rollback); a dirty rollback yields
    /// [`CanoError::CompensationFailed`] whose `errors[0]` carries the wrapped `Cancelled`.
    Cancelled,

    /// A call was rejected because the circuit breaker is open.
    ///
    /// Emitted by [`crate::circuit::CircuitBreaker::try_acquire`] (and surfaced through the
    /// retry loop in [`crate::task::run_with_retries`]). Unlike most failures this error
    /// short-circuits the retry loop: the breaker is signalling that the underlying
    /// dependency is unhealthy, and immediate retries would only add load.
    CircuitOpen(String),

    /// A call was rejected because the circuit breaker is `HalfOpen` and every
    /// trial slot is already occupied by in-flight calls.
    ///
    /// Emitted by [`crate::circuit::CircuitBreaker::try_acquire`] in place of
    /// [`CanoError::CircuitOpen`] when the breaker's cool-down has elapsed (so it is
    /// probing the dependency again) but `half_open_max_calls` trials are already
    /// running. Match on this variant to distinguish "breaker is still open — back
    /// off until `reset_timeout`" from "breaker is probing — a trial slot frees as
    /// soon as an in-flight call completes". Like `CircuitOpen` it short-circuits
    /// the retry loop in [`crate::task::run_with_retries`]: an immediate retry
    /// would only re-hit the same exhausted slots.
    CircuitHalfOpenBusy(String),

    /// A call was rejected because a rate-limit tier lacked capacity.
    ///
    /// Returned by [`crate::rate_limit::MultiRateLimiter::try_acquire`] when one of its tiers
    /// could not admit the request. `tier` names the blocking tier and `retry_after` is how long
    /// until that tier would admit it (a token bucket's refill time, or a fixed window's reset).
    RateLimited {
        /// The name of the tier that lacked capacity.
        tier: String,
        /// Time until the blocking tier would admit the request.
        retry_after: std::time::Duration,
    },

    /// A checkpoint store operation failed.
    ///
    /// Emitted by [`crate::checkpoint::CheckpointStore`] implementations (including the
    /// built-in stores in [`crate::store`]) when an append,
    /// load, or clear cannot complete — for example a disk error, a permission
    /// problem, or a row that fails to encode/decode.
    CheckpointStore(String),

    /// A scheduler store operation failed.
    ///
    /// Emitted by [`SchedulerStore`](crate::scheduler::SchedulerStore) implementations
    /// (including the built-in stores in [`crate::store`]) when a load, swap or remove
    /// cannot complete, and by the scheduler when a stored flow record fails to decode.
    SchedulerStore(String),

    /// A workflow failed and at least one [`compensate`](crate::saga::CompensatableTask::compensate)
    /// run also failed while rolling it back.
    ///
    /// `errors[0]` is the original failure that triggered compensation, **as wrapped
    /// by the FSM in [`WithStateContext`](CanoError::WithStateContext)** — call
    /// [`errors[0].inner()`](CanoError::inner) (or read
    /// [`std::error::Error::source`]) to inspect the underlying variant.
    /// `errors[1..]` are the compensation errors, in the order they occurred (LIFO
    /// over the compensation stack). A clean rollback — every `compensate` succeeded
    /// — does *not* produce this variant: the original error is returned unchanged
    /// instead.
    CompensationFailed {
        /// The original failure (wrapped via `WithStateContext`) followed by every
        /// compensation error.
        errors: Vec<CanoError>,
    },

    /// General-purpose error for other scenarios
    ///
    /// Use this for errors that don't fit the other categories.
    /// Try to be specific in the error message.
    Generic(String),

    /// No resource of the requested type (or under the requested name) is in the
    /// Resources map
    ResourceNotFound(String),

    /// A named resource exists but holds a different type than the one requested
    ResourceTypeMismatch(String),

    /// A resource type (or name) was inserted twice into the same Resources map
    ResourceDuplicateKey(String),

    /// A persisted checkpoint row's workflow version does not match the
    /// version configured on this workflow.
    ///
    /// Emitted when resuming a checkpointed run whose stored schema version
    /// differs from what the current workflow expects. The run cannot safely
    /// continue because the on-disk state was produced by an incompatible
    /// workflow definition.
    WorkflowVersionMismatch {
        /// The version recorded on the persisted checkpoint row.
        stored: u32,
        /// The version configured on this workflow.
        expected: u32,
    },

    /// A persisted compensation entry could not be rolled back because no
    /// compensator is registered for its `task_id`.
    ///
    /// Emitted by the compensation drain when a rehydrated `CompensationEntry`
    /// names a task that has been removed/renamed in the current workflow
    /// definition (typically a refactor without a [`with_workflow_version`](crate::workflow::Workflow::with_workflow_version)
    /// bump). Carries the `output_blob` the failed task persisted so an
    /// operator can decode and manually undo the side effect — without this
    /// variant the blob would be lost to a string-only error.
    ///
    /// Always appears inside [`CompensationFailed`](CanoError::CompensationFailed).
    OrphanedCompensation {
        /// The unknown task identifier (as recorded in the checkpoint log).
        task_id: std::sync::Arc<str>,
        /// The serialized output the task persisted; the operator can decode
        /// this with the original task's `Output` type to recover the data
        /// needed for a manual rollback.
        output_blob: Vec<u8>,
    },

    /// A workflow exceeded its configured transition limit
    /// ([`Workflow::with_max_transitions`](crate::workflow::Workflow::with_max_transitions)).
    MaxTransitionsExceeded {
        /// Number of non-exit state dispatches already performed in this run.
        count: usize,
        /// Configured maximum from `with_max_transitions`.
        limit: usize,
    },

    /// A checkpoint write failed because `(workflow_id, sequence)` already exists
    /// (fenced loss against a concurrent writer or duplicate append).
    CheckpointConflict {
        /// The workflow run whose sequence frontier conflicted.
        workflow_id: String,
        /// The conflicting sequence number.
        sequence: u64,
    },

    /// A non-retryable failure wrapped to short-circuit task and batch retry loops.
    ///
    /// Constructed via [`CanoError::permanent`], which avoids double-wrapping an
    /// existing `Permanent` error. Retry loops return this error immediately on
    /// the first attempt without sleeping or wrapping in [`CanoError::RetryExhausted`].
    Permanent(Box<CanoError>),

    /// A task failure annotated with the FSM state, attempt number, and
    /// transition path that produced it.
    ///
    /// Wraps the original error (`source`) so callers can recover the bare
    /// cause via `Error::source` while still surfacing where in the workflow
    /// it occurred. Constructed via [`CanoError::with_state_context`], which
    /// refuses to double-wrap an existing `WithStateContext` or a
    /// `CompensationFailed`.
    ///
    /// ```
    /// use cano::CanoError;
    ///
    /// let inner = CanoError::task_execution("connection refused");
    /// let err = CanoError::with_state_context(
    ///     "Process",
    ///     2,
    ///     vec!["Start".to_string(), "Fetch".to_string(), "Process".to_string()],
    ///     inner,
    /// );
    ///
    /// // Inspect the failure structurally.
    /// match err {
    ///     CanoError::WithStateContext { state, attempt, transitions_so_far, source } => {
    ///         assert_eq!(state, "Process");
    ///         assert_eq!(attempt, 2);
    ///         assert_eq!(transitions_so_far.last().map(String::as_str), Some("Process"));
    ///         assert!(matches!(*source, CanoError::TaskExecution(_)));
    ///     }
    ///     _ => unreachable!(),
    /// }
    /// ```
    WithStateContext {
        /// The FSM state whose task failed.
        state: String,
        /// The 1-based attempt number that produced this failure.
        attempt: u32,
        /// The most recent 64 states visited, in order, ending with `state`.
        transitions_so_far: Vec<String>,
        /// The underlying error that triggered this failure.
        source: Box<CanoError>,
    },
}

impl CanoError {
    /// Create a new task execution error
    pub fn task_execution<S: Into<String>>(msg: S) -> Self {
        CanoError::TaskExecution(msg.into())
    }

    /// Create a new blackboard error
    pub fn blackboard<S: Into<String>>(msg: S) -> Self {
        CanoError::Blackboard(msg.into())
    }

    /// Create a new workflow error
    pub fn workflow<S: Into<String>>(msg: S) -> Self {
        CanoError::Workflow(msg.into())
    }

    /// Create a new configuration error
    pub fn configuration<S: Into<String>>(msg: S) -> Self {
        CanoError::Configuration(msg.into())
    }

    /// Create a new retry-exhausted error from the attempt count and the
    /// final attempt's underlying error.
    pub fn retry_exhausted(attempts: u32, source: CanoError) -> Self {
        CanoError::RetryExhausted {
            attempts,
            source: Box::new(source),
        }
    }

    /// Create a new timeout error
    pub fn timeout<S: Into<String>>(msg: S) -> Self {
        CanoError::Timeout(msg.into())
    }

    /// Create a new workflow-total-timeout error from the elapsed and limit durations.
    pub fn workflow_timeout(elapsed: std::time::Duration, limit: std::time::Duration) -> Self {
        CanoError::WorkflowTimeout { elapsed, limit }
    }

    /// Create a new cancellation error.
    pub fn cancelled() -> Self {
        CanoError::Cancelled
    }

    /// Create a new circuit-open error
    pub fn circuit_open<S: Into<String>>(msg: S) -> Self {
        CanoError::CircuitOpen(msg.into())
    }

    /// Create a new circuit half-open-busy error — the breaker is `HalfOpen` but
    /// every trial slot is occupied by in-flight calls.
    pub fn circuit_half_open_busy<S: Into<String>>(msg: S) -> Self {
        CanoError::CircuitHalfOpenBusy(msg.into())
    }

    /// Create a new rate-limited error from the blocking tier and its retry delay.
    pub fn rate_limited<S: Into<String>>(tier: S, retry_after: std::time::Duration) -> Self {
        CanoError::RateLimited {
            tier: tier.into(),
            retry_after,
        }
    }

    /// Create a new checkpoint-store error
    pub fn checkpoint_store<S: Into<String>>(msg: S) -> Self {
        CanoError::CheckpointStore(msg.into())
    }

    /// Create a new scheduler-store error
    pub fn scheduler_store<S: Into<String>>(msg: S) -> Self {
        CanoError::SchedulerStore(msg.into())
    }

    /// Create a new compensation-failed error from the original failure plus the
    /// compensation errors (the convention is `errors[0]` = original failure).
    ///
    /// Any nested `CompensationFailed` values in `errors` are flattened — when
    /// the inline-compensate path in [`crate::saga`] returns a
    /// `CompensationFailed` and the outer drain then aggregates more errors,
    /// the result would otherwise be a doubly-nested `CompensationFailed`
    /// whose `errors[0]` is itself a `CompensationFailed`. Flattening keeps
    /// `errors[0]` semantically the original failure (possibly wrapped in
    /// `WithStateContext`) and `errors[1..]` the per-compensation errors.
    pub fn compensation_failed(errors: Vec<CanoError>) -> Self {
        let mut flat = Vec::with_capacity(errors.len());
        for e in errors {
            match e {
                CanoError::CompensationFailed { errors: inner } => flat.extend(inner),
                other => flat.push(other),
            }
        }
        CanoError::CompensationFailed { errors: flat }
    }

    /// Create a new generic error
    pub fn generic<S: Into<String>>(msg: S) -> Self {
        CanoError::Generic(msg.into())
    }

    /// Create a new resource not found error
    pub fn resource_not_found<S: Into<String>>(msg: S) -> Self {
        CanoError::ResourceNotFound(msg.into())
    }

    /// Create a new resource type mismatch error
    pub fn resource_type_mismatch<S: Into<String>>(msg: S) -> Self {
        CanoError::ResourceTypeMismatch(msg.into())
    }

    /// Create a new resource duplicate key error
    pub fn resource_duplicate_key<S: Into<String>>(msg: S) -> Self {
        CanoError::ResourceDuplicateKey(msg.into())
    }

    /// Create a new workflow-version-mismatch error from the stored and
    /// expected version numbers.
    pub fn workflow_version_mismatch(stored: u32, expected: u32) -> Self {
        CanoError::WorkflowVersionMismatch { stored, expected }
    }

    /// Create a new orphaned-compensation error.
    pub fn orphaned_compensation(
        task_id: impl Into<std::sync::Arc<str>>,
        output_blob: Vec<u8>,
    ) -> Self {
        CanoError::OrphanedCompensation {
            task_id: task_id.into(),
            output_blob,
        }
    }

    /// Create a new max-transitions-exceeded error.
    pub fn max_transitions_exceeded(count: usize, limit: usize) -> Self {
        CanoError::MaxTransitionsExceeded { count, limit }
    }

    /// Create a structured checkpoint conflict error for duplicate `(workflow_id, sequence)`.
    pub fn checkpoint_conflict(workflow_id: impl Into<String>, sequence: u64) -> Self {
        CanoError::CheckpointConflict {
            workflow_id: workflow_id.into(),
            sequence,
        }
    }

    /// Whether this error indicates a duplicate `(workflow_id, sequence)` conflict
    /// (fenced loss against another writer). Peels `WithStateContext` / `Permanent`
    /// and includes a string fallback for custom third-party `CheckpointStore` impls.
    pub fn is_checkpoint_conflict(&self) -> bool {
        let mut cur = self;
        loop {
            match cur {
                CanoError::WithStateContext { source, .. } | CanoError::Permanent(source) => {
                    cur = source.as_ref();
                }
                CanoError::CheckpointConflict { .. } => return true,
                CanoError::CheckpointStore(msg) => {
                    let lower = msg.to_ascii_lowercase();
                    return lower.contains("checkpoint conflict") || lower.contains("duplicate");
                }
                _ => return false,
            }
        }
    }

    /// Wrap `source` as a permanent, non-retryable error.
    ///
    /// If `source` is already [`CanoError::Permanent`], it is returned unchanged
    /// so permanent errors never double-wrap.
    pub fn permanent(source: CanoError) -> Self {
        match source {
            CanoError::Permanent(_) => source,
            other => CanoError::Permanent(Box::new(other)),
        }
    }

    /// Whether this error is marked permanent ([`CanoError::Permanent`], possibly
    /// wrapped in [`CanoError::WithStateContext`]).
    pub fn is_permanent(&self) -> bool {
        matches!(self.inner(), CanoError::Permanent(_))
    }

    /// Return the suggested retry delay when this error is
    /// [`CanoError::RateLimited`] (possibly wrapped in
    /// [`CanoError::WithStateContext`]).
    pub fn retry_after(&self) -> Option<std::time::Duration> {
        match self.inner() {
            CanoError::RateLimited { retry_after, .. } => Some(*retry_after),
            _ => None,
        }
    }

    /// Annotate a task failure with the FSM state, attempt number, and
    /// transition path that produced it.
    ///
    /// Short-circuits and special-cases:
    ///
    /// - `WithStateContext` is returned unchanged. A task that itself runs a
    ///   nested workflow surfaces the *inner* state/path, not the outer; if
    ///   you need both layers, inspect the inner failure via
    ///   [`source`](std::error::Error::source) before re-raising.
    /// - `CompensationFailed`: the outer aggregate is not re-wrapped (that
    ///   would bury the per-rollback errors one layer deeper). Instead the
    ///   *original failure* — `errors[0]`, the cause that triggered
    ///   rollback — is wrapped, preserving the documented invariant that
    ///   `errors[0]` is the FSM-annotated original failure. This keeps the
    ///   inline-compensate path's `CompensationFailed` consistent with the
    ///   drain's output: any user code matching `errors[0]` as
    ///   `WithStateContext` continues to work whether rollback ran inline or
    ///   via the drain.
    pub fn with_state_context(
        state: impl Into<String>,
        attempt: u32,
        transitions_so_far: Vec<String>,
        source: CanoError,
    ) -> Self {
        match source {
            CanoError::WithStateContext { .. } => source,
            CanoError::CompensationFailed { mut errors } => {
                if let Some(first) = errors.first_mut() {
                    let owned = std::mem::replace(first, CanoError::Generic(String::new()));
                    *first = Self::with_state_context(state, attempt, transitions_so_far, owned);
                }
                CanoError::CompensationFailed { errors }
            }
            other => CanoError::WithStateContext {
                state: state.into(),
                attempt,
                transitions_so_far,
                source: Box::new(other),
            },
        }
    }

    /// Get the error message as a string slice
    pub fn message(&self) -> &str {
        match self {
            CanoError::TaskExecution(msg) => msg,
            CanoError::Blackboard(msg) => msg,
            CanoError::Workflow(msg) => msg,
            CanoError::Configuration(msg) => msg,
            CanoError::RetryExhausted { source, .. } => source.message(),
            CanoError::Timeout(msg) => msg,
            CanoError::WorkflowTimeout { .. } => "workflow total timeout exceeded",
            CanoError::Cancelled => "workflow cancelled",
            CanoError::CircuitOpen(msg) => msg,
            CanoError::CircuitHalfOpenBusy(msg) => msg,
            CanoError::RateLimited { .. } => "rate limited",
            CanoError::CheckpointStore(msg) => msg,
            CanoError::CheckpointConflict { .. } => "checkpoint sequence conflict",
            CanoError::SchedulerStore(msg) => msg,
            CanoError::CompensationFailed { errors } => errors
                .first()
                .map_or("compensation failed", CanoError::message),
            CanoError::Generic(msg) => msg,
            CanoError::ResourceNotFound(msg) => msg,
            CanoError::ResourceTypeMismatch(msg) => msg,
            CanoError::ResourceDuplicateKey(msg) => msg,
            CanoError::WorkflowVersionMismatch { .. } => {
                "workflow version mismatch (stored vs expected)"
            }
            CanoError::OrphanedCompensation { .. } => {
                "compensation entry has no registered compensator"
            }
            CanoError::MaxTransitionsExceeded { .. } => "workflow max transitions exceeded",
            CanoError::Permanent(source) => source.message(),
            CanoError::WithStateContext { source, .. } => source.message(),
        }
    }

    /// Get the error category as a string.
    ///
    /// Unwraps `WithStateContext` (the FSM's uniform state-annotation wrapper)
    /// so external code that branches on `category` — alerts, metrics, log
    /// filters — keeps matching the underlying kind. Use [`outer_category`](Self::outer_category)
    /// to read the wrapper itself.
    pub fn category(&self) -> &'static str {
        match self {
            CanoError::WithStateContext { source, .. } => source.category(),
            CanoError::Permanent(source) => source.category(),
            other => other.outer_category(),
        }
    }

    /// Unwrap one layer of [`CanoError::WithStateContext`] to inspect the
    /// underlying failure, or return `self` if it's not wrapped.
    ///
    /// `orchestrate` and `resume_from` wrap every task error in
    /// `WithStateContext` so external code can read `state` / `attempt` /
    /// `transitions_so_far`. When you just want to pattern-match the
    /// underlying variant, call `.inner()` first:
    ///
    /// ```
    /// # use cano::CanoError;
    /// let wrapped = CanoError::with_state_context(
    ///     "Charge",
    ///     1,
    ///     vec!["Start".into(), "Charge".into()],
    ///     CanoError::circuit_open("upstream"),
    /// );
    /// assert!(matches!(wrapped.inner(), CanoError::CircuitOpen(_)));
    /// // Non-wrapped errors pass through unchanged.
    /// let bare = CanoError::task_execution("boom");
    /// assert!(matches!(bare.inner(), CanoError::TaskExecution(_)));
    /// ```
    ///
    /// Unwraps exactly one layer. The [`with_state_context`](Self::with_state_context)
    /// constructor refuses to double-wrap, so a chain of `WithStateContext`
    /// can never occur — one unwrap is enough.
    pub fn inner(&self) -> &CanoError {
        match self {
            CanoError::WithStateContext { source, .. } => source.as_ref(),
            other => other,
        }
    }

    /// Whether this error is a cooperative cancellation ([`CanoError::Cancelled`],
    /// possibly wrapped in [`CanoError::WithStateContext`]).
    ///
    /// A cancelled run whose rollback failed is a
    /// [`CompensationFailed`](CanoError::CompensationFailed), not a cancellation.
    pub fn is_cancelled(&self) -> bool {
        matches!(self.inner(), CanoError::Cancelled)
    }

    /// Get the *outer* error category — the variant of `self` without
    /// unwrapping `WithStateContext`. Use when you need to distinguish a raw
    /// failure from one annotated with state context (the FSM wraps every
    /// `orchestrate` / `resume_from` failure in `WithStateContext`).
    pub fn outer_category(&self) -> &'static str {
        match self {
            CanoError::TaskExecution(_) => "task_execution",
            CanoError::Blackboard(_) => "blackboard",
            CanoError::Workflow(_) => "workflow",
            CanoError::Configuration(_) => "configuration",
            CanoError::RetryExhausted { .. } => "retry_exhausted",
            CanoError::Timeout(_) => "timeout",
            CanoError::WorkflowTimeout { .. } => "workflow_timeout",
            CanoError::Cancelled => "cancelled",
            CanoError::CircuitOpen(_) => "circuit_open",
            CanoError::CircuitHalfOpenBusy(_) => "circuit_half_open_busy",
            CanoError::RateLimited { .. } => "rate_limited",
            CanoError::CheckpointStore(_) | CanoError::CheckpointConflict { .. } => {
                "checkpoint_store"
            }
            CanoError::SchedulerStore(_) => "scheduler_store",
            CanoError::CompensationFailed { .. } => "compensation_failed",
            CanoError::Generic(_) => "generic",
            CanoError::ResourceNotFound(_) => "resource_not_found",
            CanoError::ResourceTypeMismatch(_) => "resource_type_mismatch",
            CanoError::ResourceDuplicateKey(_) => "resource_duplicate_key",
            CanoError::WorkflowVersionMismatch { .. } => "workflow_version_mismatch",
            CanoError::OrphanedCompensation { .. } => "orphaned_compensation",
            CanoError::MaxTransitionsExceeded { .. } => "max_transitions_exceeded",
            CanoError::Permanent(_) => "permanent",
            CanoError::WithStateContext { .. } => "with_state_context",
        }
    }
}

impl std::fmt::Display for CanoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CanoError::TaskExecution(msg) => write!(f, "Task execution error: {msg}"),
            CanoError::Blackboard(msg) => write!(f, "Blackboard error: {msg}"),
            CanoError::Workflow(msg) => write!(f, "Workflow error: {msg}"),
            CanoError::Configuration(msg) => write!(f, "Configuration error: {msg}"),
            CanoError::RetryExhausted { attempts, source } => {
                write!(f, "Retry exhausted after {attempts} attempt(s): {source}")
            }
            CanoError::Timeout(msg) => write!(f, "Timeout error: {msg}"),
            CanoError::WorkflowTimeout { elapsed, limit } => write!(
                f,
                "Workflow total timeout exceeded: elapsed={elapsed:?} limit={limit:?}"
            ),
            CanoError::Cancelled => write!(f, "Workflow cancelled"),
            CanoError::CircuitOpen(msg) => write!(f, "Circuit open: {msg}"),
            CanoError::CircuitHalfOpenBusy(msg) => write!(f, "Circuit half-open busy: {msg}"),
            CanoError::RateLimited { tier, retry_after } => {
                write!(
                    f,
                    "Rate limited by tier `{tier}`: retry after {retry_after:?}"
                )
            }
            CanoError::CheckpointStore(msg) => write!(f, "Checkpoint store error: {msg}"),
            CanoError::CheckpointConflict {
                workflow_id,
                sequence,
            } => write!(
                f,
                "Checkpoint conflict: workflow_id={workflow_id:?} already has sequence {sequence}"
            ),
            CanoError::SchedulerStore(msg) => write!(f, "Scheduler store error: {msg}"),
            CanoError::CompensationFailed { errors } => {
                write!(f, "Compensation failed ({} error(s))", errors.len())?;
                for (i, e) in errors.iter().enumerate() {
                    if i == 0 {
                        write!(f, "; original: {e}")?;
                    } else {
                        write!(f, "; compensation #{i}: {e}")?;
                    }
                }
                Ok(())
            }
            CanoError::Generic(msg) => write!(f, "Error: {msg}"),
            CanoError::ResourceNotFound(msg) => write!(f, "Resource not found: {msg}"),
            CanoError::ResourceTypeMismatch(msg) => write!(f, "Resource type mismatch: {msg}"),
            CanoError::ResourceDuplicateKey(msg) => write!(f, "Resource duplicate key: {msg}"),
            CanoError::WorkflowVersionMismatch { stored, expected } => write!(
                f,
                "Workflow version mismatch: stored={stored}, expected={expected}"
            ),
            CanoError::OrphanedCompensation {
                task_id,
                output_blob,
            } => write!(
                f,
                "No compensator registered for task {task_id:?} — output_blob ({} bytes) was kept for manual recovery",
                output_blob.len()
            ),
            CanoError::MaxTransitionsExceeded { count, limit } => write!(
                f,
                "Workflow exceeded max_transitions limit: count={count}, limit={limit}"
            ),
            CanoError::Permanent(source) => write!(f, "Permanent error: {source}"),
            CanoError::WithStateContext {
                state,
                attempt,
                transitions_so_far,
                source,
            } => {
                write!(f, "state={state} attempt={attempt} path=[")?;
                for (i, s) in transitions_so_far.iter().enumerate() {
                    if i == 0 {
                        write!(f, "{s}")?;
                    } else {
                        write!(f, ", {s}")?;
                    }
                }
                write!(f, "] caused by: {source}")
            }
        }
    }
}

impl std::error::Error for CanoError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            CanoError::WithStateContext { source, .. }
            | CanoError::RetryExhausted { source, .. }
            | CanoError::Permanent(source) => {
                Some(source.as_ref() as &(dyn std::error::Error + 'static))
            }
            _ => None,
        }
    }
}

// Conversion traits for ergonomic error handling

impl From<Box<dyn std::error::Error + Send + Sync>> for CanoError {
    fn from(err: Box<dyn std::error::Error + Send + Sync>) -> Self {
        CanoError::Generic(err.to_string())
    }
}

impl From<&str> for CanoError {
    fn from(err: &str) -> Self {
        CanoError::Generic(err.to_string())
    }
}

impl From<String> for CanoError {
    fn from(err: String) -> Self {
        CanoError::Generic(err)
    }
}

impl From<std::io::Error> for CanoError {
    fn from(err: std::io::Error) -> Self {
        CanoError::Generic(format!("IO error: {err}"))
    }
}

impl From<crate::blackboard::error::BlackboardError> for CanoError {
    fn from(err: crate::blackboard::error::BlackboardError) -> Self {
        CanoError::blackboard(err.to_string())
    }
}

/// Convenient Result type alias for Cano operations
///
/// This type alias wraps the standard `Result<TState, E>` with [`CanoError`] as the error type.
/// It's the recommended return type for all Cano-related functions that can fail.
///
/// ## 🎯 Why Use CanoResult?
///
/// Instead of writing `Result<String, CanoError>` everywhere, you can use `CanoResult<String>`.
/// This makes your function signatures cleaner and more consistent.
///
/// ## 📖 Examples
///
/// Use `CanoResult<TState>` for functions that process data and might fail.
/// Return appropriate `CanoError` variants to indicate specific failure types.
/// Use pattern matching to handle results, or use the `?` operator to
/// propagate errors automatically in functions that return `CanoResult`.
///
/// ## 🔧 Common Patterns
///
/// ### Converting Other Errors
///
/// Convert from standard library errors using `map_err` and provide
/// descriptive error messages that help with debugging.
///
/// ### Chaining Operations
///
/// Use the `?` operator to chain operations and short-circuit on the first error.
/// This allows you to write clean, readable error-handling code that stops
/// execution as soon as any step fails.
pub type CanoResult<TState> = Result<TState, CanoError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_error_creation() {
        let error = CanoError::task_execution("Test error");
        assert_eq!(error.message(), "Test error");
        assert_eq!(error.category(), "task_execution");
    }

    #[test]
    fn test_error_display() {
        let error = CanoError::TaskExecution("Test error".to_string());
        assert_eq!(format!("{error}"), "Task execution error: Test error");
    }

    #[test]
    fn test_error_conversions() {
        let error1: CanoError = "Test error".into();
        let error2: CanoError = "Test error".to_string().into();

        match (&error1, &error2) {
            (CanoError::Generic(msg1), CanoError::Generic(msg2)) => {
                assert_eq!(msg1, msg2);
            }
            _ => panic!("Expected Generic errors"),
        }
    }

    #[test]
    fn test_error_categories() {
        assert_eq!(
            CanoError::TaskExecution("".to_string()).category(),
            "task_execution"
        );
        assert_eq!(
            CanoError::blackboard("".to_string()).category(),
            "blackboard"
        );
        assert_eq!(CanoError::Workflow("".to_string()).category(), "workflow");
    }

    #[test]
    fn test_blackboard_error_conversion() {
        use crate::blackboard::error::BlackboardError;

        // Test conversion from BlackboardError to CanoError
        let blackboard_error = BlackboardError::key_not_found("test_key");
        let cano_error: CanoError = blackboard_error.into();

        // Should be converted to blackboard variant
        match cano_error {
            CanoError::Blackboard(msg) => {
                assert!(msg.contains("test_key"));
                assert!(msg.contains("not found"));
            }
            _ => panic!("Expected blackboard error variant"),
        }

        // Test that the category is correct
        let blackboard_error = BlackboardError::type_mismatch("type error");
        let cano_error: CanoError = blackboard_error.into();
        assert_eq!(cano_error.category(), "blackboard");

        // Test conversion via From trait
        let blackboard_error = BlackboardError::append_type_mismatch("lock failed");
        let cano_error: CanoError = blackboard_error.into();
        assert_eq!(cano_error.category(), "blackboard");
        assert!(cano_error.message().contains("lock failed"));
    }

    #[test]
    fn test_io_error_maps_to_generic() {
        let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "file missing");
        let cano_err: CanoError = io_err.into();
        assert_eq!(cano_err.category(), "generic");
        assert!(cano_err.message().contains("IO error"));
        assert!(cano_err.message().contains("file missing"));
    }

    #[test]
    fn test_partial_eq_same_variant_same_message() {
        let a = CanoError::TaskExecution("oops".to_string());
        let b = CanoError::TaskExecution("oops".to_string());
        assert_eq!(a, b);
    }

    #[test]
    fn test_partial_eq_same_variant_different_message() {
        let a = CanoError::TaskExecution("a".to_string());
        let b = CanoError::TaskExecution("b".to_string());
        assert_ne!(a, b);
    }

    #[test]
    fn test_partial_eq_different_variants() {
        let a = CanoError::TaskExecution("msg".to_string());
        let b = CanoError::Workflow("msg".to_string());
        assert_ne!(a, b);
    }

    #[test]
    fn test_resource_not_found_constructor_and_category() {
        let err = CanoError::resource_not_found("missing key");
        assert_eq!(err.message(), "missing key");
        assert_eq!(err.category(), "resource_not_found");
        assert_eq!(format!("{err}"), "Resource not found: missing key");
    }

    #[test]
    fn test_resource_type_mismatch_constructor_and_category() {
        let err = CanoError::resource_type_mismatch("wrong type");
        assert_eq!(err.message(), "wrong type");
        assert_eq!(err.category(), "resource_type_mismatch");
        assert_eq!(format!("{err}"), "Resource type mismatch: wrong type");
    }

    #[test]
    fn test_resource_variants_partial_eq() {
        let a = CanoError::ResourceNotFound("k".to_string());
        let b = CanoError::ResourceNotFound("k".to_string());
        assert_eq!(a, b);

        let c = CanoError::ResourceNotFound("k".to_string());
        let d = CanoError::ResourceTypeMismatch("k".to_string());
        assert_ne!(c, d);

        let e = CanoError::ResourceTypeMismatch("t".to_string());
        let f = CanoError::ResourceTypeMismatch("t".to_string());
        assert_eq!(e, f);
    }

    #[test]
    fn test_timeout_constructor_and_category() {
        let err = CanoError::timeout("attempt deadline reached");
        assert_eq!(err.message(), "attempt deadline reached");
        assert_eq!(err.category(), "timeout");
        assert_eq!(format!("{err}"), "Timeout error: attempt deadline reached");
    }

    #[test]
    fn test_timeout_partial_eq() {
        let a = CanoError::timeout("d");
        let b = CanoError::timeout("d");
        assert_eq!(a, b);

        let c = CanoError::timeout("x");
        let d = CanoError::timeout("y");
        assert_ne!(c, d);

        // Distinct from same-message variants
        let timeout = CanoError::timeout("k");
        let workflow = CanoError::workflow("k");
        assert_ne!(timeout, workflow);
    }

    #[test]
    fn test_cancelled_constructor_category_display_and_eq() {
        let err = CanoError::cancelled();
        assert_eq!(err.message(), "workflow cancelled");
        assert_eq!(err.category(), "cancelled");
        assert_eq!(err.outer_category(), "cancelled");
        assert_eq!(format!("{err}"), "Workflow cancelled");
        assert_eq!(CanoError::cancelled(), CanoError::Cancelled);
        assert_ne!(CanoError::cancelled(), CanoError::timeout("x"));
    }

    #[test]
    fn test_cancelled_wrapped_in_state_context() {
        // How a cancel actually surfaces from orchestrate: wrapped with FSM context.
        let wrapped = CanoError::with_state_context(
            "Ship",
            0,
            vec!["Reserve".into(), "Ship".into()],
            CanoError::cancelled(),
        );
        // `category()` unwraps `WithStateContext` so alerting still buckets on the cause.
        assert_eq!(wrapped.category(), "cancelled");
        assert_eq!(wrapped.outer_category(), "with_state_context");
        assert!(matches!(wrapped.inner(), CanoError::Cancelled));
        // A dirty rollback nests it under CompensationFailed with errors[0] = the wrapped cancel.
        let dirty = CanoError::compensation_failed(vec![
            wrapped,
            CanoError::task_execution("compensator boom"),
        ]);
        assert_eq!(dirty.category(), "compensation_failed");
        if let CanoError::CompensationFailed { errors } = &dirty {
            assert_eq!(errors[0].category(), "cancelled");
        } else {
            panic!("expected CompensationFailed");
        }
    }

    #[test]
    fn test_circuit_open_constructor_and_category() {
        let err = CanoError::circuit_open("breaker tripped");
        assert_eq!(err.message(), "breaker tripped");
        assert_eq!(err.category(), "circuit_open");
        assert_eq!(format!("{err}"), "Circuit open: breaker tripped");
    }

    #[test]
    fn test_circuit_open_partial_eq() {
        let a = CanoError::circuit_open("x");
        let b = CanoError::circuit_open("x");
        assert_eq!(a, b);

        let c = CanoError::circuit_open("x");
        let d = CanoError::circuit_open("y");
        assert_ne!(c, d);

        // Different variant with same message must not compare equal.
        let timeout = CanoError::timeout("x");
        let circuit = CanoError::circuit_open("x");
        assert_ne!(timeout, circuit);
    }

    #[test]
    fn test_checkpoint_store_constructor_and_category() {
        let err = CanoError::checkpoint_store("disk full");
        assert_eq!(err.message(), "disk full");
        assert_eq!(err.category(), "checkpoint_store");
        assert_eq!(format!("{err}"), "Checkpoint store error: disk full");
    }

    #[test]
    fn test_checkpoint_store_partial_eq() {
        let a = CanoError::checkpoint_store("x");
        let b = CanoError::checkpoint_store("x");
        assert_eq!(a, b);

        let c = CanoError::checkpoint_store("x");
        let d = CanoError::checkpoint_store("y");
        assert_ne!(c, d);

        // Different variant with the same message must not compare equal.
        let circuit = CanoError::circuit_open("x");
        let checkpoint = CanoError::checkpoint_store("x");
        assert_ne!(circuit, checkpoint);
    }

    #[test]
    fn test_compensation_failed_constructor_category_and_message() {
        let err = CanoError::compensation_failed(vec![
            CanoError::task_execution("charge declined"),
            CanoError::generic("refund timed out"),
        ]);
        assert_eq!(err.category(), "compensation_failed");
        // message() surfaces the original failure (errors[0]).
        assert_eq!(err.message(), "charge declined");
        let shown = format!("{err}");
        assert!(shown.contains("Compensation failed (2 error(s))"));
        assert!(shown.contains("original: Task execution error: charge declined"));
        assert!(shown.contains("compensation #1: Error: refund timed out"));

        // Empty-vec edge case: message() falls back to a static string.
        assert_eq!(
            CanoError::compensation_failed(vec![]).message(),
            "compensation failed"
        );
    }

    #[test]
    fn test_compensation_failed_partial_eq() {
        let a = CanoError::compensation_failed(vec![CanoError::generic("x")]);
        let b = CanoError::compensation_failed(vec![CanoError::generic("x")]);
        assert_eq!(a, b);

        let c = CanoError::compensation_failed(vec![CanoError::generic("x")]);
        let d =
            CanoError::compensation_failed(vec![CanoError::generic("x"), CanoError::generic("y")]);
        assert_ne!(c, d);

        // Distinct from a same-message string variant.
        assert_ne!(
            CanoError::compensation_failed(vec![CanoError::generic("x")]),
            CanoError::generic("x")
        );
    }

    #[test]
    fn test_resource_not_found_distinct_from_resource_type_mismatch() {
        let not_found = CanoError::resource_not_found("key");
        let mismatch = CanoError::resource_type_mismatch("key");
        // Same message, different variants — must not be equal
        assert_ne!(not_found, mismatch);
    }

    #[test]
    fn test_workflow_version_mismatch_constructor_category_and_display() {
        let err = CanoError::workflow_version_mismatch(1, 2);
        assert_eq!(err.category(), "workflow_version_mismatch");
        assert!(err.message().contains("stored"));
        let shown = format!("{err}");
        assert!(shown.contains("Workflow version mismatch"));
        assert!(shown.contains("stored=1"));
        assert!(shown.contains("expected=2"));
    }

    #[test]
    fn test_workflow_version_mismatch_partial_eq() {
        let a = CanoError::workflow_version_mismatch(0, 1);
        let b = CanoError::workflow_version_mismatch(0, 1);
        assert_eq!(a, b);
        let c = CanoError::workflow_version_mismatch(1, 2);
        assert_ne!(a, c);
    }

    #[test]
    fn test_with_state_context_constructor_category_and_message() {
        let inner = CanoError::task_execution("connection refused");
        let err = CanoError::with_state_context(
            "Process",
            2,
            vec![
                "Start".to_string(),
                "Fetch".to_string(),
                "Process".to_string(),
            ],
            inner.clone(),
        );
        // `category` unwraps the wrapper so external monitoring keeps matching
        // the underlying kind; `outer_category` reads the wrapper itself.
        assert_eq!(err.category(), "task_execution");
        assert_eq!(err.outer_category(), "with_state_context");
        assert_eq!(err.message(), "connection refused");
        let shown = format!("{err}");
        assert!(shown.contains("state=Process"));
        assert!(shown.contains("attempt=2"));
        assert!(shown.contains("path=[Start, Fetch, Process]"));
    }

    #[test]
    fn test_with_state_context_wraps_errors_zero_through_compensation_failed() {
        // F6: `with_state_context` does NOT re-wrap the outer CompensationFailed
        // aggregate (that would bury the per-rollback errors one layer deeper)
        // but DOES wrap `errors[0]` so the documented invariant — "errors[0]
        // is the original failure as wrapped by the FSM in WithStateContext" —
        // holds even when CompensationFailed arrives via the saga adapter's
        // inline-compensate path (which builds it with a bare original_err).
        let cf = CanoError::compensation_failed(vec![
            CanoError::generic("x"),
            CanoError::task_execution("comp failed"),
        ]);
        let wrapped = CanoError::with_state_context("S", 1, vec!["S".into()], cf);
        match wrapped {
            CanoError::CompensationFailed { errors } => {
                assert_eq!(errors.len(), 2);
                // errors[0] is now the wrapped original failure.
                match &errors[0] {
                    CanoError::WithStateContext {
                        state,
                        attempt,
                        transitions_so_far,
                        source,
                    } => {
                        assert_eq!(state, "S");
                        assert_eq!(*attempt, 1);
                        assert_eq!(transitions_so_far, &vec!["S".to_string()]);
                        assert!(matches!(**source, CanoError::Generic(_)));
                    }
                    other => panic!("errors[0] must be WithStateContext, got {other:?}"),
                }
                // errors[1] is untouched — the per-rollback error stays as-is.
                assert!(errors[1].message().contains("comp failed"));
            }
            other => panic!("expected CompensationFailed envelope, got {other:?}"),
        }
    }

    #[test]
    fn test_with_state_context_handles_empty_compensation_failed_envelope() {
        // Edge case: an empty CompensationFailed envelope (no original failure
        // to wrap). The wrap is a no-op rather than panicking.
        let cf = CanoError::CompensationFailed { errors: vec![] };
        let wrapped = CanoError::with_state_context("S", 1, vec!["S".into()], cf.clone());
        assert_eq!(wrapped, cf);
    }

    #[test]
    fn test_with_state_context_source_chain() {
        use std::error::Error;
        let inner = CanoError::task_execution("boom");
        let err = CanoError::with_state_context("S", 1, vec!["S".to_string()], inner);
        let src = err.source().expect("must expose inner via Error::source");
        assert!(src.to_string().contains("boom"));
    }

    #[test]
    fn test_retry_exhausted_constructor_category_and_message() {
        let inner = CanoError::task_execution("connection refused");
        let err = CanoError::retry_exhausted(3, inner.clone());
        assert_eq!(err.category(), "retry_exhausted");
        // message() delegates to the inner source.
        assert_eq!(err.message(), "connection refused");
        let shown = format!("{err}");
        assert!(shown.contains("Retry exhausted after 3 attempt(s)"));
        assert!(shown.contains("connection refused"));
    }

    #[test]
    fn test_retry_exhausted_partial_eq() {
        let a = CanoError::retry_exhausted(2, CanoError::task_execution("x"));
        let b = CanoError::retry_exhausted(2, CanoError::task_execution("x"));
        assert_eq!(a, b);

        let c = CanoError::retry_exhausted(3, CanoError::task_execution("x"));
        assert_ne!(a, c, "different attempts must not compare equal");

        let d = CanoError::retry_exhausted(2, CanoError::task_execution("y"));
        assert_ne!(a, d, "different sources must not compare equal");
    }

    #[test]
    fn test_retry_exhausted_source_chain() {
        use std::error::Error;
        let err = CanoError::retry_exhausted(5, CanoError::task_execution("boom"));
        let src = err.source().expect("must expose inner via Error::source");
        assert!(src.to_string().contains("boom"));
    }

    #[test]
    fn test_workflow_timeout_constructor_category_and_display() {
        use std::time::Duration;
        let err =
            CanoError::workflow_timeout(Duration::from_millis(150), Duration::from_millis(100));
        assert_eq!(err.category(), "workflow_timeout");
        assert_eq!(err.message(), "workflow total timeout exceeded");
        let shown = format!("{err}");
        assert!(shown.contains("Workflow total timeout exceeded"));
        assert!(shown.contains("150ms"));
        assert!(shown.contains("100ms"));
    }

    #[test]
    fn test_workflow_timeout_partial_eq() {
        use std::time::Duration;
        let a = CanoError::workflow_timeout(Duration::from_secs(1), Duration::from_secs(2));
        let b = CanoError::workflow_timeout(Duration::from_secs(1), Duration::from_secs(2));
        assert_eq!(a, b);

        // Different `limit` must not compare equal.
        let c = CanoError::workflow_timeout(Duration::from_secs(3), Duration::from_secs(2));
        assert_ne!(a, c, "different limit must not compare equal");

        // Different `elapsed` must not compare equal.
        let d = CanoError::workflow_timeout(Duration::from_secs(1), Duration::from_secs(5));
        assert_ne!(a, d, "different elapsed must not compare equal");

        // Distinct from same-category string variant.
        let attempt_timeout = CanoError::timeout("workflow total timeout exceeded");
        assert_ne!(a, attempt_timeout);
    }

    #[test]
    fn test_permanent_error_helpers_and_no_double_wrap() {
        use std::error::Error;
        let inner = CanoError::task_execution("bad request");
        let perm = CanoError::permanent(inner.clone());
        assert!(perm.is_permanent());
        assert_eq!(perm.outer_category(), "permanent");
        assert_eq!(perm.category(), "task_execution");
        assert_eq!(perm.message(), "bad request");
        assert!(perm.to_string().contains("Permanent error:"));
        assert!(perm.source().is_some());

        // No double-wrapping.
        let perm2 = CanoError::permanent(perm.clone());
        assert_eq!(perm, perm2);

        // Unwraps WithStateContext.
        let wrapped = CanoError::with_state_context("Fetch", 1, vec!["Fetch".into()], perm.clone());
        assert!(wrapped.is_permanent());
        assert_eq!(wrapped.category(), "task_execution");
    }

    #[test]
    fn test_retry_after_helper() {
        use std::time::Duration;
        let rl = CanoError::rate_limited("api", Duration::from_millis(250));
        assert_eq!(rl.retry_after(), Some(Duration::from_millis(250)));

        let wrapped = CanoError::with_state_context("Call", 1, vec!["Call".into()], rl);
        assert_eq!(wrapped.retry_after(), Some(Duration::from_millis(250)));

        assert_eq!(CanoError::task_execution("boom").retry_after(), None);
    }
}
