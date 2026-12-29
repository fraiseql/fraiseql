//! A relay query returns a Relay type.
//!
//! The Relay surface a query is answered through (`<T>Connection`, `<T>Edge`, `PageInfo`, and
//! `T` as a `Node`) is generated for the types marked `relay`
//! ([`inject_relay_types`](crate::compiler::relay::inject_relay_types)). A relay query whose
//! type is not one would publish a connection type the schema does not define.

use super::CompiledSchema;
use crate::schema::QueryDefinition;

impl CompiledSchema {
    /// Why the relay query `query` does not return a Relay type, or `None` when it does or is
    /// not a relay query: its type is an object type without the `relay` mark, an interface or
    /// a union (a Relay type is an object type), or a name the schema does not declare.
    #[must_use]
    pub fn relay_query_type_violation(&self, query: &QueryDefinition) -> Option<String> {
        if !query.relay {
            return None;
        }
        let (name, ty) = (&query.name, &query.return_type);
        let not_an_object = |kind: &str| {
            format!(
                "`{ty}` is {kind}, and a Relay type is an object type. Return an object type \
                 marked `relay`, or remove `relay` from the query"
            )
        };
        let problem = match self.find_type(ty) {
            Some(type_def) if type_def.relay => return None,
            Some(_) => format!(
                "`{ty}` is not marked `relay`. Mark `{ty}` `relay`, or remove `relay` from the \
                 query"
            ),
            None if self.find_interface(ty).is_some() => not_an_object("an interface"),
            None if self.find_union(ty).is_some() => not_an_object("a union"),
            None => format!("the schema declares no type `{ty}`"),
        };
        Some(format!(
            "relay query `{name}` returns `{ty}`, and its connection is generated only for a \
             Relay type: {problem}"
        ))
    }

    /// [`relay_query_type_violation`](Self::relay_query_type_violation) of every query, one
    /// message per relay query that does not return a Relay type. Called when a schema loads,
    /// in the compiler and at server boot, and by the server's boot gates for a schema handed
    /// over in memory.
    #[must_use]
    pub fn relay_query_type_violations(&self) -> Vec<String> {
        self.queries
            .iter()
            .filter_map(|query| self.relay_query_type_violation(query))
            .collect()
    }
}
