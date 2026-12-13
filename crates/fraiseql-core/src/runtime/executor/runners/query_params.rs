//! WHERE clause helpers for query execution.
//!
//! Pure functions that build `WhereClause` values from inject params and
//! explicit query arguments.

pub use crate::schema::AUTO_PARAM_NAMES;
use crate::{
    backend::{WhereClause, WhereOperator},
    error::{FraiseQLError, Result},
    schema::PaginationOrder,
};

/// Parse the `nearest` similarity-search argument (#386).
///
/// `nearest: {vector: [Float!], k: Int!, metric: "cosine"|"l2"|"inner_product"}`
/// on a list query whose return type declares exactly one vector field lowers to
/// `ORDER BY "<column>" <op> '[…]'::vector LIMIT k` — the pgvector ANN shape,
/// index-eligible because the backing view must expose the vector as a native
/// column (the storage contract; the JSONB `data` payload does not carry
/// embeddings).
///
/// On a `BitVector` field (#959) the operand is the text form of a `bit(N)`
/// value — `{vector: "11110000", k: 4, metric: "hamming"|"jaccard"}` — and the
/// lowering is `ORDER BY "<column>" <~> '1111…'::varbit LIMIT k`.
///
/// Returns `Ok(None)` when no `nearest` argument is present; every malformed or
/// unsupported shape is a loud validation error — a similarity request that
/// silently ran unordered would read as "search worked".
///
/// # Errors
///
/// Returns [`FraiseQLError::Validation`] when the query is not an eligible list
/// query, the type has no (or more than one) vector field, the vector's
/// dimension does not match the declared `vector_config.dimensions`, `k` is
/// missing or zero, the metric is unknown, or `nearest` is combined with
/// `limit` / `orderBy`.
pub fn nearest_order_and_limit(
    arguments: &std::collections::HashMap<String, serde_json::Value>,
    schema: &crate::schema::CompiledSchema,
    query_def: &crate::schema::QueryDefinition,
    security_context: Option<&crate::security::SecurityContext>,
) -> Result<Option<(crate::backend::OrderByClause, u32)>> {
    // An explicit `null` is the argument's absence (GraphQL §2.9.5): `nearest: null` is no
    // search, and a `null` sibling is no client value for the search to discard.
    let given = |name: &str| arguments.get(name).filter(|value| !value.is_null());
    let Some(raw) = given("nearest") else {
        return Ok(None);
    };

    if query_def.relay {
        return Err(FraiseQLError::validation(
            "`nearest` is not supported on relay (connection) queries",
        ));
    }
    if !query_def.returns_list {
        return Err(FraiseQLError::validation("`nearest` requires a list-returning query"));
    }
    if given("limit").is_some() {
        return Err(FraiseQLError::validation(
            "`nearest.k` sets the page size; do not combine `nearest` with `limit`",
        ));
    }
    if given("orderBy").is_some() {
        return Err(FraiseQLError::validation(
            "`nearest` orders by vector distance; do not combine it with `orderBy`",
        ));
    }

    let type_def = schema.find_type(&query_def.return_type).ok_or_else(|| {
        FraiseQLError::validation(format!(
            "`nearest` target type '{}' is not defined",
            query_def.return_type
        ))
    })?;
    let obj = raw.as_object().ok_or_else(nearest_shape_err)?;
    for key in obj.keys() {
        if !matches!(key.as_str(), "vector" | "k" | "metric" | "field") {
            return Err(FraiseQLError::validation(format!(
                "unknown `nearest` argument key '{key}' (expected vector, k, field, metric)"
            )));
        }
    }

    let field = select_vector_field(type_def, obj.get("field"))?;
    // Ranking by similarity to a field is a reference to it (ruling AA 3).
    super::super::support::security::refuse_unreadable_reference(
        schema,
        &query_def.return_type,
        field,
        security_context,
        "order by similarity",
    )?;
    let k = obj
        .get("k")
        .and_then(serde_json::Value::as_u64)
        .and_then(|k| u32::try_from(k).ok())
        .filter(|k| *k > 0)
        .ok_or_else(|| FraiseQLError::validation("`nearest.k` must be a positive integer"))?;

    let (literal, kind) = query_vector_literal(
        obj.get("vector").ok_or_else(nearest_shape_err)?,
        field,
        type_def.name.as_str(),
    )?;
    let metric = resolve_metric(obj.get("metric"), field, type_def.name.as_str())?;

    // The storage contract: the view exposes the vector as a native snake_case
    // column. Derived and validated by the one function the threshold WHERE
    // predicates also call (#1117) — this ORDER BY and that WHERE must name the
    // same column, and two copies of the rule is how they would stop doing so.
    let column = crate::backend::utils::vector_storage_column(field.name.as_str())?;

    let mut clause = crate::backend::OrderByClause::new(
        field.name.to_string(),
        crate::backend::OrderDirection::Asc,
    );
    clause.native_column = Some(format!("\"{column}\""));
    clause.vector = Some(crate::backend::VectorDistanceOrder {
        operator: metric.operator().to_string(),
        query_vector: literal,
        kind,
    });

    Ok(Some((clause, k)))
}

