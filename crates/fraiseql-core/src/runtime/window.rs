//! Window Function SQL Generation
//!
//! Generates database-specific SQL for window functions.
//!
//! # Supported Databases
//!
//! - **PostgreSQL**: Full support (all functions + GROUPS frames + frame exclusion)
//! - **MySQL 8.0+**: Full support (no GROUPS, no frame exclusion)
//! - **SQLite 3.25+**: Basic support (no GROUPS, no `PERCENT_RANK/CUME_DIST`)
//! - **SQL Server**: Full support (STDEV/VAR naming difference)

use std::fmt::Write as _;

use crate::{
    backend::{identifier::quote_postgres_identifier, types::DatabaseType},
    compiler::window_functions::{
        FrameBoundary, FrameExclusion, FrameType, WindowExecutionPlan, WindowFrame, WindowFunction,
        WindowFunctionType,
    },
    error::{FraiseQLError, Result},
};

/// Generated SQL for window function query
#[derive(Debug, Clone)]
pub struct WindowSql {
    /// Parameterized SQL template. WHERE-clause **values** and `lag`/`lead` defaults are
    /// bound as `$n` placeholders and never interpolated.
    ///
    /// **Identifiers here are user-controlled.** Aliases and dimension paths come from the
    /// request, so they are constrained rather than trusted: every one is rejected unless
    /// it matches `[_A-Za-z][_0-9A-Za-z]*` (`WindowPlanner::validate_identifier_charset`),
    /// and a dimension name is resolved through the fact table's declared paths
    /// ([`crate::compiler::fact_table::FactTableMetadata::dimension_location`]): a name no
    /// path declares is refused, and a declared one is read at its declared location. The
    /// FROM target is the resolved fact table, not the request's `table` key.
    ///
    /// This comment previously claimed the identifiers were "schema-derived",
    /// "allowlist-validated" and "not user-controlled at runtime". All three were false on
    /// this path: the allowlist was only ever consulted by a second planner that nothing
    /// outside tests called (deleted in #881), and four sinks interpolated request strings
    /// verbatim (#794). Keep this description honest — it is load-bearing for anyone
    /// auditing the emitters below.
    pub raw_sql: String,

    /// Bind parameters in placeholder order, passed to
    /// `execute_parameterized_aggregate`.
    pub parameters: Vec<serde_json::Value>,
}

/// Window function SQL generator
pub struct WindowSqlGenerator {
    database_type: DatabaseType,
}

impl WindowSqlGenerator {
    /// Create new generator for database type
    #[must_use]
    pub const fn new(database_type: DatabaseType) -> Self {
        Self { database_type }
    }

    /// Generate SQL from window execution plan
    ///
    /// # Errors
    ///
    /// Returns error if:
    /// - Unsupported function for database
    /// - Invalid frame specification
    /// - WHERE clause generation fails
    pub fn generate(&self, plan: &WindowExecutionPlan) -> Result<WindowSql> {
        match self.database_type {
            DatabaseType::PostgreSQL => self.generate_postgres(plan),
        }
    }

