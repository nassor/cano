//! # Cano: Type-Safe Async Workflow Engine
//!
//! Cano is an async workflow orchestration engine for Rust built on Finite State Machines (FSM).
//! States are user-defined enums; the engine guarantees type-safe transitions between them.
//!
//! Well-suited for:
//! - Data pipelines: ETL jobs with parallel processing (Split/Join) and aggregation
//! - AI agents: Multi-step inference chains with shared context
//! - Background systems: Scheduled maintenance, periodic reporting, cron jobs
//!
//! ## Quick Start
//!
//! ```rust
//! use cano::prelude::*;
//!
//! #[derive(Debug, Clone, PartialEq, Eq, Hash)]
//! enum Step { Fetch, Process, Done }
//!
//! // A typed configuration struct shared with tasks via Resources.
//! struct FetchConfig { batch_size: usize }
//! #[resource]
//! impl Resource for FetchConfig {}
//!
//! struct FetchTask;
//! struct ProcessTask;
//!
//! #[task]
//! impl Task<Step> for FetchTask {
//!     async fn run(&self, res: &Resources) -> Result<Step, CanoError> {
//!         let config = res.get::<FetchConfig>()?;
//!         let board = res.get::<Blackboard>()?;
//!         // Produce `batch_size` items and put them on the blackboard for the next task.
//!         let data: Vec<u32> = (1..=(config.batch_size as u32)).collect();
//!         board.put("data", data);
//!         Ok(Step::Process)
//!     }
//! }
//!
//! #[task]
//! impl Task<Step> for ProcessTask {
//!     async fn run(&self, res: &Resources) -> Result<Step, CanoError> {
//!         let board = res.get::<Blackboard>()?;
//!         let data: Vec<u32> = board.get("data")?;
//!         board.put("sum", data.iter().sum::<u32>());
//!         Ok(Step::Done)
//!     }
//! }
//!
//! # #[tokio::main]
//! # async fn main() -> Result<(), CanoError> {
//! let board = Blackboard::new();
//! let resources = Resources::new()
//!     .insert(FetchConfig { batch_size: 3 })
//!     .insert(board.clone());
//! let workflow = Workflow::new(resources)
//!     .register(Step::Fetch, FetchTask)
//!     .register(Step::Process, ProcessTask)
//!     .add_exit_state(Step::Done);
//!
//! let final_state = workflow.orchestrate(Step::Fetch).await?;
//! assert_eq!(final_state, Step::Done);
//!
//! // The sum of 1..=3 is 6.
//! assert_eq!(board.get::<u32>("sum")?, 6);
//! # Ok(())
//! # }
//! ```
//!
//! ## Resource-Free Workflows
//!
//! When tasks do not need shared resources, use [`Workflow::bare`] and write
//! `async fn run(&self)` — the `#[task]` macro adds the resources parameter:
//!
//! ```rust
//! use cano::prelude::*;
//!
//! #[derive(Debug, Clone, PartialEq, Eq, Hash)]
//! enum Step { Compute, Done }
//!
//! struct ComputeTask;
//!
//! #[task]
//! impl Task<Step> for ComputeTask {
//!     async fn run(&self) -> Result<Step, CanoError> {
//!         // Pure computation — no resource lookup needed.
//!         let result: u32 = (1..=100).sum();
//!         assert_eq!(result, 5050);
//!         Ok(Step::Done)
//!     }
//! }
//!
//! # #[tokio::main]
//! # async fn main() -> Result<(), CanoError> {
//! let workflow = Workflow::bare()
//!     .register(Step::Compute, ComputeTask)
//!     .add_exit_state(Step::Done);
//!
//! let final_state = workflow.orchestrate(Step::Compute).await?;
//! assert_eq!(final_state, Step::Done);
//! # Ok(())
//! # }
//! ```
//!
//! ## Core Concepts
//!
//! ### Finite State Machines (FSM)
//!
//! Workflows in Cano are state machines. You define your states as an `enum`, register
//! a [`Task`] handler for each state, and the engine manages transitions.
//!
//! ### Tasks
//!
//! [`Task`] is the single interface for processing logic — implement `run`. Several
//! specialized task models build on it:
//! - [`RouterTask`] trait: side-effect-free branching; reads resources, returns the next
//!   state without writing anything. Registered with [`Workflow::register`] — the
//!   engine dispatches it like a normal state but writes **no** `CheckpointRow`.
//! - [`PollTask`] trait: "wait-until" loop; `poll()` returns [`PollOutcome::Ready`] or
//!   [`PollOutcome::Pending { delay_ms }`](PollOutcome::Pending) on each call. Defaults to
//!   [`TaskConfig::new()`](task::TaskConfig::new) (no retries). Registered with
//!   [`Workflow::register`] — the engine applies `attempt_timeout` if set via `config()`.
//! - [`TimerTask`] trait: wait-then-transition; `wait()` returns a [`TimerOutcome`] (a
//!   [`Duration`](std::time::Duration), monotonic [`Instant`](std::time::Instant), or
//!   wall-clock [`TimerOutcome::UntilUnixMillis`] / `until_utc`) and the engine sleeps
//!   **once** before `after_wait()` routes. Registered with [`Workflow::register`]. With a
//!   checkpoint store, the resolved epoch deadline is persisted as `RowKind::TimerDeadline`
//!   so a resumed run sleeps only the remaining time.
//! - [`BatchTask`] trait: fan-out over data items via `load`/`process_item`/`finish`.
//! - [`SteppedTask`] trait: resumable iterative work via `step()` with a serializable cursor.
//! - [`StreamTask`] trait: a genuine stream-processing model — consume an `impl Stream`
//!   continuously via `open`/`process_item`/`flush_window`/`on_close`, flush per
//!   [`StreamWindow`] window, run until the [`CancellationToken`] fires, and resume from a
//!   persisted cursor. Registered with [`Workflow::register`]; per-item errors are
//!   governed by [`StreamErrorPolicy`].
//! - [`SuspendTask`] trait: durable suspend / resume; `suspend()` parks the run at its state
//!   (`orchestrate` returns `Ok(state)`), and [`Workflow::resume_with`] later delivers a typed
//!   input to `resume()`, which returns the next state. Requires a checkpoint store; for
//!   human-in-the-loop steps such as an approval.
//!
//! Every model registers with the same [`Workflow::register`] call: the model macros
//! (`#[task::router]`, `#[task::poll]`, `#[task::timer]`, `#[task::batch]`,
//! `#[task::stepped]`, `#[task::stream]`, `#[task::suspend]`, `#[saga::task]`) implement
//! [`Registrable`](workflow::Registrable), which picks the engine path for the model.
//! They also emit a companion [`Task`] impl, so any model except [`SuspendTask`] and
//! [`CompensatableTask`] can be a
//! [`Workflow::register_split`] branch (stepped and stream tasks then run in-memory loops
//! without cursor persistence). Wrap a child `Arc<Workflow>` in [`SubWorkflow`] to compose
//! hierarchical workflows with propagated `workflow_id`, cancellation tokens, timeout budgets,
//! metadata, and child-first resource overlays. Use [`RunContext`] (via `res.run_context()` or
//! `res.workflow_id()`, `res.cancellation_token()`, `res.attempt()`, `res.metadata()`) to inspect
//! per-run context inside tasks, and pass [`RunOptions`] to [`Workflow::orchestrate_with`] or
//! [`Workflow::resume_from_with`] to reuse one shared `Arc<Workflow>` across concurrent runs.
//!
//! ### Parallel Execution (Split/Join)
//!
//! Run tasks concurrently with [`Workflow::register_split`] and join results using
//! strategies: `All`, `Any`, `Quorum(n)`, `Percentage(f64)`, `PartialResults(min)`,
//! or `PartialTimeout`. Use [`SplitTasks`] when branches have different task types.
//!
//! ### Blackboard
//!
//! [`Blackboard`] provides a thread-safe `Arc<RwLock<HashMap>>` for sharing typed data
//! between states. [`DurableBlackboard`] snapshots JSON mutations to the checkpoint store
//! as `RowKind::StateSnapshot` rows and restores them automatically on resume. For custom
//! backends, register a concrete storage resource in [`Resources`].
//!
//! ### Observability
//!
//! Beyond the optional `tracing` integration, implement [`WorkflowObserver`] and attach it
//! with [`Workflow::with_observer`] to receive synchronous lifecycle and failure callbacks
//! (state entry, task start/success/failure, retry, circuit-open, checkpoint, resume). With
//! the `tracing` feature enabled, [`TracingObserver`] is a ready-made observer that re-emits
//! those callbacks as `tracing` events. Resources can also report their own [`HealthStatus`]
//! via [`Resource::health`], aggregated by [`Resources::check_all_health`].
//!
//! ### Crash Recovery
//!
//! Attach a [`CheckpointStore`] with [`Workflow::with_checkpoint_store`] (plus
//! [`Workflow::with_workflow_id`]) and the FSM records one [`CheckpointRow`] per state
//! entered — *before* that state's task runs. After a crash, [`Workflow::resume_from`]
//! reloads the run, re-enters the FSM at the last checkpointed state, and continues
//! forward; the resumed state's task re-runs, so tasks at and after the resume point must
//! be idempotent. The trait is backend-agnostic: implement it yourself, or use one of
//! the built-in [`store`]s: [`RedbStore`] (feature `store-redb`, on by default, an
//! embedded file), `PostgresStore` (feature `store-postgres`) or `NatsStore` (feature
//! `store-nats`, a JetStream Key/Value bucket). Workflows without a checkpoint store pay
//! nothing. See the `workflow_recovery` example.
//!
//! [`Workflow::with_workflow_version`] stamps a `u32` version onto every appended
//! [`CheckpointRow`] (default `0`); [`Workflow::resume_from`] then refuses to replay a
//! checkpoint whose stored version differs, returning
//! [`CanoError::WorkflowVersionMismatch`]. Bump it when the FSM shape changes between
//! deploys (added/removed states, cursor schema, compensation output layout) to avoid
//! silently resuming onto an incompatible workflow definition.
//!
//! Stamp shared key-value tags onto rows with [`Workflow::with_checkpoint_metadata`] (or
//! per-run tags with [`RunOptions::with_metadata`]). Call [`Workflow::inspect_run`] and
//! [`Workflow::list_runs`] (with [`RunFilter`]) to inspect stored [`RunSummary`] records,
//! keep completed runs via [`Workflow::with_retain_completed_checkpoints`], and reclaim
//! old logs with [`CheckpointStore::prune_older_than`].
//!
//! ### Sagas & Compensation
//!
//! For steps that mutate external systems, implement [`CompensatableTask`] (its `run`
//! returns the next state *and* an `Output`; its `compensate` undoes the step given that
//! `Output`) and register it with [`Workflow::register`]. The engine
//! keeps a per-run compensation stack; if a later state fails, it drains the stack in
//! reverse and runs each `compensate`. A clean rollback returns the original error (and
//! clears the checkpoint log if one is attached); a failed `compensate` produces
//! [`CanoError::CompensationFailed`] with the original error plus every compensation
//! error. Override [`CompensatableTask::compensate_config`] to opt into retries or a
//! separate timeout for `compensate`. With a checkpoint store, outputs plus
//! `RowKind::CompensationStarted` and `RowKind::Compensated` rows are persisted, so a
//! resumed run finishes rolling back only the remaining uncompensated entries. See the
//! `saga_payment` example.
//!
//! ## Processing Lifecycle
//!
//! **Task**: Single `run()` method — full control over execution flow.
//!
//! **RouterTask**: Single `route()` method — side-effect-free; reads resources, returns
//! the next state. Dispatched like a normal state but leaves no checkpoint row.
//!
//! **PollTask**: Single `poll()` method — returns [`PollOutcome::Ready(state)`](PollOutcome::Ready)
//! or [`PollOutcome::Pending { delay_ms }`](PollOutcome::Pending); the engine loops until `Ready`. Defaults
//! to `TaskConfig::new()` (no retries). Use `config().with_attempt_timeout(dur)` to cap
//! total wall-clock time; registered with [`Workflow::register`] like any other task.
//!
//! **TimerTask**: `wait()` returns a [`TimerOutcome`] (`Duration`, `Until`, or
//! `UntilUnixMillis` / `until_utc`) and `after_wait()` returns the next state —
//! the engine schedules a single sleep between them (no polling loop) and persists the
//! resolved deadline as `RowKind::TimerDeadline` when a checkpoint store is attached.
//! Defaults to `TaskConfig::new()`; an `attempt_timeout` caps the wait. Registered with
//! [`Workflow::register`] like any other task.
//!
//! ### Timeouts and Guards
//!
//! Two layered budgets bound a run. [`TaskConfig::with_attempt_timeout`](task::TaskConfig::with_attempt_timeout)
//! caps each individual task attempt. [`Workflow::with_total_timeout`] sets a wall-clock
//! budget for the entire [`orchestrate`](Workflow::orchestrate) / [`resume_from`](Workflow::resume_from)
//! call; when it elapses the in-flight task is aborted, the saga compensation stack drains
//! against its own bounded budget (configurable via [`Workflow::with_compensation_timeout`]),
//! and the call returns [`CanoError::WorkflowTimeout`]. [`Workflow::with_max_transitions`]
//! caps non-exit state dispatches to stop runaway loops with
//! [`CanoError::MaxTransitionsExceeded`]. For retries, return [`CanoError::Permanent`]
//! (or set `TaskConfig::with_retry_if`) to stop immediately, and attach hints with
//! [`CanoError::retry_after`]. To stop a run on an external signal rather
//! than a deadline, use [cooperative cancellation](#cooperative-cancellation).
//!
//! ### Cooperative cancellation
//!
//! [`Workflow::orchestrate_with_token`] (and [`resume_from_with_token`](Workflow::resume_from_with_token))
//! take a [`CancellationToken`] (re-exported from `tokio_util`); calling
//! [`cancel`](CancellationToken::cancel) on it (or on any clone) aborts the in-flight cancellable
//! task at its next `.await`, drains the saga compensation stack, and returns
//! [`CanoError::Cancelled`]. Cancellation is *cooperative* (a task in tight synchronous work isn't
//! interrupted until it yields) and *saga-safe* (a [`CompensatableTask`] always runs to completion
//! so its rollback entry is recorded; the cancel is honoured at the next state boundary). The
//! compensation drain itself is uncancellable. [`Workflow::orchestrate`] runs without a token and
//! skips the cancellation `select!` entirely.
//!
//! ## Module Overview
//!
//! - [`mod@task`]: The [`Task`] trait — single `run()` method (`since 0.5.0` · **wasm-supported**)
//! - [`task::router`]: The [`RouterTask`] trait — side-effect-free branching via `route()`; registered with [`Workflow::register`] (`since 0.12.0` · **wasm-supported**)
//! - [`task::poll`]: The [`PollTask`] trait — wait-until loop via `poll()`; registered with [`Workflow::register`] (`since 0.12.0` · **wasm-supported**)
//! - [`task::timer`]: The [`TimerTask`] trait — wait-then-transition via `wait()`/`after_wait()`; registered with [`Workflow::register`] (`since 0.15.0` · **wasm-supported**)
//! - [`task::batch`]: The [`BatchTask`] trait — fan-out over data items via `load`/`process_item`/`finish`; registered with [`Workflow::register`] (`since 0.12.0` · **wasm-supported**)
//! - [`task::stepped`]: The [`SteppedTask`] trait — resumable iterative work via `step()` with a serializable cursor; registered with [`Workflow::register`] (persists the cursor when a checkpoint store is attached) (`since 0.12.0` · **wasm-supported**)
//! - [`task::stream`]: The [`StreamTask`] trait — a genuine stream-processing model: consume an `impl Stream` continuously, flush per [`StreamWindow`] window, run until the [`CancellationToken`] fires, and resume from a persisted cursor; registered with [`Workflow::register`] (`since 0.15.0` · **wasm-supported**)
//! - [`task::suspend`]: The [`SuspendTask`] trait — park a run until [`Workflow::resume_with`] delivers a typed input, with optional `deadline()` / `on_timeout()` expiration handled by [`Workflow::resume_expired`] and [`Workflow::sweep_expired`]; registered with [`Workflow::register`] (`since 0.17.0` · **wasm-supported**)
//! - [`CancellationToken`] — cooperative cancellation for [`orchestrate_with_token`](Workflow::orchestrate_with_token) (`since 0.15.0` · **wasm-supported**)
//! - [`workflow`]: [`Workflow`] — FSM orchestration (`since 0.1.0`) with Split/Join and [`SplitTasks`] support (`since 0.7.0`), [`RunOptions`] overlays, and [`SubWorkflow`] composition (**wasm-supported**)
//! - `scheduler` (requires `scheduler` feature): `Scheduler` (builder, `since 0.2.0`) and `RunningScheduler` (live handle) — interval, cron (`cron` / `cron_tz`), one-shot (`once_at`), and manual (`trigger` / `trigger_with`) scheduling, pause/resume, dynamic `add_*` / `remove_flow`, and `cancel_flow_cluster` (`since 0.6.0` · **not wasm-supported**)
//! - [`mod@resource`]: [`Resource`] trait, [`Resources`] dictionary (`since 0.10.0`), [`RunContext`], and [`HealthStatus`] (`since 0.12.0`) — lifecycle-aware resource management and health probes (**wasm-supported**)
//! - [`observer`]: [`WorkflowObserver`] — synchronous lifecycle/failure event hooks (`since 0.12.0`), and [`TracingObserver`] (`tracing` feature) (**wasm-supported**)
//! - `metrics` (requires `metrics` feature): a `MetricsObserver` plus low-cardinality
//!   counters / histograms / gauges for workflow, task, retry, split/join, circuit-breaker,
//!   scheduler, processing-loop, recovery and saga internals — call `cano::metrics::describe()`
//!   for the full list with help text and units (`since 0.13.0` · **wasm-supported**)
//! - [`checkpoint`]: [`CheckpointStore`] / [`CheckpointRow`] / [`RunSummary`] / [`RunFilter`], the append-only checkpoint log behind crash recovery, suspend, resume, inspection, and pruning (`since 0.12.0` · **wasm-supported**)
//! - [`store`]: the storage backends that implement [`CheckpointStore`]: [`RedbStore`] (`store-redb`, on by default), `PostgresStore` (`store-postgres`) and `NatsStore` (`store-nats`) (`since 0.17.0` · **not wasm-supported**)
//! - [`saga`]: [`CompensatableTask`] — pair a forward step with a compensating action (with optional `compensate_config` retries and durable rollback resume); failures roll back via [`Workflow::register`] (`since 0.12.0` · **wasm-supported**)
//! - [`rate_limit`]: [`RateLimiter`] (`since 0.14.0`) and [`WindowedRateLimiter`] / [`MultiRateLimiter`] (`since 0.15.0`) throttles (**wasm-supported**)
//! - [`blackboard`]: [`Blackboard`] — a typed in-memory key-value map (`since 0.17.0` · **wasm-supported**) and [`DurableBlackboard`] for checkpointed JSON snapshots
//! - `testing` (requires `testing` feature): batteries-included test fixtures (`InMemoryCheckpointStore`, `FailingCheckpointStore`, `StubTask`, `FailNTimesTask`, `RecordingObserver` with `to_mermaid` / `to_dot`, and contract assertions; `since 0.15.0` · **wasm-supported**; scheduler store fixtures are native only). Import explicitly with `use cano::testing::*;` — it is deliberately **not** in the [`prelude`] so production code never picks it up by accident.
//! - [`error`]: [`CanoError`] variants and the [`CanoResult`] alias (`since 0.1.0` · **wasm-supported**)
//!
//! ## Cargo Features & WebAssembly Support
//!
//! | Feature | Default | Since | Wasm | Purpose |
//! |---|---|---|---|---|
//! | `runtime-tokio` | Yes | `0.17.0` | **not wasm-supported** | Native Tokio multi-thread/timer runtime and `parking_lot` locks |
//! | `wasm` | No | `0.17.0` | **wasm-supported** | WASI Preview 3 (`wasm32-wasip3`) Component Model backend via `wasip3::clocks::monotonic_clock` and `FuturesUnordered` |
//! | `store-redb` | Yes | `0.17.0` | **not wasm-supported** | Embedded [`RedbStore`] (implies `runtime-tokio`) |
//! | `store-postgres` | No | `0.17.0` | **not wasm-supported** | [`PostgresStore`] over `deadpool-postgres` (implies `runtime-tokio`) |
//! | `store-nats` | No | `0.17.0` | **not wasm-supported** | [`NatsStore`] over NATS JetStream KV (implies `runtime-tokio`) |
//! | `scheduler` | No | `0.6.0` | **not wasm-supported** | [`Scheduler`], cron/interval dispatch, and `SchedulerStore` (implies `runtime-tokio`) |
//! | `tracing` | No | `0.6.0` | **wasm-supported** | `tracing` spans, events, and [`TracingObserver`] |
//! | `metrics` | No | `0.13.0` | **wasm-supported** | `metrics` facade counters, histograms, gauges, and [`MetricsObserver`] |
//! | `testing` | No | `0.15.0` | **wasm-supported** | `RecordingObserver`, `InMemoryCheckpointStore`, `panic_on_attempt`, `assert_checkpoint_store_contract` (scheduler store fixtures are native only) |
//! | `all` | No | `0.10.0` | **not wasm-supported** | Enables `runtime-tokio`, `scheduler`, `tracing`, `store-redb`, `store-postgres`, `store-nats`, `metrics`, and `testing` |
//!
//! ### WebAssembly (WASI Preview 3)
//!
//! Compile `cano` as a lean guest library inside a WASI Preview 3 (`wasm32-wasip3`) Component
//! Model binary by disabling default features and enabling `wasm` (optionally alongside `tracing`,
//! `metrics`, and `testing`). On WASI P3, sleeps and deadlines delegate directly to
//! `wasip3::clocks::monotonic_clock`, concurrent split/join branches run via
//! `futures_util::stream::FuturesUnordered`, and locks use `std::sync`. See the
//! [WebAssembly guide](https://nassor.github.io/cano/wasm/) for `Cargo.toml` setup and a
//! `wit-bindgen` component walkthrough.
//!
//! ## Getting Started
//!
//! 1. Read the [documentation and setup guide](https://nassor.github.io/cano/)
//! 2. Run an example: `cargo run --example workflow_simple`
//! 3. Run benchmarks: `cargo bench --bench workflow_performance`