/// The shape a `nearest` argument must have, named in one place so the float
/// and the binary spelling are described together.
fn nearest_shape_err() -> FraiseQLError {
    FraiseQLError::validation(
        "`nearest` takes {vector: [Float, ...] | \"1011…\", k: Int, field: String, metric: \
         \"cosine\"|\"l2\"|\"inner_product\"|\"hamming\"|\"jaccard\"} (vector is an array of \
         floats on a Vector field and a run of 0/1 bits on a BitVector one; field optional on \
         a type with one vector field; metric optional — defaults to the field's declared \
         distance metric)",
    )
}

/// Build the pgvector text literal for the query vector, in the operand kind
/// the selected field is declared in (#386, #959).
///
/// The literal is built exclusively from finite numbers (float fields) or from
/// `0`/`1` characters (binary fields) — that is what makes the interpolated
/// form injection-impossible, and the SQL builder re-validates the character
/// set as defence in depth.
///
/// # Errors
///
/// Returns [`FraiseQLError::Validation`] when the operand is not the shape the
/// field's kind takes, when its length does not match the declared dimensions,
/// or when a component is not a finite number / a `0` or `1`.
fn query_vector_literal(
    operand: &serde_json::Value,
    field: &crate::schema::FieldDefinition,
    type_name: &str,
) -> Result<(String, crate::backend::VectorOperandKind)> {
    let config = field.vector_config.as_ref().expect("caller selected a configured vector field");
    // Dimension check against the declared config — the request-time consumer
    // vector_config previously never had. On the binary side it is the only
    // check there is: a `bit(N)` cast pads or truncates a wrong-width operand
    // without complaint, so an unchecked one searches a different fingerprint.
    let declared = config.dimensions as usize;
    let dimension_err = |got: usize, unit: &str| {
        FraiseQLError::validation(format!(
            "`nearest.vector` has {got} {unit} but '{type_name}.{}' declares {declared} \
             dimensions",
            field.name
        ))
    };

    if field.is_bit_vector() {
        let bits = operand.as_str().ok_or_else(|| {
            FraiseQLError::validation(format!(
                "'{type_name}.{}' is a BitVector field, so `nearest.vector` is a string of \
                 '0' and '1' characters, not an array",
                field.name
            ))
        })?;
        if !bits.chars().all(|c| matches!(c, '0' | '1')) {
            return Err(FraiseQLError::validation(
                "`nearest.vector` on a BitVector field must contain only '0' and '1'",
            ));
        }
        if bits.len() != declared {
            return Err(dimension_err(bits.len(), "bits"));
        }
        return Ok((bits.to_string(), crate::backend::VectorOperandKind::Bit));
    }

    if matches!(field.field_type, crate::schema::FieldType::SparseVector) {
        let sparse = operand.as_str().ok_or_else(|| {
            FraiseQLError::validation(format!(
                "'{type_name}.{}' is a SparseVector field, so `nearest.vector` is a string in \
                 pgvector's sparse form — {{1:0.5,7:0.25}}/1000 — not an array. A dense array \
                 would defeat the reason the field is sparse",
                field.name
            ))
        })?;
        let dimensions = parse_sparse_literal(sparse)?;
        if dimensions != declared {
            return Err(dimension_err(dimensions, "dimensions"));
        }
        return Ok((sparse.to_string(), crate::backend::VectorOperandKind::Sparse));
    }

    let vector = operand.as_array().ok_or_else(nearest_shape_err)?;
    if vector.len() != declared {
        return Err(dimension_err(vector.len(), "components"));
    }
    let mut literal = String::with_capacity(vector.len() * 8 + 2);
    literal.push('[');
    for (i, component) in vector.iter().enumerate() {
        let n = component.as_f64().filter(|n| n.is_finite()).ok_or_else(|| {
            FraiseQLError::validation("`nearest.vector` components must all be finite numbers")
        })?;
        if i > 0 {
            literal.push(',');
        }
        // Reason: fmt::Write for String is infallible
        std::fmt::Write::write_fmt(&mut literal, format_args!("{n}"))
            .expect("write to String is infallible");
    }
    literal.push(']');
    // A `HalfVector` field lowers to the same `::vector` literal: PostgreSQL
    // resolves it to the column's type and uses the `halfvec_*_ops` index either
    // way. Half precision is a property of the column, not of the query.
    Ok((literal, crate::backend::VectorOperandKind::Float))
}

