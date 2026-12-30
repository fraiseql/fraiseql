//! Fact Table Introspection Module
//!
//! This module provides functionality to detect and introspect fact tables following
//! FraiseQL's analytics architecture:
//!
//! # Fact Table Pattern
//!
//! - **Table naming**: `tf_*` prefix (table fact)
//! - **Measures**: SQL columns with numeric types (INT, BIGINT, DECIMAL, FLOAT) - for fast
//!   aggregation
//! - **Dimensions**: JSONB `data` column - for flexible GROUP BY
//! - **Denormalized filters**: Indexed SQL columns (`customer_id`, `occurred_at`) - for fast WHERE
//!
//! # No Joins Principle
//!
//! FraiseQL does NOT support joins. All dimensional data must be denormalized into the
//! `data` JSONB column at ETL time (managed by DBA/data team, not FraiseQL).
//!
//! # Example Fact Table
//!
//! ```sql
//! CREATE TABLE tf_sales (
//!     id BIGSERIAL PRIMARY KEY,
//!     -- Measures (SQL columns for fast aggregation)
//!     revenue DECIMAL(10,2) NOT NULL,
//!     quantity INT NOT NULL,
//!     cost DECIMAL(10,2) NOT NULL,
//!     -- Dimensions (JSONB for flexible grouping)
//!     data JSONB NOT NULL,
//!     -- Denormalized filters (indexed for fast WHERE)
//!     customer_id UUID NOT NULL,
//!     product_id UUID NOT NULL,
//!     occurred_at TIMESTAMPTZ NOT NULL,
//!     created_at TIMESTAMPTZ DEFAULT NOW()
//! );
//! ```

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

mod detector;
mod grain;
mod group_keys;
mod linked;
// Re-export from fraiseql-db to avoid duplication
pub use fraiseql_db::{introspector::DatabaseIntrospector, types::DatabaseType};

pub(crate) use self::grain::{date_text, read_date};
pub use self::{
    detector::FactTableDetector,
    grain::{FactGrain, GrainBucket},
    group_keys::{GroupKey, GroupKeySource},
    linked::{edges_answerable, linked_grain_violations},
};

#[cfg(test)]
mod tests;

/// Metadata about a fact table structure
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactTableMetadata {
    /// Table name (e.g., "`tf_sales`")
    pub table_name:               String,
    /// The type the fact table is read as (ruling AB 1).
    ///
    /// Each measure, denormalized filter and dimension path is a field of it, so an aggregate
    /// or a window over the table is gated as a read of that type: a field's `requires_scope`
    /// and `authorize`, and the type's `requires_role`. `None`: the table declares no field
    /// gate, and none applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub type_name:                Option<String>,
    /// Who keeps one tenant's aggregate and window from reading another's rows (#1799).
    #[serde(default, skip_serializing_if = "FactRowScope::is_server")]
    pub row_scope:                FactRowScope,
    /// The row filters the server applies to the table's aggregate and window roots (#1800),
    /// as a query's `inject_params` filter its rows: each key is one of the
    /// `denormalized_filters`, compared with the value its source resolves for the caller.
    ///
    /// Empty: the roots inherit the linked type's own `inject_params`, if it declares any
    /// ([`CompiledSchema::fact_table_inject_scope`](crate::schema::CompiledSchema::fact_table_inject_scope)).
    #[serde(default, skip_serializing_if = "indexmap::IndexMap::is_empty")]
    pub inject_params:            indexmap::IndexMap<String, crate::schema::InjectedParamSource>,
    /// Measures (aggregatable numeric columns)
    pub measures:                 Vec<MeasureColumn>,
    /// Dimension column (JSONB)
    pub dimensions:               DimensionColumn,
    /// Denormalized filter columns
    pub denormalized_filters:     Vec<FilterColumn>,
    /// Calendar dimensions for optimized temporal aggregations
    #[serde(default)]
    pub calendar_dimensions:      Vec<CalendarDimension>,
    /// Maps deep JSONB dimension paths to flat SQL column names.
    ///
    /// When a materialized view denormalizes dimension values into flat columns
    /// (e.g. `category_id INT` instead of `data->'dimensions'->'category'->>'id'`),
    /// this mapping tells the GROUP BY generator to use `GROUP BY "category_id"`
    /// instead of JSONB extraction. Enables btree index usage.
    #[serde(default)]
    pub native_dimension_mapping: BTreeMap<String, String>,
    /// The period each row stands for, when the table is rolled up. `None`: a row
    /// stands for its own time value, and every bound and bucket is answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grain:                    Option<FactGrain>,
}

