//! Arrow schemas for the rows a Flight read returns.
//!
//! A read is typed by PostgreSQL's description of its columns where the read carries one,
//! whatever its rows hold and whether or not it has any; a read with no description is typed
//! from the JSON values of its rows.

use std::{collections::HashMap, sync::Arc};

use arrow::datatypes::{DataType, Field, Schema};
use serde_json::Value;

use crate::{
    db::{DescribedRows, DescribedType, NumericType},
    error::ArrowFlightError,
};

/// Infer Arrow schema from raw database rows (JSON objects).
///
/// Field names come from the first row. Field **types** are unified across every
/// row, and the field list is **sorted**, so the same column set always produces
/// the same schema. All fields are nullable.
///
/// Two properties this guarantees, each of which was previously broken:
///
/// - **Deterministic order** (#1002). The field list used to come from `HashMap::iter()`, whose
///   order is unspecified and differs between map instances. `Schema` equality is order-sensitive,
///   so the heterogeneous-schema guard on batched queries (#717) rejected identically-shaped
///   queries at random. Sorting is the only stable order available here: `execute_described_query`
///   returns `HashMap`, so the SELECT order is already lost by this point.
///
/// - **Types that hold for every row** (#1042). Typing from row 0 alone meant a leading `null`
///   silently retyped a numeric column as `Utf8` and stringified every later value, while a leading
///   whole number typed a column `Int64` and the first fractional value failed the entire request.
///   Both outcomes flipped between otherwise-identical requests depending on which row came back
///   first.
///
/// The field *set* is still taken from the first row, so a column absent there is
/// still dropped; that is tracked separately.
///
/// # Arguments
///
/// * `rows` - Vector of `HashMap` representing database rows
///
/// # Returns
///
/// Arrow Schema inferred from the rows
///
/// # Errors
///
/// Returns error if rows are empty or if schema inference fails
pub fn infer_schema_from_rows(
    rows: &[HashMap<String, Value>],
) -> Result<Arc<Schema>, ArrowFlightError> {
    if rows.is_empty() {
        return Err(ArrowFlightError::SchemaNotFound(
            "Cannot infer schema from empty rows".to_string(),
        ));
    }

    // #1180: the field *set* is the union of every row's keys, as the column
    // *types* have been since #1042. It used to be `rows[0].keys()`, and
    // `convert_db_rows_to_arrow` looks columns up **by name** — so a key that
    // never became a field was never read. Its values did not reach the client
    // and nothing was logged: the stream was self-consistent, so no error
    // surfaced and the data was simply absent.
    //
    // Sorted and deduped, so the field order is a property of the data rather
    // than of `HashMap` iteration order, and a key seen in several rows is one
    // column.
    let mut names: Vec<&String> = rows.iter().flat_map(HashMap::keys).collect();
    names.sort_unstable();
    names.dedup();

    // `None` = no non-null value seen yet for that column.
    let mut inferred: Vec<Option<DataType>> = vec![None; names.len()];

    for row in rows {
        for (slot, name) in inferred.iter_mut().zip(&names) {
            // `Utf8` is the top of the lattice; nothing can widen it further.
            if slot.as_ref() == Some(&DataType::Utf8) {
                continue;
            }
            let Some(value) = row.get(*name) else {
                continue;
            };
            // JSON null carries no type information: a column that is null in one
            // row and numeric in another is numeric.
            if value.is_null() {
                continue;
            }
            let observed = json_value_to_arrow_type(value);
            *slot = Some(match slot.take() {
                Some(current) => unify_arrow_types(&current, &observed),
                None => observed,
            });
        }
    }

    let arrow_fields: Vec<Field> = names
        .into_iter()
        .zip(inferred)
        .map(|(name, data_type)| {
            // An all-null column becomes `Utf8`, never `DataType::Null`: the array
            // converters reject `Null`, so such a column poisoned the whole result
            // (H37).
            Field::new(name.clone(), data_type.unwrap_or(DataType::Utf8), true)
        })
        .collect();

    Ok(Arc::new(Schema::new(arrow_fields)))
}

