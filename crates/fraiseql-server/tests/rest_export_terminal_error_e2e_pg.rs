//! An export that fails mid-stream ends with the error the same read buffered answers.
//!
//! A buffered read that fails answers an error body: the failure mapped to a REST error,
//! with the operator's error sanitization applied. An export (NDJSON, CSV) that has begun
//! when the read fails ends with a terminal line (`{"error":…}`, `# error: …`) after the
//! rows already sent. That line carries the buffered body's message, sanitized as that
//! body is. An XLSX workbook is sent only once built, so its failure is an error body,
//! sanitized as every error body is. A read that fails before its first row answers as the buffered
//! read does.
//!
//! The fixture's view computes a column that the database cannot produce for one row:
//! row 2 of `/mid`, row 1 of `/first`. `/absent` reads a view that does not exist.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** creates and drops its own `tb_export_terminal_*` fixtures → run
//! `--test-threads=1`.
#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr)] // Reason: test code — panics and skip diagnostics are acceptable

use std::sync::Arc;

use fraiseql_core::{
    db::postgres::PostgresAdapter,
    prelude::DatabaseAdapter as _,
    schema::{CompiledSchema, FieldType, RestConfig, SecurityConfig},
};
use fraiseql_server::{
    config::error_sanitization::ErrorSanitizationConfig, server_config::ServerConfig,
};
use fraiseql_test_support::try_database_url;
use fraiseql_test_utils::schema_builder::{
    TestFieldBuilder, TestQueryBuilder, TestSchemaBuilder, TestTypeBuilder,
};
use serde_json::{Value, json};

mod common;

use crate::common::server_harness::TestServer;

const NDJSON: &str = "application/x-ndjson";
const CSV: &str = "text/csv";
const XLSX: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";

/// The text row 2 stores, which the view's computed column cannot read as an integer.
const STORED: &str = "stored-text-two";

/// Each route, and the row the view cannot compute.
const ROUTES: [(&str, i64); 2] = [("mid", 2), ("first", 1)];

/// What the database says of the stored text, after the context the adapter prefixes.
const DATABASE_TEXT: &str = "invalid input syntax for type integer: \"stored-text-two\"";

/// What the database says of `/absent`'s view.
const ABSENT_TEXT: &str = "relation \"v_export_terminal_absent\" does not exist";

