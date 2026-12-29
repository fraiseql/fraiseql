//! What a submission to `/operations/v1/{operation}` is refused for, before anything is
//! stored.
//!
//! The store's pool is lazy and points at a port nothing listens on, so a submission that
//! passes every check fails when it is stored, with a 500. A refusal is answered before
//! that, with its own status.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, a failed setup must fail loudly

use std::{collections::HashMap, sync::Arc};

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use fraiseql_core::{runtime::Executor, schema::CompiledSchema};
use fraiseql_test_utils::failing_adapter::FailingAdapter;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::{AsyncOperationsState, router};
use crate::{
    async_operations::{AsyncOperationStore, AsyncOperationsRuntime},
    routes::graphql::AppState,
    server_config::AsyncOperationsConfig,
    trusted_documents::{TrustedDocumentMode, TrustedDocumentStore},
};

/// The operation the allowlist names.
const OPERATION: &str = "users";

fn state(app: AppState) -> AsyncOperationsState {
    AsyncOperationsState {
        runtime: AsyncOperationsRuntime {
            store:  Arc::new(AsyncOperationStore::new(
                sqlx::postgres::PgPoolOptions::new()
                    .acquire_timeout(std::time::Duration::from_secs(1))
                    .connect_lazy("postgres://unused@127.0.0.1:1/unused")
                    .unwrap(),
            )),
            config: Arc::new(AsyncOperationsConfig {
                operations: vec![OPERATION.to_string()],
                ..AsyncOperationsConfig::default()
            }),
        },
        app,
    }
}

fn app() -> AppState {
    AppState::new(Arc::new(Executor::new(CompiledSchema::new(), Arc::new(FailingAdapter::new()))))
}

/// An authenticated principal, as the auth layer leaves one on the request.
fn principal() -> crate::middleware::AuthUser {
    crate::middleware::AuthUser(fraiseql_core::security::AuthenticatedUser {
        user_id:      fraiseql_core::types::UserId::new("submitter"),
        scopes:       Vec::new(),
        expires_at:   fraiseql_core::fraiseql_time::Timestamp::now()
            + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
        email:        None,
        display_name: None,
        extra_claims: HashMap::new(),
        provenance:   fraiseql_core::security::Provenance::BearerToken,
    })
}

/// Submit `query` to the allowlisted operation; the status and the JSON body.
async fn submit(app: AppState, query: &str) -> (StatusCode, Value) {
    let mut request = Request::post(format!("/operations/v1/{OPERATION}"))
        .header("content-type", "application/json")
        .body(Body::from(json!({ "query": query }).to_string()))
        .unwrap();
    request.extensions_mut().insert(principal());
    let response = router(state(app)).oneshot(request).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

fn with_store(mode: TrustedDocumentMode) -> AppState {
    let documents = HashMap::from([("sha256:users".to_string(), "{ users { id } }".to_string())]);
    app().with_trusted_docs(Arc::new(TrustedDocumentStore::from_documents(documents, mode)))
}

/// Strict trusted documents refuse the text of a submission as `/graphql` refuses it, before
/// it is stored. Boot refuses this configuration; the store is set here directly, so this
/// is the refusal the handler owes on its own.
#[tokio::test]
async fn submitted_text_is_admitted_by_the_trusted_document_store() {
    let (status, body) = submit(with_store(TrustedDocumentMode::Strict), "{ users { id } }").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        body["error"],
        json!(crate::error::GraphQLError::forbidden_query().message),
        "{body}"
    );
}

/// A permissive store, or none, admits the text, and the submission reaches the store.
#[tokio::test]
async fn admitted_text_reaches_the_store() {
    for app in [with_store(TrustedDocumentMode::Permissive), app()] {
        let (status, body) = submit(app, "{ users { id } }").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "stored, and the pool fails: {body}");
    }
}

/// A document runs exactly one root field, the operation its route names. Introspection
/// fields count as root fields: beside the operation they are a second root, and alone
/// they are not the operation. A root fragment counts for the fields it selects.
#[tokio::test]
async fn a_document_selects_exactly_the_operation_its_route_names() {
    let mut accepted = Vec::new();
    for query in [
        "{ users { id } posts { id } }",
        "{ users { id } __typename }",
        "{ users { id } __schema { types { name } } }",
        "{ __schema { types { name } } }",
        "{ __typename }",
        "{ users: posts { id } }",
        "query { ...Both } fragment Both on Query { users { id } posts { id } }",
        "{ users { id } } mutation Other { posts { id } }",
    ] {
        let (status, body) = submit(app(), query).await;
        if status != StatusCode::BAD_REQUEST {
            accepted.push(format!("{query}: {status} {body}"));
        }
    }
    assert!(accepted.is_empty(), "not refused: {accepted:#?}");
}

/// The operation alone, written directly or through a root fragment, is accepted and
/// reaches the store.
#[tokio::test]
async fn the_operation_alone_is_accepted() {
    for query in [
        "{ users { id } }",
        "query Named { users { id } }",
        "query { ...Only } fragment Only on Query { users { id } }",
    ] {
        let (status, body) = submit(app(), query).await;
        assert_eq!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "{query}: stored, the pool fails: {body}"
        );
    }
}

/// The operation selecting `id` under `n` aliases.
fn aliased(n: usize) -> String {
    use std::fmt::Write as _;
    let mut fields = String::new();
    for i in 0..n {
        write!(fields, "a{i}: id ").unwrap();
    }
    format!("{{ users {{ {fields}}} }}")
}

