//! A write's variables are held to their declarations, over HTTP and through a function's
//! `fraiseql_query` bridge (GraphQL § 5.8.5, § 6.1.2).
//!
//! Each document below declares its variable at a type its argument cannot take, and
//! carries a value of that wrong type: an `Int!` for a `String!` argument, a `String!` for an
//! `Int!` one. Each is refused, naming the variable, and writes no row, whether a client
//! posts it or a function sends it through the bridge.
//!
//! Driven on a booted server, over HTTP, with a real `TypeScript` function, against
//! PostgreSQL.
//!
//! **Execution engine:** PostgreSQL · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** owns a scratch database, and boots one server: a second V8 isolate in
//! the same process is not supported, so this file holds one booted test.
#![cfg(feature = "functions-runtime-deno")]
#![allow(clippy::unwrap_used, clippy::print_stderr)] // Reason: test code — panics/skips are fine

use std::{sync::Arc, time::Duration};

use fraiseql_cli::schema::{ConvertOptions, SchemaConverter, intermediate::IntermediateSchema};
use fraiseql_core::{db::postgres::PostgresAdapter, schema::CompiledSchema};
use fraiseql_server::{Server, server_config::ServerConfig};
use fraiseql_test_support::try_database_url;
use reqwest::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;

const DB: &str = "fraiseql_variable_usage";

/// Orders, and three writes a function makes for each: a receipt (`String!`), a page
/// (`Int!`) and a tick (`String!`).
fn schema() -> CompiledSchema {
    let record = |name: &str, ty: &str, argument: &str, argument_type: &str| {
        json!({
            "name": name, "return_type": ty, "operation": "insert",
            "sql_source": format!("fn_{}", name.to_lowercase()),
            "arguments": [{ "name": argument, "type": argument_type, "nullable": false }]
        })
    };
    let row = |name: &str, field: &str, field_type: &str| {
        json!({
            "name": name, "sql_source": format!("v_{}", name.to_lowercase()), "is_input": false,
            "fields": [{ "name": "id", "type": "ID", "nullable": false },
                       { "name": field, "type": field_type, "nullable": false }]
        })
    };
    let intermediate: IntermediateSchema = serde_json::from_value(json!({
        "types": [
            row("Order", "label", "String"),
            row("Receipt", "orderLabel", "String"),
            row("Page", "page", "Int"),
            row("Tick", "zone", "String")
        ],
        "queries": [{
            "name": "orders", "return_type": "Order", "returns_list": true, "nullable": false,
            "sql_source": "v_order", "arguments": []
        }],
        "mutations": [
            record("createOrder", "Order", "label", "String"),
            record("recordReceipt", "Receipt", "orderLabel", "String"),
            record("recordPage", "Page", "page", "Int"),
            record("recordTick", "Tick", "zone", "String")
        ]
    }))
    .unwrap();
    let mut schema = SchemaConverter::convert_artifact(intermediate, &ConvertOptions::default())
        .unwrap()
        .schema;
    schema.build_indexes();
    schema
}

/// The document this suite serves loads, checked with no database.
#[test]
fn the_document_loads_without_a_database() {
    schema();
}

const OBJECTS: &str = "
    CREATE TABLE tb_order (id uuid PRIMARY KEY, label text NOT NULL);
    CREATE TABLE tb_receipt (id uuid PRIMARY KEY, order_label text NOT NULL);
    CREATE TABLE tb_page (id uuid PRIMARY KEY, page int NOT NULL);
    CREATE TABLE tb_tick (id uuid PRIMARY KEY, zone text NOT NULL);
    CREATE VIEW v_order AS SELECT id, jsonb_build_object('id', id, 'label', label) AS data
        FROM tb_order;
    CREATE VIEW v_receipt AS
        SELECT id, jsonb_build_object('id', id, 'orderLabel', order_label) AS data FROM tb_receipt;
    CREATE VIEW v_page AS SELECT id, jsonb_build_object('id', id, 'page', page) AS data
        FROM tb_page;
    CREATE VIEW v_tick AS SELECT id, jsonb_build_object('id', id, 'zone', zone) AS data
        FROM tb_tick;";

