//! #1550: with the tenancy runtime on, a REST request runs on the caller's tenant executor.
//!
//! REST used to build every handler from the default executor, snapshotted when the router
//! was built, so a tenant's REST request was answered from the default `search_path` and its
//! write landed there. GraphQL dispatched the same request to the tenant. The fixture makes
//! the defect silent rather than loud: `public` carries a decoy of every relation and
//! function the tenant has, so the wrong executor answers with no error at all.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** creates and drops `tenant_p1550rest` and `public` decoys named
//! `*_p1550_*` (and `enrichment_consumer` its own `tenant_p2521` and `*_p2521_*`) → run
//! `--test-threads=1`.
#![cfg(feature = "rest")]
#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr)] // Reason: test code

use std::{collections::HashMap, sync::Arc};

use axum::{
    body::Body,
    extract::{Path, State},
    http::{Request, StatusCode},
};
use fraiseql_cli::schema::{ConvertOptions, SchemaConverter, intermediate::IntermediateSchema};
use fraiseql_core::{
    db::postgres::{PostgresAdapter, PostgresTlsConfig, ReadReplicaPolicy},
    prelude::DatabaseAdapter as _,
    runtime::Executor,
    schema::CompiledSchema,
};
use fraiseql_server::{
    extractors::OptionalSecurityContext,
    routes::{
        api::tenant_admin::{TenantRegistrationRequest, upsert_tenant_handler},
        graphql::AppState,
        rest::{RestMountConfig, rest_router},
    },
    tenancy::{TenantPoolConfig, make_executor_factory, registry::TenantExecutorRegistry},
};
use fraiseql_test_support::try_database_url;
use serde_json::{Value, json};
use tower::ServiceExt as _;

#[path = "tenant_rest_dispatch_e2e_pg/enrichment_consumer.rs"]
mod enrichment_consumer;

/// The audit records written in this process, kept: installed by [`setup_with`] before any
/// request, so it is the process's logger.
#[cfg(feature = "auth")]
mod ledger {
    use std::sync::{Arc, LazyLock, Mutex};

    use fraiseql_auth::audit::logger::{
        AuditEntry, AuditLogger, get_audit_logger, init_audit_logger,
    };

    pub struct Ledger(Mutex<Vec<AuditEntry>>);

    impl AuditLogger for Ledger {
        fn log_entry(&self, entry: AuditEntry) {
            self.0.lock().unwrap().push(entry);
        }
    }

    static LEDGER: LazyLock<Arc<Ledger>> = LazyLock::new(|| {
        let ledger = Arc::new(Ledger(Mutex::new(Vec::new())));
        init_audit_logger(ledger.clone());
        ledger
    });

    /// Install the ledger, and check it is the logger records are written to: a cell that
    /// asserts no record would otherwise pass on a logger that keeps none.
    pub fn install() {
        let ledger = Arc::clone(&LEDGER);
        let logger = get_audit_logger();
        assert!(
            std::ptr::addr_eq(Arc::as_ptr(&logger), Arc::as_ptr(&ledger)),
            "the ledger is the process's audit logger"
        );
    }

    /// The records naming `subject` written since the last call for it, taken.
    #[cfg(feature = "functions-runtime")]
    pub fn take_for(subject: &str) -> Vec<AuditEntry> {
        install();
        let mut entries = LEDGER.0.lock().unwrap();
        let (taken, kept) =
            entries.drain(..).partition(|entry| entry.subject.as_deref() == Some(subject));
        *entries = kept;
        taken
    }
}

const TENANT: &str = "p1550rest";
const TENANT_ROW: &str = "TENANT-ROW";
const PUBLIC_DECOY: &str = "PUBLIC-DECOY";

/// The schema both the default executor and the tenant serve: one REST resource over
/// `v_p1550_probe`, written through `fn_p1550_create`.
fn schema() -> CompiledSchema {
    let intermediate: IntermediateSchema = serde_json::from_value(json!({
        "types": [{
            "name": "Probe", "sql_source": "v_p1550_probe", "is_input": false,
            "fields": [{ "name": "id", "type": "ID", "nullable": false },
                       { "name": "label", "type": "String", "nullable": false }]
        }],
        "queries": [{
            "name": "probes", "return_type": "Probe", "returns_list": true, "nullable": false,
            "sql_source": "v_p1550_probe", "arguments": [], "rest_stream": true
        }],
        "mutations": [{
            "name": "createProbe", "return_type": "Probe", "operation": "insert",
            "sql_source": "fn_p1550_create",
            "arguments": [{ "name": "label", "type": "String", "nullable": false }]
        }, {
            "name": "updateProbe", "return_type": "Probe", "operation": "update",
            "sql_source": "fn_p1550_update",
            "arguments": [{ "name": "id", "type": "ID", "nullable": false },
                          { "name": "label", "type": "String", "nullable": true }]
        }, {
            "name": "deleteProbe", "return_type": "Probe", "operation": "delete",
            "sql_source": "fn_p1550_delete",
            "arguments": [{ "name": "id", "type": "ID", "nullable": false }]
        }],
        "security": { "tenancy": { "mode": "schema", "tenant_claim": "tenant_id" } }
    }))
    .unwrap();
    let mut schema = SchemaConverter::convert_artifact(intermediate, &ConvertOptions::default())
        .unwrap()
        .schema;
    // A read is cacheable, so who may cache it (`private` or `public`) is decided.
    schema.rest_config = Some(fraiseql_core::schema::RestConfig {
        enabled: true,
        default_cache_ttl: 60,
        ..fraiseql_core::schema::RestConfig::default()
    });
    schema.build_indexes();
    schema
}

