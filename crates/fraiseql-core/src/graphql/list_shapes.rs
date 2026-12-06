//! Which fields of a schema read a page of rows, for the complexity score.
//!
//! A field with a selection scores `1 + subtree × multiplier`, the multiplier being the
//! page it reads. A page argument written on the field is that page. A list written with
//! none reads the default page, so it scores as one: the same request scores the same
//! whether or not its page is written. A field that reads one object (a to-one, a
//! connection's `edges`, whose page is its connection's) multiplies by 1.
//!
//! The shapes are keyed by `(parent type, field)`: one name can be a list on one type and
//! an object on another. A field the shapes do not know, below a type they do not know, or
//! below an abstract type's fragment they cannot place scores as a list: the score fails
//! toward the higher number, never toward 1.

use std::collections::HashMap;

use crate::{
    graphql::document::OperationKind,
    schema::{CompiledSchema, IntrospectionBuilder, IntrospectionType, TypeKind},
};

/// The highest multiplier a page scores (`PAGINATION_MULTIPLIER_CEILING` in
/// [`super::complexity`]): a page argument is clamped to it, and so is the default page.
const CEILING: usize = 100;

/// The page a Relay connection reads when it writes neither `first` nor `last`.
const RELAY_DEFAULT_PAGE: usize = 20;

/// One field's shape: what it multiplies by with no page argument, and the type its
/// selection is of.
#[derive(Debug, Clone)]
struct Shape {
    absent: usize,
    child:  Option<String>,
}

/// The shape of every field of a schema's object and interface types, and of its roots.
#[derive(Debug, Clone, Default)]
pub struct ListShapes {
    fields:       HashMap<(String, String), Shape>,
    query:        Option<String>,
    mutation:     Option<String>,
    subscription: Option<String>,
    /// What a list with no page argument multiplies by: the default page, clamped.
    default_page: usize,
}

impl ListShapes {
    /// The shapes of `schema`'s fields, a list with no page argument reading
    /// `max_page_size` rows (`None`: no ceiling, which scores the clamp).
    #[must_use]
    pub fn of_schema(schema: &CompiledSchema, max_page_size: Option<u32>) -> Self {
        let default_page = max_page_size
            .and_then(|n| usize::try_from(n).ok())
            .map_or(CEILING, |n| n.clamp(1, CEILING));
        let introspection = IntrospectionBuilder::build(schema);
        let mut shapes = Self {
            fields: HashMap::new(),
            query: Some(introspection.query_type.name.clone()),
            mutation: introspection.mutation_type.as_ref().map(|t| t.name.clone()),
            subscription: introspection.subscription_type.as_ref().map(|t| t.name.clone()),
            default_page,
        };
        for ty in &introspection.types {
            let (Some(name), Some(fields)) = (&ty.name, &ty.fields) else {
                continue;
            };
            // The schema's own description lists every type, field and argument once: they
            // are bounded by the schema, not by its rows.
            let meta = name.starts_with("__");
            for field in fields {
                let (list, child) = unwrap(&field.field_type);
                let absent = if list && !meta { default_page } else { 1 };
                shapes.insert(name, &field.name, absent, child);
            }
        }
        // A Relay connection reads its page; its `edges` are that page, not another.
        for query in schema.queries.iter().filter(|q| q.relay) {
            let connection = format!("{}Connection", query.return_type);
            let edge = format!("{}Edge", query.return_type);
            if let Some(root) = &shapes.query {
                let root = root.clone();
                shapes.insert(
                    &root,
                    &schema.display_name(&query.name),
                    RELAY_DEFAULT_PAGE.min(CEILING),
                    Some(connection.clone()),
                );
            }
            shapes.insert(&connection, "edges", 1, Some(edge));
        }
        // Introspection's entry points, which no type of the schema lists.
        if let Some(root) = shapes.query.clone() {
            shapes.insert(&root, "__schema", 1, Some("__Schema".to_string()));
            shapes.insert(&root, "__type", 1, Some("__Type".to_string()));
        }
        for (parent, field, child) in META {
            shapes.insert(parent, field, 1, Some((*child).to_string()));
        }
        shapes
    }

    fn insert(&mut self, parent: &str, field: &str, absent: usize, child: Option<String>) {
        self.fields
            .insert((parent.to_string(), field.to_string()), Shape { absent, child });
    }

    /// The type an operation of `kind` selects from, when the schema has that root.
    #[must_use]
    pub fn root(&self, kind: OperationKind) -> Option<&str> {
        match kind {
            OperationKind::Query => self.query.as_deref(),
            OperationKind::Mutation => self.mutation.as_deref(),
            OperationKind::Subscription => self.subscription.as_deref(),
        }
    }

    /// What `field` of `parent` multiplies by with no page argument, and the type its
    /// selection is of. A field these shapes do not know (or of a parent they do not)
    /// scores as a list of the ceiling's page, of a type unknown.
    #[must_use]
    pub fn field(&self, parent: Option<&str>, field: &str) -> (usize, Option<&str>) {
        parent
            .and_then(|parent| self.fields.get(&(parent.to_string(), field.to_string())))
            .map_or((CEILING, None), |shape| (shape.absent, shape.child.as_deref()))
    }

    /// What a list with no page argument multiplies by.
    #[must_use]
    pub const fn default_page(&self) -> usize {
        self.default_page
    }
}

/// The introspection types' object fields (GraphQL § 4.5), each reading one object.
const META: &[(&str, &str, &str)] = &[
    ("__Schema", "types", "__Type"),
    ("__Schema", "queryType", "__Type"),
    ("__Schema", "mutationType", "__Type"),
    ("__Schema", "subscriptionType", "__Type"),
    ("__Schema", "directives", "__Directive"),
    ("__Type", "fields", "__Field"),
    ("__Type", "interfaces", "__Type"),
    ("__Type", "possibleTypes", "__Type"),
    ("__Type", "enumValues", "__EnumValue"),
    ("__Type", "inputFields", "__InputValue"),
    ("__Type", "ofType", "__Type"),
    ("__Field", "args", "__InputValue"),
    ("__Field", "type", "__Type"),
    ("__InputValue", "type", "__Type"),
    ("__Directive", "args", "__InputValue"),
];

/// Whether a type reference is a list at any wrapping, and the named type it wraps.
fn unwrap(ty: &IntrospectionType) -> (bool, Option<String>) {
    let mut list = false;
    let mut current = ty;
    loop {
        match current.kind {
            TypeKind::List => list = true,
            TypeKind::NonNull => {},
            _ => return (list, current.name.clone()),
        }
        match &current.of_type {
            Some(inner) => current = inner,
            None => return (list, current.name.clone()),
        }
    }
}

#[cfg(test)]
#[path = "list_shapes_tests.rs"]
mod tests;