// Lets macro output use `::cano::…` paths inside this crate too.
extern crate self as cano;

pub mod blackboard;
pub mod checkpoint;
pub mod circuit;
pub mod error;
pub(crate) mod hash;
pub mod observer;
pub mod rate_limit;
pub mod resource;
pub(crate) mod rt;
pub mod saga;
pub mod store;
pub(crate) mod sync;
pub mod task;
pub mod workflow;

#[cfg(feature = "metrics")]
pub mod metrics;

#[cfg(feature = "scheduler")]
pub mod scheduler;

#[cfg(any(test, feature = "testing"))]
pub mod testing;

// Core public API - simplified imports
pub use checkpoint::{CheckpointRow, CheckpointStore, RowKind, RunFilter, RunStatus, RunSummary};
pub use circuit::{CircuitBreaker, CircuitPolicy, CircuitState, Permit as CircuitPermit};
pub use error::{CanoError, CanoResult};
pub use observer::WorkflowObserver;
pub use rate_limit::{
    Meter, MeterStatus, MultiPermit, MultiRateLimiter, Permit as RateLimiterPermit, RateLimiter,
    RateLimiterPolicy, Reservation, Tier, WindowPermit, WindowPolicy, WindowedRateLimiter,
};
pub use resource::{HealthStatus, Resource, Resources, RunContext};
pub use saga::CompensatableTask;
pub use task::batch::BatchTask;
pub use task::poll::{PollErrorPolicy, PollOutcome, PollTask};
pub use task::router::RouterTask;
pub use task::stepped::{StepOutcome, SteppedTask};
pub use task::stream::{CloseReason, StreamErrorPolicy, StreamTask, StreamWindow, WindowSignal};
pub use task::suspend::SuspendTask;
pub use task::timer::{TimerOutcome, TimerTask};
pub use tokio_util::sync::CancellationToken;

