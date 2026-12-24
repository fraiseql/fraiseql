#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

use serde_json::json;

use super::GenericWhereGenerator;
use crate::{
    dialect::PostgresDialect,
    where_clause::{WhereClause, WhereOperator},
    where_generator::HierarchyContext,
};

fn field(path: &str, op: WhereOperator, val: serde_json::Value) -> WhereClause {
    WhereClause::Field {
        path:     vec![path.to_string()],
        operator: op,
        value:    val,
    }
}

// ── Core comparison / logical operators ──────────────────────────

#[test]
fn generic_eq_postgres() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = field("email", WhereOperator::Eq, json!("alice@example.com"));
    let (sql, params) = gen.generate(&clause).unwrap();
    assert_eq!(sql, "data->>'email' = $1");
    assert_eq!(params, vec![json!("alice@example.com")]);
}

#[test]
fn generic_and_postgres() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = WhereClause::And(vec![
        field("status", WhereOperator::Eq, json!("active")),
        field("age", WhereOperator::Gte, json!(18)),
    ]);
    let (sql, params) = gen.generate(&clause).unwrap();
    assert!(sql.starts_with("(data->>'status' = $1 AND"));
    assert_eq!(params.len(), 2);
}

#[test]
fn generic_empty_and_returns_true() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = WhereClause::And(vec![]);
    let (sql, params) = gen.generate(&clause).unwrap();
    assert_eq!(sql, "TRUE");
    assert!(params.is_empty(), "{params:?}");
}

#[test]
fn generic_empty_or_returns_false() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = WhereClause::Or(vec![]);
    let (sql, params) = gen.generate(&clause).unwrap();
    assert_eq!(sql, "FALSE");
    assert!(params.is_empty(), "{params:?}");
}

#[test]
fn generic_not_postgres() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = WhereClause::Not(Box::new(field("deleted", WhereOperator::Eq, json!(true))));
    let (sql, _) = gen.generate(&clause).unwrap();
    assert!(sql.starts_with("NOT ("));
}

#[test]
fn generate_resets_counter() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = field("x", WhereOperator::Eq, json!(1));
    let (sql1, _) = gen.generate(&clause).unwrap();
    let (sql2, _) = gen.generate(&clause).unwrap();
    assert_eq!(sql1, sql2);
    // Both must reference $1, not $1 then $2
    assert!(sql1.contains("$1"));
    assert!(!sql1.contains("$2"));
}

#[test]
fn generate_with_param_offset() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = field("email", WhereOperator::Eq, json!("a@b.com"));
    let (sql, _) = gen.generate_with_param_offset(&clause, 2).unwrap();
    assert!(sql.contains("$3"), "Expected $3 (offset 2 + 1), got: {sql}");
}

// ── String operators ─────────────────────────────────────────────

#[test]
fn generic_icontains_postgres() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = field("email", WhereOperator::Icontains, json!("example.com"));
    let (sql, params) = gen.generate(&clause).unwrap();
    assert_eq!(sql, "data->>'email' ILIKE '%' || $1 || '%'");
    assert_eq!(params, vec![json!("example.com")]);
}

#[test]
fn generic_startswith_postgres() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = field("name", WhereOperator::Startswith, json!("Al"));
    let (sql, params) = gen.generate(&clause).unwrap();
    assert_eq!(sql, "data->>'name' LIKE $1 || '%'");
    assert_eq!(params, vec![json!("Al")]);
}

#[test]
fn generic_endswith_postgres() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = field("name", WhereOperator::Endswith, json!("son"));
    let (sql, params) = gen.generate(&clause).unwrap();
    assert_eq!(sql, "data->>'name' LIKE '%' || $1");
    assert_eq!(params, vec![json!("son")]);
}

// ── Array / IN operators ────────────────────────────────────────

#[test]
fn generic_in_postgres() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = field("status", WhereOperator::In, json!(["active", "pending"]));
    let (sql, params) = gen.generate(&clause).unwrap();
    assert_eq!(sql, "data->>'status' IN ($1, $2)");
    assert_eq!(params.len(), 2);
}

#[test]
fn generic_in_empty_returns_false() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = field("status", WhereOperator::In, json!([]));
    let (sql, params) = gen.generate(&clause).unwrap();
    assert_eq!(sql, "FALSE");
    assert!(params.is_empty(), "{params:?}");
}

#[test]
fn generic_nin_empty_is_true_on_a_present_value_only() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = field("status", WhereOperator::Nin, json!([]));
    let (sql, params) = gen.generate(&clause).unwrap();
    assert_eq!(sql, "CASE WHEN (data->>'status') IS NULL THEN NULL ELSE TRUE END");
    assert!(params.is_empty(), "{params:?}");
}

/// An empty `in` or `nin` list on a field read from its native column means what it means
/// on the document key: `in: []` matches no row, and `nin: []` every row whose column is
/// not null. SQL has no empty `IN ()`.
#[test]
fn an_empty_membership_list_on_a_native_column_writes_no_empty_in() {
    use std::sync::Arc;

    use crate::{types::sql_hints::ScalarFieldType, where_clause::FieldTypeMap};
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let on_column = Arc::new(
        FieldTypeMap::from_pairs([("priority", ScalarFieldType::Integer)])
            .with_columns([("priority".to_string(), "priority".to_string())]),
    );
    let typed = |op, val| field("priority", op, val).typed(Arc::clone(&on_column));
    let (sql, _) = gen.generate(&typed(WhereOperator::In, json!([1]))).unwrap();
    assert!(sql.starts_with("\"priority\" IN ("), "the native column path: {sql}");
    for (op, expected) in [
        (WhereOperator::In, "FALSE"),
        (WhereOperator::Nin, "CASE WHEN (\"priority\") IS NULL THEN NULL ELSE TRUE END"),
    ] {
        let (sql, params) = gen.generate(&typed(op, json!([]))).unwrap();
        assert_eq!(sql, expected);
        assert!(params.is_empty(), "{params:?}");
    }
}

// ── Security: no value interpolation ─────────────────────────────────────

