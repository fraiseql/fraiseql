//! A `before:mutation` hook's reads are charged to the request whose write it gates, on
//! every server surface that hands the engine a write.
//!
//! Each surface is driven in process, with one write by a principal of tenant `acme`, to
//! an executor whose gate is a witness: it records the hook-read scope the engine sees, and
//! may read through the request's bridge. The scope must be explicit on every surface
//! ([`DRIVEN`] is pinned against the admission matrix's `HookReadCost` column, so a new
//! surface without a driving test fails there), and a read the tenant's budgets refuse
//! must reach the caller as that refusal.
//!
//! **Execution engine:** in-memory (no database required)
//! **Parallelism:** safe

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code

use std::sync::{Arc, Mutex};

use fraiseql_core::{
    error::{FraiseQLError, Result as CoreResult},
    runtime::{Executor, RuntimeConfig},
    schema::CompiledSchema,
    security::{
        BeforeMutationGate, BeforeMutationOutcome, BeforeMutationRequest, RequestReadScope,
        SecurityContext,
    },
    types::TenantId,
};
use fraiseql_test_utils::failing_adapter::FailingAdapter;
use serde_json::json;

use crate::{
    routes::graphql::AppState,
    tenancy::{TenantExecutorRegistry, registry::TenantQuota},
};

/// The surfaces driven here, by their admission-matrix name: every surface whose
/// `HookReadCost` cell is applied.
pub const DRIVEN: [&str; 7] = [
    "GraphQl",
    "AsyncOperations",
    "Rest",
    "Mcp",
    "Flight",
    "Grpc",
    "FunctionsBridge",
];

/// The tenant every write is made for.
pub const TENANT: &str = "acme";

/// The read a reading witness makes through the request's bridge.
const READ: &str = "{ users { id } }";

/// The write, as a document.
const WRITE: &str = "mutation { createUser { id } }";

/// A gate that records the hook-read scope it is adjudicated in, reads [`READ`] through
/// the request's bridge when `reads`, and refuses the write: with the read's cost refusal
/// when there was one, else by aborting.
#[derive(Default)]
struct Witness {
    scopes: Mutex<Vec<RequestReadScope>>,
    reads:  bool,
}

impl Witness {
    fn reading() -> Arc<Self> {
        Arc::new(Self {
            reads: true,
            ..Self::default()
        })
    }