pub use blackboard::{Blackboard, DurableBlackboard};
#[cfg(feature = "store-nats")]
pub use store::NatsStore;
#[cfg(feature = "store-postgres")]
pub use store::PostgresStore;
#[cfg(feature = "store-redb")]
pub use store::RedbStore;
pub use task::{RetryMode, Task, TaskConfig};
pub use workflow::{JoinConfig, JoinStrategy, RunOptions, SplitTasks, SubWorkflow, Workflow};

#[cfg(feature = "tracing")]
pub use observer::TracingObserver;

#[cfg(feature = "metrics")]
pub use observer::MetricsObserver;

#[cfg(feature = "scheduler")]
pub use scheduler::{
    BackoffPolicy, CasOutcome, FlowInfo, RunningScheduler, Scheduler, SchedulerStore, Status,
    VersionedRecord, shutdown_signal,
};

/// Attribute macro applied to `Task` trait definitions and `impl Task` blocks
/// to rewrite `async fn` methods into ones returning
/// `Pin<Box<dyn Future<Output = ...> + Send + 'async_trait>>`.
///
/// The separate name makes `#[cano::task]` self-documenting at impl sites.
/// The implementation lives in the [`cano-macros`] sibling crate.
///
/// Processing-model macros are namespaced under `cano::task::` and `cano::saga::`:
/// - `#[cano::task::router]` — for `impl RouterTask` blocks
/// - `#[cano::task::poll]` — for `impl PollTask` blocks
/// - `#[cano::task::timer]` — for `impl TimerTask` blocks
/// - `#[cano::task::batch]` — for `impl BatchTask` blocks
/// - `#[cano::task::stepped]` — for `impl SteppedTask` blocks
/// - `#[cano::task::stream]` — for `impl StreamTask` blocks
/// - `#[cano::task::suspend]` — for `impl SuspendTask` blocks
/// - `#[cano::saga::task]` — for `impl CompensatableTask` blocks
///
/// [`cano-macros`]: https://docs.rs/cano-macros
pub use cano_macros::task;

