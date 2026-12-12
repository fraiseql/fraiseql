//! An `@stream` delivery ended because its principal may no longer be served is recorded
//! once, at `recheck`: an expired or a revoked token as `auth_failure`, at the re-check
//! before a continuation batch. A delivery that runs to its end writes no record.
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
    db::types::JsonbValue, fraiseql_time::jiff::SignedDuration, runtime::Executor,
    schema::CompiledSchema,
};
use fraiseql_test_utils::failing_adapter::FailingAdapter;
use futures::StreamExt as _;
use serde_json::json;
use tower::ServiceExt as _;

use crate::{
    admission::{TOKEN_EXPIRED, TOKEN_REVOKED},
    middleware::{
        oidc_auth::AuthUser,
        stream_auth::closes::{
            HOUR, assert_no_record, bearer, claims, revoked, take_the_close, unrevoked,
        },
    },
    routes::graphql::{AppState, graphql_handler},
    token_revocation::TokenRevocationManager,
};

/// Delivered one row per batch: the first, then a continuation batch per row after it.
const STREAMED: &str = "{ users @stream(initialCount: 1) { id } }";
const ROWS: usize = 3;

/// `users`, a paged list over [`ROWS`] rows.
fn executor() -> Arc<Executor> {
    let mut schema: CompiledSchema = serde_json::from_value(json!({
        "types": [{
            "name": "User",
            "sql_source": "v_user",
            "fields": [{ "name": "id", "field_type": "Int" }]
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
    let rows = (1..=ROWS).map(|id| JsonbValue::new(json!({ "id": id }))).collect();
    let adapter = FailingAdapter::new().with_response("v_user", rows).paging();
    Arc::new(Executor::new(schema, Arc::new(adapter)))
}

/// The SSE body [`STREAMED`] is answered with, as a principal whose token expires
/// `expires_in` from now, re-checked against `revocation`. The client reads the first
/// frame, then waits `before_the_rest` before it reads on.
async fn delivered(
    expires_in: SignedDuration,
    revocation: Arc<TokenRevocationManager>,
    before_the_rest: Duration,
) -> String {
    let mut state = AppState::new(executor()).with_revocation_manager(revocation);
    state.graphql_incremental_enabled = true;
    state.graphql_incremental_batch_size = 1;
    let router = Router::new().route("/graphql", post(graphql_handler)).with_state(state);
    let mut request = Request::builder()
        .method("POST")
        .uri("/graphql")
        .header("content-type", "application/json")
        .header("accept", "text/event-stream")
        .body(Body::from(serde_json::to_vec(&json!({ "query": STREAMED })).unwrap()))
        .unwrap();
    request.extensions_mut().insert(AuthUser(bearer(expires_in)));
    request.extensions_mut().insert(claims());
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK, "the delivery opens");
    let read = async {
        let mut frames = response.into_body().into_data_stream();
        let first = frames.next().await.unwrap().unwrap();
        let mut body = String::from_utf8_lossy(&first).into_owned();
        tokio::time::sleep(before_the_rest).await;
        while let Some(frame) = frames.next().await {
            body.push_str(&String::from_utf8_lossy(&frame.unwrap()));
        }
        body
    };
    tokio::time::timeout(Duration::from_secs(10), read)
        .await
        .expect("the delivery ends")
}

/// The token of [`an_expired_token_is_recorded_once_at_the_recheck_that_ends_the_delivery`]
/// is valid for the first batch, and expired by the time the client reads on.
const VALID_FOR: SignedDuration = SignedDuration::from_secs(1);
const PAST_EXPIRY: Duration = Duration::from_millis(1100);

/// A token expired since the delivery opened ends it at the first continuation batch's
/// re-check, recorded once: the delivery ends there, and runs no later batch.
#[tokio::test]
async fn an_expired_token_is_recorded_once_at_the_recheck_that_ends_the_delivery() {
    let body = delivered(VALID_FOR, unrevoked(), PAST_EXPIRY).await;
    assert!(body.contains(&format!("{TOKEN_EXPIRED} during streaming delivery")), "{body}");
    let context = take_the_close("auth_failure", TOKEN_EXPIRED);
    assert!(context.contains("peer_ip=\"unknown\""), "{context}");
}

/// A revoked token ends the delivery at the first continuation batch's re-check.
#[tokio::test]
async fn a_revoked_token_is_recorded_at_the_recheck_that_ends_the_delivery() {
    let body = delivered(HOUR, revoked().await, Duration::ZERO).await;
    assert!(body.contains(&format!("{TOKEN_REVOKED} during streaming delivery")), "{body}");
    take_the_close("auth_failure", TOKEN_REVOKED);
}

/// The control: a delivery whose token stays valid and unrevoked is re-checked before
/// every continuation batch, runs to its end, and writes no record.
#[tokio::test]
async fn a_delivery_that_runs_to_its_end_writes_no_record() {
    let body = delivered(HOUR, unrevoked(), Duration::ZERO).await;
    assert!(body.contains("\"hasNext\":false"), "{body}");
    assert!(!body.contains("during streaming delivery"), "{body}");
    assert_no_record("a delivery that runs to its end");
}
