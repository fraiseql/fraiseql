//! #811 regression: a REST export must emit every row exactly once, and terminate.
//!
//! The NDJSON, CSV and XLSX batch loops each advanced pagination by writing `limit` and
//! `offset` into a **clone of `variables`**. `execute_query_direct` reads limit/offset
//! only from `query_match.arguments` — its `variables` parameter feeds `enforce_authz`
//! and nothing else — so every batch re-issued the identical first-page query.
//!
//! One bug, two failure modes, selected by whether the page happens to fill:
//!
//! * **Truncation.** `rows.len() < batch_size` on the first pass, so the loop stops after one page.
//!   A 10,000-row export returns `default_page_size` rows with HTTP 200 and no error line — the
//!   caller believes it exported everything and has 1% of the data.
//! * **Non-termination.** `rows.len() == batch_size`, so the loop never sets `done`, re-issues the
//!   same query and re-emits the same rows forever. The response body grows without bound while
//!   pinning a database connection and a worker.
//!
//! **Why no existing test could see it:** `streaming/tests.rs` drives no batch loop at
//! all. Every test there is a pure-function unit test over `extract_rows`,
//! `error_ndjson_line` or `accepts_ndjson`. The loop needs a real database with more rows
//! than one page to express itself, and nothing in the suite had one.
//!
//! Both assertions here are about **distinct** ids, not row counts: a duplicate-emitting
//! loop and a correct loop produce the same count for the first page, and only the
//! identity of the rows separates them.
//!
//! Self-skips when no `DATABASE_URL` is set (no `#[ignore]`), so it is inert in the
//! database-free `test` leg and runs in the Dagger `integration: server` suite.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** creates and drops its own `tf_p13_export` fixture → run
//! `--test-threads=1`.
#![cfg(feature = "rest")]
#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr)] // Reason: test code — panics and skip diagnostics are acceptable

use std::{collections::HashSet, time::Duration};

use fraiseql_core::{
    db::postgres::PostgresAdapter,
    prelude::DatabaseAdapter as _,
    schema::{AutoParams, CompiledSchema, FieldType, RestConfig},
};
use fraiseql_server::server_config::ServerConfig;
use fraiseql_test_support::try_database_url;
use fraiseql_test_utils::schema_builder::{
    TestFieldBuilder, TestQueryBuilder, TestSchemaBuilder, TestTypeBuilder,
};
use serde_json::Value;

mod common;

use crate::common::server_harness::TestServer;

const TABLE: &str = "tf_p13_export";
const VIEW: &str = "v_p13_export";

/// Rows seeded. Must exceed `PAGE` by enough to need many batches — the defect is
/// invisible whenever one page covers the whole table.
const ROWS: usize = 10_000;
/// Both the batch size and the default page size, so the export needs `ROWS / PAGE`
/// round-trips and the *non-termination* mode is reachable with `?limit=PAGE`.
const PAGE: u64 = 100;

/// Any single export must finish well inside this. It exists so the non-termination
/// mode **fails** the test rather than hanging the suite.
const EXPORT_TIMEOUT: Duration = Duration::from_mins(1);

// ---------------------------------------------------------------------------
// Fixture
// ---------------------------------------------------------------------------

/// Create the table + view and seed `ROWS` rows with distinct ids.
async fn seed(adapter: &PostgresAdapter) {
    let stmts = vec![
        format!("DROP VIEW IF EXISTS {VIEW}"),
        format!("DROP TABLE IF EXISTS {TABLE}"),
        format!("CREATE TABLE {TABLE} (id bigint PRIMARY KEY, data jsonb NOT NULL)"),
        // Seeded in one statement: 10,000 individual INSERTs over the wire dominates
        // the test's runtime and teaches nothing.
        format!(
            "INSERT INTO {TABLE} (id, data) SELECT g, jsonb_build_object('id', g, 'label', \
             'row-' || g) FROM generate_series(1, {ROWS}) g"
        ),
        format!("CREATE VIEW {VIEW} AS SELECT id, data FROM {TABLE}"),
    ];

    for stmt in stmts {
        let _: Vec<std::collections::HashMap<String, Value>> =
            adapter.execute_raw_query(&stmt).await.expect("fixture setup");
    }
}

