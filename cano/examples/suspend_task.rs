//! # SuspendTask: a human-in-the-loop rules review with deadlines
//!
//! Run with: `cargo run --example suspend_task`
//!
//! An AI agent proposes a pricing rule set, a policy gate checks it, a human reviews it, and
//! the approved set is deployed:
//!
//! ```text
//!   Suggest ──► PolicyGate ──(router)──► Review ──(suspend)──► Deploy ──► Deployed
//!      ▲                 │                  │
//!      │                 └──► GateRejected  ├──► Rejected
//!      └────── RequestChanges ──────────────┴──(on_timeout)──► Escalated
//! ```
//!
//! `Review` is a [`SuspendTask`]: `orchestrate` returns `Ok(Step::Review)` once the
//! reviewer has been notified, and the run stays parked in the checkpoint store.
//! [`Workflow::resume_with`] delivers the reviewer's [`Decision`] later. A second run
//! lets the `deadline` expire and calls [`Workflow::sweep_expired`] to drive it through
//! `on_timeout`.
//!
//! The workflow is rebuilt before every engine call to show that only the checkpoint store
//! (including [`DurableBlackboard`] snapshots) carries workflow state across pauses.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use cano::RedbStore;
use cano::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Step {
    Suggest,
    PolicyGate,
    Review,
    Deploy,
    Deployed,
    GateRejected,
    Rejected,
    Escalated,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Decision {
    Approve,
    Reject { reason: String },
    RequestChanges { feedback: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RuleSet {
    revision: u32,
    max_discount_pct: u32,
}

/// Stands in for an external notification service (side-effect counter).
#[derive(Clone, Default)]
struct Notifier {
    review_requests: Arc<AtomicU32>,
}

#[resource]
impl Resource for Notifier {}

/// The AI agent: proposes a rule set, tightening it when the reviewer left feedback.
struct SuggestRules;

#[task(state = Step)]
impl SuggestRules {
    async fn run(&self, res: &Resources) -> Result<Step, CanoError> {
        let board = res.get::<DurableBlackboard>()?;
        let prev: Option<RuleSet> = board.get_opt("proposal")?;
        let feedback: Option<String> = board.get_opt("feedback")?;
        let revision = prev.as_ref().map_or(0, |p| p.revision) + 1;
        let max_discount_pct = if feedback.is_some() { 20 } else { 25 };
        println!("suggest    : revision {revision}, max discount {max_discount_pct}%");
        board.put(
            "proposal",
            &RuleSet {
                revision,
                max_discount_pct,
            },
        )?;
        Ok(Step::PolicyGate)
    }
}

/// The rules engine: a hard policy limit no proposal may exceed.
struct PolicyGate;

#[task::router(state = Step)]
impl PolicyGate {
    async fn route(&self, res: &Resources) -> Result<Step, CanoError> {
        let board = res.get::<DurableBlackboard>()?;
        let proposal: RuleSet = board.get("proposal")?;
        if proposal.max_discount_pct <= 30 {
            Ok(Step::Review)
        } else {
            Ok(Step::GateRejected)
        }
    }
}

/// The human review: notify on `suspend`, handle the decision in `resume`,
/// and escalate automatically if `deadline` expires.
struct HumanReview {
    deadline: Duration,
}

#[task::suspend(state = Step)]
impl HumanReview {
    fn deadline(&self, _res: &Resources) -> Option<Duration> {
        Some(self.deadline)
    }

    async fn on_timeout(&self, res: &Resources) -> Result<Step, CanoError> {
        let board = res.get::<DurableBlackboard>()?;
        let proposal: RuleSet = board.get("proposal")?;
        println!(
            "review     : deadline expired for revision {} — escalating",
            proposal.revision
        );
        Ok(Step::Escalated)
    }

    async fn suspend(&self, res: &Resources) -> Result<(), CanoError> {
        let notifier = res.get::<Notifier>()?;
        let board = res.get::<DurableBlackboard>()?;
        notifier.review_requests.fetch_add(1, Ordering::SeqCst);
        let proposal: RuleSet = board.get("proposal")?;
        println!(
            "review     : requested review of revision {}",
            proposal.revision
        );
        Ok(())
    }

    async fn resume(&self, res: &Resources, decision: Decision) -> Result<Step, CanoError> {
        println!("review     : decision {decision:?}");
        Ok(match decision {
            Decision::Approve => Step::Deploy,
            Decision::Reject { .. } => Step::Rejected,
            Decision::RequestChanges { feedback } => {
                res.get::<DurableBlackboard>()?.put("feedback", &feedback)?;
                Step::Suggest
            }
        })
    }
}

struct DeployRules;

#[task(state = Step)]
impl DeployRules {
    async fn run(&self, res: &Resources) -> Result<Step, CanoError> {
        let board = res.get::<DurableBlackboard>()?;
        let proposal: RuleSet = board.get("proposal")?;
        board.put("deployed", &proposal)?;
        println!("deploy     : deployed {proposal:?}");
        Ok(Step::Deployed)
    }
}

fn build(
    notifier: Notifier,
    store: Arc<RedbStore>,
    run_id: &str,
    deadline: Duration,
) -> Workflow<Step> {
    let board = DurableBlackboard::new();
    Workflow::new(Resources::new().insert(notifier).insert(board))
        .register(Step::Suggest, SuggestRules)
        .register(Step::PolicyGate, PolicyGate)
        .register(Step::Review, HumanReview { deadline })
        .register(Step::Deploy, DeployRules)
        .add_exit_states([
            Step::Deployed,
            Step::GateRejected,
            Step::Rejected,
            Step::Escalated,
        ])
        .with_checkpoint_store(store)
        .with_workflow_id(run_id)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let store = Arc::new(RedbStore::new(dir.path().join("rules.redb"))?);
    let notifier = Notifier::default();

    // --- Run 1: full human-in-the-loop review with DurableBlackboard ------
    let run_id = "rules-42";
    let long_deadline = Duration::from_secs(60);

    println!("── orchestrate: suggest, gate, request review ──");
    let wf = build(notifier.clone(), store.clone(), run_id, long_deadline);
    let state = wf.orchestrate(Step::Suggest).await?;
    assert_eq!(state, Step::Review);
    assert_eq!(notifier.review_requests.load(Ordering::SeqCst), 1);

    let info = wf
        .inspect_run(run_id)
        .await?
        .expect("parked run must exist");
    println!(
        "  inspect_run: status={:?}, last_state={}, deadline_set={}",
        info.status,
        info.last_state,
        info.suspend_deadline_ms.is_some()
    );
    assert_eq!(info.status, RunStatus::Suspended);

    println!("\n── resume_from: no decision yet, nothing runs ──");
    let state = build(notifier.clone(), store.clone(), run_id, long_deadline)
        .resume_from(run_id)
        .await?;
    assert_eq!(state, Step::Review);
    assert_eq!(notifier.review_requests.load(Ordering::SeqCst), 1);

    println!("\n── resume_with: reviewer requests changes ──");
    let decision = Decision::RequestChanges {
        feedback: "cap discounts at 20%".into(),
    };
    let state = build(notifier.clone(), store.clone(), run_id, long_deadline)
        .resume_with(run_id, &decision)
        .await?;
    assert_eq!(state, Step::Review);
    assert_eq!(notifier.review_requests.load(Ordering::SeqCst), 2);

    println!("\n── resume_with: reviewer approves ──");
    let state = build(notifier.clone(), store.clone(), run_id, long_deadline)
        .resume_with(run_id, &Decision::Approve)
        .await?;
    assert_eq!(state, Step::Deployed);
    assert!(store.load_run(run_id).await?.is_empty());

    // --- Run 2: deadline expires → sweep_expired drives on_timeout --------
    let expired_id = "rules-99";
    let short_deadline = Duration::from_millis(50);

    println!("\n── second run: parks with a 50ms deadline ──");
    let state = build(notifier.clone(), store.clone(), expired_id, short_deadline)
        .orchestrate(Step::Suggest)
        .await?;
    assert_eq!(state, Step::Review);

    tokio::time::sleep(Duration::from_millis(80)).await;
    let swept = build(notifier, store.clone(), expired_id, short_deadline)
        .sweep_expired()
        .await?;
    println!("  sweep_expired results: {swept:?}");
    assert_eq!(swept.len(), 1);
    assert_eq!(swept[0].0, expired_id);
    assert_eq!(swept[0].1.as_ref().unwrap(), &Step::Escalated);
    assert!(store.load_run(expired_id).await?.is_empty());

    Ok(())
}
