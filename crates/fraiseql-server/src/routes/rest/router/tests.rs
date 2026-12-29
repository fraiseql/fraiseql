//! Tests for the `router` module.

#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

use std::sync::Arc;

use axum::http::StatusCode;
use fraiseql_core::schema::{FieldType, MutationDefinition, MutationOperation, RestConfig};
use fraiseql_test_utils::schema_builder::{TestFieldBuilder, TestSchemaBuilder, TestTypeBuilder};

use super::{
    helpers::{error_response, parse_query_pairs, strip_base_path, to_axum_path},
    *,
};

// ---------------------------------------------------------------------------
// helpers tests
// ---------------------------------------------------------------------------

#[test]
fn to_axum_path_simple() {
    assert_eq!(to_axum_path("/rest/v1", "/users"), "/rest/v1/users");
}

#[test]
fn to_axum_path_with_param() {
    assert_eq!(to_axum_path("/rest/v1", "/users/{id}"), "/rest/v1/users/{id}");
}

#[test]
fn to_axum_path_multiple_params() {
    assert_eq!(
        to_axum_path("/rest/v1", "/users/{uid}/posts/{pid}"),
        "/rest/v1/users/{uid}/posts/{pid}"
    );
}

#[test]
fn strip_base_path_exact() {
    assert_eq!(strip_base_path("/rest/v1", "/rest/v1"), "/");
}

#[test]
fn strip_base_path_with_route() {
    assert_eq!(strip_base_path("/rest/v1", "/rest/v1/users"), "/users");
}

#[test]
fn strip_base_path_no_match() {
    assert_eq!(strip_base_path("/rest/v1", "/api/users"), "/api/users");
}

#[test]
fn parse_query_pairs_single() {
    let pairs = parse_query_pairs("key=value");
    assert_eq!(pairs.len(), 1);
    assert_eq!(pairs[0], ("key".to_string(), "value".to_string()));
}

#[test]
fn parse_query_pairs_multiple() {
    let pairs = parse_query_pairs("key1=value1&key2=value2");
    assert_eq!(pairs.len(), 2);
    assert_eq!(pairs[0], ("key1".to_string(), "value1".to_string()));
    assert_eq!(pairs[1], ("key2".to_string(), "value2".to_string()));
}

#[test]
fn parse_query_pairs_url_encoded() {
    let pairs = parse_query_pairs("name=John%20Doe");
    assert_eq!(pairs.len(), 1);
    assert_eq!(pairs[0], ("name".to_string(), "John Doe".to_string()));
}

#[test]
fn parse_query_pairs_no_value() {
    let pairs = parse_query_pairs("flag");
    assert_eq!(pairs.len(), 1);
    assert_eq!(pairs[0], ("flag".to_string(), String::new()));
}

#[test]
fn error_response_structure() {
    let resp = error_response(StatusCode::BAD_REQUEST, "BAD_REQUEST", "Invalid input");
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(resp.headers().get("content-type").unwrap(), "application/json");
}

// ---------------------------------------------------------------------------
// mod tests (router construction)
// ---------------------------------------------------------------------------

fn mutation(name: &str, op: MutationOperation) -> MutationDefinition {
    let mut m = MutationDefinition::new(name, "User");
    m.operation = op;
    m.sql_source = Some(format!("fn_{name}"));
    m
}

/// Build a minimal schema with REST enabled and one resource (`users`).
fn schema_with_rest() -> fraiseql_core::schema::CompiledSchema {
    let table = "users".to_string();
    let mut schema = TestSchemaBuilder::new()
        .with_simple_query("users", "User", true)
        .with_simple_query("user", "User", false)
        .with_mutation(mutation(
            "create_user",
            MutationOperation::Insert {
                table: table.clone(),
            },
        ))
        .with_mutation(mutation(
            "update_user",
            MutationOperation::Update {
                table: table.clone(),
            },
        ))
        .with_mutation(mutation("delete_user", MutationOperation::Delete { table }))
        .with_type(
            TestTypeBuilder::new("User", "v_user")
                .with_field(TestFieldBuilder::new("pk_user_id", FieldType::Int).build())
                .with_field(TestFieldBuilder::new("name", FieldType::String).build())
                .with_field(TestFieldBuilder::nullable("email", FieldType::String).build())
                .build(),
        )
        .build();

    schema.rest_config = Some(RestConfig {
        enabled: true,
        ..RestConfig::default()
    });

    schema
}