fn build_schema() -> CompiledSchema {
    let query = TestQueryBuilder::new("exports", "P13Export")
        .returns_list(true)
        .with_sql_source(VIEW)
        // #958: the streaming representations are a per-route opt-in.
        .rest_stream(true)
        .build();

    // The same rows behind a route that did **not** opt in (#958), so one server
    // serves both and the difference is the flag rather than the fixture.
    let mut plain = TestQueryBuilder::new("plainExports", "P13Plain")
        .returns_list(true)
        .with_sql_source(VIEW)
        .build();
    plain.rest_path = Some("/plain".to_string());

    // #1273: the same rows again behind a **relay** route that did opt in. Every export
    // this route was offered used to be refused, so nothing had ever executed one — and a
    // handler-level test over a canned adapter cannot say whether the SQL a relay route's
    // direct read builds actually runs.
    let mut relay = TestQueryBuilder::new("relayExports", "P13Relay")
        .returns_list(true)
        .relay(true)
        .relay_cursor_column("id")
        .with_sql_source(VIEW)
        .rest_stream(true)
        .build();
    relay.rest_path = Some("/relay".to_string());

    // #1282: a second streamable route on the same rows, named by the `?search=` cases.
    //
    // It used to carry `searchable.auto_params.has_where = true` and a note that "the three
    // routes above leave it at its default `false`". That default was the fixture builder's,
    // not the compiler's — #1290 corrected it, so a list query now declares `has_where` the
    // way every compiled one does and the assignment is gone. The route stays because
    // `a_search_narrows_an_export` and the refusal control below name its path.
    let mut searchable = TestQueryBuilder::new("searchExports", "P13Export")
        .returns_list(true)
        .with_sql_source(VIEW)
        .rest_stream(true)
        .build();
    searchable.rest_path = Some("/searchable".to_string());

    // #1283/#1290: the same rows behind a route that declares NO `where`, stated rather
    // than inherited.
    //
    // `[query_defaults] where = false`, or a per-query `auto_params.where = false`, compiles
    // to exactly this — a list query that pages and sorts and accepts no client filter. It is
    // the case half of `a_route_that_declares_no_where_refuses_a_filter_rather_than_dropping_it`,
    // and it has to be spelled out: while the builder defaulted every flag to `false`, this
    // shape was what every fixture in the file accidentally had, so the test that needed it
    // could not say so and the other 24 were describing a route no project compiles.
    let mut unfiltered = TestQueryBuilder::new("unfilteredExports", "P13Export")
        .returns_list(true)
        .with_sql_source(VIEW)
        .rest_stream(true)
        .auto_params(AutoParams {
            has_where: false,
            ..AutoParams::all()
        })
        .build();
    unfiltered.rest_path = Some("/unfiltered".to_string());

    let mut schema = TestSchemaBuilder::new()
        .with_type(
            TestTypeBuilder::new("P13Export", VIEW)
                .with_field(TestFieldBuilder::new("id", FieldType::Int).build())
                .with_field(TestFieldBuilder::new("label", FieldType::String).build())
                .build(),
        )
        .with_type(
            TestTypeBuilder::new("P13Plain", VIEW)
                .with_field(TestFieldBuilder::new("id", FieldType::Int).build())
                .with_field(TestFieldBuilder::new("label", FieldType::String).build())
                .build(),
        )
        .with_type(
            TestTypeBuilder::new("P13Relay", VIEW)
                .relay_node()
                .with_field(TestFieldBuilder::new("id", FieldType::Int).build())
                .with_field(TestFieldBuilder::new("label", FieldType::String).build())
                .build(),
        )
        .with_query(query)
        .with_query(plain)
        .with_query(relay)
        .with_query(searchable)
        .with_query(unfiltered)
        .build();

    schema.rest_config = Some(RestConfig {
        enabled: true,
        default_page_size: PAGE,
        ndjson_batch_size: PAGE,
        ..RestConfig::default()
    });
    schema.build_indexes();
    schema
}

async fn start() -> Option<TestServer> {
    start_with_export(fraiseql_server::routes::rest::export_config::ExportConfig::default()).await
}

/// Start a server whose `[export]` table is `export`.
///
/// #917: until this phase there was no way to write such a test, because there was no
/// deserialization site for `ExportConfig` anywhere — every consumer built its own
/// `::default()`, so an operator's `[export]` table reached nothing.
async fn start_with_export(
    export: fraiseql_server::routes::rest::export_config::ExportConfig,
) -> Option<TestServer> {
    let url = try_database_url()?;
    let adapter = PostgresAdapter::new(&url).await.expect("connect to the test database");
    seed(&adapter).await;

    let config = ServerConfig {
        export,
        // #874: production validate() refuses cors_enabled=true + empty origins
        cors_enabled: false,
        ..ServerConfig::default()
    };

    Some(Box::pin(TestServer::start_with_config(&url, config, build_schema())).await)
}

