//! Shared `id: ID!` conformance enforcement for the Node-style interfaces that the
//! compiler auto-implements on entities: `CascadeNode` (graphql-cascade) and `Node`
//! (Relay).
//!
//! Both interfaces declare `id: ID!` and are force-added to entities by their
//! synthesis passes ([`super::cascade_types`], [`super::relay`]). An entity that
//! does not expose `id: ID!` cannot back the interface, so the pass refuses each such
//! type, and synthesizes nothing — rather than emit a schema that later fails the
//! compiled-schema validator with a swallowed "missing field 'id'" (the invariant: no
//! synthesis pass may produce IR that `validate()` rejects).

use fraiseql_core::{
    schema::{FieldType, TypeDefinition},
    utils::config_diagnostic::DiagnosticCode,
};

use super::Places;
use crate::diagnostic::Diagnostic;

/// Why a type fails the Node-style `id: ID!` contract.
enum IdDefect {
    /// Has an `id` field, but not of type `ID` (e.g. `UUID`).
    WrongType(String),
    /// No `id` field at all.
    Missing,
}

/// A type conforms to the Node-style interface field `id: ID!` iff it has a field
/// named `id` of type [`FieldType::Id`].
///
/// Nullability is intentionally *not* required — this mirrors the compiled-schema
/// validator's own interface-conformance rule, which compares only field name and
/// type. Tightening it here would reject schemas that compile today.
fn id_defect(ty: &TypeDefinition) -> Option<IdDefect> {
    match ty.fields.iter().find(|f| f.name == "id") {
        Some(f) if f.field_type == FieldType::Id => None,
        Some(f) => Some(IdDefect::WrongType(f.field_type.to_graphql_string())),
        None => Some(IdDefect::Missing),
    }
}

/// One refusal per type of `entities` that cannot back a Node-style interface
/// (`id: ID!`), at the type's `fields`; empty when every entity conforms.
///
/// `lead` is the opening sentence (names the feature + the interface contract);
/// `remedy` completes the `Fix:` line's "or …" clause. `annotate` supplies an optional
/// per-offender note — the caller uses it to explain *why* the type was classified an
/// entity and *how* it was reached (#653). Entities are reported in iteration order so
/// the list is deterministic.
pub(super) fn node_id_refusals<'a>(
    entities: impl Iterator<Item = &'a TypeDefinition>,
    lead: &str,
    remedy: &str,
    annotate: impl Fn(&TypeDefinition) -> Option<String>,
    places: &Places,
) -> Vec<Diagnostic> {
    entities
        .filter_map(|ty| id_defect(ty).map(|defect| (ty, defect)))
        .map(|(ty, defect)| {
            let name = ty.name.to_string();
            let mut line = match defect {
                IdDefect::WrongType(actual) => {
                    format!("  - Type '{name}': `id` is {actual}, not ID")
                },
                IdDefect::Missing => format!("  - Type '{name}': no `id` field"),
            };
            if let Some(note) = annotate(ty) {
                line.push_str("\n      ");
                line.push_str(&note);
            }
            let message =
                format!("{lead}:\n{line}\nFix: expose `id: ID!` on each type, or {remedy}.");
            Diagnostic::error(
                DiagnosticCode::Missing,
                format!("{}.fields", places.of_type(&name)),
                message,
            )
        })
        .collect()
}
