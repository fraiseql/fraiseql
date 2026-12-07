//! What an author declares in `schema.json` is what the runtime serves, end to end.
//!
//! Each test authors a schema the way an SDK exports it, compiles it with the real
//! `fraiseql compile`, and runs operations through `fraiseql query` (the real `Executor` and
//! `PostgresAdapter`) against rows stored in PostgreSQL. The declaration is the contract: a
//! shape the compiler accepts must reach the response as declared, not tightened or loosened
//! on the way.
//!
//! - #1547: a list argument reaches an array parameter of the function as the list it is.
//! - #1586: a list declared with nullable items (`[Float]`) serves a `null` item. A list declared
//!   with non-null items (`[Float!]`) still nulls the list on one (§ 6.4.4, #1522).
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** drops and recreates its own `authored_contract` schema → run
//! `--test-threads=1`.
#![cfg(feature = "test-postgres")]
#![allow(clippy::unwrap_used, clippy::print_stderr, clippy::panic)] // Reason: test code
#![allow(clippy::string_slice)] // Reason: test code, a panic fails the test

use std::{path::Path, process::Command};

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_postgres::NoTls;

const SCHEMA: &str = "authored_contract";

async fn execute(url: &str, sql: &str) {
    let (client, conn) = tokio_postgres::connect(url, NoTls).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    client.batch_execute(sql).await.unwrap();
}

