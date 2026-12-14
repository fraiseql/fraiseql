//! An incremental delivery is planned against the executor its batches run on: a tenant's
//! own, with the tenant's schema, its `max_offset` and its depth limit.
//!
//! The default executor and the tenant's differ in one setting per test, in each direction,
//! so a plan made against the default executor answers differently from one made against
//! the tenant's.
//!
//! **Execution engine:** in-memory (no database required)
//! **Parallelism:** safe

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code

use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
    routing::post,
};
use fraiseql_core::{
    db::types::JsonbValue,
    runtime::{Executor, RuntimeConfig},
    schema::CompiledSchema,
    security::QueryValidatorConfig,
};
use fraiseql_test_utils::failing_adapter::FailingAdapter;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use crate::{
    routes::{
        before_mutation::hook_reads_tests::{TENANT, principal},
        graphql::{AppState, graphql_handler},
    },
    service_account::ServicePrincipal,
    tenancy::TenantExecutorRegistry,
};

/// The rows `v_user` holds.
const ROWS: usize = 3;

/// What the root `users` query is in one executor's schema.
#[derive(Clone, Copy)]
enum Users {
    /// A list that accepts `limit` and `offset`.
    Paged,
    /// A list that accepts neither.
    Unpaged,
    /// One `User`.
    Object,
}

/// An executor whose `users` is `users`, over [`ROWS`] rows, with `config`.
fn executor(users: Users, config: RuntimeConfig) -> Arc<Executor> {
    let (returns_list, paged) = match users {
        Users::Paged => (true, true),
        Users::Unpaged => (true, false),
        Users::Object => (false, false),
    };
    let mut schema: CompiledSchema = serde_json::from_value(json!({
        "types": [
            {
                "name": "User",
                "sql_source": "v_user",
                "fields": [
                    { "name": "id", "field_type": "Int" },
                    { "name": "posts", "field_type": { "List": { "item": { "Object": "Post" } } } }
                ]
            },
            {
                "name": "Post",
                "sql_source": "v_post",
                "fields": [{ "name": "id", "field_type": "Int" }]
            }
        ],
        "queries": [{
            "name": "users",
            "return_type": "User",
            "sql_source": "v_user",
            "returns_list": returns_list,
            "auto_params": { "has_limit": paged, "has_offset": paged }
        }]
    }))
    .unwrap();
    schema.build_indexes();
    let rows = (1..=ROWS)
        .map(|id| JsonbValue::new(json!({ "id": id, "posts": [{ "id": id }] })))
        .collect();
    let adapter = FailingAdapter::new().with_response("v_user", rows).paging();
    Arc::new(Executor::with_config(schema, Arc::new(adapter), config))
}

/// A config whose deepest `offset` is `max_offset`.
fn max_offset(max_offset: Option<u32>) -> RuntimeConfig {
    RuntimeConfig {
        max_offset,
        ..RuntimeConfig::default()
    }
}

/// A config whose depth gate admits `max_depth` levels.
fn max_depth(max_depth: usize) -> RuntimeConfig {
    RuntimeConfig {
        query_validation: Some(QueryValidatorConfig {
            max_depth,
            ..QueryValidatorConfig::permissive()
        }),
        ..RuntimeConfig::default()
    }
}

/// Incremental delivery on, in batches of one, over `default`, with tenant [`TENANT`]
/// running on `tenant`.
fn state(default: &Arc<Executor>, tenant: &Arc<Executor>) -> AppState {
    let mut state = AppState::new(Arc::clone(default));
    state.graphql_incremental_enabled = true;
    state.graphql_incremental_batch_size = 1;
    let registry = TenantExecutorRegistry::new(Arc::clone(&state.executor));
    registry.upsert(TENANT, Arc::clone(tenant));
    state.with_tenant_registry(Arc::new(registry))
}

