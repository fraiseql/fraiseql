#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable

//! A fact table's JSONB dimensions are readable only at the paths it declares.
//!
//! `dimensions.paths` is the published contract of a fact table's JSONB column: the aggregate
//! row type lists those paths and nothing else. Every reader of a dimension — `groupBy`, a
//! window's select, partition and function keys, and `where` on both roots — resolves the
//! name the request gives through that declaration, reads it at its declared location, and
//! refuses a name no path declares. A table that declares none serves its measures only.
//!
//! Each row also carries a top-level `deep` key that disagrees with the declared `deep` path
//! (`data->'nest'->>'inner'`), so a reader that falls back to `data->>'<name>'` returns a
//! visibly wrong value instead of a plausible one.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** creates its own `tf_ddim` table once per binary, reads it only.

mod common;

use std::sync::Arc;

use fraiseql_core::{
    compiler::fact_table::FactTableMetadata,
    db::{DatabaseAdapter, postgres::PostgresAdapter},
    runtime::Executor,
    schema::{CompiledSchema, FieldDefinition, FieldType, TypeDefinition},
    security::SecurityContext,
};
use serde_json::{Value, json};
use tokio::sync::OnceCell;

const TABLE: &str = "tf_ddim";

/// The table's shape as each schema declares it.
#[derive(Clone, Copy)]
enum Shape {
    /// No dimension path declared, no type: measures only.
    MeasuresOnly,
    /// `region` and `deep` declared, no type.
    Declared,
    /// `region` and `deep` declared, read as the type `Ddim`.
    Linked,
}

static PROVISIONED: OnceCell<String> = OnceCell::const_new();

/// Two rows: `nest.inner` is the same on both, the top-level `deep` decoy differs.
async fn url() -> String {
    PROVISIONED
        .get_or_init(|| async {
            let url = common::testcontainer::get_test_container().await.connection_string();
            let adapter = PostgresAdapter::new(&url).await.unwrap();
            for ddl in [
                format!("DROP TABLE IF EXISTS {TABLE}"),
                format!("CREATE TABLE {TABLE} (qty bigint NOT NULL, data jsonb NOT NULL)"),
                format!(
                    "INSERT INTO {TABLE} (qty, data) VALUES \
                     (5, '{{\"region\": \"r1\", \"nest\": {{\"inner\": \"NEST-A\"}}, \
                          \"deep\": \"DECOY-1\", \"unlisted\": \"UNLISTED-1\"}}'), \
                     (7, '{{\"region\": \"r2\", \"nest\": {{\"inner\": \"NEST-A\"}}, \
                          \"deep\": \"DECOY-2\", \"unlisted\": \"UNLISTED-2\"}}')"
                ),
            ] {
                adapter.execute_raw_query(&ddl).await.unwrap();
            }
            url
        })
        .await
        .clone()
}

fn metadata(shape: Shape) -> FactTableMetadata {
    let paths = match shape {
        Shape::MeasuresOnly => json!([]),
        Shape::Declared | Shape::Linked => json!([
            {"name": "region", "json_path": "data->>'region'", "data_type": "text"},
            {"name": "deep", "json_path": "data->'nest'->>'inner'", "data_type": "text"},
        ]),
    };
    let mut table = json!({
        "table_name": TABLE,
        "measures": [{"name": "qty", "sql_type": "BigInt", "nullable": false}],
        "dimensions": {"name": "data", "paths": paths},
        "denormalized_filters": []
    });
    if matches!(shape, Shape::Linked) {
        table["type_name"] = json!("Ddim");
    }
    serde_json::from_value(table).unwrap()
}

fn schema(shape: Shape) -> CompiledSchema {
    let mut schema = CompiledSchema::new();
    if matches!(shape, Shape::Linked) {
        schema.types.push(TypeDefinition {
            fields: vec![
                FieldDefinition::new("qty", FieldType::Int),
                FieldDefinition::new("region", FieldType::String),
                FieldDefinition::new("deep", FieldType::String),
            ],
            ..TypeDefinition::new("Ddim", "v_ddim")
        });
    }
    schema.add_fact_table(TABLE.to_string(), metadata(shape));
    schema.build_indexes();
    schema
}

