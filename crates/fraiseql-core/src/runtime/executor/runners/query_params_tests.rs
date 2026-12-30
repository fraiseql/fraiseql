//! Unit tests for query parameter helpers.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable

use std::collections::BTreeMap;

use super::*;

#[test]
fn enforce_max_page_size_allows_value_at_or_under_max() {
    assert_eq!(enforce_max_page_size(Some(1000), Some(1000), "limit").unwrap(), Some(1000));
    assert_eq!(enforce_max_page_size(Some(50), Some(1000), "first").unwrap(), Some(50));
}

#[test]
fn enforce_max_page_size_passes_through_when_no_max_configured() {
    // No ceiling → any value is allowed (opt-out).
    assert_eq!(enforce_max_page_size(Some(u32::MAX), None, "limit").unwrap(), Some(u32::MAX));
    // No value supplied → nothing to check.
    assert_eq!(enforce_max_page_size(None, Some(1000), "limit").unwrap(), None);
}

#[test]
fn enforce_max_page_size_rejects_value_over_max() {
    let err = enforce_max_page_size(Some(5_000_000), Some(1000), "first").unwrap_err();
    match err {
        crate::FraiseQLError::Validation { message, path } => {
            assert!(message.contains("first"), "message was: {message}");
            assert!(message.contains("5000000"), "message was: {message}");
            assert!(message.contains("1000"), "message was: {message}");
            assert_eq!(path.as_deref(), Some("first"));
        },
        other => panic!("expected Validation error, got {other:?}"),
    }
}

// ── #486: query-path camelCase → snake_case recasing ─────────────────────────

use std::collections::HashMap;

use crate::schema::{ArgumentDefinition, FieldType};

/// Build a one-argument explicit-arg WHERE clause and return the emitted JSONB path.
fn explicit_arg_path(arg_name: &str) -> Vec<String> {
    let args = [ArgumentDefinition::new(arg_name, FieldType::String)];
    let mut provided = HashMap::new();
    provided.insert(arg_name.to_string(), serde_json::json!("x"));
    let native = BTreeMap::new();
    let clause = combine_explicit_arg_where(None, &args, &provided, &native)
        .expect("single explicit arg yields a clause");
    match clause {
        WhereClause::Field { path, .. } => path,
        other => panic!("expected WhereClause::Field, got {other:?}"),
    }
}

#[test]
fn explicit_arg_multiword_camel_is_recased_to_snake() {
    // Multi-word camelCase args MUST become snake_case JSONB keys so the filter
    // matches the stored `data->>'organization_id'` instead of always-NULL
    // `data->>'organizationId'` (#486 silent-empty). Mirrors the #456 mutation fix.
    assert_eq!(explicit_arg_path("organizationId"), vec!["organization_id".to_string()]);
    assert_eq!(explicit_arg_path("machineStatus"), vec!["machine_status".to_string()]);
    // Acronym/digit parity with the canonical caser (`dns1Id` → `dns_1_id`).
    assert_eq!(explicit_arg_path("dns1Id"), vec!["dns_1_id".to_string()]);
}

#[test]
fn explicit_arg_single_word_is_unchanged() {
    // Single-token args must not be mangled by over-eager recasing.
    assert_eq!(explicit_arg_path("status"), vec!["status".to_string()]);
    assert_eq!(explicit_arg_path("url"), vec!["url".to_string()]);
}

#[test]
fn inject_param_recasing_is_idempotent_on_snake() {
    // Inject params arrive snake_case from config; recasing must be a no-op so the
    // class is closed once without disturbing the common case.
    let native = BTreeMap::new();
    let clause = inject_param_where_clause("tenant_id", serde_json::json!("t"), &native);
    match clause {
        WhereClause::Field { path, .. } => assert_eq!(path, vec!["tenant_id".to_string()]),
        other => panic!("expected WhereClause::Field, got {other:?}"),
    }
}

