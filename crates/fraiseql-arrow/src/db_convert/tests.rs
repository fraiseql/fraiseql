#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable
use arrow::datatypes::Field;
use serde_json::json;

use super::*;

#[test]
fn test_convert_simple_rows() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("name", DataType::Utf8, true),
    ]));

    let mut row1 = HashMap::new();
    row1.insert("id".to_string(), json!(1));
    row1.insert("name".to_string(), json!("Alice"));

    let mut row2 = HashMap::new();
    row2.insert("id".to_string(), json!(2));
    row2.insert("name".to_string(), json!("Bob"));

    let rows = vec![row1, row2];
    let arrow_rows = convert_db_rows_to_arrow(&rows, &schema).unwrap();

    assert_eq!(arrow_rows.len(), 2);
    assert_eq!(arrow_rows[0].len(), 2);

    // Check first row
    match &arrow_rows[0][0] {
        Some(Value::Int(i)) => assert_eq!(*i, 1),
        _ => panic!("Expected Int"),
    }
    match &arrow_rows[0][1] {
        Some(Value::String(s)) => assert_eq!(s, "Alice"),
        _ => panic!("Expected String"),
    }
}

#[test]
fn test_null_handling() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("name", DataType::Utf8, true),
    ]));

    let mut row = HashMap::new();
    row.insert("id".to_string(), json!(1));
    row.insert("name".to_string(), json!(null));

    let rows = vec![row];
    let arrow_rows = convert_db_rows_to_arrow(&rows, &schema).unwrap();

    assert_eq!(arrow_rows[0][1], None); // name is NULL
}

#[test]
fn test_missing_column() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("name", DataType::Utf8, true),
    ]));

    let mut row = HashMap::new();
    row.insert("id".to_string(), json!(1));
    // name column missing

    let rows = vec![row];
    let arrow_rows = convert_db_rows_to_arrow(&rows, &schema).unwrap();

    assert_eq!(arrow_rows[0][1], None); // missing treated as NULL
}

#[test]
fn test_type_conversions() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("int_field", DataType::Int64, false),
        Field::new("float_field", DataType::Float64, false),
        Field::new("bool_field", DataType::Boolean, false),
        Field::new("string_field", DataType::Utf8, false),
    ]));

    let mut row = HashMap::new();
    row.insert("int_field".to_string(), json!(42));
    row.insert("float_field".to_string(), json!(2.5));
    row.insert("bool_field".to_string(), json!(true));
    row.insert("string_field".to_string(), json!("test"));

    let rows = vec![row];
    let arrow_rows = convert_db_rows_to_arrow(&rows, &schema).unwrap();

    match &arrow_rows[0][0] {
        Some(Value::Int(i)) => assert_eq!(*i, 42),
        _ => panic!("Expected Int"),
    }
    match &arrow_rows[0][1] {
        Some(Value::Float(f)) => assert!((f - 2.5).abs() < 0.001),
        _ => panic!("Expected Float"),
    }
    match &arrow_rows[0][2] {
        Some(Value::Bool(b)) => assert!(b),
        _ => panic!("Expected Bool"),
    }
    match &arrow_rows[0][3] {
        Some(Value::String(s)) => assert_eq!(s, "test"),
        _ => panic!("Expected String"),
    }
}

// --- Int32 conversion ---

#[test]
fn test_int32_conversion_from_json_number() {
    let schema = Arc::new(Schema::new(vec![Field::new("val", DataType::Int32, false)]));
    let mut row = HashMap::new();
    row.insert("val".to_string(), json!(100));
    let rows = vec![row];
    let arrow_rows = convert_db_rows_to_arrow(&rows, &schema).unwrap();
    match &arrow_rows[0][0] {
        Some(Value::Int(i)) => assert_eq!(*i, 100),
        other => panic!("Expected Int, got {:?}", other),
    }
}

