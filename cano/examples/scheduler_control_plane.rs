#![cfg(all(feature = "scheduler", feature = "store-redb"))]
//! # Scheduler Control Plane — Multi-Flow Cluster Operations
//!
//! Run with: `cargo run --example scheduler_control_plane --features scheduler,store-redb`
//!
//! Starts two scheduler instances sharing one [`RedbStore`] and drives runtime
//! control-plane operations across flows with distinct state enums:
//!
//! - `cron_tz`, `once_at`, and `manual` static schedules.
//! - [`RunningScheduler::trigger_with`] carrying [`RunOptions::with_metadata`].
//! - [`RunningScheduler::pause_flow`] and [`RunningScheduler::resume_flow`].
//! - Dynamic [`RunningScheduler::add_every`], [`RunningScheduler::add_once_at`], and
//!   [`RunningScheduler::remove_flow`].
//! - Runtime [`RunningScheduler::set_backoff`].
//! - Cluster-wide [`RunningScheduler::cancel_flow_cluster`].

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use cano::prelude::*;
use chrono::{Duration as ChronoDuration, FixedOffset, Utc};
use tokio::time::sleep;

// Distinct state enums proving one scheduler hosts heterogeneous workflows.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ReportState {
    Build,
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum JobState {
    Run,
    Done,
}

struct ReportTask {
    runs: Arc<AtomicU32>,
}

#[task(state = ReportState)]
impl ReportTask {
    async fn run(&self, res: &Resources) -> Result<ReportState, CanoError> {
        let n = self.runs.fetch_add(1, Ordering::SeqCst) + 1;
        let requested_by = res
            .run_context()
            .and_then(|c| c.metadata().get("requested_by").cloned())
            .unwrap_or_else(|| "schedule".into());
        println!("  [report] run #{n} (requested_by={requested_by})");
        Ok(ReportState::Done)
    }
}

struct LongCancelableJob {
    started: Arc<AtomicBool>,
    completed: Arc<AtomicBool>,
}

#[task(state = JobState)]
impl LongCancelableJob {
    async fn run(&self) -> Result<JobState, CanoError> {
        self.started.store(true, Ordering::SeqCst);
        println!("  [long_job] started — waiting for cluster cancel");
        sleep(Duration::from_secs(5)).await;
        self.completed.store(true, Ordering::SeqCst);
        Ok(JobState::Done)
    }
}

struct TickTask {
    runs: Arc<AtomicU32>,
}