    fn scopes(&self) -> Vec<RequestReadScope> {
        self.scopes.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl BeforeMutationGate for Witness {
    async fn before_mutation(
        &self,
        request: &BeforeMutationRequest<'_>,
    ) -> CoreResult<BeforeMutationOutcome> {
        self.scopes.lock().unwrap().push(fraiseql_core::security::request_read_scope());
        if self.reads {
            let reader = request.reader.as_ref().expect("the engine hands every write a bridge");
            if let Err(error @ FraiseQLError::CostExceeded { .. }) = reader.query(READ, None).await
            {
                return Err(error);
            }
        }
        Ok(BeforeMutationOutcome::Abort {
            reason: "witnessed".to_string(),
        })
    }
}

/// A schema with a readable `users` and a `createUser` write.
fn schema() -> CompiledSchema {
    let mut schema: CompiledSchema = serde_json::from_value(json!({
        "types": [{
            "name": "User",
            "sql_source": "v_user",
            "fields": [ { "name": "id", "field_type": "Int" } ]
        }],
        "queries": [{
            "name": "users",
            "return_type": "User",
            "sql_source": "v_user",
            "returns_list": true
        }],
        "mutations": [{
            "name": "createUser",
            "return_type": "User",
            "sql_source": "fn_create_user",
            "operation": { "Insert": { "table": "users" } },
            "arguments": []
        }]
    }))
    .unwrap();
    schema.build_indexes();
    schema
}

/// The executor every surface writes through: `schema` over an adapter that answers
/// `users`, gated by `witness`.
fn executor(schema: CompiledSchema, witness: &Arc<Witness>) -> Arc<Executor> {
    let adapter = FailingAdapter::new().with_response(
        "v_user",
        vec![fraiseql_core::db::types::JsonbValue::new(
            json!({ "id": 1 }),
        )],
    );
    let gate: Arc<dyn BeforeMutationGate> = Arc::clone(witness) as _;
    Arc::new(Executor::with_config(
        schema,
        Arc::new(adapter),
        RuntimeConfig::default().with_before_mutation_gate(gate),
    ))
}

/// A tenant `acme` running on `executor`, with a minute window of `window`.
fn registry(
    state: &AppState,
    executor: &Arc<Executor>,
    window: usize,
) -> Arc<TenantExecutorRegistry> {
    let registry = TenantExecutorRegistry::new(Arc::clone(&state.executor));
    registry.upsert_with_quota(
        TENANT,
        Arc::clone(executor),
        TenantQuota {
            cost_budget_per_minute: Some(window),
            ..TenantQuota::default()
        },
    );
    Arc::new(registry)
}

/// The state every surface serves: `executor` as the default and as tenant `acme`'s.
pub fn state(executor: &Arc<Executor>, window: usize) -> AppState {
    let state = AppState::new(Arc::clone(executor));
    let registry = registry(&state, executor, window);
    state.with_tenant_registry(registry)
}

/// The state every surface serves, with tenant `acme` held to a per-request budget one
/// unit short of the write and one hook read together.
fn per_request_state(executor: &Arc<Executor>) -> AppState {
    #[allow(clippy::cast_possible_truncation)] // Reason: a test budget of a few units
    let budget = (cost(WRITE) + cost(READ) - 1) as usize;
    budgeted_state(executor, budget)
}

/// The state every surface serves, with tenant `acme` held to a per-request `budget`.
pub fn budgeted_state(executor: &Arc<Executor>, budget: usize) -> AppState {
    let state = AppState::new(Arc::clone(executor));
    let registry = TenantExecutorRegistry::new(Arc::clone(&state.executor));
    registry.upsert_with_quota(
        TENANT,
        Arc::clone(executor),
        TenantQuota {
            cost_budget: Some(budget),
            ..TenantQuota::default()
        },
    );
    state.with_tenant_registry(Arc::new(registry))
}

/// A principal of tenant `acme`.
pub fn principal() -> SecurityContext {
    SecurityContext {
        user_id:          "u-acme".into(),
        roles:            vec![],
        tenant_id:        Some(TenantId::from(TENANT)),
        scopes:           vec![],
        attributes:       std::collections::HashMap::default(),
        request_id:       "req-hook-reads".to_string(),
        ip_address:       None,
        expires_at:       fraiseql_time::Timestamp::now()
            + fraiseql_time::jiff::SignedDuration::from_hours(1),
        authenticated_at: fraiseql_time::Timestamp::now(),
        issuer:           None,
        audience:         None,
        email:            None,
        display_name:     None,
    }
}

/// The cost the engine scores `document` at, on [`schema`].
fn cost(document: &str) -> u64 {
    fraiseql_core::graphql::estimate_query_cost(
        &fraiseql_core::graphql::parse_graphql_document(document).unwrap(),
        &schema().operation_cost_weights,
        None,
        &fraiseql_core::graphql::list_shapes::ListShapes::of_schema(
            &schema(),
            fraiseql_core::runtime::RuntimeConfig::default().max_page_size,
        ),
    ) as u64
}

/// What `acme`'s minute window of `window` has taken: the most it still admits, subtracted.
pub fn spent(state: &AppState, window: u64) -> u64 {
    spent_in(state.tenant_registry().unwrap(), window)
}

/// [`spent`], in `registry`.
pub fn spent_in(registry: &TenantExecutorRegistry, window: u64) -> u64 {
    for spent in 0..=window {
        #[allow(clippy::cast_possible_truncation)] // Reason: a test window of a few units
        let left = (window - spent) as usize;
        if registry.charge_cost_window(TENANT, None, left).is_ok() {
            assert!(
                registry.charge_cost_window(TENANT, None, 1).is_err(),
                "the window took exactly what was left"
            );
            return spent;
        }
    }
    panic!("the window admits nothing");
}

// ── /graphql ────────────────────────────────────────────────────────────────

mod graphql {
    use axum::{
        Router,
        body::Body,
        http::{Request, StatusCode},
        routing::post,
    };
    use tower::ServiceExt as _;

    use super::*;
    use crate::{routes::graphql::graphql_handler, service_account::ServicePrincipal};

    async fn post_write(state: AppState) -> (StatusCode, axum::http::HeaderMap, serde_json::Value) {
        let router = Router::new().route("/graphql", post(graphql_handler)).with_state(state);
        let mut request = Request::builder()
            .method("POST")
            .uri("/graphql")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&json!({ "query": WRITE })).unwrap()))
            .unwrap();
        request.extensions_mut().insert(ServicePrincipal(principal()));
        let response = router.oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, headers, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    /// The write's hook runs in the request's metered scope.
    #[tokio::test]
    async fn a_writes_hook_reads_in_the_requests_metered_scope() {
        let witness = Arc::new(Witness::default());
        let state = state(&executor(schema(), &witness), 1_000);

        let (_, _, body) = post_write(state).await;

        assert_eq!(witness.scopes(), [RequestReadScope::Metered], "{body}");
    }

