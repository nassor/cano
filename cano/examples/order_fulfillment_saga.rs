#![cfg(feature = "store-redb")]
//! # Order Fulfillment Saga — End-to-End Durable Production Pattern
//!
//! Run with: `cargo run --example order_fulfillment_saga --features store-redb`
//!
//! Combines Cano's durability and saga primitives in one order-processing pipeline:
//!
//! - [`DurableBlackboard`] carrying order state across pauses and restarts.
//! - [`SubWorkflow`] running a fraud-check child workflow with its own state enum.
//! - [`#[saga::task]`](cano::saga::task) steps with `compensate_config` retry policies.
//! - Crashed rollback recovery (`RunStatus::Compensating` → [`Workflow::resume_from`]).
//! - [`#[task::suspend]`](cano::task::suspend) approval gate with `deadline`, `on_timeout`,
//!   and [`Workflow::sweep_expired`].
//! - [`Workflow::with_checkpoint_metadata`], [`Workflow::inspect_run`],
//!   [`CheckpointStore::list_runs`], [`Workflow::with_retain_completed_checkpoints`], and
//!   [`CheckpointStore::prune_older_than`].
//!
//! Workflow shape:
//!
//! ```text
//!   ReserveInventory ──► FraudCheck (SubWorkflow) ──► ManagerApproval (Suspend)
//!                                                         │             │
//!                                                   (approved)     (deadline)
//!                                                         ▼             ▼
//!                                                   ChargePayment   ExpiredCancel
//!                                                         │
//!                                                         ▼
//!                                                     Fulfilled
//! ```

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use cano::RedbStore;
use cano::prelude::*;
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Child workflow: fraud screening
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum FraudState {
    Score,
    Clear,
    Flagged,
}

struct FraudScoreTask;

#[task(state = FraudState)]
impl FraudScoreTask {
    async fn run(&self, res: &Resources) -> Result<FraudState, CanoError> {
        let board = res.get::<DurableBlackboard>()?;
        let amount_cents: u64 = board.get("amount_cents")?;
        let risk_score = if amount_cents > 50_000 { 75u32 } else { 15u32 };
        board.put("risk_score", &risk_score)?;
        println!("  [fraud child] amount={amount_cents}c -> risk_score={risk_score}");
        if risk_score >= 50 {
            Ok(FraudState::Flagged)
        } else {
            Ok(FraudState::Clear)
        }
    }
}