#[task(state = JobState)]
impl TickTask {
    async fn run(&self) -> Result<JobState, CanoError> {
        let n = self.runs.fetch_add(1, Ordering::SeqCst) + 1;
        println!("  [dynamic_tick] run #{n}");
        Ok(JobState::Done)
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("=== Scheduler Control Plane ===\n");

    let dir = tempfile::tempdir()?;
    let store = Arc::new(RedbStore::new(dir.path().join("control_plane.redb"))?);

    let report_runs = Arc::new(AtomicU32::new(0));
    let long_started = Arc::new(AtomicBool::new(false));
    let long_completed = Arc::new(AtomicBool::new(false));
    let once_runs = Arc::new(AtomicU32::new(0));
    let dyn_ticks = Arc::new(AtomicU32::new(0));

    let make_node = |id: &str| {
        let report_wf = Workflow::bare()
            .register(
                ReportState::Build,
                ReportTask {
                    runs: report_runs.clone(),
                },
            )
            .add_exit_state(ReportState::Done);
        let long_wf = Workflow::bare()
            .register(
                JobState::Run,
                LongCancelableJob {
                    started: long_started.clone(),
                    completed: long_completed.clone(),
                },
            )
            .add_exit_state(JobState::Done);
        let cron_wf = Workflow::bare()
            .register(
                ReportState::Build,
                ReportTask {
                    runs: Arc::new(AtomicU32::new(0)),
                },
            )
            .add_exit_state(ReportState::Done);
        let once_wf = Workflow::bare()
            .register(
                JobState::Run,
                TickTask {
                    runs: once_runs.clone(),
                },
            )
            .add_exit_state(JobState::Done);

        let est = FixedOffset::west_opt(5 * 3600).expect("valid UTC-5 offset");
        Scheduler::new()
            .manual("report", report_wf, ReportState::Build)
            .manual("long_job", long_wf, JobState::Run)
            .cron_tz("ny_daily", cron_wf, ReportState::Build, "0 0 8 * * *", est)
            .once_at(
                "bootstrap",
                once_wf,
                JobState::Run,
                Utc::now() + ChronoDuration::milliseconds(150),
            )
            .with_store(store.clone())
            .with_lease_ttl(Duration::from_secs(5))
            .with_instance_id(id)
    };

    let node_a = make_node("node-a").start().await?;
    let node_b = make_node("node-b").start().await?;

    // 1. Trigger with metadata
    node_a
        .trigger_with(
            "report",
            RunOptions::new().with_metadata("requested_by", "ops-cli"),
        )
        .await?;
    node_a.wait_idle("report").await;

    // 2. Pause & resume flow + runtime set_backoff
    node_a.pause_flow("report").await?;
    assert!(node_a.trigger("report").await.is_err());
    node_a.set_backoff(
        "report",
        BackoffPolicy {
            initial: Duration::from_millis(100),
            multiplier: 2.0,
            max_delay: Duration::from_secs(1),
            jitter: 0.0,
            streak_limit: Some(5),
        },
    )?;
    node_a.resume_flow("report").await?;
    node_a.trigger("report").await?;
    node_a.wait_idle("report").await;
    assert_eq!(report_runs.load(Ordering::SeqCst), 2);

    // 3. Dynamic add_every, add_once_at, and remove_flow
    let dyn_every_wf = Workflow::bare()
        .register(
            JobState::Run,
            TickTask {
                runs: dyn_ticks.clone(),
            },
        )
        .add_exit_state(JobState::Done);
    node_a
        .add_every(
            "dyn_tick",
            dyn_every_wf,
            JobState::Run,
            Duration::from_millis(120),
        )
        .await?;
    let dyn_once_runs = Arc::new(AtomicU32::new(0));
    let dyn_once_wf = Workflow::bare()
        .register(
            JobState::Run,
            TickTask {
                runs: dyn_once_runs.clone(),
            },
        )
        .add_exit_state(JobState::Done);
    node_a
        .add_once_at(
            "dyn_once",
            dyn_once_wf,
            JobState::Run,
            Utc::now() + ChronoDuration::milliseconds(80),
        )
        .await?;
    sleep(Duration::from_millis(320)).await;
    node_a.remove_flow("dyn_tick").await?;
    assert!(dyn_ticks.load(Ordering::SeqCst) >= 1);
    assert_eq!(dyn_once_runs.load(Ordering::SeqCst), 1);

    // 4. Cluster-wide cancel: node-a runs long_job, node-b cancels it!
    node_a.trigger("long_job").await?;
    for _ in 0..50 {
        if long_started.load(Ordering::SeqCst) {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
    assert!(long_started.load(Ordering::SeqCst));
    let t0 = std::time::Instant::now();
    let cancelled = node_b.cancel_flow_cluster("long_job").await?;
    println!("  node-b cancel_flow_cluster(\"long_job\") -> {cancelled}");
    node_a.wait_idle("long_job").await;
    assert!(cancelled);
    assert!(
        t0.elapsed() < Duration::from_secs(3),
        "cluster cancel must abort promptly"
    );
    assert!(!long_completed.load(Ordering::SeqCst));

    node_a.stop().await?;
    node_b.stop().await?;

    assert_eq!(once_runs.load(Ordering::SeqCst), 1);
    println!("\n=== Done ===");
    Ok(())
}