#[test]
fn no_value_in_sql_string() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let injection = "'; DROP TABLE users; --";
    let clause = field("email", WhereOperator::Eq, json!(injection));
    let (sql, params) = gen.generate(&clause).unwrap();
    assert!(!sql.contains(injection), "Value must not appear in SQL: {sql}");
    assert_eq!(params[0], json!(injection));
}

// ── PG-only: Vector operators ─────────────────────────────────────────────

#[test]
fn generic_pg_cosine_distance_threshold_predicate_exact_sql() {
    // #386: exact-SQL assertion, deliberately not `contains` — the previous
    // `contains("<=>")` test could not see that the emission was a non-boolean
    // expression over a mis-parenthesised cast with a jsonb-bound operand.
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = field(
        "embedding",
        WhereOperator::CosineDistance,
        json!({"vector": [0.1, 0.2], "threshold": 0.5}),
    );
    let (sql, params) = gen.generate(&clause).unwrap();
    assert_eq!(
        sql, "((data->>'embedding')::vector <=> $1::text::vector) <= $2::text::float8",
        "the predicate must be boolean, the cast parenthesised, the vector parameterised"
    );
    assert_eq!(params[0], json!("[0.1,0.2]"), "query vector binds as a text literal");
    assert_eq!(params[1], json!(0.5));
}

#[test]
fn generic_pg_inner_product_negates_the_bound_threshold() {
    // pgvector's `<#>` returns the NEGATED inner product; `threshold` is the
    // minimum raw inner product, so the bound value is negated and the
    // comparison stays `<=`.
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = field(
        "embedding",
        WhereOperator::InnerProduct,
        json!({"vector": [1.0, 0.0], "threshold": 0.8}),
    );
    let (sql, params) = gen.generate(&clause).unwrap();
    assert_eq!(sql, "((data->>'embedding')::vector <#> $1::text::vector) <= $2::text::float8");
    assert_eq!(params[1], json!(-0.8));
}

#[test]
fn generic_pg_vector_operator_refuses_the_old_bare_array_shape() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = field("embedding", WhereOperator::L2Distance, json!([0.1, 0.2]));
    let err = gen.generate(&clause).unwrap_err().to_string();
    assert!(
        err.contains("threshold"),
        "the refusal must teach the {{vector, threshold}} shape: {err}"
    );
}

#[test]
fn generic_pg_binary_vector_threshold_predicates_exact_sql() {
    // #959: `varbit`, not `bit`. `'1011'::bit` is `bit(1)`, so the length-less
    // cast would compare one bit per side and answer 0 for every row starting
    // the same way — a wrong answer, not an error.
    let gen = GenericWhereGenerator::new(PostgresDialect);
    for (op, sql_op) in [
        (WhereOperator::HammingDistance, "<~>"),
        (WhereOperator::JaccardDistance, "<%>"),
    ] {
        let clause = field("fingerprint", op, json!({"vector": "1011", "threshold": 2.0}));
        let (sql, params) = gen.generate(&clause).unwrap();
        assert_eq!(
            sql,
            format!(
                "((data->>'fingerprint')::varbit {sql_op} $1::text::varbit) <= \
                 $2::text::float8"
            )
        );
        assert_eq!(params[0], json!("1011"), "the query bits bind as a text literal");
        assert_eq!(params[1], json!(2.0));
    }
}

#[test]
fn generic_pg_binary_vector_operand_rejects_non_bit_characters() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    for operand in [
        json!({"vector": "10x1", "threshold": 1.0}),
        json!({"vector": "", "threshold": 1.0}),
        json!({"vector": [1, 0, 1], "threshold": 1.0}),
    ] {
        let clause = field("fingerprint", WhereOperator::HammingDistance, operand.clone());
        let err = gen.generate(&clause).unwrap_err().to_string();
        assert!(
            err.contains("'0' and '1'") || err.contains("binary vector operators take"),
            "expected a shape refusal for {operand}: {err}"
        );
    }
}

#[test]
fn generic_pg_vector_operand_rejects_non_numeric_components() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = field(
        "embedding",
        WhereOperator::CosineDistance,
        json!({"vector": [0.1, "0.2); DROP TABLE x;--"], "threshold": 0.5}),
    );
    let err = gen.generate(&clause).unwrap_err().to_string();
    assert!(err.contains("finite numbers"), "got: {err}");
}

#[test]
fn generic_pg_network_ipv4() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = field("ip", WhereOperator::IsIPv4, json!(true));
    let (sql, _) = gen.generate(&clause).unwrap();
    assert!(sql.contains("family("), "Expected family() call, got: {sql}");
    assert!(sql.contains("= 4"), "Expected = 4, got: {sql}");
}

#[test]
fn generic_pg_ltree_ancestor_of() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = field("path", WhereOperator::AncestorOf, json!("europe.france"));
    let (sql, params) = gen.generate(&clause).unwrap();
    assert!(sql.contains("@>") && sql.contains("ltree"), "Got: {sql}");
    assert_eq!(params.len(), 1);
}

#[test]
fn escape_like_literal_escapes_percent_and_underscore() {
    assert_eq!(super::escape_like_literal("50%"), "50\\%");
    assert_eq!(super::escape_like_literal("user_name"), "user\\_name");
    assert_eq!(super::escape_like_literal("a%b_c\\d"), "a\\%b\\_c\\\\d");
    assert_eq!(super::escape_like_literal("plain"), "plain");
}

#[test]
fn contains_escapes_like_metacharacters() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = field("name", WhereOperator::Contains, json!("50%off"));
    let (_sql, params) = gen.generate(&clause).unwrap();
    // The param value must have % escaped so it's treated as a literal.
    assert_eq!(params[0], json!("50\\%off"));
}

#[test]
fn startswith_escapes_like_metacharacters() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = field("name", WhereOperator::Startswith, json!("user_"));
    let (_sql, params) = gen.generate(&clause).unwrap();
    assert_eq!(params[0], json!("user\\_"));
}

#[test]
fn endswith_escapes_like_metacharacters() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = field("name", WhereOperator::Endswith, json!("100%"));
    let (_sql, params) = gen.generate(&clause).unwrap();
    assert_eq!(params[0], json!("100\\%"));
}