/// The depth, complexity and alias limits `/graphql` applies refuse a document at
/// submission, before it is stored: a document over a limit is refused at the door, not
/// queued to fail later.
#[tokio::test]
async fn the_structural_limits_refuse_a_document_before_it_is_stored() {
    let over_aliases = aliased(31);
    let deep = "{ users { a { b { c { d { e { id } } } } } } }";
    let wide = "{ users { a b c d e f g h i j } }";
    let limited = || {
        app().with_validator(
            crate::validation::RequestValidator::without_schema()
                .with_max_depth(4)
                .with_max_complexity(5),
        )
    };
    let mut accepted = Vec::new();
    for (what, app, query) in [
        ("31 aliases, default limit 30", app(), over_aliases.as_str()),
        ("depth 7, limit 4", limited(), deep),
        ("complexity over 5", limited(), wide),
    ] {
        let (status, body) = submit(app, query).await;
        if status != StatusCode::BAD_REQUEST {
            accepted.push(format!("{what}: {status} {body}"));
        }
    }
    assert!(accepted.is_empty(), "not refused: {accepted:#?}");
}

/// A document within the limits reaches the store.
#[tokio::test]
async fn a_document_within_the_limits_reaches_the_store() {
    let (status, body) = submit(app(), &aliased(30)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "stored, the pool fails: {body}");
}

/// The tenant a submission runs as, and the schema its document is scored against.
mod tenant_scoring {
    use fraiseql_core::db::types::JsonbValue;

    use super::*;
    use crate::{
        routes::before_mutation::hook_reads_tests::{TENANT, principal},
        service_account::ServicePrincipal,
        tenancy::TenantExecutorRegistry,
        validation::RequestValidator,
    };

    /// Selects the allowlisted operation: 3 where `users` reads one object, 201 where it
    /// reads a list of the default page.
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
                "name": OPERATION,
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
    fn app(default_list: bool, tenant: Option<bool>) -> AppState {
        let default = executor(default_list);
        let app = AppState::new(Arc::clone(&default))
            .with_validator(RequestValidator::new(default.list_shapes()).with_max_complexity(50));
        let registry = TenantExecutorRegistry::new(Arc::clone(&app.executor));
        if let Some(list) = tenant {
            registry.upsert(TENANT, executor(list));
        }
        app.with_tenant_registry(Arc::new(registry))
    }

    /// [`DOCUMENT`] submitted as tenant [`TENANT`].
    async fn submit_as_tenant(app: AppState) -> (StatusCode, Value) {
        let mut request = Request::post(format!("/operations/v1/{OPERATION}"))
            .header("content-type", "application/json")
            .body(Body::from(json!({ "query": DOCUMENT }).to_string()))
            .unwrap();
        request.extensions_mut().insert(ServicePrincipal(principal()));
        let response = router(state(app)).oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    /// A tenant's submission is scored against the tenant's schema: its list is refused
    /// where the default schema reads one object.
    #[tokio::test]
    async fn a_tenants_submission_is_scored_against_the_tenants_schema() {
        let (status, body) = submit_as_tenant(app(false, Some(true))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.to_string().contains("maximum complexity"), "{body}");

        let (status, body) = submit_as_tenant(app(true, Some(false))).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "stored, the pool fails: {body}");
    }

    /// A tenant's submission is charged what the tenant's schema says it costs: its list,
    /// over the tenant's per-request budget, is refused at submission where the default
    /// schema reads one object.
    #[tokio::test]
    async fn a_tenants_submission_is_charged_by_the_tenants_schema() {
        let registry =
            TenantExecutorRegistry::new(Arc::new(arc_swap::ArcSwap::from(executor(false))));
        let quota = crate::tenancy::registry::TenantQuota {
            cost_budget: Some(100),
            ..crate::tenancy::registry::TenantQuota::default()
        };
        registry.upsert_with_quota(TENANT, executor(true), quota);
        let app = AppState::new(executor(false)).with_tenant_registry(Arc::new(registry));
        let (status, body) = submit_as_tenant(app).await;
        // The default schema's estimate is under the budget: charged by it, the submission
        // would be stored, and the pool would fail it with a 500.
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "refused for its cost: {body}");
    }

    /// A submission naming an unregistered tenant, with a document over the cap, is refused
    /// for its tenant: the tenant is resolved before the document is scored, and the one
    /// record is the tenant's. The control: the same document from a registered tenant is
    /// refused for the document alone, which writes no record.
    #[tokio::test]
    async fn a_submission_refused_for_its_tenant_and_its_document_gets_the_tenant_refusal() {
        let (status, body) = submit_as_tenant(app(true, Some(true))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.to_string().contains("maximum complexity"), "{body}");
        #[cfg(feature = "auth")]
        {
            let records = crate::admission::audit::captured::take_entries();
            assert!(records.is_empty(), "the document refusal writes none: {records:?}");
        }
        let (status, body) = submit_as_tenant(app(true, None)).await;
        assert!(body.to_string().contains("is not registered"), "{status} {body}");
        assert!(!body.to_string().contains("maximum complexity"), "{body}");
        #[cfg(feature = "auth")]
        {
            let context = crate::admission::audit::captured::take_the_tenant_refusal("dispatch");
            assert!(context.contains("requested_tenant=\"acme\""), "{context}");
        }
    }
}