/// Issue an export and return the raw body, failing the test if it does not terminate.
///
/// The timeout is the point: against the non-terminating mode this returns an error
/// instead of hanging the run.
async fn export(base: &str, accept: &str, query: &str) -> String {
    let request = reqwest::Client::new()
        .get(format!("{base}/rest/v1/exports{query}"))
        .header("accept", accept)
        .timeout(EXPORT_TIMEOUT)
        .send();

    let response = tokio::time::timeout(EXPORT_TIMEOUT, request)
        .await
        .unwrap_or_else(|_| panic!("{accept}: export did not terminate within {EXPORT_TIMEOUT:?}"))
        .unwrap_or_else(|e| panic!("{accept}: export request failed: {e}"));

    assert!(
        response.status().is_success(),
        "{accept}: export should succeed, got {}",
        response.status()
    );

    tokio::time::timeout(EXPORT_TIMEOUT, response.text())
        .await
        .unwrap_or_else(|_| {
            panic!("{accept}: export body did not terminate within {EXPORT_TIMEOUT:?}")
        })
        .unwrap_or_else(|e| panic!("{accept}: reading the export body failed: {e}"))
}

/// The `id` of every NDJSON line, in order.
fn ndjson_ids(body: &str) -> Vec<i64> {
    body.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|line| {
            let row: Value = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("NDJSON line is not JSON ({e}): {line}"));
            assert!(row.get("error").is_none(), "export emitted an error line: {line}");
            row.get("id")
                .and_then(Value::as_i64)
                .unwrap_or_else(|| panic!("NDJSON row carries no id: {line}"))
        })
        .collect()
}

/// The first CSV column of every data row (header skipped), parsed as an id.
///
/// Gated to match its only caller: without it, `--features rest` alone (no `export-csv`)
/// leaves this dead and `-D dead-code` fails the build. No CI leg runs that exact
/// combination today, which is what made it latent rather than red.
#[cfg(feature = "export-csv")]
fn csv_ids(body: &str) -> Vec<i64> {
    let mut lines = body.trim_start_matches('\u{feff}').lines().filter(|l| !l.trim().is_empty());
    let header = lines.next().unwrap_or_else(|| panic!("CSV export carried no header"));
    let id_col = header
        .split(',')
        .position(|c| c.trim().trim_matches('"') == "id")
        .unwrap_or_else(|| panic!("CSV header has no `id` column: {header}"));

    lines
        .map(|line| {
            let cell =
                line.split(',').nth(id_col).unwrap_or_else(|| panic!("short CSV row: {line}"));
            cell.trim()
                .trim_matches('"')
                .parse()
                .unwrap_or_else(|e| panic!("CSV id cell is not a number ({e}): {line}"))
        })
        .collect()
}

/// Assert an id list is exactly `1..=ROWS`, each appearing once.
fn assert_complete_and_distinct(kind: &str, ids: &[i64]) {
    let distinct: HashSet<i64> = ids.iter().copied().collect();

    assert_eq!(
        ids.len(),
        distinct.len(),
        "{kind}: export emitted {} rows but only {} distinct ids — the batch loop is \
         re-issuing the same page",
        ids.len(),
        distinct.len()
    );
    assert_eq!(
        ids.len(),
        ROWS,
        "{kind}: expected all {ROWS} rows, got {} — the batch loop stopped after one page",
        ids.len()
    );
    let expected: HashSet<i64> = (1..=i64::try_from(ROWS).unwrap()).collect();
    assert_eq!(distinct, expected, "{kind}: the exported id set is not the seeded id set");
}

// ---------------------------------------------------------------------------
// The contract
// ---------------------------------------------------------------------------

/// #811: an NDJSON export must emit every row exactly once.
#[tokio::test]
async fn an_ndjson_export_emits_every_row_exactly_once() {
    let Some(server) = start().await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };

    let body = export(&server.url, "application/x-ndjson", "").await;
    assert_complete_and_distinct("NDJSON", &ndjson_ids(&body));
}

/// #811's non-termination mode: `?limit=` equal to the batch size must still terminate.
///
/// This is the shape that made a single unauthenticated GET a denial of service: with
/// `rows.len() == batch_size` the loop never set `done`, so it re-emitted the same page
/// forever. `?limit=100` is legal under stock defaults and was asserted permitted by an
/// existing test.
#[tokio::test]
async fn an_export_whose_limit_equals_the_batch_size_terminates() {
    let Some(server) = start().await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };

    let body = export(&server.url, "application/x-ndjson", &format!("?limit={PAGE}")).await;
    let ids = ndjson_ids(&body);
    let distinct: HashSet<i64> = ids.iter().copied().collect();

    assert_eq!(
        ids.len(),
        distinct.len(),
        "an export bounded by ?limit={PAGE} re-emitted rows: {} emitted, {} distinct",
        ids.len(),
        distinct.len()
    );
    assert_eq!(
        ids.len(),
        usize::try_from(PAGE).unwrap(),
        "?limit={PAGE} must bound the export to {PAGE} rows, got {}",
        ids.len()
    );
}