/// The 13 columns of `mutation_response`, the row every write function returns.
const RESPONSE_ROW: &str = "succeeded boolean, state_changed boolean, error_class text, \
     status_detail text, http_status smallint, message text, entity_id uuid, entity_type \
     text, entity jsonb, updated_fields text[], cascade jsonb, error_detail jsonb, metadata \
     jsonb";

/// The relations and functions of one schema, each row naming the schema it lives in.
fn objects(schema: &str, marker: &str) -> Vec<String> {
    vec![
        format!("CREATE TABLE {schema}.tb_p1550_probe (id uuid PRIMARY KEY, label text)"),
        format!("INSERT INTO {schema}.tb_p1550_probe VALUES (gen_random_uuid(), '{marker}')"),
        format!(
            "CREATE VIEW {schema}.v_p1550_probe AS SELECT id, jsonb_build_object('id', id, \
             'label', label) AS data FROM {schema}.tb_p1550_probe"
        ),
        format!(
            "CREATE FUNCTION {schema}.fn_p1550_create(p_label text) RETURNS TABLE(succeeded \
             boolean, state_changed boolean, error_class text, status_detail text, http_status \
             smallint, message text, entity_id uuid, entity_type text, entity jsonb, \
             updated_fields text[], cascade jsonb, error_detail jsonb, metadata jsonb) \
             LANGUAGE plpgsql AS $$ DECLARE v uuid := gen_random_uuid(); BEGIN INSERT INTO \
             {schema}.tb_p1550_probe VALUES (v, p_label); RETURN QUERY SELECT * FROM \
             fraiseql.mutation_ok(jsonb_build_object('id', v, 'label', p_label), v, 'Probe'); \
             END $$"
        ),
        format!(
            "CREATE FUNCTION {schema}.fn_p1550_update(p_id text, p_label text) RETURNS \
             TABLE({RESPONSE_ROW}) LANGUAGE plpgsql AS $$ BEGIN UPDATE {schema}.tb_p1550_probe \
             SET label = p_label WHERE id = p_id::uuid; RETURN QUERY SELECT * FROM \
             fraiseql.mutation_ok(jsonb_build_object('id', p_id, 'label', p_label), \
             p_id::uuid, 'Probe'); END $$"
        ),
        format!(
            "CREATE FUNCTION {schema}.fn_p1550_delete(p_id text) RETURNS TABLE({RESPONSE_ROW}) \
             LANGUAGE plpgsql AS $$ BEGIN DELETE FROM {schema}.tb_p1550_probe WHERE id = \
             p_id::uuid; RETURN QUERY SELECT * FROM fraiseql.mutation_ok(jsonb_build_object('id', \
             p_id), p_id::uuid, 'Probe'); END $$"
        ),
    ]
}

async fn exec(adapter: &PostgresAdapter, sql: &str) {
    let _: Vec<HashMap<String, Value>> = adapter
        .execute_raw_query(sql)
        .await
        .unwrap_or_else(|e| panic!("fixture SQL `{sql}`: {e}"));
}

async fn tenant_row_id(adapter: &PostgresAdapter) -> String {
    let rows: Vec<HashMap<String, Value>> = adapter
        .execute_raw_query(&format!(
            "SELECT id::text AS id FROM tenant_{TENANT}.tb_p1550_probe WHERE label = '{TENANT_ROW}'"
        ))
        .await
        .unwrap();
    rows[0]["id"].as_str().unwrap().to_string()
}

async fn labels_in(adapter: &PostgresAdapter, schema: &str) -> Vec<String> {
    let rows: Vec<HashMap<String, Value>> = adapter
        .execute_raw_query(&format!("SELECT label FROM {schema}.tb_p1550_probe ORDER BY label"))
        .await
        .unwrap();
    rows.iter().map(|r| r["label"].as_str().unwrap().to_string()).collect()
}

fn registration(url: &str) -> TenantRegistrationRequest {
    TenantRegistrationRequest {
        cost_budget_per_actor: HashMap::new(),
        max_subscription_connections: None,
        schema: serde_json::to_value(schema()).unwrap(),
        connection_ref: None,
        connection: Some(TenantPoolConfig {
            connection_string:    url.to_string(),
            max_connections:      2,
            connect_timeout_secs: 10,
            idle_timeout_secs:    300,
            search_path:          None,
            tls:                  PostgresTlsConfig::default(),
            read_replica_urls:    Vec::new(),
            read_replica_policy:  ReadReplicaPolicy::default(),
            vector_scan:          fraiseql_core::db::postgres::VectorScanConfig::default(),
            transaction_retry:    fraiseql_core::db::postgres::TransactionRetry::off(),
        }),
        max_requests_per_sec: None,
        max_concurrent: None,
        max_storage_bytes: None,
        cost_budget: None,
        cost_budget_per_minute: None,
    }
}

/// An `AppState` wired as the binary wires it for multi-tenant mode, the default executor
/// serving the same schema over `public`, and the tenant registered over `tenant_<key>`.
async fn setup() -> Option<(PostgresAdapter, AppState)> {
    setup_with(|_| {}).await
}