/// The SSE body `document` is answered with as tenant [`TENANT`]. A delivery that has not
/// ended within five seconds, or has written more than 65 536 bytes, fails the test.
async fn answer(state: AppState, document: &str) -> String {
    let router = Router::new().route("/graphql", post(graphql_handler)).with_state(state);
    let mut request = Request::builder()
        .method("POST")
        .uri("/graphql")
        .header("content-type", "application/json")
        .header("accept", "text/event-stream")
        .body(Body::from(serde_json::to_vec(&json!({ "query": document })).unwrap()))
        .unwrap();
    request.extensions_mut().insert(ServicePrincipal(principal()));
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = tokio::time::timeout(
        Duration::from_secs(5),
        axum::body::to_bytes(response.into_body(), 64 * 1024),
    )
    .await
    .unwrap_or_else(|_| panic!("{document}: the delivery did not end"))
    .unwrap_or_else(|e| panic!("{document}: the delivery wrote over 65 536 bytes: {e}"));
    let body = String::from_utf8_lossy(&bytes).into_owned();
    assert!(
        [
            StatusCode::OK,
            StatusCode::BAD_REQUEST,
            StatusCode::FORBIDDEN
        ]
        .contains(&status),
        "{status}: {body}"
    );
    body
}

/// The `data` payloads of an SSE body, in order.
fn payloads(body: &str) -> Vec<Value> {
    body.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter_map(|data| serde_json::from_str(data.trim()).ok())
        .collect()
}

/// The ids of every `User` an SSE body delivered, across its batches.
fn delivered_ids(body: &str) -> Vec<i64> {
    let mut users = Vec::new();
    for payload in payloads(body) {
        users.extend(payload["data"]["users"].as_array().cloned().unwrap_or_default());
        for item in payload["incremental"].as_array().into_iter().flatten() {
            users.extend(item["items"].as_array().cloned().unwrap_or_default());
        }
    }
    users.iter().filter_map(|user| user["id"].as_i64()).collect()
}

const STREAMED: &str = "{ users @stream(initialCount: 1) { id } }";

/// Reads `max_offset` 1 deep at most where it is set: its last batch is at offset 2.
const DEEP: &str = "{ users(limit: 3) @stream(initialCount: 1) { id } }";

/// Three levels deep, with its `posts` deferred.
const DEFERRED: &str = "{ users { id ... @defer { posts { id } } } }";

/// A root `@stream` on a tenant's `users` that reads one object is refused before any
/// batch, where the default's `users` is a list.
#[tokio::test]
async fn a_root_stream_on_a_tenants_object_is_refused() {
    let state = state(
        &executor(Users::Paged, RuntimeConfig::default()),
        &executor(Users::Object, RuntimeConfig::default()),
    );
    let body = answer(state, STREAMED).await;
    assert!(body.contains("@stream requires a list-returning query field"), "{body}");
}

/// A root `@stream` on a tenant's list is served in batches, where the default's `users`
/// reads one object.
#[tokio::test]
async fn a_root_stream_on_a_tenants_list_is_served() {
    let state = state(
        &executor(Users::Object, RuntimeConfig::default()),
        &executor(Users::Paged, RuntimeConfig::default()),
    );
    let body = answer(state, STREAMED).await;
    assert_eq!(delivered_ids(&body), [1, 2, 3], "{body}");
}

/// A root `@stream` on a tenant's list that accepts no `limit` or `offset` is refused
/// before any batch, where the default's list accepts both.
#[tokio::test]
async fn a_root_stream_on_a_tenants_list_without_a_page_is_refused() {
    let state = state(
        &executor(Users::Paged, RuntimeConfig::default()),
        &executor(Users::Unpaged, RuntimeConfig::default()),
    );
    let body = answer(state, STREAMED).await;
    assert!(
        body.contains("@stream requires the query to accept limit and offset parameters"),
        "{body}"
    );
}

