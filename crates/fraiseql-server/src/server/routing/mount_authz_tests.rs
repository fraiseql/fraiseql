//! Phase 03 C6 fail-closed mount tests (M-storage-legacy).
//!
//! These build a real [`Server`] and exercise the production mount methods
//! (`mount_base_and_admin_routes`, `mount_extensions`) through axum's
//! `tower::ServiceExt::oneshot`, asserting that privileged subsystems refuse to
//! mount when there is no way to authenticate a caller. A route that is *not*
//! mounted answers 404; the previous behaviour mounted the legacy storage
//! backend with no RLS at all.
#![allow(clippy::unwrap_used)] // Reason: test code, panics acceptable

use std::{collections::HashMap, sync::Arc};

use axum::{Router, body::Body};
use fraiseql_core::schema::CompiledSchema;
use fraiseql_test_utils::failing_adapter::FailingAdapter;
use http::{Request, StatusCode};
use tower::ServiceExt;

use crate::{server::Server, server_config::ServerConfig, testing::idp::TestIdp};

/// Build a `Server` from the given config with an empty schema and a healthy
/// mock adapter (no OIDC validator unless the config requests one — which these
/// tests deliberately never do).
/// Boxed at the delegation point: `Server::new`'s future is large enough to trip
/// `clippy::large_futures` (pedantic, denied) at every call site otherwise.
async fn server_with(config: ServerConfig) -> Server {
    // #874: Server::new now runs ServerConfig::validate(); the default
    // cors_enabled=true with no origins is refused in production mode. These
    // tests are about mount authorization, not CORS.
    let config = ServerConfig {
        cors_enabled: false,
        ..config
    };
    Box::pin(Server::new(
        config,
        CompiledSchema::new(),
        Arc::new(FailingAdapter::new()),
        None,
    ))
    .await
    .expect("Server::new should succeed for an empty schema + default config")
}

/// Build a minimal hardened `StorageState`. The lazy pool and backend are never
/// touched: the refuse-to-mount decision happens before any request reaches a
/// handler, so no DB connection is opened.
fn minimal_storage_state() -> fraiseql_storage::StorageState {
    fraiseql_storage::StorageState::new(
        Arc::new(fraiseql_storage::StorageBackend::Local(fraiseql_storage::LocalBackend::new(
            "/tmp/fraiseql-c6-test-unused",
        ))),
        Arc::new(fraiseql_storage::StorageMetadataRepo::new(
            sqlx::PgPool::connect_lazy("postgres://test:test@localhost/test").unwrap(),
        )),
        fraiseql_storage::StorageRlsEvaluator::new(),
        HashMap::new(),
        Arc::new(fraiseql_storage::UploadSessionRepo::new(
            sqlx::PgPool::connect_lazy("postgres://test:test@localhost/test").unwrap(),
        )),
        Arc::new(fraiseql_storage::StoragePolicyStore::new(
            sqlx::PgPool::connect_lazy("postgres://test:test@localhost/test").unwrap(),
        )),
    )
}

#[tokio::test]
async fn hardened_storage_state_not_mounted_without_any_auth() {
    // Default config: no storage_token AND no OIDC validator → no caller can be
    // authenticated, so the hardened (RLS) storage API must fail closed too.
    let server = server_with(ServerConfig::default())
        .await
        .with_storage_state(minimal_storage_state());
    let state = server.build_app_state();
    let app: Router = server.mount_extensions(Router::new(), &state);

    // Method probe (see `legacy_storage_backend_not_mounted_without_token`): 404
    // proves the storage routes are absent, distinguishing "not mounted" from a
    // mounted route answering 405/404 for other reasons.
    let response = app
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/storage/v1/object/secret.txt")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "hardened storage API must fail closed when neither storage_token nor an OIDC validator is set",
    );
}

#[tokio::test]
async fn storage_state_is_mounted_with_a_storage_token() {
    // The positive control for `hardened_storage_state_not_mounted_without_any_auth`:
    // without it, that test would still pass if the storage mount were broken
    // outright rather than deliberately refusing.
    let config = ServerConfig {
        storage_token: Some("storage-admin-token-32chars-minimum".to_string()),
        ..ServerConfig::default()
    };
    let server = server_with(config).await.with_storage_state(minimal_storage_state());
    let state = server.build_app_state();
    let app: Router = server.mount_extensions(Router::new(), &state);

    // A PATCH the storage router does not register: 405 proves the path IS
    // mounted, where the refuse-to-mount case answers 404.
    let response = app
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/storage/v1/object/docs/secret.txt")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(
        response.status(),
        StatusCode::METHOD_NOT_ALLOWED,
        "with a storage_token the storage routes must be mounted (405 for an unregistered \
         method), not absent (404)",
    );
}

