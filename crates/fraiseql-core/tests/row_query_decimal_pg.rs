//! The row-shaped read the gRPC transport serves, against PostgreSQL.
//!
//! A filtered read compares each field on its column of the `vr_*` view, which has no
//! `data` document: the client's filter and a row policy's predicate alike, their values
//! bound to one prepared statement that every read of the same shape reuses. A filter the
//! column form cannot carry is refused by name before any SQL runs.
//!
//! A `NUMERIC` column read by the row-shaped query arrives as the exact text PostgreSQL
//! printed, on every path a read takes.
//!
//! The row read decoded each cell to JSON and re-parsed a `NUMERIC` as a JSON number, so
//! `12345678901234567.89` reached a gRPC client as the double `12345678901234568`, and
//! `1.50` as `1.5`. There are four reads, collecting and streaming, each with and without
//! session variables, and the shipped server reaches them through the result-cache wrapper,
//! so each is read here through that wrapper: a path left on the old decode fails its own
//! assertion.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** safe (a view of its own; the filtered reads own a one-connection adapter
//! and a `TEMP` view on its session).

#![cfg(test)]
#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable
#![allow(clippy::print_stdout, clippy::print_stderr)] // Reason: house SKIP pattern

use std::sync::Arc;

use fraiseql_core::{
    cache::{CacheConfig, CachedDatabaseAdapter, QueryResultCache},
    db::{
        DatabaseAdapter,
        dialect::RowViewColumnType,
        postgres::PostgresAdapter,
        types::{ColumnSpec, ColumnValue},
    },
    error::FraiseQLError,
    runtime::{Executor, QueryMatcher, RuntimeConfig},
    schema::CompiledSchema,
    security::{DefaultRLSPolicy, SecurityContext},
};
use fraiseql_test_support::try_database_url;
use futures::StreamExt as _;
use serde_json::json;

const VIEW: &str = "v_row_query_decimal";

/// The `amount` column of each row, in `id` order, as the read delivered it.
fn amounts(rows: &[Vec<ColumnValue>]) -> Vec<String> {
    rows.iter().map(|row| format!("{:?}", row[1])).collect()
}

#[tokio::test]
async fn every_row_read_keeps_a_numerics_digits() {
    let Some(url) = try_database_url() else {
        eprintln!("SKIP every_row_read_keeps_a_numerics_digits: DATABASE_URL not set");
        return;
    };
    let adapter = PostgresAdapter::new(&url).await.expect("connect");
    for statement in [
        format!("DROP VIEW IF EXISTS {VIEW}"),
        format!(
            "CREATE VIEW {VIEW} AS SELECT * FROM (VALUES \
             (1, 12345678901234567.89::numeric), (2, 1.50::numeric), (3, NULL::numeric)) \
             t(id, amount)"
        ),
    ] {
        adapter.execute_raw_query(&statement).await.expect("fixture DDL");
    }
    let cached = CachedDatabaseAdapter::new(
        adapter,
        QueryResultCache::new(CacheConfig::enabled()),
        "1.0.0".to_string(),
    );
    let columns = [
        ColumnSpec {
            name:        "id".to_string(),
            column_type: RowViewColumnType::Int32,
        },
        ColumnSpec {
            name:        "amount".to_string(),
            column_type: RowViewColumnType::Decimal,
        },
    ];
    let session: &[(&str, &str)] = &[("fraiseql.row_query_decimal", "on")];
    let want = vec![
        r#"Decimal("12345678901234567.89")"#.to_string(),
        r#"Decimal("1.50")"#.to_string(),
        "Null".to_string(),
    ];

    let collected = cached
        .execute_row_query(VIEW, &columns, None, Some("id"), None, None)
        .await
        .expect("collecting read");
    assert_eq!(amounts(&collected), want, "collecting, no session variables");

    let collected = cached
        .execute_row_query_with_session(VIEW, &columns, None, Some("id"), None, None, session)
        .await
        .expect("collecting read with session variables");
    assert_eq!(amounts(&collected), want, "collecting, with session variables");

    let streamed: Vec<_> = cached
        .stream_row_query(VIEW, &columns, None, Some("id"), None, None)
        .await
        .expect("streaming read")
        .map(|row| row.expect("row"))
        .collect()
        .await;
    assert_eq!(amounts(&streamed), want, "streaming, no session variables");

    let streamed: Vec<_> = cached
        .stream_row_query_with_session(VIEW, &columns, None, Some("id"), None, None, session)
        .await
        .expect("streaming read with session variables")
        .map(|row| row.expect("row"))
        .collect()
        .await;
    assert_eq!(amounts(&streamed), want, "streaming, with session variables");
}