/// Check a pgvector sparse literal and return the dimension count it declares.
///
/// The shape is `{index:value,…}/dimensions`, 1-based indices. Validated here
/// rather than left to the server for the same reason the dense path validates
/// dimensions: the message names the field and both numbers, where PostgreSQL's
/// names neither.
///
/// # Errors
///
/// Returns [`FraiseQLError::Validation`] when the literal is not that shape,
/// when a component is not a finite number, or when an index is out of range for
/// the declared dimensions.
fn parse_sparse_literal(literal: &str) -> Result<usize> {
    let shape_err = || {
        FraiseQLError::validation(
            "a sparse `nearest.vector` is pgvector's `{index:value,...}/dimensions` form, \
             with 1-based indices — e.g. \"{1:0.5,7:0.25}/1000\"",
        )
    };
    let body = literal.strip_prefix('{').ok_or_else(shape_err)?;
    let (entries, dimensions) = body.split_once("}/").ok_or_else(shape_err)?;
    let dimensions: usize = dimensions.parse().map_err(|_| shape_err())?;
    if dimensions == 0 {
        return Err(shape_err());
    }
    for entry in entries.split(',').filter(|e| !e.is_empty()) {
        let (index, value) = entry.split_once(':').ok_or_else(shape_err)?;
        let index: usize = index.trim().parse().map_err(|_| shape_err())?;
        if index == 0 || index > dimensions {
            return Err(FraiseQLError::validation(format!(
                "sparse vector index {index} is outside 1..={dimensions}"
            )));
        }
        let value: f64 = value.trim().parse().map_err(|_| shape_err())?;
        if !value.is_finite() {
            return Err(FraiseQLError::validation(
                "sparse vector values must all be finite numbers",
            ));
        }
    }
    Ok(dimensions)
}

/// Resolve the distance metric for a `nearest` request (#386, #959).
///
/// An absent `metric:` takes the field's declared one. A named one must exist
/// *and* belong to the field's vector kind: hamming and jaccard are defined
/// over `bit` vectors and the other three over `vector` ones, so the wrong
/// pairing is an operator PostgreSQL has no candidate for. Refusing here names
/// the field and the alternatives; emitting it surfaces as a raw SQL error at
/// execution time instead.
///
/// # Errors
///
/// Returns [`FraiseQLError::Validation`] when `metric:` is not a string, names
/// no known metric, or names one of the other vector kind.
fn resolve_metric(
    requested: Option<&serde_json::Value>,
    field: &crate::schema::FieldDefinition,
    type_name: &str,
) -> Result<crate::schema::DistanceMetric> {
    use crate::schema::DistanceMetric;

    let config = field.vector_config.as_ref().expect("caller selected a configured vector field");
    let Some(requested) = requested else {
        return Ok(config.distance_metric);
    };
    let name = requested.as_str().ok_or_else(nearest_shape_err)?;
    let metric = match name {
        "cosine" => DistanceMetric::Cosine,
        "l2" => DistanceMetric::L2,
        "inner_product" => DistanceMetric::InnerProduct,
        "hamming" => DistanceMetric::Hamming,
        "jaccard" => DistanceMetric::Jaccard,
        other => {
            return Err(FraiseQLError::validation(format!(
                "unknown `nearest.metric` '{other}' (expected cosine, l2, inner_product, \
                 hamming or jaccard)"
            )));
        },
    };
    if metric.is_binary() != field.is_bit_vector() {
        let (operates_on, declared_as, alternatives) = if metric.is_binary() {
            ("binary (bit)", "Vector", "cosine, l2 or inner_product")
        } else {
            ("float", "BitVector", "hamming or jaccard")
        };
        return Err(FraiseQLError::validation(format!(
            "`nearest.metric` '{name}' operates on {operates_on} vectors, and \
             '{type_name}.{}' is a {declared_as} field; use {alternatives}",
            field.name
        )));
    }
    Ok(metric)
}