/// Attribute macro applied to the `Resource` trait definition and `impl Resource` blocks.
///
/// See [`macro@task`] for the rewrite shape; this macro is functionally identical and
/// differs only in name.
pub use cano_macros::resource;

/// Attribute macro applied to the `CheckpointStore` trait definition and
/// `impl CheckpointStore` blocks.
///
/// See [`macro@task`] for the rewrite shape; this macro is functionally identical and
/// differs only in name.
pub use cano_macros::checkpoint_store;

/// Attribute macro applied to the `SchedulerStore` trait definition and
/// `impl SchedulerStore` blocks.
///
/// See [`macro@task`] for the rewrite shape; this macro is functionally identical and
/// differs only in name.
#[cfg(feature = "scheduler")]
pub use cano_macros::scheduler_store;

/// Derive macro that generates a `from_resources` associated function for a struct.
///
/// See [`FromResources`] for the full specification. Each
/// field must be `Arc<T>`; a plain field is looked up by type, a
/// `#[res("name")]` field by name.
pub use cano_macros::FromResources;

/// Derive macro that generates an empty `Resource` impl for a struct.
///
/// Equivalent to writing `#[resource] impl Resource for MyStruct {}` by hand,
/// but derived directly from the struct definition. The trait's no-op `setup`
/// and `teardown` defaults take effect automatically.
///
/// In the prelude, this is exported as [`Resource`] alongside the trait of the
/// same name — Rust's separate macro and type namespaces let them coexist.
pub use cano_macros::Resource;

