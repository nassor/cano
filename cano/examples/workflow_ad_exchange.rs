//! # Real-Time Ad Exchange Workflow
//!
//! Run with: `cargo run --example workflow_ad_exchange`
//!
//! Demonstrates composing heterogeneous parallel fan-outs with [`SplitTasks`],
//! multiple [`JoinStrategy`] modes (`All` and `PartialTimeout`), and atomic
//! list collection via [`Blackboard::append`].

use cano::prelude::*;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum AdExchangeState {
    Start,
    GatherContext,
    RequestBids,
    ScoreBids,
    RunAuction,
    TrackResults,
    ErrorTracking,
    BuildResponse,
    InvalidResponse,
    Complete,
    NoFill,
}

#[derive(Debug, Clone)]
struct AdRequest {
    request_id: String,
    placement_id: String,
    floor_price: f64,
}

#[derive(Debug, Clone)]
struct BidResponse {
    partner_id: String,
    price: f64,
    creative_id: String,
    response_time_ms: u64,
}

#[derive(Debug, Clone)]
struct ScoredBid {
    bid: BidResponse,
    score: f64,
    rank: usize,
}

#[derive(Debug, Clone)]
struct AuctionResult {
    winner: Option<ScoredBid>,
    total_bids: usize,
    auction_time_ms: u64,
}

struct ValidateRequestTask;

#[task(state = AdExchangeState)]
impl ValidateRequestTask {
    async fn run(&self, res: &Resources) -> Result<AdExchangeState, CanoError> {
        let request: AdRequest = res.get::<Blackboard>()?.get("ad_request")?;
        println!("Validating request {}", request.request_id);
        if request.placement_id.is_empty() || request.floor_price < 0.01 {
            return Ok(AdExchangeState::InvalidResponse);
        }
        Ok(AdExchangeState::GatherContext)
    }
}

// Phase 2: heterogeneous context gathering tasks composed with `SplitTasks`.
struct FetchUserTask;
#[task(state = AdExchangeState)]
impl FetchUserTask {
    async fn run(&self, res: &Resources) -> Result<AdExchangeState, CanoError> {
        tokio::time::sleep(Duration::from_millis(50)).await;
        res.get::<Blackboard>()?.put("user_tier", "premium");
        println!("  user profile loaded");
        Ok(AdExchangeState::RequestBids)
    }
}

struct FetchGeoTask;
#[task(state = AdExchangeState)]
impl FetchGeoTask {
    async fn run(&self, res: &Resources) -> Result<AdExchangeState, CanoError> {
        tokio::time::sleep(Duration::from_millis(30)).await;
        res.get::<Blackboard>()?.put("geo_region", "us-east");
        println!("  geo data loaded");
        Ok(AdExchangeState::RequestBids)
    }
}

struct DetectDeviceTask;
#[task(state = AdExchangeState)]
impl DetectDeviceTask {
    async fn run(&self, res: &Resources) -> Result<AdExchangeState, CanoError> {
        tokio::time::sleep(Duration::from_millis(20)).await;
        res.get::<Blackboard>()?.put("device_kind", "desktop");
        println!("  device detected");
        Ok(AdExchangeState::RequestBids)
    }
}

// Phase 3: DSP bid requests using atomic `Blackboard::append` to avoid lost updates.
#[derive(Clone)]
struct ContactDspTask {
    partner_id: String,
    response_delay_ms: u64,
}

#[task(state = AdExchangeState)]
impl ContactDspTask {
    async fn run(&self, res: &Resources) -> Result<AdExchangeState, CanoError> {
        let board = res.get::<Blackboard>()?;
        tokio::time::sleep(Duration::from_millis(self.response_delay_ms)).await;
        let bid = BidResponse {
            partner_id: self.partner_id.clone(),
            price: 2.50 + (self.response_delay_ms as f64 / 100.0),
            creative_id: format!("creative_{}", self.partner_id),
            response_time_ms: self.response_delay_ms,
        };
        println!("  {} bid: ${:.2}", self.partner_id, bid.price);
        board
            .append("bids", bid)
            .map_err(|e| CanoError::blackboard(format!("append bid: {e}")))?;
        Ok(AdExchangeState::ScoreBids)
    }
}

// Phase 4: bid scoring using atomic `Blackboard::append`.
#[derive(Clone)]
struct ScoreBidTask {
    bid_index: usize,
}

