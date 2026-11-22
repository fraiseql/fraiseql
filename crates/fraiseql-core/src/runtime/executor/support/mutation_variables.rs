//! A mutation document's variables, held to the nullability half of § 5.8.5 (All Variable
//! Usages Are Allowed) as a query's are: a variable whose type admits a null is not used
//! where its argument's type does not.
//!
//! Judged per request, in the schema the caller may see, before the operation's first root
//! runs: a root the caller is not shown is not judged, and the runner refuses it as a root
//! the schema does not define, so the answer names nothing about it. The named-type half
//! of § 5.8.5 and § 6.1.2 (Coercing Variable Values) are the dispatch's, for every
//! operation type (`check_variables`, `check_variable_values`).
//!
//! The mutation runner holds every resolved value to its argument's type besides, for
//! every transport: REST, gRPC and MCP send no document, so this is the GraphQL half.

use super::{super::MutationRoot, classify::DocumentVariables};
use crate::{
    error::Result,
    runtime::{Executor, validate_variable_positions},
    schema::CompiledSchema,
    security::SecurityContext,
};

impl Executor {
    /// Refuse a variable of the mutation document whose declared type admits a null where
    /// its argument's type does not (§ 5.8.5), in `roots`, the operation's root fields, as
    /// `caller` sees the schema.
    ///
    /// # Errors
    ///
    /// [`FraiseQLError::Validation`](crate::error::FraiseQLError::Validation) naming the
    /// variable, its declared type, the argument and the argument's type.
    pub(in crate::runtime::executor) fn check_mutation_variable_positions(
        &self,
        roots: &[MutationRoot],
        document: &DocumentVariables,
        caller: Option<&SecurityContext>,
    ) -> Result<()> {
        if roots.is_empty() {
            return Ok(());
        }
        let full = &self.ctx.schema;
        let view = self.ctx.introspection.caller_schema(full, caller);
        mutation_variable_positions(view.as_deref().unwrap_or(full), roots, document)
    }
}

/// [`Executor::check_mutation_variable_positions`] in `schema`: the caller's view at
/// dispatch, the whole schema on the operator's explain surface.
///
/// # Errors
///
/// As [`Executor::check_mutation_variable_positions`].
pub(in crate::runtime::executor) fn mutation_variable_positions(
    schema: &CompiledSchema,
    roots: &[MutationRoot],
    document: &DocumentVariables,
) -> Result<()> {
    for root in roots {
        let Some(mutation) = schema.find_mutation(&root.name) else {
            continue;
        };
        let field_label = format!("Mutation.{}", schema.display_name(&mutation.name));
        validate_variable_positions(
            schema,
            &field_label,
            &mutation.arguments,
            &root.arguments,
            document.definitions(),
        )?;
    }
    Ok(())
}
