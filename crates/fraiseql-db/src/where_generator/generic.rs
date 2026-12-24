//! Generic WHERE clause generator parameterised over a SQL dialect.

use fraiseql_error::{FraiseQLError, Result};

use super::counter::ParamCounter;
use crate::{
    dialect::SqlDialect,
    types::{sql_hints::ScalarFieldType, temporal::Temporal},
    where_clause::{FieldTypeMap, WhereClause, WhereOperator, field_types::operand_type},
};

/// The two renderings of `value` as a UUID — as the client wrote it, and the
/// canonical lower-case form — or `None` when they would be identical or the
/// value is not a hyphenated UUID.
///
/// Returning `None` for an already-canonical literal is what keeps the common
/// path byte-identical: the generated SQL only grows the `ANY(ARRAY[…])` form
/// when the client actually sent a differently-cased UUID.
///
/// The hyphenated-shape check matters. `Uuid::parse_str` also accepts braced,
/// URN and simple forms, and rewriting one of those to canonical would change
/// what the filter compares rather than merely its case — so only inputs that
/// differ from canonical **by case alone** are treated as case variants.
fn uuid_case_variants(value: &serde_json::Value) -> Option<(String, String)> {
    let raw = value.as_str()?;
    let canonical = uuid::Uuid::parse_str(raw).ok()?.hyphenated().to_string();
    if raw == canonical || !raw.eq_ignore_ascii_case(&canonical) {
        return None;
    }
    Some((raw.to_string(), canonical))
}

/// Refuse a compared operand of a temporal field that is not a value of its scalar: its
/// cast would read an offset-less instant in the session zone, drop an offset from a local
/// value, or read words such as `now`, and compare a different value than the one sent. A
/// null test's operand is a flag, not a value of the field.
fn check_temporal_operand(
    ty: ScalarFieldType,
    path: &[String],
    operator: &WhereOperator,
    value: &serde_json::Value,
) -> Result<()> {
    let temporal = match ty {
        ScalarFieldType::DateTime => Temporal::DateTime,
        ScalarFieldType::LocalDateTime => Temporal::LocalDateTime,
        ScalarFieldType::Date => Temporal::Date,
        ScalarFieldType::Time => Temporal::Time,
        ScalarFieldType::Text
        | ScalarFieldType::Integer
        | ScalarFieldType::Numeric
        | ScalarFieldType::Boolean
        | ScalarFieldType::Uuid
        | ScalarFieldType::Vector => return Ok(()),
    };
    if matches!(operator, WhereOperator::IsNull | WhereOperator::IsNotNull) {
        return Ok(());
    }
    temporal.check_operand(&path.join("."), value)
}

/// The native column a `where` leaf compares on instead of its document key (#1561), or
/// `None` to read the document.
///
/// Only when the caller mapped the field to a column, the field has a declared type,
/// and the operator is a comparison, membership or null test — the ones that read the
/// same rows on a column of the field's own type. A `uuid` field also needs every
/// operand to be a UUID: the document path compares text, where a malformed literal
/// matches nothing, and casting it to the column's `uuid` would raise instead.
fn native_comparison_column<'t>(
    types: Option<&'t FieldTypeMap>,
    path: &[String],
    operator: &WhereOperator,
    value: &serde_json::Value,
) -> Option<&'t str> {
    let types = types?;
    let column = types.column(path)?;
    let ty = types.get(path)?;
    let comparable = matches!(
        operator,
        WhereOperator::Eq
            | WhereOperator::Neq
            | WhereOperator::Gt
            | WhereOperator::Gte
            | WhereOperator::Lt
            | WhereOperator::Lte
            | WhereOperator::In
            | WhereOperator::Nin
            | WhereOperator::IsNull
            | WhereOperator::IsNotNull
    );
    let is_uuid =
        |v: &serde_json::Value| v.as_str().is_some_and(|s| uuid::Uuid::parse_str(s).is_ok());
    let operands_fit = match ty {
        ScalarFieldType::Vector => false,
        ScalarFieldType::Uuid => match operator {
            WhereOperator::IsNull | WhereOperator::IsNotNull => true,
            WhereOperator::In | WhereOperator::Nin => {
                value.as_array().is_some_and(|items| items.iter().all(is_uuid))
            },
            _ => is_uuid(value),
        },
        _ => true,
    };
    (comparable && operands_fit).then_some(column)
}

/// The dotted path of the field a document-reading clause filters on, for a refusal that
/// names it.
fn document_leaf_field(clause: &WhereClause) -> String {
    match clause {
        WhereClause::Field { path, .. } | WhereClause::KeyIn { path, .. } => path.join("."),
        WhereClause::InHierarchy { inner, .. }
        | WhereClause::Guarded { inner, .. }
        | WhereClause::Localized { inner, .. }
        | WhereClause::Unaccented { inner, .. } => document_leaf_field(inner),
        WhereClause::NativeField { column, .. } => column.clone(),
        WhereClause::And(_)
        | WhereClause::Or(_)
        | WhereClause::Not(_)
        | WhereClause::Typed { .. } => String::new(),
    }
}

/// The left-hand side of a pgvector distance predicate, and whether it already
/// carries a pgvector type (#1117).
///
/// Which of the two a predicate gets is the whole of #1117: reading the JSONB
/// text costs a per-row parse of every embedding in the relation — 2667 ms
/// against the native column's 22 ms for the same 400 matching rows.
enum VectorOperand<'a> {
    /// A native `vector(N)` / `halfvec(N)` / `sparsevec(N)` / `bit(N)` column,
    /// quoted. Rendered **bare**: the column already has its type, and casting
    /// it to whichever pgvector type the literal happens to use would both lose
    /// precision and make the ANN index ineligible.
    ///
    /// The reverse direction — casting the *literal* to `vector` against a
    /// `halfvec` column — is safe and is what the ORDER BY path already does:
    /// PostgreSQL resolves the literal to `halfvec` and picks the same
    /// `halfvec_*_ops` index (see [`VectorOperandKind`]).
    ///
    /// [`VectorOperandKind`]: crate::types::sql_hints::VectorOperandKind
    Native(&'a str),
    /// A JSONB extraction, which is `text` and therefore has no pgvector
    /// operator until it is cast to the operand's kind.
    Json(&'a str),
}

impl VectorOperand<'_> {
    /// This operand rendered for a comparison against a literal of pgvector type
    /// `cast` (`vector`, `sparsevec`, `varbit`).
    fn render(&self, cast: &str) -> String {
        match *self {
            Self::Native(column) => column.to_string(),
            // Parenthesised before the cast: `data->>'f'::vector` parses as
            // `data->>('f'::vector)`, because `::` binds tighter than `->>`.
            Self::Json(expr) => format!("({expr})::{cast}"),
        }
    }
}