/// Compile `schema` into `dir`; the compiled artifact's path.
fn compile(dir: &Path, schema: &Value) -> std::path::PathBuf {
    let input = dir.join("schema.json");
    std::fs::write(&input, schema.to_string()).unwrap();
    let out = dir.join("schema.compiled.json");
    let output = Command::new(env!("CARGO_BIN_EXE_fraiseql-cli"))
        .args([
            "compile",
            input.to_str().unwrap(),
            "--skip-hash",
            "-o",
            out.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "compile failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    out
}

/// Compile `schema` into `dir`, expecting `fraiseql compile` to refuse it: its error output.
fn compile_refused(dir: &Path, schema: &Value) -> String {
    let input = dir.join("schema.json");
    std::fs::write(&input, schema.to_string()).unwrap();
    let out = dir.join("schema.compiled.json");
    let output = Command::new(env!("CARGO_BIN_EXE_fraiseql-cli"))
        .args([
            "compile",
            input.to_str().unwrap(),
            "--skip-hash",
            "-o",
            out.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!output.status.success(), "compile accepted {schema}");
    assert!(!out.exists(), "a refused compile wrote an artifact");
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Run `operation` through `fraiseql query`: the response, whatever its exit code. A request
/// refused before execution prints no response but its error chain on stderr; that comes back
/// as `{"errors": [{"message": <stderr>}]}`.
fn query(compiled: &Path, url: &str, operation: &str, variables: Option<&Value>) -> Value {
    let mut args = vec![
        "query".to_string(),
        operation.to_string(),
        "--schema".to_string(),
        compiled.to_str().unwrap().to_string(),
        "--database".to_string(),
        url.to_string(),
    ];
    if let Some(variables) = variables {
        args.extend(["--variables".to_string(), variables.to_string()]);
    }
    let output = Command::new(env!("CARGO_BIN_EXE_fraiseql-cli")).args(&args).output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    if stdout.trim().is_empty() && !output.status.success() {
        return json!({ "errors": [{ "message": String::from_utf8_lossy(&output.stderr) }] });
    }
    serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!(
            "`fraiseql query` printed no JSON response ({e}):\nstdout: {stdout}\nstderr: {}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

// ── #1586: list item nullability ────────────────────────────────────────────────────

/// `Report.monthlyValues: [Float]` (a month with no data is `null`),
/// `Report.strictValues: [Float!]`, and their nested forms `grid: [[Float]]` and
/// `strictGrid: [[Float!]!]`, over one row holding a `null` in each. The row stores its keys
/// in snake case, as the compiler's default naming convention reads them.
async fn reports(url: &str, dir: &Path) -> std::path::PathBuf {
    execute(
        url,
        &format!(
            "DROP SCHEMA IF EXISTS {SCHEMA} CASCADE;
             CREATE SCHEMA {SCHEMA};
             CREATE TABLE {SCHEMA}.tb_report (id uuid PRIMARY KEY, data jsonb NOT NULL);
             INSERT INTO {SCHEMA}.tb_report VALUES ('00000000-0000-0000-0000-000000001586',
                 '{{\"id\": \"00000000-0000-0000-0000-000000001586\",
                    \"monthly_values\": [12.0, null, 7.5], \"strict_values\": [1.0, null],
                    \"grid\": [[1.0, null], null, [2.5]], \"strict_grid\": [[1.0], [null]]}}');
             CREATE VIEW {SCHEMA}.v_report AS SELECT id, data FROM {SCHEMA}.tb_report;"
        ),
    )
    .await;
    compile(
        dir,
        &json!({
            "types": [{
                "name": "Report",
                "sql_source": format!("{SCHEMA}.v_report"),
                "fields": [
                    { "name": "id", "type": "ID", "nullable": false },
                    { "name": "monthlyValues", "type": "[Float]", "nullable": true },
                    { "name": "strictValues", "type": "[Float!]", "nullable": true },
                    { "name": "grid", "type": "[[Float]]", "nullable": true },
                    { "name": "strictGrid", "type": "[[Float!]!]", "nullable": true }
                ]
            }],
            "queries": [{
                "name": "reports", "return_type": "Report", "returns_list": true,
                "nullable": false, "sql_source": format!("{SCHEMA}.v_report")
            }]
        }),
    )
}

#[tokio::test]
async fn a_list_declared_with_nullable_items_serves_a_null_item() {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping #1586: DATABASE_URL not set");
        return;
    };
    let dir = TempDir::new().unwrap();
    let compiled = reports(&url, dir.path()).await;

    let response = query(&compiled, &url, "{ reports { monthlyValues } }", None);

    assert_eq!(
        response,
        json!({ "data": { "reports": [{ "monthlyValues": [12.0, null, 7.5] }] } }),
        "a null item of a `[Float]` list is a value the field may take"
    );
}

#[tokio::test]
async fn a_list_declared_with_non_null_items_is_nulled_by_a_null_item() {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping #1586: DATABASE_URL not set");
        return;
    };
    let dir = TempDir::new().unwrap();
    let compiled = reports(&url, dir.path()).await;

    let response = query(&compiled, &url, "{ reports { strictValues } }", None);

    assert_eq!(response["data"], json!({ "reports": [{ "strictValues": null }] }));
    assert_eq!(response["errors"][0]["path"], json!(["reports", 0, "strictValues", 1]));
}

#[tokio::test]
async fn the_published_schema_carries_the_declared_item_nullability() {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping #1586: DATABASE_URL not set");
        return;
    };
    let dir = TempDir::new().unwrap();
    let compiled = reports(&url, dir.path()).await;

    let response = query(
        &compiled,
        &url,
        "{ __type(name: \"Report\") { fields { name type { kind ofType { kind name ofType { name } } } } } }",
        None,
    );

    let field = |name: &str| {
        response["data"]["__type"]["fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == name)
            .unwrap_or_else(|| panic!("no field {name}: {response}"))["type"]
            .clone()
    };
    let monthly = field("monthlyValues");
    assert_eq!(
        (&monthly["kind"], &monthly["ofType"]["kind"], &monthly["ofType"]["name"]),
        (&json!("LIST"), &json!("SCALAR"), &json!("Float")),
        "`[Float]`: the items are nullable: {monthly}"
    );
    let strict = field("strictValues");
    assert_eq!(
        (&strict["kind"], &strict["ofType"]["kind"], &strict["ofType"]["ofType"]["name"]),
        (&json!("LIST"), &json!("NON_NULL"), &json!("Float")),
        "`[Float!]`: {strict}"
    );
}

/// A nested list carries its items' nullability at every level, as declared: published,
/// and served (a `null` inner item of `[[Float!]!]` propagates through the non-null inner
/// list and item to the field).
#[tokio::test]
async fn a_nested_list_is_published_and_served_as_declared() {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping #1586: DATABASE_URL not set");
        return;
    };
    let dir = TempDir::new().unwrap();
    let compiled = reports(&url, dir.path()).await;

    let served = query(&compiled, &url, "{ reports { grid strictGrid } }", None);
    let published = query(
        &compiled,
        &url,
        "{ __type(name: \"Report\") { fields { name type { kind name ofType { kind name \
         ofType { kind name ofType { kind name ofType { kind name } } } } } } } }",
        None,
    );

    assert_eq!(
        served["data"],
        json!({ "reports": [{ "grid": [[1.0, null], null, [2.5]], "strictGrid": null }] }),
        "{served}"
    );
    assert_eq!(
        served["errors"][0]["path"],
        json!(["reports", 0, "strictGrid", 1, 0]),
        "{served}"
    );
    let kinds = |name: &str| {
        let field = published["data"]["__type"]["fields"]
            .as_array()
            .unwrap_or_else(|| panic!("{published}"))
            .iter()
            .find(|f| f["name"] == name)
            .unwrap_or_else(|| panic!("no field {name}: {published}"))
            .clone();
        let mut kinds = Vec::new();
        let mut at = &field["type"];
        while !at.is_null() {
            kinds.push(at["name"].as_str().map_or_else(|| at["kind"].to_string(), str::to_string));
            at = &at["ofType"];
        }
        kinds.join(" ")
    };
    assert_eq!(kinds("grid"), r#""LIST" "LIST" Float"#);
    assert_eq!(kinds("strictGrid"), r#""LIST" "NON_NULL" "LIST" "NON_NULL" Float"#);
}

// ── #1580: enum member values ───────────────────────────────────────────────────────

/// `Order.status: OrderStatus` (`PENDING = "pending"`, `SHIPPED = "shipped"`, `LOST` with no
/// value), over rows storing the values, and a mutation whose function stores what it is
/// given. The schema is what the Python SDK exports for those declarations.
async fn orders(url: &str, dir: &Path) -> std::path::PathBuf {
    execute(
        url,
        &format!(
            "DROP SCHEMA IF EXISTS {SCHEMA} CASCADE;
             CREATE SCHEMA {SCHEMA};
             CREATE SCHEMA IF NOT EXISTS app;
             DO $$ BEGIN CREATE TYPE app.mutation_error_class AS ENUM ('validation','conflict',
             'not_found','unauthorized','forbidden','internal','transaction_failed','timeout',
             'rate_limited','service_unavailable'); EXCEPTION WHEN duplicate_object THEN NULL; END $$;
             DO $$ BEGIN CREATE TYPE app.mutation_response AS (succeeded BOOLEAN, state_changed
             BOOLEAN, error_class app.mutation_error_class, status_detail TEXT, http_status
             SMALLINT, message TEXT, entity_id UUID, entity_type TEXT, entity JSONB,
             updated_fields TEXT[], cascade JSONB, error_detail JSONB, metadata JSONB);
             EXCEPTION WHEN duplicate_object THEN NULL; END $$;
             CREATE TABLE {SCHEMA}.tb_order (id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
                 status text);
             INSERT INTO {SCHEMA}.tb_order VALUES
                 ('00000000-0000-0000-0000-000000000001', 'shipped'),
                 ('00000000-0000-0000-0000-000000000002', 'pending'),
                 ('00000000-0000-0000-0000-000000000003', 'LOST');
             CREATE VIEW {SCHEMA}.v_order AS SELECT id,
                 jsonb_build_object('id', id, 'status', status) AS data FROM {SCHEMA}.tb_order;
             CREATE FUNCTION {SCHEMA}.fn_record_status(p_status text)
               RETURNS app.mutation_response LANGUAGE plpgsql AS $$
               DECLARE v app.mutation_response; new_id uuid; BEGIN
                 INSERT INTO {SCHEMA}.tb_order (status) VALUES (p_status) RETURNING id INTO new_id;
                 v.succeeded := true; v.state_changed := true; v.entity_type := 'Order';
                 v.entity_id := new_id;
                 v.entity := jsonb_build_object('id', new_id, 'status', p_status);
                 RETURN v; END; $$;"
        ),
    )
    .await;
    compile(
        dir,
        &json!({
            "enums": [{
                "name": "OrderStatus",
                "values": [
                    { "name": "PENDING", "value": "pending" },
                    { "name": "SHIPPED", "value": "shipped" },
                    { "name": "LOST" }
                ]
            }],
            "types": [{
                "name": "Order",
                "sql_source": format!("{SCHEMA}.v_order"),
                "fields": [
                    { "name": "id", "type": "ID", "nullable": false },
                    { "name": "status", "type": "OrderStatus", "nullable": true }
                ]
            }],
            "queries": [{
                "name": "orders", "return_type": "Order", "returns_list": true,
                "nullable": false, "sql_source": format!("{SCHEMA}.v_order")
            }],
            "mutations": [{
                "name": "recordStatus", "return_type": "Order", "returns_list": false,
                "nullable": false, "sql_source": format!("{SCHEMA}.fn_record_status"),
                "operation": "CREATE",
                "arguments": [{ "name": "status", "type": "OrderStatus", "nullable": false }]
            }]
        }),
    )
}

/// The ids `{ orders(where: …) { id } }` answers, in id order.
fn ids(response: &Value) -> Vec<String> {
    let mut ids: Vec<String> = response["data"]["orders"]
        .as_array()
        .unwrap_or_else(|| panic!("{response}"))
        .iter()
        .map(|o| o["id"].as_str().unwrap()[35..].to_string())
        .collect();
    ids.sort();
    ids
}

#[tokio::test]
async fn a_valued_enum_member_filters_the_rows_storing_its_value() {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping #1580: DATABASE_URL not set");
        return;
    };
    let dir = TempDir::new().unwrap();
    let compiled = orders(&url, dir.path()).await;

    let eq = query(&compiled, &url, "{ orders(where: {status: {eq: SHIPPED}}) { id } }", None);
    let within = query(
        &compiled,
        &url,
        "{ orders(where: {status: {in: [PENDING, LOST]}}) { id } }",
        None,
    );
    let variable = query(
        &compiled,
        &url,
        "query($w: OrderWhereInput) { orders(where: $w) { id } }",
        Some(&json!({ "w": { "status": { "eq": "SHIPPED" } } })),
    );

    assert_eq!(ids(&eq), ["1"], "{eq}");
    assert_eq!(ids(&within), ["2", "3"], "a member with no value is stored as its name");
    assert_eq!(ids(&variable), ["1"], "{variable}");
}

#[tokio::test]
async fn a_stored_enum_value_is_served_as_its_member_name() {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping #1580: DATABASE_URL not set");
        return;
    };
    let dir = TempDir::new().unwrap();
    let compiled = orders(&url, dir.path()).await;

    let response = query(&compiled, &url, "{ orders { id status } }", None);

    let mut served: Vec<(String, Value)> = response["data"]["orders"]
        .as_array()
        .unwrap_or_else(|| panic!("{response}"))
        .iter()
        .map(|o| (o["id"].as_str().unwrap()[35..].to_string(), o["status"].clone()))
        .collect();
    served.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        served,
        [
            ("1".to_string(), json!("SHIPPED")),
            ("2".to_string(), json!("PENDING")),
            ("3".to_string(), json!("LOST")),
        ],
        "{response}"
    );
}

#[tokio::test]
async fn a_valued_enum_member_reaches_the_function_as_its_value() {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping #1580: DATABASE_URL not set");
        return;
    };
    let dir = TempDir::new().unwrap();
    let compiled = orders(&url, dir.path()).await;

    let response =
        query(&compiled, &url, "mutation { recordStatus(status: SHIPPED) { status } }", None);

    assert_eq!(response["data"]["recordStatus"]["status"], json!("SHIPPED"), "{response}");
    let (client, conn) = tokio_postgres::connect(&url, NoTls).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let stored: Vec<String> = client
        .query(&format!("SELECT status FROM {SCHEMA}.tb_order ORDER BY status"), &[])
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(stored, ["LOST", "pending", "shipped", "shipped"], "the function got `shipped`");
}

// ── #1547: a list argument binds to an array parameter ──────────────────────────────

/// `tag(labels: [String!]!, scores: [Float!]!)` over a function taking `text[]` and
/// `float8[]`, which stores what it is given.
async fn taggings(url: &str, dir: &Path) -> std::path::PathBuf {
    execute(
        url,
        &format!(
            "DROP SCHEMA IF EXISTS {SCHEMA} CASCADE;
             CREATE SCHEMA {SCHEMA};
             CREATE SCHEMA IF NOT EXISTS app;
             DO $$ BEGIN CREATE TYPE app.mutation_error_class AS ENUM ('validation','conflict',
             'not_found','unauthorized','forbidden','internal','transaction_failed','timeout',
             'rate_limited','service_unavailable'); EXCEPTION WHEN duplicate_object THEN NULL; END $$;
             DO $$ BEGIN CREATE TYPE app.mutation_response AS (succeeded BOOLEAN, state_changed
             BOOLEAN, error_class app.mutation_error_class, status_detail TEXT, http_status
             SMALLINT, message TEXT, entity_id UUID, entity_type TEXT, entity JSONB,
             updated_fields TEXT[], cascade JSONB, error_detail JSONB, metadata JSONB);
             EXCEPTION WHEN duplicate_object THEN NULL; END $$;
             CREATE TABLE {SCHEMA}.tb_tagging (id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
                 labels text[], scores float8[]);
             CREATE VIEW {SCHEMA}.v_tagging AS SELECT id, jsonb_build_object('id', id,
                 'labels', labels, 'scores', scores) AS data FROM {SCHEMA}.tb_tagging;
             CREATE FUNCTION {SCHEMA}.fn_tag(p_labels text[], p_scores float8[])
               RETURNS app.mutation_response LANGUAGE plpgsql AS $$
               DECLARE v app.mutation_response; new_id uuid; BEGIN
                 INSERT INTO {SCHEMA}.tb_tagging (labels, scores) VALUES (p_labels, p_scores)
                   RETURNING id INTO new_id;
                 v.succeeded := true; v.state_changed := true; v.entity_type := 'Tagging';
                 v.entity_id := new_id;
                 v.entity := jsonb_build_object('id', new_id, 'labels', p_labels,
                                                'scores', p_scores);
                 RETURN v; END; $$;"
        ),
    )
    .await;
    compile(
        dir,
        &json!({
            "types": [{
                "name": "Tagging",
                "sql_source": format!("{SCHEMA}.v_tagging"),
                "fields": [
                    { "name": "id", "type": "ID", "nullable": false },
                    { "name": "labels", "type": "[String!]", "nullable": false },
                    { "name": "scores", "type": "[Float!]", "nullable": false }
                ]
            }],
            "queries": [{
                "name": "taggings", "return_type": "Tagging", "returns_list": true,
                "nullable": false, "sql_source": format!("{SCHEMA}.v_tagging")
            }],
            "mutations": [{
                "name": "tag", "return_type": "Tagging", "returns_list": false,
                "nullable": false, "sql_source": format!("{SCHEMA}.fn_tag"),
                "operation": "CREATE",
                "arguments": [
                    { "name": "labels", "type": "[String!]", "nullable": false },
                    { "name": "scores", "type": "[Float!]", "nullable": false }
                ]
            }]
        }),
    )
}

#[tokio::test]
async fn a_list_argument_reaches_an_array_parameter() {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping #1547: DATABASE_URL not set");
        return;
    };
    let dir = TempDir::new().unwrap();
    let compiled = taggings(&url, dir.path()).await;

    let inline = query(
        &compiled,
        &url,
        r#"mutation { tag(labels: ["a,b", "say \"hi\""], scores: [1.5, 2.5]) { labels scores } }"#,
        None,
    );
    let variables = query(
        &compiled,
        &url,
        "mutation($l: [String!]!, $s: [Float!]!) { tag(labels: $l, scores: $s) { labels } }",
        Some(&json!({ "l": ["{x}", "NULL"], "s": [] })),
    );

    assert_eq!(inline["data"]["tag"]["labels"], json!(["a,b", "say \"hi\""]), "{inline}");
    assert_eq!(variables["data"]["tag"]["labels"], json!(["{x}", "NULL"]), "{variables}");
    let (client, conn) = tokio_postgres::connect(&url, NoTls).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let stored: Vec<(Vec<String>, Vec<f64>)> = client
        .query(&format!("SELECT labels, scores FROM {SCHEMA}.tb_tagging ORDER BY labels"), &[])
        .await
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();
    assert_eq!(
        stored,
        [
            (vec!["a,b".to_string(), "say \"hi\"".to_string()], vec![1.5, 2.5]),
            (vec!["{x}".to_string(), "NULL".to_string()], vec![]),
        ]
    );
}

// ── #1580: an enum member stores the value its language gives it, a string or an integer ──

/// `Task.priority: Priority` (`LOW = 1`, `MID = 2`, `HIGH = 3`, as the Python SDK exports a
/// `class Priority(Enum)`), over rows storing the integers, one of them 7, which is no
/// member's; and a mutation whose function takes the `int` column it writes.
async fn tasks(url: &str, dir: &Path) -> std::path::PathBuf {
    execute(
        url,
        &format!(
            "DROP SCHEMA IF EXISTS {SCHEMA} CASCADE;
             CREATE SCHEMA {SCHEMA};
             CREATE SCHEMA IF NOT EXISTS app;
             DO $$ BEGIN CREATE TYPE app.mutation_error_class AS ENUM ('validation','conflict',
             'not_found','unauthorized','forbidden','internal','transaction_failed','timeout',
             'rate_limited','service_unavailable'); EXCEPTION WHEN duplicate_object THEN NULL; END $$;
             DO $$ BEGIN CREATE TYPE app.mutation_response AS (succeeded BOOLEAN, state_changed
             BOOLEAN, error_class app.mutation_error_class, status_detail TEXT, http_status
             SMALLINT, message TEXT, entity_id UUID, entity_type TEXT, entity JSONB,
             updated_fields TEXT[], cascade JSONB, error_detail JSONB, metadata JSONB);
             EXCEPTION WHEN duplicate_object THEN NULL; END $$;
             CREATE TABLE {SCHEMA}.tb_task (id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
                 priority int);
             INSERT INTO {SCHEMA}.tb_task VALUES
                 ('00000000-0000-0000-0000-000000000001', 1),
                 ('00000000-0000-0000-0000-000000000002', 3),
                 ('00000000-0000-0000-0000-000000000003', 7);
             CREATE VIEW {SCHEMA}.v_task AS SELECT id,
                 jsonb_build_object('id', id, 'priority', priority) AS data FROM {SCHEMA}.tb_task;
             CREATE FUNCTION {SCHEMA}.fn_record_priority(p_priority int)
               RETURNS app.mutation_response LANGUAGE plpgsql AS $$
               DECLARE v app.mutation_response; new_id uuid; BEGIN
                 INSERT INTO {SCHEMA}.tb_task (priority) VALUES (p_priority) RETURNING id INTO new_id;
                 v.succeeded := true; v.state_changed := true; v.entity_type := 'Task';
                 v.entity_id := new_id;
                 v.entity := jsonb_build_object('id', new_id, 'priority', p_priority);
                 RETURN v; END; $$;
             CREATE TABLE {SCHEMA}.tb_task_doc (id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
                 priority jsonb);
             CREATE FUNCTION {SCHEMA}.fn_record_priority_doc(p_priority jsonb)
               RETURNS app.mutation_response LANGUAGE plpgsql AS $$
               DECLARE v app.mutation_response; new_id uuid; BEGIN
                 INSERT INTO {SCHEMA}.tb_task_doc (priority) VALUES (p_priority)
                   RETURNING id INTO new_id;
                 v.succeeded := true; v.state_changed := true; v.entity_type := 'Task';
                 v.entity_id := new_id;
                 v.entity := jsonb_build_object('id', new_id, 'priority', p_priority);
                 RETURN v; END; $$;"
        ),
    )
    .await;
    compile(
        dir,
        &json!({
            "enums": [{
                "name": "Priority",
                "values": [
                    { "name": "LOW", "value": 1 },
                    { "name": "MID", "value": 2 },
                    { "name": "HIGH", "value": 3 }
                ]
            }],
            "types": [{
                "name": "Task",
                "sql_source": format!("{SCHEMA}.v_task"),
                "fields": [
                    { "name": "id", "type": "ID", "nullable": false },
                    { "name": "priority", "type": "Priority", "nullable": true }
                ]
            }],
            "queries": [{
                "name": "tasks", "return_type": "Task", "returns_list": true,
                "nullable": false, "sql_source": format!("{SCHEMA}.v_task")
            }],
            "mutations": [{
                "name": "recordPriority", "return_type": "Task", "returns_list": false,
                "nullable": false, "sql_source": format!("{SCHEMA}.fn_record_priority"),
                "operation": "CREATE",
                "arguments": [{ "name": "priority", "type": "Priority", "nullable": false }]
            }, {
                "name": "recordPriorityDoc", "return_type": "Task", "returns_list": false,
                "nullable": false, "sql_source": format!("{SCHEMA}.fn_record_priority_doc"),
                "operation": "CREATE",
                "arguments": [{ "name": "priority", "type": "Priority", "nullable": false }]
            }]
        }),
    )
}

#[tokio::test]
async fn an_integer_valued_enum_is_filtered_written_and_served_by_its_names() {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping #1580: DATABASE_URL not set");
        return;
    };
    let dir = TempDir::new().unwrap();
    let compiled = tasks(&url, dir.path()).await;

    let high = query(&compiled, &url, "{ tasks(where: {priority: {eq: HIGH}}) { id } }", None);
    let low_or_high = query(
        &compiled,
        &url,
        "query($w: TaskWhereInput) { tasks(where: $w) { id } }",
        Some(&json!({ "w": { "priority": { "in": ["LOW", "HIGH"] } } })),
    );
    let written =
        query(&compiled, &url, "mutation { recordPriority(priority: MID) { priority } }", None);

    let ids = |response: &Value| {
        let mut ids: Vec<String> = response["data"]["tasks"]
            .as_array()
            .unwrap_or_else(|| panic!("{response}"))
            .iter()
            .map(|t| t["id"].as_str().unwrap()[35..].to_string())
            .collect();
        ids.sort();
        ids
    };
    assert_eq!(ids(&high), ["2"], "{high}");
    assert_eq!(ids(&low_or_high), ["1", "2"], "{low_or_high}");
    assert_eq!(written["data"]["recordPriority"]["priority"], json!("MID"), "{written}");
    let (client, conn) = tokio_postgres::connect(&url, NoTls).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let stored: Vec<i32> = client
        .query(&format!("SELECT priority FROM {SCHEMA}.tb_task ORDER BY priority"), &[])
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(stored, [1, 2, 3, 7], "the function got the integer 2");

    // A `jsonb` parameter stores the JSON it is given: the integer, which completion
    // serves back as its member (a string "2" would be no member's).
    let doc = query(
        &compiled,
        &url,
        "mutation { recordPriorityDoc(priority: MID) { priority } }",
        None,
    );
    assert_eq!(doc["data"]["recordPriorityDoc"]["priority"], json!("MID"), "{doc}");
    let kinds: Vec<String> = client
        .query(&format!("SELECT jsonb_typeof(priority) FROM {SCHEMA}.tb_task_doc"), &[])
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(kinds, ["number"]);
}