/// Build a schema with REST disabled.
fn schema_with_rest_disabled() -> fraiseql_core::schema::CompiledSchema {
    let mut schema = schema_with_rest();
    schema.rest_config = Some(RestConfig {
        enabled: false,
        ..RestConfig::default()
    });
    schema
}

/// Build a schema with no REST config at all.
fn schema_without_rest() -> fraiseql_core::schema::CompiledSchema {
    TestSchemaBuilder::new()
        .with_simple_query("users", "User", true)
        .with_type(
            TestTypeBuilder::new("User", "v_user")
                .with_field(TestFieldBuilder::new("pk_user_id", FieldType::Int).build())
                .build(),
        )
        .build()
}

fn make_app_state(schema: fraiseql_core::schema::CompiledSchema) -> AppState {
    let adapter = Arc::new(fraiseql_test_utils::failing_adapter::FailingAdapter::default());
    let executor = Arc::new(fraiseql_core::runtime::Executor::new(schema, adapter));
    AppState::new(executor)
}

// -----------------------------------------------------------------------
// rest_query_router function tests
// -----------------------------------------------------------------------

#[test]
fn rest_query_router_returns_none_when_no_config() {
    let state = make_app_state(schema_without_rest());
    assert!(rest_query_router(&state, &RestMountConfig::default()).is_none());
}

#[test]
fn rest_query_router_returns_none_when_disabled() {
    let state = make_app_state(schema_with_rest_disabled());
    assert!(rest_query_router(&state, &RestMountConfig::default()).is_none());
}

#[test]
fn rest_query_router_returns_some_when_enabled() {
    let state = make_app_state(schema_with_rest());
    assert!(rest_query_router(&state, &RestMountConfig::default()).is_some());
}

// -----------------------------------------------------------------------
// rest_router function tests
// -----------------------------------------------------------------------

#[test]
fn rest_router_returns_none_when_no_config() {
    let state = make_app_state(schema_without_rest());
    assert!(rest_router(&state, &RestMountConfig::default()).is_none());
}

#[test]
fn rest_router_returns_none_when_disabled() {
    let state = make_app_state(schema_with_rest_disabled());
    assert!(rest_router(&state, &RestMountConfig::default()).is_none());
}

#[test]
fn rest_router_returns_some_when_enabled() {
    let state = make_app_state(schema_with_rest());
    assert!(rest_router(&state, &RestMountConfig::default()).is_some());
}

#[test]
fn rest_router_custom_base_path() {
    let mut schema = schema_with_rest();
    schema.rest_config = Some(RestConfig {
        enabled: true,
        path: "/api/rest".to_string(),
        ..RestConfig::default()
    });
    let state = make_app_state(schema);
    // Should succeed — custom path doesn't prevent creation.
    assert!(rest_router(&state, &RestMountConfig::default()).is_some());
}

// -----------------------------------------------------------------------
// Path conversion tests
// -----------------------------------------------------------------------

#[test]
fn to_axum_path_collection() {
    let result = to_axum_path("/rest/v1", "/users");
    assert_eq!(result, "/rest/v1/users");
}

#[test]
fn to_axum_path_single_resource() {
    let result = to_axum_path("/rest/v1", "/users/{id}");
    assert_eq!(result, "/rest/v1/users/{id}");
}

#[test]
fn to_axum_path_action() {
    let result = to_axum_path("/rest/v1", "/users/{id}/archive");
    assert_eq!(result, "/rest/v1/users/{id}/archive");
}

#[test]
fn to_axum_path_trailing_slash_base() {
    let result = to_axum_path("/rest/v1/", "/users");
    assert_eq!(result, "/rest/v1/users");
}