/// #811: `?limit=` bounds the export total, and the bound is honoured across batches.
#[tokio::test]
async fn an_export_limit_bounds_the_total_across_batches() {
    let Some(server) = start().await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };

    // Deliberately not a multiple of the page size: the final partial batch is where an
    // off-by-one in the remaining-rows arithmetic shows up.
    let limit = PAGE * 3 + 7;
    let body = export(&server.url, "application/x-ndjson", &format!("?limit={limit}")).await;
    let ids = ndjson_ids(&body);

    assert_eq!(
        ids.len(),
        usize::try_from(limit).unwrap(),
        "?limit={limit} must yield exactly {limit} rows, got {}",
        ids.len()
    );
    assert_eq!(
        ids.iter().copied().collect::<HashSet<i64>>().len(),
        usize::try_from(limit).unwrap(),
        "?limit={limit} yielded duplicate rows"
    );
}

/// #811: the CSV export shares the defect and must share the fix.
#[cfg(feature = "export-csv")]
#[tokio::test]
async fn a_csv_export_emits_every_row_exactly_once() {
    let Some(server) = start().await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };

    let body = export(&server.url, "text/csv", "").await;
    assert_complete_and_distinct("CSV", &csv_ids(&body));
}

/// #811: the XLSX builder shares the defect and must share the fix.
///
/// **This assertion is deliberately coarser than its NDJSON and CSV siblings, and the
/// reason is worth stating.** An `.xlsx` is a zip archive; asserting an exact row count
/// means parsing the workbook, and the only zip crate in the tree arrives via
/// `rust_xlsxwriter` under `export-xlsx` — making it a dev-dependency would compile zip
/// into every test build of this crate, including the ones that never touch XLSX.
///
/// So this test pins the two properties that the shared pagination driver actually puts
/// at risk, both of which are fully visible in the response envelope:
///
/// * **termination** — the duplicating loop never returns, so the timeout catches it;
/// * **not truncated** — a single-page (`PAGE`-row) workbook is roughly two orders of magnitude
///   smaller than a `ROWS`-row one, so a floor well above the former and well below the latter
///   separates them unambiguously.
///
/// Exact-count coverage for the driver itself lives in the unit tests over
/// `set_export_page`, and end-to-end in the two text formats above, which exercise the
/// same driver.
#[cfg(feature = "export-xlsx")]
#[tokio::test]
async fn an_xlsx_export_is_neither_truncated_nor_endless() {
    /// A `PAGE`-row workbook measures a few `KiB`; a `ROWS`-row one measures hundreds.
    /// Any value between the two separates truncated from complete.
    const TRUNCATION_FLOOR: usize = 50_000;

    let Some(server) = start().await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };

    let request = reqwest::Client::new()
        .get(format!("{}/rest/v1/exports", server.url))
        .header("accept", "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet")
        .timeout(EXPORT_TIMEOUT)
        .send();

    let response = tokio::time::timeout(EXPORT_TIMEOUT, request)
        .await
        .expect("XLSX export did not terminate")
        .expect("XLSX export request failed");
    assert!(
        response.status().is_success(),
        "XLSX export should succeed, got {}",
        response.status()
    );

    let bytes = tokio::time::timeout(EXPORT_TIMEOUT, response.bytes())
        .await
        .expect("XLSX body did not terminate")
        .expect("reading the XLSX body failed");

    // `PK` magic — a sanity check that we measured a workbook and not an error page.
    assert_eq!(bytes.get(..2), Some(&b"PK"[..]), "XLSX export did not return a zip archive");
    assert!(
        bytes.len() > TRUNCATION_FLOOR,
        "XLSX export is {} bytes — consistent with a single {PAGE}-row page rather than \
         all {ROWS} rows",
        bytes.len()
    );
}

// ---------------------------------------------------------------------------
// #917 — the `[export]` table must reach the transport
// ---------------------------------------------------------------------------

