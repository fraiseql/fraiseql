//! A function a tenant's write triggers runs within that tenant, whoever made the write.
//!
//! Under the multi-tenant runtime an anonymous request is addressed to a tenant by its
//! `X-Tenant-ID` (or its host), and its write commits in that tenant's schema. The
//! `after:mutation` function the write triggers then writes back through its
//! `fraiseql_query` bridge. That bridge must reach the same tenant: a function triggered
//! by tenant data that reads or writes another tenant's (here the default executor's)
//! carries data across the boundary the request was confined to.
//!
//! Driven on a booted server, over HTTP, with a real `TypeScript` function, against
//! PostgreSQL in schema mode: the default executor serves `public`, the tenant serves
//! `tenant_<key>`, and both hold the same relations, so where the function's row lands says
//! which executor its bridge used.
//!
//! **Execution engine:** PostgreSQL · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** owns a scratch database, and boots one server: a second V8 isolate in
//! the same process is not supported, so this file holds one booted test.
#![cfg(feature = "functions-runtime-deno")]
#![allow(clippy::unwrap_used, clippy::print_stderr)] // Reason: test code — panics/skips are fine

use std::{collections::HashMap, sync::Arc, time::Duration};

use fraiseql_cli::schema::{ConvertOptions, SchemaConverter, intermediate::IntermediateSchema};
use fraiseql_core::{
    db::postgres::{PostgresAdapter, PostgresTlsConfig, ReadReplicaPolicy},
    schema::CompiledSchema,
};
use fraiseql_server::{Server, server_config::ServerConfig, tenancy::make_executor_factory};
use fraiseql_test_support::try_database_url;
use reqwest::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;

const DB: &str = "fraiseql_function_tenant_dispatch";
const TENANT: &str = "fntenant";
const ADMIN_TOKEN: &str = "function-tenant-dispatch-admin-token-0123456789";

/// The schema both the default executor and the tenant serve: orders, and the receipt the
/// function records for each one through the bridge. Only functions record a receipt:
/// `recordReceipt` is for functions (`expose = "functions"`), no client's to call.
fn schema() -> CompiledSchema {
    let intermediate: IntermediateSchema = serde_json::from_value(json!({
        "types": [{
            "name": "Order", "sql_source": "v_order", "is_input": false,
            "fields": [{ "name": "id", "type": "ID", "nullable": false },
                       { "name": "label", "type": "String", "nullable": false }]
        }, {
            "name": "Receipt", "sql_source": "v_receipt", "is_input": false,
            "fields": [{ "name": "id", "type": "ID", "nullable": false },
                       { "name": "orderLabel", "type": "String", "nullable": false }]
        }],
        "queries": [{
            "name": "orders", "return_type": "Order", "returns_list": true, "nullable": false,
            "sql_source": "v_order", "arguments": []
        }],
        "mutations": [{
            "name": "createOrder", "return_type": "Order", "operation": "insert",
            "sql_source": "fn_create_order",
            "arguments": [{ "name": "label", "type": "String", "nullable": false }]
        }, {
            "name": "recordReceipt", "return_type": "Receipt", "operation": "insert",
            "sql_source": "fn_record_receipt", "expose": "functions",
            "arguments": [{ "name": "orderLabel", "type": "String", "nullable": false }]
        }],
        "security": { "tenancy": { "mode": "schema", "tenant_claim": "tenant_id" } }
    }))
    .unwrap();
    let mut schema = SchemaConverter::convert_artifact(intermediate, &ConvertOptions::default())
        .unwrap()
        .schema;
    schema.build_indexes();
    schema
}

/// The document this suite serves loads, checked with no database.
///
/// Every other test here needs a database before it builds the document, so without this
/// one a refusal of it would show only in a run that has one.
#[test]
fn the_document_loads_without_a_database() {
    let schema = schema();
    let record = schema.mutations.iter().find(|m| m.name == "recordReceipt").unwrap();
    assert!(!record.expose.is_public(), "recordReceipt is for functions only");
}