#[test]
fn test_int32_overflow_returns_error() {
    let schema = Arc::new(Schema::new(vec![Field::new("val", DataType::Int32, false)]));
    let mut row = HashMap::new();
    // i64::MAX cannot fit in i32
    row.insert("val".to_string(), json!(i64::MAX));
    let rows = vec![row];
    let result = convert_db_rows_to_arrow(&rows, &schema);
    assert!(
        matches!(result, Err(ArrowFlightError::Conversion(_))),
        "expected Conversion error for Int32 overflow, got: {result:?}"
    );
}

#[test]
fn test_int32_from_non_number_returns_error() {
    let schema = Arc::new(Schema::new(vec![Field::new("val", DataType::Int32, false)]));
    let mut row = HashMap::new();
    row.insert("val".to_string(), json!("not-a-number"));
    let rows = vec![row];
    let result = convert_db_rows_to_arrow(&rows, &schema);
    assert!(
        matches!(result, Err(ArrowFlightError::Conversion(_))),
        "expected Conversion error for non-number Int32, got: {result:?}"
    );
}

// --- Int64 conversion ---

#[test]
fn test_int64_from_non_number_returns_error() {
    let schema = Arc::new(Schema::new(vec![Field::new("val", DataType::Int64, false)]));
    let mut row = HashMap::new();
    row.insert("val".to_string(), json!(true));
    let rows = vec![row];
    let result = convert_db_rows_to_arrow(&rows, &schema);
    assert!(
        matches!(result, Err(ArrowFlightError::Conversion(_))),
        "expected Conversion error for non-number Int64, got: {result:?}"
    );
}

// --- Float64 conversion ---

#[test]
fn test_float64_from_non_number_returns_error() {
    let schema = Arc::new(Schema::new(vec![Field::new("val", DataType::Float64, false)]));
    let mut row = HashMap::new();
    row.insert("val".to_string(), json!("three-point-one-four"));
    let rows = vec![row];
    let result = convert_db_rows_to_arrow(&rows, &schema);
    assert!(
        matches!(result, Err(ArrowFlightError::Conversion(_))),
        "expected Conversion error for non-number Float64, got: {result:?}"
    );
}

/// A float's `NaN` and infinities arrive as the strings a `float4`/`float8` cell decodes them
/// to, and are served as those floats.
#[test]
fn a_float64_reads_the_nan_and_infinity_strings_as_floats() {
    let schema = Arc::new(Schema::new(vec![Field::new("val", DataType::Float64, true)]));
    let rows: Vec<_> = ["NaN", "Infinity", "-Infinity"]
        .into_iter()
        .map(|text| HashMap::from([("val".to_string(), json!(text))]))
        .collect();
    let converted = convert_db_rows_to_arrow(&rows, &schema).unwrap();
    let floats: Vec<f64> = converted
        .iter()
        .map(|row| match row[0] {
            Some(Value::Float(v)) => v,
            ref other => panic!("expected a float, got {other:?}"),
        })
        .collect();
    assert!(floats[0].is_nan());
    assert!(floats[1].is_infinite() && floats[1].is_sign_positive());
    assert!(floats[2].is_infinite() && floats[2].is_sign_negative());
}

/// A whole double beyond an integer's exactness arrives as the JSON integer or long digit
/// text its shortest form is, and converts to the same bits.
#[test]
fn a_float64_converts_a_large_whole_double_to_the_same_bits() {
    let schema = Arc::new(Schema::new(vec![Field::new("val", DataType::Float64, true)]));
    for v in [1e20, 9_007_199_254_740_994.0, f64::MAX] {
        let cell: serde_json::Value = serde_json::from_str(&v.to_string()).unwrap();
        let rows = vec![HashMap::from([("val".to_string(), cell.clone())])];
        let converted = convert_db_rows_to_arrow(&rows, &schema).unwrap();
        match converted[0][0] {
            Some(Value::Float(got)) => assert_eq!(got.to_bits(), v.to_bits(), "{cell}"),
            ref other => panic!("{cell}: expected a float, got {other:?}"),
        }
    }
}