/// A configured `csv_delimiter` must appear in the served CSV.
///
/// The CSV handler built its own `ExportConfig::default()`, under a comment conceding
/// that "TOML-driven `ExportConfig` loading is a later phase" — so this key, and the six
/// beside it, were accepted by the config parser and then ignored. The assertion is on
/// the delimiter *in the bytes*, because the config object being correct proves nothing
/// about the config object the handler used.
#[cfg(feature = "export-csv")]
#[tokio::test]
async fn a_configured_csv_delimiter_reaches_the_served_csv() {
    use fraiseql_server::routes::rest::export_config::ExportConfig;

    let Some(server) = start_with_export(ExportConfig {
        csv_delimiter: ';',
        ..ExportConfig::default()
    })
    .await
    else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };

    let body = export(&server.url, "text/csv", "?limit=5").await;
    let header = body
        .trim_start_matches('\u{feff}')
        .lines()
        .next()
        .expect("CSV export carried no header");

    assert!(
        header.contains(';'),
        "the configured ';' delimiter did not reach the CSV writer; header: {header:?}"
    );
    assert!(
        !header.contains(','),
        "the default ',' delimiter is still in use; header: {header:?}"
    );
}

/// The `export_formats` kill-switch must actually refuse a disabled format.
///
/// This is the field's first consumer. `406` rather than `404`: the resource exists and
/// the route answers — it is the requested representation the server declines.
#[cfg(all(feature = "export-csv", feature = "export-xlsx"))]
#[tokio::test]
async fn a_disabled_export_format_is_refused_while_the_enabled_one_still_serves() {
    use fraiseql_server::routes::rest::export_config::{ExportConfig, ExportFormat};

    let Some(server) = start_with_export(ExportConfig {
        export_formats: vec![ExportFormat::Csv],
        ..ExportConfig::default()
    })
    .await
    else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };

    let client = reqwest::Client::builder().timeout(EXPORT_TIMEOUT).build().unwrap();

    let refused = client
        .get(format!("{}/rest/v1/exports?limit=5", server.url))
        .header("accept", "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet")
        .send()
        .await
        .expect("XLSX request");
    let status = refused.status();
    let body = refused.text().await.unwrap_or_default();
    assert_eq!(
        status,
        reqwest::StatusCode::NOT_ACCEPTABLE,
        "a disabled format must be refused, not served; body: {body}"
    );
    assert!(
        body.contains("EXPORT_FORMAT_DISABLED"),
        "the refusal must name its reason; body: {body}"
    );

    // The control: the enabled format still serves, so the test above cannot be
    // satisfied by a server that refuses every export.
    let allowed = client
        .get(format!("{}/rest/v1/exports?limit=5", server.url))
        .header("accept", "text/csv")
        .send()
        .await
        .expect("CSV request");
    assert_eq!(
        allowed.status(),
        reqwest::StatusCode::OK,
        "the format left enabled must still serve"
    );
}

// ---------------------------------------------------------------------------
// `rest_stream` — the per-route opt-in (#958)
// ---------------------------------------------------------------------------

/// One request for a streaming representation on a route that did not opt in.
async fn request_export(base: &str, path: &str, accept: &str) -> (reqwest::StatusCode, String) {
    let response = reqwest::Client::new()
        .get(format!("{base}/rest/v1{path}"))
        .header("accept", accept)
        .timeout(EXPORT_TIMEOUT)
        .send()
        .await
        .unwrap_or_else(|e| panic!("{accept} {path}: request failed: {e}"));
    let status = response.status();
    (status, response.text().await.expect("response body"))
}

/// A route without `rest_stream = true` refuses every streaming representation
/// with `406`, and says which flag would offer it.
///
/// Refusing rather than substituting the JSON envelope is the point. A client that
/// sends `Accept: application/x-ndjson` is asking to be handed a dataset; quietly
/// answering with one page of a different representation is #811's failure mode
/// wearing a different header — the caller believes it exported everything.
#[tokio::test]
async fn a_route_without_rest_stream_refuses_every_streaming_representation() {
    let Some(server) = start().await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };

    for accept in [
        "application/x-ndjson",
        "text/csv",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    ] {
        let (status, body) = request_export(&server.url, "/plain", accept).await;
        assert_eq!(
            status,
            reqwest::StatusCode::NOT_ACCEPTABLE,
            "{accept}: a route that did not opt in must refuse, got {status} {body}"
        );
        assert!(
            body.contains("rest_stream"),
            "{accept}: the refusal must name the flag that would offer it, got {body}"
        );
    }
}

/// The opt-in gates the *streaming* representations only: the same route still
/// serves its JSON envelope. A flag that turned the route off would be a different,
/// much blunter feature.
#[tokio::test]
async fn a_route_without_rest_stream_still_serves_json() {
    let Some(server) = start().await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };

    let (status, body) = request_export(&server.url, "/plain", "application/json").await;
    assert_eq!(
        status,
        reqwest::StatusCode::OK,
        "the JSON representation must be unaffected: {body}"
    );
    let parsed: Value = serde_json::from_str(&body).expect("JSON body");
    assert!(
        parsed
            .get("data")
            .and_then(Value::as_array)
            .is_some_and(|rows| !rows.is_empty()),
        "the JSON representation must still return rows: {body}"
    );
}