// ── Regex complexity guard (C5 fix verification) ──────────────────

#[test]
fn regex_rejects_nested_quantifiers() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = field("name", WhereOperator::Regex, json!("(a+)+$"));
    let err = gen.generate(&clause).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("nested quantifiers"), "Got: {msg}");
}

#[test]
fn regex_rejects_star_star_pattern() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = field("name", WhereOperator::Regex, json!("(x*)*"));
    let err = gen.generate(&clause).unwrap_err();
    assert!(err.to_string().contains("nested quantifiers"));
}

#[test]
fn regex_rejects_too_long_pattern() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let long_pattern = "a".repeat(1_001);
    let clause = field("name", WhereOperator::Regex, json!(long_pattern));
    let err = gen.generate(&clause).unwrap_err();
    assert!(err.to_string().contains("maximum length"));
}

#[test]
fn regex_allows_safe_patterns() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = field("name", WhereOperator::Regex, json!("^[a-z]+$"));
    assert!(gen.generate(&clause).is_ok());
}

#[test]
fn iregex_also_validates_pattern() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = field("name", WhereOperator::Iregex, json!("(a+)+"));
    assert!(gen.generate(&clause).is_err());
}

// --- Issue #250: HierarchyContext ---

#[test]
fn hierarchy_context_none_is_backward_compatible() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = field("email", WhereOperator::Eq, json!("test@example.com"));
    let (sql, _) = gen.generate(&clause).unwrap();
    assert!(sql.contains("= $1"));
}

#[test]
fn hierarchy_context_can_be_constructed() {
    let ctx = HierarchyContext {
        table:       "tb_category".to_string(),
        path_column: "category_path".to_string(),
        fk_column:   None,
    };
    assert_eq!(ctx.table, "tb_category");
    assert_eq!(ctx.path_column, "category_path");
    assert!(ctx.fk_column.is_none());
}

#[test]
fn hierarchy_context_cross_table() {
    let ctx = HierarchyContext {
        table:       "tb_location".to_string(),
        path_column: "location_path".to_string(),
        fk_column:   Some("fk_location".to_string()),
    };
    assert_eq!(ctx.fk_column, Some("fk_location".to_string()));
}

// --- Issue #250: descendantOfId / ancestorOfId SQL generation ---

#[test]
fn descendant_of_id_self_referencing() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let ctx = HierarchyContext {
        table:       "tb_category".to_string(),
        path_column: "category_path".to_string(),
        fk_column:   None,
    };
    let clause = field(
        "category_path",
        WhereOperator::DescendantOfId,
        json!("550e8400-e29b-41d4-a716-446655440000"),
    );
    let (sql, params) = gen
        .generate(&WhereClause::InHierarchy {
            context: ctx,
            inner:   Box::new(clause),
        })
        .unwrap();
    assert_eq!(
        sql,
        "(data->>'category_path')::ltree <@ (SELECT \"category_path\" FROM \"tb_category\" WHERE \"id\" = $1::text::uuid)"
    );
    assert_eq!(params, vec![json!("550e8400-e29b-41d4-a716-446655440000")]);
}

#[test]
fn ancestor_of_id_self_referencing() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let ctx = HierarchyContext {
        table:       "tb_category".to_string(),
        path_column: "category_path".to_string(),
        fk_column:   None,
    };
    let clause = field(
        "category_path",
        WhereOperator::AncestorOfId,
        json!("550e8400-e29b-41d4-a716-446655440000"),
    );
    let (sql, params) = gen
        .generate(&WhereClause::InHierarchy {
            context: ctx,
            inner:   Box::new(clause),
        })
        .unwrap();
    assert_eq!(
        sql,
        "(data->>'category_path')::ltree @> (SELECT \"category_path\" FROM \"tb_category\" WHERE \"id\" = $1::text::uuid)"
    );
    assert_eq!(params, vec![json!("550e8400-e29b-41d4-a716-446655440000")]);
}

#[test]
fn descendant_of_id_cross_table() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let ctx = HierarchyContext {
        table:       "tb_location".to_string(),
        path_column: "location_path".to_string(),
        fk_column:   Some("fk_location".to_string()),
    };
    let clause = field(
        "location",
        WhereOperator::DescendantOfId,
        json!("550e8400-e29b-41d4-a716-446655440000"),
    );
    let (sql, params) = gen
        .generate(&WhereClause::InHierarchy {
            context: ctx,
            inner:   Box::new(clause),
        })
        .unwrap();
    assert_eq!(
        sql,
        "\"fk_location\" IN (SELECT \"id\" FROM \"tb_location\" WHERE \"location_path\" <@ (SELECT \"location_path\" FROM \"tb_location\" WHERE \"id\" = $1::text::uuid))"
    );
    assert_eq!(params, vec![json!("550e8400-e29b-41d4-a716-446655440000")]);
}

#[test]
fn ancestor_of_id_cross_table() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let ctx = HierarchyContext {
        table:       "tb_location".to_string(),
        path_column: "location_path".to_string(),
        fk_column:   Some("fk_location".to_string()),
    };
    let clause = field(
        "location",
        WhereOperator::AncestorOfId,
        json!("550e8400-e29b-41d4-a716-446655440000"),
    );
    let (sql, params) = gen
        .generate(&WhereClause::InHierarchy {
            context: ctx,
            inner:   Box::new(clause),
        })
        .unwrap();
    assert_eq!(
        sql,
        "\"fk_location\" IN (SELECT \"id\" FROM \"tb_location\" WHERE \"location_path\" @> (SELECT \"location_path\" FROM \"tb_location\" WHERE \"id\" = $1::text::uuid))"
    );
    assert_eq!(params, vec![json!("550e8400-e29b-41d4-a716-446655440000")]);
}

#[test]
fn descendant_of_id_without_hierarchy_ctx_errors() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = field("category_path", WhereOperator::DescendantOfId, json!("some-id"));
    // Without hierarchy context, should fail
    let result = gen.generate(&clause);
    assert!(result.is_err());
}

