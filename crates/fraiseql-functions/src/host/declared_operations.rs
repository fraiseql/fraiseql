//! The operations a function declares it calls, and the check every host's `query`
//! op runs before forwarding a document.
//!
//! A function that declares `operations` may send a document only when every root
//! field of every operation in it is one it declared. Any other root field gets the
//! answer the executor gives a root field its schema does not have, so the function
//! cannot tell an operation it did not declare from one that does not exist.

use std::{collections::HashSet, sync::Arc};

use fraiseql_core::graphql::{
    document::{Document, OperationKind},
    types::FieldSelection,
};
use fraiseql_error::{FraiseQLError, Result};

/// A function's declared operations, ready to check a document against.
#[derive(Debug, Clone, Default)]
pub struct DeclaredOperations {
    function:   Arc<str>,
    operations: Option<Arc<[String]>>,
}

impl DeclaredOperations {
    /// The operations `function` declares: `None` admits any operation, and an empty
    /// list admits none.
    #[must_use]
    pub fn new(function: &str, operations: Option<Vec<String>>) -> Self {
        Self {
            function:   function.into(),
            operations: operations.map(Into::into),
        }
    }

    /// Admit `document` when every root field of every operation in it is declared.
    ///
    /// Root fields are read by name, not alias, with fragment spreads and inline
    /// fragments expanded. `__typename` is always admitted; `__schema` and `__type`
    /// are root fields like any other, so a function that declares its operations
    /// is refused them.
    ///
    /// A document that does not parse is admitted: the executor parses the same text
    /// through the same parse and refuses it with its own answer.
    ///
    /// # Errors
    ///
    /// Returns [`FraiseQLError::Validation`] for the first undeclared root field, in
    /// the words the executor uses for a root field its schema does not have, with no
    /// suggestion.
    pub fn admit(&self, document: &str) -> Result<()> {
        let Some(declared) = &self.operations else {
            return Ok(());
        };
        let Ok(parsed) = fraiseql_core::graphql::parse_graphql_document(document) else {
            return Ok(());
        };
        for operation in &parsed.operations {
            let mut roots = Vec::new();
            collect_roots(&operation.selections, &parsed, &mut HashSet::new(), &mut roots);
            let undeclared = roots
                .into_iter()
                .find(|name| *name != "__typename" && !declared.iter().any(|d| d == name));
            if let Some(name) = undeclared {
                tracing::debug!(
                    function = %self.function,
                    operation = %name,
                    "a function sent an operation it does not declare"
                );
                return Err(FraiseQLError::Validation {
                    message: format!("{} '{name}' not found in schema", kind_label(operation.kind)),
                    path:    None,
                });
            }
        }
        Ok(())
    }
}

/// The word the executor uses for a root field of this kind of operation.
const fn kind_label(kind: OperationKind) -> &'static str {
    match kind {
        OperationKind::Query => "Query",
        OperationKind::Mutation => "Mutation",
        OperationKind::Subscription => "Subscription",
    }
}

/// The root field names `selections` reach, in document order, through any fragment.
///
/// `visited` holds the fragments already expanded on this path, so a cycle ends the
/// walk; the executor refuses the cycle with its own answer.
fn collect_roots<'d>(
    selections: &'d [FieldSelection],
    document: &'d Document,
    visited: &mut HashSet<&'d str>,
    roots: &mut Vec<&'d str>,
) {
    for selection in selections {
        if selection.name.starts_with("...on ") {
            collect_roots(&selection.nested_fields, document, visited, roots);
        } else if let Some(fragment) = selection.name.strip_prefix("...") {
            let Some(definition) = document.fragments.iter().find(|f| f.name == fragment) else {
                continue;
            };
            if visited.insert(definition.name.as_str()) {
                collect_roots(&definition.selections, document, visited, roots);
                visited.remove(definition.name.as_str());
            }
        } else {
            roots.push(selection.name.as_str());
        }
    }
}

#[cfg(test)]
mod tests;