// ---------------------------------------------------------------------------
// #1274: the header names the columns the rows were projected by
// ---------------------------------------------------------------------------

/// #1274 over the wire: a repeated `?select=` must not head the file with a column no
/// row can fill.
///
/// CSV and XLSX built their header from the raw `?select=` string while the rows were
/// projected from `params.field_selection`, and the two resolved a repeat in opposite
/// directions — the extractor assigns (`"select" => select_raw = Some(value)`, last-wins)
/// and the header parser searched (`.find(|(k, _)| *k == "select")`, first-wins). The
/// export therefore answered `200` with a header naming `id` over a column that was empty
/// in every row, indistinguishable from a table where the value is genuinely `NULL`
/// throughout. The header now comes from the projection, in `helpers::export_columns`.
///
/// The unit suite (`routes::rest::streaming::export_header_tests`) drives both writers
/// directly and on the **required** leg. This case is the one that reproduces the request
/// as the issue measured it — over HTTP, against real PostgreSQL, through the router's
/// own `Accept` dispatch — so a regression in *which handler serves `text/csv`* is caught
/// too, and not only one in the handler itself.
#[cfg(feature = "export-csv")]
#[tokio::test]
async fn a_repeated_select_heads_the_served_csv_with_the_projected_column() {
    let Some(server) = start().await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };

    // Two *different* fields: a repeat naming the same column would agree under either
    // resolution and prove nothing.
    let body = export(&server.url, "text/csv", "?select=id&select=label&limit=3").await;
    let body = body.trim_start_matches('\u{feff}');
    let mut lines = body.lines();

    assert_eq!(
        lines.next().expect("CSV export carried no header"),
        "label",
        "a repeated `?select=` projects last-wins, so `label` is what the rows carry and \
         what the header must name; `id` heads a column empty on every row: {body:?}"
    );

    let data: Vec<&str> = lines.filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(data.len(), 3, "`?limit=3` bounds the export total: {body:?}");
    for row in &data {
        assert!(
            !row.trim().is_empty() && *row != "\"\"",
            "every cell under the header must carry the projected value, not the empty \
             string a missing key renders as: {body:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Relay routes (#1273)
// ---------------------------------------------------------------------------

/// #1273: a `relay = true` route with `rest_stream = true` exports the whole relation.
///
/// Every export this route was offered answered `400 pagination not available for export`,
/// including one carrying no pagination parameter — the refusal read the *resolved* plan,
/// and resolving a relay request that names no cursor still fills `first` with
/// `default_page_size`. So no relay export had ever executed, and the handler-level pair
/// that proves the refusal is lifted runs over a canned adapter: it cannot say whether the
/// SQL a relay route's direct read builds is valid. This is the half that does.
///
/// `ROWS`, not `PAGE`: an export is the whole relation, and the plan this used to be
/// refused for was one page of it. The two numbers differ by two orders of magnitude, so a
/// regression that quietly served the plan is a failure here rather than a rounding error.
#[tokio::test]
async fn a_relay_route_exports_every_row_exactly_once() {
    let Some(server) = start().await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };

    let (status, body) = request_export(&server.url, "/relay", "application/x-ndjson").await;
    assert_eq!(
        status,
        reqwest::StatusCode::OK,
        "a bare export request on a relay route names no cursor, so there is no page to \
         refuse it for: {body}"
    );

    let ids = ndjson_ids(&body);
    assert_eq!(ids.len(), ROWS, "a relay route's export is the whole relation, not one page");
    assert_eq!(
        ids.iter().copied().collect::<HashSet<i64>>().len(),
        ROWS,
        "the relay export re-emitted rows"
    );
}

/// The half that must not move: a cursor **position** the client actually sent is refused.
///
/// Differs from the case above by one query parameter. Without it, deleting the cursor rule
/// outright would satisfy the suite.
///
/// `?first=` left this list in #1278. It is the cursor family's **count**, and a count bounds
/// an export's total rather than asking for a page — see
/// `a_relay_export_is_bounded_by_the_count_the_client_sent` below, which is the case that keeps
/// the two halves apart.
#[tokio::test]
async fn a_relay_route_refuses_an_export_that_asked_for_a_page() {
    let Some(server) = start().await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };

    for query in [
        "?after=Y3Vyc29yOjE%3D",
        "?last=10",
        "?before=Y3Vyc29yOjE%3D",
    ] {
        let (status, body) =
            request_export(&server.url, &format!("/relay{query}"), "application/x-ndjson").await;
        assert_eq!(
            status,
            reqwest::StatusCode::BAD_REQUEST,
            "{query} asks to be on a page, which an export cannot honour: {body}"
        );
        assert!(
            body.contains("pagination not available"),
            "{query}: the refusal states its own diagnosis: {body}"
        );
    }
}