/// A root `@stream` on a tenant's list that accepts `limit` and `offset` is served in
/// batches, where the default's list accepts neither.
#[tokio::test]
async fn a_root_stream_on_a_tenants_list_with_a_page_is_served() {
    let state = state(
        &executor(Users::Unpaged, RuntimeConfig::default()),
        &executor(Users::Paged, RuntimeConfig::default()),
    );
    let body = answer(state, STREAMED).await;
    assert_eq!(delivered_ids(&body), [1, 2, 3], "{body}");
}

/// A stream whose last batch reads past the tenant's `max_offset` is refused before any
/// batch, where the default sets none.
#[tokio::test]
async fn a_root_stream_past_the_tenants_max_offset_is_refused_before_any_batch() {
    let state = state(
        &executor(Users::Paged, max_offset(None)),
        &executor(Users::Paged, max_offset(Some(1))),
    );
    let body = answer(state, DEEP).await;
    assert!(
        body.contains("@stream reads its list in batches, the last at offset 2"),
        "{body}"
    );
    assert!(payloads(&body).iter().all(|p| p["data"].is_null()), "no batch ran: {body}");
}

/// A stream within the tenant's `max_offset` is served, where the default's would refuse it.
#[tokio::test]
async fn a_root_stream_within_the_tenants_max_offset_is_served() {
    let state = state(
        &executor(Users::Paged, max_offset(Some(1))),
        &executor(Users::Paged, max_offset(None)),
    );
    let body = answer(state, DEEP).await;
    assert_eq!(delivered_ids(&body), [1, 2, 3], "{body}");
}

/// A `@defer` within the tenant's depth is delivered split, where the default's depth
/// limit is below it.
#[tokio::test]
async fn a_deferred_delivery_within_the_tenants_depth_is_split() {
    let state =
        state(&executor(Users::Paged, max_depth(1)), &executor(Users::Paged, max_depth(20)));
    let body = answer(state, DEFERRED).await;
    assert!(payloads(&body).len() > 1, "split into its deferred part: {body}");
}

/// A `@defer` past the tenant's depth is refused, where the default's depth admits it.
#[tokio::test]
async fn a_deferred_delivery_past_the_tenants_depth_is_refused() {
    let state =
        state(&executor(Users::Paged, max_depth(20)), &executor(Users::Paged, max_depth(1)));
    let body = answer(state, DEFERRED).await;
    assert!(body.contains("Query too deep: 3 levels (max: 1)"), "{body}");
}

/// A request refused both for its tenant and for its `@stream` placement gets the tenant
/// refusal: the tenant is looked up before the delivery is planned, and the one record is
/// the tenant's. The control: the same request from a registered tenant is refused for
/// its placement alone, which writes no record.
#[tokio::test]
async fn a_request_refused_for_its_tenant_and_its_stream_gets_the_tenant_refusal() {
    for (users, document) in [
        (Users::Object, STREAMED),
        (
            Users::Paged,
            "{ users @stream(initialCount: 1) { id ... @defer { posts { id } } } }",
        ),
    ] {
        let default = executor(users, RuntimeConfig::default());
        let body = answer(state(&default, &default), document).await;
        assert!(body.contains("@stream"), "{document}: {body}");
        #[cfg(feature = "auth")]
        {
            let records = crate::admission::audit::captured::take_entries();
            assert!(records.is_empty(), "the document refusal writes none: {records:?}");
        }
        let mut state = AppState::new(Arc::clone(&default));
        state.graphql_incremental_enabled = true;
        let registry = TenantExecutorRegistry::new(Arc::clone(&state.executor));
        let state = state.with_tenant_registry(Arc::new(registry));
        let body = answer(state, document).await;
        assert!(body.contains("is not registered"), "{document}: {body}");
        assert!(!body.contains("@stream"), "{document}: {body}");
        #[cfg(feature = "auth")]
        {
            let context = crate::admission::audit::captured::take_the_tenant_refusal("dispatch");
            assert!(context.contains("requested_tenant=\"acme\""), "{context}");
        }
    }
}
