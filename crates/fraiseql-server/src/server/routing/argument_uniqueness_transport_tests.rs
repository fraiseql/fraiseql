//! A document that gives a field or a directive one argument name twice is refused on every
//! transport that accepts a document, with the same message, before anything scores or runs
//! it (§ 5.4.2).
//!
//! The refusal belongs to the one parse every transport shares, so each row here asserts
//! that message: a row that accepted any error would pass on a transport that refused the
//! document for an unrelated reason, such as the empty fixture schema.

#![allow(clippy::unwrap_used)] // Reason: test code, panics acceptable

use std::sync::Arc;

use axum::body::Body;
use fraiseql_core::schema::CompiledSchema;
use fraiseql_test_utils::failing_adapter::FailingAdapter;
use http::Request;
use tower::ServiceExt;

use crate::{server::Server, server_config::ServerConfig};

/// A small first `limit` and a large second one, and a directive given its `if` twice.
const REPEATED: [&str; 2] = [
    "{ posts(limit: 1, limit: 1000) { id } }",
    "{ posts { id @include(if: false, if: true) } }",
];

const REFUSAL: [&str; 2] = [
    "names the argument `limit` twice",
    "names the argument `if` twice",
];

async fn server() -> Server {
    let config = ServerConfig {
        cors_enabled: false,
        enable_graphql_incremental: true,
        ..ServerConfig::default()
    };
    Box::pin(Server::new(
        config,
        CompiledSchema::new(),
        Arc::new(FailingAdapter::new()),
        None,
    ))
    .await
    .expect("a server over an empty schema starts")
}

async fn answer(server: &Server, request: Request<Body>) -> String {
    let state = server.build_app_state();
    let app = server.build_graphql_router(&state);
    let response = app.oneshot(request).await.unwrap();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn post(accept: &str, query: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/graphql")
        .header("content-type", "application/json")
        .header("accept", accept)
        .body(Body::from(serde_json::json!({ "query": query }).to_string()))
        .unwrap()
}

#[tokio::test]
async fn graphql_post_get_and_event_stream_refuse_an_argument_given_twice() {
    let server = server().await;
    for (query, refusal) in REPEATED.into_iter().zip(REFUSAL) {
        let get = Request::builder()
            .method("GET")
            .uri(format!("/graphql?query={}", urlencoding::encode(query)))
            .body(Body::empty())
            .unwrap();
        for (door, request) in [
            ("POST", post("application/json", query)),
            ("GET", get),
            ("POST text/event-stream", post("text/event-stream", query)),
        ] {
            let body = answer(&server, request).await;
            assert!(body.contains(refusal), "{door} answered {query}: {body}");
        }
    }
}

#[cfg(feature = "arrow")]
#[tokio::test]
async fn flight_refuses_an_argument_given_twice() {
    use fraiseql_arrow::QueryExecutor as _;
    use fraiseql_core::{security::SecurityContext, types::UserId};

    let server = server().await;
    let seam = crate::arrow::policy_seam::PolicyGatedExecutor::new(server.build_app_state());
    let user = fraiseql_core::security::auth_middleware::AuthenticatedUser {
        user_id:      UserId::new("flight-argument-user"),
        scopes:       vec!["user".to_string()],
        expires_at:   fraiseql_core::fraiseql_time::Timestamp::now()
            + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
        email:        None,
        display_name: None,
        extra_claims: std::collections::HashMap::new(),
        provenance:   fraiseql_core::security::Provenance::BearerToken,
    };
    let context = SecurityContext::from_user(&user, "req-flight-argument".to_string());
    for (query, refusal) in REPEATED.into_iter().zip(REFUSAL) {
        let error = seam
            .execute_with_security(
                query,
                None,
                &fraiseql_core::security::AdmittedCaller::for_test(context.clone()),
                &fraiseql_arrow::CallerAddress("192.0.2.1".to_string()),
            )
            .await
            .expect_err("Flight refuses an argument given twice");
        assert!(error.to_string().contains(refusal), "Flight answered {query}: {error}");
    }
}