/// #1282: `?search=` is honoured by an export — the half of that claim only a database can
/// answer.
///
/// The exhaustive destructure in `refuse_unstreamable_request` forced a disposition for every
/// field of `ExtractedParams`, and `search_query` was the one that could not be settled by
/// reading: parsed and validated by the extractor, with no export-path consumer visible at the
/// gate and no refusal branch. That is exactly the shape `embedding_filters` had until #1275,
/// so "no issue names it" was not an answer.
///
/// It resolves to *honoured*: `resolve_get_query` builds the full-text clause
/// (`build_fts_where_clause`) into `arguments["where"]` before a representation is chosen, and
/// `export_rows` streams that same `QueryMatch`, removing only `limit`. Nothing pinned that —
/// the suite's only previous mention of the field was `search_query: None` in a fixture.
///
/// **Why `row-42` discriminates.** Measured against this fixture:
/// `to_tsvector(label) @@ websearch_to_tsquery('row-42')` matches exactly one of the 10,000
/// seeded labels, id 42. So a dropped `?search=` yields `ROWS` ids and an honoured one yields
/// `[42]` — two orders of magnitude apart. (A bare `websearch_to_tsquery('42')` matches none of
/// them, which is why the term carries its prefix.)
///
/// **Why the route is `/searchable`.** The clause reaches the SQL only on a query declaring
/// `auto_params.has_where` (`resolve_root_read`). Every list route here declares it now that
/// the fixture builder follows the compiler (#1290), so `/exports` would serve this case just
/// as well; `/searchable` is kept because this test and the refusal control below name it, and
/// moving them would change what two suites are about for no gain. The one route that would
/// still fail is `/unfiltered`, which declares no `where` on purpose — see
/// `a_route_that_declares_no_where_refuses_a_filter_rather_than_dropping_it`.
///
/// **Why no `?sort=` is named.** This used to carry `&sort=id` as a workaround: without an
/// explicit sort, `?search=` answered 400 on every representation, because the implicit
/// relevance ordering emitted `[{"_relevance":"desc"}]`, which no consumer parses (#1284).
/// That is fixed — the default path ranks by `ts_rank` — so the case now exercises the
/// spelling a client actually writes. It asserts nothing about the *order*, which is
/// `rest_search_relevance_e2e_pg`'s subject; one row matches, so there is no order to see.
///
/// One representation is enough for the clause itself: it is merged before a representation is
/// chosen, so NDJSON, CSV and XLSX cannot differ on it. The JSON control is there to show the
/// narrowing is the query's, not the export writer's.
#[tokio::test]
async fn a_search_narrows_an_export() {
    let Some(server) = start().await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };

    let (status, body) =
        request_export(&server.url, "/searchable?search=row-42", "application/x-ndjson").await;
    assert_eq!(status, reqwest::StatusCode::OK, "the export should succeed: {body}");
    assert_eq!(
        ndjson_ids(&body),
        vec![42],
        "an export must honour `?search=`; emitting the whole relation instead is the \
         accept-validate-discard shape #1268, #1273, #1274 and #1275 each were"
    );

    let (json_status, json_body) =
        request_export(&server.url, "/searchable?search=row-42", "application/json").await;
    assert_eq!(
        json_status,
        reqwest::StatusCode::OK,
        "the JSON control should succeed: {json_body}"
    );
    assert!(
        json_body.contains("row-42") && !json_body.contains("row-1\""),
        "the same search narrows the JSON representation to the same single row: {json_body}"
    );
}

