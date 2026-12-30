//! # TimerTask — Wait-Then-Transition Processing Model
//!
//! Run with: `cargo run --example timer_task`
//!
//! Demonstrates [`TimerTask`] with both a relative delay (`TimerOutcome::Duration`) and a
//! durable wall-clock deadline (`TimerOutcome::UntilUnixMillis`) backed by [`RedbStore`].
//!
//! When a checkpoint store is attached and `wait()` returns a wall-clock deadline
//! (`TimerOutcome::UntilUnixMillis` or `TimerOutcome::until_utc`), the engine writes a
//! `RowKind::TimerDeadline` row. If the process crashes while waiting or inside `after_wait`,
//! [`Workflow::resume_from`] reuses the persisted deadline instead of restarting the wait.
//!
//! Workflow shape:
//!
//! ```text
//!   CoolDown ──(duration 40ms)──► ScheduledWait ──(wall-clock 120ms)──► Process ──► Done
//! ```

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cano::RedbStore;
use cano::prelude::*;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Step {
    CoolDown,
    ScheduledWait,
    Process,
    Done,
}

#[derive(Clone, Default)]
struct CrashSwitch {
    crash_after_wait: Arc<AtomicBool>,
    wait_calls: Arc<AtomicU32>,
}

#[resource]
impl Resource for CrashSwitch {}

/// Relative delay: sleeps once for `delay` (not persisted across crashes).
struct CoolDown {
    delay: Duration,
}

#[task::timer(state = Step)]
impl CoolDown {
    async fn wait(&self, _res: &Resources) -> Result<TimerOutcome, CanoError> {
        println!(
            "cool down      : sleeping {:?} (TimerOutcome::Duration)",
            self.delay
        );
        Ok(TimerOutcome::Duration(self.delay))
    }

    async fn after_wait(&self, _res: &Resources) -> Result<Step, CanoError> {
        println!("cool down      : elapsed");
        Ok(Step::ScheduledWait)
    }
}

/// Durable wall-clock wait: persists a `TimerDeadline` row so resume skips already-elapsed time.
struct ScheduledWait {
    delay: Duration,
}

#[task::timer(state = Step)]
impl ScheduledWait {
    async fn wait(&self, res: &Resources) -> Result<TimerOutcome, CanoError> {
        let calls = res
            .get::<CrashSwitch>()?
            .wait_calls
            .fetch_add(1, Ordering::SeqCst)
            + 1;
        let deadline_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .saturating_add(self.delay)
            .as_millis() as u64;
        println!("scheduled wait : wait() call #{calls} returning UntilUnixMillis({deadline_ms})");
        Ok(TimerOutcome::UntilUnixMillis(deadline_ms))
    }

    async fn after_wait(&self, res: &Resources) -> Result<Step, CanoError> {
        let switch = res.get::<CrashSwitch>()?;
        if switch.crash_after_wait.swap(false, Ordering::SeqCst) {
            println!("scheduled wait : simulated crash in after_wait() after deadline elapsed");
            return Err(CanoError::task_execution("simulated crash after wait"));
        }
        println!("scheduled wait : deadline elapsed — continuing");
        Ok(Step::Process)
    }
}

struct Process;

#[task(state = Step)]
impl Process {
    async fn run(&self) -> Result<Step, CanoError> {
        println!("process        : handling work after the timer fired");
        Ok(Step::Done)
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let store = Arc::new(RedbStore::new(dir.path().join("timer.redb"))?);
    let run_id = "timer-demo";

    let switch = CrashSwitch::default();
    switch.crash_after_wait.store(true, Ordering::SeqCst);

    let workflow = Workflow::new(Resources::new().insert(switch.clone()))
        .register(
            Step::CoolDown,
            CoolDown {
                delay: Duration::from_millis(40),
            },
        )
        .register(
            Step::ScheduledWait,
            ScheduledWait {
                delay: Duration::from_millis(120),
            },
        )
        .register(Step::Process, Process)
        .add_exit_state(Step::Done)
        .with_checkpoint_store(store.clone())
        .with_workflow_id(run_id);

    println!("=== timer_task example ===\n");

    // Run 1: waits 40ms + 120ms, persists TimerDeadline, then crashes in after_wait.
    let err = workflow.orchestrate(Step::CoolDown).await.unwrap_err();
    println!("run 1 stopped  : {err}");

    let rows = store.load_run(run_id).await?;
    let has_deadline = rows.iter().any(|r| r.kind == RowKind::TimerDeadline);
    println!(
        "checkpoint log : {} row(s), has TimerDeadline={has_deadline}",
        rows.len()
    );
    assert!(has_deadline);

    // Run 2: resumes directly with the persisted deadline — wait() is NOT called again
    // and the elapsed deadline fires immediately.
    let t0 = Instant::now();
    let result = workflow.resume_from(run_id).await?;
    let resume_elapsed = t0.elapsed();
    assert_eq!(result, Step::Done);
    assert_eq!(switch.wait_calls.load(Ordering::SeqCst), 1);

    println!(
        "\nrun 2 completed at {result:?} in {resume_elapsed:?} (wait() called {} time total)",
        switch.wait_calls.load(Ordering::SeqCst)
    );
    assert!(store.load_run(run_id).await?.is_empty());

    Ok(())
}