#[test]
fn strip_base_path_normal() {
    let result = strip_base_path("/rest/v1", "/rest/v1/users");
    assert_eq!(result, "/users");
}

#[test]
fn strip_base_path_with_id() {
    let result = strip_base_path("/rest/v1", "/rest/v1/users/123");
    assert_eq!(result, "/users/123");
}

#[test]
fn strip_base_path_root() {
    let result = strip_base_path("/rest/v1", "/rest/v1");
    assert_eq!(result, "/");
}

#[test]
fn parse_query_pairs_empty() {
    let result = parse_query_pairs("");
    assert!(result.is_empty(), "{result:?}");
}

#[test]
fn parse_query_pairs_simple() {
    let result = parse_query_pairs("limit=10&offset=0");
    assert_eq!(result.len(), 2);
    assert_eq!(result[0], ("limit".to_string(), "10".to_string()));
    assert_eq!(result[1], ("offset".to_string(), "0".to_string()));
}

#[test]
fn parse_query_pairs_encoded() {
    let result = parse_query_pairs("name%5Bicontains%5D=alice");
    assert_eq!(result.len(), 1);
    assert_eq!(result[0], ("name[icontains]".to_string(), "alice".to_string()));
}

// ---------------------------------------------------------------------------
// #1153: the REST rendering site sanitizes by provenance, not by status class
// ---------------------------------------------------------------------------

/// A fix that only touched the GraphQL gate would leave REST leaking — the tree
/// already knew the DB message "carries schema names, constraint details, and SQL
/// fragments" and forwarded 22/23 anyway. This drives the actual rendering site.
mod database_text_is_sanitized_on_rest {
    use axum::http::StatusCode;
    use fraiseql_core::schema::ErrorSanitizationConfig;

    use super::super::helpers::rest_result_to_response;
    use crate::{
        config::error_sanitization::ErrorSanitizer, routes::rest::handler::response::RestError,
    };

    /// Verbatim shape of a real leak, reduced: an internal SQL function, the
    /// write-path mechanism, two table names the client never referenced, and a
    /// constraint identifier.
    const RAW: &str = "Database error: Function call app.delete_order (with change-log outbox) \
                       failed: update or delete on table \"tb_order\" violates foreign key \
                       constraint \"tb_order_line_fk_order_fkey\" on table \"tb_order_line\"";

    fn enabled() -> ErrorSanitizer {
        ErrorSanitizer::new(ErrorSanitizationConfig {
            enabled: true,
            sanitize_database_errors: true,
            ..Default::default()
        })
    }

    async fn body_of(resp: axum::response::Response) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    /// The 400-class database faults — the ones a caller can provoke on demand, and
    /// the whole point of #1153.
    #[tokio::test]
    async fn a_client_triggerable_400_is_sanitized() {
        for err in [
            RestError::constraint_violation(RAW),
            RestError::bad_user_input(RAW),
        ] {
            let code = err.code;
            let resp = rest_result_to_response(Err(err), &enabled());
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{code} keeps its status");

            let body = body_of(resp).await;
            for leaked in [
                "tb_order",
                "tb_order_line",
                "app.delete_order",
                "fkey",
                "outbox",
                "violates",
            ] {
                assert!(!body.contains(leaked), "{code} still leaks {leaked}: {body}");
            }
            // The code survives — it is the actionable part the client needs.
            assert!(body.contains(code), "{code} must remain in the body: {body}");
        }
    }

    /// The opt-out still opts out on the newly covered classes, or this would
    /// override a deployment that asked for raw messages.
    #[tokio::test]
    async fn the_opt_out_still_forwards_the_raw_message() {
        let sanitizer = ErrorSanitizer::new(ErrorSanitizationConfig {
            enabled: true,
            sanitize_database_errors: false,
            ..Default::default()
        });
        let resp = rest_result_to_response(Err(RestError::constraint_violation(RAW)), &sanitizer);
        assert!(body_of(resp).await.contains("tb_order_line_fk_order_fkey"));
    }