/// Extract the single JSONB field path from a `WhereClause`, unwrapping a
/// one-element `And`. Panics on any other shape.
fn single_field_path(clause: &WhereClause) -> Vec<String> {
    match clause {
        WhereClause::Field { path, .. } => path.clone(),
        WhereClause::And(inner) if inner.len() == 1 => single_field_path(&inner[0]),
        other => panic!("expected a single Field clause, got {other:?}"),
    }
}

/// **Six-surface parity canary (#486).** For one multi-word camel name, every
/// arg-shaped filter surface must resolve to the *identical* snake column. A
/// future filter surface that forgets to recase breaks this test.
///
/// Five surfaces are exercised here (all reachable from this module); the sixth,
/// `explain` (`build_where_from_variables` / `build_display_sql`), is a private
/// EXPLAIN-only path verified by its own sibling test in
/// `executor/support/explain.rs` — see `explain_recases_*`.
#[test]
fn camel_filter_recasing_is_identical_across_surfaces() {
    // `organizationId` → `organization_id` must hold on every arg-shaped surface.
    const SNAKE: &str = "organization_id";

    // 1. Explicit query argument.
    assert_eq!(
        explicit_arg_path("organizationId"),
        vec![SNAKE.to_string()],
        "explicit-arg surface"
    );

    // 2. WHERE-input object (the already-correct reference path).
    let where_input = WhereClause::from_graphql_json(
        &serde_json::json!({
            "organizationId": { "eq": "x" }
        }),
        &std::sync::Arc::default(),
    )
    .expect("where-input parses");
    assert_eq!(single_field_path(&where_input), vec![SNAKE.to_string()], "where-input surface");

    // 3 & 4. Aggregate `where` and `groupBy` on a declared dimension.
    let metadata = organization_fact_metadata();
    let native = HashMap::new();
    let agg = crate::runtime::AggregateQueryParser::parse(
        &serde_json::json!({
            "where": { "organizationId_eq": "x" },
            "groupBy": { "organizationId": true },
        }),
        &metadata,
        &native,
    )
    .expect("aggregate query parses");
    let agg_where = agg.where_clause.expect("aggregate where present");
    assert_eq!(
        single_field_path(&agg_where),
        vec![SNAKE.to_string()],
        "aggregate-where surface"
    );
    let dim = agg.group_by.iter().find_map(|g| match g {
        crate::compiler::aggregation::GroupBySelection::Dimension { path, alias } => {
            Some((path.clone(), alias.clone()))
        },
        _ => None,
    });
    let (dim_path, dim_alias) = dim.expect("groupBy dimension present");
    assert_eq!(dim_path, SNAKE, "aggregate-groupBy path surface");
    // The alias is the GraphQL response key (consumed verbatim by
    // AggregationProjector), so it keeps the camel surface name (#418/#410 rule).
    assert_eq!(dim_alias, "organizationId", "aggregate-groupBy alias keeps the surface name");

    // 5. Window `where`.
    let win = crate::runtime::WindowQueryParser::parse(
        &serde_json::json!({
            "where": { "organizationId_eq": "x" },
        }),
        &metadata,
    )
    .expect("window query parses");
    let win_where = win.where_clause.expect("window where present");
    assert_eq!(single_field_path(&win_where), vec![SNAKE.to_string()], "window-where surface");
}

/// Minimal fact-table metadata declaring `organization_id`: only a declared path is
/// readable, so the camelCase name reaches it through the declaration's casing match.
fn organization_fact_metadata() -> crate::compiler::fact_table::FactTableMetadata {
    serde_json::from_value(serde_json::json!({
        "table_name": "tf_x",
        "measures": [],
        "dimensions": { "name": "dimensions", "paths": [
            { "name": "organization_id", "json_path": "dimensions->>'organization_id'",
              "data_type": "text" }
        ] },
        "denormalized_filters": []
    }))
    .expect("valid empty fact-table metadata")
}

// ── Native-column path: camelCase arg → snake_case SQL column ────────────────

