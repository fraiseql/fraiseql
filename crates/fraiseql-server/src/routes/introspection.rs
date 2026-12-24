//! Schema introspection endpoint.

#[cfg(all(test, feature = "auth"))]
mod tests;

use axum::{Json, extract::State, http::HeaderMap};
use serde::Serialize;
use tracing::debug;

use crate::{
    extractors::OptionalSecurityContext,
    routes::{
        api::schema::{Peer, SchemaReadRefusal, resolved_caller},
        graphql::AppState,
    },
};

/// Introspection response.
#[derive(Debug, Serialize)]
pub struct IntrospectionResponse {
    /// Schema types.
    pub types: Vec<TypeInfo>,

    /// Schema queries.
    pub queries: Vec<QueryInfo>,

    /// Schema mutations.
    pub mutations: Vec<MutationInfo>,
}

/// Type information.
#[derive(Debug, Serialize)]
pub struct TypeInfo {
    /// Type name.
    pub name: String,

    /// Type description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    /// Field count.
    pub field_count: usize,
}

/// Query information.
#[derive(Debug, Serialize)]
pub struct QueryInfo {
    /// Query name.
    pub name: String,

    /// Return type.
    pub return_type: String,

    /// Returns list.
    pub returns_list: bool,

    /// Query description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Mutation information.
#[derive(Debug, Serialize)]
pub struct MutationInfo {
    /// Mutation name.
    pub name: String,

    /// Return type.
    pub return_type: String,

    /// Mutation description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Introspection handler.
///
/// Returns schema structure for debugging and tooling, as the caller may see it: the
/// same view GraphQL introspection and the schema exports answer, so a type, query or
/// mutation whose `requires_role` the caller lacks is absent. The caller's identity is
/// resolved as every transport resolves it, since enrichment can add roles and refuses
/// a subject it does not know.
///
/// # Security Note
///
/// In production, this endpoint should be disabled or require authentication.
///
/// # Errors
///
/// [`SchemaReadRefusal`] when the caller's identity is denied or cannot be resolved, or its
/// tenant is not served here.
pub async fn introspection_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    peer: Peer,
    OptionalSecurityContext(security_context): OptionalSecurityContext,
) -> Result<Json<IntrospectionResponse>, SchemaReadRefusal> {
    debug!("Introspection requested");

    let (caller, executor) = resolved_caller(&state, &headers, peer, security_context).await?;
    let schema = executor.schema_for(caller.as_ref());

    let types: Vec<TypeInfo> = schema
        .types
        .iter()
        .map(|t| TypeInfo {
            name:        t.name.to_string(),
            description: t.description.clone(),
            field_count: t.fields.len(),
        })
        .collect();

    let queries: Vec<QueryInfo> = schema
        .queries
        .iter()
        .map(|q| QueryInfo {
            name:         schema.display_name(&q.name),
            return_type:  q.return_type.clone(),
            returns_list: q.returns_list,
            description:  q.description.clone(),
        })
        .collect();

    let mutations: Vec<MutationInfo> = schema
        .mutations
        .iter()
        .map(|m| MutationInfo {
            name:        schema.display_name(&m.name),
            return_type: m.return_type.clone(),
            description: m.description.clone(),
        })
        .collect();

    Ok(Json(IntrospectionResponse {
        types,
        queries,
        mutations,
    }))
}