    /// A 4xx whose message the *server* wrote carries no database text and must keep
    /// reaching the client — otherwise this fix trades a disclosure bug for an
    /// unusable API.
    #[tokio::test]
    async fn a_client_authored_4xx_still_passes_through() {
        let resp = rest_result_to_response(
            Err(RestError::bad_request("query parameter 'limit' must be an integer")),
            &enabled(),
        );
        assert!(body_of(resp).await.contains("must be an integer"));
    }
}

/// Mounting REST over an adapter that cannot compose reads warns, once, at mount — not on
/// the first embed. `FailingAdapter` implements no composed read.
#[test]
fn mounting_over_an_adapter_that_cannot_compose_warns() {
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    let state = make_app_state(TestSchemaBuilder::new().build());

    assert!(!state.executor().supports_composed_reads());
    fraiseql_test_support::tracing_capture::with_default(subscriber, || {
        super::warn_if_embeds_are_refused(&state.executor());
    });

    let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    assert!(log.contains("WARN") && log.contains("501 Not Implemented"), "{log}");
}

// -----------------------------------------------------------------------
// tenant scope (#1550)
// -----------------------------------------------------------------------

fn rest_state(state: &AppState) -> RestState {
    let mount = RestMountConfig {
        compression_enabled: false,
        auth_layer_attached: false,
        export:              Arc::default(),
    };
    derive_rest_context(state, &mount).expect("REST is enabled").2
}

fn scope_of(rest: &RestState, tenant: &str) -> RestScope {
    let scope = rest.scope(&crate::admission::Tenant::named(tenant), None);
    assert!(scope.is_ok(), "{tenant} refused");
    scope.ok().unwrap()
}

/// With no tenant registry every request runs on the default executor, so a tenant it
/// names derives nothing: caching a route table per `X-Tenant-ID` value let anonymous
/// callers grow the cache without bound.
#[test]
fn with_no_registry_a_named_tenant_derives_no_route_table() {
    let rest = rest_state(&make_app_state(schema_with_rest()));
    for tenant in ["t1", "t2", "t3"] {
        let scope = scope_of(&rest, tenant);
        assert!(Arc::ptr_eq(&scope.executor, &rest.executor), "{tenant}: the default executor");
        assert_eq!(scope.tenant.as_deref(), Some(tenant), "the key still scopes idempotency");
    }
    assert!(rest.tenant_routes.lock().is_empty(), "no route table was derived");
}

/// A deregistered tenant's route table is dropped once another tenant's is derived: the
/// cache holds the live tenants, not every tenant ever served.
#[test]
fn a_deregistered_tenants_route_table_is_dropped() {
    let state = make_app_state(schema_with_rest());
    let registry = Arc::new(crate::tenancy::TenantExecutorRegistry::new(Arc::new(
        arc_swap::ArcSwap::from(state.executor.load_full()),
    )));
    let state = state.with_tenant_registry(Arc::clone(&registry));
    let tenant_executor = || {
        Arc::new(fraiseql_core::runtime::Executor::new(
            schema_with_rest(),
            Arc::new(fraiseql_test_utils::failing_adapter::FailingAdapter::default()),
        ))
    };
    let rest = rest_state(&state);

    registry.upsert("gone", tenant_executor());
    drop(scope_of(&rest, "gone"));
    registry.remove("gone").unwrap();
    registry.upsert("live", tenant_executor());
    drop(scope_of(&rest, "live"));

    let keys: Vec<String> = rest.tenant_routes.lock().keys().cloned().collect();
    assert_eq!(keys, ["live"]);
}

// -----------------------------------------------------------------------
// admission (#1643)
// -----------------------------------------------------------------------

/// A REST route is admitted through the same steps as `/graphql`: a static API key names
/// a principal, and a request its tenant's schema refuses for want of one is refused
/// before the tenant is dispatched.
mod admission {
    use std::sync::Arc;

    use axum::{body::Body, http::StatusCode};
    use fraiseql_core::{db::types::JsonbValue, runtime::Executor, schema::RestConfig};
    use fraiseql_test_utils::failing_adapter::FailingAdapter;
    use http::Request;
    use tower::ServiceExt;

