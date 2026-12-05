//! What an export is charged, as the request's meter sees it.
//!
//! The export is scored by the REST layer over its total (`routes::rest::cost::export_cost`)
//! and charged before the statement opens; the engine's streamed read is the caller's to
//! charge (`Executor::stream_query_direct`). That charge covers the first batch of
//! `ndjson_batch_size` rows, and each later batch is charged as a page of that many rows
//! before its first row is delivered (`routes::stream_cost`), in every representation: a
//! streamed one ends with a terminal record after the rows before the refusal, and an XLSX
//! workbook, built before it is sent, answers the refusal's own status.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // Reason: test code, panics acceptable

use std::sync::{Arc, Mutex};

use axum::http::HeaderMap;
use fraiseql_core::{
    db::types::JsonbValue,
    error::FraiseQLError,
    runtime::Executor,
    schema::{CompiledSchema, FieldType, RestConfig},
    security::CostMeter,
};
use fraiseql_test_utils::{
    failing_adapter::FailingAdapter,
    schema_builder::{TestFieldBuilder, TestQueryBuilder, TestTypeBuilder},
};
use futures::StreamExt as _;
use serde_json::json;

use super::{NdjsonBody, handle_ndjson_get};
use crate::routes::rest::{
    handler::{RestError, RestHandler},
    resource::RestRouteTable,
};

/// The export batch size the route is configured with.
pub(super) const BATCH: u64 = 2;

/// An export with no total: `1 + 2 fields x the page ceiling of 100`.
const UNBOUNDED_EXPORT: u64 = 1 + 2 * 100;

/// A batch after the first: `1 + 2 fields x a page of BATCH rows`.
const ONE_BATCH: u64 = 1 + 2 * BATCH;

/// Every charge the meter was asked for, in order.
#[derive(Debug, Default)]
pub(super) struct RecordingMeter {
    charges: Mutex<Vec<u64>>,
}

impl RecordingMeter {
    pub(super) fn charges(&self) -> Vec<u64> {
        self.charges.lock().unwrap().clone()
    }
}

impl CostMeter for RecordingMeter {
    fn charge(&self, cost: u64) -> fraiseql_core::error::Result<()> {
        self.charges.lock().unwrap().push(cost);
        Ok(())
    }
}

/// A streamable `posts` route over `v_post`.
pub(super) fn export_schema() -> CompiledSchema {
    let mut posts = TestQueryBuilder::new("posts", "Post")
        .returns_list(true)
        .with_sql_source("v_post")
        .build();
    posts.rest_stream = true;

    let post = TestTypeBuilder::new("Post", "v_post")
        .with_field(TestFieldBuilder::new("title", FieldType::String).build())
        .with_field(TestFieldBuilder::new("pk_post_id", FieldType::Int).build())
        .build();

    let mut schema = CompiledSchema::new();
    schema.queries.push(posts);
    schema.types.push(post);
    schema.rest_config = Some(RestConfig {
        enabled: true,
        require_auth: false,
        ndjson_batch_size: BATCH,
        ..RestConfig::default()
    });
    schema.build_indexes();
    schema
}

pub(super) fn canned_rows(count: usize) -> Vec<JsonbValue> {
    (1..=count)
        .map(|n| JsonbValue::new(json!({ "pk_post_id": n, "title": format!("row-{n}") })))
        .collect()
}

pub(super) fn executor_over(schema: &CompiledSchema, rows: Vec<JsonbValue>) -> Arc<Executor> {
    let adapter = Arc::new(FailingAdapter::new().with_response("v_post", rows));
    Arc::new(Executor::new(schema.clone(), adapter))
}