/// No other string is a float: the three spellings exactly, in their case.
#[test]
fn a_float64_refuses_any_other_spelling_of_nan_or_infinity() {
    let schema = Arc::new(Schema::new(vec![Field::new("val", DataType::Float64, true)]));
    for text in [
        "nan",
        "inf",
        "-inf",
        "infinity",
        "+Infinity",
        " NaN",
        "NaN ",
    ] {
        let rows = vec![HashMap::from([("val".to_string(), json!(text))])];
        assert!(
            matches!(
                convert_db_rows_to_arrow(&rows, &schema),
                Err(ArrowFlightError::Conversion(_))
            ),
            "{text}"
        );
    }
}

// --- Boolean conversion ---

#[test]
fn test_boolean_false_is_preserved() {
    let schema = Arc::new(Schema::new(vec![Field::new("flag", DataType::Boolean, false)]));
    let mut row = HashMap::new();
    row.insert("flag".to_string(), json!(false));
    let rows = vec![row];
    let arrow_rows = convert_db_rows_to_arrow(&rows, &schema).unwrap();
    match &arrow_rows[0][0] {
        Some(Value::Bool(b)) => assert!(!b),
        other => panic!("Expected Bool(false), got {:?}", other),
    }
}

#[test]
fn test_boolean_from_string_returns_error() {
    let schema = Arc::new(Schema::new(vec![Field::new("flag", DataType::Boolean, false)]));
    let mut row = HashMap::new();
    row.insert("flag".to_string(), json!("true"));
    let rows = vec![row];
    let result = convert_db_rows_to_arrow(&rows, &schema);
    assert!(
        matches!(result, Err(ArrowFlightError::Conversion(_))),
        "expected Conversion error for string in Boolean column, got: {result:?}"
    );
}

#[test]
fn test_boolean_from_number_returns_error() {
    let schema = Arc::new(Schema::new(vec![Field::new("flag", DataType::Boolean, false)]));
    let mut row = HashMap::new();
    row.insert("flag".to_string(), json!(1));
    let rows = vec![row];
    let result = convert_db_rows_to_arrow(&rows, &schema);
    assert!(
        matches!(result, Err(ArrowFlightError::Conversion(_))),
        "expected Conversion error for number in Boolean column, got: {result:?}"
    );
}

// --- Utf8 coercions ---

#[test]
fn test_utf8_from_number_is_coerced_to_string() {
    let schema = Arc::new(Schema::new(vec![Field::new("label", DataType::Utf8, false)]));
    let mut row = HashMap::new();
    row.insert("label".to_string(), json!(42));
    let rows = vec![row];
    let arrow_rows = convert_db_rows_to_arrow(&rows, &schema).unwrap();
    match &arrow_rows[0][0] {
        Some(Value::String(s)) => assert_eq!(s, "42"),
        other => panic!("Expected String(\"42\"), got {:?}", other),
    }
}

#[test]
fn test_utf8_from_bool_is_coerced_to_string() {
    let schema = Arc::new(Schema::new(vec![Field::new("label", DataType::Utf8, false)]));
    let mut row = HashMap::new();
    row.insert("label".to_string(), json!(true));
    let rows = vec![row];
    let arrow_rows = convert_db_rows_to_arrow(&rows, &schema).unwrap();
    match &arrow_rows[0][0] {
        Some(Value::String(s)) => assert_eq!(s, "true"),
        other => panic!("Expected String(\"true\"), got {:?}", other),
    }
}

// --- Timestamp (microsecond) conversion ---

#[test]
fn test_timestamp_microsecond_from_rfc3339_string() {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "ts",
        DataType::Timestamp(arrow::datatypes::TimeUnit::Microsecond, None),
        false,
    )]));
    let mut row = HashMap::new();
    row.insert("ts".to_string(), json!("2026-01-01T00:00:00Z"));
    let rows = vec![row];
    let arrow_rows = convert_db_rows_to_arrow(&rows, &schema).unwrap();
    match &arrow_rows[0][0] {
        Some(Value::Timestamp(micros)) => assert!(*micros > 0),
        other => panic!("Expected Timestamp, got {:?}", other),
    }
}

