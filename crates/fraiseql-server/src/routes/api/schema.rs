//! Schema export API endpoints.
//!
//! Provides endpoints for:
//! - Exporting compiled schema as GraphQL SDL (Schema Definition Language)
//! - Exporting schema as JSON for programmatic access
//!
//! Both describe the schema as the caller may see it, as GraphQL introspection does: a
//! `requires_role` operation or type is left out for a caller without the role. The
//! caller is the one the authentication layer admitted, so without
//! `schema_export_require_auth` every caller is anonymous and is answered the operations
//! no role gates. Its identity is resolved as every transport resolves it, since
//! enrichment can add roles and refuses a subject it does not know.

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use fraiseql_core::{
    schema::{
        CompiledSchema, DirectiveDefinition, EnumDefinition, InputObjectDefinition,
        InterfaceDefinition, MutationDefinition, QueryDefinition, SubscriptionDefinition,
        TypeDefinition, UnionDefinition,
    },
    security::{EnrichmentOutcome, SecurityContext},
};
use serde::Serialize;

use crate::{
    admission::{self, AdmissionPolicy, Refusal},
    extractors::OptionalSecurityContext,
    routes::{
        api::types::{ApiError, ApiResponse},
        graphql::AppState,
    },
};

/// Response containing GraphQL SDL schema.
#[derive(Debug, Serialize)]
pub struct GraphQLSchemaResponse {
    /// GraphQL Schema Definition Language (SDL) representation
    pub schema: String,
}

/// Response containing JSON-formatted schema.
#[derive(Debug, Serialize)]
pub struct JsonSchemaResponse {
    /// The schema's declarations, as the caller may see them.
    pub schema: SchemaExport,
}

/// What the JSON export serves: the schema's declarations and their SDL.
///
/// The compiled schema also carries the server's configuration, from rate limiting to the
/// OIDC client. The export names each declaration list it serves rather than serving the
/// compiled schema less what it should not, so a section added to the compiled schema is
/// served here only once it is added here.
#[derive(Debug, Serialize)]
pub struct SchemaExport {
    /// Object types.
    pub types:         Vec<TypeDefinition>,
    /// Enums.
    pub enums:         Vec<EnumDefinition>,
    /// Input object types.
    pub input_types:   Vec<InputObjectDefinition>,
    /// Interfaces.
    pub interfaces:    Vec<InterfaceDefinition>,
    /// Unions.
    pub unions:        Vec<UnionDefinition>,
    /// Queries.
    pub queries:       Vec<QueryDefinition>,
    /// Mutations.
    pub mutations:     Vec<MutationDefinition>,
    /// Subscriptions.
    pub subscriptions: Vec<SubscriptionDefinition>,
    /// Custom directives.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub directives:    Vec<DirectiveDefinition>,
    /// The stored SDL, when the caller sees the whole schema.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema_sdl:    Option<String>,
}

impl From<CompiledSchema> for SchemaExport {
    fn from(schema: CompiledSchema) -> Self {
        Self {
            types:         schema.types,
            enums:         schema.enums,
            input_types:   schema.input_types,
            interfaces:    schema.interfaces,
            unions:        schema.unions,
            queries:       schema.queries,
            mutations:     schema.mutations,
            subscriptions: schema.subscriptions,
            directives:    schema.directives,
            schema_sdl:    schema.schema_sdl,
        }
    }
}

/// The connection a schema read arrived on, when the server was started with its peer
/// addresses.
pub(crate) type Peer = Option<axum::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>;

/// The caller as admission identifies it, from the principal the auth layer produced, or
/// the refusal every transport answers a denied subject (403) or a resolver outage (503)
/// with. Admission records a refusal at `identify`, naming the client `headers` and `peer`
/// give by the server's proxy rule.
pub(crate) async fn resolved_caller(
    state: &AppState,
    headers: &HeaderMap,
    peer: Peer,
    caller: Option<SecurityContext>,
) -> Result<Option<SecurityContext>, ApiError> {
    let peer = peer.map(|axum::Extension(axum::extract::ConnectInfo(address))| address.ip());
    admission::identify(state, headers, peer, caller, &AdmissionPolicy::SCHEMA)
        .await
        .map(admission::Identified::into_security_context)
        .map_err(|refusal| match refusal {
            Refusal::IdentityUnavailable => {
                ApiError::new(EnrichmentOutcome::UNAVAILABLE_MESSAGE, "SERVICE_UNAVAILABLE")
            },
            // A denied subject. The schema policy reads no API key and runs no tenant step,
            // so no other refusal reaches here; were one to, it is refused all the same.
            _ => ApiError::new(EnrichmentOutcome::DENIED_MESSAGE, "FORBIDDEN"),
        })
}

/// Export compiled schema as GraphQL SDL.
///
/// Returns the schema in GraphQL Schema Definition Language (SDL) format.
/// This is human-readable and suitable for documentation, tools, and introspection.
///
/// Response format: `text/plain` (not JSON wrapped)
///
/// # Errors
///
/// Returns `ApiError` when the caller's identity is denied or cannot be resolved.
pub async fn export_sdl_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    peer: Peer,
    OptionalSecurityContext(caller): OptionalSecurityContext,
) -> Result<Response, ApiError> {
    let caller = resolved_caller(&state, &headers, peer, caller).await?;
    let schema_sdl = state.executor().schema_for(caller.as_ref()).raw_schema();
    Ok((StatusCode::OK, schema_sdl).into_response())
}

/// Export the schema's declarations as JSON: its types, operations and directives, as the
/// caller may see them, and their SDL ([`SchemaExport`]).
///
/// Useful for programmatic access and tooling. The server's configuration, which the
/// compiled schema carries too, is not part of it; `/admin/v1/schema` serves the whole
/// compiled schema to the admin token.
///
/// Response format: Standard JSON API response with data wrapper
///
/// # Errors
///
/// Returns `ApiError` when the caller's identity is denied or cannot be resolved.
pub async fn export_json_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    peer: Peer,
    OptionalSecurityContext(caller): OptionalSecurityContext,
) -> Result<Json<ApiResponse<JsonSchemaResponse>>, ApiError> {
    let caller = resolved_caller(&state, &headers, peer, caller).await?;
    let response = JsonSchemaResponse {
        schema: SchemaExport::from(state.executor().schema_for(caller.as_ref())),
    };

    Ok(Json(ApiResponse {
        status: "success".to_string(),
        data:   response,
    }))
}
