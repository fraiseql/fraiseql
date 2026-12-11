//! A field or a directive is given each argument name once (§ 5.4.2 Argument Uniqueness).
//!
//! Every reader of a field's arguments looks one up by name, and two occurrences of a name
//! leave each reader to choose one. A document that writes a name twice, at any position
//! and with any kind of value, is refused where it is parsed.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable

use super::{complexity::parse_graphql_document, parser::parse_query};

/// What every refusal says, for the name the cases repeat.
fn refusal(name: &str) -> String {
    format!("names the argument `{name}` twice")
}

/// Both parses the workspace runs refuse `source`, naming `name`.
fn assert_refused(source: &str, name: &str) {
    let scored = parse_graphql_document(source).map(|_| ()).expect_err(source);
    let executed = parse_query(source).map(|_| ()).expect_err(source);
    for error in [scored.to_string(), executed.to_string()] {
        assert!(error.contains(&refusal(name)), "{source}\n  answered: {error}");
        assert!(error.contains("5.4.2"), "{source}\n  answered: {error}");
    }
}

/// Each kind of value a GraphQL argument can be written as, once per side of the pair.
const VALUES: [&str; 9] = [
    "1",
    "1.5",
    "\"a\"",
    "true",
    "null",
    "ASC",
    "[1, 2]",
    "{ eq: 1 }",
    "$v",
];

#[test]
fn a_root_field_given_an_argument_twice_is_refused_for_every_kind_of_value() {
    for first in VALUES {
        for second in VALUES {
            let source =
                format!("query ($v: Int) {{ users(limit: {first}, limit: {second}) {{ id }} }}");
            assert_refused(&source, "limit");
        }
    }
}

#[test]
fn a_field_given_an_argument_twice_is_refused_at_every_position() {
    for source in [
        // a nested field
        "{ users { posts(limit: 1, limit: 2) { id } } }",
        // a field inside a named fragment
        "{ users { ...F } } fragment F on User { posts(limit: 1, limit: 2) { id } }",
        // a field inside a typed inline fragment
        "{ users { ... on User { posts(limit: 1, limit: 2) { id } } } }",
        // a field inside an untyped inline fragment
        "{ users { ... { posts(limit: 1, limit: 2) { id } } } }",
        // a mutation root, and a subscription root
        "mutation { saveNote(limit: 1, limit: 2) { id } }",
        "subscription { noteCreated(limit: 1, limit: 2) { id } }",
        // a leaf field, and an aliased one
        "{ users { name(limit: 1, limit: 2) } }",
        "{ first: users(limit: 1, limit: 2) { id } }",
        // the pair apart, with another argument between them
        "{ users(limit: 1, offset: 0, limit: 2) { id } }",
    ] {
        assert_refused(source, "limit");
    }
}

#[test]
fn a_directive_given_an_argument_twice_is_refused_at_every_position() {
    for source in [
        // on a field
        "{ users { id @include(if: true, if: false) } }",
        // on a fragment spread
        "{ users { ...F @skip(if: false, if: true) } } fragment F on User { id }",
        // on a typed inline fragment, and an untyped one
        "{ users { ... on User @include(if: true, if: false) { id } } }",
        "{ users { ... @include(if: true, if: false) { id } } }",
        // on the operation
        "query Q @cached(if: true, if: false) { users { id } }",
        // on a fragment definition
        "{ users { ...F } } fragment F on User @cached(if: true, if: false) { id }",
        // on a variable definition
        "query ($v: Int @cached(if: true, if: false)) { users(limit: $v) { id } }",
        // with a variable on one side
        "query ($b: Boolean!) { users { id @include(if: $b, if: true) } }",
        // a root field's directive
        "{ users @stream(initialCount: 1, initialCount: 50) { id } }",
    ] {
        let name = if source.contains("initialCount") {
            "initialCount"
        } else {
            "if"
        };
        assert_refused(source, name);
    }
}

/// The name is unique among one field's or one directive's arguments, not across them.
#[test]
fn one_name_on_different_fields_and_directives_parses() {
    for source in [
        "{ users(limit: 1) { posts(limit: 2) { id } } }",
        "{ a: users(limit: 1) { id } b: users(limit: 2) { id } }",
        "{ users(limit: 1) @include(if: true) { id @include(if: true) @skip(if: false) } }",
        "query ($v: Int) { users(limit: $v, offset: 1) { id } }",
    ] {
        parse_graphql_document(source).unwrap_or_else(|e| panic!("{source}: {e}"));
        parse_query(source).unwrap_or_else(|e| panic!("{source}: {e}"));
    }
}

/// The refusal names where both occurrences are written, the first one first.
#[test]
fn the_refusal_points_at_both_occurrences() {
    let error = parse_query("{ users(limit: 1,\n  limit: 2) { id } }").unwrap_err().to_string();
    assert!(error.ends_with(" at 1:9 and 2:3"), "{error}");
}

/// A field of many distinct arguments parses: the uniqueness check is a lookup per
/// argument, so the document's size bounds its cost.
#[test]
fn a_field_of_twenty_thousand_distinct_arguments_parses() {
    use std::fmt::Write as _;

    let mut source = String::from("{ users(");
    for i in 0..20_000 {
        write!(source, "a{i}: {i} ").unwrap();
    }
    source.push_str(") { id } }");
    let parsed = parse_query(&source).expect("distinct names parse");
    assert_eq!(parsed.selections[0].arguments.len(), 20_000);
}
