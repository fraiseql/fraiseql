//! SQL injection payloads against the WHERE generator, operator by operator.
//!
//! A filter's value is a parameter of the statement, never part of its text. So the
//! property each payload is held to is that the statement the generator writes is
//! byte-identical to the one it writes for a harmless value of the same shape, and that
//! the payload travels whole as a parameter. A payload that reached the statement, escaped
//! or not, would change its text.
//!
//! A key is written into the statement (keys come from the compiled schema, not from the
//! client), so a key that holds a quote is checked to stay inside its string literal.
//!
//! # Payloads
//!
//! SQL termination, boolean logic, comments, `UNION`, stacked queries, parenthesis
//! breakout, quote variants, backslashes, NUL bytes, Unicode quotes, timing functions and
//! long inputs: the OWASP corpus, and the vendor-specific forms.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable
use fraiseql_core::db::{
    PostgresDialect,
    postgres::PostgresWhereGenerator,
    where_clause::{WhereClause, WhereOperator},
};
use serde_json::{Value, json};

/// The payloads every operator is held to.
const PAYLOADS: &[&str] = &[
    // Statement termination and stacked queries
    "'; DROP TABLE users; --",
    "'; DELETE FROM accounts WHERE '1'='1",
    "'; TRUNCATE TABLE sensitive_data; --",
    "'; UPDATE users SET admin=1; --",
    "1; DELETE FROM users WHERE '1'='1",
    "1; DROP TABLE users; --",
    "'; EXEC sp_executesql; --",
    // Boolean logic
    "' OR '1'='1",
    "' OR '1'='1' --",
    "admin' OR '1'='1' /*",
    "' OR 1=1 --",
    "' OR 'a'='a",
    "admin' OR 'a'='a",
    "1' AND '1'='1",
    "' AND 1=1 --",
    "' Or '1'='1",
    "' oR '1'='1",
    "' and 1=1 --",
    // UNION
    "' UNION SELECT * FROM passwords --",
    "' UNION SELECT username, password FROM admin --",
    "1' UNION SELECT NULL, NULL, NULL --",
    "' UNION ALL SELECT user, pass FROM users --",
    // Comments
    "admin'--",
    "admin' #",
    "admin'/*",
    "' /**/OR/**/1=1 --",
    "' /*!50000OR*/ '1'='1",
    // Parenthesis breakout
    "') OR ('1'='1",
    "') OR 1=1 --",
    "') AND ('1'='1",
    // Quote variants
    "\" OR \"\"=\"\"",
    "' OR \"1\"=\"1",
    "`; DROP TABLE users; --",
    "\u{2019} OR \u{2019}1\u{2019}=\u{2019}1",
    "\u{02BC} OR 1=1 --",
    // Backslashes
    "admin\\'",
    "\\' OR \\'1\\'=\\'1",
    "admin\\'; DROP TABLE users; --",
    "\\\\'; DROP TABLE users; --",
    // NUL bytes, literal and encoded
    "admin'\0--",
    "admin'%00",
    "' OR 1=1%00--",
    // Dollar quoting
    "$$; DROP TABLE users; $$",
    "$tag$ OR 1=1 $tag$",
    // Timing
    "' AND (SELECT * FROM (SELECT(SLEEP(5)))a) --",
    "' AND BENCHMARK(50000000, MD5('test')) --",
    "' OR SLEEP(5) --",
    "'; SELECT pg_sleep(5); --",
    "'; WAITFOR DELAY '0:0:5'; --",
];

/// The operators that compare a field with one string value.
const STRING_OPERATORS: &[WhereOperator] = &[
    WhereOperator::Eq,
    WhereOperator::Neq,
    WhereOperator::Gt,
    WhereOperator::Gte,
    WhereOperator::Lt,
    WhereOperator::Lte,
    WhereOperator::Contains,
    WhereOperator::Icontains,
    WhereOperator::Startswith,
    WhereOperator::Istartswith,
    WhereOperator::Endswith,
    WhereOperator::Iendswith,
    WhereOperator::Like,
    WhereOperator::Ilike,
    WhereOperator::Nlike,
    WhereOperator::Nilike,
];

/// The statement and parameters the PostgreSQL generator writes for `clause`.
fn generate(clause: &WhereClause) -> (String, Vec<Value>) {
    PostgresWhereGenerator::new(PostgresDialect)
        .generate(clause)
        .unwrap_or_else(|e| panic!("{clause:?} must render: {e}"))
}

/// `clause` with every string operand replaced by `"x"`: the same shape, a harmless value.
fn harmless(clause: &WhereClause) -> WhereClause {
    fn value(v: &Value) -> Value {
        match v {
            Value::String(_) => json!("x"),
            Value::Array(items) => Value::Array(items.iter().map(value).collect()),
            other => other.clone(),
        }
    }
    match clause {
        WhereClause::Field {
            path,
            operator,
            value: v,
        } => WhereClause::Field {
            path:     path.clone(),
            operator: operator.clone(),
            value:    value(v),
        },
        WhereClause::And(parts) => WhereClause::And(parts.iter().map(harmless).collect()),
        WhereClause::Or(parts) => WhereClause::Or(parts.iter().map(harmless).collect()),
        WhereClause::Not(inner) => WhereClause::Not(Box::new(harmless(inner))),
        other => other.clone(),
    }
}

