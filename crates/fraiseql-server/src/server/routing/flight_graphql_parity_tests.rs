//! Flight refuses what `/graphql` refuses, with the same message.
//!
//! Each row builds one server state with one limit or policy set, sends one document to
//! `/graphql` and to the Flight GraphQL seam, and asserts that `/graphql` refused it for
//! the reason the row names and that Flight's refusal carries the same message. The empty
//! fixture schema fails every document at execution on both transports, so a row that
//! did not name its reason would pass on two execution failures.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable

use std::sync::Arc;

use axum::body::Body;
use fraiseql_arrow::QueryExecutor as _;
use fraiseql_core::{
    graphql::RequestValidator,
    schema::CompiledSchema,
    security::{IntrospectionPolicy, SecurityContext},
    types::UserId,
};
use fraiseql_test_utils::failing_adapter::FailingAdapter;
use http::Request;
use tower::ServiceExt;

use crate::{
    arrow::policy_seam::PolicyGatedExecutor, routes::graphql::AppState, server::Server,
    server_config::ServerConfig,
};

async fn server() -> Server {
    let config = ServerConfig {
        cors_enabled: false,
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

/// The first error message `/graphql` answers `query` with, if it refused it.
async fn graphql_refusal(
    server: &Server,
    state: &AppState,
    query: &str,
    variables: Option<&serde_json::Value>,
) -> Option<String> {
    let app = server.build_graphql_router(state);
    let request = Request::builder()
        .method("POST")
        .uri("/graphql")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({ "query": query, "variables": variables }).to_string(),
        ))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    body["errors"][0]["message"].as_str().map(str::to_string)
}

fn flight_context() -> SecurityContext {
    let user = fraiseql_core::security::auth_middleware::AuthenticatedUser {
        user_id:      UserId::new("flight-parity-user"),
        scopes:       vec!["user".to_string()],
        expires_at:   fraiseql_core::fraiseql_time::Timestamp::now()
            + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
        email:        None,
        display_name: None,
        extra_claims: std::collections::HashMap::new(),
        provenance:   fraiseql_core::security::Provenance::BearerToken,
    };
    SecurityContext::from_user(&user, "req-flight-parity".to_string())
}

/// Send `query` to both transports over `state` and assert that `/graphql` refuses it
/// with a message containing `reason`, and Flight with the same message.
async fn assert_parity(row: &str, server: &Server, state: AppState, query: &str, reason: &str) {
    assert_parity_with(row, server, state, query, None, reason).await;
}

async fn assert_parity_with(
    row: &str,
    server: &Server,
    state: AppState,
    query: &str,
    variables: Option<&serde_json::Value>,
    reason: &str,
) {
    let expected = graphql_refusal(server, &state, query, variables)
        .await
        .unwrap_or_else(|| panic!("{row}: /graphql served the document"));
    assert!(expected.contains(reason), "{row}: /graphql said {expected:?}");
    let flight = PolicyGatedExecutor::new(state)
        .execute_with_security(
            query,
            variables,
            &fraiseql_core::security::AdmittedCaller::for_test(flight_context().clone()),
            &fraiseql_arrow::CallerAddress("192.0.2.1".to_string()),
        )
        .await
        .expect_err("Flight refuses what /graphql refuses");
    assert!(
        flight.to_string().contains(&expected),
        "{row}: /graphql said {expected:?}, Flight said {flight}"
    );
}

#[tokio::test]
async fn flight_refuses_a_document_over_the_depth_limit() {
    let server = server().await;
    let state = server
        .build_app_state()
        .with_validator(RequestValidator::without_schema().with_max_depth(2));
    assert_parity("depth", &server, state, "{ a { b { c { d } } } }", "maximum depth").await;
}

#[tokio::test]
async fn flight_refuses_a_document_over_the_complexity_limit() {
    let server = server().await;
    let state = server
        .build_app_state()
        .with_validator(RequestValidator::without_schema().with_max_complexity(3));
    assert_parity("complexity", &server, state, "{ a b c d e f g h }", "maximum complexity").await;
}

#[tokio::test]
async fn flight_refuses_a_document_over_the_alias_limit() {
    let server = server().await;
    let state = server
        .build_app_state()
        .with_validator(RequestValidator::without_schema().with_max_aliases(1));
    assert_parity("aliases", &server, state, "{ a0: x a1: x a2: x }", "maximum alias count").await;
}

#[tokio::test]
async fn flight_refuses_introspection_the_policy_disables() {
    let server = server().await;
    let state = server
        .build_app_state()
        .with_introspection_policy(IntrospectionPolicy::Disabled);
    assert_parity(
        "introspection",
        &server,
        state,
        "{ __schema { types { name } } }",
        "Introspection queries are disabled",
    )
    .await;
}

