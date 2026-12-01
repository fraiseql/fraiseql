//! Arrow/Flight conversion and SQL utility functions.

use std::sync::Arc;

use arrow::{
    array::RecordBatch,
    ipc::writer::{DictionaryTracker, IpcDataGenerator, IpcWriteOptions},
};
use arrow_flight::FlightData;
use tonic::Status;
#[cfg(any(test, feature = "testing"))]
use tracing::warn;

/// Convert `RecordBatch` to `FlightData` using Arrow IPC encoding.
///
/// # Arguments
///
/// * `batch` - Arrow `RecordBatch` to encode
///
/// # Returns
///
/// `FlightData` message with IPC-encoded batch
///
/// # Errors
///
/// Returns error if IPC encoding fails
#[allow(clippy::result_large_err)] // Reason: tonic::Status is inherently large; boxing would add indirection in hot path
pub fn record_batch_to_flight_data(batch: &RecordBatch) -> std::result::Result<FlightData, Status> {
    use arrow::ipc::writer::IpcWriteContext;

    let options = IpcWriteOptions::default();
    let data_gen = IpcDataGenerator::default();
    let mut dict_tracker = DictionaryTracker::new(false);
    let mut compression = IpcWriteContext::default();

    let (_, encoded_data) =
        data_gen
            .encode(batch, &mut dict_tracker, &options, &mut compression)
            .map_err(|e| Status::internal(format!("Failed to encode RecordBatch: {e}")))?;

    Ok(FlightData {
        data_header: encoded_data.ipc_message.into(),
        data_body: encoded_data.arrow_data.into(),
        ..Default::default()
    })
}

/// Convert schema to `FlightData` for initial message.
///
/// # Arguments
///
/// * `schema` - Arrow schema to encode
///
/// # Returns
///
/// `FlightData` message with IPC-encoded schema
///
/// # Errors
///
/// Returns error if IPC encoding fails
#[allow(clippy::result_large_err)] // Reason: tonic::Status is inherently large; boxing would add indirection in hot path
pub fn schema_to_flight_data(
    schema: &Arc<arrow::datatypes::Schema>,
) -> std::result::Result<FlightData, Status> {
    let options = IpcWriteOptions::default();
    let data_gen = IpcDataGenerator::default();
    let mut dict_tracker = DictionaryTracker::new(false);

    let encoded_data =
        data_gen.schema_to_bytes_with_dictionary_tracker(schema, &mut dict_tracker, &options);

    Ok(FlightData {
        data_header: encoded_data.ipc_message.into(),
        data_body: vec![].into(),
        ..Default::default()
    })
}

/// Build optimized SQL query for va_* view.
///
/// # Arguments
///
/// * `view` - View name (e.g., "`va_orders`"); quoted as a SQL identifier
/// * `filter` - Must be `None`; raw WHERE clauses are rejected to prevent SQL injection
/// * `order_by` - Optional ORDER BY as `"col [ASC|DESC], ..."` (validated, identifiers quoted)
/// * `limit` - Optional LIMIT
/// * `offset` - Optional OFFSET
///
/// # Errors
///
/// Returns `Status::invalid_argument` if `filter` is `Some` or `order_by` contains
/// characters outside the safe set `[A-Za-z0-9_]` or directions other than ASC/DESC.
///
/// # Example
///
/// ```text
/// let sql = build_optimized_sql(
///     "va_orders",
///     None,
///     Some("created_at DESC".to_string()),
///     Some(100),
///     Some(0)
/// )?;
/// // Returns: SELECT * FROM "va_orders" ORDER BY "created_at" DESC LIMIT 100 OFFSET 0
/// ```
pub fn build_optimized_sql(
    view: &str,
    filter: Option<String>,
    order_by: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
) -> Result<String, Status> {
    // SECURITY: Reject raw WHERE clause filters — they allow SQL injection.
    // RLS filtering is applied server-side via SecurityContext.
    if filter.is_some() {
        return Err(Status::invalid_argument(
            "OptimizedView filter parameter is not supported. Use server-side RLS for row filtering.",
        ));
    }

    // Quote view name as a SQL identifier to prevent identifier injection.
    let quoted_view = format!("\"{}\"", view.replace('"', "\"\""));
    let mut sql = format!("SELECT * FROM {quoted_view}");

    if let Some(order_clause) = order_by {
        let safe_order = build_safe_order_by(&order_clause)?;
        sql.push_str(&format!(" ORDER BY {safe_order}"));
    }

    if let Some(limit_value) = limit {
        sql.push_str(&format!(" LIMIT {limit_value}"));
    }

    if let Some(offset_value) = offset {
        sql.push_str(&format!(" OFFSET {offset_value}"));
    }

    Ok(sql)
}