impl FactTableMetadata {
    /// The faults in the declared grain: its column must be a declared `date` filter that
    /// no calendar dimension reads. One message per fault.
    #[must_use]
    pub fn grain_violations(&self) -> Vec<String> {
        let Some(grain) = &self.grain else {
            return Vec::new();
        };
        let table = &self.table_name;
        let column = &grain.column;
        let mut violations = Vec::new();
        match self.denormalized_filters.iter().find(|f| &f.name == column) {
            None => violations.push(format!(
                "fact table `{table}`: `grain.column` `{column}` is not one of its \
                 `denormalized_filters`"
            )),
            Some(filter) if filter.sql_type != SqlType::Date => violations.push(format!(
                "fact table `{table}`: `grain` is for date columns only, and `{column}` is \
                 {:?}",
                filter.sql_type
            )),
            Some(_) => {},
        }
        if self.calendar_dimensions.iter().any(|c| &c.source_column == column) {
            violations.push(format!(
                "fact table `{table}`: a calendar dimension reads `{column}`, the `grain` \
                 column; a rolled-up table's rows have no finer calendar"
            ));
        }
        violations
    }

    /// The measure named `name`.
    #[must_use]
    pub fn measure(&self, name: &str) -> Option<&MeasureColumn> {
        self.measures.iter().find(|m| m.name == name)
    }

    /// One message per measure whose `column` is not a single SQL identifier.
    #[must_use]
    pub fn column_violations(&self) -> Vec<String> {
        self.measures
            .iter()
            .filter_map(|m| m.column.as_deref().map(|column| (m, column)))
            .filter(|(_, column)| !is_column_identifier(column))
            .map(|(m, column)| {
                format!(
                    "fact table `{}`, measure `{}`: `column` {column:?} is not a SQL column \
                     name: one identifier, `[A-Za-z_][A-Za-z0-9_]*`, at most 63 bytes",
                    self.table_name, m.name
                )
            })
            .collect()
    }

    /// The measures whose declared additivity cannot be planned (#1459): `over` must be a
    /// denormalized time column (`date`, `timestamp`), and `entity` must name at least one
    /// denormalized column, each declared. One message per fault.
    #[must_use]
    pub fn additivity_violations(&self) -> Vec<String> {
        let mut violations = Vec::new();
        for measure in &self.measures {
            let (over, entity) = match &measure.additivity {
                Additivity::SemiAdditive { over, entity, .. }
                | Additivity::Delta { over, entity } => (over, entity),
                Additivity::Additive | Additivity::NonAdditive => continue,
            };
            let prefix = format!("fact table `{}`, measure `{}`", self.table_name, measure.name);
            match self.denormalized_filters.iter().find(|f| f.name == *over) {
                None => violations.push(format!(
                    "{prefix}: `over` names `{over}`, which is not a denormalized column"
                )),
                Some(f)
                    if !matches!(
                        f.sql_type,
                        SqlType::Date | SqlType::TimestampTz | SqlType::LocalTimestamp
                    ) =>
                {
                    violations.push(format!(
                        "{prefix}: `over` names `{over}`, which is not a time column (date or \
                         timestamp)"
                    ));
                },
                Some(_) => {},
            }
            if entity.is_empty() {
                violations.push(format!(
                    "{prefix}: `entity` names no column; name the columns that identify what the \
                     value belongs to"
                ));
            }
            for column in entity {
                if !self.denormalized_filters.iter().any(|f| f.name == *column) {
                    violations.push(format!(
                        "{prefix}: `entity` names `{column}`, which is not a denormalized column"
                    ));
                }
            }
        }
        violations
    }