/// Build a one-argument explicit-arg WHERE clause whose arg resolves to a
/// native column, and return the emitted SQL column name.
fn explicit_native_arg_column(arg_name: &str) -> String {
    let args = [ArgumentDefinition::new(arg_name, FieldType::Id)];
    let mut provided = HashMap::new();
    provided.insert(arg_name.to_string(), serde_json::json!("x"));
    let mut native = BTreeMap::new();
    native.insert(arg_name.to_string(), crate::schema::NativeColumn::nullable("uuid"));
    let clause = combine_explicit_arg_where(None, &args, &provided, &native)
        .expect("single explicit arg yields a clause");
    match clause {
        WhereClause::NativeField { column, .. } => column,
        other => panic!("expected WhereClause::NativeField, got {other:?}"),
    }
}

#[test]
fn explicit_native_arg_multiword_camel_is_recased_to_snake_column() {
    // `native_columns` is keyed by the GraphQL argument name (camelCase under
    // `naming_convention = "camelCase"`), but the SQL column it resolved from is
    // snake_case (`post_id`). Emitting the key verbatim produces
    // `WHERE "postId" = …` → `column does not exist` → 500 on every filtered
    // query. The column name must be recased exactly like the JSONB path (#486).
    assert_eq!(explicit_native_arg_column("postId"), "post_id");
    assert_eq!(explicit_native_arg_column("authorId"), "author_id");
}

#[test]
fn explicit_native_arg_snake_is_unchanged() {
    // Idempotent for as-authored snake_case (`naming_convention = "preserve"`).
    assert_eq!(explicit_native_arg_column("post_id"), "post_id");
    assert_eq!(explicit_native_arg_column("status"), "status");
}

#[test]
fn inject_param_native_camel_is_recased_to_snake_column() {
    let mut native = BTreeMap::new();
    native.insert("tenantId".to_string(), crate::schema::NativeColumn::nullable("uuid"));
    let clause = inject_param_where_clause("tenantId", serde_json::json!("t"), &native);
    match clause {
        WhereClause::NativeField { column, .. } => assert_eq!(column, "tenant_id"),
        other => panic!("expected WhereClause::NativeField, got {other:?}"),
    }
}

// ── nearest similarity argument (#386) ──────────────────────────────────────

fn vector_schema() -> crate::schema::CompiledSchema {
    use crate::schema::{CompiledSchema, FieldDefinition, FieldType, TypeDefinition, VectorConfig};
    let mut schema = CompiledSchema::new();
    let mut doc = TypeDefinition::new("Doc", "v_doc");
    doc.fields = vec![
        FieldDefinition::new("id", FieldType::Int),
        FieldDefinition::new("embedding", FieldType::Vector)
            .with_vector_config(VectorConfig::new(3)),
    ];
    schema.types.push(doc);
    schema.build_indexes();
    schema
}

fn list_query_def() -> crate::schema::QueryDefinition {
    crate::schema::QueryDefinition::new("docs", "Doc")
        .returning_list()
        .with_sql_source("v_doc")
}

fn args(json: &serde_json::Value) -> std::collections::HashMap<String, serde_json::Value> {
    json.as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.clone())).collect()
}

#[test]
fn nearest_absent_is_none() {
    let got = nearest_order_and_limit(
        &args(&serde_json::json!({})),
        &vector_schema(),
        &list_query_def(),
        None,
    )
    .unwrap();
    assert!(got.is_none());
}

#[test]
fn nearest_lowers_to_vector_order_and_k() {
    let got = nearest_order_and_limit(
        &args(&serde_json::json!({"nearest": {"vector": [1.0, 0.0, 0.25], "k": 5}})),
        &vector_schema(),
        &list_query_def(),
        None,
    )
    .unwrap()
    .expect("plan");
    let (clause, k) = got;
    assert_eq!(k, 5);
    assert_eq!(clause.native_column.as_deref(), Some("\"embedding\""));
    let vector = clause.vector.expect("vector operand");
    assert_eq!(vector.operator, "<=>", "defaults to the field's declared cosine metric");
    assert_eq!(vector.query_vector, "[1,0,0.25]");
}