/// The MCP endpoint as the server mounts it, addressed by a real hostname. rmcp's
/// default `Host` allowlist is loopback only, so every request to a deployment's own
/// name was refused with 403; with `require_auth` the check is off, without it the
/// loopback allowlist still guards an unauthenticated local server against DNS
/// rebinding. With `require_auth` the mount refuses a request with no credential before
/// the transport reads it.
#[cfg(feature = "mcp")]
mod mcp_host_check {
    use super::*;

    const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#;

    async fn mounted_mcp(idp: &TestIdp, require_auth: bool) -> Router {
        mounted_mcp_with(Some(idp.oidc_config(true)), require_auth).await
    }

    async fn mounted_mcp_with(
        auth: Option<fraiseql_core::security::OidcConfig>,
        require_auth: bool,
    ) -> Router {
        let mut schema = CompiledSchema::new();
        schema.mcp_config = Some(fraiseql_core::schema::McpConfig {
            enabled: true,
            transport: fraiseql_core::schema::McpTransport::Http,
            path: "/mcp".to_string(),
            require_auth,
            ..fraiseql_core::schema::McpConfig::default()
        });
        let config = ServerConfig {
            cors_enabled: false,
            auth,
            ..ServerConfig::default()
        };
        let server = Box::pin(Server::new(config, schema, Arc::new(FailingAdapter::new()), None))
            .await
            .expect("Server::new with [mcp]");
        let state = server.build_app_state();
        server.mount_extensions(Router::new(), &state)
    }

    async fn initialize_status(app: Router, host: &str, token: Option<&str>) -> StatusCode {
        let mut request = Request::post("/mcp")
            .header("host", host)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let request = request.body(Body::from(INITIALIZE)).unwrap();
        app.oneshot(request).await.unwrap().status()
    }

    #[tokio::test]
    async fn with_require_auth_the_deployments_hostname_is_served() {
        let idp = TestIdp::start().await;
        let token = idp.mint(&idp.claims("alice"));
        let app = mounted_mcp(&idp, true).await;
        for host in ["api.example.com", "tenant-a.example.com:8443"] {
            assert_eq!(
                initialize_status(app.clone(), host, Some(&token)).await,
                StatusCode::OK,
                "{host}"
            );
        }
    }

