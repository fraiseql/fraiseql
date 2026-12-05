//! M-xff-limiter: the brute-force limiter must not key on the attacker-controlled
//! `X-Forwarded-For` header — rotating it must not grant a fresh failure budget.
#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
    middleware,
    routing::get,
};
use tower::ServiceExt as _;

use super::{BearerAuthState, bearer_auth_middleware};

async fn protected() -> &'static str {
    "ok"
}

fn wrong_token_request(xff: &str) -> Request<Body> {
    Request::builder()
        .uri("/")
        .header("authorization", "Bearer wrong-token")
        .header("x-forwarded-for", xff)
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn rotating_x_forwarded_for_does_not_refresh_the_failure_budget() {
    let state = BearerAuthState::with_max_failures("correct-token".to_string(), 2);
    let app = Router::new()
        .route("/", get(protected))
        .layer(middleware::from_fn_with_state(state, bearer_auth_middleware));

    // A oneshot sets no ConnectInfo, so the peer key falls back to "unknown" for every
    // request. Each failed attempt carries a DIFFERENT X-Forwarded-For: if the limiter
    // keyed on it, each value would get its own budget and never block. With the XFF
    // fallback removed they share the single "unknown" bucket, so the limit is reached.
    let mut statuses = Vec::new();
    for i in 0..5 {
        let resp = app
            .clone()
            .oneshot(wrong_token_request(&format!("203.0.113.{i}")))
            .await
            .unwrap();
        statuses.push(resp.status());
    }

    assert!(
        statuses.contains(&StatusCode::TOO_MANY_REQUESTS),
        "rotating X-Forwarded-For must still hit the shared rate limit, got {statuses:?}"
    );
}