/// Resolve which vector field a `nearest` request targets (#959).
///
/// A type may declare several — an image embedding and a text embedding on the same
/// row is the ordinary case — so `nearest` takes an optional `field:` selector. It
/// stays optional because naming the field on a type that has exactly one is noise,
/// and the moment there is a second the omission becomes ambiguous rather than
/// convenient: that is the case this refuses, naming the candidates, rather than
/// picking whichever the field order happens to put first.
///
/// # Errors
///
/// Returns [`FraiseQLError::Validation`] when the type declares no vector field, when
/// `field:` names one that does not exist or is not a vector field, or when `field:`
/// is omitted on a type that declares more than one.
fn select_vector_field<'a>(
    type_def: &'a crate::schema::TypeDefinition,
    requested: Option<&serde_json::Value>,
) -> Result<&'a crate::schema::FieldDefinition> {
    let mut vector_fields = type_def.fields.iter().filter(|f| is_vector_field(f));

    let Some(first) = vector_fields.next() else {
        return Err(FraiseQLError::validation(format!(
            "`nearest` requires a vector field on type '{}', and it declares none",
            type_def.name
        )));
    };

    let Some(requested) = requested else {
        if vector_fields.next().is_some() {
            return Err(FraiseQLError::validation(format!(
                "type '{}' declares more than one vector field ({}); name the one to \
                 search with `nearest.field`",
                type_def.name,
                vector_field_names(type_def).join(", ")
            )));
        }
        return Ok(first);
    };

    let name = requested.as_str().ok_or_else(|| {
        FraiseQLError::validation("`nearest.field` must be the name of a vector field")
    })?;

    type_def
        .fields
        .iter()
        .find(|f| f.name == name && is_vector_field(f))
        .ok_or_else(|| {
            let declared = vector_field_names(type_def);
            // Distinguishing "no such field" from "not a vector field" would tell an
            // unauthenticated caller which fields exist; naming the *vector* fields
            // is the answer to the question actually asked.
            FraiseQLError::validation(format!(
                "`nearest.field` '{name}' is not a vector field on type '{}'; it declares {}",
                type_def.name,
                if declared.is_empty() {
                    "none".to_string()
                } else {
                    declared.join(", ")
                }
            ))
        })
}

/// The names of a type's vector fields, in declaration order.
fn vector_field_names(type_def: &crate::schema::TypeDefinition) -> Vec<&str> {
    type_def
        .fields
        .iter()
        .filter(|f| is_vector_field(f))
        .map(|f| f.name.as_str())
        .collect()
}

/// A field `nearest` can search: a vector type of either kind *carrying* the
/// config, since the dimensions and the metric both come from it.
const fn is_vector_field(field: &crate::schema::FieldDefinition) -> bool {
    field.field_type.is_searchable_vector() && field.vector_config.is_some()
}

/// Build a `WhereClause` for a single inject param, respecting `native_columns`.
pub fn inject_param_where_clause(
    col: &str,
    value: serde_json::Value,
    native_columns: &std::collections::HashMap<String, crate::schema::NativeColumn>,
) -> WhereClause {
    if let Some(native) = native_columns.get(col) {
        WhereClause::NativeField {
            // `native_columns` is keyed by the GraphQL-surface name (camelCase
            // under `naming_convention = "camelCase"`); the SQL column it was
            // resolved from is snake_case. Recase like the JSONB path below —
            // idempotent for as-authored snake_case names.
            column: crate::utils::to_snake_case(col),
            pg_cast: pg_type_to_cast(&native.pg_type).to_string(),
            operator: WhereOperator::Eq,
            value,
        }
    } else {
        WhereClause::Field {
            // Recase the JSONB key to snake_case so the predicate matches the stored
            // key (parity with the WHERE-input / mutation-input paths, #486/#456).
            // Idempotent for the common snake-from-config case.
            path: vec![crate::utils::to_snake_case(col)],
            operator: WhereOperator::Eq,
            value,
        }
    }
}

/// Convert PostgreSQL `information_schema.data_type` to a safe SQL cast suffix.
///
/// Returns an empty string for types that need no cast (e.g. `text`, `varchar`).
/// Normalise a database type name for use as the `pg_cast` hint in
/// `WhereClause::NativeField`.
///
/// The returned string is the **canonical PostgreSQL type name** (e.g. `"uuid"`,
/// `"int4"`, `"timestamp"`).  It is passed to `SqlDialect::cast_native_param`
/// which translates it into the dialect-appropriate cast expression:
/// - PostgreSQL: `$1::text::uuid`  (two-step to avoid binary wire-format mismatch)
/// - MySQL:      `CAST(? AS CHAR)`
/// - SQLite:     `CAST(? AS TEXT)`
/// - SQL Server: `CAST(@p1 AS UNIQUEIDENTIFIER)`
///
/// Returns `""` for text-like types that need no cast.
pub fn pg_type_to_cast(data_type: &str) -> &'static str {
    crate::runtime::native_columns::pg_type_to_cast(data_type)
}

/// Estimate the payload reduction percentage from projecting N fields.
///
/// Uses a simple heuristic: each projected field saves proportional space
/// relative to a baseline of 20 typical JSONB fields per row. Clamped to
/// [10, 90] so the hint is never misleadingly extreme.
pub fn compute_projection_reduction(projected_field_count: usize) -> u32 {
    // Baseline: assume a typical type has 20 fields.
    const BASELINE_FIELD_COUNT: usize = 20;
    let requested = projected_field_count.min(BASELINE_FIELD_COUNT);
    let saved = BASELINE_FIELD_COUNT.saturating_sub(requested);
    // saved / BASELINE * 100, clamped to [10, 90]
    #[allow(clippy::cast_possible_truncation)] // Reason: result is in 0..=100, fits u32
    let percent = ((saved * 100) / BASELINE_FIELD_COUNT) as u32;
    percent.clamp(10, 90)
}

