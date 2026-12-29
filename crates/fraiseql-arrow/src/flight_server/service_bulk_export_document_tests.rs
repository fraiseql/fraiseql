#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable

use std::{collections::HashMap, sync::Arc};

use async_trait::async_trait;
use futures::StreamExt;

use super::FraiseQLFlightService;
use crate::db::{ArrowDatabaseAdapter, DatabaseResult, DescribedRows};

/// Returns `rows` single-column rows for any query.
///
/// Shared by every Flight test in this file — enough rows to cross the
/// 10 000-row bulk-export boundary, exactly one to let a schema reload infer,
/// or none to make inference fail. One mock rather than three keeps the
/// `lint-async-trait` ratchet honest: every `async_trait` impl under `src/`
/// counts against it, and test mocks should not inflate a budget meant for
/// production dyn-dispatch. (The ratchet greps for the attribute as text, so
/// naming it in prose would count too.)
pub(super) struct RowsAdapter {
    pub(super) rows: usize,
}

// Reason: the adapter trait's methods are async; impls must match its signatures.
#[async_trait]
impl ArrowDatabaseAdapter for RowsAdapter {
    async fn execute_described_query(&self, _sql: &str) -> DatabaseResult<DescribedRows> {
        Ok(DescribedRows::undescribed(
            (0..self.rows)
                .map(|i| {
                    let mut row = HashMap::new();
                    row.insert("id".to_string(), serde_json::json!(i.to_string()));
                    row
                })
                .collect(),
        ))
    }
}

fn test_security_context() -> fraiseql_core::security::SecurityContext {
    let user = fraiseql_core::security::auth_middleware::AuthenticatedUser {
        user_id:      fraiseql_core::types::UserId::new("user-1".to_string()),
        scopes:       vec![],
        expires_at:   fraiseql_core::fraiseql_time::Timestamp::now()
            + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
        email:        None,
        display_name: None,
        extra_claims: std::collections::HashMap::new(),
        provenance:   fraiseql_core::security::Provenance::BearerToken,
    };
    fraiseql_core::security::SecurityContext::from_user(&user, "req-1".to_string())
}

/// Reassemble the export the way a consumer must: concatenate every message's
/// `data_body` in stream order.
async fn exported_csv_document(rows: usize) -> String {
    let svc = FraiseQLFlightService::new_with_db(
        Arc::new(RowsAdapter { rows }),
        std::sync::Arc::new(fraiseql_core::security::ClaimsAdmission),
    )
    .with_bulk_export_tables(["orders"]);

    let response = svc
        .execute_bulk_export(
            "orders",
            None,
            None,
            Some("csv".to_string()),
            &test_security_context(),
        )
        .await
        .unwrap_or_else(|status| panic!("export failed: {status:?}"));

    let mut stream = response.into_inner();
    let mut document = Vec::new();
    while let Some(item) = stream.next().await {
        document.extend_from_slice(&item.unwrap().data_body);
    }
    String::from_utf8(document).unwrap()
}

/// A single-batch export was always correct, which is why every pre-#1036 test
/// passed. Pinned so the boundary case stays covered from both sides.
#[tokio::test]
async fn single_batch_export_carries_one_header() {
    let document = exported_csv_document(3).await;
    let headers = document.lines().filter(|line| *line == "id").count();
    assert_eq!(headers, 1, "a single-batch export must carry one header:\n{document}");
}

/// 10 001 rows chunk into two batches, so this is the smallest export that
/// exercises the multi-batch path at the service's own `batch_size: 10_000`.
#[tokio::test]
async fn multi_batch_export_streams_exactly_one_header() {
    let document = exported_csv_document(10_001).await;
    let headers = document.lines().filter(|line| *line == "id").count();
    assert_eq!(
        headers, 1,
        "a multi-batch export must carry exactly one header row, got {headers}"
    );
}

/// One header, but still every row — the fix must not drop batches.
#[tokio::test]
async fn multi_batch_export_streams_every_row() {
    let document = exported_csv_document(10_001).await;
    let non_empty = document.lines().filter(|line| !line.trim().is_empty()).count();
    assert_eq!(non_empty, 10_002, "expected 1 header + 10 001 data rows");
}
