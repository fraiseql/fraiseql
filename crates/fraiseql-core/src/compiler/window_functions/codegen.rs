use super::{
    FactTableMetadata, FraiseQLError, OrderByClause, PartitionByColumn, Result, SelectColumn,
    WindowExecutionPlan, WindowFunction, WindowFunctionRequest, WindowFunctionSpec,
    WindowFunctionType, WindowOrderBy, WindowRequest, WindowSelectColumn,
};

/// The request locale a window query is planned in: the collation a text key sorts under
/// (#1512), and the localized dimensions read as their label through `chain` (#1524).
#[derive(Debug, Clone, Copy, Default)]
pub struct WindowLocale<'a> {
    /// The request locale's collation, when the schema names one.
    pub collation: Option<&'a str>,
    /// The dimension keys (`dimension_key`) that are localized fields of the fact table's type.
    pub localized: &'a [String],
    /// The request locale's fallback chain.
    pub chain:     &'a [String],
}

impl WindowLocale<'_> {
    /// The declared dimension `path` as text, read at its declared location: its value, or
    /// a localized one's label (#1524).
    fn dimension(&self, metadata: &FactTableMetadata, path: &str) -> Result<String> {
        let location = metadata.dimension_location(path)?;
        let key = crate::compiler::fact_table::dimension_key(path);
        if self.localized.contains(&key) {
            crate::backend::projection_generator::localized_key_expr(
                &metadata.dimensions.name,
                &location,
                self.chain,
                None,
            )
        } else {
            Ok(metadata.dimension_text_sql(&location))
        }
    }
}

/// What converting an `ORDER BY` key needs: the fact table and the request locale.
struct OrderKeys<'a> {
    metadata: &'a FactTableMetadata,
    locale:   WindowLocale<'a>,
}

impl OrderKeys<'_> {
    /// One `ORDER BY` key, resolved to SQL, with the collation when it is text.
    fn convert(
        &self,
        order: &WindowOrderBy,
        output_aliases: &std::collections::HashSet<String>,
        text_aliases: &std::collections::HashMap<String, String>,
    ) -> Result<OrderByClause> {
        let mut field =
            WindowPlanner::resolve_field_to_sql(&order.field, self.metadata, output_aliases)?;
        // Mirrors `resolve_field_to_sql`'s priority.
        let is_text = if self.metadata.measure(&order.field).is_some() {
            false
        } else if self.metadata.denormalized_filters.iter().any(|f| f.name == order.field) {
            is_text_filter(self.metadata, &order.field)
        } else if output_aliases.contains(&order.field) {
            match (self.locale.collation, text_aliases.get(&order.field)) {
                (Some(_), Some(expression)) => {
                    field.clone_from(expression);
                    true
                },
                _ => false,
            }
        } else {
            // A dimension path: `->>` extracts text, and a localized one reads its label.
            field = self.locale.dimension(self.metadata, &order.field)?;
            true
        };
        let mut clause = OrderByClause::new(field, order.direction);
        clause.nulls = order.nulls;
        if is_text {
            clause.collation = self.locale.collation.map(str::to_string);
        }
        Ok(clause)
    }
}

/// Whether the denormalized filter column `name` is text.
fn is_text_filter(metadata: &FactTableMetadata, name: &str) -> bool {
    metadata
        .denormalized_filters
        .iter()
        .any(|f| f.name == name && matches!(f.sql_type, crate::compiler::fact_table::SqlType::Text))
}

/// The output aliases visible to an **in-window** clause: none.
///
/// A window function's `OVER (…)` runs before any window column exists, so it
/// cannot order by — or read — a sibling's alias. Only the final ORDER BY sees
/// them. Naming the empty set makes that asymmetry explicit at each call site
/// rather than leaving it implicit in an argument that happens to be empty.
static NO_OUTPUT_ALIASES: std::sync::LazyLock<std::collections::HashSet<String>> =
    std::sync::LazyLock::new(std::collections::HashSet::new);

// =============================================================================
// WindowPlanner - Converts high-level WindowRequest to WindowExecutionPlan
// =============================================================================

/// High-level window planner that validates semantic names against metadata.
///
/// Converts `WindowRequest` (user-friendly semantic names) to `WindowExecutionPlan`
/// (SQL expressions ready for execution).
///
/// # Example
///
/// ```text
/// let request = WindowRequest { ... };
/// let metadata = FactTableMetadata { ... };
/// let plan = WindowPlanner::plan(request, &metadata)?;
/// // plan now has SQL expressions like "dimensions->>'category'" instead of "category"
/// ```
pub struct WindowPlanner;