/// Resolve the client's `where` argument into a [`WhereClause`], refusing one the
/// query does not accept (#1283).
///
/// This is the **only** reader of `arguments["where"]`. Every execution path had its
/// own copy of the same five lines — the two GraphQL regular runners, the direct read
/// behind the whole REST surface, `count_rows`, and the relay runner — each gating the
/// parse on `auto_params.has_where` and each answering `None` when the flag was off.
///
/// # Why the flag cannot mean "drop it"
///
/// `has_where` governs the **client-facing filter surface**: a project that turns it
/// off is saying *clients may not filter this query* (#1170). Answering `None` turns
/// that into *clients may ask, and be told nothing* — the request is accepted, the
/// filter is validated against the return type, and the read runs over the whole
/// relation under a `200`, with nothing in the body, the headers or the logs to say a
/// filter was ignored. On a bulk selection the same drop chooses the rows to mutate.
///
/// Refusing is also the answer the rest of the engine already gives. A GraphQL document
/// carrying `where` on such a query is refused by `validate_argument_names` (#1154),
/// because `graphql_arguments` omits the argument the flag turns off — so this error is
/// reachable only from a producer that builds a [`QueryMatch`] directly, which is every
/// REST path: the GET resolver, the three exports, the embedding sub-query and the bulk
/// row selection. That is why the message names REST spellings: they are the only ones
/// that can reach it.
///
/// [`QueryMatch`]: crate::runtime::QueryMatch
///
/// # Errors
///
/// Returns [`FraiseQLError::Validation`] when the argument is present and the query
/// declares `auto_params.has_where = false`, and when a present-and-accepted argument
/// does not parse as a `where` document. An accepted argument whose value is an explicit
/// `null` is no filter, as an absent one is (#1745).
pub fn client_where_argument(
    schema: &crate::schema::CompiledSchema,
    query_def: &crate::schema::QueryDefinition,
    arguments: &std::collections::HashMap<String, serde_json::Value>,
    rls_policy: Option<&dyn crate::security::RLSPolicy>,
    security_context: Option<&crate::security::SecurityContext>,
    suggestions: bool,
) -> Result<Option<WhereClause>> {
    // Absent is the common case, and the one that must stay free: with `has_where`
    // on by default, every list query would otherwise pay for a map it never reads.
    let Some(raw) = arguments.get("where") else {
        return Ok(None);
    };

    if !query_def.auto_params.has_where {
        return Err(FraiseQLError::Validation {
            message: format!(
                "Query '{}' does not accept a `where` argument (`where_clause = \
                 false`), so the filter in this request cannot be applied. Over REST \
                 that is a `?field=value`, `?field[op]=value`, `?filter=`, \
                 `?or=`/`?and=`/`?not=` or `?search=` parameter. The request is refused \
                 rather than answered with the whole unfiltered relation; enable \
                 `where_clause` on this query to filter it.",
                query_def.name
            ),
            path:    Some("where".to_string()),
        });
    }

    // An explicit `null` on a nullable argument is the argument's absence (GraphQL
    // §2.9.5). Only here, on the argument's own value: a `null` inside the filter stands
    // where a predicate is required, and the parser refuses it.
    if raw.is_null() {
        return Ok(None);
    }

    // A period flag is computed when a row is read, from the row's other keys; a filter on
    // one is refused by name.
    if let Some((owner, field, period)) =
        crate::runtime::period::filtered_flag(schema, &query_def.return_type, raw)
    {
        return Err(FraiseQLError::Validation {
            message: format!(
                "`{owner}.{field}` is a flag of period `{period}`, computed when a row is read; \
                 a `where` cannot filter on it. Filter on the period's dates instead."
            ),
            path:    Some(format!("where.{field}")),
        });
    }
    let types = super::query_projection::where_field_types_reading(
        schema,
        &query_def.return_type,
        &query_def.native_columns,
    )
    .with_suggestions(suggestions);
    let clause = WhereClause::from_graphql_json(raw, &types)?;
    // A field the caller may not read may not decide which rows come back (ruling AA 3).
    // Here, where every read path's client filter is parsed, so no path can skip it.
    super::super::support::security::refuse_unreadable_where(
        schema,
        &query_def.return_type,
        &clause,
        security_context,
    )?;
    // A related row the caller may not read is, to the filter, as absent as it is to the
    // response (ruling AH): every path through a row-gated relation reads its value
    // through that type's row predicate.
    let clause = super::query_nested::guard_relation_filters(
        schema,
        rls_policy,
        &query_def.return_type,
        &clause,
        security_context,
    )?;
    Ok(Some(clause))
}

