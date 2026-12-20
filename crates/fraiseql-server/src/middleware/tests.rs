//! Tests for `middleware/` modules.
#![allow(unused_imports)] // Reason: blanket re-exports for test convenience

mod auth_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable
    #![allow(clippy::cast_precision_loss)] // Reason: test fixture values are small; precision is irrelevant
    #![allow(clippy::cast_sign_loss)] // Reason: test fixture values are non-negative
    #![allow(clippy::cast_possible_truncation)] // Reason: test fixture values are small
    #![allow(clippy::cast_possible_wrap)] // Reason: test fixture values are small
    #![allow(clippy::missing_panics_doc)] // Reason: test code
    #![allow(clippy::missing_errors_doc)] // Reason: test code
    #![allow(missing_docs)] // Reason: test module
    #![allow(clippy::items_after_statements)] // Reason: test-local helpers defined next to their use

    use axum::{
        Router,
        body::Body,
        http::{Request, StatusCode},
        middleware,
        routing::get,
    };
    use tower::ServiceExt;

    use super::super::auth::{BearerAuthState, bearer_auth_middleware, constant_time_compare};

    async fn protected_handler() -> &'static str {
        "secret data"
    }

    fn create_test_app(token: &str) -> Router {
        let auth_state = BearerAuthState::new(token.to_string());

        Router::new()
            .route("/protected", get(protected_handler))
            .layer(middleware::from_fn_with_state(auth_state, bearer_auth_middleware))
    }

    #[tokio::test]
    async fn test_valid_token_allows_access() {
        let app = create_test_app("secret-token-12345");

        let request = Request::builder()
            .uri("/protected")
            .header("Authorization", "Bearer secret-token-12345")
            .body(Body::empty())
            .unwrap();

        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_missing_auth_header_returns_401() {
        let app = create_test_app("secret-token-12345");

        let request = Request::builder().uri("/protected").body(Body::empty()).unwrap();

        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(response.headers().contains_key("www-authenticate"));
    }

    #[tokio::test]
    async fn test_invalid_auth_format_returns_401() {
        let app = create_test_app("secret-token-12345");

        let request = Request::builder()
            .uri("/protected")
            .header("Authorization", "Basic dXNlcjpwYXNz") // Basic auth, not Bearer
            .body(Body::empty())
            .unwrap();

        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_wrong_token_returns_403() {
        let app = create_test_app("secret-token-12345");

        let request = Request::builder()
            .uri("/protected")
            .header("Authorization", "Bearer wrong-token")
            .body(Body::empty())
            .unwrap();

        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    /// `Bearer ` with nothing after it presents no credential: refused as malformed (401,
    /// with a challenge), like any other header that is not `Bearer <token>`, and not as
    /// a wrong token (403).
    #[tokio::test]
    async fn an_empty_bearer_credential_is_malformed() {
        let app = create_test_app("secret-token-12345");

        let request = Request::builder()
            .uri("/protected")
            .header("Authorization", "Bearer ")
            .body(Body::empty())
            .unwrap();

        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn test_constant_time_compare_equal() {
        assert!(constant_time_compare("hello", "hello"));
        assert!(constant_time_compare("", ""));
        assert!(constant_time_compare("a-long-token-123", "a-long-token-123"));
    }

    #[test]
    fn test_constant_time_compare_not_equal() {
        assert!(!constant_time_compare("hello", "world"));
        assert!(!constant_time_compare("hello", "hello!"));
        assert!(!constant_time_compare("hello", "hell"));
        assert!(!constant_time_compare("abc", "abd"));
    }

    #[test]
    fn test_constant_time_compare_different_lengths() {
        assert!(!constant_time_compare("short", "longer-string"));
        assert!(!constant_time_compare("", "notempty"));
    }

    #[test]
    fn test_subtle_compare_identical_tokens() {
        assert!(constant_time_compare("x", "x"));
        assert!(constant_time_compare(
            "super-secret-32-char-admin-token",
            "super-secret-32-char-admin-token"
        ));
    }

    #[test]
    fn test_subtle_compare_off_by_one_byte() {
        assert!(!constant_time_compare("token-abc", "token-abd")); // last byte differs
        assert!(!constant_time_compare("Aoken-abc", "token-abc")); // first byte differs
    }

    #[test]
    fn test_subtle_compare_empty_strings() {
        assert!(constant_time_compare("", ""));
        assert!(!constant_time_compare("", "a"));
        assert!(!constant_time_compare("a", ""));
    }

    // ── S48 brute-force rate limiter tests ──────────────────────────────────

    #[test]
    fn test_failure_limiter_not_blocked_initially() {
        let limiter = super::super::auth::FailureLimiter::new(3);
        assert!(!limiter.is_blocked("1.2.3.4"));
    }

    #[test]
    fn test_failure_limiter_blocks_after_max_failures() {
        let limiter = super::super::auth::FailureLimiter::new(3);
        assert!(!limiter.record_failure("1.2.3.4")); // 1st → not blocked
        assert!(!limiter.record_failure("1.2.3.4")); // 2nd → not blocked
        assert!(limiter.record_failure("1.2.3.4")); // 3rd → now blocked
        assert!(limiter.is_blocked("1.2.3.4"));
    }

    #[test]
    fn test_failure_limiter_independent_per_ip() {
        let limiter = super::super::auth::FailureLimiter::new(2);
        limiter.record_failure("10.0.0.1");
        limiter.record_failure("10.0.0.1");
        assert!(limiter.is_blocked("10.0.0.1"));
        // Different IP should not be blocked.
        assert!(!limiter.is_blocked("10.0.0.2"));
    }

    // ── #731: the per-IP map must not grow without bound ────────────────────

    /// Records were only ever removed on a *successful* authentication, so a
    /// stream of failures from changing source addresses grew the `DashMap`
    /// forever — a slow memory leak any unauthenticated caller could drive.
    #[test]
    fn expired_records_are_evicted_once_the_map_is_large() {
        use super::super::auth::FailureLimiter;

        let limiter = FailureLimiter::new(3);
        let now = 10 * FailureLimiter::WINDOW_SECS;

        // 2000 distinct IPs whose windows expired long ago — a botnet's worth of
        // one-shot failed attempts.
        for i in 0..2000 {
            limiter.record_failure_at(&format!("10.0.{}.{}", i / 256, i % 256), 0);
        }
        assert_eq!(limiter.record_count(), 2000, "precondition: the records are present");

        limiter.evict_expired(now);
        assert_eq!(
            limiter.record_count(),
            0,
            "#731: records older than the retention window must be evicted"
        );
    }

    /// Counterweight: eviction must not drop a record whose window is still live,
    /// or an attacker could clear their own counter by flooding the map.
    #[test]
    fn eviction_keeps_records_still_inside_their_window() {
        use super::super::auth::FailureLimiter;

        let limiter = FailureLimiter::new(3);
        let now = 10 * FailureLimiter::WINDOW_SECS;

        for i in 0..2000 {
            limiter.record_failure_at(&format!("10.0.{}.{}", i / 256, i % 256), 0);
        }
        limiter.record_failure_at("192.0.2.7", now);

        limiter.evict_expired(now);
        assert_eq!(
            limiter.record_count(),
            1,
            "#731: the live record must survive the sweep that clears the dead ones"
        );
        assert_eq!(limiter.failure_count("192.0.2.7"), 1);
    }

    #[tokio::test]
    async fn test_middleware_returns_429_after_max_failures() {
        // Use max_failures = 2 so the test does not send too many requests.
        let auth_state = BearerAuthState::with_max_failures("correct-token".to_string(), 2);
        let app = Router::new()
            .route("/protected", get(protected_handler))
            .layer(middleware::from_fn_with_state(auth_state, bearer_auth_middleware));

        // Two bad attempts (from unknown peer since ConnectInfo not wired in tests).
        for _ in 0..2 {
            let req = Request::builder()
                .uri("/protected")
                .header("Authorization", "Bearer wrong-token")
                .body(Body::empty())
                .unwrap();
            let _ = app.clone().oneshot(req).await.unwrap();
        }

        // Third attempt should be 429 (already blocked after 2 failures).
        let req = Request::builder()
            .uri("/protected")
            .header("Authorization", "Bearer wrong-token")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn a_success_does_not_clear_the_failure_count() {
        let auth_state = BearerAuthState::with_max_failures("good-token".to_string(), 2);
        let app = Router::new()
            .route("/protected", get(protected_handler))
            .layer(middleware::from_fn_with_state(auth_state, bearer_auth_middleware));

        // One bad attempt, then a successful one.
        let bad_req = Request::builder()
            .uri("/protected")
            .header("Authorization", "Bearer bad-token")
            .body(Body::empty())
            .unwrap();
        let r = app.clone().oneshot(bad_req).await.unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);

        let good_req = Request::builder()
            .uri("/protected")
            .header("Authorization", "Bearer good-token")
            .body(Body::empty())
            .unwrap();
        let r = app.clone().oneshot(good_req).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);

        // The success leaves the first failure counted: the next bad attempt is the
        // second of a budget of two, so it is refused as too many.
        let bad_req2 = Request::builder()
            .uri("/protected")
            .header("Authorization", "Bearer bad-token")
            .body(Body::empty())
            .unwrap();
        let r = app.oneshot(bad_req2).await.unwrap();
        assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[test]
    fn test_admin_auth_max_failures_default_is_ten() {
        use crate::server_config::ServerConfig;
        let cfg = ServerConfig::default();
        assert_eq!(cfg.admin_auth_max_failures, 10);
    }
}

mod content_type_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable
    #![allow(clippy::cast_precision_loss)] // Reason: test fixture values are small; precision is irrelevant
    #![allow(clippy::cast_sign_loss)] // Reason: test fixture values are non-negative
    #![allow(clippy::cast_possible_truncation)] // Reason: test fixture values are small
    #![allow(clippy::cast_possible_wrap)] // Reason: test fixture values are small
    #![allow(clippy::missing_panics_doc)] // Reason: test code
    #![allow(clippy::missing_errors_doc)] // Reason: test code
    #![allow(missing_docs)] // Reason: test module
    #![allow(clippy::items_after_statements)] // Reason: test-local helpers defined next to their use

    use axum::{
        Router,
        body::Body,
        http::{Request, StatusCode, header::CONTENT_TYPE},
        middleware,
        routing::post,
    };
    use tower::ServiceExt;

    use super::super::content_type::require_json_content_type;

    async fn echo_handler() -> &'static str {
        "ok"
    }

    fn app() -> Router {
        Router::new()
            .route("/graphql", post(echo_handler))
            .layer(middleware::from_fn(require_json_content_type))
    }

    #[tokio::test]
    async fn text_plain_rejected_with_415() {
        let res = app()
            .oneshot(
                Request::post("/graphql")
                    .header(CONTENT_TYPE, "text/plain")
                    .body(Body::from(r#"{"query":"{ __typename }"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }

    #[tokio::test]
    async fn form_urlencoded_rejected_with_415() {
        let res = app()
            .oneshot(
                Request::post("/graphql")
                    .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from("query=%7B+__typename+%7D"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }

    #[tokio::test]
    async fn application_json_passes() {
        let res = app()
            .oneshot(
                Request::post("/graphql")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"query":"{ __typename }"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn application_json_with_charset_passes() {
        let res = app()
            .oneshot(
                Request::post("/graphql")
                    .header(CONTENT_TYPE, "application/json; charset=utf-8")
                    .body(Body::from(r#"{"query":"{ __typename }"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn get_request_passes_without_content_type() {
        let app = Router::new()
            .route("/graphql", axum::routing::get(echo_handler))
            .layer(middleware::from_fn(require_json_content_type));

        let res = app
            .oneshot(Request::get("/graphql").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn missing_content_type_rejected() {
        let res = app()
            .oneshot(
                Request::post("/graphql")
                    .body(Body::from(r#"{"query":"{ __typename }"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
}

mod cors_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

    use super::super::cors::{cors_layer, cors_layer_restricted, security_headers_middleware};

    /// The `Access-Control-Allow-Origin` a request from `origin` gets back through `layer`.
    async fn allowed_origin(layer: tower_http::cors::CorsLayer, origin: &str) -> Option<String> {
        let app = Router::new().route("/", get(ok_handler)).layer(layer);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header("origin", origin)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        resp.headers()
            .get("access-control-allow-origin")
            .map(|v| v.to_str().unwrap().to_owned())
    }

    #[tokio::test]
    async fn test_cors_layer_creation() {
        assert_eq!(
            allowed_origin(cors_layer(), "https://anyone.example").await.as_deref(),
            Some("*"),
            "the development layer allows every origin"
        );
    }

    #[tokio::test]
    async fn test_cors_layer_restricted() {
        let origins = vec!["https://example.com".to_string()];
        assert_eq!(
            allowed_origin(cors_layer_restricted(&origins), "https://example.com")
                .await
                .as_deref(),
            Some("https://example.com"),
        );
        assert_eq!(
            allowed_origin(cors_layer_restricted(&origins), "https://other.example").await,
            None,
            "an origin not on the list is not allowed"
        );
    }

    #[tokio::test]
    async fn test_cors_layer_restricted_empty_origins() {
        let origins = vec![];
        assert_eq!(
            allowed_origin(cors_layer_restricted(&origins), "https://example.com").await,
            None,
            "an empty list allows no origin"
        );
    }

    #[tokio::test]
    async fn test_cors_layer_restricted_invalid_origin() {
        // A value that is not a valid header is dropped; the rest of the list still holds.
        let origins = vec![
            "https://bad\n.example".to_string(),
            "https://valid.com".to_string(),
        ];
        assert_eq!(
            allowed_origin(cors_layer_restricted(&origins), "https://valid.com")
                .await
                .as_deref(),
            Some("https://valid.com"),
        );
        assert_eq!(
            allowed_origin(cors_layer_restricted(&origins), "https://other.example").await,
            None,
        );
    }

    use axum::{Router, body::Body, http::Request, middleware, routing::get};
    use tower::ServiceExt;

    async fn ok_handler() -> &'static str {
        "ok"
    }

    fn sec_app() -> Router {
        Router::new()
            .route("/", get(ok_handler))
            .layer(middleware::from_fn(security_headers_middleware))
    }

    #[tokio::test]
    async fn test_security_headers_nosniff_present() {
        let resp = sec_app()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.headers().get("x-content-type-options").unwrap(), "nosniff");
    }

    #[tokio::test]
    async fn test_security_headers_frame_options_deny() {
        let resp = sec_app()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.headers().get("x-frame-options").unwrap(), "DENY");
    }

    #[tokio::test]
    async fn test_security_headers_xss_protection_zero() {
        let resp = sec_app()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            resp.headers().get("x-xss-protection").unwrap(),
            "0",
            "X-XSS-Protection must be 0 (legacy auditor disabled)"
        );
    }

    #[tokio::test]
    async fn test_cors_layer_config_comprehensive() {
        let origins = vec![
            "https://example.com".to_string(),
            "https://app.example.com".to_string(),
        ];
        for origin in &origins {
            assert_eq!(
                allowed_origin(cors_layer_restricted(&origins), origin).await.as_deref(),
                Some(origin.as_str()),
            );
        }
        assert_eq!(
            allowed_origin(cors_layer_restricted(&origins), "https://evil.example.com").await,
            None,
        );

        let app = Router::new().route("/", get(ok_handler)).layer(cors_layer_restricted(&origins));
        let preflight = app
            .oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri("/")
                    .header("origin", "https://app.example.com")
                    .header("access-control-request-method", "POST")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let header = |name: &str| {
            preflight
                .headers()
                .get(name)
                .map_or_else(String::new, |v| v.to_str().unwrap().to_lowercase())
        };
        assert_eq!(header("access-control-allow-methods"), "get,post,options");
        assert_eq!(header("access-control-allow-headers"), "content-type,authorization");
    }
}

mod header_limits_tests {
    use axum::{Router, body::Body, middleware, routing::get};
    use http::{Request, StatusCode};
    use tower::ServiceExt;

    use super::super::header_limits::header_limits_middleware;

    async fn ok_handler() -> &'static str {
        "ok"
    }

    fn test_app(max_count: usize, max_bytes: usize) -> Router {
        Router::new()
            .route("/", get(ok_handler))
            .layer(middleware::from_fn(move |req, next| {
                header_limits_middleware(req, next, max_count, max_bytes)
            }))
    }

    #[tokio::test]
    async fn accepts_request_within_limits() {
        let app = test_app(10, 4096);
        let req = Request::builder()
            .uri("/")
            .header("x-test", "value")
            .body(Body::empty())
            .expect("Reason: test request builder should not fail");

        let resp = app.oneshot(req).await.expect("Reason: oneshot should not fail in test");
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn rejects_too_many_headers() {
        let app = test_app(3, 65_536);
        let mut builder = Request::builder().uri("/");
        for i in 0..10 {
            builder = builder.header(format!("x-test-{i}"), "value");
        }
        let req = builder
            .body(Body::empty())
            .expect("Reason: test request builder should not fail");

        let resp = app.oneshot(req).await.expect("Reason: oneshot should not fail in test");
        assert_eq!(resp.status(), StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE);
    }

    #[tokio::test]
    async fn rejects_headers_too_large() {
        let app = test_app(100, 64); // 64-byte total limit
        let req = Request::builder()
            .uri("/")
            .header("x-large", "a]".repeat(100))
            .body(Body::empty())
            .expect("Reason: test request builder should not fail");

        let resp = app.oneshot(req).await.expect("Reason: oneshot should not fail in test");
        assert_eq!(resp.status(), StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE);
    }

    #[tokio::test]
    async fn accepts_at_exact_count_limit() {
        let app = test_app(5, 65_536);
        let mut builder = Request::builder().uri("/");
        for i in 0..5 {
            builder = builder.header(format!("x-h-{i}"), "v");
        }
        let req = builder
            .body(Body::empty())
            .expect("Reason: test request builder should not fail");

        let resp = app.oneshot(req).await.expect("Reason: oneshot should not fail in test");
        assert_eq!(resp.status(), StatusCode::OK);
    }
}

mod metrics_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable
    #![allow(clippy::cast_precision_loss)] // Reason: test fixture values are small; precision is irrelevant
    #![allow(clippy::cast_sign_loss)] // Reason: test fixture values are non-negative
    #![allow(clippy::cast_possible_truncation)] // Reason: test fixture values are small
    #![allow(clippy::cast_possible_wrap)] // Reason: test fixture values are small
    #![allow(clippy::missing_panics_doc)] // Reason: test code
    #![allow(clippy::missing_errors_doc)] // Reason: test code
    #![allow(missing_docs)] // Reason: test module
    #![allow(clippy::items_after_statements)] // Reason: test-local helpers defined next to their use

    use std::sync::{Arc, atomic::Ordering};

    use axum::{
        Router,
        body::Body,
        http::{Request, StatusCode},
        middleware,
        routing::get,
    };
    use tower::ServiceExt;

    use super::super::metrics::metrics_middleware;
    use crate::metrics_server::MetricsCollector;

    async fn ok_handler() -> StatusCode {
        StatusCode::OK
    }

    async fn bad_request_handler() -> StatusCode {
        StatusCode::BAD_REQUEST
    }

    async fn internal_error_handler() -> StatusCode {
        StatusCode::INTERNAL_SERVER_ERROR
    }

    #[tokio::test]
    async fn test_metrics_middleware_counts_requests() {
        let metrics = Arc::new(MetricsCollector::new());

        let app = Router::new()
            .route("/ok", get(ok_handler))
            .layer(middleware::from_fn_with_state(metrics.clone(), metrics_middleware));

        let request = Request::builder().uri("/ok").body(Body::empty()).unwrap();

        let _response = app.oneshot(request).await.unwrap();

        assert_eq!(metrics.http_requests_total.load(Ordering::Relaxed), 1);
        assert_eq!(metrics.http_responses_2xx.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn test_metrics_middleware_tracks_4xx() {
        let metrics = Arc::new(MetricsCollector::new());

        let app = Router::new()
            .route("/bad", get(bad_request_handler))
            .layer(middleware::from_fn_with_state(metrics.clone(), metrics_middleware));

        let request = Request::builder().uri("/bad").body(Body::empty()).unwrap();

        let _response = app.oneshot(request).await.unwrap();

        assert_eq!(metrics.http_requests_total.load(Ordering::Relaxed), 1);
        assert_eq!(metrics.http_responses_4xx.load(Ordering::Relaxed), 1);
        assert_eq!(metrics.http_responses_2xx.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn test_metrics_middleware_tracks_5xx() {
        let metrics = Arc::new(MetricsCollector::new());

        let app = Router::new()
            .route("/error", get(internal_error_handler))
            .layer(middleware::from_fn_with_state(metrics.clone(), metrics_middleware));

        let request = Request::builder().uri("/error").body(Body::empty()).unwrap();

        let _response = app.oneshot(request).await.unwrap();

        assert_eq!(metrics.http_requests_total.load(Ordering::Relaxed), 1);
        assert_eq!(metrics.http_responses_5xx.load(Ordering::Relaxed), 1);
    }
}

mod oidc_auth_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

    use axum::http::header;

    use super::super::oidc_auth::{AuthUser, OidcAuthState};
    use crate::admission::credential::access_cookie;

    #[test]
    fn test_auth_user_clone() {
        use fraiseql_core::security::AuthenticatedUser;
        use fraiseql_time::Timestamp;

        let user = AuthenticatedUser {
            user_id:      fraiseql_core::types::UserId::new("user123"),
            scopes:       vec!["read".to_string()],
            expires_at:   fraiseql_core::fraiseql_time::Timestamp::now(),
            email:        None,
            display_name: None,
            extra_claims: std::collections::HashMap::new(),
            provenance:   fraiseql_core::security::Provenance::BearerToken,
        };

        let auth_user = AuthUser(user);
        let cloned = auth_user.clone();

        assert_eq!(auth_user.0.user_id, cloned.0.user_id);
    }

    #[test]
    fn test_oidc_auth_state_clone() {
        fn assert_clone<T: Clone>() {}
        assert_clone::<OidcAuthState>();
    }

    #[test]
    fn test_cookie_fallback_extracts_token() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            header::COOKIE,
            "__Host-access_token=my.jwt.token; Path=/; SameSite=Strict".parse().unwrap(),
        );

        let token = access_cookie(&headers);
        assert_eq!(token.as_deref(), Some("my.jwt.token"));
    }

    #[test]
    fn test_cookie_fallback_strips_rfc6265_quotes() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(header::COOKIE, "__Host-access_token=\"my.jwt.token\"".parse().unwrap());

        let token = access_cookie(&headers);
        assert_eq!(token.as_deref(), Some("my.jwt.token"));
    }

    #[test]
    fn test_cookie_fallback_absent_returns_none() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(header::COOKIE, "session=abc; other=xyz".parse().unwrap());

        let token = access_cookie(&headers);
        assert!(token.is_none());
    }

    #[test]
    fn test_cookie_fallback_no_cookie_header_returns_none() {
        let headers = axum::http::HeaderMap::new();
        let token = access_cookie(&headers);
        assert!(token.is_none());
    }

    #[test]
    fn test_cookie_fallback_multiple_cookies_finds_correct_one() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            header::COOKIE,
            "session=abc; __Host-access_token=correct.token; csrf=xyz".parse().unwrap(),
        );

        let token = access_cookie(&headers);
        assert_eq!(token.as_deref(), Some("correct.token"));
    }

    /// Each form the `Cookie` headers take, as the access-cookie reader reads them: every
    /// `Cookie` header in order, the first `__Host-access_token` whose value is not empty,
    /// its quotes stripped; an empty value, and a header that is not visible ASCII, hold
    /// none.
    #[test]
    fn each_form_of_the_cookie_headers_is_read_as_sent() {
        let cases: [(&str, Vec<&[u8]>, Option<&str>); 14] = [
            ("no cookie header", vec![], None),
            ("the access cookie", vec![b"__Host-access_token=t0k"], Some("t0k")),
            ("an empty value", vec![b"__Host-access_token="], None),
            ("an empty quoted value", vec![b"__Host-access_token=\"\""], None),
            (
                "an empty value, then a value",
                vec![b"__Host-access_token=; __Host-access_token=two"],
                Some("two"),
            ),
            (
                "an empty value, then a value in a second header",
                vec![b"__Host-access_token=", b"__Host-access_token=two"],
                Some("two"),
            ),
            ("a quoted value", vec![b"__Host-access_token=\"t0k\""], Some("t0k")),
            (
                "spaces around the pair",
                vec![b"a=1;   __Host-access_token=t0k  ; b=2"],
                Some("t0k"),
            ),
            (
                "two access cookies",
                vec![b"__Host-access_token=one; __Host-access_token=two"],
                Some("one"),
            ),
            ("another name's prefix", vec![b"x__Host-access_token=t0k"], None),
            (
                "in a second cookie header",
                vec![b"a=1", b"__Host-access_token=t0k"],
                Some("t0k"),
            ),
            (
                "in a first and a second header",
                vec![b"__Host-access_token=one", b"__Host-access_token=two"],
                Some("one"),
            ),
            (
                "a first header that is not visible ASCII",
                vec![b"a=\xf6; __Host-access_token=t0k"],
                None,
            ),
            (
                "a first header that is not visible ASCII, the cookie in a second",
                vec![
                    b"a=\xf6; __Host-access_token=one",
                    b"__Host-access_token=two",
                ],
                Some("two"),
            ),
        ];
        for (form, values, expected) in cases {
            let mut headers = axum::http::HeaderMap::new();
            for value in values {
                headers.append(header::COOKIE, axum::http::HeaderValue::from_bytes(value).unwrap());
            }
            assert_eq!(access_cookie(&headers).as_deref(), expected, "{form}");
        }
    }
}

mod trace_tests {
    use super::super::trace::trace_layer;

    #[test]
    fn test_trace_layer_creation() {
        let _layer = trace_layer();
    }
}