#[task(state = AdExchangeState)]
impl ScoreBidTask {
    async fn run(&self, res: &Resources) -> Result<AdExchangeState, CanoError> {
        let board = res.get::<Blackboard>()?;
        let bids: Vec<BidResponse> = board.get("bids")?;
        let bid = bids
            .get(self.bid_index)
            .ok_or_else(|| CanoError::task_execution("bid index out of range"))?;
        tokio::time::sleep(Duration::from_millis(10)).await;
        let quality_multiplier = match bid.response_time_ms {
            0..=50 => 1.1,
            51..=100 => 1.0,
            101..=150 => 0.95,
            _ => 0.9,
        };
        let scored = ScoredBid {
            bid: bid.clone(),
            score: bid.price * quality_multiplier,
            rank: 0,
        };
        println!("  scored {} -> ${:.2}", bid.partner_id, scored.score);
        board
            .append("scored_bids", scored)
            .map_err(|e| CanoError::blackboard(format!("append scored_bid: {e}")))?;
        Ok(AdExchangeState::RunAuction)
    }
}

struct RunAuctionTask;

#[task(state = AdExchangeState)]
impl RunAuctionTask {
    async fn run(&self, res: &Resources) -> Result<AdExchangeState, CanoError> {
        let board = res.get::<Blackboard>()?;
        let start = tokio::time::Instant::now();
        let mut scored_bids: Vec<ScoredBid> = board.get("scored_bids")?;
        let request: AdRequest = board.get("ad_request")?;
        scored_bids.retain(|b| b.score >= request.floor_price);
        if scored_bids.is_empty() {
            board.put(
                "auction_result",
                AuctionResult {
                    winner: None,
                    total_bids: 0,
                    auction_time_ms: start.elapsed().as_millis() as u64,
                },
            );
            return Ok(AdExchangeState::ErrorTracking);
        }
        scored_bids.sort_by(|a, b| b.score.total_cmp(&a.score));
        for (i, bid) in scored_bids.iter_mut().enumerate() {
            bid.rank = i + 1;
        }
        let winner = scored_bids[0].clone();
        println!(
            "  winner: {} at ${:.2}",
            winner.bid.partner_id, winner.score
        );
        board.put(
            "auction_result",
            AuctionResult {
                winner: Some(winner),
                total_bids: scored_bids.len(),
                auction_time_ms: start.elapsed().as_millis() as u64,
            },
        );
        Ok(AdExchangeState::TrackResults)
    }
}

// Phase 6: heterogeneous tracking tasks composed with `SplitTasks` (All strategy).
struct LogAnalyticsTask;
#[task(state = AdExchangeState)]
impl LogAnalyticsTask {
    async fn run(&self, res: &Resources) -> Result<AdExchangeState, CanoError> {
        let result: AuctionResult = res.get::<Blackboard>()?.get("auction_result")?;
        tokio::time::sleep(Duration::from_millis(25)).await;
        println!("  analytics logged ({} bids)", result.total_bids);
        Ok(AdExchangeState::BuildResponse)
    }
}

struct UpdateMetricsTask;
#[task(state = AdExchangeState)]
impl UpdateMetricsTask {
    async fn run(&self) -> Result<AdExchangeState, CanoError> {
        tokio::time::sleep(Duration::from_millis(20)).await;
        println!("  metrics updated");
        Ok(AdExchangeState::BuildResponse)
    }
}

struct NotifyWinnerTask;
#[task(state = AdExchangeState)]
impl NotifyWinnerTask {
    async fn run(&self, res: &Resources) -> Result<AdExchangeState, CanoError> {
        let result: AuctionResult = res.get::<Blackboard>()?.get("auction_result")?;
        if let Some(winner) = result.winner {
            tokio::time::sleep(Duration::from_millis(30)).await;
            println!("  notified winner {}", winner.bid.partner_id);
        }
        Ok(AdExchangeState::BuildResponse)
    }
}

struct StoreAuctionTask;
#[task(state = AdExchangeState)]
impl StoreAuctionTask {
    async fn run(&self) -> Result<AdExchangeState, CanoError> {
        tokio::time::sleep(Duration::from_millis(25)).await;
        println!("  auction stored");
        Ok(AdExchangeState::BuildResponse)
    }
}

struct BuildResponseTask;
#[task(state = AdExchangeState)]
impl BuildResponseTask {
    async fn run(&self, res: &Resources) -> Result<AdExchangeState, CanoError> {
        let board = res.get::<Blackboard>()?;
        let request: AdRequest = board.get("ad_request")?;
        let result: AuctionResult = board.get("auction_result")?;
        println!(
            "\nResponse for {}: {} bids, auction {}ms",
            request.request_id, result.total_bids, result.auction_time_ms
        );
        if let Some(winner) = result.winner {
            println!(
                "  Winner: {} (${:.2}, {})",
                winner.bid.partner_id, winner.score, winner.bid.creative_id
            );
        }
        Ok(AdExchangeState::Complete)
    }
}

struct NoFillTask;
#[task(state = AdExchangeState)]
impl NoFillTask {
    async fn run(&self) -> Result<AdExchangeState, CanoError> {
        println!("\nNo fill response");
        Ok(AdExchangeState::Complete)
    }
}

struct InvalidResponseTask;
#[task(state = AdExchangeState)]
impl InvalidResponseTask {
    async fn run(&self) -> Result<AdExchangeState, CanoError> {
        println!("\nInvalid request");
        Ok(AdExchangeState::Complete)
    }
}

