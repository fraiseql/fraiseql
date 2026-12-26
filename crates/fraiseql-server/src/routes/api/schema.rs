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
//!
//! Under a tenancy runtime the schema is the caller's tenant's, resolved and refused as
//! `/graphql` resolves and refuses it; a request that resolves no tenant reads the default
//! schema.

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
    security::{AdmittedCaller, EnrichmentOutcome, SecurityContext},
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

/// Why a schema read is refused.
#[derive(Debug)]
pub enum SchemaReadRefusal {
    /// The caller's identity is denied (403) or cannot be resolved (503).
    Identity(ApiError),
    /// The caller's tenant is not served here: suspended (503 with `Retry-After`), not
    /// registered (403), or not named on a host no tenant is served on (421). Answered as
    /// `/graphql` answers the same tenant.
    Tenant(crate::error::ErrorResponse),
}

impl IntoResponse for SchemaReadRefusal {
    fn into_response(self) -> Response {
        match self {
            Self::Identity(error) => error.into_response(),
            Self::Tenant(error) => error.into_response(),
        }
    }
}

impl From<Refusal> for SchemaReadRefusal {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::IdentityUnavailable => Self::Identity(ApiError::new(
                EnrichmentOutcome::UNAVAILABLE_MESSAGE,
                "SERVICE_UNAVAILABLE",
            )),
            Refusal::Tenant(error) => {
                Self::Tenant(crate::error::GraphQLError::from_fraiseql_error(&error).into())
            },
            Refusal::Dispatch(error) => {
                Self::Tenant(crate::routes::graphql::handler::tenant_dispatch_error(&error).into())
            },
            // A denied subject. The schema policy reads no API key and charges no cost, so
            // no other refusal reaches here; were one to, it is refused all the same.
            _ => Self::Identity(ApiError::new(EnrichmentOutcome::DENIED_MESSAGE, "FORBIDDEN")),
        }
    }
}

/// The executor of the tenant a schema read runs as, which holds the schema it answers.
pub(crate) type TenantExecutor = arc_swap::Guard<std::sync::Arc<fraiseql_core::runtime::Executor>>;

/// The caller as admission identifies it, from the principal the auth layer produced, and
/// the executor of the tenant it runs as, whose schema the read answers: the default
/// executor when the request resolves no tenant. Refused as every transport refuses a
/// denied subject (403), a resolver outage (503), or a tenant that is suspended, not
/// registered or not named on a host no tenant is served on. Admission records each refusal
/// at the step that refuses, naming the client `headers` and `peer` give by the server's
/// proxy rule.
pub(crate) async fn resolved_caller(
    state: &AppState,
    headers: &HeaderMap,
    peer: Peer,
    caller: Option<SecurityContext>,
) -> Result<(Option<SecurityContext>, TenantExecutor), SchemaReadRefusal> {
    let peer = peer.map(|axum::Extension(axum::extract::ConnectInfo(address))| address.ip());
    let identified =
        admission::identify(state, headers, peer, caller, &AdmissionPolicy::SCHEMA).await?;
    // The tenant is resolved as `/graphql` resolves it, and refused here as there. Reading
    // its executor charges none of its quotas.
    let executor = identified.tenant(state, headers)?.executor(state)?;
    Ok((identified.into_caller().map(AdmittedCaller::into_context), executor))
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
/// [`SchemaReadRefusal`] when the caller's identity is denied or cannot be resolved, or its
/// tenant is not served here.
pub async fn export_sdl_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    peer: Peer,
    OptionalSecurityContext(caller): OptionalSecurityContext,
) -> Result<Response, SchemaReadRefusal> {
    let (caller, executor) = resolved_caller(&state, &headers, peer, caller).await?;
    let schema_sdl = executor.schema_for(caller.as_ref()).raw_schema();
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
/// [`SchemaReadRefusal`] when the caller's identity is denied or cannot be resolved, or its
/// tenant is not served here.
pub async fn export_json_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    peer: Peer,
    OptionalSecurityContext(caller): OptionalSecurityContext,
) -> Result<Json<ApiResponse<JsonSchemaResponse>>, SchemaReadRefusal> {
    let (caller, executor) = resolved_caller(&state, &headers, peer, caller).await?;
    let response = JsonSchemaResponse {
        schema: SchemaExport::from(executor.schema_for(caller.as_ref())),
    };

    Ok(Json(ApiResponse {
        status: "success".to_string(),
        data:   response,
    }))
}
