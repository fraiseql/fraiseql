//! The array operators over a null or absent array, executed against PostgreSQL.
//!
//! `docs/filter-operator-semantics.md`: a leaf over a null or absent key is unknown, so
//! neither the leaf nor its `not` returns that row. Each operator is checked as a leaf and
//! under `not`, over rows whose array is absent, null, empty, or holds values.
//!
//! **Execution engine:** `PostgreSQL` through `PostgresAdapter` · **Infrastructure:**
//! `DATABASE_URL` · **Parallelism:** one table of its own, dropped first.
#![allow(clippy::unwrap_used, clippy::print_stderr)] // Reason: test code — panics and skip diagnostics are acceptable

use fraiseql_db::{WhereClause, WhereOperator, postgres::PostgresAdapter, traits::DatabaseAdapter};
use serde_json::{Value, json};

const TABLE: &str = "where_array_null_rows";

/// Row 1 has no `tags`, row 2 a JSON null; the rest hold arrays.
const ROWS: [&str; 6] = [
    r#"{"id": 1}"#,
    r#"{"id": 2, "tags": null}"#,
    r#"{"id": 3, "tags": []}"#,
    r#"{"id": 4, "tags": ["python"]}"#,
    r#"{"id": 5, "tags": ["go"]}"#,
    r#"{"id": 6, "tags": ["python", "sql", "go"]}"#,
];

/// The table, provisioned. `None` without a database.
async fn rig() -> Option<PostgresAdapter> {
    let url = fraiseql_test_support::try_database_url()?;
    let adapter = PostgresAdapter::new(&url).await.unwrap();
    let values: Vec<String> = ROWS.iter().map(|r| format!("('{r}'::jsonb)")).collect();
    for stmt in [
        format!("DROP TABLE IF EXISTS {TABLE}"),
        format!("CREATE TABLE {TABLE} (data jsonb NOT NULL)"),
        format!("INSERT INTO {TABLE} (data) VALUES {}", values.join(", ")),
    ] {
        adapter.execute_raw_query(&stmt).await.unwrap();
    }
    Some(adapter)
}

/// The ids `clause` returns, sorted.
async fn ids(adapter: &PostgresAdapter, clause: &WhereClause) -> Vec<i64> {
    let rows = adapter
        .execute_where_query(TABLE, Some(clause), None, None, None)
        .await
        .unwrap();
    let mut ids: Vec<i64> = rows.iter().map(|r| r.as_value()["id"].as_i64().unwrap()).collect();
    ids.sort_unstable();
    ids
}

fn leaf(operator: WhereOperator, operand: Value) -> WhereClause {
    WhereClause::Field {
        path: vec!["tags".to_string()],
        operator,
        value: operand,
    }
}

/// Each operator over `["python", "sql"]`: the ids its leaf returns, and the ids its
/// `not` returns. Neither ever holds row 1 (absent) or row 2 (null).
const fn cases() -> [(WhereOperator, &'static [i64], &'static [i64]); 3] {
    [
        (WhereOperator::ArrayContains, &[6], &[3, 4, 5]),
        (WhereOperator::ArrayContainedBy, &[3, 4], &[5, 6]),
        (WhereOperator::ArrayOverlaps, &[4, 6], &[3, 5]),
    ]
}

#[tokio::test]
async fn an_array_operator_and_its_not_both_leave_out_a_null_or_absent_array() {
    let Some(adapter) = rig().await else {
        eprintln!(
            "SKIP an_array_operator_and_its_not_both_leave_out_a_null_or_absent_array: no DATABASE_URL"
        );
        return;
    };
    let mut wrong = Vec::new();
    for (operator, holds, negated) in cases() {
        let clause = leaf(operator.clone(), json!(["python", "sql"]));
        let got = ids(&adapter, &clause).await;
        if got != holds {
            wrong.push(format!("{operator:?}: {got:?}, expected {holds:?}"));
        }
        let got = ids(&adapter, &WhereClause::Not(Box::new(clause))).await;
        if got != negated {
            wrong.push(format!("not {operator:?}: {got:?}, expected {negated:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