    /// The window takes exactly the document admission charged and the hook's read: the
    /// read is charged once, and the document is not charged a second time.
    #[tokio::test]
    async fn the_window_takes_the_document_and_the_hooks_read_once_each() {
        let witness = Witness::reading();
        let state = state(&executor(schema(), &witness), 1_000);

        let (_, _, body) = post_write(state.clone()).await;

        assert_eq!(witness.scopes(), [RequestReadScope::Metered], "{body}");
        assert!(cost(READ) > 0 && cost(WRITE) > 0);
        assert_eq!(spent(&state, 1_000), cost(WRITE) + cost(READ), "{body}");
    }

    /// A hook read the spent window refuses refuses the write with a 429 and its wait.
    #[tokio::test]
    async fn a_hook_read_the_window_refuses_answers_429_with_its_wait() {
        let witness = Witness::reading();
        #[allow(clippy::cast_possible_truncation)] // Reason: a test window of a few units
        let window = cost(WRITE) as usize;
        let state = state(&executor(schema(), &witness), window);

        let (status, headers, body) = post_write(state).await;

        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
        assert!(headers.contains_key("retry-after"), "{headers:?}");
    }

    /// The per-request budget bounds the document and its hook's reads together: a read
    /// that takes the request past it refuses the write as the operation's cost refusal,
    /// answered as `/graphql` answers one at admission.
    #[tokio::test]
    async fn the_per_request_budget_bounds_the_document_and_the_hooks_read_together() {
        let witness = Witness::reading();

        let (status, _, body) = post_write(per_request_state(&executor(schema(), &witness))).await;

        assert_eq!(status, crate::error::ErrorCode::OperationCostExceeded.status_code(), "{body}");
        let text = body.to_string();
        assert!(text.contains("OPERATION_COST_EXCEEDED"), "{body}");
        assert!(text.contains("per-request cost budget"), "{body}");
        assert!(
            !text.contains("witnessed"),
            "the read was refused before the hook decided: {body}"
        );
    }
}

// ── Arrow Flight ────────────────────────────────────────────────────────────

#[cfg(feature = "arrow")]
mod flight {
    use fraiseql_arrow::QueryExecutor as _;

    use super::*;
    use crate::arrow::policy_seam::PolicyGatedExecutor;

    #[tokio::test]
    async fn a_writes_hook_reads_in_the_requests_metered_scope() {
        let witness = Arc::new(Witness::default());
        let seam = PolicyGatedExecutor::new(state(&executor(schema(), &witness), 1_000));

        let _ = seam
            .execute_with_security(
                WRITE,
                None,
                &fraiseql_core::security::AdmittedCaller::for_test(principal().clone()),
                &fraiseql_arrow::CallerAddress("192.0.2.1".to_string()),
            )
            .await;

        assert_eq!(witness.scopes(), [RequestReadScope::Metered]);
    }
}

// ── The functions bridge ────────────────────────────────────────────────────