/// GraphQL § 3.9 result coercion: a value that is no member's is a field error, never served
/// raw. The error names the value, the enum and how its members are stored.
#[tokio::test]
async fn a_stored_value_that_is_no_members_is_a_field_error() {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping #1580: DATABASE_URL not set");
        return;
    };
    let dir = TempDir::new().unwrap();
    let compiled = tasks(&url, dir.path()).await;

    let response = query(&compiled, &url, "{ tasks { id priority } }", None);

    let mut served: Vec<(String, Value)> = response["data"]["tasks"]
        .as_array()
        .unwrap_or_else(|| panic!("{response}"))
        .iter()
        .map(|t| (t["id"].as_str().unwrap()[35..].to_string(), t["priority"].clone()))
        .collect();
    served.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        served,
        [
            ("1".to_string(), json!("LOW")),
            ("2".to_string(), json!("HIGH")),
            ("3".to_string(), Value::Null),
        ],
        "{response}"
    );
    let error = &response["errors"][0];
    let message = error["message"].as_str().unwrap_or_default();
    assert!(
        !message.contains('7') && message.contains("Priority") && message.contains("LOW = 1"),
        "{response}"
    );
    assert_eq!(error["path"][2], json!("priority"), "{response}");
}

// ── #1614: a null item at a `[T!]` position is refused, a `[T]` position takes it ──────

