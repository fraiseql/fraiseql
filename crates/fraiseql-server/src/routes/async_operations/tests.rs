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
use fraiseql_core::{db::types::JsonbValue, runtime::Executor, schema::CompiledSchema};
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
                operations: [
                    OPERATION,
                    operation_gates::BEHIND_A_ROLE,
                    operation_gates::WRITE,
                ]
                .map(str::to_string)
                .to_vec(),
                ..AsyncOperationsConfig::default()
            }),
        },
        app,
    }
}

/// A server whose default schema reads `users` as one object.
fn app() -> AppState {
    AppState::new(executor(false))
}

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

/// What the operation's own gates refuse its submitter is refused at submission, by the
/// tenant's schema, before a replay is answered or a cost is charged, and answered and
/// recorded as `/graphql` answers and records it.
mod operation_gates {
    use super::*;
    use crate::{
        routes::before_mutation::hook_reads_tests::{TENANT, principal},
        service_account::ServicePrincipal,
        tenancy::{TenantExecutorRegistry, registry::TenantQuota},
    };

    /// A query root behind the `auditor` role, which the submitter does not hold.
    pub(super) const BEHIND_A_ROLE: &str = "ledger";
    /// A mutation answering a `User`.
    pub(super) const WRITE: &str = "createUser";

    /// `User.secret` behind `read:secret`, a scope the submitter does not hold.
    fn gated() -> Arc<Executor> {
        let mut schema: CompiledSchema = serde_json::from_value(json!({
            "types": [{
                "name": "User",
                "sql_source": "v_user",
                "fields": [
                    { "name": "id", "field_type": "Int" },
                    { "name": "secret", "field_type": "String", "requires_scope": "read:secret" }
                ]
            }],
            "queries": [
                { "name": OPERATION, "return_type": "User", "sql_source": "v_user" },
                { "name": BEHIND_A_ROLE, "return_type": "User", "sql_source": "v_user",
                  "requires_role": "auditor" }
            ],
            "mutations": [
                { "name": WRITE, "return_type": "User", "sql_source": "fn_create_user" }
            ]
        }))
        .unwrap();
        schema.build_indexes();
        Arc::new(Executor::new(schema, Arc::new(FailingAdapter::new())))
    }

    /// The default schema reads `users` without the gates; tenant [`TENANT`] runs on
    /// [`gated`], under `quota`.
    fn app(quota: TenantQuota) -> AppState {
        let registry =
            TenantExecutorRegistry::new(Arc::new(arc_swap::ArcSwap::from(executor(false))));
        registry.upsert_with_quota(TENANT, gated(), quota);
        AppState::new(executor(false)).with_tenant_registry(Arc::new(registry))
    }