#[test]
fn ltree_id_subquery_escapes_adversarial_identifiers() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let ctx = HierarchyContext {
        table:       r#"evil"table"#.to_string(),
        path_column: r#"evil"col"#.to_string(),
        fk_column:   None,
    };
    let clause = field("category_path", WhereOperator::DescendantOfId, json!("some-id"));
    let (sql, _) = gen
        .generate(&WhereClause::InHierarchy {
            context: ctx,
            inner:   Box::new(clause),
        })
        .unwrap();
    assert!(
        sql.contains(r#""evil""table""#),
        "Table name should have doubled quotes, got: {sql}"
    );
    assert!(
        sql.contains(r#""evil""col""#),
        "Column name should have doubled quotes, got: {sql}"
    );
}

// ── #870.2: every INET operator honours its boolean argument ────────────────
//
// `IsPrivate`, `IsLoopback`, `IsMulticast`, `IsLinkLocal`, `IsDocumentation`
// and `IsCarrierGrade` all read `value.as_bool()` and dispatch to a negated
// check name. `IsIPv4`/`IsIPv6` did not, so `is_ipv4: false` — a request to
// EXCLUDE IPv4 — returned exactly the IPv4 rows.

/// Drives every INET operator with `false` and requires the emitted SQL to
/// negate. Asserting the shared helper would prove nothing about the arms: the
/// defect was in the dispatch, not in `inet_check_sql`.
#[test]
fn every_inet_operator_negates_when_the_value_is_false() {
    for op in [
        WhereOperator::IsIPv4,
        WhereOperator::IsIPv6,
        WhereOperator::IsPrivate,
        WhereOperator::IsLoopback,
        WhereOperator::IsMulticast,
        WhereOperator::IsLinkLocal,
        WhereOperator::IsDocumentation,
        WhereOperator::IsCarrierGrade,
    ] {
        let gen = GenericWhereGenerator::new(PostgresDialect);
        let clause = field("ip_address", op.clone(), json!(false));
        let generated = gen.generate(&clause);
        assert!(generated.is_ok(), "{op:?} with value=false must generate SQL: {generated:?}");
        let (sql, _params) = generated.unwrap();
        assert!(
            sql.contains("NOT ") || sql.contains("<> 4") || sql.contains("<> 6"),
            "{op:?} with value=false must emit a negated check, got: {sql}"
        );
    }
}

/// Counterweight: `true` must NOT negate, or the fix would invert every filter.
#[test]
fn every_inet_operator_is_positive_when_the_value_is_true() {
    for op in [
        WhereOperator::IsIPv4,
        WhereOperator::IsIPv6,
        WhereOperator::IsPrivate,
        WhereOperator::IsLoopback,
        WhereOperator::IsMulticast,
        WhereOperator::IsLinkLocal,
        WhereOperator::IsDocumentation,
        WhereOperator::IsCarrierGrade,
    ] {
        let gen = GenericWhereGenerator::new(PostgresDialect);
        let clause = field("ip_address", op.clone(), json!(true));
        let generated = gen.generate(&clause);
        assert!(generated.is_ok(), "{op:?} with value=true must generate SQL: {generated:?}");
        let (sql, _params) = generated.unwrap();
        assert!(
            !sql.contains("NOT "),
            "{op:?} with value=true must emit a positive check, got: {sql}"
        );
    }
}

/// `is_ipv4: false` and `is_ipv6: true` must not render the same SQL — the
/// pre-fix code made "exclude IPv4" and "only IPv6" indistinguishable from
/// "only IPv4".
#[test]
fn not_ipv4_is_distinct_from_ipv4() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let (positive, _) =
        gen.generate(&field("ip_address", WhereOperator::IsIPv4, json!(true))).unwrap();
    let (negative, _) =
        gen.generate(&field("ip_address", WhereOperator::IsIPv4, json!(false))).unwrap();
    assert_ne!(positive, negative, "is_ipv4:true and is_ipv4:false must differ");
}

// ── #1117: which operand a vector predicate reads ────────────────────────────
//
// The tests above assert the JSONB form and pass NO type information, which is
// the fallback these tests are the other half of. Both halves matter: a change
// that made every vector predicate read a column would break an embedder with
// no schema, and one that made none of them do it is the defect.

/// The cast map a compiled schema produces for a type with one vector field.
fn vector_typed(clause: WhereClause) -> WhereClause {
    use std::sync::Arc;

    use crate::{types::sql_hints::ScalarFieldType, where_clause::FieldTypeMap};
    clause.typed(Arc::new(FieldTypeMap::from_pairs([
        ("embedding", ScalarFieldType::Vector),
        ("fingerprint", ScalarFieldType::Vector),
        ("terms", ScalarFieldType::Vector),
        ("title", ScalarFieldType::Text),
    ])))
}