/// Three `Label` rows (`first`, `second`, `third`), and two mutations over one function that
/// stores the `text[]` it is given and accepts a `NULL` element: `label(names: [String!]!)` and
/// `labelLoosely(names: [String])`. Only the declaration can refuse a null item, so a refusal is
/// ours and not the database's.
async fn labels(url: &str, dir: &Path) -> std::path::PathBuf {
    execute(
        url,
        &format!(
            "DROP SCHEMA IF EXISTS {SCHEMA} CASCADE;
             CREATE SCHEMA {SCHEMA};
             CREATE SCHEMA IF NOT EXISTS app;
             DO $$ BEGIN CREATE TYPE app.mutation_error_class AS ENUM ('validation','conflict',
             'not_found','unauthorized','forbidden','internal','transaction_failed','timeout',
             'rate_limited','service_unavailable'); EXCEPTION WHEN duplicate_object THEN NULL; END $$;
             DO $$ BEGIN CREATE TYPE app.mutation_response AS (succeeded BOOLEAN, state_changed
             BOOLEAN, error_class app.mutation_error_class, status_detail TEXT, http_status
             SMALLINT, message TEXT, entity_id UUID, entity_type TEXT, entity JSONB,
             updated_fields TEXT[], cascade JSONB, error_detail JSONB, metadata JSONB);
             EXCEPTION WHEN duplicate_object THEN NULL; END $$;
             CREATE TABLE {SCHEMA}.tb_label (id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
                 name text, names text[]);
             INSERT INTO {SCHEMA}.tb_label (name) VALUES ('first'), ('second'), ('third');
             CREATE VIEW {SCHEMA}.v_label AS SELECT id, jsonb_build_object('id', id,
                 'name', name, 'names', names) AS data FROM {SCHEMA}.tb_label;
             CREATE FUNCTION {SCHEMA}.fn_label(p_names text[])
               RETURNS app.mutation_response LANGUAGE plpgsql AS $$
               DECLARE v app.mutation_response; new_id uuid; BEGIN
                 INSERT INTO {SCHEMA}.tb_label (name, names) VALUES ('stored', p_names)
                   RETURNING id INTO new_id;
                 v.succeeded := true; v.state_changed := true; v.entity_type := 'Label';
                 v.entity_id := new_id;
                 v.entity := jsonb_build_object('id', new_id, 'name', 'stored', 'names', p_names);
                 RETURN v; END; $$;"
        ),
    )
    .await;
    let mutation = |name: &str, names_type: &str, nullable: bool| {
        json!({
            "name": name, "return_type": "Label", "returns_list": false,
            "nullable": false, "sql_source": format!("{SCHEMA}.fn_label"),
            "operation": "CREATE",
            "arguments": [{ "name": "names", "type": names_type, "nullable": nullable }]
        })
    };
    compile(
        dir,
        &json!({
            "types": [{
                "name": "Label",
                "sql_source": format!("{SCHEMA}.v_label"),
                "fields": [
                    { "name": "id", "type": "ID", "nullable": false },
                    { "name": "name", "type": "String", "nullable": true },
                    { "name": "names", "type": "[String]", "nullable": true }
                ]
            }],
            "queries": [{
                "name": "labels", "return_type": "Label", "returns_list": true,
                "nullable": false, "sql_source": format!("{SCHEMA}.v_label")
            }],
            "mutations": [
                mutation("label", "[String!]", false),
                mutation("labelLoosely", "[String]", true)
            ]
        }),
    )
}