/// Drive the real NDJSON export over `executor`, charging `meter`, and return its body.
pub(super) async fn ndjson_export(
    executor: &Arc<Executor>,
    schema: &CompiledSchema,
    meter: Arc<dyn CostMeter>,
    query_pairs: &[(&str, &str)],
) -> Result<String, RestError> {
    let route_table = RestRouteTable::from_compiled_schema(schema).unwrap();
    let rest_config = schema.rest_config.clone().unwrap();
    let handler =
        RestHandler::new(executor, schema, &rest_config, &route_table).with_cost_meter(Some(meter));

    let response = Box::pin(handle_ndjson_get(
        &handler,
        "/posts",
        query_pairs,
        &HeaderMap::new(),
        None,
        &Arc::new(crate::config::error_sanitization::ErrorSanitizer::new(
            crate::config::error_sanitization::ErrorSanitizationConfig::default(),
        )),
    ))
    .await?;

    let NdjsonBody::Stream(mut stream) = response.body;
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        bytes.extend_from_slice(&chunk.expect("the NDJSON stream is infallible"));
    }
    Ok(String::from_utf8(bytes).expect("NDJSON output is UTF-8"))
}

/// The meter sees the export's score, once: the streamed read adds no charge of its own.
#[tokio::test]
async fn an_export_is_charged_its_score_once() {
    let schema = export_schema();
    let executor = executor_over(&schema, canned_rows(2));
    let meter = Arc::new(RecordingMeter::default());

    let body = ndjson_export(&executor, &schema, Arc::clone(&meter) as _, &[("limit", "2")])
        .await
        .unwrap_or_else(|err| panic!("{}: {}", err.status, err.message));

    assert_eq!(body.lines().count(), 2, "{body:?}");
    assert_eq!(meter.charges(), vec![1 + 2 * 2], "1 + 2 fields x a total of 2 rows, once");
}