/// The relations and write functions of one schema.
fn objects(schema: &str) -> String {
    let row = "succeeded boolean, state_changed boolean, error_class text, status_detail text, \
               http_status smallint, message text, entity_id uuid, entity_type text, entity \
               jsonb, updated_fields text[], cascade jsonb, error_detail jsonb, metadata jsonb";
    format!(
        "CREATE SCHEMA IF NOT EXISTS {schema};
         CREATE TABLE {schema}.tb_order (id uuid PRIMARY KEY, label text NOT NULL);
         CREATE TABLE {schema}.tb_receipt (id uuid PRIMARY KEY, order_label text NOT NULL);
         CREATE VIEW {schema}.v_order AS
             SELECT id, jsonb_build_object('id', id, 'label', label) AS data FROM {schema}.tb_order;
         CREATE VIEW {schema}.v_receipt AS
             SELECT id, jsonb_build_object('id', id, 'orderLabel', order_label) AS data
             FROM {schema}.tb_receipt;
         CREATE FUNCTION {schema}.fn_create_order(p_label text) RETURNS TABLE({row})
         LANGUAGE plpgsql AS $$ DECLARE v uuid := gen_random_uuid(); BEGIN
             INSERT INTO {schema}.tb_order VALUES (v, p_label);
             RETURN QUERY SELECT * FROM fraiseql.mutation_ok(
                 jsonb_build_object('id', v, 'label', p_label), v, 'Order');
         END $$;
         CREATE FUNCTION {schema}.fn_record_receipt(p_order_label text) RETURNS TABLE({row})
         LANGUAGE plpgsql AS $$ DECLARE v uuid := gen_random_uuid(); BEGIN
             INSERT INTO {schema}.tb_receipt VALUES (v, p_order_label);
             RETURN QUERY SELECT * FROM fraiseql.mutation_ok(
                 jsonb_build_object('id', v, 'orderLabel', p_order_label), v, 'Receipt');
         END $$;"
    )
}

/// Every order gets a receipt, written back through the bridge.
const RECORD_RECEIPT: &str = r"export default async (event) => {
  await Deno.core.ops.fraiseql_query(
    `mutation ($orderLabel: String!) { recordReceipt(orderLabel: $orderLabel) { id } }`,
    JSON.stringify({ orderLabel: event.new.label }),
  );
  return { recorded: true };
};
";

/// Fails every time; with one attempt allowed, its dispatch dead-letters (#1628).
const ALWAYS_FAILS: &str = r"export default async () => {
  throw new Error('this function always fails, as the test needs it to');
};
";

/// `schema`'s function-dispatch ledger: `(function_name, state)` per row.
async fn ledger(pool: &PgPool, schema: &str) -> Vec<(String, String)> {
    // Reason: test SQL: names and values this test defines, or DDL the code under test generated.
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT function_name, state FROM {schema}._fraiseql_function_dispatch ORDER BY 1"
    )))
    .fetch_all(pool)
    .await
    .unwrap()
}

fn with_database(url: &str, db: &str) -> String {
    let (base, _old) = url.rsplit_once('/').expect("database URL has a path component");
    format!("{base}/{db}")
}

async fn scratch_pool(admin_url: &str) -> PgPool {
    let admin = PgPool::connect(admin_url).await.expect("connect to admin database");
    // Reason: test SQL: names and values this test defines, or DDL the code under test generated.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP DATABASE IF EXISTS {DB} WITH (FORCE)")))
        .execute(&admin)
        .await
        .expect("drop scratch database");
    // Reason: test SQL: names and values this test defines, or DDL the code under test generated.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {DB}")))
        .execute(&admin)
        .await
        .expect("create scratch database");
    admin.close().await;
    PgPool::connect(&with_database(admin_url, DB))
        .await
        .expect("connect to scratch database")
}