/// #1278: a relay export can be bounded, by the cursor family's count.
///
/// Before this, it could not be bounded at all: `?limit=` is refused on a relay route by the
/// cross-pagination guard as the wrong vocabulary, and `?first=` was refused by the export gate
/// as a page request. So an offset export could be sampled and a relay export was the whole
/// relation or nothing — a difference in capability between the two route shapes rather than in
/// spelling.
///
/// The rule the export gate actually applies, stated properly, is *a count bounds an export; a
/// position or a direction cannot mean anything to one*. `?limit=` (offset family) has been the
/// count since #811; `?first=` is the cursor family's.
///
/// **Why 10 discriminates.** `ROWS` is 10,000 and `PAGE` is 100, so an ignored bound answers
/// 10,000 and a bound clamped to a page answers 100. Three orders of magnitude apart, and the
/// clamped case is the one that matters: `export_rows` applies the total to the *stream*, not to
/// the query, precisely so `max_page_size` cannot cap an export.
#[tokio::test]
async fn a_relay_export_is_bounded_by_the_count_the_client_sent() {
    let Some(server) = start().await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };

    let (status, body) =
        request_export(&server.url, "/relay?first=10", "application/x-ndjson").await;
    assert_eq!(
        status,
        reqwest::StatusCode::OK,
        "`?first=10` bounds a relay export's total, as `?limit=10` does an offset one's: {body}"
    );

    let ids = ndjson_ids(&body);
    assert_eq!(
        ids.len(),
        10,
        "bounded by the count as sent — not the whole relation ({ROWS}) and not one page ({PAGE})"
    );
    assert_eq!(
        ids.iter().copied().collect::<HashSet<i64>>().len(),
        10,
        "and the bounded export still emits each row once"
    );
}

/// #1283: a client filter a route cannot apply is **refused**, not dropped.
///
/// `resolve_root_read` composes `arguments["where"]` only when the query declares
/// `auto_params.has_where`. The REST extractor has already confirmed the field exists on
/// the return type and coerced the value to its type by then, so on a query without the
/// flag a filter passes every check a client can observe and is discarded by one it
/// cannot see — `200`, and the whole relation, with nothing in the body, the headers or
/// the logs to say so.
///
/// **Why the two routes discriminate.** `/searchable` and `/unfiltered` are the same view,
/// the same type and the same server; they differ in `auto_params.has_where` and in
/// nothing else. So a repair that merely stops the error cannot pass this: the control
/// has to keep narrowing to one row while the case answers `400`.
///
/// ⚠ The case route used to be `/exports`, which had `has_where = false` **by accident**:
/// `TestQueryBuilder` left every auto-param at `Default` while the compiler gives a list
/// query all four (#1290). So this test read as "the ordinary route refuses" when what it
/// actually showed was "a route no project compiles refuses", and every other case in this
/// file was describing that same impossible route. `/unfiltered` now declares the
/// restriction — the shape `[query_defaults] where = false` really does emit — and this is
/// the only test in the leg whose answer moved when the default was corrected, which is
/// what identified it.
///
/// **Why NDJSON and not the JSON envelope.** A dropped filter on the JSON path is capped
/// at `PAGE` (100) rows and `row-42` is inside the first page, so the unfiltered answer
/// *contains* the row that was asked for — the two outcomes differ only in a count. An
/// export applies no page bound, so a dropped filter answers `ROWS` (10,000) and an
/// honoured one answers 1. The JSON case is asserted too, on the status rather than the
/// body, because the refusal is representation-independent: it is the same read.
///
/// **Why `?search=` is in the list.** It is a client filter that reaches the SQL as a
/// `where` argument (`build_fts_where_clause`, merged in `resolve_get_query`), so it is
/// governed by the same flag and was dropped in the same way — see
/// `a_search_narrows_an_export`, which has to use `/searchable` for exactly this reason.
#[tokio::test]
async fn a_route_that_declares_no_where_refuses_a_filter_rather_than_dropping_it() {
    let Some(server) = start().await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };

    // The control, on the route that declares the flag: the filter narrows.
    let (status, body) =
        request_export(&server.url, "/searchable?label=row-42", "application/x-ndjson").await;
    assert_eq!(status, reqwest::StatusCode::OK, "the control export should succeed: {body}");
    assert_eq!(
        ndjson_ids(&body),
        vec![42],
        "control: a route declaring `has_where` applies the filter it accepted"
    );

    // The case: the same filters, the same rows, a route that declares no `where`.
    for query in [
        "?label=row-42",
        "?label[eq]=row-42",
        "?filter=%7B%22label%22%3A%7B%22eq%22%3A%22row-42%22%7D%7D",
        "?search=row-42",
    ] {
        for accept in ["application/x-ndjson", "application/json"] {
            let (status, body) =
                request_export(&server.url, &format!("/unfiltered{query}"), accept).await;
            assert_eq!(
                status,
                reqwest::StatusCode::BAD_REQUEST,
                "{accept} {query}: a filter this query cannot apply must be refused, not \
                 dropped under a 200 carrying the whole relation: {body}"
            );
            assert!(
                body.contains("unfilteredExports"),
                "{accept} {query}: the refusal names the query whose configuration refuses \
                 it, so the operator knows where to look: {body}"
            );
        }
    }
}