/// Every string a parameter carries, arrays opened.
fn strings(params: &[Value]) -> Vec<String> {
    params
        .iter()
        .flat_map(|p| match p {
            Value::Array(items) => items.clone(),
            other => vec![other.clone()],
        })
        .filter_map(|p| p.as_str().map(str::to_string))
        .collect()
}

/// `clause`, carrying `payload`, renders the statement its harmless twin renders, and
/// `payload` reaches a parameter. A pattern operator escapes its pattern's own wildcards
/// before binding, so for those the payload is found with each escape removed.
fn assert_bound(clause: &WhereClause, payload: &str, context: &str) {
    let (sql, params) = generate(clause);
    let (twin, twin_params) = generate(&harmless(clause));
    assert_eq!(
        sql, twin,
        "{context}: the payload changed the statement\n  payload: {payload:?}"
    );
    assert_eq!(params.len(), twin_params.len(), "{context}: {payload:?}");
    let unescaped = |p: &String| p.replace("\\%", "%").replace("\\_", "_").replace("\\\\", "\\");
    assert!(
        strings(&params)
            .iter()
            .any(|p| p.contains(payload) || unescaped(p).contains(payload)),
        "{context}: the payload is not among the parameters\n  payload: {payload:?}\n  \
         params: {params:?}"
    );
}

fn field(path: &[&str], operator: WhereOperator, value: Value) -> WhereClause {
    WhereClause::Field {
        path: path.iter().map(ToString::to_string).collect(),
        operator,
        value,
    }
}

#[test]
fn every_string_operator_binds_every_payload() {
    for operator in STRING_OPERATORS {
        for payload in PAYLOADS {
            let clause = field(&["email"], operator.clone(), json!(payload));
            assert_bound(&clause, payload, &format!("{operator:?}"));
        }
    }
}

#[test]
fn a_nested_path_binds_every_payload() {
    for payload in PAYLOADS {
        let clause = field(&["profile", "contact", "email"], WhereOperator::Eq, json!(payload));
        assert_bound(&clause, payload, "nested Eq");
    }
}

#[test]
fn in_and_nin_bind_each_element() {
    for operator in [WhereOperator::In, WhereOperator::Nin] {
        for payload in PAYLOADS {
            let clause = field(&["role"], operator.clone(), json!([payload, "user", payload]));
            assert_bound(&clause, payload, &format!("{operator:?}"));
        }
    }
}

#[test]
fn and_or_not_bind_every_payload() {
    for payload in PAYLOADS {
        let leaf = || field(&["name"], WhereOperator::Eq, json!(payload));
        let other = field(&["email"], WhereOperator::Contains, json!(payload));
        for clause in [
            WhereClause::And(vec![leaf(), other.clone()]),
            WhereClause::Or(vec![leaf(), other.clone()]),
            WhereClause::Not(Box::new(leaf())),
            WhereClause::And(vec![WhereClause::Or(vec![leaf(), other]), leaf()]),
        ] {
            assert_bound(&clause, payload, "compound");
        }
    }
}

#[test]
fn a_long_payload_is_bound() {
    let payload = format!("{}' OR '1'='1", "A".repeat(100_000));
    assert_bound(&field(&["email"], WhereOperator::Eq, json!(payload)), &payload, "long Eq");
}

#[test]
fn a_null_test_binds_nothing_from_the_payload() {
    let (sql, params) = generate(&field(&["email"], WhereOperator::IsNull, json!(true)));
    assert!(sql.ends_with("IS NULL"), "{sql}");
    assert!(params.is_empty(), "a null test binds no value: {params:?}");
}

#[test]
fn a_key_holding_a_quote_stays_inside_its_literal() {
    for key in [
        "email'; DROP TABLE users; --",
        "field' OR '1'='1",
        "name'; DELETE FROM passwords; --",
        "'; DELETE FROM ",
    ] {
        for path in [vec![key], vec!["profile", key]] {
            let (sql, params) = generate(&field(&path, WhereOperator::Eq, json!("v")));
            // Each key of a path is its own string literal, at every depth.
            let quoted = format!("'{}'", key.replace('\'', "''"));
            assert!(sql.contains(&quoted), "want {quoted} in {sql}");
            assert_eq!(params, vec![json!("v")], "{sql}");
        }
    }
}

#[test]
fn empty_connectives_render_their_identity() {
    assert_eq!(generate(&WhereClause::And(vec![])).0, "TRUE");
    assert_eq!(generate(&WhereClause::Or(vec![])).0, "FALSE");
}
