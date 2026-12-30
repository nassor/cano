//! # SteppedTask — Resumable-Iterative Processing Model
//!
//! Run with: `cargo run --example stepped_task`
//!
//! Demonstrates [`SteppedTask`] cursor persistence with a [`RedbStore`] attached.
//! A `Crunch` state processes items in discrete steps; each `StepOutcome::More` persists
//! the cursor as a [`RowKind::StepCursor`] row. On run 1 the task simulates a crash after
//! item 4 of 8; [`Workflow::resume_from`] reloads the saved cursor and finishes items 5..=8
//! without redoing the first half.
//!
//! Workflow shape:
//!
//! ```text
//!   Crunch ──(step loop, crash at 4/8)──► resume_from (5..=8) ──► Report ──► Done
//! ```

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use cano::RedbStore;
use cano::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Stage {
    Crunch,
    Report,
    Done,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Progress {
    processed: u32,
    total: u32,
}

#[derive(Clone, Default)]
struct CrashSwitch {
    crash_at_midpoint: Arc<AtomicBool>,
}

#[resource]
impl Resource for CrashSwitch {}

struct Cruncher {
    total: u32,
}

#[task::stepped(state = Stage)]
impl Cruncher {
    async fn step(
        &self,
        res: &Resources,
        cursor: Option<Progress>,
    ) -> Result<StepOutcome<Progress, Stage>, CanoError> {
        let p = cursor.unwrap_or(Progress {
            processed: 0,
            total: self.total,
        });

        let switch = res.get::<CrashSwitch>()?;
        if p.processed == p.total / 2 && switch.crash_at_midpoint.swap(false, Ordering::SeqCst) {
            println!(
                "crunch  : simulated crash before item {}/{} (cursor persisted at {})",
                p.processed + 1,
                p.total,
                p.processed
            );
            return Err(CanoError::task_execution("simulated mid-loop crash"));
        }

        let next = Progress {
            processed: p.processed + 1,
            total: p.total,
        };
        println!("crunch  : item {}/{} processed", next.processed, next.total);

        if next.processed >= next.total {
            Ok(StepOutcome::Done(Stage::Report))
        } else {
            Ok(StepOutcome::More(next))
        }
    }
}

struct Reporter {
    total: u32,
}

#[task(state = Stage)]
impl Reporter {
    async fn run(&self) -> Result<Stage, CanoError> {
        println!(
            "report  : all {} items processed — transitioning to Done",
            self.total
        );
        Ok(Stage::Done)
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    const TOTAL: u32 = 8;
    let run_id = "stepped-demo";

    let dir = tempfile::tempdir()?;
    let checkpoint_store = Arc::new(RedbStore::new(dir.path().join("stepped.redb"))?);
    let switch = CrashSwitch::default();
    switch.crash_at_midpoint.store(true, Ordering::SeqCst);

    println!("=== stepped_task example ({TOTAL} items) ===\n");

    let workflow = Workflow::new(Resources::new().insert(switch))
        .register(Stage::Crunch, Cruncher { total: TOTAL })
        .register(Stage::Report, Reporter { total: TOTAL })
        .add_exit_state(Stage::Done)
        .with_checkpoint_store(checkpoint_store.clone())
        .with_workflow_id(run_id);

    // Run 1: processes items 1..=4, persists StepCursor(4), then crashes before item 5.
    let err = workflow.orchestrate(Stage::Crunch).await.unwrap_err();
    println!("run 1 stopped: {err}");

    let rows = checkpoint_store.load_run(run_id).await?;
    let cursor_rows = rows
        .iter()
        .filter(|r| r.kind == RowKind::StepCursor)
        .count();
    println!(
        "checkpoint log: {} row(s), {cursor_rows} StepCursor row(s)\n",
        rows.len()
    );
    assert!(cursor_rows > 0);

    // Run 2: resume_from reloads the last StepCursor and finishes items 5..=8.
    let result = workflow.resume_from(run_id).await?;
    assert_eq!(result, Stage::Done);
    println!("\ncompleted at {result:?}");

    let rows = checkpoint_store.load_run(run_id).await?;
    println!(
        "checkpoint log after successful run: {} row(s) (cleared on success)",
        rows.len()
    );
    assert!(rows.is_empty());

    Ok(())
}