struct LogErrorTask;
#[task(state = AdExchangeState)]
impl LogErrorTask {
    async fn run(&self, res: &Resources) -> Result<AdExchangeState, CanoError> {
        let kind = if res
            .get::<Blackboard>()?
            .get::<AuctionResult>("auction_result")
            .is_ok()
        {
            "NoFill"
        } else {
            "Rejected"
        };
        tokio::time::sleep(Duration::from_millis(15)).await;
        println!("  error logged: {kind}");
        Ok(AdExchangeState::NoFill)
    }
}

struct UpdateErrorMetricsTask;
#[task(state = AdExchangeState)]
impl UpdateErrorMetricsTask {
    async fn run(&self) -> Result<AdExchangeState, CanoError> {
        tokio::time::sleep(Duration::from_millis(15)).await;
        println!("  error metrics updated");
        Ok(AdExchangeState::NoFill)
    }
}

fn create_ad_exchange_workflow(board: Blackboard) -> Workflow<AdExchangeState> {
    Workflow::new(Resources::new().insert(board))
        .register(AdExchangeState::Start, ValidateRequestTask)
        .register(AdExchangeState::InvalidResponse, InvalidResponseTask)
        .register_split(
            AdExchangeState::GatherContext,
            SplitTasks::new()
                .with(FetchUserTask)
                .with(FetchGeoTask)
                .with(DetectDeviceTask),
            JoinConfig::new(JoinStrategy::All, AdExchangeState::RequestBids)
                .with_timeout(Duration::from_millis(150)),
        )
        .register_split(
            AdExchangeState::RequestBids,
            vec![
                ContactDspTask {
                    partner_id: "DSP-Fast".into(),
                    response_delay_ms: 40,
                },
                ContactDspTask {
                    partner_id: "DSP-Premium".into(),
                    response_delay_ms: 70,
                },
                ContactDspTask {
                    partner_id: "DSP-Global".into(),
                    response_delay_ms: 100,
                },
                ContactDspTask {
                    partner_id: "DSP-Slow".into(),
                    response_delay_ms: 250,
                },
            ],
            // PartialTimeout returns all bids that arrived within 160ms.
            JoinConfig::new(JoinStrategy::PartialTimeout, AdExchangeState::ScoreBids)
                .with_timeout(Duration::from_millis(160)),
        )
        .register_split(
            AdExchangeState::ScoreBids,
            vec![
                ScoreBidTask { bid_index: 0 },
                ScoreBidTask { bid_index: 1 },
                ScoreBidTask { bid_index: 2 },
            ],
            JoinConfig::new(JoinStrategy::All, AdExchangeState::RunAuction)
                .with_timeout(Duration::from_millis(100)),
        )
        .register(AdExchangeState::RunAuction, RunAuctionTask)
        .register_split(
            AdExchangeState::TrackResults,
            SplitTasks::new()
                .with(LogAnalyticsTask)
                .with(UpdateMetricsTask)
                .with(NotifyWinnerTask)
                .with(StoreAuctionTask),
            JoinConfig::new(JoinStrategy::All, AdExchangeState::BuildResponse)
                .with_timeout(Duration::from_millis(150)),
        )
        .register(AdExchangeState::BuildResponse, BuildResponseTask)
        .register(AdExchangeState::NoFill, NoFillTask)
        .register_split(
            AdExchangeState::ErrorTracking,
            SplitTasks::new()
                .with(LogErrorTask)
                .with(UpdateErrorMetricsTask),
            JoinConfig::new(JoinStrategy::All, AdExchangeState::NoFill)
                .with_timeout(Duration::from_millis(100)),
        )
        .add_exit_state(AdExchangeState::Complete)
}

#[tokio::main]
async fn main() -> Result<(), CanoError> {
    println!("=== Real-Time Ad Exchange Workflow ===\n");
    let board = Blackboard::new();
    board.put(
        "ad_request",
        AdRequest {
            request_id: "req_abc123".into(),
            placement_id: "placement_728x90_top".into(),
            floor_price: 1.50,
        },
    );

    let workflow = create_ad_exchange_workflow(board.clone());
    let start = tokio::time::Instant::now();
    let result = match workflow.orchestrate(AdExchangeState::Start).await {
        Ok(state) => state,
        Err(e) => {
            eprintln!("Workflow error: {e}");
            board.put("error_reason", e.to_string());
            workflow.orchestrate(AdExchangeState::ErrorTracking).await?
        }
    };

    assert_eq!(result, AdExchangeState::Complete);
    let bids: Vec<BidResponse> = board.get("bids")?;
    assert_eq!(
        bids.len(),
        3,
        "atomic append must preserve all 3 timely bids"
    );
    println!("\nCompleted in {:?} at {result:?}", start.elapsed());
    Ok(())
}