#[test]
fn nearest_metric_override_and_defaults() {
    let got = nearest_order_and_limit(
        &args(&serde_json::json!({"nearest": {"vector": [1, 2, 3], "k": 2, "metric": "l2"}})),
        &vector_schema(),
        &list_query_def(),
        None,
    )
    .unwrap()
    .expect("plan");
    assert_eq!(got.0.vector.unwrap().operator, "<->");
}

#[test]
fn nearest_dimension_mismatch_is_refused() {
    let err = nearest_order_and_limit(
        &args(&serde_json::json!({"nearest": {"vector": [1.0, 2.0], "k": 2}})),
        &vector_schema(),
        &list_query_def(),
        None,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("2 components") && err.contains("3 dimensions"), "got: {err}");
}

#[test]
fn nearest_conflicts_with_limit_and_order_by() {
    for (extra, needle) in [
        (serde_json::json!(3), "limit"),
        (serde_json::json!([{"field": "id", "direction": "ASC"}]), "orderBy"),
    ] {
        let mut a = args(&serde_json::json!({"nearest": {"vector": [1, 2, 3], "k": 2}}));
        a.insert(
            if needle == "limit" {
                "limit".into()
            } else {
                "orderBy".into()
            },
            extra,
        );
        let err = nearest_order_and_limit(&a, &vector_schema(), &list_query_def(), None)
            .unwrap_err()
            .to_string();
        assert!(err.contains(needle), "got: {err}");
    }
}

/// #1745: an explicit `null` is the argument's absence, so a `null` `limit` or `orderBy`
/// beside `nearest` is no conflict: there is no client value for `nearest` to discard.
#[test]
fn nearest_does_not_conflict_with_a_null_limit_or_order_by() {
    // Each alone: together, the first refusal would hide the second.
    for sibling in ["limit", "orderBy"] {
        let mut arguments = args(&serde_json::json!({"nearest": {"vector": [1, 2, 3], "k": 2}}));
        arguments.insert(sibling.into(), serde_json::Value::Null);

        let (_, k) = nearest_order_and_limit(&arguments, &vector_schema(), &list_query_def(), None)
            .unwrap_or_else(|e| panic!("a null `{sibling}` is an absent one: {e}"))
            .expect("and `nearest` still plans");

        assert_eq!(k, 2, "{sibling}");
    }
}

/// And `nearest: null` is no `nearest`, on any query that would refuse a search.
#[test]
fn a_null_nearest_is_no_nearest() {
    let arguments = args(&serde_json::json!({"nearest": null, "limit": 3}));

    let plan = nearest_order_and_limit(&arguments, &vector_schema(), &list_query_def(), None)
        .expect("`nearest: null` is not a malformed search");

    assert!(plan.is_none(), "it is no search at all");
}

#[test]
fn nearest_on_a_type_without_vector_fields_is_refused() {
    use crate::schema::{CompiledSchema, FieldDefinition, FieldType, TypeDefinition};
    let mut schema = CompiledSchema::new();
    let mut user = TypeDefinition::new("Doc", "v_doc");
    user.fields = vec![FieldDefinition::new("id", FieldType::Int)];
    schema.types.push(user);
    schema.build_indexes();
    let err = nearest_order_and_limit(
        &args(&serde_json::json!({"nearest": {"vector": [1], "k": 1}})),
        &schema,
        &list_query_def(),
        None,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("declares none"), "got: {err}");
}

