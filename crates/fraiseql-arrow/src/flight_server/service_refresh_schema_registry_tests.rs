#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable

use std::sync::Arc;

use futures::StreamExt;

use super::{FraiseQLFlightService, bulk_export_document_tests::RowsAdapter};

/// Run the action and decode its single JSON result.
async fn refresh_body(svc: &FraiseQLFlightService) -> serde_json::Value {
    let mut stream = svc.handle_refresh_schema_registry().await;
    let result = stream
        .next()
        .await
        .expect("the action must produce a result")
        .expect("the result must not be an error");
    serde_json::from_slice(&result.body).expect("the body must be JSON")
}

/// With no adapter nothing can reload, so the response must not claim success.
#[tokio::test]
async fn no_adapter_reports_failure_rather_than_a_started_reload() {
    let body = refresh_body(&FraiseQLFlightService::new(Arc::new(
        fraiseql_core::security::ClaimsAdmission,
    )))
    .await;

    assert_eq!(body["success"], serde_json::json!(false), "body: {body}");
    assert_eq!(body["reloaded_count"], serde_json::json!(0), "body: {body}");
}

/// A successful reload reports the count the documented contract promises, and
/// covers every *registered* view.
///
/// The extra view matters: the reload used to iterate a hardcoded
/// `["va_orders", "va_users", "ta_orders", "ta_users"]`, so asserting against
/// only the defaults would pass whether or not the hardcoding was fixed. A view
/// that list can never contain is what makes this test discriminate.
#[tokio::test]
async fn successful_reload_covers_every_registered_view() {
    use arrow::datatypes::{DataType, Field, Schema};

    let svc = FraiseQLFlightService::new_with_db(
        Arc::new(RowsAdapter { rows: 1 }),
        Arc::new(fraiseql_core::security::ClaimsAdmission),
    );

    let defaults = svc.schema_registry.len();
    assert!(defaults > 0, "the fixture needs registered views");

    svc.schema_registry.register(
        "va_invoices",
        Arc::new(Schema::new(vec![Field::new("id", DataType::Utf8, true)])),
    );
    let registered = svc.schema_registry.len();
    assert_eq!(registered, defaults + 1, "the extra view must be registered");

    let body = refresh_body(&svc).await;

    assert_eq!(body["success"], serde_json::json!(true), "body: {body}");
    assert_eq!(
        body["reloaded_count"],
        serde_json::json!(registered),
        "every registered view must reload, not a hardcoded list: {body}"
    );
}

/// A per-view failure must reach the operator instead of being `warn!`-logged
/// and reported as success.
#[tokio::test]
async fn a_failing_reload_is_reported_not_swallowed() {
    let svc = FraiseQLFlightService::new_with_db(
        Arc::new(RowsAdapter { rows: 0 }),
        Arc::new(fraiseql_core::security::ClaimsAdmission),
    );

    let body = refresh_body(&svc).await;

    assert_eq!(body["success"], serde_json::json!(false), "body: {body}");
    assert_eq!(body["reloaded_count"], serde_json::json!(0), "body: {body}");
    assert!(
        !body["failed"].as_array().expect("failed must be an array").is_empty(),
        "the failing views must be named: {body}"
    );
}