/// Convert explicit query arguments (e.g. `id`, `slug`, `email`) into
/// WHERE equality conditions and AND them onto `existing`.
///
/// Arguments whose names match auto-wired parameters (`where`, `limit`,
/// `offset`, `orderBy`, `first`, `last`, `after`, `before`) are skipped —
/// they are handled separately by the auto-params system.
///
/// When an argument has a matching entry in `native_columns`, a
/// `WhereClause::NativeField` is emitted (enabling B-tree index lookup via
/// `WHERE col = $N::type`).  Otherwise a `WhereClause::Field` is emitted
/// (JSONB extraction: `WHERE data->>'col' = $N`).
///
/// The JSONB key is `snake_case`d with [`crate::utils::to_snake_case`] — the same
/// caser the WHERE-input and mutation-input paths use — so a camelCase argument
/// (`organizationId`) resolves to the stored key (`organization_id`) rather than a
/// never-matching `organizationId` key (#486, mirrors the #456 mutation fix).
pub fn combine_explicit_arg_where(
    existing: Option<WhereClause>,
    defined_args: &[crate::schema::ArgumentDefinition],
    provided_args: &std::collections::HashMap<String, serde_json::Value>,
    native_columns: &std::collections::HashMap<String, crate::schema::NativeColumn>,
) -> Option<WhereClause> {
    let explicit_conditions: Vec<WhereClause> = defined_args
        .iter()
        .filter(|arg| !AUTO_PARAM_NAMES.contains(&arg.name.as_str()))
        .filter_map(|arg| {
            provided_args.get(&arg.name).map(|value| {
                if let Some(native) = native_columns.get(&arg.name) {
                    WhereClause::NativeField {
                        // Same recasing as the JSONB branch below: the map key is
                        // the GraphQL argument name, not the SQL column name.
                        // `comments(postId: …)` must emit `WHERE post_id = …`,
                        // never `WHERE "postId" = …` (column does not exist).
                        column:   crate::utils::to_snake_case(&arg.name),
                        pg_cast:  pg_type_to_cast(&native.pg_type).to_string(),
                        operator: WhereOperator::Eq,
                        value:    value.clone(),
                    }
                } else {
                    WhereClause::Field {
                        // Recase the camelCase GraphQL arg name to the snake_case JSONB
                        // key so `orders(organizationId: "x")` builds
                        // `data->>'organization_id'` (matches) instead of
                        // `data->>'organizationId'` (always NULL → silent `[]`).
                        // Same caser as the WHERE-input path (#486, mirrors #456).
                        path:     vec![crate::utils::to_snake_case(&arg.name)],
                        operator: WhereOperator::Eq,
                        value:    value.clone(),
                    }
                }
            })
        })
        .collect();

    if explicit_conditions.is_empty() {
        return existing;
    }

    let mut all_conditions = Vec::new();
    if let Some(prev) = existing {
        all_conditions.push(prev);
    }
    all_conditions.extend(explicit_conditions);

    match all_conditions.len() {
        1 => Some(all_conditions.remove(0)),
        _ => Some(WhereClause::And(all_conditions)),
    }
}

/// Reject a pagination argument that exceeds the configured maximum page size.
///
/// Returns the value unchanged when it is within the ceiling, when no ceiling is
/// configured (`max` is `None`), or when no value was supplied. This is the
/// top-level row-count guard against unbounded pagination (#421): a client-supplied
/// `first`/`last`/`limit` is the one knob that sizes the DB result set and the
/// serialized response, so an arbitrarily large value is a denial-of-service lever.
///
/// # Errors
///
/// Returns [`FraiseQLError::Validation`] when `value > max`, naming the argument and
/// the ceiling.
/// Read a pagination argument as a row count, refusing anything that is not one
/// (#1197).
///
/// The predecessor of this function was `.get(name).and_then(|v| v.as_u64())
/// .and_then(|v| u32::try_from(v).ok())`, and every `None` it produced was
/// indistinguishable from *the client did not paginate*. So `limit: "2"`,
/// `limit: 2.5`, `limit: true`, `limit: -1` and `limit: 99999999999999` each
/// emitted no `LIMIT` clause at all and answered a request that asked for two
/// rows with the whole table, under `exit 0` and an empty `errors` array. That
/// is the one outcome a pagination bug must not have: a mistyped bound has to
/// fail **closed**, never widen.
///
/// Three inputs are legitimately "no bound", and stay so:
///
/// * the argument is absent — the query's compiled default applies;
/// * the argument is an explicit `null` — the auto-wired `limit`/`offset` are nullable, and null is
///   how a client says *no bound* on purpose;
/// * a declared variable was not supplied, which drops the argument before it reaches here (§ 6.1.2
///   leaves it absent).
///
/// [`crate::runtime::validate_argument_values`] rejects most of these
/// documents earlier and with a better diagnostic. This is the guard rather than
/// the diagnostic: it sits on the read itself, so a caller that reaches the
/// runtime by another route — REST embedding, a subscription, a hand-built
/// `QueryMatch` — cannot silently lose the bound either.
///
/// # Errors
///
/// Returns [`FraiseQLError::Validation`] naming the argument and the kind of
/// value received. The value itself is not quoted back.
pub fn coerce_pagination_arg(
    arg_name: &str,
    value: Option<&serde_json::Value>,
) -> Result<Option<u32>> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    if let Some(n) = value.as_u64() {
        if let Ok(v) = u32::try_from(n) {
            return Ok(Some(v));
        }
        return Err(FraiseQLError::Validation {
            message: format!(
                "`{arg_name}` {n} is larger than the maximum row count ({})",
                u32::MAX
            ),
            path:    Some(arg_name.to_string()),
        });
    }
    let received = match value {
        serde_json::Value::Number(n) if n.is_f64() => "a fractional number".to_string(),
        serde_json::Value::Number(_) => "a negative number".to_string(),
        serde_json::Value::String(_) => "a string".to_string(),
        serde_json::Value::Bool(_) => "a boolean".to_string(),
        serde_json::Value::Array(_) => "a list".to_string(),
        serde_json::Value::Object(_) | serde_json::Value::Null => "an object".to_string(),
    };
    Err(FraiseQLError::Validation {
        message: format!(
            "`{arg_name}` must be a non-negative Int, but received {received}. Refusing rather \
             than returning an unpaginated result."
        ),
        path:    Some(arg_name.to_string()),
    })
}