#[test]
fn nearest_rejects_unknown_keys_zero_k_and_bad_metric() {
    let schema = vector_schema();
    let q = list_query_def();
    for (nearest, needle) in [
        (serde_json::json!({"vector": [1, 2, 3], "k": 2, "knn": true}), "unknown"),
        (serde_json::json!({"vector": [1, 2, 3], "k": 0}), "positive integer"),
        (
            serde_json::json!({"vector": [1, 2, 3], "k": 2, "metric": "manhattan"}),
            "manhattan",
        ),
        (serde_json::json!({"vector": [1, "x", 3], "k": 2}), "finite numbers"),
    ] {
        let err = nearest_order_and_limit(
            &args(&serde_json::json!({"nearest": nearest})),
            &schema,
            &q,
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains(needle), "expected '{needle}' in: {err}");
    }
}

// ── multi-field `nearest` (#959) ────────────────────────────────────────────

/// A type with two vector fields of different dimensions and metrics — the
/// ordinary shape once a row carries both a text and an image embedding.
fn two_vector_schema() -> crate::schema::CompiledSchema {
    use crate::schema::{
        CompiledSchema, DistanceMetric, FieldDefinition, FieldType, TypeDefinition, VectorConfig,
    };
    let mut schema = CompiledSchema::new();
    let mut doc = TypeDefinition::new("Doc", "v_doc");
    doc.fields = vec![
        FieldDefinition::new("id", FieldType::Int),
        FieldDefinition::new("textEmbedding", FieldType::Vector)
            .with_vector_config(VectorConfig::new(3)),
        FieldDefinition::new("imageEmbedding", FieldType::Vector).with_vector_config(
            VectorConfig {
                dimensions: 2,
                distance_metric: DistanceMetric::L2,
                ..VectorConfig::new(2)
            },
        ),
    ];
    schema.types.push(doc);
    schema.build_indexes();
    schema
}

/// `field:` selects which embedding to search, and the selected field's own
/// dimensions and default metric apply — not the first field's.
#[test]
fn nearest_field_selects_among_several_vector_fields() {
    let (clause, k) = nearest_order_and_limit(
        &args(&serde_json::json!({
            "nearest": {"vector": [0.5, 0.5], "k": 3, "field": "imageEmbedding"}
        })),
        &two_vector_schema(),
        &list_query_def(),
        None,
    )
    .unwrap()
    .expect("plan");

    assert_eq!(k, 3);
    assert_eq!(clause.native_column.as_deref(), Some("\"image_embedding\""));
    let vector = clause.vector.expect("vector operand");
    assert_eq!(
        vector.operator, "<->",
        "the selected field's declared metric applies, not the first field's"
    );
}

/// The selected field's dimensions are the ones checked. Validating against the
/// wrong field would accept a vector PostgreSQL then refuses — or worse, accept one
/// of the right length for a different embedding space.
#[test]
fn nearest_checks_the_selected_fields_dimensions() {
    let err = nearest_order_and_limit(
        &args(&serde_json::json!({
            "nearest": {"vector": [1.0, 2.0, 3.0], "k": 2, "field": "imageEmbedding"}
        })),
        &two_vector_schema(),
        &list_query_def(),
        None,
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("3 components") && err.contains("2 dimensions"),
        "the error must name the selected field's dimensions; got: {err}"
    );
}

/// Omitting `field:` on a type with several is ambiguous, and the refusal names the
/// candidates. Picking whichever the field order puts first would answer a question
/// about one embedding space with a search of another.
#[test]
fn nearest_without_a_field_on_a_multi_vector_type_is_refused() {
    let err = nearest_order_and_limit(
        &args(&serde_json::json!({"nearest": {"vector": [1.0, 2.0, 3.0], "k": 2}})),
        &two_vector_schema(),
        &list_query_def(),
        None,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("nearest.field"), "the refusal must name the way out; got: {err}");
    assert!(
        err.contains("textEmbedding") && err.contains("imageEmbedding"),
        "the refusal must name the candidates; got: {err}"
    );
}

/// `field:` stays optional where it is unambiguous.
#[test]
fn nearest_without_a_field_on_a_single_vector_type_still_works() {
    let got = nearest_order_and_limit(
        &args(&serde_json::json!({"nearest": {"vector": [1.0, 0.0, 0.25], "k": 5}})),
        &vector_schema(),
        &list_query_def(),
        None,
    )
    .unwrap();
    assert!(got.is_some());
}