/// [`setup`], the tenant registered with what `adjust` sets on its registration.
async fn setup_with(
    adjust: impl FnOnce(&mut TenantRegistrationRequest),
) -> Option<(PostgresAdapter, AppState)> {
    let url = try_database_url()?;
    #[cfg(feature = "auth")]
    ledger::install();
    let admin = PostgresAdapter::new(&url).await.expect("connect to the test database");
    let (client, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await.unwrap();
    tokio::spawn(connection);
    client
        .batch_execute(include_str!("../../fraiseql-cli/sql/helpers/mutation_response.sql"))
        .await
        .unwrap();
    // Every mutation writes its change-log row there.
    client
        .batch_execute(&fraiseql_test_support::changelog::entity_change_log_provision_sql())
        .await
        .unwrap();
    exec(&admin, &format!("DROP SCHEMA IF EXISTS tenant_{TENANT} CASCADE")).await;
    exec(&admin, "DROP VIEW IF EXISTS public.v_p1550_probe").await;
    exec(&admin, "DROP TABLE IF EXISTS public.tb_p1550_probe").await;
    exec(&admin, "DROP FUNCTION IF EXISTS public.fn_p1550_create(text)").await;
    exec(&admin, "DROP FUNCTION IF EXISTS public.fn_p1550_update(text, text)").await;
    exec(&admin, "DROP FUNCTION IF EXISTS public.fn_p1550_delete(text)").await;
    for stmt in objects("public", PUBLIC_DECOY) {
        exec(&admin, &stmt).await;
    }

    let default_executor = Arc::new(Executor::new(schema(), Arc::new(admin.clone())));
    let registry = Arc::new(TenantExecutorRegistry::new(Arc::new(arc_swap::ArcSwap::from(
        Arc::clone(&default_executor),
    ))));
    let state = AppState::new(default_executor)
        // The tenancy runtime as it was before an unmapped host was refused: the requests here
        // name no host, and what this suite reads is the tenant dispatch, not the host rule
        // (unmapped_host_e2e_pg).
        .with_domain_registry(Arc::new(
            fraiseql_server::tenancy::key::DomainRegistry::with_default_hosts(
                fraiseql_server::server_config::UnmappedHost::Default,
                std::collections::HashSet::new(),
            ),
        ))
        .with_tenant_registry(registry)
        .with_tenant_executor_factory(make_executor_factory::<PostgresAdapter>(
            PostgresTlsConfig::default(),
            ReadReplicaPolicy::default(),
            fraiseql_core::db::postgres::VectorScanConfig::default(),
            fraiseql_core::db::postgres::TransactionRetry::off(),
        ));

    let _ = upsert_tenant_handler(
        State(state.clone()),
        Path(TENANT.to_string()),
        OptionalSecurityContext(None),
        axum::Json({
            let mut registration = registration(&url);
            adjust(&mut registration);
            registration
        }),
    )
    .await
    .expect("tenant registration");
    for stmt in objects(&format!("tenant_{TENANT}"), TENANT_ROW) {
        exec(&admin, &stmt).await;
    }
    Some((admin, state))
}

fn router(state: &AppState) -> axum::Router {
    rest_router(
        state,
        &RestMountConfig {
            compression_enabled: false,
            auth_layer_attached: false,
            export:              Arc::default(),
        },
    )
    .expect("the REST router mounts")
}

async fn send(router: axum::Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// A tenant's REST read is answered from its own schema, not the default one.
#[tokio::test]
async fn a_tenants_rest_read_runs_on_its_own_executor() {
    let Some((_admin, state)) = setup().await else {
        eprintln!("skipping #1550: DATABASE_URL not set");
        return;
    };
    let request = Request::get("/rest/v1/probes")
        .header("x-tenant-id", TENANT)
        .body(Body::empty())
        .unwrap();
    let (status, body) = send(router(&state), request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let text = body.to_string();
    assert!(text.contains(TENANT_ROW), "the tenant's row: {body}");
    assert!(!text.contains(PUBLIC_DECOY), "never the default schema's: {body}");
}

/// The window refusal `requests` meet against a window of 1: three are sent, and the last
/// is refused as a spent window is, with 429 and a `Retry-After`, never as the 400 of a
/// request over the per-request budget or a 500.
async fn assert_window_refuses(requests: impl Fn() -> Request<Body>) {
    let Some((_admin, state)) = setup_with(|r| r.cost_budget_per_minute = Some(1)).await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };
    let mut last = None;
    for _ in 0..3 {
        let response = router(&state).oneshot(requests()).await.unwrap();
        let retry_after = response.headers().get("retry-after").cloned();
        last = Some((response.status(), retry_after));
    }
    let (status, retry_after) = last.unwrap();
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "the third against a window of 1");
    assert!(retry_after.is_some(), "a spent window names when to retry");
}

/// A tenant's per-minute cost window is charged by its REST reads, as by its GraphQL
/// requests: with a window of 1, a read after it is spent is refused with 429 and a
/// `Retry-After` until it rolls over.
#[tokio::test]
async fn a_tenants_rest_reads_are_charged_to_its_cost_window() {
    assert_window_refuses(|| {
        Request::get("/rest/v1/probes")
            .header("x-tenant-id", TENANT)
            .body(Body::empty())
            .unwrap()
    })
    .await;
}

/// A tenant's per-minute cost window is charged by its REST writes, refused as a read is.
#[tokio::test]
async fn a_tenants_rest_writes_are_charged_to_its_cost_window() {
    assert_window_refuses(|| {
        Request::post("/rest/v1/probes")
            .header("x-tenant-id", TENANT)
            .header("content-type", "application/json")
            .body(Body::from(json!({ "label": "W" }).to_string()))
            .unwrap()
    })
    .await;
}

/// A tenant's per-minute cost window is charged by its REST exports, refused as a read
/// is.
#[tokio::test]
async fn a_tenants_rest_exports_are_charged_to_its_cost_window() {
    assert_window_refuses(|| {
        Request::get("/rest/v1/probes")
            .header("x-tenant-id", TENANT)
            .header("accept", "application/x-ndjson")
            .body(Body::empty())
            .unwrap()
    })
    .await;
}

/// A tenant's REST write runs the tenant's function and lands in the tenant's schema.
#[tokio::test]
async fn a_tenants_rest_write_lands_in_its_own_schema() {
    let Some((admin, state)) = setup().await else {
        return;
    };
    let request = Request::post("/rest/v1/probes")
        .header("x-tenant-id", TENANT)
        .header("content-type", "application/json")
        .body(Body::from(json!({ "label": "WRITTEN" }).to_string()))
        .unwrap();
    let (status, body) = send(router(&state), request).await;
    assert!(status.is_success(), "{status} {body}");
    assert_eq!(
        labels_in(&admin, &format!("tenant_{TENANT}")).await,
        [TENANT_ROW, "WRITTEN"],
        "the write is the tenant's"
    );
    assert_eq!(labels_in(&admin, "public").await, [PUBLIC_DECOY], "public is untouched");
}

/// PUT, PATCH and DELETE on a tenant's row reach the tenant's functions and rows: the
/// default executor would find no such row in `public` and leave the tenant's untouched.
#[tokio::test]
async fn a_tenants_rest_update_and_delete_run_on_its_own_executor() {
    let Some((admin, state)) = setup().await else {
        return;
    };
    let id = tenant_row_id(&admin).await;
    let tenant_schema = format!("tenant_{TENANT}");
    for (method, label) in [("PUT", "PUT-LABEL"), ("PATCH", "PATCH-LABEL")] {
        let request = Request::builder()
            .method(method)
            .uri(format!("/rest/v1/probes/{id}"))
            .header("x-tenant-id", TENANT)
            .header("content-type", "application/json")
            .body(Body::from(json!({ "label": label }).to_string()))
            .unwrap();
        let (status, body) = send(router(&state), request).await;
        assert!(status.is_success(), "{method}: {status} {body}");
        assert_eq!(labels_in(&admin, &tenant_schema).await, [label], "{method}");
    }
    let request = Request::delete(format!("/rest/v1/probes/{id}"))
        .header("x-tenant-id", TENANT)
        .body(Body::empty())
        .unwrap();
    let (status, body) = send(router(&state), request).await;
    assert!(status.is_success(), "DELETE: {status} {body}");
    assert!(labels_in(&admin, &tenant_schema).await.is_empty(), "the tenant's row is gone");
    assert_eq!(labels_in(&admin, "public").await, [PUBLIC_DECOY], "public is untouched");
}

/// The NDJSON read negotiates the same tenant scope as the JSON one.
#[tokio::test]
async fn a_tenants_ndjson_read_runs_on_its_own_executor() {
    let Some((_admin, state)) = setup().await else {
        return;
    };
    let request = Request::get("/rest/v1/probes")
        .header("x-tenant-id", TENANT)
        .header("accept", "application/x-ndjson")
        .body(Body::empty())
        .unwrap();
    let response = router(&state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains(TENANT_ROW) && !text.contains(PUBLIC_DECOY), "{text}");
}

/// The resource stream resolves the tenant too: a tenant whose schema serves no REST is
/// told so, rather than answered from the default executor's routes.
#[tokio::test]
async fn a_tenants_stream_is_scoped_to_its_own_routes() {
    let Some((_admin, state)) = setup().await else {
        return;
    };
    let url = try_database_url().unwrap();
    let mut without_rest = schema();
    without_rest.rest_config = None;
    let _ = upsert_tenant_handler(
        State(state.clone()),
        Path(TENANT.to_string()),
        OptionalSecurityContext(None),
        axum::Json(TenantRegistrationRequest {
            schema: serde_json::to_value(without_rest).unwrap(),
            ..registration(&url)
        }),
    )
    .await
    .expect("tenant re-registration");
    let request = Request::get("/rest/v1/probes/stream")
        .header("x-tenant-id", TENANT)
        .header("accept", "text/event-stream")
        .body(Body::empty())
        .unwrap();
    let (status, body) = send(router(&state), request).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

/// A request that names no tenant is still served by the default executor.
#[tokio::test]
async fn a_request_with_no_tenant_is_served_by_the_default_executor() {
    let Some((_admin, state)) = setup().await else {
        return;
    };
    let request = Request::get("/rest/v1/probes").body(Body::empty()).unwrap();
    let (status, body) = send(router(&state), request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.to_string().contains(PUBLIC_DECOY), "{body}");
}

/// An unregistered tenant is refused, as GraphQL refuses it: never served the default data.
#[tokio::test]
async fn an_unregistered_tenant_is_refused() {
    let Some((_admin, state)) = setup().await else {
        return;
    };
    let request = Request::get("/rest/v1/probes")
        .header("x-tenant-id", "p1550nobody")
        .body(Body::empty())
        .unwrap();
    let (status, body) = send(router(&state), request).await;
    assert!(!status.is_success(), "{status} {body}");
    assert!(!body.to_string().contains(PUBLIC_DECOY), "{body}");
}

/// A suspended tenant is refused on REST, through the same dispatch `/graphql` uses.
#[tokio::test]
async fn a_suspended_tenant_is_refused() {
    let Some((_admin, state)) = setup().await else {
        return;
    };
    state.tenant_registry().unwrap().suspend(TENANT).unwrap();
    let request = Request::get("/rest/v1/probes")
        .header("x-tenant-id", TENANT)
        .body(Body::empty())
        .unwrap();
    let (status, body) = send(router(&state), request).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
}

/// A tenant's routes follow its registration: re-registered with REST disabled, the
/// routes derived from its previous schema are not served.
#[tokio::test]
async fn a_re_registered_tenant_is_served_its_new_routes() {
    let Some((_admin, state)) = setup().await else {
        return;
    };
    let router = router(&state);
    let get = || {
        Request::get("/rest/v1/probes")
            .header("x-tenant-id", TENANT)
            .body(Body::empty())
            .unwrap()
    };
    assert_eq!(send(router.clone(), get()).await.0, StatusCode::OK, "derived and cached");

    let url = try_database_url().unwrap();
    let mut without_rest = schema();
    without_rest.rest_config = None;
    let _ = upsert_tenant_handler(
        State(state.clone()),
        Path(TENANT.to_string()),
        OptionalSecurityContext(None),
        axum::Json(TenantRegistrationRequest {
            schema: serde_json::to_value(without_rest).unwrap(),
            ..registration(&url)
        }),
    )
    .await
    .expect("tenant re-registration");
    let (status, body) = send(router, get()).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

/// An idempotency key is scoped by the tenant the request ran on, not only the token's: two
/// anonymous callers, one addressed to the tenant and one to no tenant, sending the same key
/// and body each have their write performed, never the other's response replayed.
#[tokio::test]
async fn an_idempotency_key_is_scoped_by_the_resolved_tenant() {
    let Some((admin, state)) = setup().await else {
        return;
    };
    let router = router(&state);
    let post = |tenant: Option<&str>| {
        let mut request = Request::post("/rest/v1/probes")
            .header("content-type", "application/json")
            .header("idempotency-key", "order-42");
        if let Some(tenant) = tenant {
            request = request.header("x-tenant-id", tenant);
        }
        request.body(Body::from(json!({ "label": "ONCE-EACH" }).to_string())).unwrap()
    };
    for tenant in [Some(TENANT), None] {
        let (status, body) = send(router.clone(), post(tenant)).await;
        assert!(status.is_success(), "{tenant:?}: {status} {body}");
    }
    assert_eq!(
        labels_in(&admin, &format!("tenant_{TENANT}")).await,
        ["ONCE-EACH", TENANT_ROW],
        "the tenant's write"
    );
    assert_eq!(
        labels_in(&admin, "public").await,
        ["ONCE-EACH", PUBLIC_DECOY],
        "the default's write, performed rather than replayed"
    );
}

/// A read for a tenant resolved from its domain, which carries no tenant header, is
/// cacheable only privately: a shared cache must not hold a tenant's rows. The same read
/// with no tenant is cacheable publicly, so `private` is the tenant's doing.
#[tokio::test]
async fn a_tenant_resolved_from_its_domain_is_cached_only_privately() {
    let Some((_admin, state)) = setup().await else {
        return;
    };
    state.domain_registry().register("p1550rest.example.test", TENANT);
    let read = |host: &str| {
        Request::get("/rest/v1/probes")
            .header("host", host)
            .body(Body::empty())
            .unwrap()
    };
    for (host, row, cache) in [
        ("p1550rest.example.test", TENANT_ROW, "private"),
        ("default.example.test", PUBLIC_DECOY, "public"),
    ] {
        let response = router(&state).oneshot(read(host)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{host}");
        let control = response
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = String::from_utf8_lossy(&bytes);
        assert!(body.contains(row), "{host} is answered from its own schema: {body}");
        assert!(control.starts_with(cache), "{host}: Cache-Control `{control}`, want {cache}");
    }
}

/// `require_auth` is the tenant schema's: a tenant whose REST requires authentication
/// refuses an anonymous caller, though the default schema's REST does not require it.
#[tokio::test]
async fn a_tenant_requiring_auth_refuses_an_anonymous_caller() {
    let Some((_admin, state)) = setup().await else {
        return;
    };
    let url = try_database_url().unwrap();
    let mut requiring_auth = schema();
    requiring_auth.rest_config.as_mut().unwrap().require_auth = true;
    let _ = upsert_tenant_handler(
        State(state.clone()),
        Path(TENANT.to_string()),
        OptionalSecurityContext(None),
        axum::Json(TenantRegistrationRequest {
            schema: serde_json::to_value(requiring_auth).unwrap(),
            ..registration(&url)
        }),
    )
    .await
    .expect("tenant re-registration");
    let get = |tenant: Option<&str>| {
        let mut request = Request::get("/rest/v1/probes");
        if let Some(tenant) = tenant {
            request = request.header("x-tenant-id", tenant);
        }
        request.body(Body::empty()).unwrap()
    };
    let (status, body) = send(router(&state), get(Some(TENANT))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(!body.to_string().contains(TENANT_ROW), "{body}");
    let (status, body) = send(router(&state), get(None)).await;
    assert_eq!(status, StatusCode::OK, "the default's REST stays open: {body}");
}

/// The request scope is resolved under the tenant's schema, as `/graphql` resolves it: a
/// header session variable only the tenant declares reaches the tenant's query.
#[tokio::test]
async fn a_tenants_header_session_variable_reaches_its_query() {
    let Some((admin, state)) = setup().await else {
        return;
    };
    let url = try_database_url().unwrap();
    let mut with_variable = schema();
    with_variable.session_variables.variables =
        vec![fraiseql_core::schema::SessionVariableMapping {
            name:   "app.p1550_label".to_string(),
            source: fraiseql_core::schema::SessionVariableSource::Header {
                header: "x-probe-label".to_string(),
            },
        }];
    let _ = upsert_tenant_handler(
        State(state.clone()),
        Path(TENANT.to_string()),
        OptionalSecurityContext(None),
        axum::Json(TenantRegistrationRequest {
            schema: serde_json::to_value(with_variable).unwrap(),
            ..registration(&url)
        }),
    )
    .await
    .expect("tenant re-registration");
    exec(
        &admin,
        &format!(
            "CREATE OR REPLACE VIEW tenant_{TENANT}.v_p1550_probe AS SELECT id, \
             jsonb_build_object('id', id, 'label', coalesce(nullif(current_setting(\
             'app.p1550_label', true), ''), label)) AS data FROM tenant_{TENANT}.tb_p1550_probe"
        ),
    )
    .await;
    let request = Request::get("/rest/v1/probes")
        .header("x-tenant-id", TENANT)
        .header("x-probe-label", "FROM-HEADER")
        .body(Body::empty())
        .unwrap();
    let (status, body) = send(router(&state), request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.to_string().contains("FROM-HEADER"), "{body}");
}

/// A dispatched function's `fraiseql_query` write runs on its tenant's executor (#1550): the
/// bridge (after:mutation, after:ingest, cron, after:capture) took the default executor
/// whatever tenant its `run_as` identity carried.
#[cfg(feature = "functions-runtime")]
mod function_writes {
    use fraiseql_core::{schema::RunAs, security::DeclaredCaller};
    use fraiseql_functions::host::live::QueryExecutor as _;
    use fraiseql_server::query_bridge::{self, ExecutorSource, RunAsQueryExecutor};

    use super::*;

    const WRITE: &str = r#"mutation { createProbe(label: "BRIDGED") { id } }"#;

    fn run_as(tenant: Option<&str>) -> DeclaredCaller {
        query_bridge::declared(
            &RunAs {
                tenant: tenant.map(str::to_string),
                ..RunAs::default()
            },
            "p1550_fn",
            "p1550_req",
        )
    }

    /// A tenant's function write lands in the tenant's schema.
    #[tokio::test]
    async fn a_tenants_function_write_lands_in_its_own_schema() {
        let Some((admin, state)) = setup().await else {
            return;
        };
        let bridge = RunAsQueryExecutor::new(ExecutorSource::of(&state), run_as(Some(TENANT)));
        bridge.execute_query(WRITE, None).await.expect("the write runs");
        assert_eq!(
            labels_in(&admin, &format!("tenant_{TENANT}")).await,
            ["BRIDGED", TENANT_ROW],
            "the tenant's"
        );
        assert_eq!(labels_in(&admin, "public").await, [PUBLIC_DECOY], "public is untouched");
    }

    /// A function of no tenant writes through the default executor.
    #[tokio::test]
    async fn a_function_of_no_tenant_writes_through_the_default_executor() {
        let Some((admin, state)) = setup().await else {
            return;
        };
        let bridge = RunAsQueryExecutor::new(ExecutorSource::of(&state), run_as(None));
        bridge.execute_query(WRITE, None).await.expect("the write runs");
        assert_eq!(labels_in(&admin, "public").await, ["BRIDGED", PUBLIC_DECOY]);
    }

    /// An unregistered or suspended tenant's write is refused, never sent to the default.
    #[tokio::test]
    async fn an_unregistered_or_suspended_tenants_function_write_is_refused() {
        let Some((admin, state)) = setup().await else {
            return;
        };
        let unknown =
            RunAsQueryExecutor::new(ExecutorSource::of(&state), run_as(Some("p1550nobody")));
        let refused = unknown.execute_query(WRITE, None).await;
        assert!(
            matches!(refused, Err(fraiseql_error::FraiseQLError::Authorization { .. })),
            "unregistered: {refused:?}"
        );
        state.tenant_registry().unwrap().suspend(TENANT).unwrap();
        let suspended = RunAsQueryExecutor::new(ExecutorSource::of(&state), run_as(Some(TENANT)));
        let refused = suspended.execute_query(WRITE, None).await;
        assert!(
            matches!(refused, Err(fraiseql_error::FraiseQLError::ServiceUnavailable { .. })),
            "suspended: {refused:?}"
        );
        assert_eq!(labels_in(&admin, "public").await, [PUBLIC_DECOY], "nothing reached public");
    }

    /// The subject a function's records name: its `run_as` job.
    #[cfg(feature = "auth")]
    const JOB: &str = "system_job:p1550_fn";

    /// The one record in `records`, as `(event, step, reason, context)`.
    #[cfg(feature = "auth")]
    fn the_record(
        records: &[fraiseql_auth::audit::logger::AuditEntry],
    ) -> (&str, &str, Option<&str>, Option<&str>) {
        assert_eq!(records.len(), 1, "one record: {records:?}");
        let record = &records[0];
        (
            record.event_type.as_str(),
            record.operation.as_str(),
            record.error_message.as_deref(),
            record.context.as_deref(),
        )
    }

    /// An unregistered or suspended tenant's refused write is recorded once each, as
    /// admission records a request's: at `dispatch`, from the function, naming the tenant.
    /// A write its tenant serves writes none.
    #[cfg(feature = "auth")]
    #[tokio::test]
    async fn an_unregistered_or_suspended_tenants_function_write_is_recorded_at_dispatch() {
        let Some((_admin, state)) = setup().await else {
            return;
        };
        ledger::take_for(JOB);
        let served = RunAsQueryExecutor::new(ExecutorSource::of(&state), run_as(Some(TENANT)));
        served.execute_query(WRITE, None).await.expect("the write runs");
        let records = ledger::take_for(JOB);
        assert!(records.is_empty(), "a served write writes none: {records:?}");

        let unknown =
            RunAsQueryExecutor::new(ExecutorSource::of(&state), run_as(Some("p1550nobody")));
        unknown.execute_query(WRITE, None).await.expect_err("unregistered");
        assert_eq!(
            the_record(&ledger::take_for(JOB)),
            (
                "admission_refused",
                "dispatch",
                Some("tenant not served"),
                Some(
                    r#"peer_ip="(function)"; tenant="p1550nobody"; requested_tenant="p1550nobody""#
                ),
            ),
        );

        state.tenant_registry().unwrap().suspend(TENANT).unwrap();
        served.execute_query(WRITE, None).await.expect_err("suspended");
        assert_eq!(
            the_record(&ledger::take_for(JOB)),
            (
                "admission_refused",
                "dispatch",
                Some("tenant suspended"),
                Some(r#"peer_ip="(function)"; tenant="p1550rest"; requested_tenant="p1550rest""#),
            ),
        );
    }

    /// A function's write over its tenant's cost budget is refused and recorded at
    /// `charge`, once per refusal, from the function.
    #[cfg(feature = "auth")]
    #[tokio::test]
    async fn a_function_write_over_its_tenants_cost_budget_is_recorded_at_charge() {
        let Some((_admin, state)) = setup().await else {
            return;
        };
        let registry = state.tenant_registry().unwrap();
        let executor = Arc::clone(&*registry.executor_for(Some(TENANT)).unwrap());
        registry.upsert_with_quota(
            TENANT,
            executor,
            fraiseql_server::tenancy::registry::TenantQuota {
                cost_budget_per_minute: Some(1),
                ..Default::default()
            },
        );
        ledger::take_for(JOB);
        let bridge = RunAsQueryExecutor::new(ExecutorSource::of(&state), run_as(Some(TENANT)));
        let mut refused = 0;
        for _ in 0..3 {
            if bridge.execute_query(WRITE, None).await.is_err() {
                refused += 1;
            }
        }
        assert!(refused > 0, "three writes against a window of 1 were all served");
        let records = ledger::take_for(JOB);
        assert_eq!(records.len(), refused, "{records:?}");
        for record in &records {
            assert_eq!(
                (
                    record.event_type.as_str(),
                    record.operation.as_str(),
                    record.error_message.as_deref(),
                    record.context.as_deref(),
                ),
                (
                    "admission_refused",
                    "charge",
                    Some("cost budget exceeded"),
                    Some(
                        r#"peer_ip="(function)"; tenant="p1550rest"; requested_tenant="p1550rest""#
                    ),
                ),
            );
        }
    }

    /// A multi-tenant source's per-message tenant reaches the tenant's executor too.
    #[tokio::test]
    async fn a_per_message_tenant_reaches_its_own_executor() {
        let Some((admin, state)) = setup().await else {
            return;
        };
        let bridge = RunAsQueryExecutor::for_source(ExecutorSource::of(&state), run_as(None));
        let variables = json!({ fraiseql_server::query_bridge::SOURCE_TENANT_VAR: TENANT });
        bridge.execute_query(WRITE, Some(&variables)).await.expect("the write runs");
        assert_eq!(labels_in(&admin, &format!("tenant_{TENANT}")).await, ["BRIDGED", TENANT_ROW]);
    }

    /// A tenant-bound function cannot be steered to another tenant by the source variable,
    /// whether the bridge was built for an event function or for a source: the tenant it
    /// runs as is its identity's.
    #[tokio::test]
    async fn a_tenant_bound_function_cannot_be_steered_to_another_tenant() {
        let Some((admin, state)) = setup().await else {
            return;
        };
        let variables = json!({ fraiseql_server::query_bridge::SOURCE_TENANT_VAR: "p1550other" });
        for bridge in [
            RunAsQueryExecutor::new(ExecutorSource::of(&state), run_as(Some(TENANT))),
            RunAsQueryExecutor::for_source(ExecutorSource::of(&state), run_as(Some(TENANT))),
        ] {
            bridge.execute_query(WRITE, Some(&variables)).await.expect("the write runs");
        }
        assert_eq!(
            labels_in(&admin, &format!("tenant_{TENANT}")).await,
            ["BRIDGED", "BRIDGED", TENANT_ROW]
        );
        assert_eq!(labels_in(&admin, "public").await, [PUBLIC_DECOY]);
    }

    /// A mutation only functions call (`expose = "functions"`) is written through the
    /// bridge, in the tenant's schema; a client's request naming it is answered as if the
    /// tenant's schema had no such mutation. With a storage quota, the tenant's executor is
    /// rebuilt with the quota's write gate, and keeps its functions view.
    #[tokio::test]
    async fn a_function_only_mutation_is_written_through_the_bridge_and_absent_for_clients() {
        for quota in [None, Some(1_u64 << 30)] {
            Box::pin(function_only_mutation_under(quota)).await;
        }
    }

    async fn function_only_mutation_under(max_storage_bytes: Option<u64>) {
        let Some((admin, state)) = setup().await else {
            return;
        };
        let url = try_database_url().unwrap();
        let register = |schema: CompiledSchema| {
            let state = state.clone();
            let url = url.clone();
            async move {
                let _ = upsert_tenant_handler(
                    State(state),
                    Path(TENANT.to_string()),
                    OptionalSecurityContext(None),
                    axum::Json(TenantRegistrationRequest {
                        schema: serde_json::to_value(schema).unwrap(),
                        max_storage_bytes,
                        ..registration(&url)
                    }),
                )
                .await
                .expect("tenant re-registration");
            }
        };
        let post = || {
            Request::post("/rest/v1/probes")
                .header("x-tenant-id", TENANT)
                .header("content-type", "application/json")
                .body(Body::from(json!({ "label": "FROM-CLIENT" }).to_string()))
                .unwrap()
        };
        let mut without = schema();
        without.mutations.retain(|m| m.name != "createProbe");
        without.build_indexes();
        register(without).await;
        let absent = send(router(&state), post()).await;

        let mut function_only = schema();
        function_only
            .mutations
            .iter_mut()
            .find(|m| m.name == "createProbe")
            .unwrap()
            .expose = fraiseql_core::schema::OperationAudience::Functions;
        function_only.build_indexes();
        register(function_only).await;
        assert_eq!(
            send(router(&state), post()).await,
            absent,
            "a client's write is answered as the schema without the mutation answers it"
        );
        let bridge = RunAsQueryExecutor::new(ExecutorSource::of(&state), run_as(Some(TENANT)));
        let written = bridge.execute_query(WRITE, None).await;
        assert!(
            written.is_ok(),
            "the function's write runs (quota {max_storage_bytes:?}): {written:?}"
        );
        assert_eq!(
            labels_in(&admin, &format!("tenant_{TENANT}")).await,
            ["BRIDGED", TENANT_ROW],
            "the function wrote in its tenant's schema, and no client did"
        );
        assert_eq!(labels_in(&admin, "public").await, [PUBLIC_DECOY], "public is untouched");
    }

    /// An event-dispatched function cannot steer its write with the source variable: it is
    /// stripped and ignored, and the write runs as its own identity (no tenant: default).
    #[tokio::test]
    async fn an_event_functions_source_variable_does_not_steer_its_write() {
        let Some((admin, state)) = setup().await else {
            return;
        };
        let bridge = RunAsQueryExecutor::new(ExecutorSource::of(&state), run_as(None));
        let variables = json!({ fraiseql_server::query_bridge::SOURCE_TENANT_VAR: TENANT });
        bridge.execute_query(WRITE, Some(&variables)).await.expect("the write runs");
        assert_eq!(labels_in(&admin, &format!("tenant_{TENANT}")).await, [TENANT_ROW]);
        assert_eq!(labels_in(&admin, "public").await, ["BRIDGED", PUBLIC_DECOY]);
    }
}

/// A tenant's REST writes, exports and counts are charged what the engine scores for
/// them, pinned through the tenant's per-request budget: one under the score is refused
/// before the database is written, the score itself is served. The suite's type returns two
/// scalars (`id`, `label`), so its write scores as the mutation selecting both: 1 + 2 = 3.
mod cost_budget {
    use axum::http::Method;

    use super::*;

    /// `request` sent for the tenant, registered with a per-request cost budget of
    /// `budget`: its status, and the tenant's labels afterwards.
    async fn under(budget: usize, request: Request<Body>) -> Option<(StatusCode, Vec<String>)> {
        let (admin, state) = setup_with(|r| r.cost_budget = Some(budget)).await?;
        let response = router(&state).oneshot(request).await.unwrap();
        let status = response.status();
        let _ = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        Some((status, labels_in(&admin, &format!("tenant_{TENANT}")).await))
    }

    fn post(body: &Value) -> Request<Body> {
        Request::post("/rest/v1/probes")
            .header("x-tenant-id", TENANT)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    fn get(query: &str, accept: Option<&str>, prefer: Option<&str>) -> Request<Body> {
        let mut request =
            Request::get(format!("/rest/v1/probes{query}")).header("x-tenant-id", TENANT);
        if let Some(accept) = accept {
            request = request.header("accept", accept);
        }
        if let Some(prefer) = prefer {
            request = request.header("prefer", prefer);
        }
        request.body(Body::empty()).unwrap()
    }

    /// Served at `score`, and refused one under it with nothing written.
    async fn costs(score: usize, request: impl Fn() -> Request<Body>) {
        let Some((under_score, labels)) = under(score - 1, request()).await else {
            eprintln!("skipping: DATABASE_URL not set");
            return;
        };
        assert_eq!(under_score, StatusCode::BAD_REQUEST, "served one under its score {score}");
        assert_eq!(labels, [TENANT_ROW], "written before the charge was refused");
        let (at_score, _) = under(score, request()).await.unwrap();
        assert!(at_score.is_success(), "refused at its score {score}: {at_score}");
    }

    /// A write scores as the GraphQL mutation selecting what it returns: 1 + 2.
    #[tokio::test]
    async fn a_write_is_charged_its_mutations_score() {
        costs(3, || post(&json!({ "label": "W" }))).await;
    }

    /// A bulk insert of two items scores two writes: 2 × 3.
    #[tokio::test]
    async fn a_bulk_insert_is_charged_each_item() {
        costs(6, || post(&json!([{ "label": "B1" }, { "label": "B2" }]))).await;
    }

    /// A bulk update by filter scores a write per row it may touch, at most
    /// `Prefer: max-affected`: 2 × 3.
    #[tokio::test]
    async fn a_bulk_update_by_filter_is_charged_its_cap() {
        let request = || {
            Request::builder()
                .method(Method::PATCH)
                .uri(format!("/rest/v1/probes?label[eq]={TENANT_ROW}"))
                .header("x-tenant-id", TENANT)
                .header("content-type", "application/json")
                .header("prefer", "max-affected=2")
                .body(Body::from(json!({ "label": "U" }).to_string()))
                .unwrap()
        };
        costs(6, request).await;
    }

    /// An NDJSON export of two rows scores the read of a page of two: 1 + 2 × 2.
    #[tokio::test]
    async fn an_ndjson_export_is_charged_its_page() {
        costs(5, || get("?limit=2", Some("application/x-ndjson"), None)).await;
    }

    /// An export with no total scores at the page ceiling: 1 + 2 × 100.
    #[tokio::test]
    async fn an_unbounded_export_is_charged_the_page_ceiling() {
        costs(201, || get("", Some("application/x-ndjson"), None)).await;
    }

    /// A CSV export of two rows scores as the NDJSON one: 1 + 2 × 2.
    #[cfg(feature = "export-csv")]
    #[tokio::test]
    async fn a_csv_export_is_charged_its_page() {
        costs(5, || get("?limit=2", Some("text/csv"), None)).await;
    }

    /// An XLSX export of two rows scores as the NDJSON one: 1 + 2 × 2.
    #[cfg(feature = "export-xlsx")]
    #[tokio::test]
    async fn an_xlsx_export_is_charged_its_page() {
        let xlsx = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";
        costs(5, || get("?limit=2", Some(xlsx), None)).await;
    }

    /// The read of a page of one scores 1 + 2 × 1 = 3, and the exact count beside it 1.
    #[tokio::test]
    async fn an_exact_count_is_charged_one_beside_its_read() {
        costs(3, || get("?limit=1", None, None)).await;
        costs(4, || get("?limit=1", None, Some("count=exact"))).await;
    }
}

/// The suite's document compiles with no database.
#[test]
fn the_document_loads_without_a_database() {
    assert!(schema().find_type("Probe").is_some());
}