    /// The declared dimension path named `field`, in either casing.
    #[must_use]
    pub fn declared_dimension(&self, field: &str) -> Option<&DimensionPath> {
        let key = dimension_key(field);
        self.dimensions
            .paths
            .iter()
            .find(|p| p.name == field || dimension_key(&p.name) == key)
    }

    /// Where the JSONB dimension a request names as `field` is read: the
    /// [`DimensionPath::segments`] of the declared path of that name (#1517).
    ///
    /// The one resolution of a JSONB dimension: `groupBy`, a window's select, partition,
    /// order and function keys, and `where` on both roots go through it. A fact table's
    /// JSONB dimensions are readable only at declared paths, so a name no path declares
    /// is refused whatever the column holds, and a table that declares none serves its
    /// measures and columns only.
    ///
    /// # Errors
    ///
    /// [`FraiseQLError::Validation`](crate::error::FraiseQLError::Validation) when no path
    /// declares `field`, or when the declared `json_path` does not parse (load refuses such
    /// a schema).
    pub fn dimension_location(&self, field: &str) -> crate::error::Result<Vec<String>> {
        self.declared_dimension(field).map_or_else(
            || {
                Err(crate::error::FraiseQLError::validation(format!(
                    "Dimension '{field}' not found in fact table '{}': its JSONB dimensions are \
                     readable only at declared paths; declare it under dimensions.paths",
                    self.table_name
                )))
            },
            |p| p.segments(&self.dimensions.name),
        )
    }

    /// The name of the declared dimension path read at `location`: the inverse of
    /// [`dimension_location`](Self::dimension_location), for a gate that classifies a
    /// resolved filter by the field it names.
    #[must_use]
    pub fn dimension_named_at(&self, location: &[String]) -> Option<&str> {
        self.dimensions
            .paths
            .iter()
            .find(|p| p.segments(&self.dimensions.name).is_ok_and(|s| s == location))
            .map(|p| p.name.as_str())
    }

    /// The dimension at `location` (a [`dimension_location`](Self::dimension_location)) as
    /// text: `data->'outer'->>'inner'`, each key escaped.
    #[must_use]
    pub fn dimension_text_sql(&self, location: &[String]) -> String {
        use crate::backend::path_escape::escape_postgres_jsonb_segment;
        let mut sql = self.dimensions.name.clone();
        if let Some((last, steps)) = location.split_last() {
            for step in steps {
                sql.push_str("->'");
                sql.push_str(&escape_postgres_jsonb_segment(step));
                sql.push('\'');
            }
            sql.push_str("->>'");
            sql.push_str(&escape_postgres_jsonb_segment(last));
            sql.push('\'');
        }
        sql
    }
}

/// A dimension key in the form `native_dimension_mapping` keys compare in (#1231): each
/// `.` segment in `snake_case`, so `itemCategory` and `item_category` name one dimension.
#[must_use]
pub fn dimension_key(key: &str) -> String {
    key.split('.').map(crate::utils::to_snake_case).collect::<Vec<_>>().join(".")
}

/// A measure column (aggregatable numeric type)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeasureColumn {
    /// Column name (e.g., "revenue")
    pub name:       String,
    /// SQL data type
    pub sql_type:   SqlType,
    /// Is nullable
    pub nullable:   bool,
    /// How the measure aggregates over time (#1459). Omitted: [`Additivity::Additive`].
    #[serde(default, skip_serializing_if = "Additivity::is_additive")]
    pub additivity: Additivity,
    /// The SQL column the measure is read from, when it is not `name`: a
    /// pre-aggregated view storing `volume` as `volume_total`. Quoted wherever it is read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column:     Option<String>,
}

impl MeasureColumn {
    /// The column the measure is stored in: its `column`, or else its `name`.
    #[must_use]
    pub fn stored_column(&self) -> &str {
        self.column.as_deref().unwrap_or(&self.name)
    }

