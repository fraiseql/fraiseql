//! GraphQL § 5.8.5 (*All Variable Usages Are Allowed*): every position a document uses a
//! variable at must be able to take the type the variable is declared at.
//!
//! The usages are a property of the document and are collected once, with its
//! classification ([`collect_variable_usages`]). Each position's type is a property of the
//! schema the caller may see, so the usages are adjudicated per request
//! ([`validate_variable_usages`]) against that schema: a root or an input type the caller is
//! not shown is not adjudicated, and its own refusal answers, so a type message never names
//! a type the caller may not see.
//!
//! A usage is followed from a root field's argument (a query, a relay connection, an
//! aggregate or window root, the relay `node`, a mutation, a subscription) down through the
//! input objects and lists the document writes there, `where` and `having` included (their
//! derived filter inputs are input types like any other), and from a built-in directive's
//! argument on any selection. What is adjudicated is the named-type half of the rule, with
//! the same leniency as at an argument (`Scalar::usable_at`): a variable declared as a list,
//! a position that is a list, and nullability are not adjudicated here.

use serde_json::Value;

use super::argument_value_validation::Scalar;
use crate::{
    error::{FraiseQLError, Result},
    graphql::{FieldSelection, GraphQLArgument, types::VariableDefinition, value_json},
    schema::{ArgumentDefinition, CompiledSchema, FieldType},
};

/// The operation a root field belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootOperation {
    /// `query`.
    Query,
    /// `mutation`.
    Mutation,
    /// `subscription`.
    Subscription,
}

impl RootOperation {
    /// The operation a parsed document's `operation_type` names.
    #[must_use]
    pub fn of(operation_type: &str) -> Self {
        match operation_type {
            "mutation" => Self::Mutation,
            "subscription" => Self::Subscription,
            _ => Self::Query,
        }
    }
}

/// What carries the argument a variable is used under.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Site {
    /// A root field of the operation.
    Root(RootOperation, String),
    /// A field selected under a root, by the names of the selections that lead to it
    /// (`...on T` for an inline fragment). Only its `locale:` argument is published typed.
    Nested(RootOperation, String, Vec<String>),
    /// A directive, on any selection.
    Directive(String),
}

/// One step from an argument down to the position a variable is used at.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    /// A field of an input object.
    Field(String),
    /// An item of a list.
    Item(usize),
}

/// A position a document uses a variable at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariableUsage {
    site:     Site,
    argument: String,
    path:     Vec<Step>,
    variable: String,
}

impl VariableUsage {
    /// The position as a client reads it: `input.tags[1]`.
    fn position(&self) -> String {
        let mut out = self.argument.clone();
        for step in &self.path {
            match step {
                Step::Field(name) => {
                    out.push('.');
                    out.push_str(name);
                },
                Step::Item(index) => {
                    out.push('[');
                    out.push_str(&index.to_string());
                    out.push(']');
                },
            }
        }
        out
    }
}

/// Every variable usage of an operation whose root selections are `roots` (fragment
/// spreads expanded).
///
/// # Errors
///
/// Returns [`FraiseQLError::Internal`] if a stored argument value is not valid JSON.
pub fn collect_variable_usages(
    operation: RootOperation,
    roots: &[FieldSelection],
) -> Result<Vec<VariableUsage>> {
    let mut usages = Vec::new();
    collect_roots(operation, roots, &mut usages)?;
    Ok(usages)
}

fn collect_roots(
    operation: RootOperation,
    roots: &[FieldSelection],
    usages: &mut Vec<VariableUsage>,
) -> Result<()> {
    for root in roots {
        collect_directives(root, usages)?;
        // An inline fragment on the root type holds root fields of its own.
        if root.name.starts_with("...") {
            collect_roots(operation, &root.nested_fields, usages)?;
            continue;
        }
        let site = Site::Root(operation, root.name.clone());
        collect_arguments(&site, &root.arguments, usages)?;
        let mut path = Vec::new();
        collect_nested(operation, &root.name, &root.nested_fields, &mut path, usages)?;
    }
    Ok(())
}

fn collect_nested(
    operation: RootOperation,
    root: &str,
    fields: &[FieldSelection],
    path: &mut Vec<String>,
    usages: &mut Vec<VariableUsage>,
) -> Result<()> {
    for field in fields {
        collect_directives(field, usages)?;
        path.push(field.name.clone());
        let locale: Vec<GraphQLArgument> = field
            .arguments
            .iter()
            .filter(|a| a.name == crate::runtime::LOCALE_ARGUMENT)
            .cloned()
            .collect();
        if !locale.is_empty() {
            let site = Site::Nested(operation, root.to_string(), path.clone());
            collect_arguments(&site, &locale, usages)?;
        }
        collect_nested(operation, root, &field.nested_fields, path, usages)?;
        path.pop();
    }
    Ok(())
}

