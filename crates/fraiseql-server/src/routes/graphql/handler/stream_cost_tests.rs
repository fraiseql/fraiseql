//! A root `@stream` delivery is charged each continuation batch, before it runs, to the
//! request's one budget.
//!
//! Admission charges the document, which covers the first batch; each later batch is
//! charged the cost the executor scores its page at, to the tenant's window and toward
//! the request's per-request total. A batch the budgets refuse ends the delivery with an
//! errors payload stamped with the offset it did not deliver, after the batches before it.
//!
//! **Execution engine:** in-memory (no database required)
//! **Parallelism:** safe

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code

use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
    routing::post,
};
use fraiseql_core::{db::types::JsonbValue, runtime::Executor, schema::CompiledSchema};
use fraiseql_test_utils::failing_adapter::FailingAdapter;
use serde_json::json;
use tower::ServiceExt as _;

use crate::{
    routes::{
        before_mutation::hook_reads_tests::{budgeted_state, principal, spent, state},
        graphql::{AppState, graphql_handler},
    },
    service_account::ServicePrincipal,
};

/// The streamed document: its first batch is two rows, and each continuation batch is
/// [`BATCH`] rows.
const STREAMED: &str = "{ users @stream(initialCount: 2) { id } }";

/// The configured continuation batch size.
const BATCH: u32 = 2;

/// A page of [`BATCH`] rows of `users`, as the executor scores each continuation batch.
const PAGE: &str = "{ users(limit: 2) { id } }";

/// The window every delivery runs against unless a test narrows it.
const WINDOW: usize = 1_000;

/// `users`, pageable, over seven rows the adapter answers page by page.
fn executor() -> Arc<Executor> {
    executor_with(fraiseql_core::runtime::RuntimeConfig::default())
}

/// As [`executor`], run with `config`.
fn executor_with(config: fraiseql_core::runtime::RuntimeConfig) -> Arc<Executor> {
    let mut schema: CompiledSchema = serde_json::from_value(json!({
        "types": [{
            "name": "User",
            "sql_source": "v_user",
            "fields": [ { "name": "id", "field_type": "Int" } ]
        }],
        "queries": [{
            "name": "users",
            "return_type": "User",
            "sql_source": "v_user",
            "returns_list": true,
            "auto_params": { "has_limit": true, "has_offset": true }
        }]
    }))
    .unwrap();
    schema.build_indexes();
    let rows = (1..=7).map(|id| JsonbValue::new(json!({ "id": id }))).collect();
    let adapter = FailingAdapter::new().with_response("v_user", rows).paging();
    Arc::new(Executor::with_config(schema, Arc::new(adapter), config))
}

fn cost(document: &str) -> u64 {
    fraiseql_core::graphql::estimate_query_cost(
        &fraiseql_core::graphql::parse_graphql_document(document).unwrap(),
        &std::collections::BTreeMap::new(),
        None,
        &executor().list_shapes(),
    ) as u64
}

