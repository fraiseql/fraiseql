//! The types a request's selection is collected against, as the runtime answers it
//! ([`RuntimeTypes`]).
//!
//! A compiled schema declares no root type and no fact-table row type: its roots are its
//! queries, its fact tables' roots, its mutations and its subscriptions, under the names
//! introspection publishes, and its row types are derived from its fact tables. Every other
//! type is the schema's own ([`SchemaTypes`] for [`CompiledSchema`]).
//!
//! A Relay query's connection is typed as the runner answers it, from the one definition of
//! the surface ([`relay_surface`](crate::schema::relay_surface)), whether or not the schema
//! declares its types.
//!
//! Introspection (`__schema`, `__type`) and federation (`_service`, `_entities`) are not
//! among the roots: the executor dispatches them before a selection is collected.

use crate::{
    graphql::selection_tree::{FieldKind, SchemaTypes},
    schema::{
        CompiledSchema, MUTATION_TYPE_NAME, QUERY_TYPE_NAME, SUBSCRIPTION_TYPE_NAME,
        TypeDefinition,
        relay_surface::{
            CONNECTION_FIELDS, EDGE_FIELDS, PAGE_INFO_FIELDS, PAGE_INFO_TYPE, connection_type,
            edge_type,
        },
    },
};

/// A compiled schema's types, with the operation roots and the fact-table rows the runtime
/// answers.
pub struct RuntimeTypes<'s> {
    schema: &'s CompiledSchema,
}

/// A type of a Relay connection's surface, with the node type of the query it answers.
#[derive(Clone, Copy)]
enum Surface<'s> {
    Connection(&'s str),
    Edge(&'s str),
    PageInfo,
}

/// An operation root.
#[derive(Clone, Copy)]
enum Root {
    Query,
    Mutation,
    Subscription,
}

impl<'s> RuntimeTypes<'s> {
    /// The types of `schema`.
    pub const fn new(schema: &'s CompiledSchema) -> Self {
        Self { schema }
    }

    /// The root named `name`, where introspection publishes it.
    fn root(&self, name: &str) -> Option<Root> {
        if name == QUERY_TYPE_NAME {
            Some(Root::Query)
        } else if name == MUTATION_TYPE_NAME && !self.schema.mutations.is_empty() {
            Some(Root::Mutation)
        } else if name == SUBSCRIPTION_TYPE_NAME && !self.schema.subscriptions.is_empty() {
            Some(Root::Subscription)
        } else {
            None
        }
    }

    /// The type of a Relay connection's surface named `name`: a Relay query's connection or
    /// edge, or `PageInfo` where the schema has a Relay query.
    fn surface(&self, name: &str) -> Option<Surface<'s>> {
        let mut relay = self.schema.queries.iter().filter(|q| q.relay).peekable();
        if name == PAGE_INFO_TYPE {
            return relay.peek().is_some().then_some(Surface::PageInfo);
        }
        relay.find_map(|q| {
            let node = q.return_type.as_str();
            if name == connection_type(node) {
                Some(Surface::Connection(node))
            } else if name == edge_type(node) {
                Some(Surface::Edge(node))
            } else {
                None
            }
        })
    }

    /// The fact-table row type named `name`.
    fn fact_row(&self, name: &str) -> Option<&'s TypeDefinition> {
        self.schema.derived.fact_rows.iter().find(|t| t.name == name)
    }

    /// What the query root's field `field` holds, as the runtime answers it.
    fn query_field(&self, field: &str) -> Option<FieldKind> {
        let schema = self.schema;
        if field == "node" && schema.publishes_node() {
            return Some(FieldKind::Composite("Node".to_string()));
        }
        if let Some(root) = schema.fact_root(field) {
            return Some(root.row_type.clone().map_or(FieldKind::Leaf, FieldKind::Composite));
        }
        let query = schema.find_query(field)?;
        Some(if query.returns_count {
            FieldKind::Leaf
        } else if query.relay {
            FieldKind::Composite(connection_type(&query.return_type))
        } else {
            FieldKind::Composite(query.return_type.clone())
        })
    }
}

impl SchemaTypes for RuntimeTypes<'_> {
    fn possible_types(&self, name: &str) -> Option<Vec<String>> {
        if self.root(name).is_some()
            || self.surface(name).is_some()
            || self.fact_row(name).is_some()
        {
            return Some(vec![name.to_string()]);
        }
        SchemaTypes::possible_types(self.schema, name)
    }

    fn field_kind(&self, object: &str, field: &str) -> Option<FieldKind> {
        match self.root(object) {
            Some(Root::Query) => self.query_field(field),
            Some(Root::Mutation) => self
                .schema
                .find_mutation(field)
                .map(|m| FieldKind::Composite(m.return_type.clone())),
            Some(Root::Subscription) => self
                .schema
                .find_subscription(field)
                .map(|s| FieldKind::Composite(s.return_type.clone())),
            None => {
                if let Some(surface) = self.surface(object) {
                    let (fields, node) = match surface {
                        Surface::Connection(node) => (&CONNECTION_FIELDS[..], node),
                        Surface::Edge(node) => (&EDGE_FIELDS[..], node),
                        Surface::PageInfo => (&PAGE_INFO_FIELDS[..], ""),
                    };
                    let held = fields.iter().find(|f| f.name == field)?.holds;
                    return Some(
                        held.composite(node).map_or(FieldKind::Leaf, FieldKind::Composite),
                    );
                }
                match self.fact_row(object) {
                    Some(row) => row.selection_field_kind(field),
                    None => SchemaTypes::field_kind(self.schema, object, field),
                }
            },
        }
    }
}