fn collect_directives(field: &FieldSelection, usages: &mut Vec<VariableUsage>) -> Result<()> {
    for directive in &field.directives {
        collect_arguments(&Site::Directive(directive.name.clone()), &directive.arguments, usages)?;
    }
    Ok(())
}

fn collect_arguments(
    site: &Site,
    arguments: &[GraphQLArgument],
    usages: &mut Vec<VariableUsage>,
) -> Result<()> {
    for argument in arguments {
        let value = value_json::decode(&argument.value_json)?;
        let mut path = Vec::new();
        collect_value(site, &argument.name, &value, &mut path, usages);
    }
    Ok(())
}

fn collect_value(
    site: &Site,
    argument: &str,
    value: &Value,
    path: &mut Vec<Step>,
    usages: &mut Vec<VariableUsage>,
) {
    if let Some(variable) = value_json::variable_name(value) {
        usages.push(VariableUsage {
            site:     site.clone(),
            argument: argument.to_string(),
            path:     path.clone(),
            variable: variable.to_string(),
        });
        return;
    }
    match value {
        Value::Object(map) => {
            for (key, inner) in map {
                path.push(Step::Field(key.clone()));
                collect_value(site, argument, inner, path, usages);
                path.pop();
            }
        },
        Value::Array(items) => {
            for (index, inner) in items.iter().enumerate() {
                path.push(Step::Item(index));
                collect_value(site, argument, inner, path, usages);
                path.pop();
            }
        },
        _ => {},
    }
}

/// Hold each of `usages` to the declaration of its variable among `definitions`, against
/// `schema`: the schema the caller may see.
///
/// A usage whose variable is undeclared is § 5.8.3's (refused before this runs), and one
/// under a root, an argument or an input field `schema` does not hold is left to the
/// refusal that root or argument gets.
///
/// # Errors
///
/// Returns [`FraiseQLError::Validation`] naming the variable, its declared type, the
/// position it is used at and that position's type.
pub fn validate_variable_usages(
    schema: &CompiledSchema,
    usages: &[VariableUsage],
    definitions: &[VariableDefinition],
) -> Result<()> {
    for usage in usages {
        let Some(def) = definitions.iter().find(|d| d.name == usage.variable) else {
            continue;
        };
        if def.var_type.list {
            continue;
        }
        let Some(declared) = Scalar::from_type_name(&def.var_type.name) else {
            continue;
        };
        let Some((label, argument_type)) = argument_type(schema, &usage.site, &usage.argument)
        else {
            continue;
        };
        let Some(location) = position_scalar(schema, &argument_type, &usage.path) else {
            continue;
        };
        if declared.usable_at(location) {
            continue;
        }
        let used = if usage.path.is_empty() {
            format!("for argument `{}` on {label}", usage.argument)
        } else {
            format!("at `{}` on {label}", usage.position())
        };
        return Err(FraiseQLError::Validation {
            message: format!(
                "Variable `${}` is declared as `{}` but is used {used}, which has type `{}`",
                usage.variable,
                def.var_type.name,
                location.name()
            ),
            path:    Some(usage.position()),
        });
    }
    Ok(())
}

/// The label of the field or directive `site` names and the type of its argument
/// `argument`, in `schema`, or `None` when `schema` holds neither.
fn argument_type(
    schema: &CompiledSchema,
    site: &Site,
    argument: &str,
) -> Option<(String, FieldType)> {
    let find = |declared: &[ArgumentDefinition]| {
        declared
            .iter()
            .find(|d| d.name == argument || schema.display_name(&d.name) == argument)
            .map(|d| d.arg_type.clone())
    };
    match site {
        Site::Root(RootOperation::Query, field) => {
            if let Some(query) = schema.find_query(field) {
                let mut declared = query.graphql_arguments(schema);
                declared.extend(query.connection_arguments(schema));
                // A connection's cursor window, as introspection publishes it.
                if query.relay {
                    declared.extend([
                        ArgumentDefinition::optional("first", FieldType::Int),
                        ArgumentDefinition::optional("after", FieldType::String),
                        ArgumentDefinition::optional("last", FieldType::Int),
                        ArgumentDefinition::optional("before", FieldType::String),
                    ]);
                }
                let label = format!("Query.{}", schema.display_name(&query.name));
                return find(&declared).map(|ty| (label, ty));
            }
            if let Some(root) = schema.fact_root(field) {
                return find(&root.arguments).map(|ty| (format!("Query.{}", root.name), ty));
            }
            (field == "node" && argument == "id" && schema.publishes_node())
                .then(|| ("Query.node".to_string(), FieldType::Id))
        },
        Site::Root(RootOperation::Mutation, field) => {
            let mutation = schema.find_mutation(field)?;
            let label = format!("Mutation.{}", schema.display_name(&mutation.name));
            find(&mutation.arguments).map(|ty| (label, ty))
        },
        Site::Root(RootOperation::Subscription, field) => {
            let subscription = schema.find_subscription(field)?;
            let label = format!("Subscription.{}", subscription.name);
            find(&subscription.arguments).map(|ty| (label, ty))
        },
        Site::Nested(operation, root, path) => {
            let (label, field) = nested_field(schema, *operation, root, path)?;
            (field.localized && argument == crate::runtime::LOCALE_ARGUMENT)
                .then_some((label, FieldType::String))
        },
        Site::Directive(name) => {
            let ty = match (name.as_str(), argument) {
                ("skip" | "include" | "stream" | "defer", "if") => FieldType::Boolean,
                ("stream", "initialCount") => FieldType::Int,
                ("defer", "label") => FieldType::String,
                _ => return None,
            };
            Some((format!("@{name}"), ty))
        },
    }
}