    /// Generate PostgreSQL window function SQL
    fn generate_postgres(&self, plan: &WindowExecutionPlan) -> Result<WindowSql> {
        let mut sql = String::from("SELECT ");
        let mut parameters = Vec::new();

        // Add regular SELECT columns
        for (i, col) in plan.select.iter().enumerate() {
            if i > 0 {
                sql.push_str(", ");
            }
            // Quoted, so the response key keeps the requested case (#1516).
            let _ = write!(sql, "{} AS {}", col.expression, quote_postgres_identifier(&col.alias));
        }

        // Add window functions
        for window in &plan.windows {
            if !plan.select.is_empty() || sql.len() > "SELECT ".len() {
                sql.push_str(", ");
            }
            sql.push_str(&self.generate_window_function(window, &mut parameters)?);
        }

        // FROM clause
        let _ = write!(sql, " FROM {}", plan.table);

        // WHERE clause (if any), parameterized. It is lowered by the aggregate root's
        // generator: both roots publish one `where` input, so one generator runs every
        // operator it offers, on a column, a JSONB dimension or a node id alike.
        if let Some(clause) = &plan.where_clause {
            let where_sql = crate::runtime::AggregationSqlGenerator::new(self.database_type)
                .build_where_clause_parameterized(clause, &plan.metadata, &mut parameters)?;
            if !where_sql.is_empty() {
                sql.push(' ');
                sql.push_str(&where_sql);
            }
        }

        // ORDER BY clause
        if !plan.order_by.is_empty() {
            sql.push_str(" ORDER BY ");
            for (i, order) in plan.order_by.iter().enumerate() {
                if i > 0 {
                    sql.push_str(", ");
                }
                // Fields in the outer ORDER BY may be JSONB path expressions
                // (e.g. `data->>'category'`) or window aliases (`"rank"`, quoted by the
                // planner); they are validated at planner parse time and rendered there.
                // A text key carries the request locale's collation (#1512).
                let key =
                    crate::backend::order_by::collated(&order.field, order.collation.as_deref())?;
                let _ = write!(sql, "{key} {}", order.direction_sql());
            }
        }

        // LIMIT / OFFSET
        if let Some(limit) = plan.limit {
            let _ = write!(sql, " LIMIT {limit}");
        }
        if let Some(offset) = plan.offset {
            let _ = write!(sql, " OFFSET {offset}");
        }

        Ok(WindowSql {
            raw_sql: sql,
            parameters,
        })
    }

    /// Generate window function expression
    fn generate_window_function(
        &self,
        window: &WindowFunction,
        parameters: &mut Vec<serde_json::Value>,
    ) -> Result<String> {
        let func_sql = Self::generate_function_call(&window.function, parameters);
        let mut sql = format!("{func_sql} OVER (");

        // PARTITION BY — values are pre-validated SQL expressions (may be JSONB paths
        // like `data->>'col'`); rejection of unsafe chars happens at planner parse time.
        if !window.partition_by.is_empty() {
            sql.push_str("PARTITION BY ");
            sql.push_str(&window.partition_by.join(", "));
        }

        // ORDER BY — same: values validated at parse time, may be JSONB expressions.
        if !window.order_by.is_empty() {
            if !window.partition_by.is_empty() {
                sql.push(' ');
            }
            sql.push_str("ORDER BY ");
            for (i, order) in window.order_by.iter().enumerate() {
                if i > 0 {
                    sql.push_str(", ");
                }
                let key =
                    crate::backend::order_by::collated(&order.field, order.collation.as_deref())?;
                let _ = write!(sql, "{key} {}", order.direction_sql());
            }
        }

        // Frame clause
        if let Some(frame) = &window.frame {
            if !window.partition_by.is_empty() || !window.order_by.is_empty() {
                sql.push(' ');
            }
            sql.push_str(&self.generate_frame_clause(frame)?);
        }

        sql.push(')');
        let _ = write!(sql, " AS {}", quote_postgres_identifier(&window.alias));

        Ok(sql)
    }

