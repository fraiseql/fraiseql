//! The complexity score reads each field's shape from the schema: a list written without
//! a page scores the page it reads, a field that reads one object scores 1.
#![allow(clippy::unwrap_used)] // Reason: test code; panics surface failures.

use std::sync::Arc;

use super::ListShapes;
use crate::{
    graphql::RequestValidator,
    schema::{
        CompiledSchema, FieldDefinition, FieldType, MutationDefinition, QueryDefinition,
        TypeDefinition,
    },
};

/// `users: [User]`, `user: User`, `User { id name profile: Profile orders: [Order]
/// tags: [Tag] }`, `Order { id items: [Item] tags: Tag }`, `Item { id parts: [Item] }`,
/// `createOrder: Order`.
fn schema() -> CompiledSchema {
    let mut schema = CompiledSchema::new();
    let object = |name: &str| FieldType::Object(name.to_string());
    let mut user = TypeDefinition::new("User", "v_user");
    user.fields.push(FieldDefinition::new("id", FieldType::Id));
    user.fields.push(FieldDefinition::new("name", FieldType::String));
    user.fields.push(FieldDefinition::new("profile", object("Profile")));
    user.fields
        .push(FieldDefinition::new("orders", FieldType::list(object("Order"))));
    user.fields.push(FieldDefinition::new("tags", FieldType::list(object("Tag"))));
    let mut profile = TypeDefinition::new("Profile", "v_profile");
    profile.fields.push(FieldDefinition::new("bio", FieldType::String));
    let mut order = TypeDefinition::new("Order", "v_order");
    order.fields.push(FieldDefinition::new("id", FieldType::Id));
    order
        .fields
        .push(FieldDefinition::new("items", FieldType::list(object("Item"))));
    order.fields.push(FieldDefinition::new("tags", object("Tag")));
    for leaf in 1..=9 {
        order.fields.push(FieldDefinition::new(format!("f{leaf}"), FieldType::Int));
    }
    let mut item = TypeDefinition::new("Item", "v_item");
    item.fields.push(FieldDefinition::new("id", FieldType::Id));
    item.fields.push(FieldDefinition::new("parts", FieldType::list(object("Item"))));
    let mut tag = TypeDefinition::new("Tag", "v_tag");
    tag.fields.push(FieldDefinition::new("label", FieldType::String));
    schema.types.extend([user, profile, order, item, tag]);
    schema.queries.push(QueryDefinition::new("users", "User").returning_list());
    schema.queries.push(QueryDefinition::new("user", "User"));
    schema.mutations.push(MutationDefinition::new("createOrder", "Order"));
    schema.build_indexes();
    schema
}

fn validator(max_page_size: Option<u32>) -> RequestValidator {
    RequestValidator::new(Arc::new(ListShapes::of_schema(&schema(), max_page_size)))
}

fn score(document: &str) -> usize {
    validator(Some(1000)).analyze(document).unwrap().complexity
}

#[test]
fn a_singular_object_with_a_selection_scores_one_per_level() {
    // profile = 1 + bio; user = 1 + (id + profile) × 1.
    assert_eq!(score("{ user { id profile { bio } } }"), 4);
    assert_eq!(score("mutation { createOrder { id } }"), 2);
}

#[test]
fn a_list_without_a_page_scores_as_the_default_page_it_reads() {
    assert_eq!(score("{ users { id } }"), score("{ users(limit: 1000) { id } }"));
    assert_eq!(score("{ users { id } }"), 101);
    assert_eq!(
        score("{ users(limit: 1) { orders { id } } }"),
        score("{ users(limit: 1) { orders(limit: 1000) { id } } }")
    );
}

#[test]
fn the_default_page_scored_is_the_declared_page_size() {
    let score = |page| validator(page).analyze("{ users { id } }").unwrap().complexity;
    assert_eq!(score(Some(10)), 11);
    // No ceiling reads every row: it scores the ceiling a page argument is clamped to.
    assert_eq!(score(None), 101);
}