/// How many rows the function stored: a refused request must have stored none.
async fn stored_labels(url: &str) -> i64 {
    let (client, conn) = tokio_postgres::connect(url, NoTls).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    client
        .query_one(&format!("SELECT count(*) FROM {SCHEMA}.tb_label WHERE name = 'stored'"), &[])
        .await
        .unwrap()
        .get(0)
}

/// The refusal names the argument and the item: `names[0]`, before the function is called.
fn assert_refused_null_item(response: &Value, path: &str) {
    assert!(response["data"].is_null() || response.get("data").is_none(), "{response}");
    let message = response["errors"][0]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains(path) && message.contains("null"),
        "expected a refusal naming `{path}` and the null: {response}"
    );
}

#[tokio::test]
async fn a_null_item_at_a_non_null_list_argument_is_refused_before_the_function() {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping #1614: DATABASE_URL not set");
        return;
    };
    let dir = TempDir::new().unwrap();
    let compiled = labels(&url, dir.path()).await;

    let literal = query(&compiled, &url, r#"mutation { label(names: [null, "a"]) { id } }"#, None);
    let variable = query(
        &compiled,
        &url,
        "mutation($n: [String!]!) { label(names: $n) { id } }",
        Some(&json!({ "n": ["a", null] })),
    );
    // Declared with nullable items, the variable is refused for the document alone (§ 5.8.5).
    let declared_nullable = query(
        &compiled,
        &url,
        "mutation($n: [String]!) { label(names: $n) { id } }",
        Some(&json!({ "n": ["a"] })),
    );

    assert_refused_null_item(&literal, "names[0]");
    // The value of a variable declared `[String!]!` is refused as the variable's (§ 6.1.2).
    assert_refused_null_item(&variable, "Variable `$n` at `[1]`");
    let message = declared_nullable["errors"][0]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains(
            "Variable `$n` is declared as `[String]!` but is used for argument `names` on \
             Mutation.label, which has type `[String!]!`"
        ),
        "{declared_nullable}"
    );
    assert_eq!(stored_labels(&url).await, 0, "the function must not have been called");
}