/// The same refusal as a buffered read's, before any byte: the meter refusing the
/// export's score refuses the export.
#[tokio::test]
async fn an_export_the_meter_refuses_sends_nothing() {
    #[derive(Debug)]
    struct Spent;
    impl CostMeter for Spent {
        fn charge(&self, cost: u64) -> fraiseql_core::error::Result<()> {
            Err(FraiseQLError::CostExceeded {
                message: "spent".to_string(),
                cost,
                limit: 0,
                retry_after_secs: Some(7),
            })
        }
    }

    let schema = export_schema();
    let executor = executor_over(&schema, canned_rows(2));

    let err = ndjson_export(&executor, &schema, Arc::new(Spent), &[])
        .await
        .expect_err("a refused export opens no stream");

    assert_eq!(err.status, axum::http::StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(err.retry_after_secs.map(std::num::NonZeroU32::get), Some(7));
}

/// The meter `acme`'s registry lends, its window [`UNBOUNDED_EXPORT`] plus one batch: the
/// export, then its second batch, fit; its third does not.
fn tenant_window_meter() -> Arc<dyn CostMeter> {
    use crate::routes::graphql::{TenantExecutorRegistry, tenant_registry::TenantQuota};

    let schema = export_schema();
    let executor = executor_over(&schema, Vec::new());
    let registry = Arc::new(TenantExecutorRegistry::new(Arc::new(arc_swap::ArcSwap::from(
        Arc::clone(&executor),
    ))));
    #[allow(clippy::cast_possible_truncation)] // Reason: a test window of a few hundred units
    let window = (UNBOUNDED_EXPORT + ONE_BATCH) as usize;
    registry.upsert_with_quota(
        "acme",
        executor,
        TenantQuota {
            cost_budget_per_minute: Some(window),
            ..TenantQuota::default()
        },
    );
    crate::routes::graphql::tenant_dispatch::tenant_cost_meter(&registry, "acme", None)
        .expect("acme has a cost budget")
}

/// Each batch after the first is charged once, a final partial one in full: five rows in
/// batches of two are the export and two more batches.
#[tokio::test]
async fn an_ndjson_export_is_charged_each_batch_after_the_first() {
    let schema = export_schema();
    let executor = executor_over(&schema, canned_rows(5));
    let meter = Arc::new(RecordingMeter::default());

    let body = ndjson_export(&executor, &schema, Arc::clone(&meter) as _, &[])
        .await
        .unwrap_or_else(|err| panic!("{}: {}", err.status, err.message));

    assert_eq!(body.lines().count(), 5, "{body:?}");
    assert_eq!(meter.charges(), [UNBOUNDED_EXPORT, ONE_BATCH, ONE_BATCH]);
}

/// A spent window refusing a batch ends the export after the rows before it, with the
/// terminal line its code and wait.
#[tokio::test]
async fn a_batch_the_window_refuses_ends_an_ndjson_export_with_its_wait() {
    let schema = export_schema();
    let executor = executor_over(&schema, canned_rows(7));

    let body = ndjson_export(&executor, &schema, tenant_window_meter(), &[])
        .await
        .unwrap_or_else(|err| panic!("{}: {}", err.status, err.message));

    let lines: Vec<serde_json::Value> =
        body.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(lines.len(), 5, "four rows, then the terminal line: {body}");
    assert!(lines[..4].iter().all(|row| row.get("title").is_some()), "{body}");
    assert_eq!(lines[4]["code"], "RATE_LIMITED", "{body}");
    assert!(lines[4]["retry_after"].as_u64().is_some_and(|wait| wait > 0), "{body}");
}

/// `per_request_max` bounds the export whole: the batch that takes it over ends the
/// export with the ceiling's code, and no wait.
#[tokio::test]
async fn the_per_request_ceiling_bounds_an_ndjson_export_whole() {
    let schema = export_schema();
    let adapter = Arc::new(FailingAdapter::new().with_response("v_post", canned_rows(7)));
    let executor = Arc::new(Executor::with_config(
        schema.clone(),
        adapter,
        fraiseql_core::runtime::RuntimeConfig {
            max_operation_cost: Some(UNBOUNDED_EXPORT + ONE_BATCH),
            ..fraiseql_core::runtime::RuntimeConfig::default()
        },
    ));

    let body = ndjson_export(&executor, &schema, Arc::new(RecordingMeter::default()), &[])
        .await
        .unwrap_or_else(|err| panic!("{}: {}", err.status, err.message));

    let last: serde_json::Value = serde_json::from_str(body.lines().last().unwrap()).unwrap();
    assert_eq!(body.lines().count(), 5, "{body}");
    assert_eq!(last["code"], "BAD_REQUEST", "{body}");
    assert!(last.get("retry_after").is_none(), "a ceiling names no wait: {body}");
}

#[cfg(feature = "export-csv")]
mod csv_export {
    use super::*;
    use crate::routes::rest::{export_config::ExportConfig, streaming::csv};

    async fn csv_export(meter: Arc<dyn CostMeter>, rows: usize) -> String {
        let schema = export_schema();
        let executor = executor_over(&schema, canned_rows(rows));
        let route_table = RestRouteTable::from_compiled_schema(&schema).unwrap();
        let rest_config = schema.rest_config.clone().unwrap();
        let handler = RestHandler::new(&executor, &schema, &rest_config, &route_table)
            .with_cost_meter(Some(meter));
        let response = Box::pin(csv::handle_csv_get(
            &handler,
            &ExportConfig {
                csv_include_bom: false,
                ..ExportConfig::default()
            },
            "/posts",
            &[],
            &HeaderMap::new(),
            None,
            &Arc::new(crate::config::error_sanitization::ErrorSanitizer::new(
                crate::config::error_sanitization::ErrorSanitizationConfig::default(),
            )),
        ))
        .await
        .unwrap_or_else(|err| panic!("{}: {}", err.status, err.message));
        let csv::CsvBody::Stream(mut stream) = response.body;
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            bytes.extend_from_slice(&chunk.unwrap());
        }
        String::from_utf8(bytes).unwrap()
    }

    #[tokio::test]
    async fn a_csv_export_is_charged_each_batch_after_the_first() {
        let meter = Arc::new(RecordingMeter::default());

        let body = csv_export(Arc::clone(&meter) as _, 5).await;

        assert_eq!(body.lines().count(), 6, "the header and five rows: {body}");
        assert_eq!(meter.charges(), [UNBOUNDED_EXPORT, ONE_BATCH, ONE_BATCH]);
    }

    /// A spent window ends a CSV export with its one `# error:` line, the wait in its text.
    #[tokio::test]
    async fn a_batch_the_window_refuses_ends_a_csv_export_with_its_wait_in_the_text() {
        let body = csv_export(tenant_window_meter(), 7).await;

        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 6, "the header, four rows, the error line: {body}");
        assert!(lines[5].starts_with("# error: "), "{body}");
        assert!(lines[5].contains("retry in "), "{body}");
    }
}

