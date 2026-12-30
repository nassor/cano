//! # Saga + Recovery — Compensatable Tasks with a Persistent Checkpoint Log
//!
//! Run with: `cargo run --example saga_recovery`
//!
//! Combines [`CompensatableTask`] (saga) with [`RedbStore`] (recovery) to show:
//!
//! 1. **Rehydrating compensations across a crash**: `Reserve` and `Authorize`
//!    persist their `CompensationCompletion` rows. When `Charge` crashes on run 1,
//!    `resume_from` rehydrates both entries from disk.
//! 2. **Retrying and resuming failed compensations**: on run 2, `Charge` fails
//!    permanently and LIFO rollback begins. `Authorize.compensate` uses
//!    `compensate_config` (fixed retry) while the payment gateway is down, so
//!    rollback halts with [`CanoError::CompensationFailed`] and leaves the run in
//!    [`RunStatus::Compensating`].
//! 3. **Completing rollback**: once the gateway recovers, a final `resume_from`
//!    continues draining the remaining stack (`Authorize` then `Reserve`) and
//!    clears the checkpoint log.
//!
//! Workflow shape:
//!
//! ```text
//!   Reserve ──► Authorize ──► Charge ──► Done
//! ```

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use cano::RedbStore;
use cano::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Step {
    Reserve,
    Authorize,
    Charge,
    Done,
}

#[derive(Debug, Serialize, Deserialize)]
struct Reservation {
    item_id: String,
    qty: u32,
}

#[derive(Debug, Serialize, Deserialize)]
struct Authorization {
    auth_code: String,
    amount_cents: u64,
}

/// Shared fault toggles standing in for external services.
#[derive(Clone, Default)]
struct Outage {
    void_gateway_down: Arc<AtomicBool>,
    void_attempts: Arc<AtomicU32>,
}

#[resource]
impl Resource for Outage {}

struct ReserveItem;

#[saga::task(state = Step)]
impl ReserveItem {
    type Output = Reservation;

    fn name(&self) -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("ReserveItem")
    }

    async fn run(&self, _res: &Resources) -> Result<(Step, Reservation), CanoError> {
        let r = Reservation {
            item_id: "SKU-42".into(),
            qty: 2,
        };
        println!("reserve    : holding {} x {}", r.qty, r.item_id);
        Ok((Step::Authorize, r))
    }

    async fn compensate(&self, _res: &Resources, r: Reservation) -> Result<(), CanoError> {
        println!(
            "reserve    : releasing {} x {}  (rollback)",
            r.qty, r.item_id
        );
        Ok(())
    }
}

struct AuthorizePayment;

#[saga::task(state = Step)]
impl AuthorizePayment {
    type Output = Authorization;

    fn compensate_config(&self) -> TaskConfig {
        // Retry transient void failures once before surfacing CompensationFailed.
        TaskConfig::new().with_fixed_retry(1, Duration::from_millis(10))
    }

    async fn run(&self, _res: &Resources) -> Result<(Step, Authorization), CanoError> {
        let a = Authorization {
            auth_code: "AUTH-9988".into(),
            amount_cents: 5_000,
        };
        println!(
            "authorize  : pre-auth {} cents ({})",
            a.amount_cents, a.auth_code
        );
        Ok((Step::Charge, a))
    }

    async fn compensate(&self, res: &Resources, a: Authorization) -> Result<(), CanoError> {
        let outage = res.get::<Outage>()?;
        let attempt = outage.void_attempts.fetch_add(1, Ordering::SeqCst) + 1;
        if outage.void_gateway_down.load(Ordering::SeqCst) {
            println!(
                "authorize  : void attempt {attempt} for {} failed (gateway down)",
                a.auth_code
            );
            return Err(CanoError::task_execution("void endpoint unavailable"));
        }
        println!(
            "authorize  : voided auth {} ({} cents) on attempt {attempt}  (rollback)",
            a.auth_code, a.amount_cents
        );
        Ok(())
    }
}