// ── Filtered row reads ──────────────────────────────────────────────────────────

/// The row view of `RowBind`: one column per scalar field, named as the field, and no
/// `data` document. `id` is an integer column behind an `ID` field.
const ROW_VIEW: &str = "vr_row_bind";

/// `RowBind` over `row_bind`, read as rows from [`ROW_VIEW`].
fn row_bind_schema() -> CompiledSchema {
    let document = json!({
        "types": [{
            "name": "RowBind",
            "sql_source": "row_bind",
            "fields": [
                { "name": "id", "field_type": "ID" },
                { "name": "name", "field_type": "String" },
                { "name": "tenant_id", "field_type": "String" },
                { "name": "author_id", "field_type": "String" },
                { "name": "score", "field_type": "Int" }
            ]
        }],
        "queries": [{
            "name": "rowBinds", "return_type": "RowBind", "returns_list": true,
            "sql_source": "row_bind", "auto_params": { "has_where": true }
        }]
    });
    CompiledSchema::from_json(&document.to_string(), false)
        .unwrap_or_else(|e| panic!("load the schema: {e}"))
}

/// The suite's schema loads with no database.
#[test]
fn the_document_loads_without_a_database() {
    let schema = row_bind_schema();
    assert!(schema.find_query("rowBinds").is_some(), "the row read's query is in the schema");
}

/// A one-connection adapter with [`ROW_VIEW`] as a `TEMP` view on its session, so every read
/// below and the `pg_prepared_statements` probe see the same backend.
async fn row_bind_adapter(url: &str) -> Arc<PostgresAdapter> {
    let adapter = PostgresAdapter::with_pool_size(url, 1).await.expect("one-connection adapter");
    adapter
        .pool()
        .get()
        .await
        .unwrap()
        .batch_execute(&format!(
            "CREATE TEMP VIEW {ROW_VIEW} AS SELECT * FROM (VALUES \
             (1, 'alice', 't1', 'u1', 10), (2, 'bob', 't1', 'u2', 20), \
             (3, 'o''brien', 't2', 'u1', 30)) t(id, name, tenant_id, author_id, score)"
        ))
        .await
        .expect("row view");
    Arc::new(adapter)
}

/// The columns each read selects.
fn name_and_score() -> [ColumnSpec; 2] {
    [
        ColumnSpec {
            name:        "name".to_string(),
            column_type: RowViewColumnType::Text,
        },
        ColumnSpec {
            name:        "score".to_string(),
            column_type: RowViewColumnType::Int32,
        },
    ]
}

/// Run `query` as the row read on `executor`, as `caller`.
async fn row_read(
    executor: &Executor,
    query: &str,
    caller: Option<&SecurityContext>,
) -> Result<Vec<Vec<ColumnValue>>, FraiseQLError> {
    let matched = QueryMatcher::new(executor.whole_schema().clone())
        .match_query(query, None)
        .unwrap_or_else(|e| panic!("{query}: {e}"));
    executor
        .execute_row_read(
            &matched,
            None,
            caller.cloned().map(fraiseql_core::security::AdmittedCaller::for_test).as_ref(),
            &name_and_score(),
            &executor.request_budget(),
        )
        .await
        .map(|read| read.rows)
}

/// The rows as `name:score` text, in the order read.
fn names(rows: &[Vec<ColumnValue>]) -> Vec<String> {
    rows.iter().map(|row| format!("{:?}:{:?}", row[0], row[1])).collect()
}