#[cfg(feature = "functions-runtime")]
mod functions_bridge {
    use fraiseql_functions::host::live::QueryExecutor as _;

    use super::*;
    use crate::query_bridge::{ExecutorSource, RunAsQueryExecutor};

    /// The bridge's declared identity: a job pinned to the tenant the principal is in.
    fn declared() -> fraiseql_core::security::DeclaredCaller {
        crate::query_bridge::declared(
            &fraiseql_core::schema::RunAs {
                tenant: principal().tenant_id.map(|t| t.0),
                ..fraiseql_core::schema::RunAs::default()
            },
            "hook-reads",
            "hook-reads-req",
        )
    }

    fn bridge(witness: &Arc<Witness>, window: usize) -> RunAsQueryExecutor {
        let state = state(&executor(schema(), witness), window);
        RunAsQueryExecutor::new(
            ExecutorSource::tenants(Arc::clone(state.tenant_registry().unwrap())),
            declared(),
        )
    }

    #[tokio::test]
    async fn a_writes_hook_reads_in_the_queries_metered_scope() {
        let witness = Arc::new(Witness::default());

        let _ = bridge(&witness, 1_000).execute_query(WRITE, None).await;

        assert_eq!(witness.scopes(), [RequestReadScope::Metered]);
    }

    /// The per-request budget bounds the query and its hook's read together.
    #[tokio::test]
    async fn the_per_request_budget_bounds_the_query_and_the_hooks_read_together() {
        let witness = Witness::reading();
        let state = per_request_state(&executor(schema(), &witness));
        let bridge = RunAsQueryExecutor::new(
            ExecutorSource::tenants(Arc::clone(state.tenant_registry().unwrap())),
            declared(),
        );

        let error = bridge.execute_query(WRITE, None).await.unwrap_err();

        assert!(
            matches!(
                error,
                FraiseQLError::CostExceeded {
                    retry_after_secs: None,
                    ..
                }
            ),
            "refused before the hook decided: {error:?}"
        );
    }

    /// A hook read the spent window refuses fails the function's query with that
    /// refusal, its wait included, so a durable dispatch can retry it.
    #[tokio::test]
    async fn a_hook_read_the_window_refuses_fails_the_query_with_its_wait() {
        let witness = Witness::reading();
        #[allow(clippy::cast_possible_truncation)] // Reason: a test window of a few units
        let window = cost(WRITE) as usize;

        let error = bridge(&witness, window).execute_query(WRITE, None).await.unwrap_err();

        assert!(
            matches!(
                error,
                FraiseQLError::CostExceeded {
                    retry_after_secs: Some(_),
                    ..
                }
            ),
            "{error:?}"
        );
    }
}

// ── REST ────────────────────────────────────────────────────────────────────

#[cfg(feature = "rest")]
mod rest {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt as _;

    use super::*;
    use crate::{
        routes::rest::{RestMountConfig, rest_router},
        service_account::ServicePrincipal,
    };

    /// [`schema`], served over REST.
    fn rest_schema() -> CompiledSchema {
        let mut schema = schema();
        schema.rest_config = Some(fraiseql_core::schema::RestConfig {
            enabled: true,
            ..fraiseql_core::schema::RestConfig::default()
        });
        schema
    }

    /// `POST /rest/v1/users` as the `acme` principal, against a window of `window`.
    async fn post_write(
        witness: &Arc<Witness>,
        window: usize,
    ) -> (StatusCode, axum::http::HeaderMap, AppState) {
        let (status, headers, state, _) =
            post_write_on(state(&executor(rest_schema(), witness), window)).await;
        (status, headers, state)
    }

