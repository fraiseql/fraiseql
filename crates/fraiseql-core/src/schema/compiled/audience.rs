//! Who may name an operation: every client, or only functions.

use serde::{Deserialize, Serialize};

/// Who may call a query or mutation.
///
/// [`Functions`](Self::Functions) is an operation only functions call, through the query
/// bridge, under their `run_as` identity. A client cannot tell it from an operation that
/// does not exist: the schema every client transport is served from does not contain it.
/// Every other gate on the operation (`requires_role`, scopes, `inject_params`) still
/// applies to the function that calls it.
///
/// Serialized as `"expose": "functions"`; [`Public`](Self::Public), the default, is not
/// written, so a schema with no function-only operation serializes as it did before the
/// field existed.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum OperationAudience {
    /// Every client transport may call it.
    #[default]
    Public,
    /// Only functions may call it.
    Functions,
}

impl OperationAudience {
    /// Whether every client transport may call the operation.
    #[must_use]
    pub const fn is_public(&self) -> bool {
        matches!(self, Self::Public)
    }
}
