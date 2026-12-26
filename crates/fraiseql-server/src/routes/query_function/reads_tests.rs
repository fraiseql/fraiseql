//! A function-backed query's reads are charged to the request that runs it, on every
//! server surface that can run one.
//!
//! Each surface is driven in process, with one query by a principal of tenant `acme`, to an
//! executor whose function resolver is a witness: it records the request-read scope the
//! engine sees, and may read through the bridge the engine hands it. On every surface the
//! scope is explicit and the read moves the tenant's window by exactly its estimate
//! ([`DRIVEN`] is pinned against the admission matrix's `FunctionQueryReadCost` column, so a
//! new surface without a driving test fails there); on `/graphql`, a read the tenant's
//! budgets refuse reaches the caller as that refusal.
//!
//! **Execution engine:** in-memory (no database required)
//! **Parallelism:** safe

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code

use std::sync::{Arc, Mutex};

use fraiseql_core::{
    error::Result as CoreResult,
    runtime::{Executor, QueryFunctionRequest, QueryFunctionResolver, RuntimeConfig},
    schema::CompiledSchema,
    security::RequestReadScope,
};
use fraiseql_test_utils::failing_adapter::FailingAdapter;
use serde_json::json;

use crate::routes::{
    before_mutation::hook_reads_tests::{TENANT, budgeted_state, principal, spent, state},
    graphql::AppState,
};

/// The surfaces driven here, by their admission-matrix name: every surface whose
/// `FunctionQueryReadCost` cell is applied.
pub const DRIVEN: [&str; 5] = [
    "GraphQl",
    "AsyncOperations",
    "Mcp",
    "Flight",
    "FunctionsBridge",
];

/// The read a reading witness makes through the bridge.
const READ: &str = "{ users { id } }";

/// The function-backed query, as a document.
const QUERY: &str = "{ preview { id } }";

/// The window every surface runs against unless a test narrows it.
const WINDOW: usize = 1_000;

/// A resolver that records the request-read scope it is invoked in, reads [`READ`]
/// through the bridge when `reads`, and answers one row: failing with the read's error
/// when there was one.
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

impl QueryFunctionResolver for Witness {
    fn resolve<'a>(
        &'a self,
        request: QueryFunctionRequest<'a>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = CoreResult<serde_json::Value>> + Send + 'a>,
    > {
        self.scopes.lock().unwrap().push(fraiseql_core::security::request_read_scope());
        let reader = Arc::clone(&request.reader);
        let reads = self.reads;
        Box::pin(async move {
            if reads {
                reader.query(READ, None).await?;
            }
            Ok(json!([{ "id": 1 }]))
        })
    }
}

/// A schema with a readable `users` and a function-backed `preview`.
fn schema() -> CompiledSchema {
    let mut schema: CompiledSchema = serde_json::from_value(json!({
        "types": [{
            "name": "User",
            "sql_source": "v_user",
            "fields": [ { "name": "id", "field_type": "Int" } ]
        }],
        "queries": [
            {
                "name": "users",
                "return_type": "User",
                "sql_source": "v_user",
                "returns_list": true
            },
            {
                "name": "preview",
                "return_type": "User",
                "function": "preview_users",
                "returns_list": true
            }
        ]
    }))
    .unwrap();
    schema.build_indexes();
    schema
}