/// A write function inserting its one argument into `table`, answering a `type_name` row.
fn write_function(
    name: &str,
    table: &str,
    column: &str,
    sql_type: &str,
    type_name: &str,
) -> String {
    let row = "succeeded boolean, state_changed boolean, error_class text, status_detail text, \
               http_status smallint, message text, entity_id uuid, entity_type text, entity \
               jsonb, updated_fields text[], cascade jsonb, error_detail jsonb, metadata jsonb";
    let field = match column {
        "order_label" => "orderLabel",
        other => other,
    };
    format!(
        "CREATE FUNCTION {name}(p {sql_type}) RETURNS TABLE({row})
         LANGUAGE plpgsql AS $$ DECLARE v uuid := gen_random_uuid(); BEGIN
             INSERT INTO {table} VALUES (v, p);
             RETURN QUERY SELECT * FROM fraiseql.mutation_ok(
                 jsonb_build_object('id', v, '{field}', p), v, '{type_name}');
         END $$;"
    )
}

/// The three documents of the report, each with the value its wrong declaration expects.
const DOCUMENTS: [(&str, &str, &str); 3] = [
    (
        "receipt",
        "mutation ($orderLabel: Int!) { recordReceipt(orderLabel: $orderLabel) { id } }",
        r#"{"orderLabel": "A-1"}"#,
    ),
    (
        "page",
        "mutation ($page: String!) { recordPage(page: $page) { id } }",
        r#"{"page": 1}"#,
    ),
    (
        "tick",
        "mutation ($zone: Int!) { recordTick(zone: $zone) { id } }",
        r#"{"zone": "Europe/Paris"}"#,
    ),
];

/// For each order, sends every document through the bridge and records what it answered as a
/// receipt labelled `<document>|<answer>`, through a document declared as its argument is.
fn sender_module() -> String {
    let documents: Vec<String> = DOCUMENTS
        .iter()
        .map(|(name, document, variables)| format!("[{name:?}, {document:?}, {variables:?}]"))
        .collect();
    format!(
        r"const DOCUMENTS = [{}];
export default async () => {{
  for (const [name, document, variables] of DOCUMENTS) {{
    let answer;
    try {{
      answer = await Deno.core.ops.fraiseql_query(document, variables);
    }} catch (error) {{
      answer = 'threw: ' + error.message;
    }}
    await Deno.core.ops.fraiseql_query(
      `mutation ($orderLabel: String!) {{ recordReceipt(orderLabel: $orderLabel) {{ id }} }}`,
      JSON.stringify({{ orderLabel: name + '|' + answer }}),
    );
  }}
  return {{ sent: true }};
}};
",
        documents.join(", ")
    )
}

fn with_database(url: &str, db: &str) -> String {
    let (base, _old) = url.rsplit_once('/').expect("database URL has a path component");
    format!("{base}/{db}")
}

async fn scratch_pool(admin_url: &str) -> PgPool {
    let admin = PgPool::connect(admin_url).await.expect("connect to admin database");
    // Reason: test SQL built from names and values this test defines.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP DATABASE IF EXISTS {DB} WITH (FORCE)")))
        .execute(&admin)
        .await
        .expect("drop scratch database");
    // Reason: test SQL built from names and values this test defines.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {DB}")))
        .execute(&admin)
        .await
        .expect("create scratch database");
    admin.close().await;
    PgPool::connect(&with_database(admin_url, DB))
        .await
        .expect("connect to scratch database")
}

async fn column(pool: &PgPool, sql: &'static str) -> Vec<String> {
    sqlx::query_scalar(sql).fetch_all(pool).await.unwrap()
}

/// What a document that wrote its row would have left.
async fn rows_written(pool: &PgPool) -> Vec<String> {
    let mut rows =
        column(pool, "SELECT order_label FROM tb_receipt WHERE order_label NOT LIKE '%|%'").await;
    rows.extend(column(pool, "SELECT page::text FROM tb_page").await);
    rows.extend(column(pool, "SELECT zone FROM tb_tick").await);
    rows
}