fn principal() -> SecurityContext {
    SecurityContext {
        user_id:          "analyst".into(),
        roles:            vec![],
        tenant_id:        None,
        scopes:           vec![],
        attributes:       std::collections::HashMap::new(),
        request_id:       "fact-table-declared-dimensions".to_string(),
        ip_address:       None,
        authenticated_at: fraiseql_time::Timestamp::now(),
        expires_at:       fraiseql_time::Timestamp::now()
            + fraiseql_time::jiff::SignedDuration::from_hours(1),
        issuer:           None,
        audience:         None,
        email:            None,
        display_name:     None,
    }
}

/// `query` against the table as `shape` declares it: the data, or the error's text.
async fn run(shape: Shape, query: &str) -> Result<Value, String> {
    let adapter = Arc::new(PostgresAdapter::new(&url().await).await.unwrap());
    let executor = Executor::new(schema(shape), adapter);
    executor
        .execute_with_security(
            query,
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(principal().clone()),
        )
        .await
        .map(|response| response["data"].clone())
        .map_err(|e| e.to_string())
}

async fn served(shape: Shape, query: &str) -> Value {
    run(shape, query).await.unwrap_or_else(|e| panic!("{query}\nrefused: {e}"))
}

async fn refused_as_undeclared(shape: Shape, query: &str) {
    match run(shape, query).await {
        Ok(data) => panic!("{query}\nserved an undeclared key: {data}"),
        Err(e) => assert!(
            e.contains("declare it under dimensions.paths"),
            "{query}\nrefused, but not as an undeclared dimension: {e}"
        ),
    }
}

fn window_column(data: &Value, alias: &str) -> Vec<Value> {
    data["ddim_window"]
        .as_array()
        .unwrap_or_else(|| panic!("no window rows in {data}"))
        .iter()
        .map(|row| row[alias].clone())
        .collect()
}

// ── A table that declares no dimension path serves its measures only ──

#[tokio::test]
async fn a_table_declaring_no_path_groups_by_no_jsonb_key() {
    refused_as_undeclared(
        Shape::MeasuresOnly,
        "{ ddim_aggregate(groupBy: {unlisted: true}, aggregates: [{count: true}]) { count } }",
    )
    .await;
}

#[tokio::test]
async fn a_table_declaring_no_path_selects_no_jsonb_key_in_a_window() {
    refused_as_undeclared(
        Shape::MeasuresOnly,
        r#"{ ddim_window(select: [{type: "dimension", path: "unlisted", alias: "s"}]) }"#,
    )
    .await;
}

#[tokio::test]
async fn a_table_declaring_no_path_partitions_by_no_jsonb_key() {
    refused_as_undeclared(
        Shape::MeasuresOnly,
        r#"{ ddim_window(select: [{type: "measure", name: "qty", alias: "q"}],
              windows: [{function: {type: "row_number"}, alias: "n",
                         partitionBy: [{type: "dimension", path: "unlisted"}]}]) }"#,
    )
    .await;
}

#[tokio::test]
async fn a_table_declaring_no_path_filters_an_aggregate_on_no_jsonb_key() {
    refused_as_undeclared(
        Shape::MeasuresOnly,
        r#"{ ddim_aggregate(aggregates: [{count: true}], where: {unlisted_eq: "UNLISTED-1"}) { count } }"#,
    )
    .await;
}

#[tokio::test]
async fn a_table_declaring_no_path_filters_a_window_on_no_jsonb_key() {
    refused_as_undeclared(
        Shape::MeasuresOnly,
        r#"{ ddim_window(select: [{type: "measure", name: "qty", alias: "q"}],
              where: {unlisted_eq: "UNLISTED-1"}) }"#,
    )
    .await;
}

#[tokio::test]
async fn a_table_declaring_no_path_reads_no_jsonb_key_in_a_window_function_or_sort() {
    refused_as_undeclared(
        Shape::MeasuresOnly,
        r#"{ ddim_window(select: [{type: "measure", name: "qty", alias: "q"}],
              windows: [{function: {type: "first_value", field: "unlisted"}, alias: "f",
                         orderBy: [{field: "qty", direction: "ASC"}]}]) }"#,
    )
    .await;
    refused_as_undeclared(
        Shape::MeasuresOnly,
        r#"{ ddim_window(select: [{type: "measure", name: "qty", alias: "q"}],
              orderBy: [{field: "unlisted", direction: "ASC"}]) }"#,
    )
    .await;
}