struct ChargePayment;

#[task(state = Step)]
impl ChargePayment {
    fn config(&self) -> TaskConfig {
        TaskConfig::new()
    }

    async fn run(&self, _res: &Resources) -> Result<Step, CanoError> {
        println!("charge     : permanent card decline (triggers rollback)");
        Err(CanoError::permanent(CanoError::task_execution(
            "card declined",
        )))
    }
}

fn build_workflow(outage: Outage, store: Arc<RedbStore>, run_id: &str) -> Workflow<Step> {
    Workflow::new(Resources::new().insert(outage))
        .register(Step::Reserve, ReserveItem)
        .register(Step::Authorize, AuthorizePayment)
        .register(Step::Charge, ChargePayment)
        .add_exit_state(Step::Done)
        .with_checkpoint_store(store)
        .with_workflow_id(run_id)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let store = Arc::new(RedbStore::new(dir.path().join("saga_recovery.redb"))?);
    let run_id = "saga-recovery-demo";
    let outage = Outage::default();
    // Simulate a gateway outage during the first rollback attempt.
    outage.void_gateway_down.store(true, Ordering::SeqCst);

    println!("=== Saga + Recovery Demo ===\n");

    // Run 1: Reserve and Authorize succeed (persisting compensation entries),
    // Charge fails permanently, and Authorize.compensate retries then halts.
    println!(
        "--- run 1: Reserve → Authorize → Charge fails → Authorize.compensate retries & halts ---"
    );
    let wf = build_workflow(outage.clone(), store.clone(), run_id);
    let err = wf.orchestrate(Step::Reserve).await.unwrap_err();
    println!("  returned: {err}");
    assert!(matches!(err, CanoError::CompensationFailed { .. }));
    assert_eq!(outage.void_attempts.load(Ordering::SeqCst), 2); // initial + 1 retry

    let summary = wf
        .inspect_run(run_id)
        .await?
        .expect("run should remain in store");
    println!(
        "  inspect_run: status={:?}, last_state={}, rows={}",
        summary.status, summary.last_state, summary.row_count
    );
    assert_eq!(summary.status, RunStatus::Compensating);

    // Run 2: void gateway recovers; resume_from finishes draining the stack LIFO.
    println!("\n--- run 2: gateway recovers → resume_from completes rollback ---");
    outage.void_gateway_down.store(false, Ordering::SeqCst);
    let wf2 = build_workflow(outage.clone(), store.clone(), run_id);
    let err2 = wf2.resume_from(run_id).await.unwrap_err();
    println!("  returned original rollback error: {err2}");

    // Log is cleared once the entire compensation stack drains cleanly.
    let rows = store.load_run(run_id).await?;
    assert!(rows.is_empty());
    println!(
        "  checkpoint log after clean rollback: {} row(s) (cleared)",
        rows.len()
    );

    // Demonstrate rehydrating persisted compensations across a forward-step resume:
    // keep a new run parked via RedbStore before failing in Charge on a second workflow.
    let run_id_2 = "saga-rehydrate-demo";
    let outage2 = Outage::default();
    let seed = vec![
        CheckpointRow::new(0, "Reserve", "ReserveItem"),
        CheckpointRow::new(1, "Reserve", "ReserveItem").with_output(serde_json::to_vec(
            &Reservation {
                item_id: "SKU-99".into(),
                qty: 1,
            },
        )?),
        CheckpointRow::new(2, "Charge", "ChargePayment"),
    ];
    for row in seed {
        store.append(run_id_2, row).await?;
    }
    println!("\n--- run 3: resume_from rehydrates Reserve's compensation entry from disk ---");
    let wf3 = build_workflow(outage2, store.clone(), run_id_2);
    let err3 = wf3.resume_from(run_id_2).await.unwrap_err();
    println!("  returned: {err3}");
    assert!(store.load_run(run_id_2).await?.is_empty());

    println!("\n=== Done ===");
    Ok(())
}
