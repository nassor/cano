#![cfg(feature = "scheduler")]
//! # Scheduler Scheduling Modes Example
//!
//! Demonstrates all five scheduling modes in one fast run (~2.5s total):
//!
//! 1. **`every`** — recurring fixed-interval flow (`heartbeat`).
//! 2. **`cron`** — UTC cron schedule (`utc_sweep`).
//! 3. **`cron_tz`** — timezone-aware cron schedule (`ny_report`).
//! 4. **`once_at`** — one-shot scheduled run (`bootstrap`).
//! 5. **`manual`** — triggered on demand via [`RunningScheduler::trigger`].
//!
//! Run with:
//! ```bash
//! cargo run --example scheduler_scheduling --features scheduler
//! ```

use cano::prelude::*;
use chrono::{Duration as ChronoDuration, FixedOffset, Utc};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use tokio::time::{Duration, sleep};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Step {
    Run,
    Done,
}

#[derive(Clone, Default)]
struct RunCounter(Arc<AtomicU32>);

#[resource]
impl Resource for RunCounter {}

#[derive(Clone)]
struct LabelledTask {
    label: &'static str,
    counter: RunCounter,
}

#[task(state = Step)]
impl LabelledTask {
    async fn run(&self) -> Result<Step, CanoError> {
        let n = self.counter.0.fetch_add(1, Ordering::SeqCst) + 1;
        println!("  [{}] run #{n}", self.label);
        sleep(Duration::from_millis(20)).await;
        Ok(Step::Done)
    }
}

fn make_flow(label: &'static str, counter: RunCounter) -> Workflow<Step> {
    Workflow::bare()
        .register(Step::Run, LabelledTask { label, counter })
        .add_exit_state(Step::Done)
}

#[tokio::main]
async fn main() -> CanoResult<()> {
    println!("=== Scheduler Scheduling Modes ===\n");

    let heartbeat = RunCounter::default();
    let bootstrap = RunCounter::default();
    let manual = RunCounter::default();
    let utc_cron = RunCounter::default();
    let ny_cron = RunCounter::default();

    let run_at = Utc::now() + ChronoDuration::milliseconds(250);

    let est = FixedOffset::west_opt(5 * 3600).expect("valid UTC-5 offset");
    let running = Scheduler::new()
        .every(
            "heartbeat",
            make_flow("every 300ms", heartbeat.clone()),
            Step::Run,
            Duration::from_millis(300),
        )
        .cron(
            "utc_sweep",
            make_flow("cron UTC", utc_cron),
            Step::Run,
            "0 * * * * *",
        )
        .cron_tz(
            "ny_report",
            make_flow("cron UTC-5", ny_cron),
            Step::Run,
            "0 0 9 * * *",
            est,
        )
        .once_at(
            "bootstrap",
            make_flow("once_at +250ms", bootstrap.clone()),
            Step::Run,
            run_at,
        )
        .manual(
            "manual_migration",
            make_flow("manual", manual.clone()),
            Step::Run,
        )
        .start()
        .await?;

    println!("Configured 5 flows: every, cron, cron_tz, once_at, manual");
    running.trigger("manual_migration").await?;
    sleep(Duration::from_millis(1200)).await;

    println!("\nFlow statuses:");
    for info in running.list() {
        println!(
            "  {:<18} status={:?} runs={}",
            info.id, info.status, info.run_count
        );
    }

    running.stop().await?;

    assert!(heartbeat.0.load(Ordering::SeqCst) >= 2);
    assert_eq!(bootstrap.0.load(Ordering::SeqCst), 1);
    assert_eq!(manual.0.load(Ordering::SeqCst), 1);

    println!("\n=== Done ===");
    Ok(())
}