/// The receipts recorded in `schema`.
async fn receipts(pool: &PgPool, schema: &str) -> Vec<String> {
    // Reason: test SQL: names and values this test defines, or DDL the code under test generated.
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT order_label FROM {schema}.tb_receipt ORDER BY 1"
    )))
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn an_anonymous_tenant_writes_function_runs_within_that_tenant() {
    let Some(url) = try_database_url() else {
        eprintln!("SKIP: DATABASE_URL not set");
        return;
    };
    let pool = scratch_pool(&url).await;
    let scratch_url = with_database(&url, DB);
    sqlx::raw_sql(include_str!("../../fraiseql-cli/sql/helpers/mutation_response.sql"))
        .execute(&pool)
        .await
        .unwrap();
    // Every mutation writes its change-log row in the same transaction.
    sqlx::raw_sql(include_str!("../../fraiseql-cli/sql/helpers/entity_change_log_contract.sql"))
        .execute(&pool)
        .await
        .unwrap();
    // Reason: test SQL: names and values this test defines, or DDL the code under test generated.
    sqlx::raw_sql(sqlx::AssertSqlSafe(objects("public")))
        .execute(&pool)
        .await
        .unwrap();
    // Reason: test SQL: names and values this test defines, or DDL the code under test generated.
    sqlx::raw_sql(sqlx::AssertSqlSafe(objects(&format!("tenant_{TENANT}"))))
        .execute(&pool)
        .await
        .unwrap();

    let modules = tempfile::tempdir().unwrap();
    std::fs::write(modules.path().join("recordReceipt.ts"), RECORD_RECEIPT).unwrap();
    std::fs::write(modules.path().join("alwaysFails.ts"), ALWAYS_FAILS).unwrap();
    let functions = serde_json::from_value(json!({
        "module_dir": modules.path(),
        "definitions": [{
            "name": "recordReceipt", "trigger": "after:mutation:Order", "runtime": "Deno",
            "run_as": { "roles": ["receipt_writer"] }
        }, {
            "name": "alwaysFails", "trigger": "after:mutation:Order", "runtime": "Deno",
            "retry": { "max_attempts": 1 }
        }]
    }))
    .unwrap();
    let mut config = ServerConfig {
        cors_enabled: false,
        // A schema-mode tenancy refuses a response cache it cannot key by tenant.
        cache_enabled: false,
        admin_api_enabled: true,
        admin_token: Some(ADMIN_TOKEN.to_string()),
        database_url: scratch_url.clone(),
        ..ServerConfig::default()
    };
    config.tenancy.runtime.enabled = true;
    config.function_dispatch.sweep_interval_secs = 1;
    let adapter = Arc::new(PostgresAdapter::new(&scratch_url).await.expect("adapter"));
    let server = Box::pin(Server::new(config, schema(), adapter, Some(pool.clone())))
        .await
        .expect("server boots")
        .with_functions_config(Some(functions))
        .with_tenant_executor_factory(make_executor_factory::<PostgresAdapter>(
            PostgresTlsConfig::default(),
            ReadReplicaPolicy::default(),
            fraiseql_core::db::postgres::VectorScanConfig::default(),
            fraiseql_core::db::postgres::TransactionRetry::off(),
        ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let (stop, rx) = tokio::sync::oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        server
            .serve_on_listener(listener, async {
                let _ = rx.await;
            })
            .await
    });
    let client = reqwest::Client::new();
    let mut serving = false;
    for _ in 0..100 {
        if client.get(format!("{base}/health")).send().await.is_ok() {
            serving = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(serving, "the server answers /health");

    let registered = client
        .put(format!("{base}/api/v1/admin/tenants/{TENANT}"))
        .bearer_auth(ADMIN_TOKEN)
        .json(&json!({
            "schema": serde_json::to_value(schema()).unwrap(),
            "connection": { "connection_string": scratch_url, "max_connections": 2 },
        }))
        .send()
        .await
        .unwrap();
    let status = registered.status();
    assert!(
        status.is_success(),
        "tenant registration: {status} {}",
        registered.text().await.unwrap()
    );

    // No credential: the request names its tenant, as a public per-tenant surface does.
    let written = client
        .post(format!("{base}/graphql"))
        .header("x-tenant-id", TENANT)
        .json(&json!({ "query": r#"mutation { createOrder(label: "ANON-1") { id } }"# }))
        .send()
        .await
        .unwrap();
    let status = written.status();
    let body: Value = written.json().await.unwrap();
    assert_eq!(status, StatusCode::OK, "the anonymous write: {body}");
    assert!(body.get("errors").is_none(), "the anonymous write commits: {body}");
    let orders: Vec<String> =
        // Reason: test SQL: names and values this test defines, or DDL the code under test generated.
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT label FROM tenant_{TENANT}.tb_order")))
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(orders, ["ANON-1"], "the write committed in the tenant's schema");

    // The function runs after the response: wait for its receipt to land somewhere.
    let tenant_schema = format!("tenant_{TENANT}");
    let mut landed: HashMap<&str, Vec<String>> = HashMap::new();
    for _ in 0..150 {
        landed.insert("tenant", receipts(&pool, &tenant_schema).await);
        landed.insert("default", receipts(&pool, "public").await);
        if landed.values().any(|r| !r.is_empty()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // #1628: the failing function's dispatch dead-letters in the tenant's own ledger.
    let mut tenant_ledger = Vec::new();
    for _ in 0..150 {
        tenant_ledger = ledger(&pool, &tenant_schema).await;
        if tenant_ledger.iter().any(|(_, state)| state == "dead_lettered") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let default_ledger = ledger(&pool, "public").await;
    // Checked before the replay below rewrites the tenant's ledger: a dispatch settled on
    // another executor leaves its row here, and the rewrite would collide with it first.
    assert_eq!(
        tenant_ledger,
        [("alwaysFails".to_owned(), "dead_lettered".to_owned())],
        "the tenant's dispatch is recorded in the tenant's schema, and settles there"
    );
    assert!(default_ledger.is_empty(), "nothing in the default's ledger: {default_ledger:?}");

    // A dispatch the tenant recorded and never settled (its process died) is replayed by the
    // tenant's sweep, within the tenant: point the row at the receipt function and make it due.
    // Reason: test SQL: names and values this test defines, or DDL the code under test generated.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE {tenant_schema}._fraiseql_function_dispatch SET state = 'pending', \
         reason = NULL, function_name = 'recordReceipt', lease_until = now()"
    )))
    .execute(&pool)
    .await
    .unwrap();
    let mut replayed = (Vec::new(), Vec::new(), Vec::new());
    for _ in 0..150 {
        replayed = (
            receipts(&pool, &tenant_schema).await,
            receipts(&pool, "public").await,
            ledger(&pool, &tenant_schema).await,
        );
        if replayed.0.len() > 1 && replayed.2.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // A client cannot call the function-only mutation: it is answered as an unknown one.
    let called = client
        .post(format!("{base}/graphql"))
        .header("x-tenant-id", TENANT)
        .json(&json!({ "query": r#"mutation { recordReceipt(orderLabel: "CLIENT") { id } }"# }))
        .send()
        .await
        .unwrap();
    let client_call: Value = called.json().await.unwrap();

    // A write on the default executor: its function runs on the executor the functions
    // runtime rebuilt at boot, and records its receipt through that executor's functions
    // view.
    let written = client
        .post(format!("{base}/graphql"))
        .json(&json!({ "query": r#"mutation { createOrder(label: "DEFAULT-1") { id } }"# }))
        .send()
        .await
        .unwrap();
    let default_write: Value = written.json().await.unwrap();
    let mut default_receipts = Vec::new();
    for _ in 0..150 {
        default_receipts = receipts(&pool, "public").await;
        if !default_receipts.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let _ = stop.send(());
    let _ = handle.await;
    pool.close().await;

    assert_eq!(
        client_call["errors"][0]["message"],
        "Validation error: Mutation 'recordReceipt' not found in schema",
        "a client's call of the function-only mutation: {client_call}"
    );
    assert!(
        default_write.get("errors").is_none(),
        "the default's write commits: {default_write}"
    );
    assert_eq!(
        default_receipts,
        ["DEFAULT-1"],
        "the default's function records its receipt through the function-only mutation"
    );

    assert_eq!(
        replayed.0,
        ["ANON-1", "ANON-1"],
        "the tenant's sweep replayed its dispatch within the tenant: {replayed:?}"
    );
    assert!(replayed.1.is_empty(), "the replay wrote nothing to the default: {replayed:?}");
    assert!(replayed.2.is_empty(), "the replayed dispatch settled: {replayed:?}");

    assert!(
        landed["default"].is_empty(),
        "the function triggered by the tenant's write wrote to the default executor: {landed:?}"
    );
    assert_eq!(
        landed["tenant"],
        ["ANON-1"],
        "the function triggered by the tenant's write records its receipt in that tenant"
    );
}