#[test]
fn a_declared_vector_field_reads_its_native_column_not_the_jsonb_text() {
    // #1117: `(data->>'embedding')::vector` re-parses every row's embedding out
    // of text — 2667 ms against the column's 22 ms on the same 400 rows. The
    // column carries no cast: it already has its pgvector type, and casting it
    // to whichever type the literal used would defeat the ANN index.
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = vector_typed(field(
        "embedding",
        WhereOperator::CosineDistance,
        json!({"vector": [0.1, 0.2], "threshold": 0.5}),
    ));
    let (sql, params) = gen.generate(&clause).unwrap();
    assert_eq!(sql, r#"("embedding" <=> $1::text::vector) <= $2::text::float8"#);
    assert_eq!(params[0], json!("[0.1,0.2]"));
    assert_eq!(params[1], json!(0.5));
}

#[test]
fn every_dense_metric_reads_the_native_column() {
    // One operator passing proves one `match` arm. All four share the arm, but
    // the operator and the negation are picked inside it, so a mix-up there
    // would be invisible to a single-operator test.
    let gen = GenericWhereGenerator::new(PostgresDialect);
    for (op, sql_op, bound) in [
        (WhereOperator::CosineDistance, "<=>", json!(0.5)),
        (WhereOperator::L2Distance, "<->", json!(0.5)),
        (WhereOperator::L1Distance, "<+>", json!(0.5)),
        // `<#>` returns the negated inner product, so the bound is negated.
        (WhereOperator::InnerProduct, "<#>", json!(-0.5)),
    ] {
        let clause =
            vector_typed(field("embedding", op, json!({"vector": [0.1, 0.2], "threshold": 0.5})));
        let (sql, params) = gen.generate(&clause).unwrap();
        assert_eq!(sql, format!(r#"("embedding" {sql_op} $1::text::vector) <= $2::text::float8"#));
        assert_eq!(params[1], bound, "inner product negates its bound; the others do not");
    }
}

#[test]
fn the_binary_metrics_read_the_native_bit_column() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    for (op, sql_op) in [
        (WhereOperator::HammingDistance, "<~>"),
        (WhereOperator::JaccardDistance, "<%>"),
    ] {
        let clause =
            vector_typed(field("fingerprint", op, json!({"vector": "1011", "threshold": 2.0})));
        let (sql, _) = gen.generate(&clause).unwrap();
        assert_eq!(
            sql,
            format!(r#"("fingerprint" {sql_op} $1::text::varbit) <= $2::text::float8"#)
        );
    }
}

#[test]
fn a_sparse_operand_reads_the_native_column_too() {
    // The sparse operand takes a different function (`sparse_threshold_sql`), so
    // a fix applied to the dense path alone leaves it reading the payload.
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = vector_typed(field(
        "terms",
        WhereOperator::L2Distance,
        json!({"vector": "{1:0.5,7:0.25}/1000", "threshold": 0.25}),
    ));
    let (sql, _) = gen.generate(&clause).unwrap();
    assert_eq!(sql, r#"("terms" <-> $1::text::sparsevec) <= $2::text::float8"#);
}

#[test]
fn an_undeclared_field_keeps_the_jsonb_operand() {
    // The fallback, asserted with type information PRESENT: it is the absence of
    // *this path* from the map that decides, not the absence of a map. An
    // embedder that declares some fields and not others must not have the
    // undeclared ones silently pointed at columns that may not exist.
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = vector_typed(field(
        "not_declared",
        WhereOperator::CosineDistance,
        json!({"vector": [0.1, 0.2], "threshold": 0.5}),
    ));
    let (sql, _) = gen.generate(&clause).unwrap();
    assert_eq!(
        sql,
        "((data->>'not_declared')::vector <=> $1::text::vector) <= $2::text::float8"
    );
}

#[test]
fn a_non_vector_field_keeps_the_jsonb_operand() {
    // `title` is declared, as `Text`. A predicate on it must not be rerouted:
    // only the vector variant means "a native column exists".
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = vector_typed(field(
        "title",
        WhereOperator::CosineDistance,
        json!({"vector": [0.1, 0.2], "threshold": 0.5}),
    ));
    let (sql, _) = gen.generate(&clause).unwrap();
    assert_eq!(sql, "((data->>'title')::vector <=> $1::text::vector) <= $2::text::float8");
}

#[test]
fn a_nested_vector_path_keeps_the_jsonb_operand() {
    // A vector field reached through a relation is a column of the OTHER view.
    // This relation's projection has no `embedding` column, so naming one would
    // turn a working filter into `column "embedding" does not exist`.
    use std::sync::Arc;

    use crate::{types::sql_hints::ScalarFieldType, where_clause::FieldTypeMap};
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = WhereClause::Field {
        path:     vec!["machine".to_string(), "embedding".to_string()],
        operator: WhereOperator::CosineDistance,
        value:    json!({"vector": [0.1, 0.2], "threshold": 0.5}),
    }
    .typed(Arc::new(FieldTypeMap::from_pairs([(
        "machine.embedding",
        ScalarFieldType::Vector,
    )])));
    let (sql, _) = gen.generate(&clause).unwrap();
    assert!(
        sql.starts_with("((data->"),
        "a nested vector path must stay on the JSONB operand: {sql}"
    );
}

#[test]
fn a_non_distance_operator_on_a_vector_field_keeps_the_jsonb_operand() {
    // Only the six distance operators have a pgvector operator to resolve
    // against a typed column. `"embedding" = $1::text` compares a vector to
    // text; `data->>'embedding' = '[1,0,0]'` is the text comparison the caller
    // actually wrote.
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = vector_typed(field("embedding", WhereOperator::Eq, json!("[1,0,0]")));
    let (sql, _) = gen.generate(&clause).unwrap();
    assert_eq!(sql, "data->>'embedding' = $1");
}

// ── Ruling AH: a guarded relation reads its value through the guard ──────────

/// `team.name = 'blue'`, its `team` documents visible only where `team.tenant_id = 'A'`.
fn guarded_team_name(inner: WhereClause) -> WhereClause {
    WhereClause::Guarded {
        under: vec!["team".to_string()],
        guard: Box::new(WhereClause::Field {
            path:     vec!["team".to_string(), "tenant_id".to_string()],
            operator: WhereOperator::Eq,
            value:    json!("A"),
        }),
        inner: Box::new(inner),
    }
}

fn team_name(op: WhereOperator, value: serde_json::Value) -> WhereClause {
    WhereClause::Field {
        path: vec!["team".to_string(), "name".to_string()],
        operator: op,
        value,
    }
}

#[test]
fn a_guarded_path_reads_its_value_only_where_the_guard_holds() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = guarded_team_name(team_name(WhereOperator::Eq, json!("blue")));
    let (sql, params) = gen.generate(&clause).unwrap();
    assert_eq!(
        sql,
        "(CASE WHEN data->'team'->>'tenant_id' = $1 THEN data->'team'->>'name' END) = $2"
    );
    assert_eq!(params, [json!("A"), json!("blue")]);
}

/// Under `NOT` a hidden value must stay `NULL`, as an absent one is — guarding the
/// condition instead (`name = 'blue' AND tenant = 'A'`) would turn it into `true`.
#[test]
fn a_guarded_path_under_not_negates_the_guarded_value_not_the_guard() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause =
        guarded_team_name(WhereClause::Not(Box::new(team_name(WhereOperator::Eq, json!("blue")))));
    let (sql, _) = gen.generate(&clause).unwrap();
    assert_eq!(
        sql,
        "NOT ((CASE WHEN data->'team'->>'tenant_id' = $1 THEN data->'team'->>'name' END) = $2)"
    );
}

/// Ruling AL: a relation whose target is read from its own view guards the value with the
/// related row's visibility there — the parent's key among the keys of the view's rows the
/// predicate admits. Uncorrelated: the predicate reads the view's `data`, the key this row's;
/// both keys cast as the target key's declared type; the view name quoted per component.
#[test]
fn a_view_guarded_path_reads_its_value_only_where_the_related_row_is_visible() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = WhereClause::Guarded {
        under: vec!["team".to_string()],
        guard: Box::new(team_key_in()),
        inner: Box::new(team_name(WhereOperator::Eq, json!("blue"))),
    };
    let (sql, params) = gen.generate(&clause).unwrap();
    assert_eq!(
        sql,
        "(CASE WHEN ((data->>'fk_team')::bigint IN (SELECT (data->>'id')::bigint FROM \
         \"app\".\"v_team\" WHERE data->>'tenant_id' = $1)) THEN data->'team'->>'name' END) = $2"
    );
    assert_eq!(params, [json!("A"), json!("blue")]);
}

/// `member.fk_team` among the `id`s of `app.v_team`'s rows of tenant `A`.
fn team_key_in() -> WhereClause {
    WhereClause::KeyIn {
        path:       vec!["fk_team".to_string()],
        key_type:   crate::types::sql_hints::ScalarFieldType::Integer,
        view:       "app.v_team".to_string(),
        target_key: vec!["id".to_string()],
        predicate:  Box::new(WhereClause::Field {
            path:     vec!["tenant_id".to_string()],
            operator: WhereOperator::Eq,
            value:    json!("A"),
        }),
    }
}

/// A path that does not run through the guarded relation is untouched, byte for byte.
#[test]
fn a_path_outside_the_guarded_relation_is_unchanged() {
    let plain = field("id", WhereOperator::Eq, json!(1));
    let unguarded = GenericWhereGenerator::new(PostgresDialect).generate(&plain).unwrap();
    let guarded = GenericWhereGenerator::new(PostgresDialect)
        .generate(&guarded_team_name(plain))
        .unwrap();
    assert_eq!(guarded, unguarded);
}

// ── A local date-time operand carries no offset ───────────────────────────────

/// A `LocalDateTime` field: its operand is cast `::timestamp`, which drops an offset or a
/// `Z` without a word, so a filter would compare a different time than the one sent.
fn local_typed(clause: WhereClause) -> WhereClause {
    use std::sync::Arc;

    use crate::{types::sql_hints::ScalarFieldType, where_clause::FieldTypeMap};
    clause.typed(Arc::new(FieldTypeMap::from_pairs([(
        "loggedAt",
        ScalarFieldType::LocalDateTime,
    )])))
}

#[test]
fn a_local_date_time_operand_with_an_offset_is_refused() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    for (operator, value) in [
        (WhereOperator::Lt, json!("2026-03-08T03:15:00+05:00")),
        (WhereOperator::Eq, json!("2026-03-08T03:15:00Z")),
        (WhereOperator::In, json!(["2026-03-08T03:15:00", "2026-03-08T04:00:00-08:00"])),
        (WhereOperator::Gte, json!("2026-03-08 03:15:00")),
        (WhereOperator::Gte, json!("tomorrow")),
    ] {
        let clause = local_typed(field("loggedAt", operator.clone(), value.clone()));
        let err = gen.generate(&clause).expect_err(&format!("{operator:?} {value}"));
        assert!(err.to_string().contains("loggedAt"), "{err}");
    }
}