impl WindowPlanner {
    /// Convert high-level `WindowRequest` to executable `WindowExecutionPlan`.
    ///
    /// # Arguments
    ///
    /// * `request` - High-level window request with semantic names
    /// * `metadata` - Fact table metadata for validation and expression generation
    ///
    /// # Errors
    ///
    /// Returns error if:
    /// - Referenced measures don't exist in metadata
    /// - Referenced filter columns don't exist
    /// - Window function field references are invalid
    pub fn plan(
        request: WindowRequest,
        metadata: &FactTableMetadata,
    ) -> Result<WindowExecutionPlan> {
        Self::plan_in_locale(request, metadata, WindowLocale::default())
    }

    /// [`plan`](Self::plan), with text keys of every `ORDER BY` (final and inside `OVER`)
    /// sorting under `collation`, the request locale's (#1512). A key is text when it is a
    /// dimension path, a text filter column, or the alias of a selected one; measures,
    /// window results and other filter columns sort by their own type.
    ///
    /// # Errors
    ///
    /// As [`plan`](Self::plan).
    pub fn plan_in_locale(
        request: WindowRequest,
        metadata: &FactTableMetadata,
        locale: WindowLocale<'_>,
    ) -> Result<WindowExecutionPlan> {
        // SECURITY (#795): the FROM target must be the fact table the root field already
        // resolved. The parser fills `table_name` from it and refuses a `table` key;
        // a request built by hand is still held to the same table, since a second channel
        // naming the relation could name any relation, or a subquery, past the RLS policy.
        if request.table_name != metadata.table_name {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "window request table ({}) does not match the fact table resolved from the \
                     query field ({}); the relation is determined by the schema, not the request",
                    request.table_name, metadata.table_name
                ),
                path:    None,
            });
        }

        // Convert select columns to SQL expressions
        let select = Self::convert_select_columns(&request.select, metadata, locale)?;

        // The select aliases that name a text column, with the expression behind each: a
        // collated key cannot be the alias (an output name may not appear in an expression).
        let text_aliases: std::collections::HashMap<String, String> = request
            .select
            .iter()
            .zip(&select)
            .filter(|(c, _)| match c {
                WindowSelectColumn::Dimension { .. } => true,
                WindowSelectColumn::Filter { name, .. } => is_text_filter(metadata, name),
                WindowSelectColumn::Measure { .. } => false,
            })
            .map(|(c, converted)| (c.alias().to_string(), converted.expression.clone()))
            .collect();
        let keys = OrderKeys { metadata, locale };

        // Convert window functions to SQL expressions
        let windows = Self::convert_window_functions(&request.windows, &keys)?;

        // Convert final ORDER BY to SQL expressions
        // The FINAL ORDER BY runs *after* the window functions, so every window
        // and select alias is a real output column at that point and must be
        // accepted (#1014). The in-window ORDER BY inside `OVER (…)` runs
        // *before* they exist, so it gets the declared names alone.
        let output_aliases: std::collections::HashSet<String> = request
            .windows
            .iter()
            .map(|w| w.alias.clone())
            .chain(request.select.iter().map(|c| c.alias().to_string()))
            .collect();
        let order_by = request
            .order_by
            .iter()
            .map(|o| keys.convert(o, &output_aliases, &text_aliases))
            .collect::<Result<Vec<_>>>()?;

        Ok(WindowExecutionPlan {
            // Use the resolved name, not the request's — belt and braces with the check above.
            table: metadata.table_name.clone(),
            select,
            windows,
            where_clause: request.where_clause,
            order_by,
            limit: request.limit,
            offset: request.offset,
            metadata: metadata.clone(),
        })
    }

    /// Convert semantic select columns to SQL expressions.
    fn convert_select_columns(
        columns: &[WindowSelectColumn],
        metadata: &FactTableMetadata,
        locale: WindowLocale<'_>,
    ) -> Result<Vec<SelectColumn>> {
        columns
            .iter()
            .map(|col| Self::convert_single_select_column(col, metadata, locale))
            .collect()
    }

    fn convert_single_select_column(
        column: &WindowSelectColumn,
        metadata: &FactTableMetadata,
        locale: WindowLocale<'_>,
    ) -> Result<SelectColumn> {
        // SECURITY (#794): every arm below emits `<expr> AS <alias>` verbatim, so the alias
        // is validated once here rather than in each arm — the bug was that one arm carried
        // a check its siblings did not.
        Self::validate_alias(column.alias())?;
        match column {
            WindowSelectColumn::Measure { name, alias } => Ok(SelectColumn {
                expression: Self::measure_sql(name, metadata)?,
                alias:      alias.clone(),
            }),
            WindowSelectColumn::Dimension { path, alias } => {
                // SECURITY (#794): `path` is interpolated as a single-quoted JSONB key, so an
                // embedded quote breaks out of the literal and appends arbitrary SQL.
                Self::validate_dimension_path(path)?;
                let expression = locale.dimension(metadata, path)?;
                Ok(SelectColumn {
                    expression,
                    alias: alias.clone(),
                })
            },
            WindowSelectColumn::Filter { name, alias } => {
                // Validate filter column exists
                if !metadata.denormalized_filters.iter().any(|f| f.name == *name) {
                    return Err(FraiseQLError::Validation {
                        message: format!(
                            "Filter column '{}' not found in fact table '{}'",
                            name, metadata.table_name
                        ),
                        path:    None,
                    });
                }
                // Filter columns are direct SQL columns
                Ok(SelectColumn {
                    expression: name.clone(),
                    alias:      alias.clone(),
                })
            },
        }
    }

    /// Convert semantic window functions to SQL expressions.
    fn convert_window_functions(
        windows: &[WindowFunctionRequest],
        keys: &OrderKeys<'_>,
    ) -> Result<Vec<WindowFunction>> {
        windows.iter().map(|w| Self::convert_single_window_function(w, keys)).collect()
    }

    fn convert_single_window_function(
        request: &WindowFunctionRequest,
        keys: &OrderKeys<'_>,
    ) -> Result<WindowFunction> {
        let metadata = keys.metadata;
        // SECURITY (#794): emitted by `write!(sql, " AS {}", window.alias)`.
        Self::validate_alias(&request.alias)?;

        // Convert function spec to function type
        let function = Self::convert_function_spec(&request.function, metadata)?;

        // Convert PARTITION BY columns to SQL expressions
        let partition_by = request
            .partition_by
            .iter()
            .map(|p| Self::convert_partition_by(p, metadata, keys.locale))
            .collect::<Result<Vec<_>>>()?;

        // Convert ORDER BY within window to SQL expressions
        let order_by = request
            .order_by
            .iter()
            .map(|o| keys.convert(o, &NO_OUTPUT_ALIASES, &std::collections::HashMap::new()))
            .collect::<Result<Vec<_>>>()?;

        Ok(WindowFunction {
            function,
            alias: request.alias.clone(),
            partition_by,
            order_by,
            frame: request.frame.clone(),
        })
    }

    /// Convert high-level function spec to low-level function type with SQL expressions.
    fn convert_function_spec(
        spec: &WindowFunctionSpec,
        metadata: &FactTableMetadata,
    ) -> Result<WindowFunctionType> {
        match spec {
            // Ranking functions - no field conversion needed
            WindowFunctionSpec::RowNumber => Ok(WindowFunctionType::RowNumber),
            WindowFunctionSpec::Rank => Ok(WindowFunctionType::Rank),
            WindowFunctionSpec::DenseRank => Ok(WindowFunctionType::DenseRank),
            WindowFunctionSpec::Ntile { n } => Ok(WindowFunctionType::Ntile { n: *n }),
            WindowFunctionSpec::PercentRank => Ok(WindowFunctionType::PercentRank),
            WindowFunctionSpec::CumeDist => Ok(WindowFunctionType::CumeDist),

            // Value functions - need field conversion
            WindowFunctionSpec::Lag {
                field,
                offset,
                default,
            } => {
                let sql_field = Self::resolve_field_to_sql(field, metadata, &NO_OUTPUT_ALIASES)?;
                Ok(WindowFunctionType::Lag {
                    field:   sql_field,
                    offset:  *offset,
                    default: default.clone(),
                })
            },
            WindowFunctionSpec::Lead {
                field,
                offset,
                default,
            } => {
                let sql_field = Self::resolve_field_to_sql(field, metadata, &NO_OUTPUT_ALIASES)?;
                Ok(WindowFunctionType::Lead {
                    field:   sql_field,
                    offset:  *offset,
                    default: default.clone(),
                })
            },
            WindowFunctionSpec::FirstValue { field } => {
                let sql_field = Self::resolve_field_to_sql(field, metadata, &NO_OUTPUT_ALIASES)?;
                Ok(WindowFunctionType::FirstValue { field: sql_field })
            },
            WindowFunctionSpec::LastValue { field } => {
                let sql_field = Self::resolve_field_to_sql(field, metadata, &NO_OUTPUT_ALIASES)?;
                Ok(WindowFunctionType::LastValue { field: sql_field })
            },
            WindowFunctionSpec::NthValue { field, n } => {
                let sql_field = Self::resolve_field_to_sql(field, metadata, &NO_OUTPUT_ALIASES)?;
                Ok(WindowFunctionType::NthValue {
                    field: sql_field,
                    n:     *n,
                })
            },

            // Aggregate as window functions - need measure conversion
            WindowFunctionSpec::RunningSum { measure } => Ok(WindowFunctionType::Sum {
                field: Self::measure_sql(measure, metadata)?,
            }),
            WindowFunctionSpec::RunningAvg { measure } => Ok(WindowFunctionType::Avg {
                field: Self::measure_sql(measure, metadata)?,
            }),
            WindowFunctionSpec::RunningCount => Ok(WindowFunctionType::Count { field: None }),
            WindowFunctionSpec::RunningCountField { field } => {
                let sql_field = Self::resolve_field_to_sql(field, metadata, &NO_OUTPUT_ALIASES)?;
                Ok(WindowFunctionType::Count {
                    field: Some(sql_field),
                })
            },
            WindowFunctionSpec::RunningMin { measure } => Ok(WindowFunctionType::Min {
                field: Self::measure_sql(measure, metadata)?,
            }),
            WindowFunctionSpec::RunningMax { measure } => Ok(WindowFunctionType::Max {
                field: Self::measure_sql(measure, metadata)?,
            }),
            WindowFunctionSpec::RunningStddev { measure } => Ok(WindowFunctionType::Stddev {
                field: Self::measure_sql(measure, metadata)?,
            }),
            WindowFunctionSpec::RunningVariance { measure } => Ok(WindowFunctionType::Variance {
                field: Self::measure_sql(measure, metadata)?,
            }),
        }
    }

    /// Convert PARTITION BY column to SQL expression.
    fn convert_partition_by(
        partition: &PartitionByColumn,
        metadata: &FactTableMetadata,
        locale: WindowLocale<'_>,
    ) -> Result<String> {
        match partition {
            PartitionByColumn::Dimension { path } => {
                // SECURITY (#794): the same unvalidated JSONB-key interpolation as the
                // select arm. Both sinks now go through one entry point.
                Self::validate_dimension_path(path)?;
                locale.dimension(metadata, path)
            },
            PartitionByColumn::Filter { name } => {
                if !metadata.denormalized_filters.iter().any(|f| f.name == *name) {
                    return Err(FraiseQLError::Validation {
                        message: format!(
                            "Filter column '{}' not found in fact table '{}'",
                            name, metadata.table_name
                        ),
                        path:    None,
                    });
                }
                Ok(name.clone())
            },
            PartitionByColumn::Measure { name } => Self::measure_sql(name, metadata),
        }
    }

    /// Resolve a semantic field name to its SQL expression.
    ///
    /// Priority:
    /// 1. Check if it's a measure (direct column)
    /// 2. Check if it's a filter column (direct column)
    /// 3. A declared dimension path, read at its declared location — only if the name is a valid
    ///    GraphQL identifier (`[_A-Za-z][_0-9A-Za-z]*`). A name no path declares is refused.
    fn resolve_field_to_sql(
        field: &str,
        metadata: &FactTableMetadata,
        output_aliases: &std::collections::HashSet<String>,
    ) -> Result<String> {
        // Check if it's a measure
        if let Some(measure) = metadata.measure(field) {
            return Ok(measure.sql());
        }

        // Check if it's a filter column
        if metadata.denormalized_filters.iter().any(|f| f.name == field) {
            return Ok(field.to_string());
        }

        // A window or select alias — a real output column by the time the FINAL
        // ORDER BY runs, and the whole ask of #1014. `output_aliases` is empty
        // for the in-window clause, so a window function cannot order by its own
        // sibling's alias inside `OVER (…)`, where the column does not yet exist.
        //
        // Emitted as the quoted alias (`"rank"`), not as `dimensions->>'rank'` —
        // which is NULL, which is what silently sorted nothing — and quoted as the
        // SELECT list quotes it, so a camelCase alias names the same column (#1516).
        if output_aliases.contains(field) {
            // Already vetted by `validate_alias` when the alias was accepted;
            // re-checked here so this branch cannot become a new injection seam
            // if the two ever drift.
            Self::validate_alias(field)?;
            return Ok(crate::backend::identifier::quote_postgres_identifier(field));
        }

        // The charset check stays the first layer (#794), ahead of the declaration.
        Self::validate_field_identifier(field)?;

        // A JSONB dimension: only a declared path, at its declared location.
        Ok(metadata.dimension_text_sql(&metadata.dimension_location(field)?))
    }

    /// Validate a result alias before it is emitted as `<expr> AS <alias>` (#794).
    ///
    /// Aliases reach `write!(sql, "{} AS {}", …)` in `runtime/window.rs` with no quoting,
    /// so an alias of `c, (SELECT … FROM pg_authid) AS leak` appends an entire extra
    /// SELECT column — and `WindowProjector::project` copies every returned column into
    /// the GraphQL response, so the attacker reads the result.
    ///
    /// Rejects rather than quotes: the alias is also the response key, so rejecting keeps
    /// legitimate keys byte-identical, matching `aggregate_parser::validate_dimension_key`.
    ///
    /// # Errors
    ///
    /// Returns [`FraiseQLError::Validation`] if `alias` is outside `[_A-Za-z][_0-9A-Za-z]*`.
    fn validate_alias(alias: &str) -> Result<()> {
        Self::validate_identifier_charset(alias, "window alias")
    }

    /// The charset layer of a requested dimension name (#794), ahead of its resolution: the
    /// name must be `[_A-Za-z][_0-9A-Za-z]*`. Whether a path declares it, and where it is read,
    /// is [`FactTableMetadata::dimension_location`]'s, which [`WindowLocale::dimension`] calls.
    ///
    /// # Errors
    ///
    /// Returns [`FraiseQLError::Validation`] if `path` is outside `[_A-Za-z][_0-9A-Za-z]*`.
    fn validate_dimension_path(path: &str) -> Result<()> {
        Self::validate_identifier_charset(path, "window dimension path")
    }

    /// The single charset check for every client-supplied identifier on the window path.
    ///
    /// `[_A-Za-z][_0-9A-Za-z]*`, rejected rather than escaped. Every caller that
    /// interpolates a request-supplied string into SQL — aliases, dimension paths, order-by
    /// fields — routes through here, so a new sink cannot quietly acquire a different
    /// (or absent) rule. #794 existed because `resolve_field_to_sql` had a check and its
    /// four sibling sinks did not.
    fn validate_identifier_charset(value: &str, context: &str) -> Result<()> {
        let mut chars = value.chars();
        let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
        let rest_ok = chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
        if first_ok && rest_ok {
            Ok(())
        } else {
            Err(FraiseQLError::Validation {
                message: format!(
                    "{context} '{value}' contains invalid characters; \
                     only [_A-Za-z][_0-9A-Za-z]* is allowed"
                ),
                path:    None,
            })
        }
    }

    /// Validate that `field` is a safe GraphQL identifier: `[_A-Za-z][_0-9A-Za-z]*`.
    ///
    /// Field names are embedded as single-quoted string keys in JSONB extraction
    /// expressions (`data->>'field'`). Any character outside this set must be rejected.
    fn validate_field_identifier(field: &str) -> Result<()> {
        let mut chars = field.chars();
        let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
        let rest_ok = chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
        if first_ok && rest_ok {
            Ok(())
        } else {
            Err(crate::error::FraiseQLError::Validation {
                message: format!(
                    "window field '{field}' contains invalid characters; \
                     only [_A-Za-z][_0-9A-Za-z]* is allowed"
                ),
                path:    None,
            })
        }
    }

    /// The SQL that reads the measure `measure`: its declared `column`, quoted, or its name.
    fn measure_sql(measure: &str, metadata: &FactTableMetadata) -> Result<String> {
        metadata
            .measure(measure)
            .map(crate::compiler::fact_table::MeasureColumn::sql)
            .ok_or_else(|| FraiseQLError::Validation {
                message: format!(
                    "Measure '{}' not found in fact table '{}'",
                    measure, metadata.table_name
                ),
                path:    None,
            })
    }
}
