//! Input object fields written with a variable the request omits (GraphQL § 3.10, Input
//! Coercion).
//!
//! `input: { name: $name }` in a request that supplies no `name` writes an input object
//! without a `name`, not one whose `name` is null: the function receives no key for it, and
//! the field's declared default applies. A variable supplied as `null` stays a `null`, and a
//! list item written with an omitted variable is a `null`.
//!
//! Mutation arguments only. A read's `where:` keeps resolving an omitted variable to null,
//! which matches nothing: an operator object with no operator in it matches every row, so
//! removing the key would widen the result set (#719). A filter type reached from a
//! mutation's argument keeps it for the same reason, and so does a value no input type
//! describes (a `JSON` argument).

use std::collections::HashMap;

use serde_json::Value;

use crate::{
    graphql::value_json::variable_name,
    schema::{CompiledSchema, FieldType, InputObjectDefinition},
};

/// How deep the walk follows a value; a request is depth-limited upstream.
const MAX_DEPTH: usize = 64;

/// Remove from `value`, an argument of type `declared` as the document writes it, every
/// declared input object field whose variable is not in `variables`.
///
/// `value` still carries its variable references: once they are resolved, an omitted
/// variable and one supplied as `null` are the same value.
pub fn remove_omitted_input_fields(
    schema: &CompiledSchema,
    declared: &FieldType,
    value: &mut Value,
    variables: &HashMap<String, Value>,
) {
    match declared {
        FieldType::List { item, .. } => match value {
            Value::Array(items) => {
                for item_value in items {
                    remove_omitted_input_fields(schema, item, item_value, variables);
                }
            },
            // A bare value stands for a one-item list.
            bare => remove_omitted_input_fields(schema, item, bare, variables),
        },
        // An input-type reference compiles as `Object`.
        FieldType::Object(name) | FieldType::Input(name) => {
            walk(schema, name, value, variables, 0);
        },
        _ => {},
    }
}

/// Walk `value` at a position of written type `declared` (an input field's: `"[LineInput!]"`).
fn walk(
    schema: &CompiledSchema,
    declared: &str,
    value: &mut Value,
    variables: &HashMap<String, Value>,
    depth: usize,
) {
    if depth > MAX_DEPTH {
        return;
    }
    let object = match value {
        Value::Array(items) => {
            for item in items {
                walk(schema, declared, item, variables, depth + 1);
            }
            return;
        },
        Value::Object(object) => object,
        _ => return,
    };
    let name = declared.trim_matches(|c: char| matches!(c, '[' | ']' | '!') || c.is_whitespace());
    let Some(input_type) = schema.find_input_type(name).filter(|t| !is_filter(t)) else {
        return;
    };
    let field_of = |key: &str| {
        input_type
            .fields
            .iter()
            .find(|f| f.name == key || schema.display_name(&f.name) == key)
    };
    object.retain(|key, sent| {
        let omitted = variable_name(sent).is_some_and(|name| !variables.contains_key(name));
        !(omitted && field_of(key).is_some())
    });
    for (key, sent) in object.iter_mut() {
        if let Some(field) = field_of(key) {
            walk(schema, &field.field_type, sent, variables, depth + 1);
        }
    }
}

/// Whether `input_type` is a filter, derived or declared by the author: an entity predicate
/// (it has a combinator) or an operator object (it has the comparison operators).
fn is_filter(input_type: &InputObjectDefinition) -> bool {
    let has = |name: &str| input_type.fields.iter().any(|f| f.name == name);
    has("_and") || has("_or") || has("_not") || (has("eq") && has("neq"))
}

#[cfg(test)]
#[path = "omitted_input_fields_tests.rs"]
mod omitted_input_fields_tests;
