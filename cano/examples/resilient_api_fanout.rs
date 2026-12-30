//! # Resilient API Fan-Out — Shared Workflow with Full Resilience Stack
//!
//! Run with: `cargo run --example resilient_api_fanout`
//!
//! Builds a single validated `Arc<Workflow>` and runs multiple concurrent requests
//! through [`Workflow::orchestrate_with`] with per-request [`RunOptions`]:
//!
//! - [`SplitTasks`] for heterogeneous parallel fan-out (`Pricing` + `Inventory` + `Reviews`).
//! - [`RunContext`] inspection (`workflow_id`, `attempt`, `remaining_budget`,
//!   `cancellation_token`).
//! - [`CanoError::permanent`] short-circuiting retries immediately.
//! - [`TaskConfig::with_retry_if`] + [`TaskConfig::with_respect_retry_after`] driven by
//!   [`CanoError::rate_limited`].
//! - [`CircuitBreaker`] protecting an unhealthy dependency.
//! - [`RateLimiter`] enforcing a shared request quota.
//! - [`Workflow::with_max_transitions`] bounding loop iterations.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use cano::prelude::*;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum State {
    Validate,
    FanOut,
    Aggregate,
    Done,
}

#[derive(Resource)]
struct RequestInput {
    sku: String,
    fail_validation: bool,
}

#[derive(Clone)]
struct SharedServices {
    rate_limiter: Arc<RateLimiter>,
    pricing_breaker: CircuitBreaker,
    pricing_calls: Arc<AtomicU32>,
    pricing_healthy: Arc<AtomicBool>,
    inventory_calls: Arc<AtomicU32>,
}

#[resource]
impl Resource for SharedServices {}

struct ValidateTask;

#[task(state = State)]
impl ValidateTask {
    fn config(&self) -> TaskConfig {
        // Retry only transient errors; permanent errors fail fast.
        TaskConfig::new()
            .with_fixed_retry(2, Duration::from_millis(5))
            .with_retry_if(|err| !matches!(err, CanoError::Permanent(_)))
    }

    async fn run(&self, res: &Resources) -> Result<State, CanoError> {
        let input = res.get::<RequestInput>()?;
        let ctx = res
            .run_context()
            .ok_or_else(|| CanoError::task_execution("missing RunContext"))?;
        println!(
            "[{}] validate sku={} attempt={} budget={:?}",
            ctx.workflow_id().unwrap_or("-"),
            input.sku,
            ctx.attempt(),
            ctx.remaining_budget().map(|d| d.as_millis())
        );
        if input.fail_validation {
            return Err(CanoError::permanent(CanoError::task_execution(
                "invalid SKU format",
            )));
        }
        Ok(State::FanOut)
    }
}

struct PricingTask;

#[task(state = State)]
impl PricingTask {
    fn config(&self) -> TaskConfig {
        TaskConfig::new()
            .with_fixed_retry(1, Duration::from_millis(10))
            .with_respect_retry_after(true)
    }

    async fn run(&self, res: &Resources) -> Result<State, CanoError> {
        let services = res.get::<SharedServices>()?;
        let board = res.get::<Blackboard>()?;
        let ctx = res
            .run_context()
            .ok_or_else(|| CanoError::task_execution("missing RunContext"))?;
        let wf_id = ctx.workflow_id().unwrap_or("-");

        // Check cooperative cancellation before issuing upstream work.
        if res
            .cancellation_token()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(CanoError::cancelled());
        }

        // Enforce shared RateLimiter budget; return RateLimited with retry_after if empty.
        let Some(permit) = services.rate_limiter.try_acquire() else {
            return Err(CanoError::rate_limited(
                "pricing",
                Duration::from_millis(15),
            ));
        };
        drop(permit);

        // Guard upstream call with CircuitBreaker.
        let call = services.pricing_calls.fetch_add(1, Ordering::SeqCst) + 1;
        let ok_permit = services.pricing_breaker.try_acquire();
        let Ok(cb_permit) = ok_permit else {
            println!("[{wf_id}] pricing breaker OPEN — serving fallback price");
            board.put("price_cents", 0u64);
            return Ok(State::Aggregate);
        };

        if !services.pricing_healthy.load(Ordering::SeqCst) && call == 1 {
            services.pricing_breaker.record_failure(cb_permit);
            return Err(CanoError::rate_limited(
                "pricing-upstream",
                Duration::from_millis(15),
            ));
        }
        services.pricing_breaker.record_success(cb_permit);
        board.put("price_cents", 4_999u64);
        println!(
            "[{wf_id}] pricing ok (call #{call}, attempt={})",
            ctx.attempt()
        );
        Ok(State::Aggregate)
    }
}