#[test]
fn a_local_date_time_operand_is_cast_as_one() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    for value in [
        json!("2026-03-08T03:15:00"),
        json!("2026-03-08t03:15:00.123456789"),
    ] {
        let clause = local_typed(field("loggedAt", WhereOperator::Lt, value));
        let (sql, _) = gen.generate(&clause).unwrap();
        assert_eq!(sql, "(data->>'loggedAt')::timestamp < ($1::text)::timestamp");
    }
}

#[test]
fn a_null_test_on_a_local_date_time_field_is_not_a_comparison() {
    use std::sync::Arc;

    use crate::{types::sql_hints::ScalarFieldType, where_clause::FieldTypeMap};
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let on_column = FieldTypeMap::from_pairs([("loggedAt", ScalarFieldType::LocalDateTime)])
        .with_columns([("loggedAt".to_string(), "logged_at".to_string())]);
    for types in [
        local_typed(field("loggedAt", WhereOperator::IsNull, json!(true))),
        field("loggedAt", WhereOperator::IsNull, json!(true)).typed(Arc::new(on_column.clone())),
    ] {
        assert!(gen.generate(&types).is_ok());
    }
    let local = field("loggedAt", WhereOperator::Lt, json!("2026-03-08T03:15:00"))
        .typed(Arc::new(on_column.clone()));
    let (sql, _) = gen.generate(&local).unwrap();
    assert!(sql.starts_with("\"logged_at\""), "the native column path: {sql}");
    let compared = field("loggedAt", WhereOperator::Lt, json!("2026-03-08T03:15:00Z"))
        .typed(Arc::new(on_column));
    assert!(gen.generate(&compared).expect_err("refused").to_string().contains("offset"));
}