/// The Arrow schema of a raw read's rows.
///
/// A described read is typed by its description alone ([`described_arrow_type`]): a column's
/// type is its PostgreSQL type's, never a value's, so a read with no rows is typed too, and a
/// column that is `null` in every row keeps its type. The fields are the described columns',
/// sorted by name and all nullable; of two columns of one name, the later is the one a row
/// holds, and the one typed.
///
/// A read with no description (an adapter that does not describe its reads) is typed by
/// [`infer_schema_from_rows`].
///
/// # Errors
///
/// A described column of a type whose cells are not decoded; an undescribed read with no
/// rows.
pub fn schema_for_read(read: &DescribedRows) -> Result<Arc<Schema>, ArrowFlightError> {
    if read.columns.is_empty() {
        return infer_schema_from_rows(&read.rows);
    }
    let mut typed: Vec<(&str, DataType)> = Vec::with_capacity(read.columns.len());
    for column in &read.columns {
        let data_type = described_arrow_type(&column.kind).map_err(|e| match e {
            ArrowFlightError::Conversion(message) => {
                ArrowFlightError::Conversion(format!("column `{}`: {message}", column.name))
            },
            other => other,
        })?;
        typed.retain(|(name, _)| *name != column.name.as_str());
        typed.push((column.name.as_str(), data_type));
    }
    typed.sort_unstable_by_key(|(name, _)| *name);
    Ok(Arc::new(Schema::new(
        typed
            .into_iter()
            .map(|(name, data_type)| Field::new(name, data_type, true))
            .collect::<Vec<_>>(),
    )))
}

/// The Arrow type a described column travels as, decided by the column's PostgreSQL type.
///
/// An integer is `Int64`, a float `Float64`, a `bool` `Boolean`, a `numeric`
/// [`numeric_arrow_type`]'s; a JSON value and any other decoded type, the date and time types
/// among them, `Utf8`.
///
/// # Errors
///
/// [`ArrowFlightError::Conversion`] for a type whose cells are not decoded, naming it and
/// the cast that gives the column a decoded type.
pub fn described_arrow_type(kind: &DescribedType) -> Result<DataType, ArrowFlightError> {
    Ok(match kind {
        DescribedType::Int2 | DescribedType::Int4 | DescribedType::Int8 => DataType::Int64,
        DescribedType::Float4 | DescribedType::Float8 => DataType::Float64,
        DescribedType::Bool => DataType::Boolean,
        DescribedType::Numeric(numeric) => numeric_arrow_type(*numeric),
        DescribedType::Json | DescribedType::Text => DataType::Utf8,
        DescribedType::Undecodable { pg_type, reason } => {
            return Err(ArrowFlightError::Conversion(format!(
                "PostgreSQL type `{pg_type}` is not decoded: {reason}"
            )));
        },
    })
}

/// The Arrow type a `numeric` column travels as.
///
/// `numeric(p, s)` is `Decimal128(p, s)` when `Decimal128` can hold it: a precision of 38
/// or less and a scale from 0 to the precision. Any other `numeric`, an unconstrained one
/// included, is `Utf8` holding the digits the database printed. It is never a float.
#[must_use]
pub fn numeric_arrow_type(numeric: NumericType) -> DataType {
    if let NumericType::Declared { precision, scale } = numeric {
        let precision = u8::try_from(precision).ok().filter(|p| (1..=38).contains(p));
        let scale = i8::try_from(scale).ok();
        if let (Some(precision), Some(scale)) = (precision, scale) {
            if i8::try_from(precision).is_ok_and(|most| (0..=most).contains(&scale)) {
                return DataType::Decimal128(precision, scale);
            }
        }
    }
    DataType::Utf8
}

/// Least common Arrow type of two values observed in the same column.
fn unify_arrow_types(current: &DataType, observed: &DataType) -> DataType {
    if current == observed {
        return current.clone();
    }

    match (current, observed) {
        // A whole number and a fractional one are both `Float64`. The `Float64`
        // converter accepts integer JSON numbers, whereas the `Int64` one rejects
        // any fraction outright and fails the request.
        (DataType::Int64, DataType::Float64) | (DataType::Float64, DataType::Int64) => {
            DataType::Float64
        },
        // Anything else genuinely mixed renders as text, which every JSON value
        // can do, rather than failing the request.
        _ => DataType::Utf8,
    }
}

/// Infer an Arrow [`DataType`] from a JSON value.
///
/// This is the single source of truth for JSON-row → Arrow type inference,
/// shared by `schema_gen` (this module) and [`crate::metadata`] so the two
/// cannot drift.
///
/// JSON `null` maps to [`DataType::Utf8`] — a nullable string column — **not**
/// [`DataType::Null`]. The array converters reject `DataType::Null`, so a column
/// whose first row happened to be `null` previously poisoned the entire result
/// (H37). A whole-number is `Int64`, any other number `Float64`; arrays and
/// objects are carried as their JSON string form.
pub(crate) fn json_value_to_arrow_type(value: &Value) -> DataType {
    match value {
        Value::Null => DataType::Utf8,
        Value::Bool(_) => DataType::Boolean,
        Value::Number(n) => {
            if n.is_i64() {
                DataType::Int64
            } else {
                DataType::Float64
            }
        },
        Value::String(_) => DataType::Utf8,
        Value::Array(_) => DataType::Utf8, // JSON arrays as strings
        Value::Object(_) => DataType::Utf8, // JSON objects as strings
    }
}

#[cfg(test)]
mod tests;