/// One name is a list on one type and an object on another: the shape is the parent's.
#[test]
fn a_fields_shape_is_its_parents_not_its_names() {
    assert_eq!(score("{ user { tags { label } } }"), 1 + 101);
    assert_eq!(score("{ user { orders(limit: 1) { tags { label } } } }"), 1 + (1 + 2));
}

/// A field the shapes cannot place scores as a list, never as one object.
#[test]
fn a_field_the_schema_does_not_place_scores_as_a_list() {
    assert_eq!(score("{ user { unknown { id } } }"), 1 + 101);
    assert_eq!(score("{ user { ... on Nowhere { thing { id } } } }"), 1 + 101);
}

/// A validator built without a schema cannot tell a list from one object: a field with no
/// page argument scores 1, and a written page scores as itself.
#[test]
fn a_validator_without_a_schema_scores_an_absent_page_as_one_row() {
    let unshaped =
        |document: &str| RequestValidator::without_schema().analyze(document).unwrap().complexity;
    assert_eq!(unshaped("{ users { id orders { id } } }"), 1 + (1 + (1 + 1)));
    assert_eq!(unshaped("{ users(limit: 10) { id } }"), 1 + 10);
}

/// A fragment is scored on its type condition's fields.
#[test]
fn a_fragment_is_scored_on_its_type_conditions_fields() {
    let spread = "fragment O on Order { tags { label } } { user { orders(limit: 1) { ...O } } }";
    assert_eq!(score(spread), 1 + (1 + 2));
    assert_eq!(score("{ user { orders(limit: 1) { ... on Order { tags { label } } } } }"), 4);
}

/// The default admits a two-level read written without pages over up to about nine inner
/// leaves, and refuses a three-level one.
#[test]
fn the_default_complexity_admits_two_unpaged_levels_and_refuses_three() {
    let validator = validator(Some(1000));
    validator.validate_query("{ users { id } }").unwrap();
    validator
        .validate_query("{ users { orders { f1 f2 f3 f4 f5 f6 f7 f8 f9 } } }")
        .unwrap();
    let three = "{ users { orders { items { id } } } }";
    let refused = validator.validate_query(three).unwrap_err();
    assert!(refused.to_string().contains("complexity"), "{refused}");
}

/// Each preset admits one depth of lists read without a page and refuses the next
/// ([`DEFAULT_MAX_QUERY_COMPLEXITY`](crate::schema::DEFAULT_MAX_QUERY_COMPLEXITY)).
#[test]
fn each_preset_admits_its_depth_of_unpaged_lists_and_refuses_the_next() {
    use crate::security::{QueryValidator, QueryValidatorConfig, SecurityError};
    let shapes = Arc::new(ListShapes::of_schema(&schema(), Some(1000)));
    let presets = [
        // (preset, the deepest read it admits, the shallowest it refuses)
        (
            QueryValidatorConfig::strict(),
            "{ users { id name } }",
            "{ users { orders { id } } }",
        ),
        (
            QueryValidatorConfig::standard(),
            "{ users { orders { f1 f2 f3 f4 f5 f6 f7 f8 f9 } } }",
            "{ users { orders { items { id } } } }",
        ),
        (
            QueryValidatorConfig::permissive(),
            "{ users { id orders { id items { id } } } }",
            "{ users { orders { items { parts { id } } } } }",
        ),
    ];
    for (config, admitted, next) in presets {
        let max = config.max_complexity;
        let validator = QueryValidator::from_config(config, Arc::clone(&shapes));
        let admitted_score = validator.validate(admitted).map(|metrics| metrics.complexity);
        assert!(
            admitted_score.as_ref().is_ok_and(|score| *score <= max),
            "{admitted}: {admitted_score:?}"
        );
        assert!(
            matches!(validator.validate(next), Err(SecurityError::QueryTooComplex { .. })),
            "{max} must refuse {next}"
        );
    }
    assert_eq!(
        QueryValidatorConfig::standard().max_complexity,
        crate::schema::DEFAULT_MAX_QUERY_COMPLEXITY as usize
    );
}