#[tokio::test]
async fn a_null_item_at_a_nullable_item_list_argument_reaches_the_function() {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping #1614: DATABASE_URL not set");
        return;
    };
    let dir = TempDir::new().unwrap();
    let compiled = labels(&url, dir.path()).await;

    let response = query(
        &compiled,
        &url,
        r#"mutation { labelLoosely(names: [null, "a"]) { names } }"#,
        None,
    );

    assert_eq!(response["data"]["labelLoosely"]["names"], json!([null, "a"]), "{response}");
    assert_eq!(stored_labels(&url).await, 1);
}

/// A filter operand list is `[T!]` (`in`, `nin`). `NOT IN (NULL, 'first')` is never true in
/// SQL, so a null item answered every `nin` with no rows at all.
#[tokio::test]
async fn a_null_item_in_a_filter_operand_list_is_refused() {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping #1614: DATABASE_URL not set");
        return;
    };
    let dir = TempDir::new().unwrap();
    let compiled = labels(&url, dir.path()).await;

    let literal = query(
        &compiled,
        &url,
        r#"{ labels(where: {name: {nin: [null, "first"]}}) { name } }"#,
        None,
    );
    let nested_variable = query(
        &compiled,
        &url,
        "query($n: [String!]) { labels(where: {name: {nin: $n}}) { name } }",
        Some(&json!({ "n": ["first", null] })),
    );
    // Declared with nullable items, the variable is refused for the document alone (§ 5.8.5),
    // whatever it carries.
    let declared_nullable = query(
        &compiled,
        &url,
        "query($n: [String]) { labels(where: {name: {nin: $n}}) { name } }",
        Some(&json!({ "n": ["first"] })),
    );
    let whole_variable = query(
        &compiled,
        &url,
        "query($w: LabelWhereInput) { labels(where: $w) { name } }",
        Some(&json!({ "w": { "name": { "nin": [null] } } })),
    );
    let served =
        query(&compiled, &url, r#"{ labels(where: {name: {nin: ["first"]}}) { name } }"#, None);

    assert_refused_null_item(&literal, "nin[0]");
    // The value of a variable declared `[String!]` is refused as the variable's (§ 6.1.2).
    assert_refused_null_item(&nested_variable, "Variable `$n` at `[1]`");
    let message = declared_nullable["errors"][0]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains(
            "Variable `$n` is declared as `[String]` but is used at `where.name.nin` on \
             Query.labels, which has type `[String!]`"
        ),
        "{declared_nullable}"
    );
    assert_refused_null_item(&whole_variable, "nin[0]");
    let mut names: Vec<&str> = served["data"]["labels"]
        .as_array()
        .unwrap_or_else(|| panic!("{served}"))
        .iter()
        .map(|l| l["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["second", "third"], "{served}");
}

// ── #1610: an enum operand passed as a variable inside an inline `where:` ──────────────

/// A variable nested in an inline literal is adjudicated against its own declaration, as a
/// whole-argument variable is. The literal walk read the nested `{"$var": "s"}` marker as an
/// object written at an enum position and refused the request.
#[tokio::test]
async fn an_enum_operand_passed_as_a_nested_variable_filters_the_rows() {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping #1610: DATABASE_URL not set");
        return;
    };
    let dir = TempDir::new().unwrap();
    let compiled = orders(&url, dir.path()).await;

    let eq = query(
        &compiled,
        &url,
        "query($s: OrderStatus) { orders(where: {status: {eq: $s}}) { id } }",
        Some(&json!({ "s": "SHIPPED" })),
    );
    let in_list = query(
        &compiled,
        &url,
        "query($s: OrderStatus!) { orders(where: {status: {in: [PENDING, $s]}}) { id } }",
        Some(&json!({ "s": "LOST" })),
    );
    let not_a_member = query(
        &compiled,
        &url,
        "query($s: OrderStatus) { orders(where: {status: {eq: $s}}) { id } }",
        Some(&json!({ "s": "BANANA" })),
    );

    assert_eq!(ids(&eq), ["1"], "{eq}");
    assert_eq!(ids(&in_list), ["2", "3"], "{in_list}");
    let message = not_a_member["errors"][0]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("$s") && message.contains("OrderStatus"),
        "a value no member names is refused, naming the variable: {not_a_member}"
    );
}