pub fn enforce_max_page_size(
    value: Option<u32>,
    max: Option<u32>,
    arg_name: &str,
) -> Result<Option<u32>> {
    if let (Some(v), Some(m)) = (value, max) {
        if v > m {
            return Err(FraiseQLError::Validation {
                message: format!("`{arg_name}` {v} exceeds the maximum page size of {m}"),
                path:    Some(arg_name.to_string()),
            });
        }
    }
    Ok(value)
}

/// Refuse an offset deeper than `[validation] max_offset` (#1306), before any statement.
///
/// The refusal names the path that pages at any depth: a relay connection, paged with
/// `first`/`after`, which a query gets by declaring `relay = true`.
///
/// # Errors
///
/// `FraiseQLError::Validation` when `value` exceeds `max`.
pub fn enforce_max_offset(
    value: Option<u32>,
    max: Option<u32>,
    arg_name: &str,
) -> Result<Option<u32>> {
    if let (Some(v), Some(m)) = (value, max) {
        if v > m {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "`{arg_name}` {v} exceeds this deployment's `max_offset` of {m}: an offset \
                     page reads every row before it, so pages this deep are refused. Page with a \
                     relay connection instead (`first`/`after`, which a query gets by \
                     declaring `relay = true`); it resumes from its cursor instead of counting \
                     rows."
                ),
                path:    Some(arg_name.to_string()),
            });
        }
    }
    Ok(value)
}

/// Give a paginated read the total order its query declares (#1303).
///
/// A `LIMIT`/`OFFSET` page is a slice of a *sequence*. A read with no `ORDER BY`
/// is not a sequence — PostgreSQL may return the same relation in a different
/// physical order for each page, so a client walking `?offset=` sees some rows
/// twice and never sees others, under `200`, with no error anywhere. #1287 closed
/// the half of that where the client ordered by something non-unique; this closes
/// the half where it ordered by nothing.
///
/// Composed here rather than inferred in the SQL layer, and travelling as a marked
/// clause in the ordering rather than as a second field on the request, for the
/// same reason `scope_where` (#1170) and the relevance ranking (#1284) do: it is
/// **server-composed**, and the argument map is the client's surface. The SQL layer
/// then applies exactly what it is given.
///
/// Three conditions, and every one of them is load-bearing:
///
/// * **The query declares an ordering.** `None` covers a query that does not paginate, and the one
///   whose author declared `pagination_order = "none"` to keep a self-ordering view's own `ORDER
///   BY`. Manufacturing one there would destroy the escape hatch the compiler's own warning
///   recommends.
/// * **The request is actually paged.** A read with neither `limit` nor `offset` returns the whole
///   filtered relation in one answer; it has no second page to overlap with, and sorting it would
///   be a cost with no beneficiary. This is what bounds the change to the 1.7–7.7× the gate
///   weighed.
/// * **The ordering does not already carry an identity** — asked through `orders_by_identity`, the
///   same predicate the renderer's tie-breaker uses, so a client that sorted by `id` itself does
///   not get a second copy.
///
/// A client's `orderBy` always wins: the declared identity is *appended*, never
/// substituted, so it can only break ties the client's own keys left.
#[must_use]
pub fn apply_pagination_order(
    order_by: Option<Vec<crate::backend::OrderByClause>>,
    query_def: &crate::schema::QueryDefinition,
    limit: Option<u32>,
    offset: Option<u32>,
) -> Option<Vec<crate::backend::OrderByClause>> {
    let Some(order) = query_def.pagination_order.as_ref() else {
        return order_by;
    };
    if limit.is_none() && offset.is_none() {
        return order_by;
    }
    let mut clauses = order_by.unwrap_or_default();
    if crate::backend::order_by::orders_by_identity(&clauses) {
        return Some(clauses);
    }
    clauses.push(match order {
        PaginationOrder::Identity => {
            crate::backend::OrderByClause::identity("id".to_string(), Some("id".to_string()))
        },
        PaginationOrder::Column(col) => {
            crate::backend::OrderByClause::identity(col.clone(), Some(col.clone()))
        },
    });
    Some(clauses)
}