/// Parse and validate an ORDER BY clause, quoting each column identifier.
///
/// Only allows `[A-Za-z_][A-Za-z0-9_]*` column names with optional `ASC` or `DESC`
/// direction, comma-separated.  Returns `Status::invalid_argument` on any violation.
fn build_safe_order_by(order_by: &str) -> Result<String, Status> {
    let mut parts = Vec::new();

    for term in order_by.split(',') {
        let tokens: Vec<&str> = term.split_whitespace().collect();

        let (col, dir) = match tokens.as_slice() {
            [col] => (*col, ""),
            [col, dir] => (*col, *dir),
            _ => {
                return Err(Status::invalid_argument(format!(
                    "Invalid ORDER BY term: '{term}'. Expected 'column [ASC|DESC]'."
                )));
            },
        };

        // Validate column name: must be a simple SQL identifier.
        if col.is_empty()
            || !col.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            || !col.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err(Status::invalid_argument(format!(
                "Invalid column name in ORDER BY: '{col}'. Only [A-Za-z_][A-Za-z0-9_]* is allowed."
            )));
        }

        // Validate direction.
        let dir_upper = dir.to_uppercase();
        match dir_upper.as_str() {
            "" | "ASC" | "DESC" => {},
            _ => {
                return Err(Status::invalid_argument(format!(
                    "Invalid ORDER BY direction: '{dir}'. Only ASC or DESC is allowed."
                )));
            },
        }

        let quoted_col = format!("\"{}\"", col);
        if dir_upper.is_empty() {
            parts.push(quoted_col);
        } else {
            parts.push(format!("{quoted_col} {dir_upper}"));
        }
    }

    if parts.is_empty() {
        return Err(Status::invalid_argument("ORDER BY clause must not be empty."));
    }

    Ok(parts.join(", "))
}