/// A `DateTime`, `Date` or `Time` operand holds its scalar's format, as a `LocalDateTime` one
/// does: refused, naming the field, before any SQL is written.
#[test]
fn a_temporal_operand_outside_its_format_is_refused() {
    use std::sync::Arc;

    use crate::{types::sql_hints::ScalarFieldType, where_clause::FieldTypeMap};
    let gen = GenericWhereGenerator::new(PostgresDialect);
    for (ty, operator, refused, accepted) in [
        (
            ScalarFieldType::DateTime,
            WhereOperator::Lt,
            json!("2026-03-08T03:15:00"),
            json!("2026-03-08T03:15:00Z"),
        ),
        (
            ScalarFieldType::DateTime,
            WhereOperator::In,
            json!(["2026-03-08T03:15:00Z", "now"]),
            json!(["2026-03-08T03:15:00+05:00"]),
        ),
        (
            ScalarFieldType::DateTime,
            WhereOperator::Eq,
            json!("2026-03-08T03:15:00-00:00"),
            json!("2026-03-08t03:15:00.1z"),
        ),
        (
            ScalarFieldType::Date,
            WhereOperator::Eq,
            json!("2026-03-08T00:00:00Z"),
            json!("2026-03-08"),
        ),
        (
            ScalarFieldType::Time,
            WhereOperator::Gte,
            json!("03:15:00+02:00"),
            json!("03:15:00"),
        ),
        (ScalarFieldType::Time, WhereOperator::Lte, json!("03:15"), json!("03:15:00.5")),
    ] {
        let typed = |value: serde_json::Value| {
            field("loggedAt", operator.clone(), value)
                .typed(Arc::new(FieldTypeMap::from_pairs([("loggedAt", ty)])))
        };
        let err = gen.generate(&typed(refused.clone())).expect_err(&format!("{ty:?} {refused}"));
        assert!(err.to_string().contains("loggedAt"), "{err}");
        assert!(gen.generate(&typed(accepted.clone())).is_ok(), "{ty:?} {accepted}");
    }
}

// ── Accent-insensitive comparisons ───────────────────────────────────────────

fn unaccented(inner: WhereClause) -> WhereClause {
    WhereClause::Unaccented {
        function: crate::where_clause::UnaccentFunction::default(),
        inner:    Box::new(inner),
    }
}

/// Both sides fold through the declared function; a substring operand is escaped for
/// `LIKE` after its fold, never before.
#[test]
fn an_accent_insensitive_comparison_folds_both_sides_and_escapes_after_the_fold() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let (sql, params) = gen
        .generate(&unaccented(field("name", WhereOperator::Aicontains, json!("50％"))))
        .unwrap();
    assert_eq!(
        sql,
        "\"fraiseql\".\"unaccent\"(data->>'name') ILIKE '%' || \
         replace(replace(replace(\"fraiseql\".\"unaccent\"($1), chr(92), chr(92) || chr(92)), \
         '%', chr(92) || '%'), '_', chr(92) || '_') || '%'"
    );
    assert_eq!(params, [json!("50％")]);
    let (sql, _) = gen
        .generate(&unaccented(field("name", WhereOperator::Aieq, json!("x"))))
        .unwrap();
    assert_eq!(
        sql,
        "lower(\"fraiseql\".\"unaccent\"(data->>'name')) = lower(\"fraiseql\".\"unaccent\"($1))"
    );
}

/// A relation's value reads through its guard, as every other comparison's does.
#[test]
fn an_accent_insensitive_comparison_on_a_guarded_path_reads_through_the_guard() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = guarded_team_name(unaccented(team_name(WhereOperator::Ailike, json!("blu%"))));
    let (sql, params) = gen.generate(&clause).unwrap();
    assert_eq!(
        sql,
        "\"fraiseql\".\"unaccent\"((CASE WHEN data->'team'->>'tenant_id' = $1 THEN \
         data->'team'->>'name' END)) ILIKE \"fraiseql\".\"unaccent\"($2)"
    );
    assert_eq!(params, [json!("A"), json!("blu%")]);
}

/// On a localized field the label the request locale reads is folded, not the map.
#[test]
fn an_accent_insensitive_comparison_on_a_localized_field_folds_its_label() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = WhereClause::Localized {
        chain:     vec!["fr".to_string()],
        collation: None,
        inner:     Box::new(unaccented(field("name", WhereOperator::Aieq, json!("creme")))),
    };
    let (sql, _) = gen.generate(&clause).unwrap();
    let label = crate::projection_generator::localized_key_expr(
        "data",
        &["name".to_string()],
        &["fr".to_string()],
        None,
    )
    .unwrap();
    assert_eq!(
        sql,
        format!("lower(\"fraiseql\".\"unaccent\"({label})) = lower(\"fraiseql\".\"unaccent\"($1))")
    );
}

/// Without its node there is no function to fold through: refused, never run unfolded.
#[test]
fn a_bare_accent_insensitive_operator_is_refused() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    for op in [
        WhereOperator::Aicontains,
        WhereOperator::Aistartswith,
        WhereOperator::Aiendswith,
        WhereOperator::Aieq,
        WhereOperator::Ailike,
        WhereOperator::Nailike,
        WhereOperator::Airegex,
        WhereOperator::Nairegex,
    ] {
        let err = gen.generate(&field("name", op.clone(), json!("x"))).unwrap_err();
        assert!(
            err.to_string().contains("without the schema's unaccent function"),
            "{op:?}: {err}"
        );
    }
}

// ── Period flags ─────────────────────────────────────────────────

/// A filter on `path` typed by a map whose only entry is a `Current` period over the
/// owning object's `starts_on` and `ends_on`, in `UTC`.
fn period_filter(path: &[&str], value: serde_json::Value) -> WhereClause {
    let read = crate::PeriodRead::new(
        crate::PeriodKind::Current,
        "starts_on",
        Some("ends_on"),
        None,
        None,
        "UTC",
    )
    .unwrap();
    let path: Vec<String> = path.iter().map(ToString::to_string).collect();
    let types = crate::where_clause::FieldTypeMap::default().with_periods([(path.join("."), read)]);
    WhereClause::Field {
        path,
        operator: WhereOperator::Eq,
        value,
    }
    .typed(std::sync::Arc::new(types))
}

/// The flag's SQL over the object at `object`, as `PeriodRead` writes it.
fn current_over(object: &str) -> String {
    let today = "((now() AT TIME ZONE 'UTC')::date)";
    format!(
        "(CASE WHEN jsonb_typeof({object}) = 'object' THEN COALESCE((({object}->>'starts_on')::date) \
         <= {today} AND ((({object}->>'ends_on')::date) IS NULL OR (({object}->>'ends_on')::date) \
         >= {today}) AND true, false) END)::boolean = $1"
    )
}

