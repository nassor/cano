#![cfg(feature = "scheduler")]
//! # Graceful Shutdown Example
//!
//! Start a scheduler, wait for Ctrl-C (or SIGTERM on Unix), then call
//! [`RunningScheduler::stop`], which shuts down in bounded time:
//!
//! 1. **Drain** — stop dispatching and let in-flight runs finish (default 20 s).
//! 2. **Cancel** — fire the runs' cancellation tokens (default 5 s).
//! 3. **Abort** — drop whatever is still running and report it.
//! 4. **Teardown** — release every workflow's resources.
//!
//! The long task below is usually mid-run when the signal arrives; the drain
//! phase lets it print its completion line before "Shutdown complete!".
//!
//! A background timer triggers shutdown automatically after ~2 seconds on every
//! platform so the example terminates on its own (you can also press Ctrl-C earlier).
//!
//! Run with:
//! ```bash
//! cargo run --example scheduler_graceful_shutdown --features scheduler
//! ```

use cano::prelude::*;
use tokio::time::{Duration, sleep};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum MyState {
    Start,
    Processing,
    End,
}

/// Long-running task that simulates work
#[derive(Clone)]
struct LongProcessingTask {
    duration_secs: u64,
}

impl LongProcessingTask {
    fn new(duration_secs: u64) -> Self {
        Self { duration_secs }
    }
}

#[task(state = MyState)]
impl LongProcessingTask {
    async fn run(&self, res: &Resources) -> Result<MyState, CanoError> {
        println!("Starting long task ({}s)", self.duration_secs);

        // Simulate long-running work with progress updates
        for i in 1..=self.duration_secs {
            sleep(Duration::from_secs(1)).await;
            println!("  Long task progress: {}/{}s", i, self.duration_secs);
        }
        println!("Long task completed");

        let result = format!("Long task finished after {}s", self.duration_secs);
        let board = res.get::<Blackboard>()?;
        board.put("long_task_result", result);
        Ok(MyState::Processing)
    }
}

/// Task that handles the result
#[derive(Clone)]
struct ProcessingTask;

#[task(state = MyState)]
impl ProcessingTask {
    async fn run(&self, res: &Resources) -> Result<MyState, CanoError> {
        let board = res.get::<Blackboard>()?;
        let result: String = board
            .get("long_task_result")
            .unwrap_or_else(|_| "No result available".to_string());

        println!("Processing result: {}", result);
        sleep(Duration::from_secs(1)).await;

        let processed = format!("Processed: {}", result);
        board.put("processed_result", processed);
        println!("Processing completed");
        Ok(MyState::End)
    }
}

/// Quick task for comparison
#[derive(Clone)]
struct QuickTask;

#[task(state = MyState)]
impl QuickTask {
    async fn run(&self) -> Result<MyState, CanoError> {
        println!("Quick task starting");
        println!("Quick task completed");
        Ok(MyState::End)
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("Starting Scheduler Graceful Shutdown Example");
    println!("================================================\n");

    let board = Blackboard::new();

    let long_flow = Workflow::new(Resources::new().insert(board.clone()))
        .register(MyState::Start, LongProcessingTask::new(2))
        .register(MyState::Processing, ProcessingTask)
        .add_exit_state(MyState::End);

    let quick_flow = Workflow::new(Resources::new().insert(board.clone()))
        .register(MyState::Start, QuickTask)
        .add_exit_state(MyState::End);

    println!("Scheduling workflows:");
    println!("  Long task: Every 5 seconds (takes 2s to complete + 1s processing)");
    println!("  Quick task: Every 1 second (instant completion)\n");

    let running = Scheduler::new()
        .every(
            "long_task",
            long_flow,
            MyState::Start,
            Duration::from_secs(5),
        )
        .every(
            "quick_task",
            quick_flow,
            MyState::Start,
            Duration::from_secs(1),
        )
        .with_drain_timeout(Duration::from_secs(10))
        .start()
        .await?;
    println!("Scheduler started");
    println!("Press Ctrl+C to trigger graceful shutdown (or wait ~1.2s for auto-shutdown)\n");

    let demo_timer = async {
        sleep(Duration::from_millis(1200)).await;
        println!("\nDemo timer reached - initiating graceful shutdown...");
    };

    tokio::select! {
        res = cano::scheduler::shutdown_signal() => {
            res?;
            println!("\n\nShutdown signal received - draining in-flight workflows...");
        }
        _ = demo_timer => {
            println!("Draining in-flight workflows...");
        }
    }
    running.stop().await?;

    println!("\nShutdown complete!");
    Ok(())
}
