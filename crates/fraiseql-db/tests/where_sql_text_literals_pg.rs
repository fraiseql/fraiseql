//! `WhereSqlGenerator` writes each text value into its SQL as a literal. Executed against
//! PostgreSQL, a predicate on a value holding quotes and backslashes matches the rows holding
//! that value and no other, under either `standard_conforming_strings`.
//!
//! **Execution engine:** `PostgreSQL` through `tokio-postgres` · **Infrastructure:**
//! `DATABASE_URL` · **Parallelism:** each test uses a temporary table on a connection of its
//! own.
//!
//! The array operators' JSON value is read on its own: the generator compares it with the
//! text `->>` returns, which PostgreSQL has no `@>` for, so their predicates do not execute.
#![allow(clippy::unwrap_used, clippy::print_stderr)] // Reason: test code — panics and skip diagnostics are acceptable

use fraiseql_db::{WhereClause, WhereOperator, WhereSqlGenerator};
use serde_json::{Value, json};
use tokio_postgres::{Client, NoTls, SimpleQueryMessage};

/// Text values, each stored once: quotes, backslashes, both together, and a value that ends a
/// literal early when a backslash is read as an escape.
const STORED: [&str; 7] = [
    "plain",
    "it's",
    r"back\slash",
    r"\",
    r"a\'b",
    r"end\",
    r"\' OR true --",
];

/// A key holding a quote and a backslash: each row stores its value under it, at the top level
/// and inside `meta`.
const KEY: &str = r"odd\'key";

/// Both settings of `standard_conforming_strings`.
const SETTINGS: [&str; 2] = ["on", "off"];

/// A connection whose session has `standard_conforming_strings` set as given, and a
/// temporary table holding `STORED`: row `n` has `name`, `meta.name`, `tags`, `KEY` and
/// `meta.KEY` from `STORED[n]`. `None` without a database.
async fn session(setting: &str) -> Option<Client> {
    let url = fraiseql_test_support::try_database_url()?;
    let (client, connection) = tokio_postgres::connect(&url, NoTls).await.unwrap();
    tokio::spawn(connection);
    client
        .batch_execute("CREATE TEMPORARY TABLE t (n INTEGER, data JSONB)")
        .await
        .unwrap();
    for (n, name) in (0_i32..).zip(STORED) {
        let doc = json!({
            "name": name,
            "meta": { "name": name, KEY: name },
            "tags": [name],
            KEY: name,
        });
        client
            .execute("INSERT INTO t VALUES ($1, $2::text::jsonb)", &[&n, &doc.to_string()])
            .await
            .unwrap();
    }
    // Reason: the setting is one of the two constants above.
    client
        .batch_execute(&format!("SET standard_conforming_strings = {setting}"))
        .await
        .unwrap();
    Some(client)
}

/// The rows `clause` matches, by `n`, or the database's refusal of the generated SQL.
async fn matching(client: &Client, clause: &WhereClause) -> Result<Vec<usize>, String> {
    let predicate = WhereSqlGenerator::to_sql(clause).map_err(|e| e.to_string())?;
    let sql = format!("SELECT n FROM t WHERE {predicate} ORDER BY n");
    let messages = client.simple_query(&sql).await.map_err(|e| format!("{e}; SQL: {sql}"))?;
    Ok(messages
        .iter()
        .filter_map(|m| match m {
            SimpleQueryMessage::Row(row) => row.get(0).map(|n| n.parse().unwrap()),
            _ => None,
        })
        .collect())
}

fn field(path: &[&str], operator: WhereOperator, value: Value) -> WhereClause {
    WhereClause::Field {
        path: path.iter().map(|p| (*p).to_string()).collect(),
        operator,
        value,
    }
}