/// Generate placeholder database rows for development/testing.
///
/// This function is only called when no database adapter is configured.
/// In production, `execute_optimized_view()` uses the real database adapter.
///
/// This fallback provides consistent test data matching the expected schema:
/// - `va_orders`, `va_users`: Real timestamp and numeric types
/// - `ta_orders`, `ta_users`: String-based data (ISO 8601 timestamps)
///
/// # Arguments
///
/// * `view` - View name (e.g., "`va_orders`", "`va_users`")
/// * `limit` - Optional limit on number of rows
///
/// # Returns
///
/// Vec of rows as `HashMap`<`column_name`, `json_value`>
#[cfg(any(test, feature = "testing"))]
#[allow(clippy::cast_possible_wrap)] // Reason: test row indices are small, cannot wrap
#[allow(clippy::cast_precision_loss)] // Reason: test data uses small floats, precision loss acceptable
pub fn execute_placeholder_query(
    view: &str,
    limit: Option<usize>,
) -> Vec<std::collections::HashMap<String, serde_json::Value>> {
    use std::collections::HashMap;

    use serde_json::json;

    let row_count = limit.unwrap_or(10).min(100); // Cap at 100 for testing
    let mut rows = Vec::with_capacity(row_count);

    match view {
        "va_orders" => {
            // Schema: id (Int64), total (Float64), created_at (Timestamp), customer_name (Utf8)
            for i in 0..row_count {
                let mut row = HashMap::new();
                row.insert("id".to_string(), json!(i64::from(i as i32 + 1)));
                row.insert("total".to_string(), json!((i as f64 + 1.0) * 99.99));
                row.insert(
                    "created_at".to_string(),
                    json!(1_700_000_000_000_000_i64 + i64::from(i as i32) * 86_400_000_000),
                );
                row.insert("customer_name".to_string(), json!(format!("Customer {}", i + 1)));
                rows.push(row);
            }
        },
        "va_users" => {
            // Schema: id (Int64), email (Utf8), name (Utf8), created_at (Timestamp)
            for i in 0..row_count {
                let mut row = HashMap::new();
                row.insert("id".to_string(), json!(i64::from(i as i32 + 1)));
                row.insert("email".to_string(), json!(format!("user{}@example.com", i + 1)));
                row.insert("name".to_string(), json!(format!("User {}", i + 1)));
                row.insert(
                    "created_at".to_string(),
                    json!(1_700_000_000_000_000_i64 + i64::from(i as i32) * 86_400_000_000),
                );
                rows.push(row);
            }
        },
        "ta_orders" => {
            // Schema: id (Utf8), total (Utf8), created_at (Utf8 ISO 8601), customer_name (Utf8)
            for i in 0..row_count {
                let mut row = HashMap::new();
                row.insert("id".to_string(), json!(format!("order-{}", i + 1)));
                row.insert("total".to_string(), json!(format!("{:.2}", (i as f64 + 1.0) * 99.99)));
                // ISO 8601 timestamp format
                row.insert(
                    "created_at".to_string(),
                    json!(format!("2025-11-{:02}T12:00:00Z", (i % 30) + 1)),
                );
                row.insert("customer_name".to_string(), json!(format!("Customer {}", i + 1)));
                rows.push(row);
            }
        },
        "ta_users" => {
            // Schema: id (Utf8), email (Utf8), name (Utf8), created_at (Utf8 ISO 8601)
            for i in 0..row_count {
                let mut row = HashMap::new();
                row.insert("id".to_string(), json!(format!("user-{}", i + 1)));
                row.insert("email".to_string(), json!(format!("user{}@example.com", i + 1)));
                row.insert("name".to_string(), json!(format!("User {}", i + 1)));
                // ISO 8601 timestamp format
                row.insert(
                    "created_at".to_string(),
                    json!(format!("2025-11-{:02}T12:00:00Z", (i % 30) + 1)),
                );
                rows.push(row);
            }
        },
        _ => {
            // Unknown view, return empty rows
            warn!("Unknown view '{}', returning empty result", view);
        },
    }

    rows
}

/// Decode `FlightData` message into an Arrow `RecordBatch`.
///
/// Parses the IPC format data contained in `FlightData.data_body`.
///
/// # Arguments
/// * `flight_data` - `FlightData` message containing serialized `RecordBatch`
///
/// # Returns
/// Decoded `RecordBatch`
///
/// # Errors
/// Returns error if decoding fails
pub fn decode_flight_data_to_batch(
    flight_data: &FlightData,
) -> std::result::Result<RecordBatch, String> {
    use std::io::Cursor;

    use arrow::ipc::reader::StreamReader;

    if flight_data.data_body.is_empty() {
        return Err("Empty flight data body".to_string());
    }

    let cursor = Cursor::new(&flight_data.data_body);
    let mut reader = StreamReader::try_new(cursor, None)
        .map_err(|e| format!("Failed to create IPC stream reader: {}", e))?;

    // Read first batch from the stream
    reader
        .next()
        .ok_or_else(|| "No batch in flight data message".to_string())?
        .map_err(|e| format!("Failed to read batch: {}", e))
}

/// Quote a PostgreSQL identifier (table name, column name, etc).
///
/// Wraps the identifier in double quotes and escapes internal quotes.
/// This prevents SQL injection and handles reserved keywords.
///
/// # Arguments
/// * `identifier` - Table or column name
///
/// # Returns
/// Quoted identifier safe for SQL
///
/// # Example
/// ```text
/// assert_eq!(quote_identifier("order"), "\"order\"");
/// assert_eq!(quote_identifier("my\"table"), "\"my\"\"table\"");
/// ```
fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