    use super::{RestMountConfig, rest_router, schema_with_rest};
    use crate::{
        routes::graphql::AppState,
        tenancy::{TenantExecutorRegistry, registry::TenantQuota},
    };

    const KEY: &str = "rest-static-key";

    /// REST over a schema that requires authentication, with a static API key, and tenant
    /// `acme` allowed one request a second.
    fn router() -> axum::Router {
        let mut schema = schema_with_rest();
        schema.rest_config = Some(RestConfig {
            enabled: true,
            require_auth: true,
            ..RestConfig::default()
        });
        let executor = || {
            let adapter = FailingAdapter::new().with_response(
                "v_user",
                vec![JsonbValue::new(
                    serde_json::json!({ "pk_user_id": 1, "name": "a" }),
                )],
            );
            Arc::new(Executor::new(schema.clone(), Arc::new(adapter)))
        };
        let api_keys = crate::api_key::static_key_authenticator(KEY);
        let state = AppState::new(executor()).with_api_key_authenticator(Arc::new(api_keys));
        let registry = TenantExecutorRegistry::new(Arc::clone(&state.executor));
        registry.upsert_with_quota(
            "acme",
            executor(),
            TenantQuota {
                max_requests_per_sec: Some(1),
                ..TenantQuota::default()
            },
        );
        // The anonymous control carries no host: the default tenant answers it, so the
        // refusal it gets is the authentication one, where the runtime's own answer would
        // be 421.
        let domains = crate::tenancy::key::DomainRegistry::with_default_hosts(
            crate::server_config::UnmappedHost::Default,
            std::collections::HashSet::new(),
        );
        let state = state
            .with_domain_registry(Arc::new(domains))
            .with_tenant_registry(Arc::new(registry));
        rest_router(&state, &RestMountConfig::default()).unwrap()
    }

    async fn get(router: &axum::Router, headers: &[(&str, &str)]) -> StatusCode {
        let mut request = Request::builder().uri("/rest/v1/users");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        router
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn a_static_api_key_is_admitted_as_its_principal() {
        let router = router();
        assert_eq!(get(&router, &[]).await, StatusCode::UNAUTHORIZED, "control: anonymous");
        assert_eq!(get(&router, &[("x-api-key", KEY)]).await, StatusCode::OK);
    }

    /// Refused for want of a principal, an anonymous request spends none of the tenant's
    /// quota: with one request a second, the second refusal in the same second is still a
    /// 401, not a 429.
    #[tokio::test]
    async fn an_anonymous_refusal_spends_none_of_its_tenants_quota() {
        let router = router();
        let acme = [("x-tenant-id", "acme")];
        assert_eq!(get(&router, &acme).await, StatusCode::UNAUTHORIZED);
        assert_eq!(get(&router, &acme).await, StatusCode::UNAUTHORIZED);
    }
}

// -----------------------------------------------------------------------
// accent-insensitive operators
// -----------------------------------------------------------------------

/// A read accepts an accent-insensitive bracket operator exactly where the schema declares
/// `[accent_insensitive]`, and the OpenAPI document it serves lists one only there.
mod accent_insensitive {
    use std::sync::Arc;

    use axum::{body::Body, http::StatusCode};
    use fraiseql_core::{
        db::types::JsonbValue,
        runtime::Executor,
        schema::{AccentInsensitiveConfig, RestConfig},
    };
    use fraiseql_test_utils::failing_adapter::FailingAdapter;
    use http::Request;
    use tower::ServiceExt;

    use super::{RestMountConfig, rest_router, schema_with_rest};
    use crate::routes::graphql::AppState;

    fn router(declared: bool) -> axum::Router {
        let mut schema = schema_with_rest();
        schema.rest_config = Some(RestConfig {
            enabled: true,
            require_auth: false,
            ..RestConfig::default()
        });
        schema.accent_insensitive = declared.then(AccentInsensitiveConfig::default);
        let adapter = FailingAdapter::new().with_response(
            "v_user",
            vec![JsonbValue::new(
                serde_json::json!({ "pk_user_id": 1, "name": "Crème" }),
            )],
        );
        let state = AppState::new(Arc::new(Executor::new(schema, Arc::new(adapter))));
        rest_router(&state, &RestMountConfig::default()).unwrap()
    }

