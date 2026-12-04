//! What an export is charged, as the request's meter sees it.
//!
//! The export is scored by the REST layer over its total (`routes::rest::cost::export_cost`) and
//! charged before the statement opens. The engine's streamed read is the caller's to
//! charge (`Executor::stream_query_direct`), so the meter sees that score and nothing
//! beside it.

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
