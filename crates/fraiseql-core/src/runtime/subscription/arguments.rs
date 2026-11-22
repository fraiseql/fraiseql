//! The arguments a subscription operation passes its root field (#1158).
//!
//! A subscription's filter (`filter_fields`, `argument_paths`) compares each declared
//! argument with the event. The value has to be the one the document gave the argument,
//! however it was spelled: inline (`orderChanged(status: "shipped")`), or through a variable
//! of any name (`orderChanged(status: $wanted)`). Reading the request's variables by the
//! *argument's* name instead dropped both spellings, and the subscription silently
//! delivered every event.

use std::collections::HashMap;

use crate::{error::Result, graphql::ParsedQuery, schema::CompiledSchema};

/// The arguments `document`'s root field is given, by argument name.
///
/// Inline values and variables alike, resolved against `variables` and the variables'
/// declared defaults. An argument naming a variable the request omitted is absent, as an
/// omitted nullable argument is.
///
/// `max_depth` bounds fragment resolution, as for any document.
///
/// # Errors
///
/// `Validation` for a document that selects no root field or more than one, a
/// subscription the schema does not declare, an argument the subscription does not
/// declare, a value of the wrong type for its argument or variable (with the messages
/// a query field gives), or a supplied variable the operation does not define that is
/// named like one of the subscription's arguments.
pub fn subscription_arguments(
    schema: &CompiledSchema,
    document: &ParsedQuery,
    variables: Option<&serde_json::Value>,
    max_depth: u32,
    suggestions: bool,
) -> Result<serde_json::Map<String, serde_json::Value>> {
    let defaults = crate::graphql::value_json::variable_defaults(&document.variables)?;
    let defaulted = crate::graphql::value_json::with_variable_defaults(&defaults, variables);
    let variables_map: HashMap<String, serde_json::Value> =
        crate::graphql::selection_set::variables_map(defaulted.as_ref().or(variables));
    let resolved = crate::graphql::selection_set::resolve_and_filter(
        &document.selections,
        &document.fragments,
        &variables_map,
        max_depth,
    )?;
    let mut roots = resolved.iter().filter(|s| s.name != "__typename");
    let (Some(root), None) = (roots.next(), roots.next()) else {
        return Err(crate::error::FraiseQLError::validation(
            "a subscription operation selects exactly one root field",
        ));
    };
    let definition = schema.find_subscription(&root.name).ok_or_else(|| {
        crate::error::FraiseQLError::validation(format!(
            "Subscription '{}' not found in schema",
            root.name
        ))
    })?;
    let declared: Vec<String> = definition.arguments.iter().map(|a| a.name.clone()).collect();
    crate::runtime::validate_argument_names(&root.name, &declared, &root.arguments, suggestions)?;
    // A value of the wrong type compares unequal with every event: refuse it, as a query
    // field's is, rather than establish a subscription that matches nothing.
    let field_label = format!("Subscription.{}", root.name);
    crate::runtime::validate_argument_values(&field_label, &definition.arguments, &root.arguments)?;
    crate::runtime::validate_variable_positions(
        schema,
        &field_label,
        &definition.arguments,
        &root.arguments,
        &document.variables,
    )?;
    // § 5.8.5: each position a variable is used at, the argument's or one inside it, can take
    // the variable's declared type.
    let usages = crate::runtime::collect_variable_usages(
        crate::runtime::RootOperation::Subscription,
        std::slice::from_ref(root),
    )?;
    crate::runtime::validate_variable_usages(schema, &usages, &document.variables)?;
    crate::runtime::validate_variable_values(
        document.operation_name.as_deref(),
        &document.variables,
        variables,
    )?;

    // A supplied variable the operation never defines, named like one of the subscription's
    // arguments: a client binding the filter the way the defect above allowed. Dropped, it
    // would widen the subscription to every event; refuse it and name the fix.
    let defined = |name: &str| document.variables.iter().any(|v| v.name == name);
    if let Some(name) = variables
        .and_then(serde_json::Value::as_object)
        .into_iter()
        .flat_map(|supplied| supplied.keys())
        .find(|name| !defined(name) && declared.iter().any(|d| d == *name))
    {
        return Err(crate::error::FraiseQLError::validation(format!(
            "Variable '{name}' is not defined by the operation, so it binds nothing; \
             '{field}' takes it as an argument: {field}({name}: ${name}) with \
             `${name}` declared on the operation",
            field = root.name
        )));
    }

    let mut arguments = serde_json::Map::new();
    for argument in &root.arguments {
        if let Some(value) =
            crate::runtime::matcher::QueryMatcher::resolve_inline_arg(argument, &variables_map)?
        {
            arguments.insert(argument.name.clone(), value);
        }
    }
    // A null item at a `[T!]` position (#1614), and a scalar of another type in a list or an
    // input object, however it was written.
    crate::runtime::validate_resolved_arguments(
        schema,
        || format!("Subscription.{}", root.name),
        &definition.arguments,
        |name| arguments.get(name),
    )?;
    Ok(arguments)
}