/// Convert an Arrow `RecordBatch` column value to SQL literal.
///
/// Handles type conversion and escaping for SQL INSERT statements.
///
/// # Arguments
/// * `array` - Arrow Array column data
/// * `row` - Row index in the array
///
/// # Returns
/// SQL literal string (e.g., "123", "'text'", "NULL")
///
/// # Errors
/// Returns error message if unsupported Arrow type
fn arrow_value_to_sql(
    array: &std::sync::Arc<dyn arrow::array::Array>,
    row: usize,
) -> std::result::Result<String, String> {
    use arrow::{
        array::{
            Array, BooleanArray, Date32Array, Float32Array, Float64Array, Int8Array, Int16Array,
            Int32Array, Int64Array, LargeStringArray, StringArray, TimestampMicrosecondArray,
            TimestampMillisecondArray, TimestampNanosecondArray, TimestampSecondArray, UInt8Array,
            UInt16Array, UInt32Array, UInt64Array,
        },
        datatypes::DataType,
    };

    if array.is_null(row) {
        return Ok("NULL".to_string());
    }

    match array.data_type() {
        DataType::Int8 => {
            let arr = array
                .as_any()
                .downcast_ref::<Int8Array>()
                .ok_or("Failed to cast to Int8Array")?;
            Ok(arr.value(row).to_string())
        },
        DataType::Int16 => {
            let arr = array
                .as_any()
                .downcast_ref::<Int16Array>()
                .ok_or("Failed to cast to Int16Array")?;
            Ok(arr.value(row).to_string())
        },
        DataType::Int32 => {
            let arr = array
                .as_any()
                .downcast_ref::<Int32Array>()
                .ok_or("Failed to cast to Int32Array")?;
            Ok(arr.value(row).to_string())
        },
        DataType::Int64 => {
            let arr = array
                .as_any()
                .downcast_ref::<Int64Array>()
                .ok_or("Failed to cast to Int64Array")?;
            Ok(arr.value(row).to_string())
        },
        DataType::UInt8 => {
            let arr = array
                .as_any()
                .downcast_ref::<UInt8Array>()
                .ok_or("Failed to cast to UInt8Array")?;
            Ok(arr.value(row).to_string())
        },
        DataType::UInt16 => {
            let arr = array
                .as_any()
                .downcast_ref::<UInt16Array>()
                .ok_or("Failed to cast to UInt16Array")?;
            Ok(arr.value(row).to_string())
        },
        DataType::UInt32 => {
            let arr = array
                .as_any()
                .downcast_ref::<UInt32Array>()
                .ok_or("Failed to cast to UInt32Array")?;
            Ok(arr.value(row).to_string())
        },
        DataType::UInt64 => {
            let arr = array
                .as_any()
                .downcast_ref::<UInt64Array>()
                .ok_or("Failed to cast to UInt64Array")?;
            Ok(arr.value(row).to_string())
        },
        DataType::Float32 => {
            let arr = array
                .as_any()
                .downcast_ref::<Float32Array>()
                .ok_or("Failed to cast to Float32Array")?;
            Ok(float_sql_literal(f64::from(arr.value(row)), "float4"))
        },
        DataType::Float64 => {
            let arr = array
                .as_any()
                .downcast_ref::<Float64Array>()
                .ok_or("Failed to cast to Float64Array")?;
            Ok(float_sql_literal(arr.value(row), "float8"))
        },
        DataType::Utf8 => {
            let arr = array
                .as_any()
                .downcast_ref::<StringArray>()
                .ok_or("Failed to cast to StringArray")?;
            Ok(text_sql_literal(arr.value(row)))
        },
        DataType::LargeUtf8 => {
            let arr = array
                .as_any()
                .downcast_ref::<LargeStringArray>()
                .ok_or("Failed to cast to LargeStringArray")?;
            Ok(text_sql_literal(arr.value(row)))
        },
        DataType::Boolean => {
            let arr = array
                .as_any()
                .downcast_ref::<BooleanArray>()
                .ok_or("Failed to cast to BooleanArray")?;
            Ok(if arr.value(row) { "true" } else { "false" }.to_string())
        },
        // Dispatch on the TimeUnit already in hand (#715) — the old
        // downcast-chain emitted a two-argument numeric `to_timestamp`, which
        // PostgreSQL does not have, and its `%` arithmetic produced negative
        // second/nano operands for pre-epoch values. An ISO-8601 literal with
        // an explicit cast is exact for every precision and every sign; a
        // timezone-less Arrow timestamp is interpreted as UTC (the same
        // convention `to_timestamp` used). PostgreSQL stores microseconds, so
        // sub-microsecond digits of a nanosecond timestamp are rounded by the
        // server.
        DataType::Timestamp(unit, _) => {
            use arrow::datatypes::TimeUnit;
            let (secs, nanos) = match unit {
                TimeUnit::Second => {
                    let arr = array
                        .as_any()
                        .downcast_ref::<TimestampSecondArray>()
                        .ok_or("Failed to cast to TimestampSecondArray")?;
                    (arr.value(row), 0i64)
                },
                TimeUnit::Millisecond => {
                    let arr = array
                        .as_any()
                        .downcast_ref::<TimestampMillisecondArray>()
                        .ok_or("Failed to cast to TimestampMillisecondArray")?;
                    let ts = arr.value(row);
                    (ts.div_euclid(1_000), ts.rem_euclid(1_000) * 1_000_000)
                },
                TimeUnit::Microsecond => {
                    let arr = array
                        .as_any()
                        .downcast_ref::<TimestampMicrosecondArray>()
                        .ok_or("Failed to cast to TimestampMicrosecondArray")?;
                    let ts = arr.value(row);
                    (ts.div_euclid(1_000_000), ts.rem_euclid(1_000_000) * 1_000)
                },
                TimeUnit::Nanosecond => {
                    let arr = array
                        .as_any()
                        .downcast_ref::<TimestampNanosecondArray>()
                        .ok_or("Failed to cast to TimestampNanosecondArray")?;
                    let ts = arr.value(row);
                    (ts.div_euclid(1_000_000_000), ts.rem_euclid(1_000_000_000))
                },
            };
            let nanos = u32::try_from(nanos)
                .map_err(|_| format!("sub-second component out of range: {nanos}"))?;
            let text = fraiseql_time::calendar::rfc3339(secs, nanos)
                .ok_or_else(|| format!("timestamp out of PostgreSQL range: {secs}s {nanos}ns"))?;
            Ok(format!("'{text}'::timestamptz"))
        },
        DataType::Date32 => {
            let arr = array
                .as_any()
                .downcast_ref::<Date32Array>()
                .ok_or("Failed to cast to Date32Array")?;
            let days_since_epoch = arr.value(row);
            // Most of the legal Date32 range runs past the last year a date is written
            // for, 262142: about 95 million days from the epoch. These bytes are
            // client-supplied, so an out-of-range value is refused here rather than
            // unwinding the spawned upload task and ending the RPC with grpc-status OK and
            // nothing written (#1040). The Timestamp arm above was hardened the same way
            // under #715.
            let target_date = fraiseql_time::calendar::date(i64::from(days_since_epoch))
                .ok_or_else(|| format!("date out of range: {days_since_epoch} days since epoch"))?;
            Ok(format!("'{target_date}'::date"))
        },
        _ => Err(format!("Unsupported Arrow type for SQL conversion: {:?}", array.data_type())),
    }
}