/// A comparison on a period flag reads the flag computed over the row's document, not a
/// stored key.
#[test]
fn a_period_flag_is_compared_as_computed_over_the_document() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let (sql, params) = gen.generate(&period_filter(&["is_current"], json!(true))).unwrap();
    assert_eq!(sql, current_over("data"));
    assert_eq!(params, vec![json!(true)]);
}

/// Through an embedded object, the flag is computed over that object's keys.
#[test]
fn a_nested_period_flag_is_computed_over_its_own_object() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let (sql, _) = gen.generate(&period_filter(&["contract", "is_current"], json!(false))).unwrap();
    assert_eq!(sql, current_over("data->'contract'"));
}

/// Control: a path the map names no period for reads its stored key.
#[test]
fn a_path_without_a_period_reads_its_stored_key() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let clause = match period_filter(&["is_current"], json!(true)) {
        WhereClause::Typed { types, .. } => WhereClause::Typed {
            types,
            inner: Box::new(field("is_open", WhereOperator::Eq, json!(true))),
        },
        other => other,
    };
    let (sql, _) = gen.generate(&clause).unwrap();
    assert_eq!(sql, "(data->>'is_open')::boolean = $1");
}

// ── Reading columns only (a row-shaped view, #1642) ──────────────

/// The row view's map: `name` and `tenant_id` are text columns, `score` an integer one.
fn row_view_types() -> std::sync::Arc<crate::where_clause::FieldTypeMap> {
    use crate::{types::sql_hints::ScalarFieldType, where_clause::FieldTypeMap};
    std::sync::Arc::new(
        FieldTypeMap::from_pairs([
            ("name", ScalarFieldType::Text),
            ("tenant_id", ScalarFieldType::Text),
            ("score", ScalarFieldType::Integer),
        ])
        .with_columns(["name", "tenant_id", "score"].map(|c| (c.to_string(), c.to_string()))),
    )
}

/// A comparison, a membership and a null test each read their column, every value bound.
#[test]
fn reading_columns_only_compares_each_field_on_its_column() {
    let gen = GenericWhereGenerator::new(PostgresDialect).reading_columns_only();
    let clause = WhereClause::And(vec![
        field("name", WhereOperator::Eq, json!("o'brien")),
        field("score", WhereOperator::In, json!([1, 2])),
        field("tenant_id", WhereOperator::IsNull, json!(false)),
    ])
    .typed(row_view_types());
    let (sql, params) = gen.generate(&clause).unwrap();
    assert!(!sql.contains("data"), "no document is read: {sql}");
    assert!(sql.contains("\"name\"::text COLLATE \"default\" = $1"), "{sql}");
    assert!(sql.contains("\"score\" IN ("), "{sql}");
    assert!(sql.contains("\"tenant_id\"::text COLLATE \"default\" IS NOT NULL"), "{sql}");
    assert!(!sql.contains("brien"), "the value is bound, not written: {sql}");
    assert_eq!(params[0], json!("o'brien"));
}

/// A leaf the column form cannot carry is refused naming the field, where the document
/// generator would have read `data`.
#[test]
fn reading_columns_only_refuses_a_leaf_off_its_column() {
    let gen = GenericWhereGenerator::new(PostgresDialect).reading_columns_only();
    for leaf in [
        field("name", WhereOperator::Contains, json!("li")),
        field("undeclared", WhereOperator::Eq, json!(1)),
        WhereClause::Field {
            path:     vec!["address".to_string(), "city".to_string()],
            operator: WhereOperator::Eq,
            value:    json!("Paris"),
        },
    ] {
        let err = gen.generate(&leaf.clone().typed(row_view_types())).expect_err("refused");
        assert!(
            matches!(err, fraiseql_error::FraiseQLError::Unsupported { .. }),
            "{leaf:?}: {err:?}"
        );
        assert!(err.to_string().contains("not available on this transport"), "{err}");
    }
    let named = gen
        .generate(&field("name", WhereOperator::Contains, json!("li")).typed(row_view_types()))
        .expect_err("refused");
    assert!(named.to_string().contains("'name'"), "{named}");
}

/// With no root map there is no column at all: every leaf is refused.
#[test]
fn reading_columns_only_without_a_map_refuses_every_leaf() {
    let gen = GenericWhereGenerator::new(PostgresDialect).reading_columns_only();
    assert!(gen.generate(&field("name", WhereOperator::Eq, json!("a"))).is_err());
}

/// A nested map, as the parser attaches to a client's filter, does not replace the root
/// one: the root map is the one that knows the view's columns.
#[test]
fn reading_columns_only_keeps_the_root_map_under_a_nested_one() {
    use crate::{types::sql_hints::ScalarFieldType, where_clause::FieldTypeMap};
    let gen = GenericWhereGenerator::new(PostgresDialect).reading_columns_only();
    let no_columns =
        std::sync::Arc::new(FieldTypeMap::from_pairs([("name", ScalarFieldType::Text)]));
    let clause = field("name", WhereOperator::Eq, json!("a"))
        .typed(no_columns)
        .typed(row_view_types());
    let (sql, _) = gen.generate(&clause).unwrap();
    assert!(sql.starts_with("\"name\""), "{sql}");
}

/// A clause that reads a document is refused, naming the field it filters.
#[test]
fn reading_columns_only_refuses_a_document_read() {
    let gen = GenericWhereGenerator::new(PostgresDialect).reading_columns_only();
    let localized = WhereClause::Localized {
        chain:     vec!["en".to_string()],
        collation: None,
        inner:     Box::new(field("name", WhereOperator::Eq, json!("a"))),
    };
    let err = gen.generate(&localized.typed(row_view_types())).expect_err("refused");
    assert!(
        err.to_string().contains("'name'") && err.to_string().contains("document"),
        "{err}"
    );
}

/// The document generator is unchanged: the same leaf reads `data` there.
#[test]
fn the_document_generator_still_reads_data() {
    let gen = GenericWhereGenerator::new(PostgresDialect);
    let (sql, _) = gen.generate(&field("name", WhereOperator::Contains, json!("li"))).unwrap();
    assert!(sql.contains("data->>'name'"), "{sql}");
}