// ── The document column a query reads ──────────────────────────────────────────────

/// One note row, `{ id, body }`, exposed by `v_note` as `data` and by `v_note_payload` as
/// `payload`; and the schema of `notes` over `view`, declaring `jsonb_column` when given.
async fn notes(url: &str, view: &str, jsonb_column: Option<&str>) -> Value {
    execute(
        url,
        &format!(
            "DROP SCHEMA IF EXISTS {SCHEMA} CASCADE;
             CREATE SCHEMA {SCHEMA};
             CREATE TABLE {SCHEMA}.tb_note (id uuid PRIMARY KEY, body text NOT NULL);
             INSERT INTO {SCHEMA}.tb_note
                 VALUES ('00000000-0000-0000-0000-000000002541', 'hello');
             CREATE VIEW {SCHEMA}.v_note AS
                 SELECT id, jsonb_build_object('id', id, 'body', body) AS data
                 FROM {SCHEMA}.tb_note;
             CREATE VIEW {SCHEMA}.v_note_payload AS
                 SELECT id, jsonb_build_object('id', id, 'body', body) AS payload
                 FROM {SCHEMA}.tb_note;"
        ),
    )
    .await;
    let mut query = json!({
        "name": "notes", "return_type": "Note", "returns_list": true,
        "nullable": false, "sql_source": format!("{SCHEMA}.{view}")
    });
    if let Some(column) = jsonb_column {
        query["jsonb_column"] = json!(column);
    }
    json!({
        "types": [{
            "name": "Note",
            "sql_source": format!("{SCHEMA}.{view}"),
            "fields": [
                { "name": "id", "type": "ID", "nullable": false },
                { "name": "body", "type": "String", "nullable": false }
            ]
        }],
        "queries": [query]
    })
}

