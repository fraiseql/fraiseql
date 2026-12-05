//! Shared internals of the REST export representations.
//!
//! The row source every export opens (`export_rows`, #958), NDJSON batch serialisation and
//! error formatting, and — since #1274 — the header-column rule that CSV and XLSX both
//! apply (`export_columns`, `determine_columns`). The column rule lives here because both
//! writers held byte-identical copies of it, which is one place per writer for it to drift.
//!
//! The export-total bound used to be recovered here too, by `requested_total_limit`
//! re-reading the raw `?limit=` from the query pairs. It is now
//! `ExtractedParams::requested_pagination`, which the extractor records alongside the plan
//! it resolves — a second reader of a query parameter is a second answer to it (#1273).

use bytes::Bytes;
use fraiseql_core::{
    runtime::{JsonRowStream, QueryMatch},
    security::SecurityContext,
};
use futures::StreamExt as _;

use crate::{
    config::error_sanitization::ErrorSanitizer,
    routes::rest::handler::{RestError, RestHandler},
};

/// Open the row source behind every export representation (#958).
///
/// One statement over one portal, delivering rows as PostgreSQL produces them.
/// All three exports — NDJSON, CSV, XLSX — used to walk the same result set with
/// `LIMIT n OFFSET k` re-executions, which is `O(k)` per batch and gives each
/// batch its own snapshot: a concurrent insert or delete shifts rows across a
/// batch boundary, so an export silently emits one row twice and another not at
/// all. Nothing about a batch size fixes that; a single statement does.
///
/// # The two pagination arguments
///
/// `limit` is **removed** from the query's arguments rather than pushed into the
/// SQL. A client's `?limit=` bounds the export *total*, and `max_page_size` (#421)
/// bounds one page of an interactive read — pushing an export total through a page
/// guard would refuse every export larger than a page. The cap is applied to the
/// stream instead, which is the same bound with none of the confusion. `offset` is
/// left alone: it costs `O(offset)` once, not once per batch.
///
/// # The charge
///
/// The export is charged to the request's budget before the statement opens: as the read
/// of its projection over a page of `total_limit` rows, or of the page ceiling when it has
/// none (see `routes::rest::cost`). A refused export sends no byte. That charge covers the
/// first batch of `ndjson_batch_size` rows; each later batch is charged to the same budget
/// as a page of that many rows, before its first row is delivered, and a final partial
/// batch is charged in full. A refused batch ends the stream with the refusal, after the
/// rows before it.
///
/// # Errors
///
/// Returns `RestError` when the read is refused before its first row —
/// authorization, a gated field, a missing principal for an RLS or tenant-scoped
/// query. A failure after that point cannot be an HTTP status any more (the
/// response has begun) and arrives as an `Err` item in the stream.
pub(super) async fn export_rows(
    handler: &RestHandler<'_>,
    mut query_match: QueryMatch,
    variables: serde_json::Value,
    security_ctx: Option<SecurityContext>,
    total_limit: Option<u64>,
) -> Result<JsonRowStream, RestError> {
    let executor = handler.executor();
    // One budget for the whole delivery, so the per-request ceiling bounds the export and
    // not each batch on its own.
    let budget = std::sync::Arc::new(handler.request_budget());
    budget.charge_cost(crate::routes::rest::cost::export_cost(
        executor,
        &query_match,
        total_limit,
    ))?;
    let batch_size = handler.config().ndjson_batch_size.max(1);
    let batch_cost =
        crate::routes::rest::cost::export_batch_cost(executor, &query_match, batch_size);

    query_match.arguments.remove("limit");

    let variables = if variables.as_object().is_none_or(serde_json::Map::is_empty) {
        None
    } else {
        Some(variables)
    };

    let rows = executor
        .stream_query_direct(query_match, variables, security_ctx)
        .await
        .map_err(RestError::from)?;

    let rows = match total_limit {
        Some(total) => Box::pin(rows.take(usize::try_from(total).unwrap_or(usize::MAX))),
        None => rows,
    };
    Ok(crate::routes::stream_cost::charged_per_batch(
        rows, batch_size, batch_cost, budget,
    ))
}

/// The column list an export writes, taken from the **projection**.
///
/// This is the one place either export writer learns its header, and the answer is the
/// field list the rows are actually projected by — `QueryMatch::fields`, which
/// `resolve_get_query` builds from `params.field_selection` (expanding `All` to the
/// type's declared fields, per #886).
///
/// # Why not re-parse `?select=`
///
/// Both writers used to parse the raw `?select=` string a second time, and the two
/// parses disagreed (#1274). `RestParamExtractor::extract` classifies with an
/// assignment, so a repeated `?select=` resolves **last**-wins into the projection;
/// the header parser searched with `.find`, so it resolved **first**-wins. A request
/// naming two different fields therefore got a header for one and rows for the other,
/// and `write_csv_payload` renders a key the row lacks as an empty cell — a named
/// column, empty in every row, under a `200`.
///
/// A second parse of the same input is a second source of truth whichever way it
/// resolves; the projection is the only list the rows can be guaranteed to fill. It is
/// also what makes the paren-awareness the old parser carried unnecessary: since #1268
/// an export *refuses* a `?select=` naming an embed or a count, so no header can be
/// asked for one.
///
/// `None` means "no column list is known" — the projection is empty, which
/// `resolve_get_query` produces only when the return type is not in the schema. The
/// writers fall back to the first row's keys there, as they did before.
#[cfg(any(feature = "export-csv", feature = "export-xlsx"))]
pub(super) fn export_columns(query_match: &QueryMatch) -> Option<Vec<String>> {
    if query_match.fields.is_empty() {
        None
    } else {
        Some(query_match.fields.clone())
    }
}