    /// The SQL that reads the measure: its `column`, quoted, or else its `name`.
    #[must_use]
    pub fn sql(&self) -> String {
        self.column.as_deref().map_or_else(
            || self.name.clone(),
            crate::backend::identifier::quote_postgres_identifier,
        )
    }
}

/// Whether `column` can be a measure's `column`: one unqualified SQL identifier,
/// `[A-Za-z_][A-Za-z0-9_]*`, the charset every other fact-table column name has, within
/// PostgreSQL's 63 bytes (it truncates a longer one to some other column's name).
fn is_column_identifier(column: &str) -> bool {
    let mut chars = column.chars();
    column.len() <= 63
        && chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// How a measure aggregates over time (#1459).
///
/// A balance or a stock level is not a flow: summed across entities it is meaningful, summed
/// across days it is not. The planner reduces such a measure per entity and per time bucket
/// first, then applies the requested function across entities.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[non_exhaustive]
pub enum Additivity {
    /// Sums across every dimension, time included: a flow (revenue, quantity).
    #[default]
    Additive,
    /// Reduced over `over` per `entity` with `using`, then aggregated across entities.
    SemiAdditive {
        /// The denormalized time column the measure is reduced over.
        over:   String,
        /// How the values of one entity within a bucket reduce to one.
        using:  SemiAdditiveReduction,
        /// The denormalized columns that identify the entity the value belongs to.
        entity: Vec<String>,
    },
    /// The change within a bucket (`last - first`) per `entity`, then aggregated across
    /// entities: a cumulative counter (an odometer, a lifetime total).
    Delta {
        /// The denormalized time column.
        over:   String,
        /// The denormalized columns that identify the entity.
        entity: Vec<String>,
    },
    /// Aggregates across nothing (a ratio, a percentile): every aggregate over it is refused.
    NonAdditive,
}

impl Additivity {
    /// Whether this is the default, [`Additivity::Additive`].
    #[must_use]
    pub const fn is_additive(&self) -> bool {
        matches!(self, Self::Additive)
    }
}

/// How the values of one entity within one time bucket reduce to one (#1459).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SemiAdditiveReduction {
    /// The last known value up to the bucket's end, carried forward from an earlier bucket
    /// when the entity has no row in this one (a closing balance).
    Last,
    /// The first value in the bucket, or the last known value before it when the entity has
    /// no row in the bucket (an opening balance).
    First,
    /// The mean of the entity's values within the bucket.
    Avg,
    /// The least of the entity's values within the bucket.
    Min,
    /// The greatest of the entity's values within the bucket.
    Max,
}

/// SQL data types
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SqlType {
    /// SMALLINT, INT, INTEGER
    Int,
    /// BIGINT
    BigInt,
    /// DECIMAL, NUMERIC
    Decimal,
    /// REAL, FLOAT, DOUBLE PRECISION
    Float,
    /// JSONB (PostgreSQL)
    Jsonb,
    /// JSON (MySQL, SQL Server)
    Json,
    /// TEXT, VARCHAR
    Text,
    /// UUID
    Uuid,
    /// TIMESTAMPTZ (`timestamp with time zone`): an instant.
    TimestampTz,
    /// TIMESTAMP (`timestamp without time zone`): a date and a time of day in no zone.
    ///
    /// Its own variant, not one with [`Self::TimestampTz`]: it is published as a
    /// `LocalDateTime`, read without an offset, and compared without the session's zone
    /// (#1929). An artifact naming the old variant that covered both does not load.
    LocalTimestamp,
    /// DATE
    Date,
    /// BOOLEAN
    Boolean,
    /// LTREE (PostgreSQL `ltree` extension): a materialized tree path (#1498). A filter
    /// column of this type takes the path operators, groups by tree level or depth, and
    /// resolves node ids through its declared `hierarchy`.
    Ltree,
    /// Other types
    Other(String),
}