// ---------------------------------------------------------------------------
// Parent workflow: order fulfillment
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum OrderState {
    Reserve,
    FraudCheck,
    Approval,
    Charge,
    Fulfilled,
    ExpiredCancel,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum ApprovalDecision {
    Approve,
    Reject { reason: String },
}

#[derive(Debug, Serialize, Deserialize)]
struct InventoryHold {
    order_id: String,
    sku: String,
    qty: u32,
}

/// Fault switches simulating payment declines and a flaky warehouse release API.
#[derive(Clone, Default)]
struct SimEnv {
    decline_charge: Arc<AtomicBool>,
    release_gateway_down: Arc<AtomicBool>,
    release_attempts: Arc<AtomicU32>,
}

#[resource]
impl Resource for SimEnv {}

struct ReserveInventory;

#[saga::task(state = OrderState)]
impl ReserveInventory {
    type Output = InventoryHold;

    fn compensate_config(&self) -> TaskConfig {
        TaskConfig::new().with_fixed_retry(1, Duration::from_millis(5))
    }

    async fn run(&self, res: &Resources) -> Result<(OrderState, InventoryHold), CanoError> {
        let board = res.get::<DurableBlackboard>()?;
        let order_id: String = board.get("order_id")?;
        let hold = InventoryHold {
            order_id: order_id.clone(),
            sku: "LAPTOP-PRO".into(),
            qty: 1,
        };
        board.put("hold_sku", &hold.sku)?;
        println!(
            "reserve   : held {} x {} for {order_id}",
            hold.qty, hold.sku
        );
        Ok((OrderState::FraudCheck, hold))
    }

    async fn compensate(&self, res: &Resources, hold: InventoryHold) -> Result<(), CanoError> {
        let env = res.get::<SimEnv>()?;
        let attempt = env.release_attempts.fetch_add(1, Ordering::SeqCst) + 1;
        if env.release_gateway_down.load(Ordering::SeqCst) {
            println!(
                "reserve   : release attempt {attempt} failed for {} (warehouse unreachable)",
                hold.order_id
            );
            return Err(CanoError::task_execution("warehouse api unreachable"));
        }
        println!(
            "reserve   : released {} x {} for {} on attempt {attempt} (rollback)",
            hold.qty, hold.sku, hold.order_id
        );
        Ok(())
    }
}

struct ManagerApproval {
    deadline: Duration,
}

#[task::suspend(state = OrderState)]
impl ManagerApproval {
    fn deadline(&self, _res: &Resources) -> Option<Duration> {
        Some(self.deadline)
    }

    async fn on_timeout(&self, res: &Resources) -> Result<OrderState, CanoError> {
        let order_id: String = res.get::<DurableBlackboard>()?.get("order_id")?;
        println!("approval  : deadline expired for {order_id} — cancelling");
        Ok(OrderState::ExpiredCancel)
    }

    async fn suspend(&self, res: &Resources) -> Result<(), CanoError> {
        let board = res.get::<DurableBlackboard>()?;
        let order_id: String = board.get("order_id")?;
        let risk: u32 = board.get("risk_score")?;
        println!("approval  : parked {order_id} for manager review (risk_score={risk})");
        Ok(())
    }

    async fn resume(
        &self,
        _res: &Resources,
        decision: ApprovalDecision,
    ) -> Result<OrderState, CanoError> {
        match decision {
            ApprovalDecision::Approve => {
                println!("approval  : approved — proceeding to charge");
                Ok(OrderState::Charge)
            }
            ApprovalDecision::Reject { reason } => Err(CanoError::permanent(
                CanoError::task_execution(format!("order rejected: {reason}")),
            )),
        }
    }
}

struct ChargePayment;

#[task(state = OrderState)]
impl ChargePayment {
    async fn run(&self, res: &Resources) -> Result<OrderState, CanoError> {
        let env = res.get::<SimEnv>()?;
        let board = res.get::<DurableBlackboard>()?;
        let order_id: String = board.get("order_id")?;
        if env.decline_charge.load(Ordering::SeqCst) {
            println!("charge    : card declined for {order_id} — triggering saga rollback");
            return Err(CanoError::permanent(CanoError::task_execution(
                "card declined",
            )));
        }
        println!("charge    : captured payment for {order_id}");
        Ok(OrderState::Fulfilled)
    }
}

fn build_order_workflow(
    env: SimEnv,
    store: Arc<RedbStore>,
    run_id: &str,
    approval_deadline: Duration,
    retain_completed: bool,
) -> (Workflow<OrderState>, DurableBlackboard) {
    let fraud_child = Arc::new(
        Workflow::bare()
            .register(FraudState::Score, FraudScoreTask)
            .add_exit_states([FraudState::Clear, FraudState::Flagged]),
    );
    let fraud_step = SubWorkflow::new(fraud_child, FraudState::Score, |exit| match exit {
        FraudState::Clear => Ok(OrderState::Charge),
        FraudState::Flagged => Ok(OrderState::Approval),
        other => Err(CanoError::workflow(format!(
            "unexpected fraud exit: {other:?}"
        ))),
    })
    .with_name("fraud_check");

    let board = DurableBlackboard::new();
    let wf = Workflow::new(Resources::new().insert(env).insert(board.clone()))
        .register(OrderState::Reserve, ReserveInventory)
        .register(OrderState::FraudCheck, fraud_step)
        .register(
            OrderState::Approval,
            ManagerApproval {
                deadline: approval_deadline,
            },
        )
        .register(OrderState::Charge, ChargePayment)
        .add_exit_states([OrderState::Fulfilled, OrderState::ExpiredCancel])
        .with_checkpoint_store(store)
        .with_workflow_id(run_id)
        .with_checkpoint_metadata("service", "orders")
        .with_checkpoint_metadata("region", "us-east-1")
        .with_retain_completed_checkpoints(retain_completed);
    (wf, board)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let store = Arc::new(RedbStore::new(dir.path().join("orders.redb"))?);

    // -----------------------------------------------------------------------
    // Scenario 1: High-value order -> fraud flagged -> parks -> approved ->
    // payment declined -> warehouse rollback fails & resumes cleanly.
    // -----------------------------------------------------------------------
    println!("=== Scenario 1: Approval + Failed Rollback Recovery ===");
    let env = SimEnv::default();
    env.decline_charge.store(true, Ordering::SeqCst);
    env.release_gateway_down.store(true, Ordering::SeqCst);

    let wf1_id = "order-1001";
    let (wf1, board1) = build_order_workflow(
        env.clone(),
        store.clone(),
        wf1_id,
        Duration::from_secs(60),
        false,
    );
    board1.put("order_id", &wf1_id)?;
    board1.put("amount_cents", &75_000u64)?;

    let parked = wf1.orchestrate(OrderState::Reserve).await?;
    assert_eq!(parked, OrderState::Approval);

    let info = wf1.inspect_run(wf1_id).await?.expect("parked run exists");
    let rows = store.load_run(wf1_id).await?;
    println!(
        "  inspect_run({wf1_id}): status={:?}, metadata={:?}",
        info.status,
        rows.first().map(|r| &r.metadata)
    );
    assert_eq!(info.status, RunStatus::Suspended);

    // Rebuild workflow to prove DurableBlackboard carried order_id/risk_score.
    let (wf1_resume, _) = build_order_workflow(
        env.clone(),
        store.clone(),
        wf1_id,
        Duration::from_secs(60),
        false,
    );
    let err = wf1_resume
        .resume_with(wf1_id, &ApprovalDecision::Approve)
        .await
        .unwrap_err();
    println!("  resume_with returned: {err}");
    assert!(matches!(err, CanoError::CompensationFailed { .. }));
    assert_eq!(env.release_attempts.load(Ordering::SeqCst), 2);

    let info = wf1_resume
        .inspect_run(wf1_id)
        .await?
        .expect("compensating run exists");
    assert_eq!(info.status, RunStatus::Compensating);
    println!("  inspect_run({wf1_id}): status={:?}", info.status);

    // Warehouse recovers; resume_from completes rollback and clears log.
    env.release_gateway_down.store(false, Ordering::SeqCst);
    let err2 = wf1_resume.resume_from(wf1_id).await.unwrap_err();
    println!("  final rollback error: {err2}");
    assert!(store.load_run(wf1_id).await?.is_empty());

    // -----------------------------------------------------------------------
    // Scenario 2: Approval deadline expires -> sweep_expired drives on_timeout.
    // -----------------------------------------------------------------------
    println!("\n=== Scenario 2: Suspend Expiration Sweep ===");
    let wf2_id = "order-1002";
    let (wf2, board2) = build_order_workflow(
        SimEnv::default(),
        store.clone(),
        wf2_id,
        Duration::from_millis(40),
        false,
    );
    board2.put("order_id", &wf2_id)?;
    board2.put("amount_cents", &90_000u64)?;
    assert_eq!(
        wf2.orchestrate(OrderState::Reserve).await?,
        OrderState::Approval
    );

    tokio::time::sleep(Duration::from_millis(70)).await;
    let swept = wf2.sweep_expired().await?;
    println!("  sweep_expired: {swept:?}");
    assert_eq!(swept.len(), 1);
    assert_eq!(swept[0].1.as_ref().unwrap(), &OrderState::ExpiredCancel);

    // -----------------------------------------------------------------------
    // Scenario 3: Low-value order clears fraud -> retains completed log -> prune.
    // -----------------------------------------------------------------------
    println!("\n=== Scenario 3: Retained Checkpoint Listing & Pruning ===");
    let wf3_id = "order-1003";
    let (wf3, board3) = build_order_workflow(
        SimEnv::default(),
        store.clone(),
        wf3_id,
        Duration::from_secs(60),
        true,
    );
    board3.put("order_id", &wf3_id)?;
    board3.put("amount_cents", &12_000u64)?;
    assert_eq!(
        wf3.orchestrate(OrderState::Reserve).await?,
        OrderState::Fulfilled
    );

    let runs = store.list_runs(&RunFilter::new()).await?;
    println!("  list_runs found {} run(s):", runs.len());
    for r in &runs {
        println!(
            "    id={} status={:?} last_state={} rows={}",
            r.workflow_id, r.status, r.last_state, r.row_count
        );
    }
    assert_eq!(runs.len(), 1);

    let pruned = store.prune_older_than(u64::MAX).await?;
    println!("  prune_older_than(u64::MAX) removed {pruned} run(s)");
    assert_eq!(pruned, 1);

    println!("\n=== Done ===");
    Ok(())
}
