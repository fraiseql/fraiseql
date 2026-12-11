//! Tests for [`DeclaredOperations::admit`]: which documents a function that declares
//! its operations may send, and the answer it gets for the rest.

#![allow(clippy::panic)] // Reason: test code, a wrong outcome fails loudly

use super::DeclaredOperations;

fn listed(names: &[&str]) -> DeclaredOperations {
    DeclaredOperations::new("nightly", Some(names.iter().map(|n| (*n).to_string()).collect()))
}

/// The refusal's message, failing if the document was admitted.
fn refusal(declared: &DeclaredOperations, document: &str) -> String {
    match declared.admit(document) {
        Ok(()) => panic!("`{document}` must be refused"),
        Err(fraiseql_error::FraiseQLError::Validation { message, path }) => {
            assert_eq!(path, None, "an unknown field's answer carries no path");
            message
        },
        Err(other) => panic!("the refusal must be the unknown-field answer, got {other:?}"),
    }
}

#[test]
fn an_absent_list_admits_every_document() {
    let any = DeclaredOperations::new("nightly", None);
    for document in [
        "{ orders { id } }",
        "mutation { updateOrder(id: 1) { id } }",
        "{ __schema { types { name } } }",
    ] {
        assert!(any.admit(document).is_ok(), "{document}");
    }
}

#[test]
fn an_empty_list_refuses_every_root_field() {
    assert_eq!(refusal(&listed(&[]), "{ orders { id } }"), "Query 'orders' not found in schema");
}

#[test]
fn the_listed_roots_are_admitted() {
    let declared = listed(&["orders", "dueOrders", "updateOrder"]);
    for document in [
        "{ orders { id } dueOrders { id } }",
        "query Named { orders { id } }",
        "mutation { updateOrder(id: 1) { id } }",
    ] {
        assert!(declared.admit(document).is_ok(), "{document}");
    }
}

#[test]
fn an_undeclared_query_is_refused_as_an_unknown_query() {
    assert_eq!(
        refusal(&listed(&["orders"]), "{ orders { id } hiddenReport { id } }"),
        "Query 'hiddenReport' not found in schema"
    );
}

#[test]
fn an_undeclared_mutation_is_refused_as_an_unknown_mutation() {
    assert_eq!(
        refusal(&listed(&["orders"]), "mutation { settleDue(id: 1) { id } }"),
        "Mutation 'settleDue' not found in schema"
    );
}

#[test]
fn an_alias_does_not_rename_the_field_checked() {
    assert_eq!(
        refusal(&listed(&["orders"]), "{ orders: hiddenReport { id } }"),
        "Query 'hiddenReport' not found in schema"
    );
}

#[test]
fn a_root_fragment_spread_is_expanded() {
    let document = "query { ...Roots } fragment Roots on Query { hiddenReport { id } }";
    assert_eq!(
        refusal(&listed(&["orders"]), document),
        "Query 'hiddenReport' not found in schema"
    );
}

#[test]
fn a_spread_inside_a_spread_is_expanded() {
    let document = "query { ...A } fragment A on Query { ...B } \
                    fragment B on Query { hiddenReport { id } }";
    assert_eq!(
        refusal(&listed(&["orders"]), document),
        "Query 'hiddenReport' not found in schema"
    );
}

#[test]
fn a_root_inline_fragment_is_expanded_with_or_without_a_type() {
    for document in [
        "{ ... on Query { hiddenReport { id } } }",
        "{ ... { hiddenReport { id } } }",
    ] {
        assert_eq!(
            refusal(&listed(&["orders"]), document),
            "Query 'hiddenReport' not found in schema",
            "{document}"
        );
    }
}

#[test]
fn a_cyclic_fragment_ends_the_walk() {
    // The executor refuses the cycle with its own answer; the walk must only end.
    let document = "query { orders { id } ...A } fragment A on Query { ...A }";
    assert!(listed(&["orders"]).admit(document).is_ok());
}

#[test]
fn a_nested_field_is_not_a_root_field() {
    assert!(listed(&["orders"]).admit("{ orders { hiddenReport } }").is_ok());
}

#[test]
fn typename_is_admitted_and_introspection_is_refused_once_declared() {
    let declared = listed(&["orders"]);
    assert!(declared.admit("{ __typename orders { id } }").is_ok());
    assert_eq!(
        refusal(&declared, "{ __schema { types { name } } }"),
        "Query '__schema' not found in schema"
    );
    assert_eq!(
        refusal(&declared, "{ __type(name: \"Order\") { name } }"),
        "Query '__type' not found in schema"
    );
}

#[test]
fn every_operation_in_the_document_is_checked() {
    let document = "query A { orders { id } } mutation B { settleDue(id: 1) { id } }";
    assert_eq!(
        refusal(&listed(&["orders"]), document),
        "Mutation 'settleDue' not found in schema"
    );
}

#[test]
fn a_subscription_is_refused_as_an_unknown_subscription() {
    assert_eq!(
        refusal(&listed(&["orders"]), "subscription { orderChanged { id } }"),
        "Subscription 'orderChanged' not found in schema"
    );
}

#[test]
fn a_document_that_does_not_parse_is_left_to_the_executor() {
    // The executor parses the same text with the same parser and refuses it with
    // its own answer, so the check adds nothing and must not answer first.
    assert!(listed(&["orders"]).admit("{ orders { id ").is_ok());
}
