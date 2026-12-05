//! M-sec-headers: the security-headers middleware must actually set the headers (it was
//! never layered), and must not clobber a handler that sets its own policy.
#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

use axum::{
    Router,
    body::Body,
    http::{Request, header},
    middleware,
    response::IntoResponse,
    routing::get,
};
use tower::ServiceExt as _;

use super::security_headers_middleware;

#[tokio::test]
async fn sets_all_security_headers() {
    async fn ok() -> &'static str {
        "ok"
    }
    let app = Router::new()
        .route("/", get(ok))
        .layer(middleware::from_fn(security_headers_middleware));

    let resp = app
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();

    let h = resp.headers();
    assert_eq!(h.get("X-Content-Type-Options").unwrap(), "nosniff");
    assert_eq!(h.get("X-Frame-Options").unwrap(), "DENY");
    assert!(h.contains_key("Strict-Transport-Security"));
    assert!(h.contains_key("Referrer-Policy"));
    assert!(h.contains_key("Content-Security-Policy"));
    assert_eq!(h.get("X-XSS-Protection").unwrap(), "0");
}

#[tokio::test]
async fn preserves_handler_set_csp() {
    async fn csp_handler() -> impl IntoResponse {
        (
            [(header::CONTENT_SECURITY_POLICY, "script-src https://cdn.example.com")],
            "html",
        )
    }
    let app = Router::new()
        .route("/", get(csp_handler))
        .layer(middleware::from_fn(security_headers_middleware));

    let resp = app
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();

    // The handler's CSP is preserved (set-if-absent), while the other security headers
    // are still added — so the playground's relaxed CSP survives the global middleware.
    assert_eq!(
        resp.headers().get("Content-Security-Policy").unwrap(),
        "script-src https://cdn.example.com"
    );
    assert_eq!(resp.headers().get("X-Frame-Options").unwrap(), "DENY");
}