/// Escape LIKE metacharacters (`%`, `_`, `\`) in a user-supplied string so
/// that it is treated as a literal substring inside a LIKE/ILIKE pattern.
///
/// Order matters: `\` is escaped first to avoid double-escaping.
pub(crate) fn escape_like_literal(s: &str) -> String {
    s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

/// Maximum allowed length for user-supplied regex patterns.
///
/// PostgreSQL has no built-in regex timeout, so excessively long patterns
/// or patterns with nested quantifiers can cause CPU exhaustion (ReDoS).
const MAX_REGEX_PATTERN_LEN: usize = 1_000;

/// Validate a user-supplied regex pattern for obvious ReDoS risks.
///
/// Rejects:
/// - Patterns exceeding `MAX_REGEX_PATTERN_LEN` bytes
/// - Patterns containing nested quantifiers (e.g., `(a+)+`, `(a*)*`, `(a+)*`)
///
/// This is not a full ReDoS detector but catches the most common attack vectors.
fn validate_regex_pattern(pattern: &str) -> Result<()> {
    if pattern.len() > MAX_REGEX_PATTERN_LEN {
        return Err(FraiseQLError::Validation {
            message: format!(
                "Regex pattern exceeds maximum length of {MAX_REGEX_PATTERN_LEN} bytes"
            ),
            path:    None,
        });
    }

    // Detect nested quantifiers: a quantifier (+, *, ?, {n}) immediately after
    // a closing paren that itself follows a quantifier. Simplified heuristic:
    // look for `)` followed by a quantifier, where the group contains a quantifier.
    let bytes = pattern.as_bytes();
    let mut depth: i32 = 0;
    let mut group_has_quantifier = Vec::new(); // stack: does current group have a quantifier?

    for (i, &b) in bytes.iter().enumerate() {
        // Skip escaped characters
        if i > 0 && bytes[i - 1] == b'\\' {
            continue;
        }
        match b {
            b'(' => {
                depth += 1;
                group_has_quantifier.push(false);
            },
            b')' => {
                let had_quantifier = group_has_quantifier.pop().unwrap_or(false);
                depth -= 1;
                // Check if a quantifier follows this closing paren
                if had_quantifier {
                    let next = bytes.get(i + 1).copied();
                    if matches!(next, Some(b'+' | b'*' | b'?' | b'{')) {
                        return Err(FraiseQLError::Validation {
                            message: "Regex pattern contains nested quantifiers (potential \
                                      ReDoS). Simplify the pattern to avoid `(…+)+`, \
                                      `(…*)*`, or similar constructs."
                                .to_string(),
                            path:    None,
                        });
                    }
                }
            },
            b'+' | b'*' | b'?' => {
                if let Some(flag) = group_has_quantifier.last_mut() {
                    *flag = true;
                }
            },
            b'{' if depth > 0 => {
                if let Some(flag) = group_has_quantifier.last_mut() {
                    *flag = true;
                }
            },
            _ => {},
        }
    }

    Ok(())
}

/// Generic WHERE clause SQL generator.
///
/// Replaces `PostgresWhereGenerator`, `MySqlWhereGenerator`,
/// `SqliteWhereGenerator`, and `SqlServerWhereGenerator` — all dialect-specific
/// primitives are delegated to `D: SqlDialect`.
///
/// # Interior mutability
///
/// The parameter counter uses `Cell<usize>` (via `ParamCounter`).  This is
/// safe because:
/// - `GenericWhereGenerator` is not `Sync` — no concurrent access is possible.
/// - `generate()` resets the counter before every call.
///
/// # Example
///
/// ```rust
/// use fraiseql_db::dialect::PostgresDialect;
/// use fraiseql_db::where_generator::GenericWhereGenerator;
/// use fraiseql_db::{WhereClause, WhereOperator};
/// use serde_json::json;
///
/// let gen = GenericWhereGenerator::new(PostgresDialect);
/// let clause = WhereClause::Field {
///     path: vec!["email".to_string()],
///     operator: WhereOperator::Eq,
///     value: json!("alice@example.com"),
/// };
/// let (sql, params) = gen.generate(&clause).unwrap();
/// assert_eq!(sql, "data->>'email' = $1");
/// ```
pub struct GenericWhereGenerator<D: SqlDialect> {
    dialect:      D,
    counter:      ParamCounter,
    columns_only: bool,
}

impl<D: SqlDialect> GenericWhereGenerator<D> {
    /// Create a new generator for the given dialect.
    pub const fn new(dialect: D) -> Self {
        Self {
            dialect,
            counter: ParamCounter::new(),
            columns_only: false,
        }
    }

    /// This generator, for a relation whose fields are columns and which has no `data`
    /// document: a row-shaped view.
    ///
    /// The clause's root [`Typed`](WhereClause::Typed) map names the column each field is
    /// read from, and every leaf compares on its column. A leaf the column form cannot
    /// carry (an operator other than a comparison, a membership or a null test, a nested
    /// path, a field with no column, or any clause that reads a document) is refused,
    /// naming the field, rather than rendered against a `data` column the relation does not
    /// have. A nested [`Typed`](WhereClause::Typed) map does not replace the root's: the
    /// root map is the one that knows the relation's columns.
    #[must_use]
    pub const fn reading_columns_only(mut self) -> Self {
        self.columns_only = true;
        self
    }

    /// Refuse `clause` under [`reading_columns_only`](Self::reading_columns_only) when it
    /// reads anything but a column: every variant that is not a connective or a field leaf,
    /// and a field leaf with no column for its operator and operand.
    fn refuse_off_column(&self, clause: &WhereClause, types: Option<&FieldTypeMap>) -> Result<()> {
        if !self.columns_only {
            return Ok(());
        }
        match clause {
            // A connective holds no read of its own, and a native-field leaf already names
            // its column.
            WhereClause::And(_)
            | WhereClause::Or(_)
            | WhereClause::Not(_)
            | WhereClause::Typed { .. }
            | WhereClause::NativeField { .. } => Ok(()),
            WhereClause::Field {
                path,
                operator,
                value,
            } => {
                if native_comparison_column(types, path, operator, value).is_some() {
                    return Ok(());
                }
                Err(FraiseQLError::Unsupported {
                    message: format!(
                        "The filter `{operator:?}` on field '{}' cannot be read from a column of \
                         the row-shaped view; it is not available on this transport. A row read \
                         filters a scalar field of its type with a comparison, `in`, `nin` or a \
                         null test",
                        path.join(".")
                    ),
                })
            },
            other => Err(FraiseQLError::Unsupported {
                message: format!(
                    "The filter on field '{}' reads a document, which the row-shaped view does \
                     not have; it is not available on this transport",
                    document_leaf_field(other)
                ),
            }),
        }
    }

    /// Generate SQL WHERE clause starting parameter numbering at 1.
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::Validation` if the clause uses an operator
    /// not supported by the dialect.
    pub fn generate(&self, clause: &WhereClause) -> Result<(String, Vec<serde_json::Value>)> {
        self.generate_with_param_offset(clause, 0)
    }

    /// Generate SQL WHERE clause with parameter numbering starting after `offset`.
    ///
    /// Use when the WHERE clause is appended to a query that already has bound
    /// parameters (e.g. cursor values in relay pagination).
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::Validation` if the clause uses an unsupported
    /// operator.
    pub fn generate_with_param_offset(
        &self,
        clause: &WhereClause,
        offset: usize,
    ) -> Result<(String, Vec<serde_json::Value>)> {
        self.counter.reset_to(offset);
        let mut params = Vec::new();
        let sql = self.visit(clause, &mut params)?;
        Ok((sql, params))
    }

    // ── Visitor ───────────────────────────────────────────────────────────────

    fn visit(&self, clause: &WhereClause, params: &mut Vec<serde_json::Value>) -> Result<String> {
        self.visit_impl(clause, params, None, None, &[])
    }

    fn visit_impl(
        &self,
        clause: &WhereClause,
        params: &mut Vec<serde_json::Value>,
        hierarchy_ctx: Option<&super::HierarchyContext>,
        types: Option<&FieldTypeMap>,
        guards: &[(&[String], &WhereClause)],
    ) -> Result<String> {
        self.refuse_off_column(clause, types)?;
        match clause {
            WhereClause::And(clauses) => {
                if clauses.is_empty() {
                    return Ok(self.dialect.always_true().to_string());
                }
                let parts: Result<Vec<_>> = clauses
                    .iter()
                    .map(|c| self.visit_impl(c, params, hierarchy_ctx, types, guards))
                    .collect();
                Ok(format!("({})", parts?.join(" AND ")))
            },
            WhereClause::Or(clauses) => {
                if clauses.is_empty() {
                    return Ok(self.dialect.always_false().to_string());
                }
                let parts: Result<Vec<_>> = clauses
                    .iter()
                    .map(|c| self.visit_impl(c, params, hierarchy_ctx, types, guards))
                    .collect();
                Ok(format!("({})", parts?.join(" OR ")))
            },
            WhereClause::Not(inner) => Ok(format!(
                "NOT ({})",
                self.visit_impl(inner, params, hierarchy_ctx, types, guards)?
            )),
            WhereClause::Typed {
                types: subtree_types,
                inner,
            } => {
                let types = match types {
                    Some(root) if self.columns_only => root,
                    _ => subtree_types,
                };
                self.visit_impl(inner, params, hierarchy_ctx, Some(types), guards)
            },
            // #1396: the field's hierarchy, attached by the parser, scopes its leaf.
            WhereClause::InHierarchy { context, inner } => {
                self.visit_impl(inner, params, Some(context), types, guards)
            },
            // Ruling AH: a path through `under` reads its value only where `guard` holds.
            WhereClause::Guarded {
                under,
                guard,
                inner,
            } => {
                let mut scoped = guards.to_vec();
                scoped.push((under.as_slice(), guard.as_ref()));
                self.visit_impl(inner, params, hierarchy_ctx, types, &scoped)
            },
            WhereClause::Field {
                path,
                operator,
                value,
            } => {
                // A period flag is no stored key: the leaf compares the flag computed over
                // the object it sits in.
                if let Some(read) = types.and_then(|t| t.period(path)) {
                    let field_expr = read.sql(&Self::owning_object(path));
                    return self.visit_field(
                        path,
                        field_expr,
                        operator,
                        value,
                        params,
                        hierarchy_ctx,
                        types,
                        guards,
                    );
                }
                if let Some(column) = native_comparison_column(types, path, operator, value) {
                    return self
                        .visit_column_comparison(column, path, operator, value, params, types);
                }
                let field_expr = self.resolve_field_expr(path);
                self.visit_field(
                    path,
                    field_expr,
                    operator,
                    value,
                    params,
                    hierarchy_ctx,
                    types,
                    guards,
                )
            },
            // #1513: the leaf compares the label the request locale reads, collated.
            WhereClause::Localized {
                chain,
                collation,
                inner,
            } => {
                let (function, leaf) = match inner.as_ref() {
                    WhereClause::Unaccented { function, inner } => (Some(function), inner.as_ref()),
                    leaf => (None, leaf),
                };
                let WhereClause::Field {
                    path,
                    operator,
                    value,
                } = leaf
                else {
                    return Err(FraiseQLError::validation(
                        "a localized filter wraps a field comparison".to_string(),
                    ));
                };
                let label = crate::projection_generator::localized_key_expr(
                    "data",
                    path,
                    chain,
                    collation.as_deref(),
                )?;
                match function {
                    Some(function) => self
                        .visit_unaccented(function, path, label, operator, value, params, guards),
                    None => self.visit_field(
                        path,
                        label,
                        operator,
                        value,
                        params,
                        hierarchy_ctx,
                        types,
                        guards,
                    ),
                }
            },
            WhereClause::Unaccented { function, inner } => {
                let WhereClause::Field {
                    path,
                    operator,
                    value,
                } = inner.as_ref()
                else {
                    return Err(FraiseQLError::validation(
                        "an accent-insensitive filter wraps a field comparison".to_string(),
                    ));
                };
                let field = self.resolve_field_expr(path);
                self.visit_unaccented(function, path, field, operator, value, params, guards)
            },
            WhereClause::NativeField {
                column,
                pg_cast,
                operator,
                value,
            } => self.visit_native_field(column, pg_cast, operator, value, params),
            // Ruling AL: uncorrelated, so the predicate's unqualified `data` is the view's row
            // and the key's is this one.
            WhereClause::KeyIn {
                path,
                key_type,
                view,
                target_key,
                predicate,
            } => {
                let key = self
                    .dialect
                    .cast_expr_as(&self.dialect.json_extract_scalar("data", path), *key_type)
                    .into_owned();
                let target = self
                    .dialect
                    .cast_expr_as(&self.dialect.json_extract_scalar("data", target_key), *key_type)
                    .into_owned();
                let view = view
                    .split('.')
                    .map(|part| self.dialect.quote_identifier(part))
                    .collect::<Vec<_>>()
                    .join(".");
                let predicate = self.visit_impl(predicate, params, None, None, &[])?;
                Ok(format!("({key} IN (SELECT {target} FROM {view} WHERE {predicate}))"))
            },
        }
    }

    /// Generate SQL for a native-column condition.
    ///
    /// Emits `"column" = <cast>` where `<cast>` is a dialect-appropriate
    /// expression (e.g. `$1::text::uuid` for PostgreSQL, `CAST(? AS CHAR)` for
    /// MySQL) instead of the JSONB extraction path.
    fn visit_native_field(
        &self,
        column: &str,
        pg_cast: &str,
        operator: &WhereOperator,
        value: &serde_json::Value,
        params: &mut Vec<serde_json::Value>,
    ) -> Result<String> {
        let col_expr = self.dialect.quote_identifier(column);
        let p = self.push_param(params, value.clone());
        let rhs = if pg_cast.is_empty() {
            p
        } else {
            self.dialect.cast_native_param(&p, pg_cast)
        };
        match operator {
            WhereOperator::Eq => Ok(format!("{col_expr} = {rhs}")),
            WhereOperator::Neq => {
                let neq = self.dialect.neq_operator();
                Ok(format!("{col_expr} {neq} {rhs}"))
            },
            _ => Err(FraiseQLError::validation(format!(
                "Operator {operator:?} is not supported for native column conditions"
            ))),
        }
    }

    // ── Field expression resolution ───────────────────────────────────────────

    /// The native pgvector column `path` names, quoted — or `None` when this
    /// path is not a declared vector field and the predicate must go through
    /// JSONB (#1117).
    ///
    /// Three conditions, and each carries its own reason:
    ///
    /// * **The schema declares the path as a vector field.** That is the fact that makes the column
    ///   *contractually present*: the storage contract requires the view to expose it, and
    ///   `nearest` already refuses to lower without it. Nothing else here can tell whether a column
    ///   exists.
    /// * **The path is a single segment.** A vector field reached through a relation
    ///   (`machine.embedding`) is a column of the *other* view; this relation's projection has no
    ///   such column, and naming one would be a guess. Those keep the JSONB path.
    /// * **The derived name is a bare identifier**, checked by the one shared derivation the ORDER
    ///   BY lowering also uses.
    ///
    /// Note what the first condition also buys: the name is only used when it
    /// **matched a key in the schema-derived cast map**, whose keys come from
    /// the compiled type's own field list. So the identifier interpolated here
    /// is one the schema published, not a string a client chose.
    fn vector_native_column(
        &self,
        path: &[String],
        types: Option<&FieldTypeMap>,
    ) -> Option<String> {
        if path.len() != 1 {
            return None;
        }
        if types?.get(path)? != ScalarFieldType::Vector {
            return None;
        }
        let column = crate::utils::vector_storage_column(path.first()?).ok()?;
        Some(self.dialect.quote_identifier(&column))
    }

    /// `expr` read through every guard whose relation `path` runs through (ruling AH):
    /// `(CASE WHEN <guards> THEN <expr> END)`, `NULL` where a guard fails — as the response
    /// serves a related row the caller may not read. Unguarded, `expr` is unchanged, so the
    /// SQL is byte-identical to a clause without guards.
    fn guarded_expr(
        &self,
        expr: String,
        path: &[String],
        params: &mut Vec<serde_json::Value>,
        guards: &[(&[String], &WhereClause)],
    ) -> Result<String> {
        let mut conditions = Vec::new();
        for (under, guard) in guards {
            if path.len() > under.len() && path.starts_with(under) {
                conditions.push(self.visit_impl(guard, params, None, None, &[])?);
            }
        }
        if conditions.is_empty() {
            return Ok(expr);
        }
        Ok(format!("(CASE WHEN {} THEN {expr} END)", conditions.join(" AND ")))
    }

    /// `in: []` or `nin: []` on `lhs`. `in: []` is false for every row, null and absent
    /// included. `nin: []` is true on every present value and unknown on a null or absent
    /// one, as `nin` over any list is, so adding an element to its list never adds a row.
    fn empty_membership(&self, lhs: &str, operator: &WhereOperator) -> String {
        if matches!(operator, WhereOperator::In) {
            self.dialect.always_false().to_string()
        } else {
            format!("CASE WHEN ({lhs}) IS NULL THEN NULL ELSE {} END", self.dialect.always_true())
        }
    }

    /// A comparison on a field read from its native column (#1561).
    ///
    /// The same comparison [`visit_field`](Self::visit_field) renders, on the column
    /// instead of the document key: the operand is cast to the field's declared type
    /// exactly as it is there, so the two select the same rows whenever the column
    /// holds the field's value. The column itself is left bare, so an index on it
    /// serves the comparison; PostgreSQL compares across the integer widths without a
    /// cast. Text compares under the default collation, which is the one a document
    /// key's text carries. [`native_comparison_column`] decides which comparisons
    /// come here.
    fn visit_column_comparison(
        &self,
        column: &str,
        path: &[String],
        operator: &WhereOperator,
        value: &serde_json::Value,
        params: &mut Vec<serde_json::Value>,
        types: Option<&FieldTypeMap>,
    ) -> Result<String> {
        let ty = operand_type(types, path, value);
        check_temporal_operand(ty, path, operator, value)?;
        let column = self.dialect.quote_identifier(column);
        let lhs = match ty {
            // A row-shaped view's column holds what its field's type reads, which for an `ID`
            // may be a `uuid`, an integer or a text: the comparison reads its text, as the row
            // read serves an `ID`, whatever the column's type.
            ScalarFieldType::Text if self.columns_only => {
                format!("{column}::text COLLATE \"default\"")
            },
            ScalarFieldType::Text => format!("{column} COLLATE \"default\""),
            _ => column,
        };
        let mut operand = |v: &serde_json::Value| {
            let p = self.push_param(params, v.clone());
            if matches!(ty, ScalarFieldType::Uuid) {
                // The document path compares text, so it binds the literal uncast; the
                // column is a `uuid`, so the literal is read as one.
                self.dialect.cast_native_param(&p, "uuid")
            } else {
                self.dialect.cast_param_as(&p, ty).into_owned()
            }
        };
        match operator {
            WhereOperator::Eq
            | WhereOperator::Neq
            | WhereOperator::Gt
            | WhereOperator::Gte
            | WhereOperator::Lt
            | WhereOperator::Lte => {
                let op = match operator {
                    WhereOperator::Eq => "=",
                    WhereOperator::Neq => self.dialect.neq_operator(),
                    WhereOperator::Gt => ">",
                    WhereOperator::Gte => ">=",
                    WhereOperator::Lt => "<",
                    _ => "<=",
                };
                let rhs = operand(value);
                Ok(format!("{lhs} {op} {rhs}"))
            },
            WhereOperator::In | WhereOperator::Nin => {
                let arr = value.as_array().ok_or_else(|| {
                    FraiseQLError::validation("IN operator requires an array value".to_string())
                })?;
                if arr.is_empty() {
                    return Ok(self.empty_membership(&lhs, operator));
                }
                let in_list = arr.iter().map(&mut operand).collect::<Vec<_>>().join(", ");
                let sql = format!("{lhs} IN ({in_list})");
                Ok(if matches!(operator, WhereOperator::Nin) {
                    format!("NOT ({sql})")
                } else {
                    sql
                })
            },
            WhereOperator::IsNull | WhereOperator::IsNotNull => {
                let negated = matches!(operator, WhereOperator::IsNotNull);
                let asserted = match value {
                    serde_json::Value::Bool(b) => *b,
                    serde_json::Value::Null => true,
                    other => {
                        return Err(FraiseQLError::validation(format!(
                            "{operator:?} requires a boolean operand, got {other}"
                        )));
                    },
                };
                let null_op = if asserted != negated {
                    "IS NULL"
                } else {
                    "IS NOT NULL"
                };
                Ok(format!("{lhs} {null_op}"))
            },
            other => {
                Err(FraiseQLError::internal(format!("{other:?} is not a native-column comparison")))
            },
        }
    }

    fn resolve_field_expr(&self, path: &[String]) -> String {
        self.dialect.json_extract_scalar("data", path)
    }

    /// The JSONB object the last segment of `path` is a key of: `data` at the root,
    /// `data->'contract'` one level down.
    fn owning_object(path: &[String]) -> String {
        let mut object = "data".to_string();
        for segment in path.iter().take(path.len().saturating_sub(1)) {
            object.push_str("->'");
            object.push_str(&crate::path_escape::escape_postgres_jsonb_segment(segment));
            object.push('\'');
        }
        object
    }

    // ── Push a parameter and return its placeholder ───────────────────────────

    fn push_param(&self, params: &mut Vec<serde_json::Value>, v: serde_json::Value) -> String {
        params.push(v);
        self.dialect.placeholder(self.counter.next())
    }

    /// Vector threshold predicate (#386): `((expr)::vector <op> $v::vector) <= $t`.
    ///
    /// Operand shape: `{vector: [Float, …], threshold: Float}`.
    ///
    /// - For the distance operators (`<=>`, `<->`, `<+>`), `threshold` is the **maximum distance**:
    ///   rows within it (inclusive) match.
    /// - For inner product, `threshold` is the **minimum (raw) inner product**: rows at least that
    ///   similar match. pgvector's `<#>` returns the *negated* inner product, so the comparison
    ///   stays `<=` and the bound threshold value is negated instead (`ip >= t  ⇔  -ip <= -t`).
    ///
    /// The query vector binds as a **text** parameter (`$n::vector` — jsonb has
    /// no cast to vector), built from the operand's numbers, so its dimension
    /// and syntax are checked by pgvector itself. How the left-hand side is
    /// rendered — bare native column or parenthesised-and-cast JSONB extraction
    /// — is [`VectorOperand`]'s decision (#1117).
    fn vector_threshold_sql(
        &self,
        field: &VectorOperand<'_>,
        op: &str,
        value: &serde_json::Value,
        params: &mut Vec<serde_json::Value>,
        negate_threshold: bool,
    ) -> Result<String> {
        let shape_err = || {
            FraiseQLError::validation(
                "vector operators take {vector: [Float, ...], threshold: Float} — e.g. \
                 {cosine_distance: {vector: [0.1, 0.2], threshold: 0.5}}",
            )
        };
        let obj = value.as_object().ok_or_else(shape_err)?;
        let operand = obj.get("vector").ok_or_else(shape_err)?;
        let threshold =
            obj.get("threshold").and_then(serde_json::Value::as_f64).ok_or_else(shape_err)?;
        if !threshold.is_finite() {
            return Err(FraiseQLError::validation("vector threshold must be a finite number"));
        }
        // A sparse operand names itself: pgvector's `{1:0.5,7:0.25}/1000` text
        // form is a string where a dense vector is an array, and casting it to
        // `::vector` is an input-syntax error rather than a wrong answer. The
        // shape of the operand picks the cast, exactly as it does for the
        // binary operators (#959).
        if let Some(sparse) = operand.as_str() {
            return self.sparse_threshold_sql(
                field,
                op,
                sparse,
                threshold,
                params,
                negate_threshold,
            );
        }
        let vector = operand.as_array().ok_or_else(shape_err)?;
        if vector.is_empty() {
            return Err(FraiseQLError::validation("vector operand must not be empty"));
        }
        let mut literal = String::with_capacity(vector.len() * 8 + 2);
        literal.push('[');
        for (i, component) in vector.iter().enumerate() {
            let n = component.as_f64().filter(|n| n.is_finite()).ok_or_else(|| {
                FraiseQLError::validation("vector operand components must all be finite numbers")
            })?;
            if i > 0 {
                literal.push(',');
            }
            // Reason: fmt::Write for String is infallible
            std::fmt::Write::write_fmt(&mut literal, format_args!("{n}"))
                .expect("write to String is infallible");
        }
        literal.push(']');

        let vector_param = self.push_param(params, serde_json::Value::String(literal));
        let bound = if negate_threshold {
            -threshold
        } else {
            threshold
        };
        let threshold_param = self.push_param(params, serde_json::json!(bound));
        // `$n::text::vector`, not `$n::vector`: a bare `::vector` cast makes the
        // prepared-statement protocol infer the *parameter type* as vector, and
        // the driver binds text — a wire-format mismatch. The double cast pins
        // the parameter as text and converts server-side.
        // The threshold likewise goes through text (`::text::float8`): this
        // crate's parameter convention sends JSON numbers as text (see
        // `QueryParam::from`), so the placeholder must be inferred as text.
        let lhs = field.render("vector");
        Ok(format!(
            "({lhs} {op} {vector_param}::text::vector) <= {threshold_param}::text::float8"
        ))
    }

    /// Sparse-vector threshold predicate (#959):
    /// `((expr)::sparsevec <=> $v::text::sparsevec) <= $t`.
    ///
    /// The operand is pgvector's own text form, `{index:value,…}/dimensions`
    /// with 1-based indices. Its character set is re-validated here before it
    /// binds, as it is for every other vector literal — it reaches the server as
    /// a parameter, and the cast is what gives it a type.
    ///
    /// A dimension disagreement is `different sparsevec dimensions 5 and 4` from
    /// the server, which is a refusal rather than a plausible number, so no
    /// length check is needed on this path.
    ///
    /// `negate_threshold` carries the inner-product convention through
    /// unchanged: pgvector's `<#>` returns the negated inner product on a sparse
    /// vector exactly as it does on a dense one, so the bound value is negated
    /// here too. Dropping it would make `inner_product` mean its own opposite on
    /// this one operand shape.
    #[allow(clippy::too_many_arguments)] // Reason: mirrors `vector_threshold_sql`'s operands
    fn sparse_threshold_sql(
        &self,
        field: &VectorOperand<'_>,
        op: &str,
        sparse: &str,
        threshold: f64,
        params: &mut Vec<serde_json::Value>,
        negate_threshold: bool,
    ) -> Result<String> {
        let valid = sparse.starts_with('{')
            && sparse.contains("}/")
            && sparse.chars().all(|c| {
                c.is_ascii_digit()
                    || matches!(c, '{' | '}' | '/' | ':' | ',' | '.' | '-' | '+' | 'e' | 'E')
            });
        if !valid {
            return Err(FraiseQLError::validation(
                "a sparse vector operand is pgvector's `{index:value,...}/dimensions` form — \
                 e.g. {cosine_distance: {vector: \"{1:0.5,7:0.25}/1000\", threshold: 0.25}}",
            ));
        }
        let vector_param = self.push_param(params, serde_json::Value::String(sparse.to_string()));
        let bound = if negate_threshold {
            -threshold
        } else {
            threshold
        };
        let threshold_param = self.push_param(params, serde_json::json!(bound));
        let lhs = field.render("sparsevec");
        Ok(format!(
            "({lhs} {op} {vector_param}::text::sparsevec) <= {threshold_param}::text::float8"
        ))
    }

    /// Binary-vector threshold predicate (#959):
    /// `((expr)::varbit <~> $v::text::varbit) <= $t`.
    ///
    /// Operand shape: `{vector: "1011…", threshold: Float}` — the query vector
    /// is the text form of a `bit(N)` value, which is what a `BitVector` field
    /// carries in the JSONB payload and what `binary_quantize(…)::bit(N)`
    /// produces. `threshold` is the maximum distance, inclusive, as for the
    /// float metrics: hamming counts differing bits, jaccard is `1 -
    /// |intersection| / |union|` over set bits.
    ///
    /// Both sides are cast to `varbit`, never to `bit`: `'1011'::bit` is
    /// `bit(1)`, so the length-less cast would compare the first bit of the
    /// column against the first bit of the operand and answer *0* for every
    /// row that happens to start the same way. `varbit` keeps each side's own
    /// width, and pgvector then refuses a width disagreement with
    /// `different bit lengths 8 and 4` instead of returning a plausible number.
    fn bit_threshold_sql(
        &self,
        field: &VectorOperand<'_>,
        op: &str,
        value: &serde_json::Value,
        params: &mut Vec<serde_json::Value>,
    ) -> Result<String> {
        let shape_err = || {
            FraiseQLError::validation(
                "binary vector operators take {vector: \"1011…\", threshold: Float} — e.g. \
                 {hamming_distance: {vector: \"11110000\", threshold: 2}}",
            )
        };
        let obj = value.as_object().ok_or_else(shape_err)?;
        let bits = obj.get("vector").and_then(serde_json::Value::as_str).ok_or_else(shape_err)?;
        let threshold =
            obj.get("threshold").and_then(serde_json::Value::as_f64).ok_or_else(shape_err)?;
        if !threshold.is_finite() {
            return Err(FraiseQLError::validation("vector threshold must be a finite number"));
        }
        if bits.is_empty() || !bits.chars().all(|c| matches!(c, '0' | '1')) {
            return Err(FraiseQLError::validation(
                "a binary vector operand must be a non-empty run of '0' and '1' characters",
            ));
        }

        let vector_param = self.push_param(params, serde_json::Value::String(bits.to_string()));
        let threshold_param = self.push_param(params, serde_json::json!(threshold));
        // `$n::text::varbit` for the same reason `::text::vector` is used on the
        // float path: a bare `::varbit` cast makes the prepared-statement
        // protocol infer the parameter type as varbit while the driver binds
        // text.
        let lhs = field.render("varbit");
        Ok(format!(
            "({lhs} {op} {vector_param}::text::varbit) <= {threshold_param}::text::float8"
        ))
    }

    // ── Field visitor ─────────────────────────────────────────────────────────

    #[allow(clippy::too_many_arguments)] // Reason: one leaf's full context; a struct would only rename them
    fn visit_field(
        &self,
        path: &[String],
        field_expr: String,
        operator: &WhereOperator,
        value: &serde_json::Value,
        params: &mut Vec<serde_json::Value>,
        hierarchy_ctx: Option<&super::HierarchyContext>,
        types: Option<&FieldTypeMap>,
        guards: &[(&[String], &WhereClause)],
    ) -> Result<String> {
        let field_expr = self.guarded_expr(field_expr, path, params, guards)?;

        match operator {
            // ── Comparison ────────────────────────────────────────────────────
            // One cast decision for every scalar comparison. Splitting it per
            // operator is what left `Gt`/`Gte`/`Lt`/`Lte` casting unconditionally
            // to numeric (#798) while `In`/`Nin` cast not at all (#800).
            WhereOperator::Eq
            | WhereOperator::Neq
            | WhereOperator::Gt
            | WhereOperator::Gte
            | WhereOperator::Lt
            | WhereOperator::Lte => {
                let op = match operator {
                    WhereOperator::Eq => "=",
                    WhereOperator::Neq => self.dialect.neq_operator(),
                    WhereOperator::Gt => ">",
                    WhereOperator::Gte => ">=",
                    WhereOperator::Lt => "<",
                    _ => "<=",
                };
                let ty = operand_type(types, path, value);
                check_temporal_operand(ty, path, operator, value)?;
                let lhs = self.dialect.cast_expr_as(&field_expr, ty);

                // Identity equality is case-insensitive over the two renderings
                // of the same UUID (#F4). PostgreSQL emits `uuid` lower-case, so
                // an upper-cased literal compared as text matched **zero rows**
                // for a row that exists — a well-formed empty list, which is
                // indistinguishable from "nothing matched".
                //
                // Only the *literal* is inspected, never the column, so this
                // needs no knowledge of the backing type and cannot raise on a
                // row holding a non-UUID identity. When the literal is already
                // canonical the SQL is byte-identical to before.
                if matches!(ty, ScalarFieldType::Uuid)
                    && matches!(operator, WhereOperator::Eq | WhereOperator::Neq)
                {
                    if let Some((as_given, lowered)) = uuid_case_variants(value) {
                        let a = self.push_param(params, serde_json::Value::String(as_given));
                        let b = self.push_param(params, serde_json::Value::String(lowered));
                        let quantifier = if matches!(operator, WhereOperator::Eq) {
                            "ANY"
                        } else {
                            "ALL"
                        };
                        return Ok(format!("{lhs} {op} {quantifier}(ARRAY[{a}, {b}])"));
                    }
                }

                let p = self.push_param(params, value.clone());
                let rhs = self.dialect.cast_param_as(&p, ty);
                Ok(format!("{lhs} {op} {rhs}"))
            },

            // ── Containment ───────────────────────────────────────────────────
            WhereOperator::In | WhereOperator::Nin => {
                let arr = value.as_array().ok_or_else(|| {
                    FraiseQLError::validation("IN operator requires an array value".to_string())
                })?;
                if arr.is_empty() {
                    return Ok(self.empty_membership(&field_expr, operator));
                }
                let ty = operand_type(types, path, value);
                check_temporal_operand(ty, path, operator, value)?;
                let lhs = self.dialect.cast_expr_as(&field_expr, ty);
                let placeholders: Vec<_> = arr
                    .iter()
                    .flat_map(|v| {
                        // Same identity rule as `eq`, per element: a UUID
                        // literal contributes both of its renderings.
                        if matches!(ty, ScalarFieldType::Uuid) {
                            if let Some((as_given, lowered)) = uuid_case_variants(v) {
                                let a =
                                    self.push_param(params, serde_json::Value::String(as_given));
                                let b = self.push_param(params, serde_json::Value::String(lowered));
                                return vec![a, b];
                            }
                        }
                        let p = self.push_param(params, v.clone());
                        vec![self.dialect.cast_param_as(&p, ty).into_owned()]
                    })
                    .collect();
                let in_list = placeholders.join(", ");
                let sql = format!("{lhs} IN ({in_list})");
                Ok(if matches!(operator, WhereOperator::Nin) {
                    format!("NOT ({sql})")
                } else {
                    sql
                })
            },

            // ── NULL ──────────────────────────────────────────────────────────
            WhereOperator::IsNull | WhereOperator::IsNotNull => {
                let negated = matches!(operator, WhereOperator::IsNotNull);
                // A non-boolean operand is a client error, not a licence to
                // pick a default: `?deletedAt[is_null]=false` coerced to the
                // field's declared type used to silently mean IS NULL (#828).
                let asserted = match value {
                    serde_json::Value::Bool(b) => *b,
                    serde_json::Value::Null => true,
                    other => {
                        return Err(FraiseQLError::validation(format!(
                            "{operator:?} requires a boolean operand, got {other}"
                        )));
                    },
                };
                let null_op = if asserted != negated {
                    "IS NULL"
                } else {
                    "IS NOT NULL"
                };
                Ok(format!("{field_expr} {null_op}"))
            },

            // ── String: LIKE family ───────────────────────────────────────────
            WhereOperator::Contains => {
                let val_str = self.require_str(value, "Contains")?;
                let escaped = escape_like_literal(val_str);
                let p = self.push_param(params, serde_json::Value::String(escaped));
                let pattern = self.dialect.concat_sql(&["'%'", &p, "'%'"]);
                Ok(self.dialect.like_sql(&field_expr, &pattern))
            },
            WhereOperator::Icontains => {
                let val_str = self.require_str(value, "Icontains")?;
                let escaped = escape_like_literal(val_str);
                let p = self.push_param(params, serde_json::Value::String(escaped));
                let pattern = self.dialect.concat_sql(&["'%'", &p, "'%'"]);
                Ok(self.dialect.ilike_sql(&field_expr, &pattern))
            },
            WhereOperator::Startswith => {
                let val_str = self.require_str(value, "Startswith")?;
                let escaped = escape_like_literal(val_str);
                let p = self.push_param(params, serde_json::Value::String(escaped));
                let pattern = self.dialect.concat_sql(&[&p, "'%'"]);
                Ok(self.dialect.like_sql(&field_expr, &pattern))
            },
            WhereOperator::Istartswith => {
                let val_str = self.require_str(value, "Istartswith")?;
                let escaped = escape_like_literal(val_str);
                let p = self.push_param(params, serde_json::Value::String(escaped));
                let pattern = self.dialect.concat_sql(&[&p, "'%'"]);
                Ok(self.dialect.ilike_sql(&field_expr, &pattern))
            },
            WhereOperator::Endswith => {
                let val_str = self.require_str(value, "Endswith")?;
                let escaped = escape_like_literal(val_str);
                let p = self.push_param(params, serde_json::Value::String(escaped));
                let pattern = self.dialect.concat_sql(&["'%'", &p]);
                Ok(self.dialect.like_sql(&field_expr, &pattern))
            },
            WhereOperator::Iendswith => {
                let val_str = self.require_str(value, "Iendswith")?;
                let escaped = escape_like_literal(val_str);
                let p = self.push_param(params, serde_json::Value::String(escaped));
                let pattern = self.dialect.concat_sql(&["'%'", &p]);
                Ok(self.dialect.ilike_sql(&field_expr, &pattern))
            },
            WhereOperator::Like => {
                let p = self.push_param(params, value.clone());
                Ok(self.dialect.like_sql(&field_expr, &p))
            },
            WhereOperator::Ilike => {
                let p = self.push_param(params, value.clone());
                Ok(self.dialect.ilike_sql(&field_expr, &p))
            },
            WhereOperator::Nlike => {
                let p = self.push_param(params, value.clone());
                Ok(format!("NOT ({})", self.dialect.like_sql(&field_expr, &p)))
            },
            WhereOperator::Nilike => {
                let p = self.push_param(params, value.clone());
                Ok(format!("NOT ({})", self.dialect.ilike_sql(&field_expr, &p)))
            },

            // ── String: Regex ─────────────────────────────────────────────────
            WhereOperator::Regex => {
                if let Some(s) = value.as_str() {
                    validate_regex_pattern(s)?;
                }
                let p = self.push_param(params, value.clone());
                self.dialect
                    .regex_sql(&field_expr, &p, false, false)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::Iregex => {
                if let Some(s) = value.as_str() {
                    validate_regex_pattern(s)?;
                }
                let p = self.push_param(params, value.clone());
                self.dialect
                    .regex_sql(&field_expr, &p, true, false)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::Nregex => {
                if let Some(s) = value.as_str() {
                    validate_regex_pattern(s)?;
                }
                let p = self.push_param(params, value.clone());
                self.dialect
                    .regex_sql(&field_expr, &p, false, true)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::Niregex => {
                if let Some(s) = value.as_str() {
                    validate_regex_pattern(s)?;
                }
                let p = self.push_param(params, value.clone());
                self.dialect
                    .regex_sql(&field_expr, &p, true, true)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },

            // ── Array: length ─────────────────────────────────────────────────
            WhereOperator::LenEq
            | WhereOperator::LenNeq
            | WhereOperator::LenGt
            | WhereOperator::LenGte
            | WhereOperator::LenLt
            | WhereOperator::LenLte => {
                let op = match operator {
                    WhereOperator::LenEq => "=",
                    WhereOperator::LenNeq => self.dialect.neq_operator(),
                    WhereOperator::LenGt => ">",
                    WhereOperator::LenGte => ">=",
                    WhereOperator::LenLt => "<",
                    _ => "<=",
                };
                let len_expr = self.dialect.json_array_length(&field_expr);
                let p = self.push_param(params, value.clone());
                Ok(format!("{len_expr} {op} {p}"))
            },

            // ── Array: containment ────────────────────────────────────────────
            WhereOperator::ArrayContains | WhereOperator::StrictlyContains => {
                // Both @> (ArrayContains) and @> (StrictlyContains, a JSONB-level
                // strict containment) are routed to array_contains_sql.
                let p = self.push_param(params, value.clone());
                self.dialect
                    .array_contains_sql(&field_expr, &p)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::ArrayContainedBy => {
                let p = self.push_param(params, value.clone());
                self.dialect
                    .array_contained_by_sql(&field_expr, &p)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::ArrayOverlaps => {
                let p = self.push_param(params, value.clone());
                self.dialect
                    .array_overlaps_sql(&field_expr, &p)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },

            // ── Full-text search ──────────────────────────────────────────────
            WhereOperator::Matches => {
                let p = self.push_param(params, value.clone());
                self.dialect
                    .fts_matches_sql(&field_expr, &p)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::PlainQuery => {
                let p = self.push_param(params, value.clone());
                self.dialect
                    .fts_plain_query_sql(&field_expr, &p)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::PhraseQuery => {
                let p = self.push_param(params, value.clone());
                self.dialect
                    .fts_phrase_query_sql(&field_expr, &p)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::WebsearchQuery => {
                let p = self.push_param(params, value.clone());
                self.dialect
                    .fts_websearch_query_sql(&field_expr, &p)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },

            // ── Vector (pgvector) threshold predicates (#386) ─────────────────
            // Operand: `{vector: [Float,…], threshold: Float}`; semantics and
            // the three repairs over the original never-executable emission are
            // documented on `vector_threshold_sql`.
            //
            // These six are the only operators that read the native column when
            // the schema declares one (#1117). Deliberately not the others: an
            // `eq` against `"embedding"` would compare a `vector` to a text
            // literal, where `data->>'embedding' = '[1,0,0]'` is the text
            // comparison the caller asked for. Only the distance operators have
            // a pgvector operator to resolve.
            WhereOperator::CosineDistance
            | WhereOperator::L2Distance
            | WhereOperator::L1Distance
            | WhereOperator::InnerProduct => {
                let native = self.vector_native_column(path, types);
                let field = native
                    .as_deref()
                    .map_or(VectorOperand::Json(field_expr.as_str()), VectorOperand::Native);
                let (op, negate) = match operator {
                    WhereOperator::CosineDistance => ("<=>", false),
                    WhereOperator::L2Distance => ("<->", false),
                    WhereOperator::L1Distance => ("<+>", false),
                    // Reason: the outer arm admits exactly these four operators.
                    _ => ("<#>", true),
                };
                self.vector_threshold_sql(&field, op, value, params, negate)
            },
            // Hamming and Jaccard operate on pgvector's *binary* (`bit`)
            // vectors, which a `BitVector` field declares (#959).
            WhereOperator::HammingDistance | WhereOperator::JaccardDistance => {
                let native = self.vector_native_column(path, types);
                let field = native
                    .as_deref()
                    .map_or(VectorOperand::Json(field_expr.as_str()), VectorOperand::Native);
                let op = if matches!(operator, WhereOperator::HammingDistance) {
                    "<~>"
                } else {
                    "<%>"
                };
                self.bit_threshold_sql(&field, op, value, params)
            },

            // ── Network (INET/CIDR) ───────────────────────────────────────────
            WhereOperator::IsIPv4 => {
                // Value controls negation, like every sibling INET operator:
                // `is_ipv4: false` asks to EXCLUDE IPv4 (#870.2).
                let negate = value.as_bool().is_some_and(|v| !v);
                let check_name = if negate { "IsNotIPv4" } else { "IsIPv4" };
                self.dialect
                    .inet_check_sql(&field_expr, check_name)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::IsIPv6 => {
                let negate = value.as_bool().is_some_and(|v| !v);
                let check_name = if negate { "IsNotIPv6" } else { "IsIPv6" };
                self.dialect
                    .inet_check_sql(&field_expr, check_name)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::IsPrivate => {
                let negate = value.as_bool().is_some_and(|v| !v);
                let check_name = if negate { "IsPublic" } else { "IsPrivate" };
                self.dialect
                    .inet_check_sql(&field_expr, check_name)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::IsLoopback => {
                let negate = value.as_bool().is_some_and(|v| !v);
                let check_name = if negate {
                    "IsNotLoopback"
                } else {
                    "IsLoopback"
                };
                self.dialect
                    .inet_check_sql(&field_expr, check_name)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::IsMulticast => {
                let negate = value.as_bool().is_some_and(|v| !v);
                let check_name = if negate {
                    "IsNotMulticast"
                } else {
                    "IsMulticast"
                };
                self.dialect
                    .inet_check_sql(&field_expr, check_name)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::IsLinkLocal => {
                let negate = value.as_bool().is_some_and(|v| !v);
                let check_name = if negate {
                    "IsNotLinkLocal"
                } else {
                    "IsLinkLocal"
                };
                self.dialect
                    .inet_check_sql(&field_expr, check_name)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::IsDocumentation => {
                let negate = value.as_bool().is_some_and(|v| !v);
                let check_name = if negate {
                    "IsNotDocumentation"
                } else {
                    "IsDocumentation"
                };
                self.dialect
                    .inet_check_sql(&field_expr, check_name)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::IsCarrierGrade => {
                let negate = value.as_bool().is_some_and(|v| !v);
                let check_name = if negate {
                    "IsNotCarrierGrade"
                } else {
                    "IsCarrierGrade"
                };
                self.dialect
                    .inet_check_sql(&field_expr, check_name)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::InSubnet => {
                let p = self.push_param(params, value.clone());
                self.dialect
                    .inet_binary_sql("<<", &field_expr, &p)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::ContainsSubnet | WhereOperator::ContainsIP => {
                let p = self.push_param(params, value.clone());
                self.dialect
                    .inet_binary_sql(">>", &field_expr, &p)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::Overlaps => {
                let p = self.push_param(params, value.clone());
                self.dialect
                    .inet_binary_sql("&&", &field_expr, &p)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },

            // ── LTree ─────────────────────────────────────────────────────────
            WhereOperator::AncestorOf => {
                let p = self.push_param(params, value.clone());
                self.dialect
                    .ltree_binary_sql("@>", &field_expr, &p, "ltree")
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::DescendantOf => {
                let p = self.push_param(params, value.clone());
                self.dialect
                    .ltree_binary_sql("<@", &field_expr, &p, "ltree")
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::MatchesLquery => {
                let p = self.push_param(params, value.clone());
                self.dialect
                    .ltree_binary_sql("~", &field_expr, &p, "lquery")
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::MatchesLtxtquery => {
                let p = self.push_param(params, value.clone());
                self.dialect
                    .ltree_binary_sql("@", &field_expr, &p, "ltxtquery")
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::MatchesAnyLquery => {
                let arr = value.as_array().ok_or_else(|| {
                    FraiseQLError::validation(
                        "matches_any_lquery operator requires an array value".to_string(),
                    )
                })?;
                if arr.is_empty() {
                    return Err(FraiseQLError::validation(
                        "matches_any_lquery requires at least one lquery".to_string(),
                    ));
                }
                let placeholders: Vec<_> = arr
                    .iter()
                    .map(|v| format!("{}::lquery", self.push_param(params, v.clone())))
                    .collect();
                self.dialect
                    .ltree_any_lquery_sql(&field_expr, &placeholders)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::DepthEq => {
                let p = self.push_param(params, value.clone());
                self.dialect
                    .ltree_depth_sql("=", &field_expr, &p)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::DepthNeq => {
                let p = self.push_param(params, value.clone());
                self.dialect
                    .ltree_depth_sql("!=", &field_expr, &p)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::DepthGt => {
                let p = self.push_param(params, value.clone());
                self.dialect
                    .ltree_depth_sql(">", &field_expr, &p)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::DepthGte => {
                let p = self.push_param(params, value.clone());
                self.dialect
                    .ltree_depth_sql(">=", &field_expr, &p)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::DepthLt => {
                let p = self.push_param(params, value.clone());
                self.dialect
                    .ltree_depth_sql("<", &field_expr, &p)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::DepthLte => {
                let p = self.push_param(params, value.clone());
                self.dialect
                    .ltree_depth_sql("<=", &field_expr, &p)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },
            WhereOperator::Lca => {
                let arr = value.as_array().ok_or_else(|| {
                    FraiseQLError::validation("lca operator requires an array value".to_string())
                })?;
                if arr.is_empty() {
                    return Err(FraiseQLError::validation(
                        "lca operator requires at least one path".to_string(),
                    ));
                }
                let placeholders: Vec<_> = arr
                    .iter()
                    .map(|v| format!("{}::ltree", self.push_param(params, v.clone())))
                    .collect();
                self.dialect
                    .ltree_lca_sql(&field_expr, &placeholders)
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },

            // ── LTree ID-based operators ──────────────────────────────────────
            WhereOperator::DescendantOfId | WhereOperator::AncestorOfId => {
                let ctx = hierarchy_ctx.ok_or_else(|| {
                    FraiseQLError::validation(
                        "descendantOfId/ancestorOfId reached SQL generation without its \
                         field's hierarchy: the clause was built outside the `where` parser, \
                         which attaches it (WhereClause::InHierarchy)"
                            .to_string(),
                    )
                })?;
                let pg_op = if matches!(operator, WhereOperator::DescendantOfId) {
                    "<@"
                } else {
                    "@>"
                };
                // The hierarchy table's `id` is a UUID (trinity pattern); an uncast text
                // parameter against it is rejected by the driver's binary bind.
                let p = self.push_param(params, value.clone());
                let p = self.dialect.cast_native_param(&p, "uuid");
                self.dialect
                    .ltree_id_subquery_sql(
                        pg_op,
                        &field_expr,
                        &ctx.table,
                        &ctx.path_column,
                        ctx.fk_column.as_deref(),
                        &p,
                    )
                    .map_err(|e| FraiseQLError::validation(e.to_string()))
            },

            // ── Accent-insensitive ────────────────────────────────────────────
            // They fold through the schema's declared function, which only their
            // `Unaccented` node carries: a bare one is refused, never run unfolded.
            WhereOperator::Aicontains
            | WhereOperator::Aistartswith
            | WhereOperator::Aiendswith
            | WhereOperator::Aieq
            | WhereOperator::Ailike
            | WhereOperator::Nailike
            | WhereOperator::Airegex
            | WhereOperator::Nairegex => Err(FraiseQLError::Validation {
                message: format!(
                    "accent-insensitive operator {operator:?} reached SQL generation without \
                     the schema's unaccent function"
                ),
                path:    None,
            }),

            // ── Unknown / future operators ────────────────────────────────────
            // This arm is only reachable if WhereOperator gains new variants
            // (it is #[non_exhaustive]).  Suppress the lint that fires when all
            // current variants are already matched above.
            #[allow(unreachable_patterns)]
            // Reason: defensive catch-all for future non_exhaustive variants
            _ => Err(FraiseQLError::Validation {
                message: format!(
                    "Operator {operator:?} is not supported by the {} dialect",
                    self.dialect.name()
                ),
                path:    None,
            }),
        }
    }

    /// An accent-insensitive comparison of `field_expr`, the value at `path` (its document
    /// key, or a localized field's label), both sides folded through `function`.
    ///
    /// The value reads through the row guards of the relations on its path, as every other
    /// comparison's does. For the `contains` / `startswith` / `endswith` forms the operand
    /// is escaped for `LIKE` *after* the fold: the dictionary folds `％`, `＿` and `＼` into
    /// `%`, `_` and `\`, so an operand escaped first would match with wildcards the caller
    /// never wrote. A `like` or `regex` pattern is folded as written, wildcards and
    /// classes included.
    fn visit_unaccented(
        &self,
        function: &crate::where_clause::UnaccentFunction,
        path: &[String],
        field_expr: String,
        operator: &WhereOperator,
        value: &serde_json::Value,
        params: &mut Vec<serde_json::Value>,
        guards: &[(&[String], &WhereClause)],
    ) -> Result<String> {
        let field = self.guarded_expr(field_expr, path, params, guards)?;
        let lhs = function.call(&field);
        let operand = self.require_str(value, "accent-insensitive")?;
        if matches!(operator, WhereOperator::Airegex | WhereOperator::Nairegex) {
            crate::where_clause::unaccent::check_fold_safe_pattern(operand)?;
            validate_regex_pattern(operand)?;
        }
        let p = self.push_param(params, serde_json::Value::String(operand.to_string()));
        let folded = function.call(&p);
        let escaped = || {
            format!(
                "replace(replace(replace({folded}, chr(92), chr(92) || chr(92)), '%', chr(92) || \
                 '%'), '_', chr(92) || '_')"
            )
        };
        Ok(match operator {
            WhereOperator::Aicontains => format!("{lhs} ILIKE '%' || {} || '%'", escaped()),
            WhereOperator::Aistartswith => format!("{lhs} ILIKE {} || '%'", escaped()),
            WhereOperator::Aiendswith => format!("{lhs} ILIKE '%' || {}", escaped()),
            WhereOperator::Aieq => format!("lower({lhs}) = lower({folded})"),
            WhereOperator::Ailike => format!("{lhs} ILIKE {folded}"),
            WhereOperator::Nailike => format!("{lhs} NOT ILIKE {folded}"),
            WhereOperator::Airegex => format!("{lhs} ~* {folded}"),
            WhereOperator::Nairegex => format!("{lhs} !~* {folded}"),
            other => {
                return Err(FraiseQLError::Validation {
                    message: format!("{other:?} is not an accent-insensitive operator"),
                    path:    None,
                });
            },
        })
    }

    fn require_str<'a>(&self, value: &'a serde_json::Value, op: &'static str) -> Result<&'a str> {
        value.as_str().ok_or_else(|| {
            FraiseQLError::validation(format!("{op} operator requires a string value"))
        })
    }
}

// ── Default impl ──────────────────────────────────────────────────────────────

impl<D: SqlDialect + Default> Default for GenericWhereGenerator<D> {
    fn default() -> Self {
        Self::new(D::default())
    }
}

#[cfg(test)]
mod tests;