/// Decide the column ordering an export writes.
///
/// Preference:
/// 1. The projection, via [`export_columns`].
/// 2. The first row's keys, sorted alphabetically.
///
/// The fallback sorts explicitly rather than leaning on `serde_json::Map` iteration
/// order: that order is alphabetical only for the default (`BTreeMap`) build and becomes
/// insertion order when any dependency enables the `preserve_order` feature (e.g. under
/// `--all-features`), which would silently change export column order. Sorting here keeps
/// the header deterministic regardless of `serde_json`'s feature resolution.
///
/// Shared by the CSV and XLSX writers, which held byte-identical copies of this and of
/// the `?select=` parser it used to take its first branch from (#1274). Two copies of a
/// header rule are two places for it to drift with no compiler signal.
#[cfg(any(feature = "export-csv", feature = "export-xlsx"))]
pub(super) fn determine_columns(
    select_columns: Option<&[String]>,
    rows: &[serde_json::Value],
) -> Vec<String> {
    if let Some(cols) = select_columns {
        return cols.to_vec();
    }
    rows.first().and_then(serde_json::Value::as_object).map_or_default(|m| {
        let mut cols: Vec<String> = m.keys().cloned().collect();
        cols.sort();
        cols
    })
}

/// Serialise one group of streamed rows as NDJSON bytes.
///
/// Returns the bytes and whether the group ended in a failure, which is the
/// export's terminal condition: rows serialised before the failure still go out,
/// followed by the error line. A truncated export that says why is recoverable;
/// one that simply stops is indistinguishable from a complete one.
pub(super) fn ndjson_chunk<I>(rows: I, sanitizer: &ErrorSanitizer) -> (Bytes, bool)
where
    I: IntoIterator<Item = fraiseql_core::error::Result<serde_json::Value>>,
{
    let mut bytes = Vec::new();
    for row in rows {
        match row
            .map_err(|e| failure(e, sanitizer))
            .and_then(|row| serde_json::to_vec(&row).map_err(|e| Failure::internal(e.to_string())))
        {
            Ok(mut line) => {
                line.push(b'\n');
                bytes.extend_from_slice(&line);
            },
            Err(failure) => {
                bytes.extend_from_slice(&error_ndjson_line(&failure));
                return (Bytes::from(bytes), true);
            },
        }
    }
    (Bytes::from(bytes), false)
}

/// Why an export ended after its response began, as its terminal record states it.
#[derive(Debug)]
pub(super) struct Failure {
    /// The text the record carries.
    pub(super) text:             String,
    /// The code the same error's REST body carries.
    pub(super) code:             &'static str,
    /// The wait the same error's REST response sends as `Retry-After`, if it names one.
    pub(super) retry_after_secs: Option<std::num::NonZeroU32>,
}

impl Failure {
    /// A failure of the server's own, with no error of the engine's behind it.
    fn internal(text: String) -> Self {
        Self {
            text,
            code: RestError::internal(String::new()).code,
            retry_after_secs: None,
        }
    }
}

/// How an export's terminal record states `error`, which ended it mid-stream.
///
/// The code and the wait are the ones the same error's REST response carries, so a
/// refusal reads alike whether it came before the first row or after. The text is the
/// error's own, except for a row the read refuses, for a value it cannot serve as its
/// published type or a missing one: that says what the same read buffered answers, the
/// text a `500` body carries, sanitized as that body is.
pub(super) fn failure(
    error: fraiseql_core::error::FraiseQLError,
    sanitizer: &ErrorSanitizer,
) -> Failure {
    let refused_row = fraiseql_core::runtime::CompletionRefused::refused(&error);
    let text = error.to_string();
    let mut refusal = RestError::from(error);
    let text = if refused_row {
        crate::routes::rest::router::helpers::sanitize(&mut refusal, sanitizer);
        refusal.message
    } else {
        text
    };
    Failure {
        text,
        code: refusal.code,
        retry_after_secs: refusal.retry_after_secs,
    }
}

/// An export's terminal NDJSON line: `{"error": text, "code": code}`, with
/// `"retry_after": seconds` when the failure names a wait.
pub(super) fn error_ndjson_line(failure: &Failure) -> Bytes {
    let mut line = serde_json::json!({
        "error": failure.text,
        "code": failure.code,
    });
    if let Some(wait) = failure.retry_after_secs {
        line["retry_after"] = serde_json::json!(wait.get());
    }
    let mut bytes = serde_json::to_vec(&line).unwrap_or_else(|_| b"{}".to_vec());
    bytes.push(b'\n');
    Bytes::from(bytes)
}