async fn seed(adapter: &PostgresAdapter) {
    for (route, failing) in ROUTES {
        let table = format!("tb_export_terminal_{route}");
        let view = format!("v_export_terminal_{route}");
        for stmt in [
            format!("DROP VIEW IF EXISTS {view}"),
            format!("DROP TABLE IF EXISTS {table}"),
            format!("CREATE TABLE {table} (id bigint PRIMARY KEY, stored text NOT NULL)"),
            format!(
                "INSERT INTO {table} (id, stored) VALUES {}",
                (1..=3)
                    .map(|id| if id == failing {
                        format!("({id}, '{STORED}')")
                    } else {
                        format!("({id}, '{id}')")
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            format!(
                "CREATE VIEW {view} AS SELECT id, jsonb_build_object('id', id, 'n', stored::int) \
                 AS data FROM {table}"
            ),
        ] {
            let _: Vec<std::collections::HashMap<String, Value>> =
                adapter.execute_raw_query(&stmt).await.expect("fixture setup");
        }
    }
}

fn schema(sanitized: bool) -> CompiledSchema {
    let mut builder = TestSchemaBuilder::new().with_type(
        TestTypeBuilder::new("Note", "v_export_terminal_mid")
            .with_field(TestFieldBuilder::new("id", FieldType::Int).build())
            .with_nullable_field("n", FieldType::Int)
            .build(),
    );
    for route in ROUTES.map(|(route, _)| route).into_iter().chain(["absent"]) {
        let mut query = TestQueryBuilder::new(&format!("{route}Notes"), "Note")
            .returns_list(true)
            .with_sql_source(&format!("v_export_terminal_{route}"))
            .rest_stream(true)
            .build();
        query.rest_path = Some(format!("/{route}"));
        builder = builder.with_query(query);
    }
    let mut schema = builder.build();
    schema.rest_config = Some(RestConfig {
        enabled: true,
        ..RestConfig::default()
    });
    schema.security = Some(SecurityConfig {
        error_sanitization: Some(ErrorSanitizationConfig {
            enabled: sanitized,
            ..ErrorSanitizationConfig::default()
        }),
        ..SecurityConfig::default()
    });
    schema.build_indexes();
    schema
}

async fn start(sanitized: bool) -> Option<TestServer> {
    let url = try_database_url()?;
    let adapter = PostgresAdapter::new(&url).await.expect("connect to the test database");
    seed(&adapter).await;
    let config = ServerConfig {
        cors_enabled: false,
        ..ServerConfig::default()
    };
    Some(
        Box::pin(TestServer::start_with_config(config, schema(sanitized), Arc::new(adapter))).await,
    )
}

/// `GET /rest/v1/{route}` with `accept`: the status and the body.
async fn get(server: &TestServer, route: &str, accept: &str) -> (u16, bytes::Bytes) {
    let response = reqwest::Client::new()
        .get(format!("{}/rest/v1/{route}", server.url))
        .header("accept", accept)
        .send()
        .await
        .unwrap_or_else(|e| panic!("{route} {accept}: {e}"));
    let status = response.status().as_u16();
    (status, response.bytes().await.unwrap())
}

fn json_body(route: &str, body: &[u8]) -> Value {
    serde_json::from_slice(body)
        .unwrap_or_else(|e| panic!("{route}: not JSON ({e}): {}", String::from_utf8_lossy(body)))
}

/// The buffered read's error: its status, and the message its body carries.
async fn buffered_failure(server: &TestServer, route: &str) -> (u16, String) {
    let (status, body) = get(server, route, "application/json").await;
    let body = json_body(route, &body);
    assert!(status >= 400, "{route}: the buffered read fails: {body}");
    (status, body["error"]["message"].as_str().unwrap().to_string())
}

/// The terminal line's message against the buffered body's. Sanitized, they are the same
/// generic message, and neither carries the stored value or the database's text. Not
/// sanitized, each carries the database's text after the adapter's context, which names
/// the read path ("Query execution failed", "Streaming query failed mid-read").
fn assert_the_buffered_message(terminal: &str, buffered: &str, sanitized: bool, said: &str) {
    if sanitized {
        assert_eq!(terminal, buffered, "the buffered body's message");
        for text in [STORED, said] {
            assert!(!terminal.contains(text), "`{text}` is withheld: {terminal}");
        }
    } else {
        for message in [terminal, buffered] {
            assert!(message.starts_with("Database error: "), "{message}");
            assert!(message.ends_with(said), "{message}");
        }
    }
}

/// The NDJSON lines of `body`.
fn ndjson_lines(body: &[u8]) -> Vec<Value> {
    String::from_utf8(body.to_vec())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// The rows the database computed before the failing one, then the buffered body's message.
async fn assert_a_mid_stream_failure_ends_with_the_buffered_message(sanitized: bool) {
    let Some(server) = start(sanitized).await else {
        eprintln!("SKIP: DATABASE_URL not set");
        return;
    };
    let (_, message) = buffered_failure(&server, "mid").await;

    let (status, body) = get(&server, "mid", NDJSON).await;
    assert_eq!(status, 200, "NDJSON has begun before row 2");
    let lines = ndjson_lines(&body);
    assert_eq!(lines.len(), 2, "NDJSON: row 1, then the terminal line: {lines:?}");
    assert_eq!(lines[0], json!({"id": 1, "n": 1}), "NDJSON: row 1 first");
    assert_the_buffered_message(
        lines[1]["error"].as_str().unwrap(),
        &message,
        sanitized,
        DATABASE_TEXT,
    );

    let (status, body) = get(&server, "mid", CSV).await;
    assert_eq!(status, 200, "CSV has begun before row 2");
    let text = String::from_utf8(body.to_vec()).unwrap();
    let lines: Vec<&str> = text.trim_start_matches('\u{feff}').lines().collect();
    assert_eq!(lines.len(), 3, "CSV: header, row 1, the error line: {text}");
    let terminal = lines[2].strip_prefix("# error: ").unwrap_or_else(|| panic!("CSV: {text}"));
    assert_the_buffered_message(terminal, &message, sanitized, DATABASE_TEXT);

    // The control: a workbook is sent only once built, so its failure is an error body,
    // which the response's own sanitization already covers.
    let (status, body) = get(&server, "mid", XLSX).await;
    assert_eq!(status, 500, "a workbook is not sent");
    let body = json_body("mid", &body);
    let xlsx = body["error"]["message"].as_str().unwrap();
    if sanitized {
        for text in [STORED, DATABASE_TEXT] {
            assert!(!xlsx.contains(text), "XLSX: `{text}` is withheld: {xlsx}");
        }
    } else {
        assert!(xlsx.ends_with(DATABASE_TEXT), "XLSX: {xlsx}");
    }
}

#[tokio::test]
async fn an_exports_terminal_line_is_the_buffered_error_message() {
    assert_a_mid_stream_failure_ends_with_the_buffered_message(false).await;
}

#[tokio::test]
async fn an_exports_terminal_line_is_sanitized_as_the_buffered_error_is() {
    assert_a_mid_stream_failure_ends_with_the_buffered_message(true).await;
}

/// A read that fails before its first row (`/first`'s row 1, `/absent`'s missing view) has
/// sent nothing: each export answers the buffered read's error status, and its message as
/// [`assert_the_buffered_message`] holds it.
#[tokio::test]
async fn an_export_that_cannot_begin_answers_the_buffered_error() {
    for sanitized in [false, true] {
        let Some(server) = start(sanitized).await else {
            eprintln!("SKIP: DATABASE_URL not set");
            return;
        };
        for (route, said) in [("first", DATABASE_TEXT), ("absent", ABSENT_TEXT)] {
            let (status, message) = buffered_failure(&server, route).await;
            for accept in [NDJSON, CSV, XLSX] {
                let (export_status, body) = get(&server, route, accept).await;
                assert_eq!(export_status, status, "{route} {accept} sanitized={sanitized}");
                let body = json_body(route, &body);
                let export = body["error"]["message"].as_str().unwrap();
                assert_the_buffered_message(export, &message, sanitized, said);
            }
        }
    }
}