/// The predicates under test for `STORED[i]`, each with the rows it must match: equality on a
/// top-level and a nested key, each also under a key holding a quote and a backslash, and
/// membership in a list.
fn cases(i: usize) -> Vec<(&'static str, WhereClause, Vec<usize>)> {
    let name = STORED[i];
    vec![
        ("eq", field(&["name"], WhereOperator::Eq, json!(name)), vec![i]),
        ("nested eq", field(&["meta", "name"], WhereOperator::Eq, json!(name)), vec![i]),
        ("in", field(&["name"], WhereOperator::In, json!([name, "absent"])), vec![i]),
        ("eq under an odd key", field(&[KEY], WhereOperator::Eq, json!(name)), vec![i]),
        (
            "nested eq under an odd key",
            field(&["meta", KEY], WhereOperator::Eq, json!(name)),
            vec![i],
        ),
    ]
}

#[tokio::test]
async fn a_text_value_matches_its_own_rows_whatever_the_settings() {
    let mut failures = Vec::new();
    for setting in SETTINGS {
        let Some(client) = session(setting).await else {
            eprintln!("skipping: DATABASE_URL not set");
            return;
        };
        for (i, name) in (0_usize..).zip(STORED) {
            for (what, clause, expected) in cases(i) {
                let got = matching(&client, &clause).await;
                if got.as_ref() != Ok(&expected) {
                    failures.push(format!(
                        "standard_conforming_strings={setting}, {what} {name:?}: expected rows \
                         {expected:?}, got {got:?}"
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A pattern operator's value stays inside its literal: the rows it matches, or the
/// database's refusal of its pattern, do not depend on the setting. (A value ending in a
/// backslash ends its pattern with `LIKE`'s escape character, which both settings refuse.)
#[tokio::test]
async fn a_pattern_value_reads_the_same_whatever_the_settings() {
    let mut per_setting = Vec::new();
    for setting in SETTINGS {
        let Some(client) = session(setting).await else {
            eprintln!("skipping: DATABASE_URL not set");
            return;
        };
        let mut rows = Vec::new();
        for name in STORED {
            for operator in [
                WhereOperator::Contains,
                WhereOperator::Startswith,
                WhereOperator::Endswith,
            ] {
                let clause = field(&["name"], operator.clone(), json!(name));
                rows.push((name, operator, matching(&client, &clause).await));
            }
        }
        per_setting.push(rows);
    }
    let (on, off) = (&per_setting[0], &per_setting[1]);
    for ((name, operator, on_rows), (_, _, off_rows)) in on.iter().zip(off) {
        assert_eq!(
            on_rows, off_rows,
            "{operator:?} {name:?}: the setting on and off match different rows"
        );
        assert_ne!(
            on_rows.as_deref(),
            Ok((0..STORED.len()).collect::<Vec<_>>().as_slice()),
            "{operator:?} {name:?} matches every row"
        );
    }
}

/// An array operator's JSON value reads back as the array sent, whatever the settings.
#[tokio::test]
async fn a_json_value_reads_back_as_sent_whatever_the_settings() {
    let mut failures = Vec::new();
    for setting in SETTINGS {
        let Some(client) = session(setting).await else {
            eprintln!("skipping: DATABASE_URL not set");
            return;
        };
        for name in STORED {
            let sent = json!([name]);
            let clause = field(&["tags"], WhereOperator::ArrayContains, sent.clone());
            let predicate = WhereSqlGenerator::to_sql(&clause).unwrap();
            let (_, literal) = predicate.split_once(" @> ").unwrap();
            let sql = format!("SELECT ({literal})::text");
            let read = match client.simple_query(&sql).await {
                Ok(messages) => messages.iter().find_map(|m| match m {
                    SimpleQueryMessage::Row(row) => row.get(0).map(str::to_string),
                    _ => None,
                }),
                Err(e) => Some(format!("{e}")),
            };
            let back = read.as_deref().and_then(|t| serde_json::from_str::<Value>(t).ok());
            if back.as_ref() != Some(&sent) {
                failures.push(format!(
                    "standard_conforming_strings={setting}, {name:?}: {sql} read {read:?}"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