/// Stream [`STREAMED`] as tenant `acme` on `state`, returning the status and the body.
async fn stream(mut state: AppState) -> (StatusCode, String) {
    state.graphql_incremental_enabled = true;
    state.graphql_incremental_batch_size = BATCH;
    let router = Router::new().route("/graphql", post(graphql_handler)).with_state(state);
    let mut request = Request::builder()
        .method("POST")
        .uri("/graphql")
        .header("content-type", "application/json")
        .header("accept", "text/event-stream")
        .body(Body::from(serde_json::to_vec(&json!({ "query": STREAMED })).unwrap()))
        .unwrap();
    request.extensions_mut().insert(ServicePrincipal(principal()));
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// The ids every payload of `body` delivered, in order.
fn delivered(body: &str) -> Vec<i64> {
    let mut ids = Vec::new();
    for value in payloads(body) {
        let items = value["data"]["users"]
            .as_array()
            .or_else(|| value["incremental"][0]["items"].as_array())
            .cloned()
            .unwrap_or_default();
        ids.extend(items.iter().filter_map(|item| item["id"].as_i64()));
    }
    ids
}

/// Every JSON payload of an event-stream body.
fn payloads(body: &str) -> Vec<serde_json::Value> {
    body.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter_map(|data| serde_json::from_str(data.trim()).ok())
        .collect()
}

/// The window takes the document admission charged and each of the three continuation
/// batches, the last of them partial and charged in full.
#[tokio::test]
async fn each_continuation_batch_is_charged_to_the_window_once() {
    let state = state(&executor(), WINDOW);

    let (status, body) = stream(state.clone()).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(delivered(&body), [1, 2, 3, 4, 5, 6, 7], "{body}");
    assert!(cost(PAGE) > 1, "a page is scored by its rows");
    assert_eq!(spent(&state, WINDOW as u64), cost(STREAMED) + 3 * cost(PAGE), "{body}");
}

/// A batch the spent window refuses ends the delivery after the batches before it, with
/// the refusal and its wait, resumable from the offset it did not deliver.
#[tokio::test]
async fn a_batch_the_window_refuses_ends_the_delivery_with_its_wait() {
    #[allow(clippy::cast_possible_truncation)] // Reason: a test window of a few units
    let window = (cost(STREAMED) + cost(PAGE)) as usize;
    let state = state(&executor(), window);

    let (status, body) = stream(state).await;

    assert_eq!(status, StatusCode::OK, "the delivery began: {body}");
    assert_eq!(delivered(&body), [1, 2, 3, 4], "the first batch and one continuation: {body}");
    let last = payloads(&body).pop().unwrap();
    assert_eq!(last["hasNext"], false, "{body}");
    let error = &last["errors"][0];
    assert_eq!(error["code"], "COST_BUDGET_EXHAUSTED", "{body}");
    assert!(error["extensions"]["retry_after_secs"].as_u64().is_some(), "{body}");
    assert!(body.contains("id: 4\n") || body.contains("id:4\n"), "resumable at 4: {body}");
}

/// The tenant's per-request budget bounds the delivery whole: a batch that takes the
/// request past it ends the delivery with the operation's cost refusal, and no wait.
#[tokio::test]
async fn the_per_request_budget_bounds_the_delivery_whole() {
    #[allow(clippy::cast_possible_truncation)] // Reason: a test budget of a few units
    let budget = (cost(STREAMED) + 2 * cost(PAGE)) as usize;

    let (status, body) = stream(budgeted_state(&executor(), budget)).await;

    assert_eq!(status, StatusCode::OK, "the delivery began: {body}");
    assert_eq!(delivered(&body), [1, 2, 3, 4, 5, 6], "{body}");
    let error = &payloads(&body).pop().unwrap()["errors"][0];
    assert_eq!(error["code"], "OPERATION_COST_EXCEEDED", "{body}");
    assert!(error["extensions"]["retry_after_secs"].is_null(), "{body}");
}

/// `per_request_max` bounds the delivery whole, admission and every batch together: the
/// three continuation batches alone fit under it, and with the admitted document they do
/// not, so the third is refused.
#[tokio::test]
async fn the_per_request_ceiling_bounds_the_delivery_whole() {
    // The admitted document and two batches fit; the third takes the delivery past it.
    let ceiling = cost(STREAMED) + 3 * cost(PAGE) - 1;
    assert!(3 * cost(PAGE) <= ceiling, "the three batches alone fit");
    let executor = executor_with(fraiseql_core::runtime::RuntimeConfig {
        max_operation_cost: Some(ceiling),
        ..fraiseql_core::runtime::RuntimeConfig::default()
    });

    let (status, body) = stream(state(&executor, WINDOW)).await;

    assert_eq!(status, StatusCode::OK, "the delivery began: {body}");
    assert_eq!(delivered(&body), [1, 2, 3, 4, 5, 6], "{body}");
    let error = &payloads(&body).pop().unwrap()["errors"][0];
    assert_eq!(error["code"], "OPERATION_COST_EXCEEDED", "{body}");
}
