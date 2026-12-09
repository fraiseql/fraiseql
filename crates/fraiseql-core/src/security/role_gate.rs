//! The one definition of what `requires_role` means (#1122).
//!
//! `QueryDefinition::requires_role` and `MutationDefinition::requires_role` are
//! documented as "only users whose `SecurityContext.roles` contains this role",
//! and callers who lack it receive the operation's *absence* — `"not found in
//! schema"`, never `FORBIDDEN` — so that a refusal cannot be used to enumerate
//! which roles exist.
//!
//! Both halves of that sentence used to be re-implemented at each gate. Five
//! copies agreed; a sixth, in the REST resolver, tested `SecurityContext.scopes`
//! instead of `roles` and answered `403`. It got both halves wrong in opposite
//! directions: a token holding the *role* was refused a query it is entitled to,
//! and a token holding a same-named *scope* was served one it is not — the REST
//! read chokepoints (`resolve_root_read`, `count_rows`) carried no role gate of
//! their own, so nothing downstream caught it.
//!
//! Hence a function rather than a convention. A gate that means different things
//! on different transports is not a gate.

use crate::{
    error::{FraiseQLError, Result},
    schema::{CompiledSchema, MutationDefinition, QueryDefinition, TypeDefinition},
    security::SecurityContext,
};

/// Whether a caller may run an operation gated by `required`: `None` is ungated, and an
/// anonymous caller holds no role.
///
/// [`enforce_requires_role`] refuses on it, and introspection lists an operation on it,
/// so an operation a caller is told does not exist is also one it is not shown.
#[must_use]
pub fn caller_holds(required: Option<&str>, security_context: Option<&SecurityContext>) -> bool {
    required
        .is_none_or(|role| security_context.is_some_and(|ctx| ctx.roles.iter().any(|r| r == role)))
}

/// The schema as `caller` may see it.
///
/// It lacks the queries and mutations the caller may not run, the types whose role it
/// lacks, those types' union memberships, and the fact tables read as them with their roots
/// and row types. A stored SDL names every declaration, so it
/// is dropped when anything is hidden.
///
/// Introspection and the schema exports describe the schema through this one answer, so
/// what a caller is shown and what it may run agree.
///
/// Loading lowers a type's role onto every operation that returns it, and refuses a field
/// that reaches a role-gated type from a type not gated the same way. Every operation or
/// field that reaches a hidden type is therefore itself hidden, and an interface's possible
/// types are read from `types`, so neither needs a pass of its own.
#[must_use]
pub fn visible_schema(schema: &CompiledSchema, caller: Option<&SecurityContext>) -> CompiledSchema {
    visible_schema_where(schema, |required| caller_holds(required, caller))
}

/// The schema as seen by whoever `holds` the roles it answers `true` for, as
/// [`visible_schema`] describes; `holds` is asked about `None` too, and must answer `true`.
#[must_use]
pub(crate) fn visible_schema_where(
    schema: &CompiledSchema,
    holds: impl Fn(Option<&str>) -> bool,
) -> CompiledSchema {
    schema_without(
        schema,
        |q| holds(q.requires_role.as_deref()),
        |m| holds(m.requires_role.as_deref()),
        |t| !holds(t.requires_role.as_deref()),
        |_| false,
    )
}

/// `schema` keeping the queries and mutations `keep_query` and `keep_mutation` keep, and
/// dropping each type `drop_type` drops and each enum, input type, interface or union
/// whose name `drop_named` drops.
///
/// A dropped type leaves the unions it is a member of, and takes the fact tables read as it,
/// with their roots and row types. A stored SDL names every declaration, so it is cleared
/// when anything is dropped.
pub(crate) fn schema_without(
    schema: &CompiledSchema,
    keep_query: impl Fn(&QueryDefinition) -> bool,
    keep_mutation: impl Fn(&MutationDefinition) -> bool,
    drop_type: impl Fn(&TypeDefinition) -> bool,
    drop_named: impl Fn(&str) -> bool,
) -> CompiledSchema {
    let mut visible = schema.clone();
    visible.queries.retain(|q| keep_query(q));
    visible.mutations.retain(|m| keep_mutation(m));
    visible.types.retain(|t| !drop_type(t));
    visible.enums.retain(|e| !drop_named(&e.name));
    visible.input_types.retain(|i| !drop_named(&i.name));
    visible.interfaces.retain(|i| !drop_named(&i.name));
    visible.unions.retain(|u| !drop_named(&u.name));
    let dropped_named = visible.enums.len() < schema.enums.len()
        || visible.input_types.len() < schema.input_types.len()
        || visible.interfaces.len() < schema.interfaces.len()
        || visible.unions.len() < schema.unions.len();
    let hidden: Vec<&str> =
        schema.types.iter().filter(|t| drop_type(t)).map(|t| t.name.as_str()).collect();
    for union in &mut visible.unions {
        union.member_types.retain(|member| !hidden.contains(&member.as_str()));
    }
    // A fact table is read as its linked type: its roots and their row types go with it.
    visible
        .fact_tables
        .retain(|_, table| table.type_name.as_deref().is_none_or(|name| !hidden.contains(&name)));
    let hidden_rows: Vec<&str> = schema
        .derived
        .fact_roots
        .iter()
        .filter(|root| !visible.fact_tables.contains_key(&root.fact_table))
        .filter_map(|root| root.row_type.as_deref())
        .collect();
    visible
        .derived
        .fact_roots
        .retain(|root| visible.fact_tables.contains_key(&root.fact_table));
    visible
        .derived
        .fact_rows
        .retain(|row| !hidden_rows.contains(&row.name.as_str()));
    // The operation indexes hold positions into the lists just filtered.
    if visible.queries.len() < schema.queries.len()
        || visible.mutations.len() < schema.mutations.len()
    {
        visible.index_operations();
    }
    if visible.queries.len() < schema.queries.len()
        || visible.mutations.len() < schema.mutations.len()
        || !hidden.is_empty()
        || dropped_named
    {
        visible.schema_sdl = None;
    }
    // The operations left have moved: their lookups index the positions they now hold.
    visible.index_operations();
    visible
}

/// Refuse the operation unless the caller holds `required`, hiding its existence.
///
/// `operation_kind` is `"Query"` or `"Mutation"`, used verbatim in the message a
/// client reads. `None` for `required` is an ungated operation and always passes.
///
/// # Errors
///
/// Returns [`FraiseQLError::Validation`] reporting the operation as absent — not
/// [`FraiseQLError::Authorization`]. The distinction is the point: `FORBIDDEN`
/// confirms that the named operation exists and that some role reaches it, which
/// is exactly what role enumeration needs.
pub fn enforce_requires_role(
    operation_kind: &str,
    operation_name: &str,
    required: Option<&str>,
    security_context: Option<&SecurityContext>,
) -> Result<()> {
    if caller_holds(required, security_context) {
        return Ok(());
    }
    Err(FraiseQLError::Validation {
        message: format!("{operation_kind} '{operation_name}' not found in schema"),
        path:    None,
    })
}

#[cfg(test)]
mod tests;
