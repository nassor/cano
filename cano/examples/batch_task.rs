//! # BatchTask — Fan-Out-Over-Data Processing Model
//!
//! Run with: `cargo run --example batch_task`
//!
//! Demonstrates [`BatchTask`] paired with a plain [`Task`] aggregator:
//!
//! 1. **`ParseUrls`** — validate URL strings concurrently. Unsupported schemes (`ftp://`)
//!    return `CanoError::permanent(...)` so retry policies skip them immediately.
//! 2. **`FetchUrls`** — fetch each valid URL concurrently with `item_retry()`. One URL fails
//!    on its first attempt to show per-item retry recovering without aborting the batch.
//! 3. **`Summarise`** — a plain `#[task]` that aggregates results and enforces a 50%
//!    minimum success threshold.
//!
//! Workflow shape:
//!
//! ```text
//!   ParseUrls ──► FetchUrls ──► Summarise ──► Done
//! ```

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use cano::prelude::*;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Step {
    ParseUrls,
    FetchUrls,
    Summarise,
    Done,
}

#[derive(Clone, Default)]
struct FlakyTracker {
    flaky_attempts: Arc<AtomicU32>,
}

/// Validate URL strings in parallel. Invalid URLs produce an `Err` slot in `outputs`
/// that `finish` skips rather than aborting the whole batch.
struct ParseUrls;

#[task::batch(state = Step)]
impl ParseUrls {
    fn concurrency(&self) -> usize {
        4
    }

    fn item_retry(&self) -> RetryMode {
        RetryMode::fixed(2, Duration::from_millis(5))
    }

    async fn load(&self, res: &Resources) -> Result<Vec<String>, CanoError> {
        let board = res.get::<Blackboard>()?;
        let urls: Vec<String> = board.get("input_urls")?;
        println!("parse urls : loaded {} URLs", urls.len());
        Ok(urls)
    }

    async fn process_item(&self, item: &String) -> Result<String, CanoError> {
        if item.starts_with("ftp://") {
            // Permanent errors skip `item_retry()` immediately.
            return Err(CanoError::permanent(CanoError::task_execution(format!(
                "unsupported scheme in {item}"
            ))));
        }
        if item.starts_with("http://") || item.starts_with("https://") {
            Ok(item.clone())
        } else {
            Err(CanoError::permanent(CanoError::task_execution(format!(
                "cannot parse URL: {item}"
            ))))
        }
    }

    async fn finish(
        &self,
        res: &Resources,
        outputs: Vec<Result<String, CanoError>>,
    ) -> Result<Step, CanoError> {
        let mut valid = Vec::new();
        let mut rejected = 0usize;
        for out in outputs {
            match out {
                Ok(url) => valid.push(url),
                Err(e) => {
                    rejected += 1;
                    println!("parse urls : skipped ({e})");
                }
            }
        }
        println!(
            "parse urls : {}/{} valid",
            valid.len(),
            valid.len() + rejected
        );

        if valid.is_empty() {
            return Err(CanoError::task_execution("no valid URLs to fetch"));
        }

        res.get::<Blackboard>()?.put("valid_urls", valid);
        Ok(Step::FetchUrls)
    }
}

/// Fetch each valid URL concurrently. `page2` fails once to prove `item_retry()` works.
struct FetchUrls {
    tracker: FlakyTracker,
}

#[task::batch(state = Step)]
impl FetchUrls {
    fn concurrency(&self) -> usize {
        3
    }

    fn item_retry(&self) -> RetryMode {
        RetryMode::fixed(2, Duration::from_millis(5))
    }

    async fn load(&self, res: &Resources) -> Result<Vec<String>, CanoError> {
        let urls: Vec<String> = res.get::<Blackboard>()?.get("valid_urls")?;
        println!(
            "fetch urls : fetching {} URLs (concurrency=3, item_retry=2)",
            urls.len()
        );
        Ok(urls)
    }

    async fn process_item(&self, item: &String) -> Result<(String, usize), CanoError> {
        if item.ends_with("/page2") {
            let attempt = self.tracker.flaky_attempts.fetch_add(1, Ordering::SeqCst) + 1;
            if attempt == 1 {
                println!("fetch urls : transient error on {item} (attempt {attempt}) — will retry");
                return Err(CanoError::task_execution("503 service unavailable"));
            }
            println!("fetch urls : recovered {item} on attempt {attempt}");
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        let bytes = item.len() * 100;
        println!("fetch urls : fetched {item} → {bytes} bytes");
        Ok((item.clone(), bytes))
    }

    async fn finish(
        &self,
        res: &Resources,
        outputs: Vec<Result<(String, usize), CanoError>>,
    ) -> Result<Step, CanoError> {
        let results: Vec<(String, usize)> = outputs.into_iter().filter_map(Result::ok).collect();
        println!("fetch urls : {} URLs fetched successfully", results.len());
        res.get::<Blackboard>()?.put("fetch_results", results);
        Ok(Step::Summarise)
    }
}

/// Plain task that aggregates fetch results and enforces the 50% threshold.
struct Summarise {
    url_count: usize,
}

#[task(state = Step)]
impl Summarise {
    async fn run(&self, res: &Resources) -> Result<Step, CanoError> {
        let results: Vec<(String, usize)> = res.get::<Blackboard>()?.get("fetch_results")?;
        let success_count = results.len();
        let total_bytes: usize = results.iter().map(|(_, b)| b).sum();
        let pct = (success_count * 100)
            .checked_div(self.url_count)
            .unwrap_or(0);
        println!(
            "summarise  : {success_count}/{} succeeded ({pct}%), {total_bytes} bytes total",
            self.url_count
        );
        if pct < 50 {
            return Err(CanoError::task_execution(format!(
                "only {pct}% of URLs succeeded — below the 50% threshold"
            )));
        }
        Ok(Step::Done)
    }
}

#[tokio::main]
async fn main() -> CanoResult<()> {
    let input_urls = vec![
        "https://example.com/page1".to_string(),
        "https://example.com/page2".to_string(), // fails once, succeeds on retry
        "https://example.com/page3".to_string(),
        "http://legacy.example.com/api".to_string(),
        "ftp://old-server.example.com/data".to_string(), // permanent rejection
        "not-a-url".to_string(),                         // permanent rejection
    ];

    println!("=== batch_task example ===");
    println!("input: {} URL strings\n", input_urls.len());

    let board = Blackboard::new();
    board.put("input_urls", input_urls.clone());

    let tracker = FlakyTracker::default();
    let resources = Resources::new().insert(board);

    let url_count = input_urls.len();
    let workflow = Workflow::new(resources)
        .register(Step::ParseUrls, ParseUrls)
        .register(
            Step::FetchUrls,
            FetchUrls {
                tracker: tracker.clone(),
            },
        )
        .register(Step::Summarise, Summarise { url_count })
        .add_exit_state(Step::Done);

    let result = workflow.orchestrate(Step::ParseUrls).await?;
    assert_eq!(result, Step::Done);
    assert_eq!(tracker.flaky_attempts.load(Ordering::SeqCst), 2);
    println!("\ncompleted at {result:?}");

    Ok(())
}
