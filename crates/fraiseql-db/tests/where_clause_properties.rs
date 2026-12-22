//! Property-based tests for WHERE clause AST and SQL generation.
//!
//! Verifies structural invariants that must hold for all inputs:
//!
//! 1. **Serialization roundtrip** — `WhereClause` survives JSON serialize/deserialize.
//! 2. **Balanced parentheses** — generated SQL always has matched parens.
//! 3. **Values are bound** — a value never appears in the statement; it is a parameter.
//! 4. **Empty clause identity** — `And([])` → `"TRUE"`, `Or([])` → `"FALSE"`.

#![allow(clippy::unwrap_used)] // Reason: test code, panics acceptable

use fraiseql_db::{
    PostgresDialect, WhereClause, WhereOperator, where_generator::GenericWhereGenerator,
};
use proptest::prelude::*;
use serde_json::json;

// ---------------------------------------------------------------------------
// Strategies
// ---------------------------------------------------------------------------

/// Generate an arbitrary simple comparison operator.
fn arb_simple_operator() -> impl Strategy<Value = WhereOperator> {
    prop_oneof![
        Just(WhereOperator::Eq),
        Just(WhereOperator::Neq),
        Just(WhereOperator::Gt),
        Just(WhereOperator::Gte),
        Just(WhereOperator::Lt),
        Just(WhereOperator::Lte),
        Just(WhereOperator::Contains),
        Just(WhereOperator::Icontains),
        Just(WhereOperator::Startswith),
        Just(WhereOperator::Istartswith),
        Just(WhereOperator::Endswith),
        Just(WhereOperator::Iendswith),
        Just(WhereOperator::Like),
        Just(WhereOperator::Ilike),
        Just(WhereOperator::Nlike),
        Just(WhereOperator::Nilike),
        Just(WhereOperator::Regex),
        Just(WhereOperator::Iregex),
        Just(WhereOperator::Nregex),
        Just(WhereOperator::Niregex),
    ]
}

/// Generate a safe field name (alphanumeric + underscore, 1-20 chars).
fn arb_field_name() -> impl Strategy<Value = String> {
    "[a-z][a-z0-9_]{0,19}".prop_map(String::from)
}

/// Generate a safe string value (printable ASCII, up to 100 chars).
fn arb_string_value() -> impl Strategy<Value = serde_json::Value> {
    "[[:print:]]{0,100}".prop_map(|s| json!(s))
}

/// Generate a leaf WHERE clause (Field node with string value).
fn arb_leaf_clause() -> impl Strategy<Value = WhereClause> {
    (arb_field_name(), arb_simple_operator(), arb_string_value()).prop_map(
        |(field, operator, value)| WhereClause::Field {
            path: vec![field],
            operator,
            value,
        },
    )
}

/// Generate an arbitrary WHERE clause tree (bounded depth).
fn arb_where_clause() -> impl Strategy<Value = WhereClause> {
    arb_leaf_clause().prop_recursive(
        3,  // max depth
        16, // max nodes
        4,  // items per collection
        |inner| {
            prop_oneof![
                // AND combinator
                prop::collection::vec(inner.clone(), 0..4).prop_map(WhereClause::And),
                // OR combinator
                prop::collection::vec(inner.clone(), 0..4).prop_map(WhereClause::Or),
                // NOT combinator
                inner.prop_map(|c| WhereClause::Not(Box::new(c))),
            ]
        },
    )
}

// ---------------------------------------------------------------------------
// Property: Serialization roundtrip
// ---------------------------------------------------------------------------

proptest! {
    #[test]
    fn where_clause_serialization_roundtrip(clause in arb_where_clause()) {
        let json = serde_json::to_string(&clause).unwrap();
        let deserialized: WhereClause = serde_json::from_str(&json).unwrap();
        prop_assert_eq!(clause, deserialized);
    }
}

// ---------------------------------------------------------------------------
// Property: SQL generation produces balanced parentheses (outside string literals)
// ---------------------------------------------------------------------------

/// Count unquoted parentheses in SQL (skips content inside single-quoted strings).
fn count_unquoted_parens(sql: &str) -> (usize, usize) {
    let mut opens = 0usize;
    let mut closes = 0usize;
    let mut in_string = false;
    let chars: Vec<char> = sql.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\'' {
            if in_string && i + 1 < chars.len() && chars[i + 1] == '\'' {
                i += 2; // escaped quote ''
                continue;
            }
            in_string = !in_string;
        } else if !in_string {
            if chars[i] == '(' {
                opens += 1;
            } else if chars[i] == ')' {
                closes += 1;
            }
        }
        i += 1;
    }
    (opens, closes)
}

/// The statement and parameters the PostgreSQL generator writes for `clause`.
fn generate(clause: &WhereClause) -> fraiseql_db::Result<(String, Vec<serde_json::Value>)> {
    GenericWhereGenerator::new(PostgresDialect).generate(clause)
}

proptest! {
    #[test]
    fn sql_generation_balanced_parens(clause in arb_where_clause()) {
        if let Ok((sql, _)) = generate(&clause) {
            let (opens, closes) = count_unquoted_parens(&sql);
            prop_assert_eq!(
                opens, closes,
                "Unbalanced parentheses in SQL: {}", sql
            );
        }
        // Errors from unsupported operators are acceptable — we only check valid output.
    }
}

// ---------------------------------------------------------------------------
// Property: a value is bound, never written into the statement
// ---------------------------------------------------------------------------

proptest! {
    #[test]
    fn a_value_is_bound_never_written(
        field in arb_field_name(),
        operator in arb_simple_operator(),
        value in "[a-z]{0,8}'[a-z]{4,12}",
    ) {
        let clause = WhereClause::Field {
            path: vec![field],
            operator,
            value: json!(value),
        };
        if let Ok((sql, params)) = generate(&clause) {
            prop_assert!(!sql.contains(&value), "the value reached the statement: {sql}");
            prop_assert!(
                params.iter().any(|p| p.as_str().is_some_and(|p| p.contains(&value))),
                "the value is not among the parameters {params:?} of {sql}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Property: Empty clause identity elements
// ---------------------------------------------------------------------------

#[test]
fn empty_and_produces_true() {
    let (sql, _) = generate(&WhereClause::And(vec![])).unwrap();
    assert_eq!(sql, "TRUE");
}

#[test]
fn empty_or_produces_false() {
    let (sql, _) = generate(&WhereClause::Or(vec![])).unwrap();
    assert_eq!(sql, "FALSE");
}

// ---------------------------------------------------------------------------
// Property: IsNull clause produces IS NULL / IS NOT NULL
// ---------------------------------------------------------------------------

proptest! {
    #[test]
    fn is_null_produces_valid_sql(
        field in arb_field_name(),
        is_null in prop::bool::ANY,
    ) {
        let clause = WhereClause::Field {
            path: vec![field],
            operator: WhereOperator::IsNull,
            value: json!(is_null),
        };

        let (sql, _) = generate(&clause).unwrap();
        if is_null {
            prop_assert!(sql.ends_with("IS NULL"), "Expected IS NULL, got: {sql}");
        } else {
            prop_assert!(sql.ends_with("IS NOT NULL"), "Expected IS NOT NULL, got: {sql}");
        }
    }
}
