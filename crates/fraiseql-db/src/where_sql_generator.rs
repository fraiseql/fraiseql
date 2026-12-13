//! WHERE clause to SQL string generator for fraiseql-wire.
//!
//! Converts FraiseQL's WHERE clause AST to SQL predicates that can be used
//! with fraiseql-wire's `where_sql()` method.

use fraiseql_error::{FraiseQLError, Result};
use serde_json::Value;

use crate::{
    WhereClause, WhereOperator,
    dialect::{PostgresDialect, SqlDialect},
    types::sql_hints::ScalarFieldType,
    where_clause::field_types::{FieldTypeMap, operand_type},
};

/// Maximum allowed byte length for a string value embedded in a raw SQL query.
///
/// Applies to SQL fragments assembled via string escaping (e.g. LIKE patterns,
/// JSON path keys). Regular parameterized query paths are unaffected.
/// 64 KiB is generous for any realistic filter value while blocking DoS inputs.
const MAX_SQL_VALUE_BYTES: usize = 65_536;

/// Generates SQL WHERE clause strings from AST.
///
/// # Note on continued existence
///
/// This generator embeds values as escaped string literals rather than using
/// bind parameters.  It is intentionally retained for the **FraiseQL Wire
/// Adapter** (`fraiseql_wire_adapter`), which constructs raw SQL strings for
/// the wire protocol — a context where parameterized queries are not available.
///
/// **Do not use this in new production code.**  All other query paths must use
/// [`GenericWhereGenerator`](crate::GenericWhereGenerator) which produces
/// parameterized SQL (`$1`, `?`, etc.) and is safe by design.
#[doc(hidden)]
pub struct WhereSqlGenerator;

