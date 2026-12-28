use fraiseql_core::{
    compiler::relay::GeneratedNameTaken, schema::CompiledSchema,
    utils::config_diagnostic::DiagnosticCode,
};

use crate::diagnostic::Diagnostic;

/// Refuse a Relay type that cannot back `id: ID!`, and a type declared under a name generated
/// for the Relay types, then give the schema its Relay surface
/// ([`fraiseql_core::compiler::relay::inject_relay_types`]: `PageInfo`, the `Node` interface,
/// and `XxxConnection`/`XxxEdge` per Relay type). A schema with a refused type is given
/// nothing.
pub(super) fn inject_relay_types(
    schema: &mut CompiledSchema,
    places: &super::Places,
) -> Vec<Diagnostic> {
    if !schema.types.iter().any(|t| t.relay) {
        return Vec::new();
    }

    // Enforce the Relay Node contract before forcing `implements Node`: a relay
    // type that cannot back `id: ID!` would otherwise yield a compiled schema that
    // `validate()` rejects with a swallowed "missing field 'id'". A type refused here is
    // refused once: nothing is injected.
    let mut refused = super::interface_conformance::node_id_refusals(
        schema.types.iter().filter(|t| t.relay),
        "relay = true requires `id: ID!` on every Relay type (the Relay Node interface requires it)",
        "remove `relay = true` from them",
        // Relay types are classified by the `relay` flag, not `sql_source`, and are not
        // pulled in via a mutation cascade — so no derivation/path annotation applies.
        |_| None,
        places,
    );
    refused.extend(
        fraiseql_core::compiler::relay::generated_names_taken(schema)
            .iter()
            .map(|taken| name_taken(taken, places)),
    );
    if !refused.is_empty() {
        return refused;
    }

    match fraiseql_core::compiler::relay::inject_relay_types(schema) {
        Ok(()) => Vec::new(),
        Err(taken) => taken.iter().map(|taken| name_taken(taken, places)).collect(),
    }
}

/// The refusal of a type declared under a name the Relay surface generates.
fn name_taken(taken: &GeneratedNameTaken, places: &super::Places) -> Diagnostic {
    let message = match taken {
        GeneratedNameTaken::OfType {
            declared,
            relay_type,
            with: [sibling, page_info],
        } => format!(
            "`{declared}` is generated for the Relay type `{relay_type}` (`relay = true`), with \
             `{sibling}` and `{page_info}`; a schema may not declare it.\nFix: rename the \
             declared type, or remove `relay = true` from `{relay_type}`."
        ),
        GeneratedNameTaken::PageInfo { relay_types } => {
            let relay_types =
                relay_types.iter().map(|t| format!("`{t}`")).collect::<Vec<_>>().join(", ");
            format!(
                "`{}` is generated for the schema's Relay types ({relay_types}); a schema with a \
                 Relay type may not declare it.\nFix: rename the declared type, or remove \
                 `relay = true` from {relay_types}.",
                taken.declared()
            )
        },
    };
    Diagnostic::error(DiagnosticCode::SchemaConflict, places.of_type(taken.declared()), message)
}