/// Naming a field that is not a vector field is refused, and the refusal lists the
/// vector fields rather than confirming which non-vector names exist.
#[test]
fn nearest_field_naming_a_non_vector_field_is_refused() {
    let err = nearest_order_and_limit(
        &args(&serde_json::json!({
            "nearest": {"vector": [1.0, 2.0, 3.0], "k": 2, "field": "id"}
        })),
        &two_vector_schema(),
        &list_query_def(),
        None,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("is not a vector field"), "got: {err}");
    assert!(
        err.contains("textEmbedding"),
        "the refusal must name the real candidates; got: {err}"
    );
}

// ── binary (bit) vector `nearest` (#959) ────────────────────────────────────

/// A type carrying one float and one binary vector — the shape a row takes once
/// it stores both an embedding and its binary quantization.
fn bit_vector_schema() -> crate::schema::CompiledSchema {
    use crate::schema::{
        CompiledSchema, DistanceMetric, FieldDefinition, FieldType, TypeDefinition, VectorConfig,
    };
    let mut schema = CompiledSchema::new();
    let mut doc = TypeDefinition::new("Doc", "v_doc");
    doc.fields = vec![
        FieldDefinition::new("id", FieldType::Int),
        FieldDefinition::new("embedding", FieldType::Vector)
            .with_vector_config(VectorConfig::new(3)),
        FieldDefinition::bit_vector(
            "fingerprint",
            VectorConfig {
                distance_metric: DistanceMetric::Hamming,
                ..VectorConfig::binary(4)
            },
        ),
    ];
    schema.types.push(doc);
    schema.build_indexes();
    schema
}

#[test]
fn nearest_on_a_bit_vector_lowers_to_a_bit_literal_and_operator() {
    let (clause, k) = nearest_order_and_limit(
        &args(&serde_json::json!({
            "nearest": {"vector": "1011", "k": 5, "field": "fingerprint"}
        })),
        &bit_vector_schema(),
        &list_query_def(),
        None,
    )
    .unwrap()
    .expect("plan");

    assert_eq!(k, 5);
    assert_eq!(clause.native_column.as_deref(), Some("\"fingerprint\""));
    let vector = clause.vector.expect("vector operand");
    assert_eq!(vector.operator, "<~>", "defaults to the field's declared hamming metric");
    assert_eq!(vector.query_vector, "1011", "the literal is the bit string, with no brackets");
    assert_eq!(
        vector.kind,
        crate::backend::VectorOperandKind::Bit,
        "the kind is what makes the ORDER BY cast `::varbit` rather than `::vector`"
    );
}

#[test]
fn nearest_metric_override_selects_jaccard_on_a_bit_vector() {
    let (clause, _) = nearest_order_and_limit(
        &args(&serde_json::json!({
            "nearest": {"vector": "1011", "k": 2, "field": "fingerprint", "metric": "jaccard"}
        })),
        &bit_vector_schema(),
        &list_query_def(),
        None,
    )
    .unwrap()
    .expect("plan");
    assert_eq!(clause.vector.expect("vector operand").operator, "<%>");
}

/// A `bit(N)` cast pads a short operand and truncates a long one, both without
/// complaint, so this check is the only thing that stops a 2-bit query from
/// searching `1000` and reporting it as a match for `10`.
#[test]
fn nearest_bit_width_mismatch_is_refused() {
    let err = nearest_order_and_limit(
        &args(&serde_json::json!({
            "nearest": {"vector": "10", "k": 2, "field": "fingerprint"}
        })),
        &bit_vector_schema(),
        &list_query_def(),
        None,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("2 bits") && err.contains("4 dimensions"), "got: {err}");
}