struct InventoryTask;

#[task(state = State)]
impl InventoryTask {
    fn config(&self) -> TaskConfig {
        TaskConfig::new().with_fixed_retry(2, Duration::from_millis(5))
    }

    async fn run(&self, res: &Resources) -> Result<State, CanoError> {
        let services = res.get::<SharedServices>()?;
        let call = services.inventory_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if call == 1 {
            return Err(CanoError::task_execution("transient inventory timeout"));
        }
        res.get::<Blackboard>()?.put("in_stock", true);
        println!(
            "[{}] inventory ok (call #{call})",
            res.run_context()
                .and_then(RunContext::workflow_id)
                .unwrap_or("-")
        );
        Ok(State::Aggregate)
    }
}

struct ReviewsTask;

#[task(state = State)]
impl ReviewsTask {
    async fn run(&self, res: &Resources) -> Result<State, CanoError> {
        tokio::time::sleep(Duration::from_millis(10)).await;
        res.get::<Blackboard>()?.put("rating", 4.8f64);
        Ok(State::Aggregate)
    }
}

struct AggregateTask;

#[task(state = State)]
impl AggregateTask {
    async fn run(&self, res: &Resources) -> Result<State, CanoError> {
        let board = res.get::<Blackboard>()?;
        let price: u64 = board.get("price_cents").unwrap_or(0);
        let in_stock: bool = board.get("in_stock").unwrap_or(false);
        let rating: f64 = board.get("rating").unwrap_or(0.0);
        let wf_id = res
            .run_context()
            .and_then(RunContext::workflow_id)
            .unwrap_or("-")
            .to_string();
        let summary = format!("price={price}c in_stock={in_stock} rating={rating:.1}");
        println!("[{wf_id}] aggregate: {summary}");
        board.put("summary", summary);
        Ok(State::Done)
    }
}

#[tokio::main]
async fn main() -> Result<(), CanoError> {
    println!("=== Resilient API Fan-Out Example ===\n");

    let services = SharedServices {
        rate_limiter: Arc::new(RateLimiter::new(
            RateLimiterPolicy::new(10, Duration::from_secs(1)).with_burst(10),
        )),
        pricing_breaker: CircuitBreaker::new(CircuitPolicy {
            failure_threshold: 2,
            reset_timeout: Duration::from_millis(100),
            half_open_max_calls: 1,
        }),
        pricing_calls: Arc::new(AtomicU32::new(0)),
        pricing_healthy: Arc::new(AtomicBool::new(true)),
        inventory_calls: Arc::new(AtomicU32::new(0)),
    };

    let fanout = SplitTasks::new()
        .with(PricingTask)
        .with(InventoryTask)
        .with(ReviewsTask);

    let workflow = Arc::new(
        Workflow::new(Resources::new().insert(services.clone()))
            .register(State::Validate, ValidateTask)
            .register_split(
                State::FanOut,
                fanout,
                JoinConfig::new(JoinStrategy::All, State::Aggregate)
                    .with_timeout(Duration::from_secs(2)),
            )
            .register(State::Aggregate, AggregateTask)
            .add_exit_state(State::Done)
            .with_total_timeout(Duration::from_secs(5))
            .with_max_transitions(16),
    );
    workflow.validate()?;

    // Run 3 requests concurrently against the single shared Arc<Workflow>:
    // two valid SKUs and one invalid SKU that short-circuits on CanoError::Permanent.
    let requests = [
        ("req-1", "SKU-100", false),
        ("req-2", "SKU-200", false),
        ("req-bad", "???", true),
    ];

    let mut handles = Vec::new();
    for (id, sku, fail_validation) in requests {
        let wf = Arc::clone(&workflow);
        handles.push(tokio::spawn(async move {
            let board = Blackboard::new();
            let overlay = Resources::new().insert(board.clone()).insert(RequestInput {
                sku: sku.into(),
                fail_validation,
            });
            let opts = RunOptions::new()
                .with_workflow_id(id)
                .with_resources(overlay)
                .with_metadata("sku", sku);
            let res = wf.orchestrate_with(State::Validate, opts).await;
            (id, res, board.get::<String>("summary").ok())
        }));
    }

    for handle in handles {
        let (id, res, summary) = handle.await.expect("request task panicked");
        match res {
            Ok(state) => println!("  {id}: {state:?} ({})", summary.unwrap_or_default()),
            Err(err) => {
                println!("  {id}: failed fast -> {err}");
                assert!(matches!(err.inner(), CanoError::Permanent(_)));
            }
        }
    }

    println!("\n=== Done ===");
    Ok(())
}
