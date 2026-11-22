//! § 5.8.5 over a document's usages: the named-type half, with the leniency an argument has
//! always been held to.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable

use serde_json::json;

use super::variable_usage::{RootOperation, collect_variable_usages, validate_variable_usages};
use crate::{error::Result, graphql::parser::parse_query, schema::CompiledSchema};

fn schema() -> CompiledSchema {
    let doc = json!({
        "types": [{"name": "Thing", "sql_source": "v_thing", "fields": [
            {"name": "id", "field_type": "ID", "nullable": false}
        ]}],
        "queries": [
            {"name": "things", "return_type": "Thing", "returns_list": true, "nullable": false,
             "sql_source": "v_thing", "auto_params": {"has_limit": true}, "arguments": []},
            {"name": "thing", "return_type": "Thing", "returns_list": false, "nullable": true,
             "sql_source": "v_thing",
             "arguments": [{"name": "id", "arg_type": "UUID", "nullable": false}]},
            {"name": "orders", "return_type": "Thing", "returns_list": true, "nullable": false,
             "sql_source": "v_thing",
             "arguments": [{"name": "min", "arg_type": "Decimal", "nullable": true}]},
            {"name": "ledgers", "return_type": "Thing", "returns_list": true, "nullable": false,
             "sql_source": "v_thing",
             "arguments": [{"name": "atLeast", "arg_type": "BigInt", "nullable": true}]}
        ]
    });
    CompiledSchema::from_json(&doc.to_string(), false).expect("fixture loads")
}

fn check(document: &str) -> Result<()> {
    let parsed = parse_query(document).unwrap();
    let usages =
        collect_variable_usages(RootOperation::of(&parsed.operation_type), &parsed.selections)?;
    validate_variable_usages(&schema(), &usages, &parsed.variables)
}

fn message(document: &str) -> String {
    match check(document) {
        Ok(()) => panic!("{document}: accepted"),
        Err(e) => e.to_string(),
    }
}

#[test]
fn an_int_declared_variable_is_usable_at_an_int_argument() {
    assert!(check("query ($n: Int!) { things(limit: $n) { id } }").is_ok());
}

#[test]
fn a_string_declared_variable_is_refused_at_an_int_argument() {
    let msg = message("query ($n: String!) { things(limit: $n) { id } }");
    assert!(
        msg.contains(
            "Variable `$n` is declared as `String` but is used for argument `limit` on \
             Query.things, which has type `Int`"
        ),
        "{msg}"
    );
}

#[test]
fn a_string_declared_variable_is_allowed_at_a_uuid_argument() {
    // A code generator that maps a custom scalar to String is not the mistake
    // this rule exists to catch.
    assert!(check("query ($id: String!) { thing(id: $id) { id } }").is_ok());
}

#[test]
fn a_variable_declared_at_a_type_the_schema_does_not_publish_is_not_adjudicated() {
    assert!(check("query ($n: SomeProjectScalar) { things(limit: $n) { id } }").is_ok());
}

#[test]
fn an_undeclared_variable_reference_is_left_to_the_5_8_3_rule() {
    assert!(check("query { things(limit: $nowhere) { id } }").is_ok());
}

#[test]
fn a_float_declared_variable_is_refused_at_a_decimal_argument() {
    let msg = message("query ($min: Float) { orders(min: $min) { id } }");
    assert!(msg.contains("$min") && msg.contains("Float"), "{msg}");
}

/// A client's `Int` and `String` variables can supply a `BigInt`, which holds every `Int`
/// and is written as a string; a `Float` cannot, its digits already rounded.
#[test]
fn an_int_or_string_variable_is_usable_at_a_big_int_argument_and_a_float_is_not() {
    let used_as =
        |ty: &str| check(&format!("query ($v: {ty}) {{ ledgers(atLeast: $v) {{ id }} }}"));
    assert!(used_as("Int").is_ok());
    assert!(used_as("String").is_ok());
    assert!(used_as("BigInt").is_ok());
    let msg = used_as("Float").unwrap_err().to_string();
    assert!(msg.contains("$v") && msg.contains("Float"), "{msg}");
}

/// A built-in directive's arguments are positions too, on any selection.
#[test]
fn a_built_in_directives_argument_is_held_to_its_type() {
    let msg = message("query ($x: Int) { things { id @include(if: $x) } }");
    assert!(
        msg.contains(
            "Variable `$x` is declared as `Int` but is used for argument `if` on @include"
        ),
        "{msg}"
    );
    let msg = message("query ($s: String) { things @stream(initialCount: $s) { id } }");
    assert!(msg.contains("on @stream, which has type `Int`"), "{msg}");
    assert!(check("query ($b: Boolean!) { things @skip(if: $b) { id } }").is_ok());
}

/// A directive the engine does not define is not adjudicated.
#[test]
fn a_custom_directives_argument_is_not_adjudicated() {
    assert!(check("query ($x: Int) { things @mine(flag: $x) { id } }").is_ok());
}

/// A list declaration and a list position are the rule's list half, not checked here.
#[test]
fn a_list_declaration_is_not_adjudicated_here() {
    assert!(check("query ($n: [String]) { things(limit: $n) { id } }").is_ok());
}
