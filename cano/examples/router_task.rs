//! # RouterTask — Conditional Branching in a Workflow
//!
//! Run with: `cargo run --example router_task`
//!
//! Demonstrates [`RouterTask`] as a side-effect-free branching unit. A router reads
//! a configuration value from [`Resources`] and decides which processing path to take
//! — without touching the store, without side effects, without consuming a checkpoint
//! sequence number.
//!
//! Workflow shape:
//!
//! ```text
//!   Classify ──(router)──► FastPath ──► Done
//!                     │
//!                     └──► SlowPath ──► Done
//! ```
//!
//! The example runs twice: once with a flag that routes to the fast path, and once with
//! a flag that routes to the slow path.

use cano::prelude::*;

// ---------------------------------------------------------------------------
// State enum
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Step {
    /// Router state: inspects config and branches.
    Classify,
    /// Taken when `Config::use_fast_path` is `true`.
    FastPath,
    /// Taken when `Config::use_fast_path` is `false`.
    SlowPath,
    /// Terminal exit state.
    Done,
}

// ---------------------------------------------------------------------------
// Shared configuration resource — carries the branching flag
// ---------------------------------------------------------------------------

/// Workflow configuration injected via [`Resources`].
struct Config {
    use_fast_path: bool,
}

// `Resource` lifecycle hooks default to no-ops; we just need the trait impl to
// store this in `Resources`.
#[resource]
impl Resource for Config {}

// ---------------------------------------------------------------------------
// Router task
// ---------------------------------------------------------------------------

/// Reads `Config` from resources and returns the appropriate next step.
///
/// This is the only task in the workflow with branching logic. It is
/// side-effect-free: it reads, never writes.
struct Classifier;

#[task::router(state = Step)]
impl Classifier {
    async fn route(&self, res: &Resources) -> Result<Step, CanoError> {
        let config = res.get::<Config>()?;
        if config.use_fast_path {
            println!("classifier : fast path selected");
            Ok(Step::FastPath)
        } else {
            println!("classifier : slow path selected");
            Ok(Step::SlowPath)
        }
    }
}

// ---------------------------------------------------------------------------
// Downstream tasks
// ---------------------------------------------------------------------------

struct FastProcessor;

#[task(state = Step)]
impl FastProcessor {
    async fn run(&self) -> Result<Step, CanoError> {
        println!("fast path  : processing quickly...");
        Ok(Step::Done)
    }
}

struct SlowProcessor;

#[task(state = Step)]
impl SlowProcessor {
    async fn run(&self) -> Result<Step, CanoError> {
        println!("slow path  : processing thoroughly...");
        Ok(Step::Done)
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

#[tokio::main]
async fn main() -> CanoResult<()> {
    // Build one reusable workflow and pass per-run Config via RunOptions.
    let workflow = Workflow::bare()
        .register(Step::Classify, Classifier)
        .register(Step::FastPath, FastProcessor)
        .register(Step::SlowPath, SlowProcessor)
        .add_exit_state(Step::Done);

    println!("=== fast-path run ===");
    let result = workflow
        .orchestrate_with(
            Step::Classify,
            RunOptions::new().with_resources(Resources::new().insert(Config {
                use_fast_path: true,
            })),
        )
        .await?;
    assert_eq!(result, Step::Done);
    println!("completed at {result:?}\n");

    println!("=== slow-path run ===");
    let result = workflow
        .orchestrate_with(
            Step::Classify,
            RunOptions::new().with_resources(Resources::new().insert(Config {
                use_fast_path: false,
            })),
        )
        .await?;
    assert_eq!(result, Step::Done);
    println!("completed at {result:?}");

    Ok(())
}