/// The executor every surface queries through: `schema` over an adapter that answers
/// `users`, its function-backed field resolved by `witness`.
fn executor(schema: CompiledSchema, witness: &Arc<Witness>) -> Arc<Executor> {
    let adapter = FailingAdapter::new().with_response(
        "v_user",
        vec![fraiseql_core::db::types::JsonbValue::new(
            json!({ "id": 1 }),
        )],
    );
    let resolver: Arc<dyn QueryFunctionResolver> = Arc::clone(witness) as _;
    Arc::new(Executor::with_config(
        schema,
        Arc::new(adapter),
        RuntimeConfig::default().with_query_function_resolver(resolver),
    ))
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

/// What `drive` takes from `acme`'s window with a reading witness, less what it takes
/// with one that reads nothing: the read's charge. Each witness must have run in a
/// metered scope.
async fn the_reads_charge<F, Fut>(drive: F) -> u64
where
    F: Fn(AppState) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut taken = Vec::new();
    for witness in [Arc::new(Witness::default()), Witness::reading()] {
        let state = state(&executor(schema(), &witness), WINDOW);
        drive(state.clone()).await;
        assert_eq!(witness.scopes(), [RequestReadScope::Metered]);
        taken.push(spent(&state, WINDOW as u64));
    }
    taken[1] - taken[0]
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

    async fn post_query(
        state: AppState,
        query: &str,
        accept: &str,
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        let router = Router::new().route("/graphql", post(graphql_handler)).with_state(state);
        let mut request = Request::builder()
            .method("POST")
            .uri("/graphql")
            .header("content-type", "application/json")
            .header("accept", accept)
            .body(Body::from(serde_json::to_vec(&json!({ "query": query })).unwrap()))
            .unwrap();
        request.extensions_mut().insert(ServicePrincipal(principal()));
        let response = router.oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, headers, String::from_utf8_lossy(&bytes).into_owned())
    }

    /// The window takes exactly the document admission charged and the function's read.
    #[tokio::test]
    async fn the_window_takes_the_document_and_the_functions_read_once_each() {
        let witness = Witness::reading();
        let state = state(&executor(schema(), &witness), WINDOW);

        let (status, _, body) = post_query(state.clone(), QUERY, "application/json").await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(witness.scopes(), [RequestReadScope::Metered], "{body}");
        assert!(cost(READ) > 0 && cost(QUERY) > 0);
        assert_eq!(spent(&state, WINDOW as u64), cost(QUERY) + cost(READ), "{body}");
    }

    /// A function's read the spent window refuses answers 429 with its wait.
    #[tokio::test]
    async fn a_functions_read_the_window_refuses_answers_429_with_its_wait() {
        let witness = Witness::reading();
        #[allow(clippy::cast_possible_truncation)] // Reason: a test window of a few units
        let window = cost(QUERY) as usize;
        let state = state(&executor(schema(), &witness), window);

        let (status, headers, body) = post_query(state, QUERY, "application/json").await;

        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
        assert!(headers.contains_key("retry-after"), "{headers:?}");
    }

    /// The per-request budget bounds the document and its function's reads together: a
    /// read that takes the request past it refuses the operation as its cost refusal.
    #[tokio::test]
    async fn the_per_request_budget_bounds_the_document_and_the_functions_read_together() {
        let witness = Witness::reading();
        #[allow(clippy::cast_possible_truncation)] // Reason: a test budget of a few units
        let budget = (cost(QUERY) + cost(READ) - 1) as usize;

        let (status, _, body) = post_query(
            budgeted_state(&executor(schema(), &witness), budget),
            QUERY,
            "application/json",
        )
        .await;

        // A ceiling is the operation's permanent cost refusal, answered as `/graphql`
        // answers one at admission.
        assert_eq!(status, crate::error::ErrorCode::OperationCostExceeded.status_code(), "{body}");
        assert!(body.contains("OPERATION_COST_EXCEEDED"), "{body}");
        assert!(body.contains("per-request cost budget"), "{body}");
        assert!(!body.contains("\"data\""), "refused, not answered: {body}");
    }

    /// A root `@stream`'s batches run in the request's metered scope: a function-backed
    /// field the compiler would refuse to page, served by a schema that declares it
    /// pageable, has its read charged in each batch.
    #[tokio::test]
    async fn a_streamed_batchs_function_read_moves_the_window() {
        let mut pageable = schema();
        let preview = pageable.queries.iter_mut().find(|q| q.name == "preview").unwrap();
        preview.auto_params.has_limit = true;
        preview.auto_params.has_offset = true;
        pageable.build_indexes();
        let witness = Witness::reading();
        let mut state = state(&executor(pageable, &witness), WINDOW);
        state.graphql_incremental_enabled = true;
        let streamed = "{ preview @stream(initialCount: 5) { id } }";

        let (status, _, body) = post_query(state.clone(), streamed, "text/event-stream").await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(witness.scopes(), [RequestReadScope::Metered], "{body}");
        assert_eq!(spent(&state, WINDOW as u64), cost(streamed) + cost(READ), "{body}");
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

    /// Call the `preview` tool as `acme`'s principal, on `state`.
    async fn call(state: AppState) {
        let idp = TestIdp::start().await;
        let service = FraiseQLMcpService::new(state, fraiseql_core::schema::McpConfig::default())
            .with_token_validator(Some(McpTokenValidator::Oidc(idp.validator(true))));
        let token = idp.mint(&idp.claims("u-acme").set("tenant_id", TENANT).set("jti", "j-1"));
        let _ = service
            .call_tool_authenticated(
                "preview",
                None,
                Some(token),
                "req-1".to_string(),
                &http::HeaderMap::new(),
            )
            .await;
    }

    #[tokio::test]
    async fn a_functions_read_moves_the_calls_window() {
        assert_eq!(the_reads_charge(call).await, cost(READ));
    }
}

