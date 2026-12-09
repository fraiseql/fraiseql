//! The schema every client transport is served from.

use std::collections::HashSet;

use super::CompiledSchema;
use crate::{
    schema::introspection::{IntrospectionResponses, reachable_types_from},
    security::role_gate::schema_without,
};

impl CompiledSchema {
    /// Whether any query or mutation is for functions only
    /// ([`Audience::Functions`](super::Audience::Functions)).
    #[must_use]
    pub fn has_function_only_operations(&self) -> bool {
        self.queries.iter().any(|q| !q.expose.is_public())
            || self.mutations.iter().any(|m| !m.expose.is_public())
    }

    /// The schema every client transport is served from: this one without its function-only
    /// operations, and without each declaration only they reached.
    ///
    /// A declaration is reached from the root operation types, the directives' arguments and
    /// the federation entities, through fields, arguments, input fields, interfaces and
    /// union members, as introspection walks it. One that nothing reached in this schema is
    /// kept, so the view equals the schema an author would get by deleting the function-only
    /// operations and what only they used.
    ///
    /// A schema without function-only operations is returned unchanged.
    #[must_use]
    pub fn public_view(&self) -> Self {
        if !self.has_function_only_operations() {
            return self.clone();
        }
        let public_query = |q: &super::QueryDefinition| q.expose.is_public();
        let public_mutation = |m: &super::MutationDefinition| m.expose.is_public();
        let operations_only =
            schema_without(self, public_query, public_mutation, |_| false, |_| false);
        let still_reached = reached(&operations_only);
        let dropped: HashSet<String> =
            reached(self).into_iter().filter(|name| !still_reached.contains(name)).collect();
        let mut view = schema_without(
            self,
            public_query,
            public_mutation,
            |t| dropped.contains(t.name.as_str()),
            |name| dropped.contains(name),
        );
        // A cost weight names a root as a document writes it.
        let function_only: HashSet<String> = self
            .queries
            .iter()
            .filter(|q| !q.expose.is_public())
            .map(|q| &q.name)
            .chain(self.mutations.iter().filter(|m| !m.expose.is_public()).map(|m| &m.name))
            .flat_map(|name| [name.clone(), self.display_name(name)])
            .collect();
        view.operation_cost_weights.retain(|root, _| !function_only.contains(root));
        view
    }
}

/// The names of the declarations a client can reach in `schema`.
fn reached(schema: &CompiledSchema) -> HashSet<String> {
    let entities: Vec<&str> = schema
        .federation
        .iter()
        .flat_map(|federation| &federation.entities)
        .map(|entity| entity.name.as_str())
        .collect();
    let introspection = IntrospectionResponses::build(schema);
    reachable_types_from(&introspection.schema_response["data"]["__schema"], &entities)
}