/// The field `path` leads to under root `root`, with its label (`Item.label`), or `None`
/// when `schema` holds the root, a type or a field on the way to it under no such name.
fn nested_field<'a>(
    schema: &'a CompiledSchema,
    operation: RootOperation,
    root: &str,
    path: &[String],
) -> Option<(String, &'a crate::schema::FieldDefinition)> {
    let (mut type_name, relay) = match operation {
        RootOperation::Query => {
            let query = schema.find_query(root)?;
            (query.return_type.clone(), query.relay)
        },
        RootOperation::Mutation => (schema.find_mutation(root)?.return_type.clone(), false),
        RootOperation::Subscription => return None,
    };
    // A relay connection's nodes are read under `edges { node { … } }`.
    let path = if relay {
        match path {
            [edges, node, rest @ ..] if edges == "edges" && node == "node" => rest,
            _ => return None,
        }
    } else {
        path
    };
    let (last, ancestors) = path.split_last()?;
    for step in ancestors {
        if let Some(condition) = step.strip_prefix("...on ") {
            type_name = condition.trim().to_string();
            continue;
        }
        let field = schema.find_type(&type_name)?.find_field(step)?;
        let child = match &field.field_type {
            FieldType::List { item, .. } => item.type_name(),
            other => other.type_name(),
        }?;
        type_name = child.to_string();
    }
    let field = schema.find_type(&type_name)?.find_field(last)?;
    Some((format!("{type_name}.{last}"), field))
}

/// A position's type, as the compiled schema spells it: an argument's [`FieldType`], or an
/// input field's type reference (`[String!]!`).
enum Position<'a> {
    Typed(&'a FieldType),
    Named(&'a str),
}

/// The built-in scalar at the end of `path` from an argument of type `argument_type`, or
/// `None` when the position is a list, an enum, a custom scalar, or not one `schema` holds.
fn position_scalar(
    schema: &CompiledSchema,
    argument_type: &FieldType,
    path: &[Step],
) -> Option<Scalar> {
    let mut position = Position::Typed(argument_type);
    for step in path {
        position = descend(schema, position, step)?;
    }
    match position {
        Position::Typed(ty) => Scalar::from_field_type(ty),
        Position::Named(name) => {
            let name = name.trim().trim_end_matches('!');
            if name.starts_with('[') {
                return None;
            }
            Scalar::from_type_name(name)
        },
    }
}

fn descend<'a>(
    schema: &'a CompiledSchema,
    position: Position<'a>,
    step: &Step,
) -> Option<Position<'a>> {
    match (position, step) {
        (Position::Typed(FieldType::List { item, .. }), Step::Item(_)) => {
            Some(Position::Typed(item))
        },
        (Position::Typed(FieldType::Input(name) | FieldType::Object(name)), Step::Field(key)) => {
            input_field(schema, name, key)
        },
        (Position::Named(name), step) => {
            let name = name.trim();
            let name = name.strip_suffix('!').unwrap_or(name).trim();
            match (name.strip_prefix('[').and_then(|s| s.strip_suffix(']')), step) {
                (Some(inner), Step::Item(_)) => Some(Position::Named(inner)),
                (None, Step::Field(key)) => input_field(schema, name, key),
                _ => None,
            }
        },
        _ => None,
    }
}

/// The type of the field `key` (its surface or its stored name) of input type `name`.
fn input_field<'a>(schema: &'a CompiledSchema, name: &str, key: &str) -> Option<Position<'a>> {
    schema
        .find_input_type(name)?
        .fields
        .iter()
        .find(|f| f.name == key || schema.display_name(&f.name) == key)
        .map(|f| Position::Named(f.field_type.as_str()))
}