#[test]
fn nearest_bit_operand_must_be_a_string_of_zeroes_and_ones() {
    let schema = bit_vector_schema();
    let q = list_query_def();
    for (operand, needle) in [
        (serde_json::json!([1, 0, 1, 1]), "not an array"),
        (serde_json::json!("1021"), "only '0' and '1'"),
    ] {
        let err = nearest_order_and_limit(
            &args(&serde_json::json!({
                "nearest": {"vector": operand, "k": 2, "field": "fingerprint"}
            })),
            &schema,
            &q,
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains(needle), "expected '{needle}' in: {err}");
    }
}

/// Neither metric family may be applied to the other kind of vector: pgvector
/// defines `<~>` over `bit` and `<=>` over `vector`, and nothing over the cross
/// pairing.
#[test]
fn a_metric_of_the_other_vector_kind_is_refused() {
    let schema = bit_vector_schema();
    let q = list_query_def();

    let err = nearest_order_and_limit(
        &args(&serde_json::json!({
            "nearest": {"vector": "1011", "k": 2, "field": "fingerprint", "metric": "cosine"}
        })),
        &schema,
        &q,
        None,
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("float vectors") && err.contains("hamming or jaccard"),
        "got: {err}"
    );

    let err = nearest_order_and_limit(
        &args(&serde_json::json!({
            "nearest": {"vector": [1, 2, 3], "k": 2, "field": "embedding", "metric": "hamming"}
        })),
        &schema,
        &q,
        None,
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("binary (bit) vectors") && err.contains("cosine, l2 or inner_product"),
        "got: {err}"
    );
}

// ── #1283: a client filter the query does not accept ─────────────────────────

/// A list query over `Row`, accepting a client `where` argument or not.
fn filterable(accepts: bool) -> crate::schema::QueryDefinition {
    let mut query = crate::schema::QueryDefinition::new("exports", "Row").returning_list();
    query.auto_params.has_where = accepts;
    query
}

/// The filter a REST `?label=row-42` becomes by the time it reaches the executor.
fn a_filter() -> HashMap<String, serde_json::Value> {
    let mut arguments = HashMap::new();
    arguments.insert("where".to_string(), serde_json::json!({ "label": { "eq": "row-42" } }));
    arguments
}

/// The accepted case still parses, so the refusal below is about the flag and not
/// about the argument's shape.
#[test]
fn a_filter_a_query_accepts_is_parsed() {
    let clause = client_where_argument(
        &crate::schema::CompiledSchema::new(),
        &filterable(true),
        &a_filter(),
        None,
        None,
        true,
    )
    .expect("an accepted `where` argument parses")
    .expect("and yields a clause");
    assert_eq!(single_field_path(&clause), vec!["label".to_string()]);
}

/// The defect: `has_where = false` used to answer `None` here, and the read ran over
/// the whole relation under a `200`.
#[test]
fn a_filter_a_query_does_not_accept_is_refused_not_dropped() {
    let err = client_where_argument(
        &crate::schema::CompiledSchema::new(),
        &filterable(false),
        &a_filter(),
        None,
        None,
        true,
    )
    .expect_err("a filter that cannot be applied is refused");

    match err {
        crate::FraiseQLError::Validation { message, path } => {
            assert!(
                message.contains("exports"),
                "the refusal names the query whose configuration refuses it: {message}"
            );
            assert!(
                message.contains("where_clause = false"),
                "and the setting that produced it, which is the operator's fix: {message}"
            );
            assert_eq!(path.as_deref(), Some("where"));
        },
        other => panic!("expected Validation, got {other:?}"),
    }
}

/// A request that carries no filter is unaffected on either setting — the flag is not
/// a gate on reading the query, only on filtering it.
#[test]
fn no_filter_is_accepted_whatever_the_flag_says() {
    let schema = crate::schema::CompiledSchema::new();
    let empty = HashMap::new();
    for accepts in [true, false] {
        assert!(
            client_where_argument(&schema, &filterable(accepts), &empty, None, None, true)
                .expect("no filter, nothing to refuse")
                .is_none(),
            "has_where = {accepts}"
        );
    }
}