impl WhereSqlGenerator {
    /// Convert WHERE clause AST to SQL string.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// // fraiseql-db can be used directly or via `fraiseql_core::db` (re-export).
    /// use fraiseql_db::{WhereClause, WhereOperator, where_sql_generator::WhereSqlGenerator};
    /// use serde_json::json;
    ///
    /// let clause = WhereClause::Field {
    ///     path: vec!["status".to_string()],
    ///     operator: WhereOperator::Eq,
    ///     value: json!("active"),
    /// };
    ///
    /// let sql = WhereSqlGenerator::to_sql(&clause).unwrap();
    /// assert_eq!(sql, "data->>'status' = 'active'");
    /// ```
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::Validation` if the clause contains an unsupported
    /// operator or an invalid value for the given operator.
    pub fn to_sql(clause: &WhereClause) -> Result<String> {
        Self::to_sql_typed(clause, None, &[])
    }

    fn to_sql_typed(
        clause: &WhereClause,
        types: Option<&FieldTypeMap>,
        guards: &[(&[String], &WhereClause)],
    ) -> Result<String> {
        match clause {
            WhereClause::Typed {
                types: subtree_types,
                inner,
            } => Self::to_sql_typed(inner, Some(subtree_types), guards),
            // The wire path refuses the ID-based ltree operators on the leaf itself.
            WhereClause::InHierarchy { inner, .. } => Self::to_sql_typed(inner, types, guards),
            // A localized label is read through the request locale, which the wire backend
            // does not carry (#1513).
            WhereClause::Localized { .. } => Err(FraiseQLError::Validation {
                message: "a filter on a localized field is not supported on the wire backend"
                    .to_string(),
                path:    None,
            }),
            // The wire backend embeds literals and folds nothing: an accent-insensitive
            // comparison is refused rather than run as a plain one.
            WhereClause::Unaccented { .. } => Err(FraiseQLError::Validation {
                message: "an accent-insensitive filter is not supported on the wire backend"
                    .to_string(),
                path:    None,
            }),
            // Ruling AH: a path through `under` reads its value only where `guard` holds.
            WhereClause::Guarded {
                under,
                guard,
                inner,
            } => {
                let mut scoped = guards.to_vec();
                scoped.push((under.as_slice(), guard.as_ref()));
                Self::to_sql_typed(inner, types, &scoped)
            },
            WhereClause::Field {
                path,
                operator,
                value,
            } => Self::generate_field_predicate(path, operator, value, types, guards),
            // Ruling AL: uncorrelated, so the predicate's unqualified `data` is the view's row
            // and the key's is this one.
            WhereClause::KeyIn {
                path,
                key_type,
                view,
                target_key,
                predicate,
            } => {
                let key = PostgresDialect
                    .cast_expr_as(&Self::build_json_path(path)?, *key_type)
                    .into_owned();
                let target = PostgresDialect
                    .cast_expr_as(&Self::build_json_path(target_key)?, *key_type)
                    .into_owned();
                let predicate = Self::to_sql_typed(predicate, None, &[])?;
                Ok(format!(
                    "({key} IN (SELECT {target} FROM {} WHERE {predicate}))",
                    crate::quote_postgres_identifier(view)
                ))
            },
            WhereClause::And(clauses) => {
                if clauses.is_empty() {
                    return Ok("TRUE".to_string());
                }
                let parts: Result<Vec<_>> =
                    clauses.iter().map(|c| Self::to_sql_typed(c, types, guards)).collect();
                Ok(format!("({})", parts?.join(" AND ")))
            },
            WhereClause::Or(clauses) => {
                if clauses.is_empty() {
                    return Ok("FALSE".to_string());
                }
                let parts: Result<Vec<_>> =
                    clauses.iter().map(|c| Self::to_sql_typed(c, types, guards)).collect();
                Ok(format!("({})", parts?.join(" OR ")))
            },
            WhereClause::Not(clause) => {
                let inner = Self::to_sql_typed(clause, types, guards)?;
                Ok(format!("NOT ({inner})"))
            },
            WhereClause::NativeField {
                column,
                operator,
                value,
                ..
            } => {
                // Wire adapter: use native column name directly with escaped literal value.
                // Cast suffix is omitted — wire protocol assembles raw SQL without bind params.
                let escaped_col = Self::escape_sql_string(column)?;
                let col_expr = format!("\"{escaped_col}\"");
                // A native column already has its own SQL type, so the JSONB
                // text cast must not be applied to it.
                Self::compare_sql(&col_expr, operator, value, ScalarFieldType::Text)
            },
        }
    }

    fn generate_field_predicate(
        path: &[String],
        operator: &WhereOperator,
        value: &Value,
        types: Option<&FieldTypeMap>,
        guards: &[(&[String], &WhereClause)],
    ) -> Result<String> {
        if types.is_some_and(|t| t.period(path).is_some()) {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "`{}` is a period flag, computed when a row is read; the wire backend's \
                     `where` does not compute it",
                    path.join(".")
                ),
                path:    None,
            });
        }
        let json_path = Self::build_json_path(path)?;
        // Ruling AH: read through every guard whose relation the path runs through.
        let mut conditions = Vec::new();
        for (under, guard) in guards {
            if path.len() > under.len() && path.starts_with(under) {
                conditions.push(Self::to_sql_typed(guard, None, &[])?);
            }
        }
        let json_path = if conditions.is_empty() {
            json_path
        } else {
            format!("(CASE WHEN {} THEN {json_path} END)", conditions.join(" AND "))
        };
        if let WhereOperator::IsNull | WhereOperator::IsNotNull = operator {
            let negated = matches!(operator, WhereOperator::IsNotNull);
            let asserted = match value {
                Value::Bool(b) => *b,
                Value::Null => true,
                other => {
                    return Err(FraiseQLError::Validation {
                        message: format!("{operator:?} requires a boolean operand, got {other}"),
                        path:    None,
                    });
                },
            };
            return Ok(if asserted != negated {
                format!("{json_path} IS NULL")
            } else {
                format!("{json_path} IS NOT NULL")
            });
        }
        let ty = operand_type(types, path, value);
        Self::compare_sql(&json_path, operator, value, ty)
    }

    /// Render `lhs <op> <value>` with `lhs` cast to `ty`.
    ///
    /// The JSONB extraction on the left is always `text`, so a bare numeric or
    /// boolean literal on the right is a PostgreSQL type error, and `IN` needs
    /// its array operand parenthesised — `= ANY ARRAY[…]` does not parse (#835).
    fn compare_sql(
        lhs: &str,
        operator: &WhereOperator,
        value: &Value,
        ty: ScalarFieldType,
    ) -> Result<String> {
        // An empty containment list is a satisfiable question with a constant
        // answer, not an error — and `ARRAY[]` has no inferable element type.
        if let (WhereOperator::In | WhereOperator::Nin, Some([])) =
            (operator, value.as_array().map(Vec::as_slice))
        {
            return Ok(if matches!(operator, WhereOperator::In) {
                "FALSE".to_string()
            } else {
                "TRUE".to_string()
            });
        }
        let sql_op = Self::operator_to_sql(operator)?;
        let sql_value = Self::value_to_sql(value, operator)?;
        let lhs = PostgresDialect.cast_expr_as(lhs, ty);
        Ok(format!("{lhs} {sql_op} {sql_value}"))
    }

    fn build_json_path(path: &[String]) -> Result<String> {
        if path.is_empty() {
            return Ok("data".to_string());
        }

        if path.len() == 1 {
            // Simple path: data->>'field'
            // SECURITY: Escape field name to prevent SQL injection
            let escaped = Self::escape_sql_string(&path[0])?;
            Ok(format!("data->>'{}'", escaped))
        } else {
            // Nested path: data#>'{a,b,c}'->>'d'
            // SECURITY: Escape all field names to prevent SQL injection
            let nested = &path[..path.len() - 1];
            let last = &path[path.len() - 1];

            // Escape all nested components
            let escaped_nested: Vec<String> =
                nested.iter().map(|n| Self::escape_sql_string(n)).collect::<Result<Vec<_>>>()?;
            let nested_path = escaped_nested.join(",");
            let escaped_last = Self::escape_sql_string(last)?;
            Ok(format!("data#>'{{{}}}'->>'{}'", nested_path, escaped_last))
        }
    }

    fn operator_to_sql(operator: &WhereOperator) -> Result<&'static str> {
        Ok(match operator {
            // Comparison
            WhereOperator::Eq => "=",
            WhereOperator::Neq => "!=",
            WhereOperator::Gt => ">",
            WhereOperator::Gte => ">=",
            WhereOperator::Lt => "<",
            WhereOperator::Lte => "<=",

            // Containment. PostgreSQL's grammar is
            // `expression operator ANY (array)` — the parentheses around the
            // operand are required, and are emitted by `value_to_sql`.
            WhereOperator::In => "= ANY",
            WhereOperator::Nin => "<> ALL",

            // String operations
            WhereOperator::Contains => "LIKE",
            WhereOperator::Icontains => "ILIKE",
            WhereOperator::Startswith => "LIKE",
            WhereOperator::Istartswith => "ILIKE",
            WhereOperator::Endswith => "LIKE",
            WhereOperator::Iendswith => "ILIKE",
            WhereOperator::Like => "LIKE",
            WhereOperator::Ilike => "ILIKE",
            WhereOperator::Nlike => "NOT LIKE",
            WhereOperator::Nilike => "NOT ILIKE",
            WhereOperator::Regex => "~",
            WhereOperator::Iregex => "~*",
            WhereOperator::Nregex => "!~",
            WhereOperator::Niregex => "!~*",

            // Array operations
            WhereOperator::ArrayContains => "@>",
            WhereOperator::ArrayContainedBy => "<@",
            WhereOperator::ArrayOverlaps => "&&",

            // These operators require special handling
            WhereOperator::IsNull | WhereOperator::IsNotNull => {
                return Err(FraiseQLError::Internal {
                    message: format!("{operator:?} should be handled separately"),
                    source:  None,
                });
            },
            WhereOperator::LenEq
            | WhereOperator::LenGt
            | WhereOperator::LenLt
            | WhereOperator::LenGte
            | WhereOperator::LenLte
            | WhereOperator::LenNeq => {
                return Err(FraiseQLError::Internal {
                    message: format!(
                        "Array length operators not yet supported in fraiseql-wire: {operator:?}"
                    ),
                    source:  None,
                });
            },

            // Only inside their `Unaccented` node, which this backend refuses.
            WhereOperator::Aicontains
            | WhereOperator::Aistartswith
            | WhereOperator::Aiendswith
            | WhereOperator::Aieq
            | WhereOperator::Ailike
            | WhereOperator::Nailike
            | WhereOperator::Airegex
            | WhereOperator::Nairegex => {
                return Err(FraiseQLError::Validation {
                    message: format!(
                        "accent-insensitive operators are not supported on the wire backend: \
                         {operator:?}"
                    ),
                    path:    None,
                });
            },

            // Vector operations not supported
            WhereOperator::L2Distance
            | WhereOperator::CosineDistance
            | WhereOperator::L1Distance
            | WhereOperator::HammingDistance
            | WhereOperator::InnerProduct
            | WhereOperator::JaccardDistance => {
                return Err(FraiseQLError::Internal {
                    message: format!(
                        "Vector operations not supported in fraiseql-wire: {operator:?}"
                    ),
                    source:  None,
                });
            },

            // Full-text search operators not supported yet
            WhereOperator::Matches
            | WhereOperator::PlainQuery
            | WhereOperator::PhraseQuery
            | WhereOperator::WebsearchQuery => {
                return Err(FraiseQLError::Internal {
                    message: format!(
                        "Full-text search operators not yet supported in fraiseql-wire: {operator:?}"
                    ),
                    source:  None,
                });
            },

            // Network operators not supported yet
            WhereOperator::IsIPv4
            | WhereOperator::IsIPv6
            | WhereOperator::IsPrivate
            | WhereOperator::IsLoopback
            | WhereOperator::IsMulticast
            | WhereOperator::IsLinkLocal
            | WhereOperator::IsDocumentation
            | WhereOperator::IsCarrierGrade
            | WhereOperator::InSubnet
            | WhereOperator::ContainsSubnet
            | WhereOperator::ContainsIP
            | WhereOperator::Overlaps
            | WhereOperator::StrictlyContains
            | WhereOperator::AncestorOf
            | WhereOperator::DescendantOf
            | WhereOperator::MatchesLquery
            | WhereOperator::MatchesLtxtquery
            | WhereOperator::MatchesAnyLquery
            | WhereOperator::DepthEq
            | WhereOperator::DepthNeq
            | WhereOperator::DepthGt
            | WhereOperator::DepthGte
            | WhereOperator::DepthLt
            | WhereOperator::DepthLte
            | WhereOperator::Lca
            | WhereOperator::DescendantOfId
            | WhereOperator::AncestorOfId => {
                return Err(FraiseQLError::Internal {
                    message: format!(
                        "Advanced operators not yet supported in fraiseql-wire: {operator:?}"
                    ),
                    source:  None,
                });
            },
        })
    }

    fn value_to_sql(value: &Value, operator: &WhereOperator) -> Result<String> {
        match (value, operator) {
            (Value::Null, _) => Ok("NULL".to_string()),
            (Value::Bool(b), _) => Ok(b.to_string()),
            (Value::Number(n), _) => Ok(n.to_string()),

            // String operators with wildcards
            (Value::String(s), WhereOperator::Contains | WhereOperator::Icontains) => {
                Ok(format!("'%{}%'", Self::escape_sql_string(s)?))
            },
            (Value::String(s), WhereOperator::Startswith | WhereOperator::Istartswith) => {
                Ok(format!("'{}%'", Self::escape_sql_string(s)?))
            },
            (Value::String(s), WhereOperator::Endswith | WhereOperator::Iendswith) => {
                Ok(format!("'%{}'", Self::escape_sql_string(s)?))
            },

            // Regular strings
            (Value::String(s), _) => Ok(format!("'{}'", Self::escape_sql_string(s)?)),

            // Arrays (for IN / NIN). `ANY`/`ALL` require the array operand to be
            // parenthesised, and an empty `ARRAY[]` has no inferable element
            // type — both are PostgreSQL syntax/type errors (#835).
            (Value::Array(arr), WhereOperator::In | WhereOperator::Nin) => {
                let values: Result<Vec<_>> =
                    arr.iter().map(|v| Self::value_to_sql(v, &WhereOperator::Eq)).collect();
                Ok(format!("(ARRAY[{}])", values?.join(", ")))
            },

            // Array operations
            (
                Value::Array(_),
                WhereOperator::ArrayContains
                | WhereOperator::ArrayContainedBy
                | WhereOperator::ArrayOverlaps,
            ) => {
                // SECURITY: Serialize to JSON string and escape single quotes to prevent
                // SQL injection. The serde_json serializer handles internal escaping, and
                // we escape single quotes for the SQL string literal context.
                let json_str =
                    serde_json::to_string(value).map_err(|e| FraiseQLError::Internal {
                        message: format!("Failed to serialize JSON for array operator: {e}"),
                        source:  None,
                    })?;
                if json_str.len() > MAX_SQL_VALUE_BYTES {
                    return Err(FraiseQLError::Validation {
                        message: format!(
                            "JSONB value exceeds maximum allowed size for SQL embedding \
                             ({} bytes, limit is {} bytes)",
                            json_str.len(),
                            MAX_SQL_VALUE_BYTES
                        ),
                        path:    None,
                    });
                }
                let escaped = json_str.replace('\'', "''");
                Ok(format!("'{}'::jsonb", escaped))
            },

            _ => Err(FraiseQLError::Internal {
                message: format!(
                    "Unsupported value type for operator: {value:?} with {operator:?}"
                ),
                source:  None,
            }),
        }
    }

    fn escape_sql_string(s: &str) -> Result<String> {
        if s.len() > MAX_SQL_VALUE_BYTES {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "String value exceeds maximum allowed size for SQL embedding \
                     ({} bytes, limit is {} bytes)",
                    s.len(),
                    MAX_SQL_VALUE_BYTES
                ),
                path:    None,
            });
        }
        Ok(s.replace('\'', "''"))
    }
}

#[cfg(test)]
mod tests;