    /// `POST /rest/v1/users` as the `acme` principal, on `state`: with the response body.
    async fn post_write_on(
        state: AppState,
    ) -> (StatusCode, axum::http::HeaderMap, AppState, String) {
        let router = rest_router(&state, &RestMountConfig::default()).unwrap();
        let mut request = Request::builder()
            .method("POST")
            .uri("/rest/v1/users")
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();
        request.extensions_mut().insert(ServicePrincipal(principal()));
        let response = router.oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, headers, state, String::from_utf8_lossy(&bytes).into_owned())
    }

    #[tokio::test]
    async fn a_writes_hook_reads_in_the_requests_metered_scope() {
        let witness = Arc::new(Witness::default());

        let (status, ..) = post_write(&witness, 1_000).await;

        assert_eq!(witness.scopes(), [RequestReadScope::Metered], "{status}");
    }

    /// The write's own charge leaves no room for the hook's read: the read is refused,
    /// and so is the write, with a 429 and the window's wait.
    #[tokio::test]
    async fn a_hook_read_the_window_refuses_answers_429_with_its_wait() {
        let measured = Arc::new(Witness::default());
        let (_, _, state) = post_write(&measured, 1_000).await;
        #[allow(clippy::cast_possible_truncation)] // Reason: a test window of a few units
        let write = spent(&state, 1_000) as usize;

        let witness = Witness::reading();
        let (status, headers, _) = post_write(&witness, write).await;

        assert_eq!(witness.scopes(), [RequestReadScope::Metered]);
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert!(headers.contains_key("retry-after"), "{headers:?}");
    }

    /// A per-request budget one unit short of the write and the hook's read together
    /// refuses the read, and so the write, with a 400.
    #[tokio::test]
    async fn a_hook_read_past_the_per_request_budget_answers_400() {
        let measured = Arc::new(Witness::default());
        let (_, _, state) = post_write(&measured, 1_000).await;
        let write = spent(&state, 1_000);

        let witness = Witness::reading();
        #[allow(clippy::cast_possible_truncation)] // Reason: a test budget of a few units
        let budget = (write + cost(READ) - 1) as usize;
        let (status, _, _, body) =
            post_write_on(budgeted_state(&executor(rest_schema(), &witness), budget)).await;

        assert_eq!(witness.scopes(), [RequestReadScope::Metered]);
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("per-request cost budget"), "{body}");
        assert!(!body.contains("witnessed"), "refused before the hook decided: {body}");
    }
}

// ── MCP ─────────────────────────────────────────────────────────────────────

#[cfg(feature = "mcp")]
mod mcp {
    use super::*;
    use crate::{
        mcp::handler::{FraiseQLMcpService, McpTokenValidator},
        testing::idp::TestIdp,
    };

    /// Call the `createUser` tool as `acme`'s principal, on `state`: the call's text.
    async fn call(state: AppState) -> String {
        let idp = TestIdp::start().await;
        let service = FraiseQLMcpService::new(state, fraiseql_core::schema::McpConfig::default())
            .with_token_validator(Some(McpTokenValidator::Oidc(idp.validator(true))));
        let token = idp.mint(&idp.claims("u-acme").set("tenant_id", TENANT).set("jti", "j-1"));
        let result = service
            .call_tool_authenticated(
                "createUser",
                None,
                Some(token),
                "req-1".to_string(),
                &http::HeaderMap::new(),
            )
            .await;
        result
            .content
            .iter()
            .filter_map(|c| c.as_text().map(|t| t.text.clone()))
            .collect()
    }

    #[tokio::test]
    async fn a_writes_hook_reads_in_the_calls_metered_scope() {
        let witness = Arc::new(Witness::default());

        let text = call(state(&executor(schema(), &witness), 1_000)).await;

        assert_eq!(witness.scopes(), [RequestReadScope::Metered], "{text}");
    }

    /// The per-request budget bounds the call's document and its hook's read together.
    #[tokio::test]
    async fn the_per_request_budget_bounds_the_call_and_the_hooks_read_together() {
        let witness = Witness::reading();

        let text = call(per_request_state(&executor(schema(), &witness))).await;

        assert!(text.contains("per-request cost budget"), "{text}");
        assert!(!text.contains("witnessed"), "refused before the hook decided: {text}");
    }
}

// ── gRPC ────────────────────────────────────────────────────────────────────