#[tokio::test]
async fn a_query_declaring_the_data_column_serves_its_rows() {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping the document column: DATABASE_URL not set");
        return;
    };
    let dir = TempDir::new().unwrap();
    let compiled = compile(dir.path(), &notes(&url, "v_note", Some("data")).await);

    let response = query(&compiled, &url, "{ notes { id body } }", None);

    assert_eq!(
        response,
        json!({ "data": { "notes": [{
            "id": "00000000-0000-0000-0000-000000002541", "body": "hello"
        }] } })
    );
}

/// A query naming its view's `payload` column is refused at compile. The refusal stands for
/// what the artifact would do: the same query compiled with that column read through the
/// runtime, which reads `data`, fails on its first read.
#[tokio::test]
async fn a_query_declaring_another_document_column_is_refused_for_the_read_it_would_fail() {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping the document column: DATABASE_URL not set");
        return;
    };
    let dir = TempDir::new().unwrap();
    let schema = notes(&url, "v_note_payload", Some("payload")).await;

    let refusal = compile_refused(dir.path(), &schema);
    assert!(refusal.contains("Query 'notes': jsonb_column = 'payload'"), "{refusal}");
    assert!(refusal.contains("payload AS data"), "{refusal}");

    let mut readable = schema;
    readable["queries"][0]["jsonb_column"] = json!("data");
    let compiled = compile(dir.path(), &readable);
    let mut artifact: Value =
        serde_json::from_str(&std::fs::read_to_string(&compiled).unwrap()).unwrap();
    artifact["queries"][0]["jsonb_column"] = json!("payload");
    std::fs::write(&compiled, artifact.to_string()).unwrap();

    let response = query(&compiled, &url, "{ notes { id body } }", None);
    let errors = response["errors"].to_string();
    assert!(errors.contains(r#"column \"data\" does not exist"#), "{response}");
}