// Convenience re-exports for common patterns
pub mod prelude {
    //! Simplified imports for common usage patterns
    //!
    //! Use `use cano::prelude::*;` to import the most commonly used types and traits.

    pub use crate::{
        BatchTask, Blackboard, CancellationToken, CanoError, CanoResult, CheckpointRow,
        CheckpointStore, CircuitBreaker, CircuitPermit, CircuitPolicy, CircuitState, CloseReason,
        CompensatableTask, DurableBlackboard, HealthStatus, JoinConfig, JoinStrategy, Meter,
        MeterStatus, MultiPermit, MultiRateLimiter, PollErrorPolicy, PollOutcome, PollTask,
        RateLimiter, RateLimiterPermit, RateLimiterPolicy, Reservation, Resource, Resources,
        RetryMode, RouterTask, RowKind, RunContext, RunFilter, RunOptions, RunStatus, RunSummary,
        SplitTasks, StepOutcome, SteppedTask, StreamErrorPolicy, StreamTask, StreamWindow,
        SubWorkflow, SuspendTask, Task, TaskConfig, Tier, TimerOutcome, TimerTask, WindowPermit,
        WindowPolicy, WindowSignal, WindowedRateLimiter, Workflow, WorkflowObserver,
    };

    #[cfg(feature = "store-redb")]
    pub use crate::RedbStore;