/// Render text as a SQL string literal that PostgreSQL reads back as the same text under
/// every setting of `standard_conforming_strings`.
///
/// Text without a backslash is `'…'` with each quote doubled, read the same way under every
/// setting. Text with one is an escape string, `E'…'`, with each backslash and each quote
/// doubled: an escape string's meaning does not depend on the setting.
fn text_sql_literal(text: &str) -> String {
    if text.contains('\\') {
        format!("E'{}'", text.replace('\\', "\\\\").replace('\'', "''"))
    } else {
        format!("'{}'", text.replace('\'', "''"))
    }
}

/// Render a float as a SQL literal `PostgreSQL` accepts for every value.
///
/// Finite values render as plain numeric literals; `NaN`, `Infinity` and
/// `-Infinity` need the quoted-and-cast spelling (`'NaN'::float8`) — the bare
/// tokens the old code emitted are not valid SQL (#715).
fn float_sql_literal(value: f64, pg_type: &str) -> String {
    if value.is_finite() {
        value.to_string()
    } else if value.is_nan() {
        format!("'NaN'::{pg_type}")
    } else if value.is_sign_positive() {
        format!("'Infinity'::{pg_type}")
    } else {
        format!("'-Infinity'::{pg_type}")
    }
}

/// Build a SQL INSERT statement from a `RecordBatch`.
///
/// Generates a single multi-row INSERT statement with **inline, escaped
/// literals** — not bind parameters (the Flight upload path executes it via
/// `execute_described_query`, which has no parameter transport). String values are
/// quote-escaped; floats, timestamps and dates render as cast literals. The
/// statement grows with the batch, so callers control statement size via
/// their Arrow batch size.
///
/// # Arguments
/// * `table_name` - Target table name
/// * `batch` - Arrow `RecordBatch` containing rows to insert
///
/// # Returns
/// SQL INSERT statement
///
/// # Errors
/// Returns error if column types are unsupported
pub fn build_insert_query(
    table_name: &str,
    batch: &RecordBatch,
) -> std::result::Result<String, String> {
    let schema = batch.schema();
    let num_rows = batch.num_rows();
    let num_cols = batch.num_columns();

    if num_rows == 0 || num_cols == 0 {
        return Err("RecordBatch is empty".to_string());
    }

    // Build column list
    let columns: Vec<String> = schema.fields().iter().map(|f| quote_identifier(f.name())).collect();

    // Build VALUES clause for each row
    let mut values_clauses = Vec::new();
    for row_idx in 0..num_rows {
        let mut row_values = Vec::new();
        for col_idx in 0..num_cols {
            let array = batch.column(col_idx);
            let value = arrow_value_to_sql(array, row_idx)?;
            row_values.push(value);
        }
        values_clauses.push(format!("({})", row_values.join(", ")));
    }

    Ok(format!(
        "INSERT INTO {} ({}) VALUES {}",
        quote_identifier(table_name),
        columns.join(", "),
        values_clauses.join(", ")
    ))
}