    #[tokio::test]
    async fn with_require_auth_a_request_without_a_credential_is_refused() {
        let idp = TestIdp::start().await;
        let app = mounted_mcp(&idp, true).await;
        assert_eq!(initialize_status(app, "api.example.com", None).await, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn without_require_auth_a_foreign_host_is_refused() {
        let idp = TestIdp::start().await;
        let app = mounted_mcp(&idp, false).await;
        assert_eq!(initialize_status(app.clone(), "localhost", None).await, StatusCode::OK);
        assert_eq!(initialize_status(app, "attacker.example", None).await, StatusCode::FORBIDDEN);
    }

    async fn initialize_with_authorization(app: Router, value: &str) -> StatusCode {
        let request = Request::post("/mcp")
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("authorization", value)
            .body(Body::from(INITIALIZE))
            .unwrap();
        app.oneshot(request).await.unwrap().status()
    }

    /// Without `require_auth` a deployment with `[auth]` still validates a bearer token
    /// sent, so the mount refuses an `Authorization` header that is not one; with no
    /// validator it reads none, as `/graphql` without `[auth]` does.
    #[tokio::test]
    async fn without_require_auth_a_header_that_is_not_a_bearer_is_refused_where_bearers_are_read()
    {
        let idp = TestIdp::start().await;
        let validating = mounted_mcp(&idp, false).await;
        assert_eq!(
            initialize_with_authorization(validating, "Basic x").await,
            StatusCode::UNAUTHORIZED
        );
        let reading_none = mounted_mcp_with(None, false).await;
        assert_eq!(initialize_with_authorization(reading_none, "Basic x").await, StatusCode::OK);
    }
}

/// **Reproduction (GHSA-4p85-qj4v-qhp5).** The query-intelligence and federation
/// read routes under `/api/v1` were nested with no authentication, while their sibling
/// `/api/v1/query/explain` sat behind the admin read gate (H13). They answer the same
/// class of question (what the schema holds, how a query plans, how the deployment is
/// used), so they share that gate, and are absent when no admin token is configured.
mod api_v1_intelligence_routes {
    use super::*;

    const ADMIN_TOKEN: &str = "admin-token-for-the-mount-test-32chars";

    fn paths() -> Vec<&'static str> {
        let mut paths = vec!["/api/v1/query/stats"];
        if cfg!(feature = "federation") {
            paths.extend([
                "/api/v1/federation/subgraphs",
                "/api/v1/federation/graph",
                "/api/v1/federation/plan?query=%7B__typename%7D",
            ]);
        }
        paths
    }

    async fn app(admin: bool) -> Router {
        let config = if admin {
            ServerConfig {
                admin_api_enabled: true,
                admin_token: Some(ADMIN_TOKEN.to_string()),
                ..ServerConfig::default()
            }
        } else {
            ServerConfig::default()
        };
        let server = server_with(config).await;
        let state = server.build_app_state();
        server.build_router(&state)
    }

    async fn status(app: &Router, path: &str, bearer: Option<&str>) -> StatusCode {
        let mut request = Request::builder().method("GET").uri(path);
        if let Some(token) = bearer {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        app.clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn an_anonymous_caller_is_refused() {
        let app = app(true).await;
        for path in paths() {
            assert_eq!(status(&app, path, None).await, StatusCode::UNAUTHORIZED, "{path}");
        }
    }

    /// The positive control: the gate refuses the anonymous caller, not every caller.
    #[tokio::test]
    async fn the_admin_read_token_is_served() {
        let app = app(true).await;
        for path in paths() {
            let status = status(&app, path, Some(ADMIN_TOKEN)).await;
            assert!(
                status != StatusCode::UNAUTHORIZED && status != StatusCode::NOT_FOUND,
                "{path}: {status}"
            );
        }
    }

    #[tokio::test]
    async fn without_an_admin_token_they_are_not_mounted() {
        let app = app(false).await;
        for path in paths() {
            assert_eq!(status(&app, path, None).await, StatusCode::NOT_FOUND, "{path}");
        }
    }

    /// `POST /api/v1/query/validate` is removed: `/api/v1/query/explain` answers the
    /// same question behind the gate, and the compiler answers it before deployment.
    #[tokio::test]
    async fn query_validate_is_not_mounted() {
        let app = app(true).await;
        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/query/validate")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
            .body(Body::from(r#"{"query":"{ __typename }"}"#))
            .unwrap();
        let status = app.oneshot(request).await.unwrap().status();
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}

/// **Reproduction (GHSA-7482-9g53-rj7f).** The storage router validated an OIDC token's
/// signature and expiry and never asked the revocation store, so a revoked token kept
/// reading and writing objects until it expired.
mod storage_revocation {
    use super::*;
    use crate::{
        testing::idp::TestIdp,
        token_revocation::{InMemoryRevocationStore, RevocationStore, TokenRevocationManager},
    };

    /// The status of a storage read with `jti`'s token, against a store that revoked
    /// `revoked`.
    async fn status(jti: &str, revoked: &str) -> StatusCode {
        let idp = TestIdp::start().await;
        let store = Arc::new(InMemoryRevocationStore::new());
        store.revoke(revoked, 3600).await.unwrap();
        let mut server = server_with(ServerConfig::default())
            .await
            .with_storage_state(minimal_storage_state())
            .with_revocation_manager(Arc::new(TokenRevocationManager::new(
                store, false, false, 3600,
            )));
        server.oidc_validator = Some(idp.validator(false));
        let state = server.build_app_state();
        let app: Router = server.mount_extensions(Router::new(), &state);
        let request = Request::builder()
            .method("GET")
            .uri("/storage/v1/object/docs/report.txt")
            .header("authorization", format!("Bearer {}", idp.token("alice", jti)))
            .body(Body::empty())
            .unwrap();
        app.oneshot(request).await.unwrap().status()
    }

    #[tokio::test]
    async fn a_revoked_token_is_refused() {
        assert_eq!(status("j-revoked", "j-revoked").await, StatusCode::UNAUTHORIZED);
    }

    /// The control: the same token, not revoked, passes authentication, and the read
    /// goes on to fail or succeed for its own reasons (no database here).
    #[tokio::test]
    async fn a_live_token_is_admitted() {
        assert_ne!(status("j-live", "j-revoked").await, StatusCode::UNAUTHORIZED);
    }
}

/// A poll of an async operation's status is admitted by the deployment's auth layer, as a
/// `/graphql` request is: a revoked token, or a token issued before a subject-wide revocation,
/// is refused before the handler reads anything.
mod async_operations_revocation {
    use super::*;
    use crate::{
        server_config::AsyncOperationsConfig,
        token_revocation::{InMemoryRevocationStore, RevocationStore, TokenRevocationManager},
    };

    /// The status of a poll with `bearer`, against `store`. The pool is never reached by a
    /// refused poll; an admitted one fails on it within a second, not with a 401.
    async fn poll(idp: &TestIdp, store: Arc<InMemoryRevocationStore>, bearer: &str) -> StatusCode {
        let mut server = server_with(ServerConfig::default()).await.with_revocation_manager(
            Arc::new(TokenRevocationManager::new(store, false, false, 3600)),
        );
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_secs(1))
            .connect_lazy("postgres://unused@127.0.0.1:1/unused")
            .unwrap();
        server.async_operations = Server::build_async_operations(
            &ServerConfig {
                async_operations: Some(AsyncOperationsConfig {
                    operations: vec!["users".to_string()],
                    ..AsyncOperationsConfig::default()
                }),
                ..ServerConfig::default()
            },
            Some(&pool),
        )
        .unwrap();
        server.oidc_validator = Some(idp.validator(false));
        let state = server.build_app_state();
        let app: Router = server.mount_extensions(Router::new(), &state);
        let request = Request::builder()
            .uri("/operations/v1/00000000-0000-4000-8000-000000000000")
            .header("authorization", format!("Bearer {bearer}"))
            .body(Body::empty())
            .unwrap();
        app.oneshot(request).await.unwrap().status()
    }

    #[tokio::test]
    async fn a_revoked_token_is_refused_and_a_live_one_admitted() {
        let idp = TestIdp::start().await;
        let store = Arc::new(InMemoryRevocationStore::new());
        store.revoke("j-ended", 3600).await.unwrap();
        let ended = poll(&idp, store.clone(), &idp.token("alice", "j-ended")).await;
        assert_eq!(ended, StatusCode::UNAUTHORIZED);
        let live = poll(&idp, store, &idp.token("alice", "j-live")).await;
        assert_ne!(live, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_subject_wide_revocation_is_honoured() {
        let idp = TestIdp::start().await;
        let token = idp.token("carol", "j-carol");
        let store = Arc::new(InMemoryRevocationStore::new());
        store.revoke_all_for_user("carol", 3600).await.unwrap();
        assert_eq!(poll(&idp, store.clone(), &token).await, StatusCode::UNAUTHORIZED);
        assert_ne!(poll(&idp, store, &idp.token("dave", "j-dave")).await, StatusCode::UNAUTHORIZED);
    }
}

/// `/ws` as the server mounts it: behind the deployment's authentication, and admitting
/// through the application as `/graphql` does.
mod ws_admission {
    use fraiseql_core::schema::SubscriptionDefinition;
    use tokio_tungstenite::{
        connect_async,
        tungstenite::{self, client::IntoClientRequest},
    };

    use super::*;
    use crate::tenancy::TenantExecutorRegistry;

    /// The server's `/ws` behind `idp`, with tenant `acme` registered (suspended when
    /// `suspended`), served on an ephemeral port.
    async fn mounted_ws(idp: &TestIdp, require_auth: bool, suspended: bool) -> String {
        let mut schema = CompiledSchema::new();
        schema.subscriptions.push(SubscriptionDefinition::new("orderChanged", "Order"));
        let config = ServerConfig {
            cors_enabled: false,
            subscriptions_enabled: true,
            subscription_require_auth: Some(require_auth),
            auth: Some(idp.oidc_config(true)),
            ..ServerConfig::default()
        };
        let server = Box::pin(Server::new(config, schema, Arc::new(FailingAdapter::new()), None))
            .await
            .expect("Server::new with subscriptions and [auth]");
        let state = server.build_app_state();
        let registry = TenantExecutorRegistry::new(Arc::clone(&state.executor));
        registry.upsert("acme", state.executor.load_full());
        if suspended {
            registry.suspend("acme").unwrap();
        }
        let state = state.with_tenant_registry(Arc::new(registry));
        let app = server.mount_base_and_admin_routes(Router::new(), &state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("ws://{addr}/ws")
    }

    /// A bearer for `alice`, of tenant `acme`.
    fn token(idp: &TestIdp) -> String {
        idp.mint(&idp.claims("alice").set("tenant_id", "acme"))
    }

    /// The upgrade's status: 101 when it became a socket.
    #[allow(clippy::panic)] // Reason: test code, panics are the failure mechanism.
    async fn upgrade_status(url: &str, headers: &[(&'static str, String)]) -> u16 {
        let mut request = url.into_client_request().unwrap();
        for (name, value) in headers {
            request.headers_mut().insert(*name, value.parse().unwrap());
        }
        match connect_async(request).await {
            Ok((_, response)) => response.status().as_u16(),
            Err(tungstenite::Error::Http(response)) => response.status().as_u16(),
            Err(e) => panic!("upgrade failed below HTTP: {e}"),
        }
    }

    #[tokio::test]
    async fn a_bearer_is_admitted_where_subscriptions_require_auth() {
        let idp = TestIdp::start().await;
        let url = mounted_ws(&idp, true, false).await;
        let bearer = format!("Bearer {}", token(&idp));
        assert_eq!(upgrade_status(&url, &[("authorization", bearer)]).await, 101);
        assert_eq!(upgrade_status(&url, &[]).await, 401, "and an anonymous upgrade is refused");
    }

    #[tokio::test]
    async fn a_suspended_tenants_upgrade_is_refused() {
        let idp = TestIdp::start().await;
        let url = mounted_ws(&idp, false, true).await;
        let tenant = [("authorization", format!("Bearer {}", token(&idp)))];
        assert_eq!(upgrade_status(&url, &tenant).await, 503);
        let active = mounted_ws(&idp, false, false).await;
        assert_eq!(upgrade_status(&active, &tenant).await, 101);
    }
}

/// A built server hands its rate limiter the subject its own `[auth]` validator
/// verifies, so two signed-in users behind one address get a bucket each.
mod rate_limit_subject_wiring {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use axum::{extract::ConnectInfo, routing::get};

    use super::*;
    use crate::middleware::{RateLimitingSecurityConfig, ServerRateLimitingConfig};

    async fn limited_app(idp: &TestIdp) -> Router {
        let config = ServerConfig {
            cors_enabled: false,
            auth: Some(idp.oidc_config(true)),
            rate_limiting: Some(ServerRateLimitingConfig {
                policy: RateLimitingSecurityConfig {
                    enabled: true,
                    requests_per_second: 1,
                    requests_per_second_per_user: Some(1),
                    burst_size: 1,
                    ..RateLimitingSecurityConfig::default()
                },
                ..ServerRateLimitingConfig::default()
            }),
            ..ServerConfig::default()
        };
        let server = Box::pin(Server::new(
            config,
            CompiledSchema::new(),
            Arc::new(FailingAdapter::new()),
            None,
        ))
        .await
        .expect("Server::new with [auth] and [rate_limiting]");
        let state = server.build_app_state();
        server.apply_middleware(Router::new().route("/probe", get(|| async { "ok" })), &state)
    }

    async fn send(app: &Router, bearer: &str) -> StatusCode {
        let mut request = Request::builder()
            .uri("/probe")
            .header(http::header::AUTHORIZATION, format!("Bearer {bearer}"))
            .body(Body::empty())
            .unwrap();
        request.extensions_mut().insert(ConnectInfo(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(203, 0, 113, 9)),
            40_000,
        )));
        app.clone().oneshot(request).await.unwrap().status()
    }

    #[tokio::test]
    async fn two_signed_in_users_behind_one_address_get_a_bucket_each() {
        let idp = TestIdp::start().await;
        let app = limited_app(&idp).await;
        let (alice, bob) = (idp.token("alice", "jti-alice"), idp.token("bob", "jti-bob"));

        assert_eq!(send(&app, &alice).await, StatusCode::OK);
        assert_eq!(send(&app, &bob).await, StatusCode::OK, "bob is not charged alice's request");
        assert_eq!(
            send(&app, &alice).await,
            StatusCode::TOO_MANY_REQUESTS,
            "and alice is still limited, so the limiter is on"
        );
    }
}

/// `/api/v1/schema/metadata` as the server mounts it under OIDC: behind the auth layer it
/// answers the token's view of the schema; mounted public, it reads no credential and
/// answers every caller the anonymous view, even one presenting a token.
#[cfg(feature = "auth")]
mod schema_metadata_mount {
    use super::*;

    /// The server's router under `idp` with `metadata_require_auth`, over a schema whose
    /// type `Ledger` is gated by `auditor`.
    async fn app(idp: &TestIdp, require_auth: bool) -> Router {
        let schema = CompiledSchema::from_json(
            &serde_json::json!({
                "fraiseql_version": fraiseql_core::schema::CURRENT_FRAISEQL_VERSION,
                "types": [{"name": "Ledger", "sql_source": "v_ledger", "requires_role": "auditor",
                           "fields": [{"name": "note", "field_type": "String", "nullable": true,
                                       "requires_scope": "read:notes"}]}],
                "queries": [{"name": "ledgers", "return_type": "Ledger", "returns_list": true,
                             "nullable": false, "sql_source": "v_ledger", "arguments": [],
                             "requires_role": "auditor"}],
                "security": {"role_definitions": [{"name": "auditor", "scopes": ["read:notes"]}]}
            })
            .to_string(),
            false,
        )
        .unwrap();
        let config = ServerConfig {
            cors_enabled: false,
            metadata_require_auth: Some(require_auth),
            ..ServerConfig::default()
        };
        let mut server =
            Box::pin(Server::new(config, schema, Arc::new(FailingAdapter::new()), None))
                .await
                .unwrap();
        // The metadata endpoint is mounted with introspection; this is the mount tested.
        server.config.introspection_enabled = true;
        server.oidc_validator = Some(idp.validator(false));
        server.build_router(&server.build_app_state())
    }

    /// The status and metadata keys answered to a request carrying `bearer`.
    async fn metadata(app: &Router, bearer: Option<&str>) -> (StatusCode, Vec<String>) {
        let mut request = Request::builder().uri("/api/v1/schema/metadata");
        if let Some(bearer) = bearer {
            request = request.header("authorization", format!("Bearer {bearer}"));
        }
        let response = app.clone().oneshot(request.body(Body::empty()).unwrap()).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        let keys = body["data"]["metadata"]
            .as_object()
            .map_or_default(|map| map.keys().cloned().collect());
        (status, keys)
    }

    fn auditor(idp: &TestIdp) -> String {
        idp.mint(&idp.claims("alice").set("roles", serde_json::json!(["auditor"])))
    }

    #[tokio::test]
    async fn behind_the_auth_layer_it_answers_the_tokens_view() {
        let idp = TestIdp::start().await;
        let app = app(&idp, true).await;
        assert_eq!(metadata(&app, None).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(
            metadata(&app, Some(&auditor(&idp))).await,
            (StatusCode::OK, vec!["Ledger".to_string(), "Ledger.note".to_string()])
        );
        let plain = idp.mint(&idp.claims("bob"));
        assert_eq!(metadata(&app, Some(&plain)).await, (StatusCode::OK, Vec::new()));
    }

    #[tokio::test]
    async fn mounted_public_it_answers_the_anonymous_view_to_every_caller() {
        let idp = TestIdp::start().await;
        let app = app(&idp, false).await;
        assert_eq!(metadata(&app, None).await, (StatusCode::OK, Vec::new()));
        assert_eq!(metadata(&app, Some(&auditor(&idp))).await, (StatusCode::OK, Vec::new()));
    }
}

/// The required and admin auth planes (`required_auth_middleware`, `admin_auth_middleware`)
/// share one authentication step, and it checks the token's session as the data plane does:
/// a token whose session was ended is refused on every mount behind either, and the same
/// token not ended is admitted.
#[cfg(feature = "auth")]
mod required_plane_revocation {
    use super::*;
    use crate::token_revocation::{
        InMemoryRevocationStore, RevocationStore, TokenRevocationManager,
    };

    /// The server's router under `idp`, with introspection behind the required plane, the
    /// design audit behind the admin plane, and `store` holding the ended sessions.
    async fn app(idp: &TestIdp, store: Arc<InMemoryRevocationStore>) -> Router {
        let config = ServerConfig {
            cors_enabled: false,
            introspection_require_auth: true,
            design_api_require_auth: true,
            ..ServerConfig::default()
        };
        let mut server = Box::pin(Server::new(
            config,
            CompiledSchema::new(),
            Arc::new(FailingAdapter::new()),
            None,
        ))
        .await
        .unwrap()
        .with_revocation_manager(Arc::new(TokenRevocationManager::new(store, false, false, 3600)));
        server.config.introspection_enabled = true;
        server.oidc_validator = Some(idp.validator(false));
        server.build_router(&server.build_app_state())
    }

    async fn introspection(app: &Router, bearer: &str) -> StatusCode {
        let request = Request::builder()
            .uri("/introspection")
            .header("authorization", format!("Bearer {bearer}"))
            .body(Body::empty())
            .unwrap();
        app.clone().oneshot(request).await.unwrap().status()
    }

    async fn design_audit(app: &Router, bearer: &str) -> StatusCode {
        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/design/audit")
            .header("authorization", format!("Bearer {bearer}"))
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();
        app.clone().oneshot(request).await.unwrap().status()
    }

    fn admin_token(idp: &TestIdp, sub: &str, jti: &str) -> String {
        idp.mint(&idp.claims(sub).set("jti", jti).set("scope", "fraiseql:admin"))
    }

    #[tokio::test]
    async fn a_revoked_token_is_refused_on_the_required_plane() {
        let idp = TestIdp::start().await;
        let store = Arc::new(InMemoryRevocationStore::new());
        store.revoke("j-ended", 3600).await.unwrap();
        let app = app(&idp, store).await;
        assert_eq!(
            introspection(&app, &idp.token("alice", "j-ended")).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(introspection(&app, &idp.token("alice", "j-live")).await, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_revoke_all_is_honoured_on_the_required_plane() {
        let idp = TestIdp::start().await;
        let token = idp.token("carol", "j-carol");
        let store = Arc::new(InMemoryRevocationStore::new());
        store.revoke_all_for_user("carol", 3600).await.unwrap();
        let app = app(&idp, store).await;
        assert_eq!(introspection(&app, &token).await, StatusCode::UNAUTHORIZED);
        assert_eq!(introspection(&app, &idp.token("dave", "j-dave")).await, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_revoked_token_is_refused_on_the_admin_plane() {
        let idp = TestIdp::start().await;
        let store = Arc::new(InMemoryRevocationStore::new());
        store.revoke("j-ended", 3600).await.unwrap();
        let app = app(&idp, store).await;
        assert_eq!(
            design_audit(&app, &admin_token(&idp, "alice", "j-ended")).await,
            StatusCode::UNAUTHORIZED
        );
        let live = design_audit(&app, &admin_token(&idp, "alice", "j-live")).await;
        assert!(
            live != StatusCode::UNAUTHORIZED && live != StatusCode::FORBIDDEN,
            "a live admin token passes both checks, got {live}"
        );
    }

    /// The admin plane authorizes as well as authenticates: a live token without the
    /// admin scope is refused there, though the required plane serves it.
    #[tokio::test]
    async fn a_live_token_without_the_admin_scope_is_forbidden_on_the_admin_plane() {
        let idp = TestIdp::start().await;
        let app = app(&idp, Arc::new(InMemoryRevocationStore::new())).await;
        let user = idp.token("alice", "j-user");
        assert_eq!(
            introspection(&app, &user).await,
            StatusCode::OK,
            "the required plane serves it"
        );
        assert_eq!(design_audit(&app, &user).await, StatusCode::FORBIDDEN);
        let admin = design_audit(&app, &admin_token(&idp, "alice", "j-admin")).await;
        assert!(
            admin != StatusCode::UNAUTHORIZED && admin != StatusCode::FORBIDDEN,
            "the same user holding the admin scope is served, got {admin}"
        );
    }
}