#[tokio::test]
async fn flight_refuses_a_variables_payload_that_is_not_an_object() {
    let server = server().await;
    let state = server.build_app_state();
    let variables = serde_json::json!([1, 2]);
    assert_parity_with(
        "variables",
        &server,
        state,
        "{ a }",
        Some(&variables),
        "Variables must be an object",
    )
    .await;
}

/// The tenant a Flight ticket runs as, and the schema its document is scored against.
mod tenant_scoring {
    use fraiseql_core::{db::types::JsonbValue, runtime::Executor};
    use serde_json::json;

    use super::*;
    use crate::{
        routes::before_mutation::hook_reads_tests::{TENANT, principal},
        tenancy::TenantExecutorRegistry,
    };

    /// 3 where `users` reads one object, 201 where it reads a list of the default page.
    const DOCUMENT: &str = "{ users { id name } }";

    /// `users`, reading a list when `list`, else one `User`.
    fn executor(list: bool) -> Arc<Executor> {
        let mut schema: CompiledSchema = serde_json::from_value(json!({
            "types": [{
                "name": "User",
                "sql_source": "v_user",
                "fields": [
                    { "name": "id", "field_type": "Int" },
                    { "name": "name", "field_type": "String" }
                ]
            }],
            "queries": [{
                "name": "users",
                "return_type": "User",
                "sql_source": "v_user",
                "returns_list": list
            }]
        }))
        .unwrap();
        schema.build_indexes();
        let adapter = FailingAdapter::new()
            .with_response("v_user", vec![JsonbValue::new(json!({ "id": 1, "name": "a" }))]);
        Arc::new(Executor::new(schema, Arc::new(adapter)))
    }

    /// The default reads `default_list`, its gate held to 50; tenant [`TENANT`] runs on
    /// `tenant` when given, and is unregistered otherwise.
    fn state(default_list: bool, tenant: Option<bool>) -> AppState {
        let default = executor(default_list);
        let state = AppState::new(Arc::clone(&default))
            .with_validator(RequestValidator::new(default.list_shapes()).with_max_complexity(50));
        let registry = TenantExecutorRegistry::new(Arc::clone(&state.executor));
        if let Some(list) = tenant {
            registry.upsert(TENANT, executor(list));
        }
        state.with_tenant_registry(Arc::new(registry))
    }

    /// Flight's answer to [`DOCUMENT`] as tenant [`TENANT`]: its error text, or `None`.
    async fn refusal(state: AppState) -> Option<String> {
        PolicyGatedExecutor::new(state)
            .execute_with_security(
                DOCUMENT,
                None,
                &fraiseql_core::security::AdmittedCaller::for_test(principal().clone()),
                &fraiseql_arrow::CallerAddress("192.0.2.1".to_string()),
            )
            .await
            .err()
            .map(|e| e.to_string())
    }

    /// A tenant's ticket is scored against the tenant's schema: its list is refused where
    /// the default schema reads one object, its one object admitted where it reads a list.
    #[tokio::test]
    async fn a_tenants_ticket_is_scored_against_the_tenants_schema() {
        let refused = refusal(state(false, Some(true))).await.unwrap_or_default();
        assert!(refused.contains("maximum complexity"), "{refused}");

        let admitted = refusal(state(true, Some(false))).await;
        assert!(
            !admitted.as_deref().unwrap_or_default().contains("maximum complexity"),
            "{admitted:?}"
        );
    }

    /// A ticket for an unregistered tenant, with a document over the cap, is refused for its
    /// tenant: the tenant is resolved before the document is scored, and the one record is
    /// the tenant's. The control: the same ticket from a registered tenant is refused for
    /// the document alone, which writes no record.
    #[tokio::test]
    async fn a_ticket_refused_for_its_tenant_and_its_document_gets_the_tenant_refusal() {
        let refused = refusal(state(true, Some(true))).await.unwrap_or_default();
        assert!(refused.contains("maximum complexity"), "{refused}");
        #[cfg(feature = "auth")]
        {
            let records = crate::admission::audit::captured::take_entries();
            assert!(records.is_empty(), "the document refusal writes none: {records:?}");
        }
        let refused = refusal(state(true, None)).await.unwrap_or_default();
        assert!(refused.contains("is not registered"), "{refused}");
        #[cfg(feature = "auth")]
        {
            let context = crate::admission::audit::captured::take_the_tenant_refusal("dispatch");
            assert!(context.contains("requested_tenant=\"acme\""), "{context}");
        }
    }
}