#[tokio::test]
async fn a_table_declaring_no_path_still_serves_its_measures() {
    let data = served(
        Shape::MeasuresOnly,
        "{ ddim_aggregate(aggregates: [{count: true}, {qty_sum: true}]) { count qty_sum } }",
    )
    .await;
    let row = &data["ddim_aggregate"][0];
    assert_eq!(row["count"], json!(2), "{data}");
    assert_eq!(row["qty_sum"].to_string().trim_matches('"'), "12", "{data}");
}

// ── A table that declares its paths: an undeclared key is refused everywhere ──

#[tokio::test]
async fn an_aggregate_filter_on_an_undeclared_key_is_refused() {
    refused_as_undeclared(
        Shape::Declared,
        r#"{ ddim_aggregate(aggregates: [{count: true}], where: {unlisted_eq: "UNLISTED-1"}) { count } }"#,
    )
    .await;
}

#[tokio::test]
async fn a_window_filter_on_an_undeclared_key_is_refused() {
    refused_as_undeclared(
        Shape::Declared,
        r#"{ ddim_window(select: [{type: "measure", name: "qty", alias: "q"}],
              where: {unlisted_eq: "UNLISTED-1"}) }"#,
    )
    .await;
}

// ── A declared path is read at its declared location by every reader ──

#[tokio::test]
async fn a_declared_path_groups_and_filters_at_its_location() {
    let data = served(
        Shape::Declared,
        r#"{ ddim_aggregate(groupBy: {deep: true}, aggregates: [{count: true}],
              where: {deep_eq: "NEST-A"}) { deep count } }"#,
    )
    .await;
    assert_eq!(data["ddim_aggregate"], json!([{"deep": "NEST-A", "count": 2}]), "{data}");
}

#[tokio::test]
async fn a_window_selects_a_declared_path_at_its_location() {
    let data = served(
        Shape::Declared,
        r#"{ ddim_window(select: [{type: "dimension", path: "deep", alias: "d"}]) }"#,
    )
    .await;
    assert_eq!(window_column(&data, "d"), vec![json!("NEST-A"), json!("NEST-A")], "{data}");
}

/// Both rows share `nest.inner` and differ in the decoy: one partition numbers them 1 and 2,
/// two partitions number both 1.
#[tokio::test]
async fn a_window_partitions_by_a_declared_path_at_its_location() {
    let data = served(
        Shape::Declared,
        r#"{ ddim_window(select: [{type: "measure", name: "qty", alias: "q"}],
              windows: [{function: {type: "row_number"}, alias: "n",
                         partitionBy: [{type: "dimension", path: "deep"}],
                         orderBy: [{field: "qty", direction: "ASC"}]}]) }"#,
    )
    .await;
    let mut numbers = window_column(&data, "n");
    numbers.sort_by_key(Value::to_string);
    assert_eq!(numbers, vec![json!(1), json!(2)], "{data}");
}

#[tokio::test]
async fn a_window_function_reads_a_declared_path_at_its_location() {
    let data = served(
        Shape::Declared,
        r#"{ ddim_window(select: [{type: "measure", name: "qty", alias: "q"}],
              windows: [{function: {type: "first_value", field: "deep"}, alias: "f",
                         orderBy: [{field: "qty", direction: "ASC"}]}]) }"#,
    )
    .await;
    assert_eq!(window_column(&data, "f"), vec![json!("NEST-A"), json!("NEST-A")], "{data}");
}

// ── A linked table: the type gates the declared name, not the storage key ──

#[tokio::test]
async fn a_linked_table_filters_on_a_declared_path_at_its_location() {
    let data = served(
        Shape::Linked,
        r#"{ ddim_aggregate(aggregates: [{count: true}], where: {deep_eq: "NEST-A"}) { count } }"#,
    )
    .await;
    assert_eq!(data["ddim_aggregate"], json!([{"count": 2}]), "{data}");
}

#[tokio::test]
async fn a_linked_table_refuses_a_filter_on_an_undeclared_key() {
    refused_as_undeclared(
        Shape::Linked,
        r#"{ ddim_aggregate(aggregates: [{count: true}], where: {unlisted_eq: "UNLISTED-1"}) { count } }"#,
    )
    .await;
}
