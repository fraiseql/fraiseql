//! The rows of a raw read, with each column as PostgreSQL described it.

use std::collections::HashMap;

/// The rows a raw read returned, and each of its columns as PostgreSQL described it.
///
/// A reader that types a column from its values cannot tell a `numeric` from a float: the
/// JSON a `numeric` decodes to is a number, rounded through an `f64`. The description says
/// what the column is, and a `numeric` cell is a string of the digits PostgreSQL printed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DescribedRows {
    /// The result's columns, in the order the statement returns them; empty when the rows
    /// were not described.
    pub columns: Vec<DescribedColumn>,
    /// Each row, keyed by column name.
    pub rows:    Vec<HashMap<String, serde_json::Value>>,
}

impl DescribedRows {
    /// Rows with no description, each column typed by its values.
    #[must_use]
    pub const fn undescribed(rows: Vec<HashMap<String, serde_json::Value>>) -> Self {
        Self {
            columns: Vec::new(),
            rows,
        }
    }

    /// The `numeric` columns, by name.
    pub fn numeric_columns(&self) -> impl Iterator<Item = (&str, NumericType)> {
        self.columns.iter().filter_map(|column| match column.kind {
            DescribedType::Numeric(numeric) => Some((column.name.as_str(), numeric)),
            _ => None,
        })
    }
}

/// One column of a [`DescribedRows`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DescribedColumn {
    /// The column's name.
    pub name: String,
    /// What a cell of the column decodes to, from its PostgreSQL type alone.
    pub kind: DescribedType,
}

impl DescribedColumn {
    /// A column named `name` whose cells decode as `kind` says.
    #[must_use]
    pub fn new(name: impl Into<String>, kind: DescribedType) -> Self {
        Self {
            name: name.into(),
            kind,
        }
    }
}

/// What a described column's cells decode to, decided by its PostgreSQL type alone, so a
/// result with no rows is described as fully as one with rows.
///
/// A present cell decodes to the JSON this names; a SQL `NULL` of any type is `null`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DescribedType {
    /// `int2`: a JSON integer.
    Int2,
    /// `int4`: a JSON integer.
    Int4,
    /// `int8`: a JSON integer.
    Int8,
    /// `float4`: a JSON number, or the string `NaN`, `Infinity` or `-Infinity`.
    Float4,
    /// `float8`: a JSON number, or the string `NaN`, `Infinity` or `-Infinity`.
    Float8,
    /// `bool`: a JSON boolean.
    Bool,
    /// `numeric`, with what it declares: in a described read, a string of the digits
    /// PostgreSQL printed.
    Numeric(NumericType),
    /// `json`, `jsonb` or an array: any JSON value.
    Json,
    /// Any other decoded type (text, `uuid`, an enum, the date and time types, ...): a JSON
    /// string.
    Text,
    /// A type whose cells are not decoded: a present cell fails the read.
    Undecodable {
        /// The type, as a view's author writes it.
        pg_type: String,
        /// Why it is not decoded, and the cast that gives the column a decoded type.
        reason:  String,
    },
}

/// What a `numeric` column declares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumericType {
    /// `numeric(precision, scale)`. Since PostgreSQL 15 the scale may be negative.
    Declared {
        /// The total number of significant digits.
        precision: u16,
        /// The number of digits after the decimal point.
        scale:     i16,
    },
    /// A `numeric` with no declared precision: any value, at any scale.
    Unconstrained,
}

impl NumericType {
    /// Decode the type modifier PostgreSQL reports for a `numeric` column.
    ///
    /// The modifier is `((precision << 16) | scale) + 4`, the scale an 11-bit signed field;
    /// any value below 4 (PostgreSQL sends `-1`) declares no precision.
    #[must_use]
    pub fn from_type_modifier(type_modifier: i32) -> Self {
        let Some(packed) = type_modifier.checked_sub(4).filter(|packed| *packed >= 0) else {
            return Self::Unconstrained;
        };
        let precision = u16::try_from(packed >> 16).ok();
        let scale = i16::try_from(((packed & 0x7ff) ^ 0x400) - 0x400).ok();
        match (precision, scale) {
            (Some(precision), Some(scale)) => Self::Declared { precision, scale },
            _ => Self::Unconstrained,
        }
    }
}

#[cfg(test)]
mod tests;