    async fn get(router: &axum::Router, uri: &str) -> (StatusCode, String) {
        let response = router
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    #[tokio::test]
    async fn a_read_takes_one_only_where_the_schema_declares_it() {
        let uri = "/rest/v1/users?name%5Baicontains%5D=creme";
        let (status, body) = get(&router(false), uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("Unknown bracket operator 'aicontains'"), "{body}");

        let (status, body) = get(&router(true), uri).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn the_served_openapi_document_lists_one_only_where_declared() {
        let (status, undeclared) = get(&router(false), "/rest/v1/openapi.json").await;
        assert_eq!(status, StatusCode::OK, "{undeclared}");
        assert!(!undeclared.contains("aicontains"), "{undeclared}");
        let (_, declared) = get(&router(true), "/rest/v1/openapi.json").await;
        assert!(declared.contains("aicontains"), "{declared}");
    }
}

// -----------------------------------------------------------------------
// secret headers
// -----------------------------------------------------------------------

/// A cacheable read through the router reads the deployment's secret headers as a
/// credential: one that carries the service-account header is answered `private`, though
/// the API-key header the deployment names is another one and admits nobody from it.
mod secret_headers {
    use std::sync::Arc;

    use axum::body::Body;
    use fraiseql_core::{db::types::JsonbValue, runtime::Executor, schema::RestConfig};
    use fraiseql_test_utils::failing_adapter::FailingAdapter;
    use http::Request;
    use tower::ServiceExt;

    use super::{RestMountConfig, rest_router, schema_with_rest};
    use crate::routes::graphql::AppState;

    fn router() -> axum::Router {
        let mut schema = schema_with_rest();
        schema.rest_config = Some(RestConfig {
            enabled: true,
            require_auth: false,
            default_cache_ttl: 60,
            ..RestConfig::default()
        });
        let adapter = FailingAdapter::new().with_response(
            "v_user",
            vec![JsonbValue::new(
                serde_json::json!({ "pk_user_id": 1, "name": "a" }),
            )],
        );
        let executor = Arc::new(Executor::new(schema, Arc::new(adapter)));
        let api_keys = crate::api_key::static_key_authenticator_on("x-client-key", "k");
        let state = AppState::new(executor).with_api_key_authenticator(Arc::new(api_keys));
        rest_router(&state, &RestMountConfig::default()).unwrap()
    }

    async fn cache_control(router: &axum::Router, headers: &[(&str, &str)]) -> String {
        let mut request = Request::builder().uri("/rest/v1/users");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = router.clone().oneshot(request.body(Body::empty()).unwrap()).await.unwrap();
        assert!(response.status().is_success(), "{}", response.status());
        response.headers().get("cache-control").unwrap().to_str().unwrap().to_owned()
    }

    #[tokio::test]
    async fn a_read_carrying_the_service_account_header_is_answered_private() {
        let router = router();
        let anonymous = cache_control(&router, &[]).await;
        assert!(anonymous.starts_with("public"), "control: {anonymous}");
        let carrying = cache_control(&router, &[("x-api-key", "anything")]).await;
        assert!(carrying.starts_with("private"), "{carrying}");
    }
}

/// A cursor in a relay link, percent-encoded, reads back as itself; so does one sent with a
/// bare `+`, which a query string reads as a plus here, never as a space.
#[test]
fn parse_query_pairs_reads_a_cursor_back_as_itself() {
    let cursor = "eyJ2IjoyLCJvIjoiMDEyMzQ1Njc4OWFiY2RlZiIsImsiOlsiQcW+Il0sImMiOjQyfQ==";
    let encoded = cursor.replace('+', "%2B").replace('=', "%3D");
    for query in [
        format!("first=2&after={encoded}"),
        format!("first=2&after={cursor}"),
    ] {
        let pairs = parse_query_pairs(&query);
        assert_eq!(pairs[1], ("after".to_string(), cursor.to_string()), "{query}");
    }
}