/// Dimension column (JSONB)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DimensionColumn {
    /// Column name (default: "dimensions" for fact tables)
    pub name:  String,
    /// Detected dimension paths (optional, extracted from sample data)
    pub paths: Vec<DimensionPath>,
}

/// A dimension path within the JSONB column
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DimensionPath {
    /// Path name (e.g., "category")
    pub name:      String,
    /// JSON path (e.g., "dimensions->>'category'" for PostgreSQL)
    pub json_path: String,
    /// Data type hint
    pub data_type: String,
}

impl DimensionPath {
    /// The JSON keys `json_path` reads, outermost first: `data->'machine'->>'model'` on
    /// column `data` is `["machine", "model"]` (#1517).
    ///
    /// The runtime reads a declared dimension at this location, by `groupBy` and by `where`,
    /// so the path is parsed, not trusted: it must be the dimensions column followed by
    /// `->'key'` steps and one final `->>'key'`, each key a single-quoted literal (`''`
    /// escapes a quote). Load refuses any other shape, so a request never meets one.
    ///
    /// # Errors
    ///
    /// [`FraiseQLError::Validation`](crate::error::FraiseQLError::Validation) naming the
    /// path and the expected shape.
    pub fn segments(&self, column: &str) -> crate::error::Result<Vec<String>> {
        let refuse = || {
            crate::error::FraiseQLError::validation(format!(
                "dimension path `{}`: json_path `{}` must read the dimensions column `{column}` \
                 as `{column}->'key'->>'key'` (any number of `->'key'` steps, one final \
                 `->>'key'`)",
                self.name, self.json_path
            ))
        };
        let mut rest = self.json_path.trim().strip_prefix(column).ok_or_else(refuse)?;
        let mut segments = Vec::new();
        loop {
            let rest_trimmed = rest.trim_start();
            let (last, after_arrow) = if let Some(r) = rest_trimmed.strip_prefix("->>") {
                (true, r)
            } else if let Some(r) = rest_trimmed.strip_prefix("->") {
                (false, r)
            } else {
                return Err(refuse());
            };
            let (key, remainder) = quoted_literal(after_arrow.trim_start()).ok_or_else(refuse)?;
            segments.push(key);
            rest = remainder;
            if last {
                return if rest.trim().is_empty() {
                    Ok(segments)
                } else {
                    Err(refuse())
                };
            }
        }
    }
}

/// A leading single-quoted SQL literal (`'it''s'` → `it's`) and the text after it.
fn quoted_literal(text: &str) -> Option<(String, &str)> {
    let mut chars = text.char_indices();
    if chars.next()?.1 != '\'' {
        return None;
    }
    let mut value = String::new();
    while let Some((_, c)) = chars.next() {
        if c != '\'' {
            value.push(c);
            continue;
        }
        match chars.clone().next() {
            Some((_, '\'')) => {
                value.push('\'');
                chars.next();
            },
            _ => return (!value.is_empty()).then_some((value, chars.as_str())),
        }
    }
    None
}

/// Calendar dimension metadata (pre-computed temporal fields)
///
/// Calendar dimensions provide 10-20x performance improvements for temporal aggregations
/// by using pre-computed JSONB columns (`date_info`, `month_info`, etc.) instead of runtime
/// `DATE_TRUNC` operations.
///
/// # Multi-Column Pattern
///
/// - 7 JSONB columns: `date_info`, `week_info`, `month_info`, `quarter_info`, `semester_info`,
///   `year_info`, `decade_info`
/// - Each contains hierarchical temporal buckets (e.g., `date_info` has: date, week, month,
///   quarter, year)
/// - Pre-populated by user's ETL (FraiseQL reads, doesn't populate)
///
/// # Example
///
/// ```json
/// {
///   "date": "2024-03-15",
///   "week": 11,
///   "month": 3,
///   "quarter": 1,
///   "semester": 1,
///   "year": 2024
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarDimension {
    /// Source timestamp column (e.g., "`occurred_at`")
    pub source_column: String,

    /// Available calendar granularity columns
    pub granularities: Vec<CalendarGranularity>,
}

