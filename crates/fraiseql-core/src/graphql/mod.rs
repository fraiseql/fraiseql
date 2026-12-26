//! GraphQL parsing and query processing.
//!
//! This module provides runtime GraphQL query handling:
//! - Query parsing via `graphql-parser` crate
//! - Fragment resolution and expansion
//! - Directive evaluation (@skip, @include)
//! - Fragment cycle detection
//!
//! # Architecture
//!
//! ```text
//! Incoming GraphQL Query
//!         │
//!         ▼
//!   ┌─────────────┐
//!   │   Parser    │  ← graphql-parser crate
//!   └──────┬──────┘
//!          │ ParsedQuery
//!          ▼
//!   ┌─────────────┐
//!   │  Fragment   │  ← Cycle detection
//!   │  Validator  │
//!   └──────┬──────┘
//!          │
//!          ▼
//!   ┌───────────────────────────────┐
//!   │        selection_set          │  ← the one routine every entry point
//!   │                               │    uses: `/graphql`, the multi-root
//!   │  Fragment Resolver            │    fan-out, `node(id:)`, mutations
//!   │    ← spread expansion, with   │
//!   │      the spread's directives  │
//!   │      carried onto the fields  │
//!   │      it contributes (#826)    │
//!   │             │                 │
//!   │             ▼                 │
//!   │  Directive Evaluator          │
//!   │    ← @skip/@include           │
//!   └──────────────┬────────────────┘
//!          │ Final field list
//!          ▼
//!     SQL Generation
//! ```
//!
//! Expansion runs first, but it is **not** allowed to discard what it expands:
//! a spread's own `@skip`/`@include` travels onto every field the spread
//! contributes, so the evaluator downstream still sees it. Expansion depends
//! only on the document and is therefore cacheable; directive evaluation needs
//! the request's variables and is not.
//!
//! # Example
//!
//! ```no_run
//! // Requires: fraiseql_core graphql module (internal types).
//! use fraiseql_core::graphql::{parse_query, FragmentResolver, DirectiveEvaluator};
//! # fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let query = r#"
//!     fragment UserFields on User { id name }
//!     query { users { ...UserFields } }
//! "#;
//!
//! let parsed = parse_query(query)?;
//! let resolver = FragmentResolver::new(&parsed.fragments);
//! let resolved = resolver.resolve_spreads(&parsed.selections)?;
//! # Ok(())
//! # }
//! ```

// ============================================================================
// Module declarations
// ============================================================================

/// GraphQL AST types for query representation.
pub mod types;

/// The executable document a request sends, read once into fraiseql's model.
pub mod document;

/// Selecting the operation to execute (§ 6.1).
pub mod parser;

/// The `value_json` encoding shared by every consumer of an inline argument.
pub mod value_json;

/// Fragment resolution and expansion.
pub mod fragment_resolver;

/// Directive evaluation (@skip, @include).
pub mod directive_evaluator;

/// The shared selection-resolution routine used by every entry point.
pub mod selection_set;

mod root_fragments;

/// Inline fragments that apply wherever they stand, read into their selection set.
pub mod concrete_fragments;

/// Every fragment's type condition names a type the schema has, which can apply there.
pub mod fragment_conditions;

/// Selections of one response key can merge into one field (GraphQL § 5.3.2).
pub mod field_merging;

/// Field-existence validation for a resolved selection set (GraphQL § 5.3.1).
pub mod selection_validation;

/// Query complexity analysis and `DoS` prevention.
pub mod complexity;

/// Which pagination argument a root pages by, for the runner and the score alike.
pub mod page_argument;

/// Which fields of a schema read a page of rows, for the complexity score.
pub mod list_shapes;

/// `@defer`: splitting a resolved response into immediate and deferred payloads.
pub mod defer;

/// The list an `_entities` field's `representations` argument is bound to.
pub mod entities_argument;

/// Nested `@stream`: splitting an already-resolved list into delivery chunks.
pub mod stream_split;

/// An operation's selection, collected once into a typed tree.
pub mod selection_tree;

// ============================================================================
// Re-exports for convenient access
// ============================================================================

#[cfg(any(test, feature = "test-utils"))]
pub use complexity::document_parses_on_this_thread;
pub use complexity::{
    ComplexityConfig, ComplexityValidationError, DEFAULT_MAX_ALIASES, DirectReadProjection,
    DocumentCache, DocumentParse, MAX_VARIABLES_COUNT, QueryMetrics, RequestValidator,
    SharedDocument, document_scope, estimate_direct_read_cost, estimate_query_cost,
    estimate_query_cost_without_schema, parse_graphql_document,
};
pub use defer::DeferredPayload;
pub use directive_evaluator::{
    DirectiveError, DirectiveEvaluator, DirectiveHandler, DirectiveResult, EvaluationContext,
    OperationType,
};
pub use fragment_resolver::{FragmentError, FragmentResolver};
pub use parser::{
    operation_selection_error, parse_query, parse_query_with_operation_name,
    parse_selected_operation,
};
pub use selection_set::SelectionError;
pub use selection_validation::{validate_leaf_field_selections, validate_selection_set};
pub use types::{
    Arguments, Directive, DuplicateArgument, FieldSelection, FragmentDefinition, GraphQLArgument,
    GraphQLType, ParsedQuery, VariableDefinition,
};

// ============================================================================
// Test modules
// ============================================================================

#[cfg(test)]
mod tests;

#[cfg(test)]
mod parse_ban_tests;

#[cfg(test)]
mod fragment_uniqueness_tests;

#[cfg(test)]
mod argument_uniqueness_tests;
#[cfg(test)]
mod arguments_tests;
#[cfg(test)]
mod directive_ban_tests;
#[cfg(test)]
mod document_rule_kind_tests;
