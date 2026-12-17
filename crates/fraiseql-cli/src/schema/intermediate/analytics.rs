//! Fact table/aggregate structs: `IntermediateFactTable`, `IntermediateMeasure`,
//! `IntermediateDimensions`, `IntermediateDimensionPath`, `IntermediateFilter`,
//! `IntermediateAggregateQuery`.

use std::collections::HashMap;

use fraiseql_core::compiler::fact_table::FactRowScope;
use serde::{Deserialize, Serialize};

// =============================================================================
// Analytics Definitions
// =============================================================================

/// Fact table definition in intermediate format (Analytics)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IntermediateFactTable {
    /// Name of the fact table
    pub table_name:               String,
    /// The type the fact table is read as: its measures, filters and dimension paths are
    /// fields of that type, gated as a read of it (accepts `type` too).
    #[serde(default, alias = "type", skip_serializing_if = "Option::is_none")]
    pub type_name:                Option<String>,
    /// `"relation"` when the relation filters its own rows by tenant, on values the server
    /// sets per request (#1799). Absent: the server scopes them, or refuses the read.
    #[serde(default, skip_serializing_if = "FactRowScope::is_server")]
    pub row_scope:                FactRowScope,
    /// The row filters the server applies to the table's aggregate and window roots (#1800),
    /// one per denormalized filter column: `{"tenant_id": "jwt:org_id"}` or the nested form
    /// every SDK emits. Absent: the linked type's own `inject_params` scope them, when it
    /// declares any.
    #[schemars(schema_with = "crate::schema::intermediate::json_schema::inject_params")]
    #[serde(
        default,
        with = "super::operations::inject_params_serde",
        skip_serializing_if = "indexmap::IndexMap::is_empty"
    )]
    pub inject_params:            indexmap::IndexMap<String, String>,
    /// Measure columns (numeric aggregates)
    pub measures:                 Vec<IntermediateMeasure>,
    /// Dimension metadata
    pub dimensions:               IntermediateDimensions,
    /// Denormalized filter columns
    pub denormalized_filters:     Vec<IntermediateFilter>,
    /// Removed: a measure stored under another column name declares it as
    /// `measures[].column`. Read only so the compiler can refuse it by name, rather than
    /// drop the measures it declared.
    #[serde(default, skip_serializing)]
    pub native_measures:          Option<serde_json::Value>,
    /// Maps deep JSONB dimension paths to flat SQL column names for GROUP BY
    #[serde(default)]
    pub native_dimension_mapping: HashMap<String, String>,
    /// The period each row stands for, when the table is rolled up:
    /// `{"column": "day", "bucket": "month"}`. An unknown bucket or key is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grain:                    Option<fraiseql_core::compiler::fact_table::FactGrain>,
}

/// Measure column definition
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IntermediateMeasure {
    /// Measure column name
    pub name:       String,
    /// SQL data type of the measure
    pub sql_type:   String,
    /// Whether the column can be NULL
    pub nullable:   bool,
    /// How the measure aggregates over time (#1459). Omitted: additive.
    #[serde(
        default,
        skip_serializing_if = "fraiseql_core::compiler::fact_table::Additivity::is_additive"
    )]
    pub additivity: fraiseql_core::compiler::fact_table::Additivity,
    /// The SQL column the measure is read from, when it is not `name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column:     Option<String>,
}

/// Dimensions metadata
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IntermediateDimensions {
    /// Dimension name
    pub name:  String,
    /// Paths to dimension fields within JSONB
    pub paths: Vec<IntermediateDimensionPath>,
}

/// Dimension path within JSONB
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IntermediateDimensionPath {
    /// Path name identifier
    pub name:      String,
    /// JSON path (accepts both "`json_path`" and "path" for cross-language compat)
    #[serde(alias = "path")]
    pub json_path: String,
    /// Data type (accepts both "`data_type`" and "type" for cross-language compat)
    #[serde(alias = "type")]
    pub data_type: String,
}

/// Denormalized filter column
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IntermediateFilter {
    /// Filter column name
    pub name:      String,
    /// SQL data type of the filter
    pub sql_type:  String,
    /// Whether this column should be indexed
    pub indexed:   bool,
    /// For an `LTREE` path column: the `[hierarchies.<name>]` its paths belong to, so
    /// `descendant_of_id` / `ancestor_of_id` can resolve a node id (#1498).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hierarchy: Option<String>,
}

/// Aggregate query definition (Analytics)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IntermediateAggregateQuery {
    /// Aggregate query name
    pub name:            String,
    /// Fact table to aggregate from
    pub fact_table:      String,
    /// Automatically generate GROUP BY clauses
    pub auto_group_by:   bool,
    /// Automatically generate aggregate functions
    pub auto_aggregates: bool,
    /// Optional description
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description:     Option<String>,
}