#[cfg(all(feature = "grpc", feature = "auth"))]
mod grpc {
    use fraiseql_core::security::{OidcConfig, OidcValidator};
    use fraiseql_test_support::issuer::TestIssuer;
    use http_body_util::BodyExt as _;
    use prost::Message as _;
    use prost_reflect::prost_types::{
        DescriptorProto, FieldDescriptorProto, FileDescriptorProto, FileDescriptorSet,
        MethodDescriptorProto, ServiceDescriptorProto, field_descriptor_proto,
    };
    use tower::ServiceExt as _;

    use super::*;

    const PACKAGE: &str = "fraiseql.v1";
    const SERVICE: &str = "fraiseql.v1.FraiseqlService";

    /// `CreateUser`, writing through `createUser`.
    fn descriptor_set() -> FileDescriptorSet {
        use field_descriptor_proto::Type;
        let field = |name: &str, number: i32, ty: Type| FieldDescriptorProto {
            name: Some(name.into()),
            number: Some(number),
            r#type: Some(ty.into()),
            label: Some(field_descriptor_proto::Label::Optional.into()),
            ..Default::default()
        };
        let message = |name: &str, field: Vec<FieldDescriptorProto>| DescriptorProto {
            name: Some(name.into()),
            field,
            ..Default::default()
        };
        FileDescriptorSet {
            file: vec![FileDescriptorProto {
                name: Some("service.proto".into()),
                package: Some(PACKAGE.into()),
                syntax: Some("proto3".into()),
                message_type: vec![
                    message("User", vec![field("id", 1, Type::Int64)]),
                    message("CreateUserRequest", vec![]),
                    message(
                        "MutationResponse",
                        vec![
                            field("success", 1, Type::Bool),
                            field("id", 2, Type::String),
                            field("error", 3, Type::String),
                        ],
                    ),
                ],
                service: vec![ServiceDescriptorProto {
                    name: Some("FraiseqlService".into()),
                    method: vec![MethodDescriptorProto {
                        name: Some("CreateUser".into()),
                        input_type: Some(format!(".{PACKAGE}.CreateUserRequest")),
                        output_type: Some(format!(".{PACKAGE}.MutationResponse")),
                        server_streaming: Some(false),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }
    }

    /// Call `CreateUser` as `acme`, against a window of `window`: the call's
    /// `grpc-status`, whether it named a wait, and the registry it was charged to. The
    /// registry is the service's own, never installed in a server's state: one that is
    /// refuses the service.
    async fn create(
        witness: &Arc<Witness>,
        window: usize,
    ) -> (String, bool, Arc<TenantExecutorRegistry>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("descriptor.binpb");
        std::fs::write(&path, descriptor_set().encode_to_vec()).unwrap();
        let mut schema = schema();
        schema.grpc_config = Some(fraiseql_core::schema::GrpcConfig {
            enabled: true,
            descriptor_path: path.to_str().unwrap().to_string(),
            ..fraiseql_core::schema::GrpcConfig::default()
        });
        let executor = executor(schema.clone(), witness);
        let registry = registry(&AppState::new(Arc::clone(&executor)), &executor, window);
        let issuer = TestIssuer::start().await;
        let validator = OidcValidator::new(OidcConfig {
            issuer: Some(issuer.issuer().to_string()),
            audience: Some(issuer.audience().to_string()),
            required: true,
            allowed_algorithms: vec!["ES256".to_string()],
            ..OidcConfig::default()
        })
        .await
        .unwrap();
        let svc = crate::routes::grpc::GrpcServiceBuilder::new(
            executor,
            crate::identity::RequestIdentity::default(),
            Arc::new(crate::config::ErrorSanitizer::disabled()),
            crate::routes::grpc::GrpcTenancy::Single,
        )
        .oidc_validator(Arc::new(validator))
        .cost_budgets(Arc::clone(&registry))
        .build()
        .unwrap()
        .unwrap()
        .service;
        let token = issuer.mint(&issuer.claims().set("sub", "u-acme").set("tenant_id", TENANT));
        let request = http::Request::builder()
            .method("POST")
            .uri(format!("/{SERVICE}/CreateUser"))
            .header("content-type", "application/grpc")
            .header("te", "trailers")
            .header("authorization", format!("Bearer {token}"))
            .body(tonic::body::Body::new(axum::body::Body::from(vec![0, 0, 0, 0, 0])))
            .unwrap();
        let response = svc.oneshot(request).await.unwrap();
        let headers = response.headers().clone();
        let trailers = response.into_body().collect().await.unwrap().trailers().cloned();
        let trailers = trailers.unwrap_or_default();
        let get = |name: &str| headers.get(name).or_else(|| trailers.get(name)).cloned();
        let status =
            get("grpc-status").map_or_else(String::new, |v| v.to_str().unwrap().to_string());
        (status, get("retry-after-ms").is_some(), registry)
    }

    #[tokio::test]
    async fn a_writes_hook_reads_in_the_calls_metered_scope() {
        let witness = Arc::new(Witness::default());

        let (status, ..) = create(&witness, 1_000).await;

        assert_eq!(witness.scopes(), [RequestReadScope::Metered], "{status}");
    }

    /// The call's own charge leaves no room for the hook's read: the call is refused
    /// `RESOURCE_EXHAUSTED`, naming the window's wait.
    #[tokio::test]
    async fn a_hook_read_the_window_refuses_is_resource_exhausted_with_its_wait() {
        let measured = Arc::new(Witness::default());
        let (_, _, registry) = create(&measured, 1_000).await;
        #[allow(clippy::cast_possible_truncation)] // Reason: a test window of a few units
        let write = spent_in(&registry, 1_000) as usize;

        let witness = Witness::reading();
        let (status, waits, _) = create(&witness, write).await;

        assert_eq!(witness.scopes(), [RequestReadScope::Metered]);
        assert_eq!(status, "8", "RESOURCE_EXHAUSTED");
        assert!(waits, "the refusal names the window's wait");
    }
}

// ── Async operations ────────────────────────────────────────────────────────

mod async_operations {
    use super::*;
    use crate::{
        async_operations::{
            AsyncOperationsRuntime,
            store::{AsyncOperation, AsyncOperationStore, ClaimedOperation},
            worker::execute_claimed,
        },
        server_config::AsyncOperationsConfig,
    };

    /// The worker executes a claimed operation of `acme`'s: the write its submission
    /// admitted, as the caller it stored.
    #[tokio::test]
    async fn a_claimed_writes_hook_reads_in_a_metered_scope() {
        let witness = Arc::new(Witness::default());
        let state = state(&executor(schema(), &witness), 1_000);
        let runtime = AsyncOperationsRuntime {
            store:  Arc::new(AsyncOperationStore::new(
                sqlx::postgres::PgPoolOptions::new()
                    .acquire_timeout(std::time::Duration::from_secs(1))
                    .connect_lazy("postgres://unused@127.0.0.1:1/unused")
                    .unwrap(),
            )),
            config: Arc::new(AsyncOperationsConfig::default()),
        };
        // Stored as a request's bearer principal is, which the worker admits again.
        let mut bearer = principal();
        bearer.attributes.insert(
            SecurityContext::PROVENANCE_ATTRIBUTE.to_string(),
            json!(fraiseql_core::security::Provenance::BearerToken.as_str()),
        );
        let claimed = ClaimedOperation {
            op:          AsyncOperation {
                op_id:                  uuid::Uuid::new_v4(),
                tenant_key:             Some(TENANT.to_string()),
                submitter:              "u-acme".to_string(),
                operation:              "createUser".to_string(),
                document:               WRITE.to_string(),
                variables:              None,
                security_context:       crate::stored_caller::stored_caller(&bearer, None).unwrap(),
                locale:                 None,
                session_headers:        fraiseql_core::runtime::SessionHeaders::default(),
                state:                  "running".to_string(),
                cancellation_requested: false,
                attempts:               1,
                result:                 None,
                error:                  None,
                created_at:             fraiseql_time::Timestamp::now(),
                started_at:             None,
                finished_at:            None,
            },
            claim_token: uuid::Uuid::new_v4(),
        };

        Box::pin(execute_claimed(&runtime, &state, claimed)).await;

        assert_eq!(witness.scopes(), [RequestReadScope::Metered]);
    }
}