#[tokio::test]
async fn a_misdeclared_write_is_refused_over_http_and_through_the_bridge() {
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
    sqlx::raw_sql(include_str!("../../fraiseql-cli/sql/helpers/entity_change_log_contract.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(OBJECTS).execute(&pool).await.unwrap();
    for (name, table, column, sql_type, type_name) in [
        ("fn_createorder", "tb_order", "label", "text", "Order"),
        ("fn_recordreceipt", "tb_receipt", "order_label", "text", "Receipt"),
        ("fn_recordpage", "tb_page", "page", "int", "Page"),
        ("fn_recordtick", "tb_tick", "zone", "text", "Tick"),
    ] {
        // Reason: test SQL built from names and values this test defines.
        sqlx::raw_sql(sqlx::AssertSqlSafe(write_function(
            name, table, column, sql_type, type_name,
        )))
        .execute(&pool)
        .await
        .unwrap();
    }

    let modules = tempfile::tempdir().unwrap();
    std::fs::write(modules.path().join("sender.ts"), sender_module()).unwrap();
    let functions = serde_json::from_value(json!({
        "module_dir": modules.path(),
        "definitions": [{
            "name": "sender", "trigger": "after:mutation:Order", "runtime": "Deno",
            "run_as": { "roles": ["sender"] }, "retry": { "max_attempts": 1 }
        }]
    }))
    .unwrap();
    let config = ServerConfig {
        cors_enabled: false,
        database_url: scratch_url.clone(),
        ..ServerConfig::default()
    };
    let adapter = Arc::new(PostgresAdapter::new(&scratch_url).await.expect("adapter"));
    let server = Box::pin(Server::new(config, schema(), adapter, Some(pool.clone())))
        .await
        .expect("server boots")
        .with_functions_config(Some(functions));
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

    // Over HTTP: each document is refused by its declaration.
    let mut over_http = Vec::new();
    for (name, document, variables) in DOCUMENTS {
        let variables: Value = serde_json::from_str(variables).unwrap();
        let answer = client
            .post(format!("{base}/graphql"))
            .json(&json!({ "query": document, "variables": variables }))
            .send()
            .await
            .unwrap();
        let body: Value = answer.json().await.unwrap();
        over_http.push((name, body["errors"][0]["message"].as_str().unwrap_or("").to_string()));
    }
    let written_over_http = rows_written(&pool).await;

    // Through the bridge: the order's function sends each document and records its answer.
    let written = client
        .post(format!("{base}/graphql"))
        .json(&json!({ "query": r#"mutation { createOrder(label: "A-1") { id } }"# }))
        .send()
        .await
        .unwrap();
    let status = written.status();
    let body: Value = written.json().await.unwrap();
    assert_eq!(status, StatusCode::OK, "the order: {body}");
    assert!(body.get("errors").is_none(), "the order commits: {body}");
    let mut answers = Vec::new();
    for _ in 0..150 {
        answers = column(
            &pool,
            "SELECT order_label FROM tb_receipt WHERE order_label LIKE '%|%' ORDER BY 1",
        )
        .await;
        if answers.len() == DOCUMENTS.len() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let written_through_the_bridge = rows_written(&pool).await;

    let _ = stop.send(());
    let _ = handle.await;
    pool.close().await;

    let mut problems = Vec::new();
    for (name, message) in &over_http {
        if !(message.contains("is declared as") && message.contains("but is used for argument")) {
            problems
                .push(format!("{name} over HTTP is not refused by its declaration: {message:?}"));
        }
    }
    if !written_over_http.is_empty() {
        problems.push(format!("a document wrote over HTTP: {written_over_http:?}"));
    }
    if answers.len() != DOCUMENTS.len() {
        problems.push(format!("not every document answered the function: {answers:?}"));
    }
    for answer in &answers {
        if !(answer.contains("is declared as") && answer.contains("but is used for argument")) {
            problems.push(format!("a document through the bridge is not refused: {answer}"));
        }
    }
    if written_through_the_bridge.len() > written_over_http.len() {
        problems.push(format!(
            "a document wrote through the bridge: {:?}",
            &written_through_the_bridge[written_over_http.len()..]
        ));
    }
    assert!(problems.is_empty(), "{problems:#?}");
}