#[test]
fn test_timestamp_microsecond_from_naive_datetime_string() {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "ts",
        DataType::Timestamp(arrow::datatypes::TimeUnit::Microsecond, None),
        false,
    )]));
    let mut row = HashMap::new();
    row.insert("ts".to_string(), json!("2026-03-06T12:00:00"));
    let rows = vec![row];
    let arrow_rows = convert_db_rows_to_arrow(&rows, &schema).unwrap();
    match &arrow_rows[0][0] {
        Some(Value::Timestamp(_)) => {},
        other => panic!("Expected Timestamp, got {:?}", other),
    }
}

#[test]
fn test_timestamp_microsecond_from_integer() {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "ts",
        DataType::Timestamp(arrow::datatypes::TimeUnit::Microsecond, None),
        false,
    )]));
    let ts_micros = 1_700_000_000_000_000i64;
    let mut row = HashMap::new();
    row.insert("ts".to_string(), json!(ts_micros));
    let rows = vec![row];
    let arrow_rows = convert_db_rows_to_arrow(&rows, &schema).unwrap();
    match &arrow_rows[0][0] {
        Some(Value::Timestamp(v)) => assert_eq!(*v, ts_micros),
        other => panic!("Expected Timestamp({ts_micros}), got {:?}", other),
    }
}

#[test]
fn test_timestamp_microsecond_from_invalid_string_returns_error() {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "ts",
        DataType::Timestamp(arrow::datatypes::TimeUnit::Microsecond, None),
        false,
    )]));
    let mut row = HashMap::new();
    row.insert("ts".to_string(), json!("not-a-timestamp"));
    let rows = vec![row];
    let result = convert_db_rows_to_arrow(&rows, &schema);
    assert!(
        matches!(result, Err(ArrowFlightError::Conversion(_))),
        "expected Conversion error for invalid timestamp string, got: {result:?}"
    );
}

#[test]
fn test_timestamp_microsecond_from_boolean_returns_error() {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "ts",
        DataType::Timestamp(arrow::datatypes::TimeUnit::Microsecond, None),
        false,
    )]));
    let mut row = HashMap::new();
    row.insert("ts".to_string(), json!(true));
    let rows = vec![row];
    let result = convert_db_rows_to_arrow(&rows, &schema);
    assert!(
        matches!(result, Err(ArrowFlightError::Conversion(_))),
        "expected Conversion error for boolean in Timestamp column, got: {result:?}"
    );
}

// --- Date32 conversion ---

#[test]
fn test_date32_from_iso_string() {
    let schema = Arc::new(Schema::new(vec![Field::new("d", DataType::Date32, false)]));
    let mut row = HashMap::new();
    row.insert("d".to_string(), json!("1970-01-01"));
    let rows = vec![row];
    let arrow_rows = convert_db_rows_to_arrow(&rows, &schema).unwrap();
    match &arrow_rows[0][0] {
        // 1970-01-01 is day 0 since Unix epoch
        Some(Value::Date(days)) => assert_eq!(*days, 0),
        other => panic!("Expected Date(0), got {:?}", other),
    }
}

#[test]
fn test_date32_from_integer() {
    let schema = Arc::new(Schema::new(vec![Field::new("d", DataType::Date32, false)]));
    let mut row = HashMap::new();
    row.insert("d".to_string(), json!(18500i32));
    let rows = vec![row];
    let arrow_rows = convert_db_rows_to_arrow(&rows, &schema).unwrap();
    match &arrow_rows[0][0] {
        Some(Value::Date(days)) => assert_eq!(*days, 18500),
        other => panic!("Expected Date(18500), got {:?}", other),
    }
}