    /// Generate function call SQL.
    ///
    /// A `lag`/`lead` default comes from the request, so it is bound as a parameter, never
    /// written into the SQL: a text default is then returned as that text.
    fn generate_function_call(
        function: &WindowFunctionType,
        parameters: &mut Vec<serde_json::Value>,
    ) -> String {
        match function {
            WindowFunctionType::RowNumber => "ROW_NUMBER()".to_string(),
            WindowFunctionType::Rank => "RANK()".to_string(),
            WindowFunctionType::DenseRank => "DENSE_RANK()".to_string(),
            WindowFunctionType::Ntile { n } => format!("NTILE({n})"),
            WindowFunctionType::PercentRank => "PERCENT_RANK()".to_string(),
            WindowFunctionType::CumeDist => "CUME_DIST()".to_string(),

            WindowFunctionType::Lag {
                field,
                offset,
                default,
            } => {
                if let Some(default_val) = default {
                    let default_sql = bind_value(default_val, parameters);
                    format!("LAG({field}, {offset}, {default_sql})")
                } else {
                    format!("LAG({field}, {offset})")
                }
            },
            WindowFunctionType::Lead {
                field,
                offset,
                default,
            } => {
                if let Some(default_val) = default {
                    let default_sql = bind_value(default_val, parameters);
                    format!("LEAD({field}, {offset}, {default_sql})")
                } else {
                    format!("LEAD({field}, {offset})")
                }
            },
            WindowFunctionType::FirstValue { field } => format!("FIRST_VALUE({field})"),
            WindowFunctionType::LastValue { field } => format!("LAST_VALUE({field})"),
            WindowFunctionType::NthValue { field, n } => format!("NTH_VALUE({field}, {n})"),

            WindowFunctionType::Sum { field } => format!("SUM({field})"),
            WindowFunctionType::Avg { field } => format!("AVG({field})"),
            WindowFunctionType::Count { field: Some(field) } => format!("COUNT({field})"),
            WindowFunctionType::Count { field: None } => "COUNT(*)".to_string(),
            WindowFunctionType::Min { field } => format!("MIN({field})"),
            WindowFunctionType::Max { field } => format!("MAX({field})"),
            WindowFunctionType::Stddev { field } => format!("STDDEV({field})"),
            WindowFunctionType::Variance { field } => format!("VARIANCE({field})"),
        }
    }

    /// Generate window frame clause
    fn generate_frame_clause(&self, frame: &WindowFrame) -> Result<String> {
        let frame_type = match frame.frame_type {
            FrameType::Rows => "ROWS",
            FrameType::Range => "RANGE",
            FrameType::Groups => {
                if !matches!(self.database_type, DatabaseType::PostgreSQL) {
                    return Err(FraiseQLError::validation(
                        "GROUPS frame type only supported on PostgreSQL",
                    ));
                }
                "GROUPS"
            },
        };

        let start = self.format_frame_boundary(&frame.start);
        let end = self.format_frame_boundary(&frame.end);

        let mut sql = format!("{frame_type} BETWEEN {start} AND {end}");

        // Frame exclusion (PostgreSQL only)
        if let Some(exclusion) = &frame.exclusion {
            if matches!(self.database_type, DatabaseType::PostgreSQL) {
                let excl = match exclusion {
                    FrameExclusion::CurrentRow => "EXCLUDE CURRENT ROW",
                    FrameExclusion::Group => "EXCLUDE GROUP",
                    FrameExclusion::Ties => "EXCLUDE TIES",
                    FrameExclusion::NoOthers => "EXCLUDE NO OTHERS",
                };
                let _ = write!(sql, " {excl}");
            }
        }

        Ok(sql)
    }

    /// Format frame boundary
    #[must_use]
    pub fn format_frame_boundary(&self, boundary: &FrameBoundary) -> String {
        match boundary {
            FrameBoundary::UnboundedPreceding => "UNBOUNDED PRECEDING".to_string(),
            FrameBoundary::NPreceding { n } => format!("{n} PRECEDING"),
            FrameBoundary::CurrentRow => "CURRENT ROW".to_string(),
            FrameBoundary::NFollowing { n } => format!("{n} FOLLOWING"),
            FrameBoundary::UnboundedFollowing => "UNBOUNDED FOLLOWING".to_string(),
        }
    }
}

/// `value` as SQL: `NULL` for a JSON null, else a placeholder for `value` appended to
/// `parameters`. Placeholders are numbered by their place in `parameters`, so a window's
/// bind parameters and the WHERE clause's share one sequence whatever their order in the
/// SQL text.
fn bind_value(value: &serde_json::Value, parameters: &mut Vec<serde_json::Value>) -> String {
    if value.is_null() {
        return "NULL".to_string();
    }
    parameters.push(value.clone());
    format!("${}", parameters.len())
}