/// A filtered read compares the field on its column, and two reads that differ only in the
/// value run one prepared statement whose text holds neither value. A value with a quote
/// in it is a value like any other. An `ID` compares as its text, on an integer column too.
#[tokio::test]
async fn a_filtered_row_read_compares_on_the_column_with_its_value_bound() {
    let Some(url) = try_database_url() else {
        eprintln!("SKIP a_filtered_row_read_compares_on_the_column_with_its_value_bound");
        return;
    };
    let adapter = row_bind_adapter(&url).await;
    let executor = Executor::new(row_bind_schema(), Arc::clone(&adapter));

    let alice =
        row_read(&executor, r#"{ rowBinds(where: {name: {eq: "alice"}}) { name score } }"#, None)
            .await
            .expect("a filtered row read");
    assert_eq!(names(&alice), vec![r#"Text("alice"):Int64(10)"#]);
    let quoted = row_read(
        &executor,
        r#"{ rowBinds(where: {name: {eq: "o'brien"}}) { name score } }"#,
        None,
    )
    .await
    .expect("the same read, another value");
    assert_eq!(names(&quoted), vec![r#"Text("o'brien"):Int64(30)"#]);

    let by_id = row_read(&executor, r#"{ rowBinds(where: {id: {eq: "2"}}) { name score } }"#, None)
        .await
        .expect("an `ID` filter on an integer column");
    assert_eq!(names(&by_id), vec![r#"Text("bob"):Int64(20)"#], "an `ID` compares as its text");

    let statements: Vec<(String, i64)> = adapter
        .pool()
        .get()
        .await
        .unwrap()
        .query(
            "SELECT statement, generic_plans + custom_plans FROM pg_prepared_statements \
             WHERE statement LIKE 'SELECT * FROM %vr_row_bind%'",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    let (text, executions) = statements
        .iter()
        .find(|(text, _)| text.contains("\"name\""))
        .unwrap_or_else(|| panic!("the name filter's statement: {statements:?}"));
    assert_eq!(statements.len(), 2, "one statement per filter shape: {statements:?}");
    assert_eq!(*executions, 2, "the statement ran for both reads: {text}");
    assert!(
        !text.contains("alice") && !text.contains("brien"),
        "a filter value is bound, never written into the statement: {text}"
    );
}

/// A row policy's predicate compares on the columns too: the caller of tenant `t1` who
/// authored `u1`'s rows reads its one row, and nothing of `t2`.
#[tokio::test]
#[allow(clippy::disallowed_types)] // Reason: the test builds the policy it passes in, which is the assertion, not a production construction
async fn a_row_policys_predicate_reads_the_columns() {
    let Some(url) = try_database_url() else {
        eprintln!("SKIP a_row_policys_predicate_reads_the_columns");
        return;
    };
    let adapter = row_bind_adapter(&url).await;
    let config = RuntimeConfig::default().with_rls_policy(Arc::new(DefaultRLSPolicy::new()));
    let executor = Executor::with_config(row_bind_schema(), adapter, config);
    let caller = SecurityContext {
        user_id:          fraiseql_core::prelude::UserId::new("u1"),
        tenant_id:        Some("t1".into()),
        roles:            vec![],
        scopes:           vec![],
        attributes:       std::collections::HashMap::new(),
        request_id:       "req-row-policy".to_string(),
        ip_address:       None,
        authenticated_at: fraiseql_time::Timestamp::now(),
        expires_at:       fraiseql_time::Timestamp::now()
            + fraiseql_time::jiff::SignedDuration::from_hours(1),
        issuer:           None,
        audience:         None,
        email:            None,
        display_name:     None,
    };

    let rows = row_read(&executor, "{ rowBinds { name score } }", Some(&caller))
        .await
        .expect("a row read under a row policy");
    assert_eq!(names(&rows), vec![r#"Text("alice"):Int64(10)"#]);
}

/// A filter the row view's column cannot carry (`contains` reads text a column comparison
/// does not) is refused before any SQL, naming the field, with the code of the row read's
/// other refusals.
#[tokio::test]
async fn a_filter_the_column_cannot_carry_is_refused_by_name() {
    let Some(url) = try_database_url() else {
        eprintln!("SKIP a_filter_the_column_cannot_carry_is_refused_by_name");
        return;
    };
    let executor = Executor::new(row_bind_schema(), row_bind_adapter(&url).await);

    let err = row_read(
        &executor,
        r#"{ rowBinds(where: {name: {contains: "li"}}) { name score } }"#,
        None,
    )
    .await
    .expect_err("a filter the row view cannot carry");
    assert!(matches!(err, FraiseQLError::Unsupported { .. }), "{err:?}");
    assert_eq!(err.error_code(), "UNSUPPORTED_OPERATION");
    assert!(err.to_string().contains("'name'"), "the refusal names the field: {err}");
}
