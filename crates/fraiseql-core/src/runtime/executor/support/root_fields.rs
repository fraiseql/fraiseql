//! The root fields a request executes: GraphQL § 6.3.2 `CollectFields`, at the root.
//!
//! An operation's root fields are its selection set's top level, with every fragment at the
//! root already expanded when the document was parsed, each field carrying the `@skip` and
//! `@include` of the spreads it came through. Which of them a request executes depends on
//! those directives and on its variables, and on nothing else, so it is decided here, once,
//! and every root dispatch reads the answer: the mutation roots, the introspection roots, a
//! root `__typename`, a `node` root. A runner that decided it again would be a second copy
//! of the rule, and the mutation dispatch, which had none, executed (and wrote through) a
//! root the client had left out.

use std::collections::HashSet;

use crate::{error::Result, graphql::FieldSelection};

/// An operation's root fields, as written, without their selection sets: what decides
/// which of them execute.
#[derive(Debug)]
pub(in crate::runtime::executor) struct RootFields {
    roots: Vec<FieldSelection>,
}

impl RootFields {
    /// The root fields of an operation whose root selection set is `selections`.
    pub(in crate::runtime::executor) fn of(selections: &[FieldSelection]) -> Self {
        Self {
            roots: selections
                .iter()
                .map(|root| FieldSelection {
                    nested_fields: Vec::new(),
                    ..root.clone()
                })
                .collect(),
        }
    }

    /// The response keys of the root fields `variables` keep: those whose `@skip` and
    /// `@include` all admit them, the conditions read from `variables`.
    ///
    /// # Errors
    ///
    /// [`FraiseQLError::Validation`](crate::error::FraiseQLError::Validation) when a
    /// condition names a variable the request does not supply, or is not a boolean.
    pub(in crate::runtime::executor) fn kept(
        &self,
        variables: Option<&serde_json::Value>,
    ) -> Result<HashSet<String>> {
        let variables = crate::graphql::selection_set::variables_map(variables);
        Ok(crate::graphql::selection_set::filter(&self.roots, &variables)?
            .iter()
            .map(|root| root.response_key().to_string())
            .collect())
    }
}