// ── #1745: an explicit `null` filter ─────────────────────────────────────────

/// The arguments of a request that wrote `where: <value>`.
fn a_where_of(value: serde_json::Value) -> HashMap<String, serde_json::Value> {
    HashMap::from([("where".to_string(), value)])
}

/// GraphQL reads an explicit `null` on a nullable argument as no value: `where: null`,
/// written inline or passed as a variable, is the request without a `where`.
#[test]
fn an_explicit_null_filter_reads_as_no_filter() {
    let clause = client_where_argument(
        &crate::schema::CompiledSchema::new(),
        &filterable(true),
        &a_where_of(serde_json::Value::Null),
        None,
        None,
        true,
    )
    .expect("`where: null` is not a malformed filter");
    assert!(clause.is_none(), "it is no filter at all: {clause:?}");
}

/// A query that publishes no `where` argument refuses the argument itself, whatever it
/// carries: the `null` reading applies to an argument the query accepts.
#[test]
fn an_explicit_null_filter_is_refused_where_the_query_accepts_no_filter() {
    let err = client_where_argument(
        &crate::schema::CompiledSchema::new(),
        &filterable(false),
        &a_where_of(serde_json::Value::Null),
        None,
        None,
        true,
    )
    .expect_err("the argument is not one this query accepts");
    assert!(err.to_string().contains("where_clause = false"), "{err}");
}

/// Only the argument's own value reads as absent. A `null` inside the filter stands where a
/// predicate is required, so it is refused: reading it as "no predicate" would widen the
/// rows a request written to narrow them returns.
#[test]
fn a_null_inside_a_filter_is_still_refused() {
    for filter in [
        serde_json::json!({ "_and": [null] }),
        serde_json::json!({ "_or": [null] }),
        serde_json::json!({ "_not": null }),
        serde_json::json!({ "_and": [{ "label": { "eq": "row-42" } }, null] }),
    ] {
        let result = client_where_argument(
            &crate::schema::CompiledSchema::new(),
            &filterable(true),
            &a_where_of(filter.clone()),
            None,
            None,
            true,
        );
        assert!(result.is_err(), "{filter} was read as {result:?}");
    }
}

/// And only `null` does: any other value that is not an object is a malformed filter.
#[test]
fn a_filter_that_is_neither_null_nor_an_object_is_refused() {
    for filter in [
        serde_json::json!("label"),
        serde_json::json!([]),
        serde_json::json!(0),
        serde_json::json!(false),
    ] {
        let err = client_where_argument(
            &crate::schema::CompiledSchema::new(),
            &filterable(true),
            &a_where_of(filter.clone()),
            None,
            None,
            true,
        )
        .expect_err("a malformed filter is refused");
        assert!(err.to_string().contains("must be a JSON object"), "{filter}: {err}");
    }
}

/// Ruling AA 3: ranking by similarity to a vector field is a reference to it. A vector the
/// caller may not read — here scoped, and no principal holds a scope — may not order rows.
#[test]
fn nearest_refuses_a_vector_field_the_caller_may_not_read() {
    let mut schema = vector_schema();
    let doc = schema.types.iter_mut().find(|t| t.name == "Doc").unwrap();
    let embedding = doc.fields.iter_mut().find(|f| f.name == "embedding").unwrap();
    embedding.requires_scope = Some("read:embedding".to_string());
    schema.security = Some(crate::schema::SecurityConfig::default());
    schema.build_indexes();

    let err = nearest_order_and_limit(
        &args(&serde_json::json!({"nearest": {"vector": [1.0, 0.0, 0.25], "k": 5}})),
        &schema,
        &list_query_def(),
        None,
    )
    .expect_err("a scoped vector must not rank rows for a caller without the scope");
    assert!(matches!(err, crate::FraiseQLError::Authorization { .. }), "{err:?}");
}
