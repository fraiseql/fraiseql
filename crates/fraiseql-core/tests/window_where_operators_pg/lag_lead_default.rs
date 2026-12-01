//! A `lag` or `lead` default is a value, bound as one: whatever text it holds comes back as
//! written.
//!
//! **Parallelism:** creates and drops its own `tf_window_default`.

use std::{collections::HashMap, sync::Arc};

use fraiseql_core::{
    compiler::fact_table::{
        Additivity, DimensionColumn, DimensionPath, FactRowScope, FactTableMetadata, FilterColumn,
        MeasureColumn, SqlType,
    },
    db::{DatabaseAdapter, postgres::PostgresAdapter},
    runtime::Executor,
    schema::CompiledSchema,
};
use serde_json::{Value, json};

const TABLE: &str = "tf_window_default";
const ROOT: &str = "window_default_window";

/// `(id, category, revenue, note)`. `note` is a column of the table that no dimension,
/// measure or filter publishes.
const ROWS: [(i64, &str, i64, &str); 3] = [
    (1, "a", 10, "note-1"),
    (2, "b", 20, "note-2"),
    (3, "c", 30, "note-3"),
];

fn metadata() -> FactTableMetadata {
    FactTableMetadata {
        table_name:               TABLE.to_string(),
        type_name:                None,
        row_scope:                FactRowScope::Server,
        inject_params:            indexmap::IndexMap::default(),
        measures:                 vec![MeasureColumn {
            name:       "revenue".to_string(),
            sql_type:   SqlType::Decimal,
            nullable:   false,
            additivity: Additivity::Additive,
            column:     None,
        }],
        dimensions:               DimensionColumn {
            name:  "data".to_string(),
            paths: vec![DimensionPath {
                name:      "category".to_string(),
                json_path: "data->>'category'".to_string(),
                data_type: "text".to_string(),
            }],
        },
        denormalized_filters:     vec![FilterColumn {
            name:      "id".to_string(),
            sql_type:  SqlType::Int,
            indexed:   false,
            hierarchy: None,
        }],
        calendar_dimensions:      vec![],
        grain:                    None,
        native_dimension_mapping: HashMap::new(),
    }
}

async fn setup() -> Option<(PostgresAdapter, Executor)> {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping: DATABASE_URL not set");
        return None;
    };
    let adapter = PostgresAdapter::new(&url).await.unwrap();
    let values: Vec<String> = ROWS
        .iter()
        .map(|(id, category, revenue, note)| {
            format!("({id}, {revenue}, '{{\"category\": \"{category}\"}}', '{note}')")
        })
        .collect();
    for ddl in [
        format!("DROP TABLE IF EXISTS {TABLE}"),
        format!("CREATE TABLE {TABLE} (id int, revenue numeric, data jsonb, note text)"),
        format!("INSERT INTO {TABLE} VALUES {}", values.join(", ")),
    ] {
        adapter.execute_raw_query(&ddl).await.unwrap();
    }
    let mut schema = CompiledSchema::new();
    schema.add_fact_table(TABLE.to_string(), metadata());
    schema.build_indexes();
    let executor = Executor::new(schema, Arc::new(PostgresAdapter::new(&url).await.unwrap()));
    Some((adapter, executor))
}

/// The rows of a window query over the table, ordered by `id`.
async fn window_rows(executor: &Executor, function: Value) -> Vec<Value> {
    let query = json!({
        "select": [{ "type": "filter", "name": "id", "alias": "id" }],
        "windows": [{ "function": function, "alias": "w",
                      "orderBy": [{ "field": "id", "direction": "ASC" }] }],
        "orderBy": [{ "field": "id", "direction": "ASC" }]
    });
    let response = executor
        .execute_window_query(&query, ROOT, &metadata())
        .await
        .unwrap_or_else(|e| panic!("{query}: {e}"));
    response["data"][ROOT]
        .as_array()
        .unwrap_or_else(|| panic!("{response}"))
        .clone()
}