/// Calendar granularity column with pre-computed fields
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarGranularity {
    /// Column name (e.g., "`date_info`", "`month_info`")
    pub column_name: String,

    /// Temporal buckets available in this column
    pub buckets: Vec<CalendarBucket>,
}

/// Pre-computed temporal bucket in calendar JSONB
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarBucket {
    /// JSON path key (e.g., "date", "month", "quarter")
    pub json_key: String,

    /// Corresponding `TemporalBucket` enum
    pub bucket_type: crate::compiler::aggregate_types::TemporalBucket,

    /// Data type (e.g., "date", "integer")
    pub data_type: String,
}

/// A denormalized filter column
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilterColumn {
    /// Column name (e.g., "`customer_id`")
    pub name:      String,
    /// SQL data type
    pub sql_type:  SqlType,
    /// Is indexed (for performance)
    pub indexed:   bool,
    /// The declared hierarchy (`[hierarchies.<name>]`) an `ltree` path column is a path
    /// of, so `descendant_of_id` / `ancestor_of_id` can resolve a node id to its path
    /// (#1498). `None`: the column takes the path operators only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hierarchy: Option<String>,
}

/// Who scopes the rows an aggregate or a window over a fact table reads (#1799).
///
/// In a schema that scopes its reads by `inject_params`, an aggregate or a window root has
/// no `inject_params` of its own: the server can scope it only through a row policy, and
/// refuses it otherwise. A relation that filters its own rows says so here, and so does a
/// fact table every tenant reads the same. In a multi-tenant schema every fact table
/// declares one of these, or `inject_params`.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum FactRowScope {
    /// The server scopes the rows, or refuses the read when it cannot.
    #[default]
    Server,
    /// The relation filters its own rows, on values the server sets per request (a
    /// `current_setting(...)` fed by `[session_variables]`), never on client input. The
    /// server adds no tenant predicate.
    Relation,
    /// Every tenant reads the same rows: the fact table holds no tenant's data. The server
    /// adds no tenant predicate.
    Shared,
}

impl FactRowScope {
    /// `true` for the default, [`FactRowScope::Server`].
    #[must_use]
    pub const fn is_server(&self) -> bool {
        matches!(self, Self::Server)
    }
}

/// Aggregation strategy for fact tables
///
/// Determines how fact table data is updated and structured.
///
/// # Strategies
///
/// - **Incremental**: New records added (e.g., transaction logs)
/// - **`AccumulatingSnapshot`**: Records updated with new events (e.g., order milestones)
/// - **`PeriodicSnapshot`**: Complete snapshot at regular intervals (e.g., daily inventory)
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum AggregationStrategy {
    /// New records are appended (e.g., transaction logs, event streams)
    #[serde(rename = "incremental")]
    #[default]
    Incremental,

    /// Records are updated with new events (e.g., order status changes)
    #[serde(rename = "accumulating_snapshot")]
    AccumulatingSnapshot,

    /// Complete snapshots at regular intervals (e.g., daily inventory levels)
    #[serde(rename = "periodic_snapshot")]
    PeriodicSnapshot,
}

/// Explicit fact table schema declaration
///
/// Allows users to explicitly declare fact table metadata instead of relying on
/// auto-detection. Explicit declarations take precedence over auto-detected metadata.
///
/// # Example
///
/// ```json
/// {
///   "name": "tf_sales",
///   "measures": ["amount", "quantity", "discount"],
///   "dimensions": ["product_id", "region_id", "date_id"],
///   "primary_key": "id",
///   "metadata": {
///     "aggregation_strategy": "incremental",
///     "grain": ["date", "product", "region"]
///   }
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactTableDeclaration {
    /// Fact table name (e.g., "`tf_sales`")
    pub name: String,

    /// Measure column names (aggregatable numeric fields)
    pub measures: Vec<String>,

    /// Dimension column names or paths within JSONB
    pub dimensions: Vec<String>,

    /// Primary key column name
    pub primary_key: String,

    /// Optional metadata about the fact table
    pub metadata: Option<FactTableDeclarationMetadata>,
}