    #[cfg(feature = "scheduler")]
    pub use crate::{
        BackoffPolicy, CasOutcome, FlowInfo, RunningScheduler, Scheduler, SchedulerStore, Status,
        VersionedRecord, scheduler_store, shutdown_signal,
    };

    #[cfg(feature = "tracing")]
    pub use crate::TracingObserver;

    #[cfg(feature = "metrics")]
    pub use crate::MetricsObserver;

    // Attribute macros kept at the crate root: `#[task]`, `#[resource]`, `#[checkpoint_store]`.
    pub use crate::{checkpoint_store, resource, task};

    // Re-export the `task` and `saga` *modules* so that path-qualified macros resolve:
    // `#[task::router]`, `#[task::poll]`, `#[task::batch]`, `#[task::stepped]`,
    // `#[saga::task]` — all available via `use cano::prelude::*`.
    // (Modules and macros occupy different namespaces; `task` the module coexists with
    // `task` the macro imported above via `pub use crate::{..., task}`.)
    pub use crate::saga;
    // `task` module already in scope via the `pub use crate::{..., task}` line above.

    // Re-export derive macros alongside their trait counterparts. Rust's separate
    // macro and type namespaces let the derive `Resource` coexist with the
    // `Resource` trait imported above.
    pub use crate::FromResources;
    pub use crate::Resource as ResourceDerive;
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    fn collect_files(dir: &Path, ext: &str, out: &mut Vec<PathBuf>) {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", dir.display()))
            .map(|res| res.expect("dir entry").path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                collect_files(&path, ext, out);
            } else if path.extension().and_then(|s| s.to_str()) == Some(ext) {
                out.push(path);
            }
        }
    }

    fn parse_semver(version: &str) -> (u64, u64, u64) {
        let core = version.split(['-', '+']).next().unwrap_or(version);
        let mut parts = core.split('.');
        let major = parts
            .next()
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| panic!("invalid major version in {version:?}"));
        let minor = parts
            .next()
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| panic!("invalid minor version in {version:?}"));
        let patch = parts
            .next()
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| panic!("invalid patch version in {version:?}"));
        assert!(
            parts.next().is_none(),
            "unexpected extra version segment in {version:?}"
        );
        (major, minor, patch)
    }

    fn extract_quoted_field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
        let mut rest = line;
        while let Some(idx) = rest.find(key) {
            let prev = idx.checked_sub(1).map(|i| rest.as_bytes()[i]);
            let before_ok =
                prev.is_none_or(|b| !b.is_ascii_alphanumeric() && b != b'_' && b != b'-');
            rest = &rest[idx + key.len()..];
            if !before_ok {
                continue;
            }
            let after_key = rest.trim_start();
            if let Some(after_eq) = after_key.strip_prefix('=') {
                let after_eq = after_eq.trim_start();
                if let Some(quoted) = after_eq.strip_prefix('"')
                    && let Some(end) = quoted.find('"')
                {
                    return Some(&quoted[..end]);
                }
            }
        }
        None
    }

    fn section_line<'a>(toml: &'a str, section: &str, key: &str) -> Option<&'a str> {
        let mut current = "";
        for raw in toml.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                current = line.trim_matches(|c| c == '[' || c == ']').trim();
                continue;
            }
            if current == section
                && let Some(after_key) = line.strip_prefix(key)
                && after_key.trim_start().starts_with('=')
            {
                return Some(line);
            }
        }
        None
    }

    #[test]
    fn version_sources_stay_in_sync() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let Some(root) = manifest_dir.parent() else {
            return;
        };
        let root_cargo_path = root.join("Cargo.toml");
        let docs_config_path = root.join("docs/config.toml");
        if !root_cargo_path.exists() || !docs_config_path.exists() {
            // Standalone `.crate` package tests run outside the workspace checkout.
            return;
        }

        let pkg_version = env!("CARGO_PKG_VERSION");
        let (major, minor, patch) = parse_semver(pkg_version);
        let pkg_minor = format!("{major}.{minor}");

        // 1. docs/config.toml [extra].version matches CARGO_PKG_VERSION.
        let docs_config = fs::read_to_string(&docs_config_path).expect("read docs/config.toml");
        let docs_line = section_line(&docs_config, "extra", "version")
            .expect("docs/config.toml must define [extra].version");
        let docs_version = extract_quoted_field(docs_line, "version")
            .expect("docs/config.toml [extra].version must be a quoted string");
        assert_eq!(
            docs_version, pkg_version,
            "docs/config.toml [extra].version must match CARGO_PKG_VERSION"
        );

        // 2. Root Cargo.toml [workspace.dependencies].cano-macros matches major.minor
        //    (or an exact major.minor.m_patch pin with m_patch <= patch), and
        //    cano/Cargo.toml inherits it via `.workspace = true`.
        let root_cargo = fs::read_to_string(&root_cargo_path).expect("read root Cargo.toml");
        let macros_line = section_line(&root_cargo, "workspace.dependencies", "cano-macros")
            .expect("root Cargo.toml must define [workspace.dependencies].cano-macros");
        let macros_ver = extract_quoted_field(macros_line, "version")
            .expect("cano-macros workspace dependency must specify a version")
            .trim_start_matches('=');
        if macros_ver != pkg_minor {
            let (m_major, m_minor, m_patch) = parse_semver(macros_ver);
            assert!(
                m_major == major && m_minor == minor && m_patch <= patch,
                "cano-macros version {macros_ver:?} does not match cano {pkg_version:?}"
            );
        }

        let crate_cargo =
            fs::read_to_string(manifest_dir.join("Cargo.toml")).expect("read cano/Cargo.toml");
        assert!(
            crate_cargo
                .lines()
                .map(str::trim)
                .any(|l| !l.starts_with('#') && l == "cano-macros.workspace = true"),
            "cano/Cargo.toml must declare `cano-macros.workspace = true`"
        );
        assert!(
            !crate_cargo
                .lines()
                .map(str::trim)
                .any(|l| !l.starts_with('#') && l.starts_with("cano-macros = {")),
            "cano/Cargo.toml must not pin cano-macros inline; use root Cargo.toml"
        );

        // 3. No hardcoded cano version snippets in cano/src/**/*.rs or README.md.
        let forbidden = [
            concat!("cano", " = { version ="),
            concat!("cano", " = \"0."),
            concat!("cano", " = \"1."),
        ];
        let mut scan_files = Vec::new();
        collect_files(&manifest_dir.join("src"), "rs", &mut scan_files);
        let readme = root.join("README.md");
        if readme.exists() {
            scan_files.push(readme);
        }
        for path in scan_files {
            let text = fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            for (idx, line) in text.lines().enumerate() {
                for pat in forbidden {
                    assert!(
                        !line.contains(pat),
                        "{}:{} contains hardcoded version snippet ({pat})",
                        path.display(),
                        idx + 1
                    );
                }
            }
        }

        // 4. Every `cano =` dependency snippet in docs/content/**/*.md uses a template token.
        let mut md_files = Vec::new();
        collect_files(&root.join("docs/content"), "md", &mut md_files);
        for path in md_files {
            let text = fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            for (idx, line) in text.lines().enumerate() {
                let trimmed = line.trim();
                let stripped = trimmed.strip_prefix("# ").unwrap_or(trimmed).trim_start();
                if stripped.starts_with("cano =") {
                    if let Some(ver) = extract_quoted_field(stripped, "version") {
                        assert!(
                            ver == "@CANO_MINOR@" || ver == "@CANO_VERSION@",
                            "{}:{} must use @CANO_MINOR@ or @CANO_VERSION@, found {ver:?}",
                            path.display(),
                            idx + 1
                        );
                    } else if let Some(ver) = extract_quoted_field(stripped, "cano") {
                        assert!(
                            ver == "@CANO_MINOR@" || ver == "@CANO_VERSION@",
                            "{}:{} must use @CANO_MINOR@ or @CANO_VERSION@, found {ver:?}",
                            path.display(),
                            idx + 1
                        );
                    }
                }
            }
        }

        let docs_index =
            fs::read_to_string(root.join("docs/content/_index.md")).expect("read docs index");
        assert!(
            docs_index.contains("@CANO_MINOR@"),
            "docs/content/_index.md must use @CANO_MINOR@"
        );
    }
}