    /// `query` submitted to `operation` as tenant [`TENANT`], with `key` as its
    /// `Idempotency-Key`.
    async fn submit_as_tenant(
        app: &AppState,
        operation: &str,
        query: &str,
        key: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut request = Request::post(format!("/operations/v1/{operation}"))
            .header("content-type", "application/json");
        if let Some(key) = key {
            request = request.header("idempotency-key", key);
        }
        let mut request = request.body(Body::from(json!({ "query": query }).to_string())).unwrap();
        request.extensions_mut().insert(ServicePrincipal(principal()));
        let response = router(state(app.clone())).oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    /// What the tenant's executor answers `query` with when it runs it as the submitter:
    /// the status and the message `/graphql` serves.
    async fn as_run(query: &str) -> (StatusCode, String) {
        let caller = fraiseql_core::security::AdmittedCaller::for_test(principal());
        let error = gated().execute_with_security(query, None, &caller).await.unwrap_err();
        let served = crate::error::GraphQLError::from_fraiseql_error(&error);
        (StatusCode::from_u16(error.status_code()).unwrap(), served.message)
    }

    /// The records written since the last call, by event type.
    fn records() -> Vec<String> {
        #[cfg(feature = "auth")]
        {
            crate::admission::audit::captured::take_entries()
                .into_iter()
                .map(|entry| entry.event_type.as_str().to_owned())
                .collect()
        }
        #[cfg(not(feature = "auth"))]
        Vec::new()
    }

    /// S1, S2, S3: a field the scope does not grant, on a query root and on a mutation's
    /// payload, and an operation behind a role, are refused at submission as running the
    /// operation refuses them; a denial is recorded as `/graphql` records it. The default
    /// schema has none of these gates: the tenant's decides.
    #[tokio::test]
    async fn what_the_operation_refuses_its_submitter_is_refused_at_submission() {
        let app = app(TenantQuota::default());
        let _ = records();
        for (operation, query, denial) in [
            (OPERATION, "{ users { id secret } }", true),
            (WRITE, "mutation { createUser { id secret } }", true),
            (BEHIND_A_ROLE, "{ ledger { id } }", false),
        ] {
            let (status, body) = submit_as_tenant(&app, operation, query, None).await;
            let (run_status, run_message) = as_run(query).await;
            assert_eq!(status, run_status, "{query}: {body}");
            assert_eq!(body, json!({ "error": run_message }), "{query}");
            if cfg!(feature = "auth") {
                let expected: &[&str] = if denial {
                    &["authorization_denied"]
                } else {
                    &[]
                };
                assert_eq!(records(), expected, "{query}");
            }
        }
        let (status, _) = as_run("{ users { id secret } }").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    /// S4: a refused submission is charged nothing and stores no replay: retried under its
    /// key it is refused again, and the window's budget still admits the operation the
    /// submitter may run, which a charge for the refused one would have spent.
    #[tokio::test]
    async fn a_refused_submission_is_charged_nothing_and_replays_nothing() {
        let (refused, granted) = ("{ users { id secret } }", "{ users { id } }");
        let tenant = gated();
        let cost = |query| dispatch_cost(query, &tenant);
        let app = app(TenantQuota {
            cost_budget_per_minute: Some(cost(refused) + cost(granted) - 1),
            ..TenantQuota::default()
        });
        for _ in 0..2 {
            let (status, body) = submit_as_tenant(&app, OPERATION, refused, Some("k-1")).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "refused, not replayed: {body}");
        }
        let (status, body) = submit_as_tenant(&app, OPERATION, granted, None).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "stored, the pool fails: {body}");
    }

    /// A key that holds a replay does not answer what the submitter may no longer run: the
    /// submitter stored the operation under the key when its scope granted the field, and
    /// with the scope gone the same body under the same key is refused, not replayed.
    #[tokio::test]
    async fn a_key_holding_a_replay_does_not_answer_what_its_submitter_is_refused() {
        let refused = "{ users { id secret } }";
        let app = app(TenantQuota::default());
        let scope = crate::routes::idempotency::IdempotencyScope {
            tenant:    Some(TENANT.to_owned()),
            principal: Some(principal().user_id.to_string()),
            method:    "POST".to_string(),
            path:      format!("/operations/v1/{OPERATION}"),
        };
        let stored = json!({ "op_id": "stored-before", "status": "queued" });
        app.idempotency_store
            .store(
                scope.key("k-2"),
                crate::routes::idempotency::hash_body(
                    &json!({ "query": refused, "variables": null }),
                ),
                crate::routes::idempotency::StoredResponse {
                    status:  StatusCode::ACCEPTED.as_u16(),
                    headers: Vec::new(),
                    body:    Some(stored.clone()),
                },
            )
            .await;
        let (status, body) = submit_as_tenant(&app, OPERATION, refused, Some("k-2")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "refused, not replayed: {body}");
        assert_ne!(body, stored, "{body}");
    }

    /// S5: what the submitter may run is unchanged: it is stored.
    #[tokio::test]
    async fn an_operation_the_submitter_may_run_is_stored() {
        let app = app(TenantQuota::default());
        for (operation, query) in [
            (OPERATION, "{ users { id } }"),
            (WRITE, "mutation { createUser { id } }"),
        ] {
            let (status, body) = submit_as_tenant(&app, operation, query, None).await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{query}: stored: {body}");
        }
    }

    /// The cost a submission of `query` is charged on `executor`.
    fn dispatch_cost(query: &str, executor: &Executor) -> usize {
        let cost = crate::tenancy::dispatch::estimate_request_cost(query, None, executor).unwrap();
        usize::try_from(cost).unwrap()
    }
}