#[cfg(feature = "export-xlsx")]
mod xlsx_export {
    use super::*;
    use crate::routes::rest::{export_config::ExportConfig, streaming::xlsx};

    /// A meter that refuses its `refuse_at`th charge (counting from 1), as a spent window with
    /// `wait` does, or as a ceiling does when `wait` is `None`.
    #[derive(Debug)]
    struct RefusingAt {
        refuse_at: usize,
        wait:      Option<u64>,
        charges:   Mutex<usize>,
    }

    impl RefusingAt {
        fn new(refuse_at: usize, wait: Option<u64>) -> Arc<Self> {
            Arc::new(Self {
                refuse_at,
                wait,
                charges: Mutex::new(0),
            })
        }
    }

    impl CostMeter for RefusingAt {
        fn charge(&self, cost: u64) -> fraiseql_core::error::Result<()> {
            let mut charges = self.charges.lock().unwrap();
            *charges += 1;
            if *charges == self.refuse_at {
                return Err(FraiseQLError::CostExceeded {
                    message: "the batch is over budget".to_string(),
                    cost,
                    limit: 0,
                    retry_after_secs: self.wait,
                });
            }
            Ok(())
        }
    }

    async fn xlsx_export(meter: Arc<dyn CostMeter>) -> Result<Vec<u8>, RestError> {
        let schema = export_schema();
        let executor = executor_over(&schema, canned_rows(5));
        let route_table = RestRouteTable::from_compiled_schema(&schema).unwrap();
        let rest_config = schema.rest_config.clone().unwrap();
        let handler = RestHandler::new(&executor, &schema, &rest_config, &route_table)
            .with_cost_meter(Some(meter));
        let response = Box::pin(xlsx::handle_xlsx_get(
            &handler,
            &ExportConfig::default(),
            "/posts",
            &[],
            &HeaderMap::new(),
            None,
        ))
        .await?;
        let xlsx::XlsxBody::Bytes(bytes) = response.body;
        Ok(bytes.to_vec())
    }

    #[tokio::test]
    async fn an_xlsx_export_is_charged_each_batch_after_the_first() {
        let meter = Arc::new(RecordingMeter::default());

        let workbook = xlsx_export(Arc::clone(&meter) as _).await.unwrap();

        assert!(workbook.starts_with(b"PK"), "a workbook is a zip archive");
        assert_eq!(meter.charges(), [UNBOUNDED_EXPORT, ONE_BATCH, ONE_BATCH]);
    }

    /// The workbook is built before it is sent, so a refused batch answers the window's
    /// own status and wait, with no workbook.
    #[tokio::test]
    async fn a_batch_the_window_refuses_answers_an_xlsx_export_429_with_its_wait() {
        let err = xlsx_export(RefusingAt::new(2, Some(7))).await.expect_err("no workbook");

        assert_eq!(err.status, axum::http::StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(err.retry_after_secs.map(std::num::NonZeroU32::get), Some(7));
    }

    #[tokio::test]
    async fn a_batch_over_a_ceiling_answers_an_xlsx_export_400() {
        let err = xlsx_export(RefusingAt::new(2, None)).await.expect_err("no workbook");

        assert_eq!(err.status, axum::http::StatusCode::BAD_REQUEST);
        assert_eq!(err.retry_after_secs, None);
    }
}
