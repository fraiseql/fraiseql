use fraiseql_core::schema::CompiledSchema;

/// Refuse a Relay type that cannot back `id: ID!`, then give the schema its Relay surface
/// ([`fraiseql_core::compiler::relay::inject_relay_types`]: `PageInfo`, the `Node` interface,
/// and `XxxConnection`/`XxxEdge` per Relay type). A schema with a refused type is given
/// nothing.
pub(super) fn inject_relay_types(
    schema: &mut CompiledSchema,
    places: &super::Places,
) -> Vec<crate::diagnostic::Diagnostic> {
    if !schema.types.iter().any(|t| t.relay) {
        return Vec::new();
    }

    // Enforce the Relay Node contract before forcing `implements Node`: a relay
    // type that cannot back `id: ID!` would otherwise yield a compiled schema that
    // `validate()` rejects with a swallowed "missing field 'id'". A type refused here is
    // refused once: nothing is injected.
    let refused = super::interface_conformance::node_id_refusals(
        schema.types.iter().filter(|t| t.relay),
        "relay = true requires `id: ID!` on every Relay type (the Relay Node interface requires it)",
        "remove `relay = true` from them",
        // Relay types are classified by the `relay` flag, not `sql_source`, and are not
        // pulled in via a mutation cascade — so no derivation/path annotation applies.
        |_| None,
        places,
    );
    if !refused.is_empty() {
        return refused;
    }

    fraiseql_core::compiler::relay::inject_relay_types(schema);
    Vec::new()
}
