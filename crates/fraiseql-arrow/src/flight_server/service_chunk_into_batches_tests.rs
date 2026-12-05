#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

use std::sync::Arc;

use arrow::datatypes::{DataType, Field, Schema};

use super::chunk_into_batches;
use crate::convert::{ConvertConfig, RowToArrowConverter, Value};

fn converter(batch_size: usize) -> RowToArrowConverter {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("name", DataType::Utf8, true),
    ]));
    RowToArrowConverter::new(schema, ConvertConfig { batch_size })
}

#[test]
fn zero_batch_size_does_not_panic_on_empty_input() {
    // `slice::chunks(0)` panics regardless of length — even on an empty
    // slice. The helper floors the size at 1, so a client `limit = 0`
    // (audit H38) can no longer abort the worker.
    let batches = chunk_into_batches(&[], &converter(0), 0).expect("must not panic");
    assert!(batches.is_empty(), "{batches:?}");
}

#[test]
fn zero_batch_size_still_returns_all_rows() {
    let rows = vec![
        vec![Some(Value::Int(1)), Some(Value::String("a".to_string()))],
        vec![Some(Value::Int(2)), Some(Value::String("b".to_string()))],
        vec![Some(Value::Int(3)), None],
    ];
    let batches = chunk_into_batches(&rows, &converter(0), 0).expect("must not panic");
    let total: usize = batches.iter().map(arrow::array::RecordBatch::num_rows).sum();
    assert_eq!(total, 3, "all rows convert even when batch_size is 0 (floored to 1)");
}