/// A column of a row as an integer, whether it came back a number or text.
fn int(row: &Value, column: &str) -> Option<i64> {
    let value = &row[column];
    value.as_i64().or_else(|| value.as_str().and_then(|s| s.parse().ok()))
}

/// A text default is returned as that text, also when it is the name of a column of the
/// table.
#[tokio::test]
async fn a_text_default_is_returned_as_its_text() {
    let Some((_adapter, executor)) = setup().await else {
        return;
    };
    for kind in ["lag", "lead"] {
        let rows = window_rows(
            &executor,
            json!({ "type": kind, "field": "category", "offset": 1, "default": "note" }),
        )
        .await;
        let edge = if kind == "lag" {
            &rows[0]
        } else {
            &rows[rows.len() - 1]
        };
        assert_eq!(edge["w"], json!("note"), "{kind}: {rows:?}");
    }
}

/// A default holding quotes and a backslash comes back as written.
#[tokio::test]
async fn a_default_with_quotes_comes_back_as_written() {
    let Some((_adapter, executor)) = setup().await else {
        return;
    };
    let written = r#"a"b'c\ ") --"#;
    for kind in ["lag", "lead"] {
        let rows = window_rows(
            &executor,
            json!({ "type": kind, "field": "category", "offset": 1, "default": written }),
        )
        .await;
        let edge = if kind == "lag" {
            &rows[0]
        } else {
            &rows[rows.len() - 1]
        };
        assert_eq!(edge["w"], json!(written), "{kind}: {rows:?}");
    }
}

/// A number default on a measure and on a filter column, and a `null` one, answer as
/// PostgreSQL's own `lag`/`lead` with the same literal does.
#[tokio::test]
async fn a_number_or_null_default_answers_as_postgres_does() {
    let Some((adapter, executor)) = setup().await else {
        return;
    };
    for (function, sql) in [
        (
            json!({ "type": "lag", "field": "revenue", "offset": 1, "default": 0 }),
            "lag(revenue, 1, 0)",
        ),
        (
            json!({ "type": "lead", "field": "id", "offset": 2, "default": -1 }),
            "lead(id, 2, -1)",
        ),
        (
            json!({ "type": "lag", "field": "id", "offset": 1, "default": null }),
            "lag(id, 1, NULL)",
        ),
    ] {
        let got: Vec<Option<i64>> = window_rows(&executor, function.clone())
            .await
            .iter()
            .map(|r| int(r, "w"))
            .collect();
        let want: Vec<Option<i64>> = adapter
            .execute_raw_query(&format!(
                "SELECT {sql} OVER (ORDER BY id) AS w FROM {TABLE} ORDER BY id"
            ))
            .await
            .unwrap()
            .iter()
            .map(|row| int(&serde_json::to_value(row).unwrap(), "w"))
            .collect();
        assert_eq!(got, want, "{function}");
    }
}

/// The bound default and a `where` value take their own placeholders, in one sequence: the
/// default is `$1` and the filter value after it, though the filter comes later in the SQL.
#[tokio::test]
async fn a_bound_default_and_a_where_value_keep_their_own_placeholders() {
    let Some((_adapter, executor)) = setup().await else {
        return;
    };
    let query = json!({
        "select": [{ "type": "filter", "name": "id", "alias": "id" }],
        "windows": [{ "function": { "type": "lag", "field": "category", "offset": 1,
                                    "default": "first" },
                      "alias": "w", "orderBy": [{ "field": "id", "direction": "ASC" }] }],
        "where": { "id_gt": 1 },
        "orderBy": [{ "field": "id", "direction": "ASC" }]
    });
    let response = executor
        .execute_window_query(&query, ROOT, &metadata())
        .await
        .unwrap_or_else(|e| panic!("{query}: {e}"));
    let rows = response["data"][ROOT].as_array().unwrap_or_else(|| panic!("{response}"));
    let got: Vec<(Option<i64>, Value)> =
        rows.iter().map(|r| (int(r, "id"), r["w"].clone())).collect();
    assert_eq!(got, vec![(Some(2), json!("first")), (Some(3), json!("b"))]);
}