/// Metadata for explicitly declared fact tables
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactTableDeclarationMetadata {
    /// Aggregation strategy (how data is updated)
    #[serde(default)]
    pub aggregation_strategy: AggregationStrategy,

    /// Grain of the fact table (combination of dimensions that makes a unique record)
    pub grain: Vec<String>,

    /// Column containing snapshot date (for periodic snapshots)
    pub snapshot_date_column: Option<String>,

    /// Whether this is a slowly changing dimension
    #[serde(default)]
    pub is_slowly_changing_dimension: bool,
}

impl SqlType {
    /// Parse SQL type from string (database-specific)
    #[must_use]
    pub fn from_str_postgres(type_name: &str) -> Self {
        match type_name.to_lowercase().as_str() {
            "smallint" | "int" | "integer" | "int2" | "int4" => Self::Int,
            "bigint" | "int8" => Self::BigInt,
            "decimal" | "numeric" => Self::Decimal,
            "real" | "float" | "double precision" | "float4" | "float8" => Self::Float,
            "jsonb" => Self::Jsonb,
            "json" => Self::Json,
            "text" | "varchar" | "character varying" | "char" | "character" => Self::Text,
            "uuid" => Self::Uuid,
            "timestamptz" | "timestamp with time zone" => Self::TimestampTz,
            "timestamp" | "timestamp without time zone" => Self::LocalTimestamp,
            "date" => Self::Date,
            "boolean" | "bool" => Self::Boolean,
            "ltree" => Self::Ltree,
            other => Self::Other(other.to_string()),
        }
    }

    /// Parse SQL type from string (MySQL)
    #[must_use]
    pub fn from_str_mysql(type_name: &str) -> Self {
        match type_name.to_lowercase().as_str() {
            "tinyint" | "smallint" | "mediumint" | "int" | "integer" => Self::Int,
            "bigint" => Self::BigInt,
            "decimal" | "numeric" => Self::Decimal,
            "float" | "double" | "real" => Self::Float,
            "json" => Self::Json,
            "text" | "varchar" | "char" | "tinytext" | "mediumtext" | "longtext" => Self::Text,
            // MySQL converts a TIMESTAMP to and from UTC; a DATETIME is stored as written.
            "timestamp" => Self::TimestampTz,
            "datetime" => Self::LocalTimestamp,
            "date" => Self::Date,
            "boolean" | "bool" | "tinyint(1)" => Self::Boolean,
            other => Self::Other(other.to_string()),
        }
    }

    /// Parse SQL type from string (SQLite)
    #[must_use]
    pub fn from_str_sqlite(type_name: &str) -> Self {
        match type_name.to_lowercase().as_str() {
            "integer" | "int" => Self::BigInt, // SQLite INTEGER is 64-bit
            "real" | "double" | "float" => Self::Float,
            "numeric" | "decimal" => Self::Decimal,
            "text" | "varchar" | "char" => Self::Text,
            "blob" => Self::Other("BLOB".to_string()),
            other => Self::Other(other.to_string()),
        }
    }

    /// Parse SQL type from string (SQL Server)
    #[must_use]
    pub fn from_str_sqlserver(type_name: &str) -> Self {
        match type_name.to_lowercase().as_str() {
            "tinyint" | "smallint" | "int" => Self::Int,
            "bigint" => Self::BigInt,
            "decimal" | "numeric" | "money" | "smallmoney" => Self::Decimal,
            "float" | "real" => Self::Float,
            "nvarchar" | "varchar" | "char" | "nchar" | "text" | "ntext" => Self::Text,
            "uniqueidentifier" => Self::Uuid,
            "datetimeoffset" => Self::TimestampTz,
            "datetime" | "datetime2" | "smalldatetime" => Self::LocalTimestamp,
            "date" => Self::Date,
            "bit" => Self::Boolean,
            other => Self::Other(other.to_string()),
        }
    }
}