// ── Arrow Flight ────────────────────────────────────────────────────────────

#[cfg(feature = "arrow")]
mod flight {
    use fraiseql_arrow::QueryExecutor as _;

    use super::*;
    use crate::arrow::policy_seam::PolicyGatedExecutor;

    #[tokio::test]
    async fn a_functions_read_moves_the_tickets_window() {
        let charge = the_reads_charge(|state| async move {
            let _ = PolicyGatedExecutor::new(state)
                .execute_with_security(
                    QUERY,
                    None,
                    &fraiseql_core::security::AdmittedCaller::for_test(principal().clone()),
                    &fraiseql_arrow::CallerAddress("192.0.2.1".to_string()),
                )
                .await;
        })
        .await;
        assert_eq!(charge, cost(READ));
    }
}

// ── The functions bridge ────────────────────────────────────────────────────

#[cfg(feature = "functions-runtime")]
mod functions_bridge {
    use fraiseql_core::error::FraiseQLError;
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
            "function-reads",
            "function-reads-req",
        )
    }

    fn bridge(state: &AppState) -> RunAsQueryExecutor {
        RunAsQueryExecutor::new(
            ExecutorSource::tenants(Arc::clone(state.tenant_registry().unwrap())),
            declared(),
        )
    }

    #[tokio::test]
    async fn a_functions_read_moves_the_queries_window() {
        let charge = the_reads_charge(|state| async move {
            let _ = bridge(&state).execute_query(QUERY, None).await;
        })
        .await;
        assert_eq!(charge, cost(READ));
    }

    /// The per-request budget bounds the query and its function's read together.
    #[tokio::test]
    async fn the_per_request_budget_bounds_the_query_and_the_functions_read_together() {
        let witness = Witness::reading();
        #[allow(clippy::cast_possible_truncation)] // Reason: a test budget of a few units
        let budget = (cost(QUERY) + cost(READ) - 1) as usize;
        let state = budgeted_state(&executor(schema(), &witness), budget);

        let error = bridge(&state).execute_query(QUERY, None).await.unwrap_err();

        assert!(
            matches!(
                error,
                FraiseQLError::CostExceeded {
                    retry_after_secs: None,
                    ..
                }
            ),
            "{error:?}"
        );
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

    /// The worker executes a claimed query of `acme`'s, as the caller it stored.
    async fn run_claimed(state: AppState) {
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
            fraiseql_core::security::SecurityContext::PROVENANCE_ATTRIBUTE.to_string(),
            json!(fraiseql_core::security::Provenance::BearerToken.as_str()),
        );
        let claimed = ClaimedOperation {
            op:          AsyncOperation {
                op_id:                  uuid::Uuid::new_v4(),
                tenant_key:             Some(TENANT.to_string()),
                submitter:              "u-acme".to_string(),
                operation:              "preview".to_string(),
                document:               QUERY.to_string(),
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
    }

    #[tokio::test]
    async fn a_claimed_querys_function_read_moves_the_window() {
        assert_eq!(the_reads_charge(run_claimed).await, cost(READ));
    }
}
