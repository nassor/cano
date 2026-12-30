//! # Workflow per HTTP Request Example
//!
//! This example demonstrates how to trigger a Cano workflow for every incoming
//! HTTP request (using Axum) and return the results in the response.
//!
//! ## Key Concepts
//!
//! - **Per-request resource isolation**: Each request gets its own `Blackboard`
//!   and `Resources` so concurrent requests never interfere with each other.
//! - **Shared workflow definition**: Build and validate one `Arc<Workflow>` at
//!   startup, then invoke `orchestrate_with` per request with a
//!   `RunOptions::with_resources(...)` overlay.
//! - **Data flow via Resources**: Request data is inserted into `Resources` before
//!   orchestration; results are read from the blackboard after it completes.
//!
//! ## Running
//!
//! ```bash
//! cargo run --example workflow_on_request
//! ```
//!
//! Then in another terminal:
//!
//! ```bash
//! curl -X POST http://localhost:4001/process \
//!   -H "Content-Type: application/json" \
//!   -d '{"text": "Hello World From Cano"}'
//! ```
//!
//! Expected response:
//!
//! ```json
//! {"original":"Hello World From Cano","word_count":4,"uppercased":"HELLO WORLD FROM CANO"}
//! ```

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use cano::prelude::*;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

// ============================================================================
// Workflow States
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum TextPipelineState {
    /// Parse and validate the incoming text
    Parse,
    /// Transform the text (uppercase, word count, etc.)
    Transform,
    /// Pipeline finished successfully
    Done,
}

// ============================================================================
// Request / Response types
// ============================================================================

#[derive(Deserialize)]
struct ProcessRequest {
    text: String,
}

#[derive(Serialize)]
struct ProcessResponse {
    original: String,
    word_count: usize,
    uppercased: String,
}

/// Carries the incoming request text as a typed resource.
#[derive(Resource)]
struct RequestParams {
    text: String,
}

// ============================================================================
// Tasks
// ============================================================================

/// Reads the request params from Resources, validates the text is non-empty,
/// and writes it to the blackboard so downstream tasks can consume it.
#[derive(Clone)]
struct ParseTask;

#[task(state = TextPipelineState)]
impl ParseTask {
    async fn run(&self, res: &Resources) -> Result<TextPipelineState, CanoError> {
        let board = res.get::<Blackboard>()?;
        let params = res.get::<RequestParams>()?;

        if params.text.trim().is_empty() {
            return Err(CanoError::permanent(CanoError::task_execution(
                "input text is empty",
            )));
        }

        // Store the validated text for the next stage
        board.put("validated_text", params.text.clone());

        Ok(TextPipelineState::Transform)
    }
}

/// Transforms the validated text: computes word count and uppercased version,
/// then writes results back to the blackboard.
#[derive(Clone)]
struct TransformTask;

#[task(state = TextPipelineState)]
impl TransformTask {
    async fn run(&self, res: &Resources) -> Result<TextPipelineState, CanoError> {
        let board = res.get::<Blackboard>()?;

        let text: String = board
            .get("validated_text")
            .map_err(|e| CanoError::task_execution(format!("missing validated_text: {e}")))?;

        let word_count = text.split_whitespace().count();
        let uppercased = text.to_uppercase();

        board.put("word_count", word_count);
        board.put("uppercased", uppercased);

        Ok(TextPipelineState::Done)
    }
}

// ============================================================================
// Workflow factory
// ============================================================================

/// Build and validate the shared workflow once at startup.
fn build_workflow() -> Workflow<TextPipelineState> {
    Workflow::bare()
        .register(TextPipelineState::Parse, ParseTask)
        .register(TextPipelineState::Transform, TransformTask)
        .add_exit_state(TextPipelineState::Done)
        .with_total_timeout(Duration::from_secs(5))
}

// ============================================================================
// Axum handler
// ============================================================================

async fn process_handler(
    State(workflow): State<Arc<Workflow<TextPipelineState>>>,
    Json(payload): Json<ProcessRequest>,
) -> Result<Json<ProcessResponse>, StatusCode> {
    // Each request gets its own blackboard and resources overlay — full isolation
    // while reusing the single pre-validated Workflow definition.
    let board = Blackboard::new();
    let resources = Resources::new()
        .insert(board.clone())
        .insert(RequestParams {
            text: payload.text.clone(),
        });

    // Run the FSM to completion with per-request resources and metadata.
    workflow
        .orchestrate_with(
            TextPipelineState::Parse,
            RunOptions::new()
                .with_resources(resources)
                .with_metadata("route", "/process"),
        )
        .await
        .map_err(|err| match err {
            CanoError::Permanent(_) => StatusCode::BAD_REQUEST,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        })?;

    // Read the results that the tasks wrote to the blackboard.
    let word_count: usize = board
        .get("word_count")
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let uppercased: String = board
        .get("uppercased")
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    Ok(Json(ProcessResponse {
        original: payload.text,
        word_count,
        uppercased,
    }))
}

// ============================================================================
// Main
// ============================================================================

#[tokio::main]
async fn main() {
    let workflow = Arc::new(build_workflow());
    workflow
        .validate()
        .expect("workflow definition must be valid");
    let app = Router::new()
        .route("/process", post(process_handler))
        .with_state(workflow);

    let listener = tokio::net::TcpListener::bind("0.0.0.0:4001")
        .await
        .expect("failed to bind to port 4001");

    println!("Listening on http://localhost:4001");
    println!();
    println!("Try:");
    println!(
        r#"  curl -X POST http://localhost:4001/process -H "Content-Type: application/json" -d '{{"text": "Hello World From Cano"}}'"#
    );

    axum::serve(listener, app).await.expect("server error");
}