/// The page a nested list reads: its own `limit` and `offset`, each held to the bound a
/// root read's is, and the default page when it writes no `limit`.
///
/// A nested list reads the same default page a root list does, so a document cannot
/// widen a read by moving the list one level down; and the arguments a client writes on
/// it are read, never accepted and dropped.
pub use crate::backend::ElementPage as NestedPage;

/// Whether `value` holds a variable reference at any depth.
fn contains_variable(value: &serde_json::Value) -> bool {
    crate::graphql::value_json::variable_name(value).is_some()
        || match value {
            serde_json::Value::Array(items) => items.iter().any(contains_variable),
            serde_json::Value::Object(map) => map.values().any(contains_variable),
            _ => false,
        }
}

/// Whether a `limit` or `offset` of `fields`, or of any field below them, is a variable.
fn page_reads_a_variable(fields: &[crate::graphql::FieldSelection]) -> bool {
    fields.iter().any(|field| {
        ["limit", "offset"].iter().any(|name| {
            field.arguments.get(name).is_some_and(|arg| {
                crate::graphql::value_json::decode(&arg.value_json)
                    .is_ok_and(|value| contains_variable(&value))
            })
        }) || page_reads_a_variable(&field.nested_fields)
    })
}

/// Reads the page of every nested list a document selects.
pub struct NestedPages {
    max_page_size: Option<u32>,
    max_offset:    Option<u32>,
    variables:     std::collections::HashMap<String, serde_json::Value>,
}

impl NestedPages {
    /// The pages a request reads under these bounds, its arguments' variables resolved
    /// from `variables`.
    #[must_use]
    pub fn new(
        max_page_size: Option<u32>,
        max_offset: Option<u32>,
        variables: Option<&serde_json::Value>,
    ) -> Self {
        let variables = variables
            .and_then(serde_json::Value::as_object)
            .map_or_else(std::collections::HashMap::new, |vars| {
                vars.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
            });
        Self {
            max_page_size,
            max_offset,
            variables,
        }
    }

    /// The page of a nested list that writes no page argument.
    #[must_use]
    pub const fn default_page(&self) -> NestedPage {
        NestedPage {
            limit:  self.max_page_size,
            offset: None,
        }
    }

    /// The page of a nested list written with `arguments`.
    ///
    /// # Errors
    ///
    /// [`FraiseQLError::Validation`] when its `limit` or `offset` is not a non-negative
    /// `Int`, or exceeds `max_page_size` or `max_offset`, as a root read's would.
    pub fn of(&self, arguments: &crate::graphql::types::Arguments) -> Result<NestedPage> {
        let (limit, offset) = (arguments.get("limit"), arguments.get("offset"));
        // Nothing written, nothing to refuse: the default page, as the reads below would
        // give it. Most lists write no page, and every field of a document is asked.
        if limit.is_none() && offset.is_none() {
            return Ok(self.default_page());
        }
        let value = |arg: Option<&crate::graphql::types::GraphQLArgument>| {
            arg.map(|arg| {
                crate::graphql::value_json::decode_resolved(&arg.value_json, &self.variables)
            })
            .transpose()
        };
        let limit = enforce_max_page_size(
            coerce_pagination_arg("limit", value(limit)?.as_ref())?,
            self.max_page_size,
            "limit",
        )?;
        let offset = enforce_max_offset(
            coerce_pagination_arg("offset", value(offset)?.as_ref())?,
            self.max_offset,
            "offset",
        )?;
        Ok(NestedPage {
            limit: limit.or(self.max_page_size),
            offset,
        })
    }

    /// Whether a `limit` or `offset` of `fields`, or of any field below them, is read from
    /// a variable: a page that differs per request.
    #[must_use]
    pub fn reads_a_variable(&self, fields: &[crate::graphql::FieldSelection]) -> bool {
        page_reads_a_variable(fields)
    }

    /// Check the page of `fields` and of every field below them, before any statement: a
    /// page the read would refuse is refused whichever path reads it.
    ///
    /// # Errors
    ///
    /// As [`of`](Self::of), for the first field that fails.
    pub fn check(&self, fields: &[crate::graphql::FieldSelection]) -> Result<()> {
        for field in fields {
            self.of(&field.arguments)?;
            self.check(&field.nested_fields)?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "query_params_tests.rs"]
mod query_params_tests;