/// Encode JSON result from GraphQL query into Arrow `RecordBatch`.
///
/// Converts JSON query result into columnar Arrow format for efficient streaming.
/// As a simple implementation, wraps JSON in a single string column.
///
/// # Arguments
/// * `json_str` - JSON string from GraphQL query result
///
/// # Returns
/// Arrow `RecordBatch` with single "result" column
///
/// # Errors
/// Returns error if `RecordBatch` creation fails
pub fn encode_json_to_arrow_batch(json_str: &str) -> std::result::Result<RecordBatch, String> {
    use arrow::{
        array::StringArray,
        datatypes::{DataType, Field, Schema},
    };

    // Create a simple single-column batch with JSON result
    let schema = Arc::new(Schema::new(vec![Field::new("result", DataType::Utf8, false)]));
    let string_array = StringArray::from(vec![json_str]);
    let batch = RecordBatch::try_new(schema, vec![Arc::new(string_array)])
        .map_err(|e| format!("Failed to create RecordBatch: {}", e))?;

    Ok(batch)
}

/// Decode serialized Arrow `RecordBatch` from upload request.
///
/// Deserializes Arrow IPC format batch data.
///
/// # Arguments
/// * `batch_bytes` - Serialized `RecordBatch` in Arrow IPC format
///
/// # Returns
/// Decoded `RecordBatch`
///
/// # Errors
/// Returns error if deserialization fails
pub fn decode_upload_batch(batch_bytes: &[u8]) -> std::result::Result<RecordBatch, String> {
    use std::io::Cursor;

    use arrow::ipc::reader::StreamReader;

    if batch_bytes.is_empty() {
        return Err("Empty batch data".to_string());
    }

    let cursor = Cursor::new(batch_bytes);
    let mut reader = StreamReader::try_new(cursor, None)
        .map_err(|e| format!("Failed to create IPC stream reader: {}", e))?;

    // Read first batch from the stream
    reader
        .next()
        .ok_or_else(|| "No batch in data".to_string())?
        .map_err(|e| format!("Failed to read batch: {}", e))
}

#[cfg(test)]
#[path = "convert_temporal_tests.rs"]
mod temporal_tests;
#[cfg(test)]
mod tests;
