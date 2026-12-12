//! A parameter filled from the request's `where` is not a GraphQL argument: the
//! readers that publish a query's arguments do not publish it.
#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable

use super::{BoundOperator, CompiledSchema, WhereBoundParameter};
use crate::schema::{
    ArgumentDefinition, FieldDefinition, FieldType, IntrospectionBuilder, QueryDefinition,
    TypeDefinition,
};

/// `events(grain:)`, read from a function, with `dateFrom` filled from `where.date.gte`.
fn schema_with_a_bound_parameter() -> CompiledSchema {
    let mut schema = CompiledSchema::new();
    let mut event = TypeDefinition::new("Event", "v_event");
    event.fields = vec![
        FieldDefinition::new("id", FieldType::Id),
        FieldDefinition::new("date", FieldType::Date),
    ];
    schema.types.push(event);
    let mut events = QueryDefinition::new("events", "Event")
        .returning_list()
        .with_sql_source_function("fn_events");
    events.arguments.push(ArgumentDefinition::optional("grain", FieldType::String));
    events.where_bound.push(WhereBoundParameter {
        argument: ArgumentDefinition::optional("dateFrom", FieldType::Date),
        field:    "date".to_string(),
        operator: BoundOperator::Gte,
        position: 1,
    });
    schema.queries.push(events);
    schema.build_indexes();
    schema
}

#[test]
fn introspection_publishes_the_arguments_and_not_the_bound_parameter() {
    let introspection = IntrospectionBuilder::build(&schema_with_a_bound_parameter());
    let text = serde_json::to_string(&introspection).unwrap();
    assert!(text.contains("\"grain\""), "the fixture's argument is published: {text}");
    assert!(!text.contains("dateFrom"), "{text}");
}

#[test]
fn the_sdl_publishes_the_arguments_and_not_the_bound_parameter() {
    let sdl = schema_with_a_bound_parameter().raw_schema();
    assert!(sdl.contains("grain"), "the fixture's argument is published: {sdl}");
    assert!(!sdl.contains("dateFrom"), "{sdl}");
}