#[test]
fn test_date32_from_invalid_string_returns_error() {
    let schema = Arc::new(Schema::new(vec![Field::new("d", DataType::Date32, false)]));
    let mut row = HashMap::new();
    row.insert("d".to_string(), json!("not-a-date"));
    let rows = vec![row];
    let result = convert_db_rows_to_arrow(&rows, &schema);
    assert!(
        matches!(result, Err(ArrowFlightError::Conversion(_))),
        "expected Conversion error for invalid date string, got: {result:?}"
    );
}

#[test]
fn test_date32_from_boolean_returns_error() {
    let schema = Arc::new(Schema::new(vec![Field::new("d", DataType::Date32, false)]));
    let mut row = HashMap::new();
    row.insert("d".to_string(), json!(true));
    let rows = vec![row];
    let result = convert_db_rows_to_arrow(&rows, &schema);
    assert!(
        matches!(result, Err(ArrowFlightError::Conversion(_))),
        "expected Conversion error for boolean in Date32 column, got: {result:?}"
    );
}

// --- Unsupported types ---

#[test]
fn test_unsupported_data_type_returns_conversion_error() {
    let schema = Arc::new(Schema::new(vec![Field::new("val", DataType::LargeUtf8, false)]));
    let mut row = HashMap::new();
    row.insert("val".to_string(), json!("hello"));
    let rows = vec![row];
    let result = convert_db_rows_to_arrow(&rows, &schema);
    assert!(
        matches!(result, Err(ArrowFlightError::Conversion(_))),
        "expected Conversion error for unsupported data type, got: {result:?}"
    );
}

// --- Empty rows ---

#[test]
fn test_empty_rows_returns_empty_arrow_rows() {
    let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
    let rows: Vec<HashMap<String, serde_json::Value>> = vec![];
    let arrow_rows = convert_db_rows_to_arrow(&rows, &schema).unwrap();
    assert!(arrow_rows.is_empty(), "{arrow_rows:?}");
}

// --- null JSON values vs missing keys ---

#[test]
fn test_json_null_treated_as_none() {
    let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
    let mut row = HashMap::new();
    row.insert("id".to_string(), json!(null));
    let rows = vec![row];
    let arrow_rows = convert_db_rows_to_arrow(&rows, &schema).unwrap();
    assert_eq!(arrow_rows[0][0], None);
}

/// A `numeric`'s digits become a `Decimal128` integer at the field's scale with every digit
/// kept, and a value with no exact form there is refused, naming it.
#[test]
fn a_numerics_digits_become_its_decimal128_units() {
    for (digits, scale, units) in [
        ("1.5", 2, 150),
        ("1.50", 2, 150),
        ("-0.05", 2, -5),
        ("12", 0, 12),
        ("12345678901234567.89", 2, 1_234_567_890_123_456_789),
    ] {
        assert_eq!(decimal_units(digits, scale).unwrap(), units, "{digits} at scale {scale}");
    }
    for (digits, scale) in [
        ("NaN", 2),
        ("Infinity", 2),
        ("-Infinity", 2),
        ("1.234", 2),
        ("", 2),
        (".5", 2),
        ("1e3", 2),
        ("1234567890123456789012345678901234567890", 0),
    ] {
        let Err(ArrowFlightError::Conversion(message)) = decimal_units(digits, scale) else {
            panic!("`{digits}` at scale {scale} must be refused");
        };
        assert!(message.contains(&format!("`{digits}`")), "{message}");
    }
}

/// A conversion failure names the column it happened in.
#[test]
fn a_decimal128_cell_that_cannot_convert_names_its_column() {
    let schema =
        Arc::new(Schema::new(vec![Field::new("amount", DataType::Decimal128(10, 2), true)]));
    let rows = vec![HashMap::from([("amount".to_string(), json!("NaN"))])];
    let Err(ArrowFlightError::Conversion(message)) = convert_db_rows_to_arrow(&rows, &schema)
    else {
        panic!("a NaN in a Decimal128 column must be refused");
    };
    assert!(message.contains("column `amount`") && message.contains("`NaN`"), "{message}");
}
