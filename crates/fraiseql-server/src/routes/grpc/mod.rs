//! gRPC transport — row-shaped view queries via protobuf wire encoding.
//!
//! This module implements a tonic gRPC service that accepts protobuf
//! requests, translates filters into a WHERE clause via
//! `GenericWhereGenerator`, calls `DatabaseAdapter::execute_row_query()`,
//! and encodes the resulting `ColumnValue` rows into protobuf responses.
//!
//! The service is built dynamically from the compiled schema's descriptor pool
//! at server startup — no generated Rust protobuf code is needed.

pub mod handler;
pub mod streaming;

use std::{convert::Infallible, sync::Arc};

use fraiseql_core::security::{OidcValidator, SecurityContext};
use fraiseql_error::FraiseQLError;
use handler::{RpcDispatchTable, build_dispatch_table};
use prost::Message as _;
use prost_reflect::DescriptorPool;
use tonic::{body::Body as TonicBody, server::NamedService};
use tracing::{Instrument as _, debug, info, info_span, warn};

use crate::{
    admission::{Origin, Refusal, audit},
    middleware::{
        RateLimiter,
        oidc_auth::{ABSENT, MALFORMED, STEP as AUTHENTICATE},
    },
    tenancy::registry::TenantExecutorRegistry,
};

/// The step an identity refusal is recorded at.
#[cfg(feature = "auth")]
const IDENTIFY: &str = audit::IDENTIFY;

// ---------------------------------------------------------------------------
// Service bundle returned by `GrpcServiceBuilder::build()`
// ---------------------------------------------------------------------------

/// Bundle of services produced by [`GrpcServiceBuilder::build()`].
///
/// Contains the dynamic gRPC service, optional descriptor bytes for
/// reflection, and the fully-qualified service name.
pub struct GrpcServices {
    /// The dynamic gRPC service that dispatches RPCs.
    pub service:                     DynamicGrpcService,
    /// Raw `FileDescriptorSet` bytes for building reflection at serve time.
    /// Present when `GrpcConfig.reflection` is true.
    pub reflection_descriptor_bytes: Option<Vec<u8>>,
    /// Fully-qualified service name (e.g., `"fraiseql.v1.FraiseQLService"`).
    pub service_name:                String,
}

// ---------------------------------------------------------------------------
// Dynamic gRPC service
// ---------------------------------------------------------------------------

/// A dynamically-built tonic gRPC service that routes requests to row-shaped
/// view queries based on the compiled schema and protobuf descriptors.
///
/// Unlike generated tonic services, this service is constructed at runtime from
/// a [`DescriptorPool`] loaded from `[grpc] descriptor_path`: a `FileDescriptorSet`
/// built from the project's `.proto` with `protoc --descriptor_set_out`. Its methods are
/// the served surface.
pub struct DynamicGrpcService {
    /// The **configured** executor — every read and every write (#1330, #1351).
    ///
    /// Supplied by the caller rather than built here: `Executor::new` would use
    /// `RuntimeConfig::default()`, so the `Authorizer`, the RLS policy and the
    /// `before:mutation` gate would all be absent — the transport would converge
    /// at the chokepoint and find half the gates missing, which is #1333's shape.
    executor:        Arc<fraiseql_core::runtime::Executor>,
    /// RPC method → operation metadata dispatch table.
    dispatch:        Arc<RpcDispatchTable>,
    /// Protobuf descriptor pool (for decoding/encoding dynamic messages).
    pool:            Arc<DescriptorPool>,
    /// Fully-qualified service name (e.g., `"fraiseql.v1.FraiseQLService"`).
    service_name:    Arc<str>,
    /// Optional OIDC validator for JWT authentication.
    /// When present, incoming requests must carry a valid `authorization`
    /// metadata header (`Bearer <jwt>`). The validated token is converted
    /// into a [`SecurityContext`] that drives RLS WHERE clause injection.
    oidc_validator:  Option<Arc<OidcValidator>>,
    /// Optional shared rate limiter (same instance used by GraphQL/REST).
    /// When present, requests are throttled per-IP and per-user before dispatch.
    rate_limiter:    Option<Arc<RateLimiter>>,
    /// What a principal resolves against (#1336, #1632): `AppState::identity`, passed in
    /// for the same reason `executor` is: this transport is mounted by an embedder, and
    /// anything it builds for itself is a copy that drifts from the one the deployment
    /// configured.
    #[cfg(feature = "auth")]
    identity:        crate::identity::RequestIdentity,
    /// The deployment's token-revocation store (GHSA-7482-9g53-rj7f), checked after a
    /// token validates, as both HTTP auth middlewares check it.
    revocation:      Option<Arc<crate::token_revocation::TokenRevocationManager>>,
    /// The deployment's error sanitizer (#1638): the instance `/graphql` uses, passed in
    /// rather than built here, so a status message carries what a GraphQL error would.
    error_sanitizer: Arc<crate::config::ErrorSanitizer>,
    /// The tenant registry whose cost budgets a call is charged to, keyed on the
    /// authenticated principal's tenant claim. A call is refused while it serves tenants.
    cost_budgets:    Option<Arc<TenantExecutorRegistry>>,
}

impl Clone for DynamicGrpcService {
    fn clone(&self) -> Self {
        Self {
            executor: Arc::clone(&self.executor),
            dispatch: Arc::clone(&self.dispatch),
            pool: Arc::clone(&self.pool),
            service_name: Arc::clone(&self.service_name),
            oidc_validator: self.oidc_validator.as_ref().map(Arc::clone),
            rate_limiter: self.rate_limiter.as_ref().map(Arc::clone),
            cost_budgets: self.cost_budgets.as_ref().map(Arc::clone),
            #[cfg(feature = "auth")]
            identity: self.identity.clone(),
            revocation: self.revocation.as_ref().map(Arc::clone),
            error_sanitizer: Arc::clone(&self.error_sanitizer),
        }
    }
}

impl NamedService for DynamicGrpcService {
    const NAME: &'static str = "fraiseql.v1.FraiseQLService";
}

impl DynamicGrpcService {
    /// Handle a unary gRPC request.
    ///
    /// When an [`OidcValidator`] is configured, the handler extracts the
    /// `authorization` HTTP header (gRPC metadata), validates the Bearer JWT,
    /// and builds a [`SecurityContext`].  Unauthenticated requests are
    /// rejected with `UNAUTHENTICATED` (gRPC status 16).
    ///
    /// The resulting `SecurityContext` is threaded through to
    /// [`handler::execute_grpc_read`], which hands it to the engine — where it
    /// drives the RLS policy, the operation `Authorizer` and every other gate a
    /// read faces (#1351).
    async fn handle_request(
        &self,
        method: &str,
        req: http::Request<TonicBody>,
    ) -> http::Response<TonicBody> {
        // The registry lent at build may have been installed in a server's state since:
        // from then on the deployment runs the tenancy runtime, which this service does not
        // serve. Refused before the principal is resolved or anything is read.
        if lent_to_a_tenancy_runtime(self.cost_budgets.as_ref()) {
            warn!(method = %method, "gRPC call refused: the service's registry serves tenants");
            return grpc_error_response(
                tonic::Code::FailedPrecondition,
                "This service is not served under the tenancy runtime",
            );
        }

        let Some(op) = self.dispatch.get(method) else {
            return grpc_error_response(
                tonic::Code::Unimplemented,
                &format!("Method not found: {method}"),
            );
        };

        // ── Auth interceptor ──────────────────────────────────────────
        // Extract headers before any `.await` so the non-Sync request body
        // is not held across the token-validation await point.
        let auth_header = req
            .headers()
            .get(http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .map(String::from);
        let request_id = req
            .headers()
            .get("x-request-id")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("grpc")
            .to_string();

        // The client this call comes from, read once: its rate-limit bucket and the record
        // of a refusal name this one value.
        let client_ip = self.client_address(&req);

        let security_context: Option<SecurityContext> =
            match self.authenticate(auth_header, request_id, &client_ip).await {
                Ok(ctx) => ctx,
                Err(resp) => return resp,
            };

        // Record user_id on the tracing span (set by `call()`).
        if let Some(ref ctx) = security_context {
            tracing::Span::current().record("user_id", ctx.user_id.as_str());
        }

        // ── Rate limiting ─────────────────────────────────────────────
        if let Some(limiter) = self.rate_limiter.as_ref() {
            // Per-user limit if authenticated, per-IP otherwise.
            let result = if let Some(ref ctx) = security_context {
                limiter.check_user_limit(ctx.user_id.as_str()).await
            } else {
                limiter.check_ip_limit(&client_ip).await
            };

            if !result.allowed {
                let user_id = security_context.as_ref().map(|c| c.user_id.as_str());
                warn!(
                    ip = %client_ip,
                    user_id = ?user_id,
                    retry_after_secs = result.retry_after_secs,
                    method = %method,
                    "gRPC rate limit exceeded"
                );
                let mut response =
                    grpc_error_response(tonic::Code::ResourceExhausted, "Rate limit exceeded");
                insert_wait(response.headers_mut(), u64::from(result.retry_after_secs));
                return response;
            }
        }

        // Collect the body bytes.
        // #1512: everything that reaches the engine runs in the request's locale. gRPC has
        // no explicit locale argument; the metadata (headers) and the identity apply. The
        // metadata also carries the headers session variables name (#1520).
        let scope = match crate::request_scope::RequestScope::resolve(
            self.executor.public_schema(),
            Some(req.headers()),
            None,
            security_context.as_ref(),
        ) {
            Ok(scope) => scope,
            Err(e) => {
                return grpc_error_response(
                    tonic::Code::InvalidArgument,
                    &self.error_sanitizer.sanitize_error(e).to_string(),
                );
            },
        };
        // One meter per call: the call's budget charges it, and so do the reads its
        // `before:mutation` hooks make, so one per-request total bounds them all.
        let meter = self.cost_meter(security_context.as_ref());
        crate::request_scope::scoped(
            scope,
            fraiseql_core::security::RequestReadMeter::from_meter(meter.clone()),
            Box::pin(self.handle_authenticated(method, op, req, security_context, meter)),
        )
        .await
    }

    /// The rest of [`handle_request`](Self::handle_request), once the caller is known.
    async fn handle_authenticated(
        &self,
        method: &str,
        op: &handler::RpcOperation,
        req: http::Request<TonicBody>,
        security_context: Option<SecurityContext>,
        meter: Option<Arc<dyn fraiseql_core::security::CostMeter>>,
    ) -> http::Response<TonicBody> {
        use http_body_util::BodyExt as _;

        let body_bytes: bytes::Bytes = match req.into_body().collect().await {
            Ok(collected) => collected.to_bytes(),
            Err(e) => {
                return grpc_error_response(
                    tonic::Code::Internal,
                    &format!("Failed to read request body: {e}"),
                );
            },
        };

        // Skip the gRPC frame header (1 byte compression flag + 4 bytes length).
        if body_bytes.len() < 5 {
            return grpc_error_response(tonic::Code::InvalidArgument, "Request body too short");
        }
        let msg_bytes = &body_bytes[5..];

        // Find the request message descriptor.
        let Some(service_desc) = self.pool.get_service_by_name(&self.service_name) else {
            return grpc_error_response(tonic::Code::Internal, "Service descriptor not found");
        };

        let method_name = method.rsplit('/').next().unwrap_or(method);
        let Some(method_desc) = service_desc.methods().find(|m| m.name() == method_name) else {
            return grpc_error_response(
                tonic::Code::Unimplemented,
                &format!("Method not found: {method_name}"),
            );
        };

        let request_desc = method_desc.input();
        let request_msg = match prost_reflect::DynamicMessage::decode(request_desc, msg_bytes) {
            Ok(m) => m,
            Err(e) => {
                return grpc_error_response(
                    tonic::Code::InvalidArgument,
                    &format!("Failed to decode request: {e}"),
                );
            },
        };

        // Every arm charges this budget before the database is asked.
        // Shared, so a server stream keeps charging it after this call returns its body.
        let budget = Arc::new(self.executor.request_budget().with_meter(meter));

        // Dispatch based on RPC kind.
        //
        // Server-streaming RPCs return early with a streaming body;
        // unary RPCs continue to the framing code below.
        if let handler::RpcKind::ServerStream {
            columns,
            row_descriptor,
        } = &op.kind
        {
            let Some(type_def) = self.executor.public_schema().find_type(&op.type_name) else {
                return grpc_error_response(
                    tonic::Code::Internal,
                    &format!("Type '{}' not found in schema", op.type_name),
                );
            };

            let batch_size = self
                .executor
                .public_schema()
                .grpc_config
                .as_ref()
                .map_or(500, |c| c.stream_batch_size);

            debug!(method = %method, batch_size, "Starting gRPC server-streaming response");

            let body_stream = streaming::build_streaming_body(
                Arc::clone(&self.executor),
                op.operation_name.clone(),
                columns.clone(),
                row_descriptor.clone(),
                type_def,
                &request_msg,
                security_context.as_ref(),
                Arc::clone(&budget),
                batch_size,
                Arc::clone(&self.error_sanitizer),
            )
            .await;

            let body = http_body_util::StreamBody::new(body_stream);
            let mut response = http::Response::new(TonicBody::new(body));
            response
                .headers_mut()
                .insert("content-type", http::HeaderValue::from_static("application/grpc"));
            return response;
        }

        let response_msg = match &op.kind {
            handler::RpcKind::Query {
                returns_list,
                columns,
                row_descriptor,
            } => {
                // Look up the type definition.
                let Some(type_def) = self.executor.public_schema().find_type(&op.type_name) else {
                    return grpc_error_response(
                        tonic::Code::Internal,
                        &format!("Type '{}' not found in schema", op.type_name),
                    );
                };

                let read = match handler::execute_grpc_read(
                    self.executor.as_ref(),
                    &op.operation_name,
                    columns,
                    *returns_list,
                    &request_msg,
                    type_def,
                    security_context.as_ref(),
                    &budget,
                )
                .await
                {
                    Ok(read) => read,
                    Err(e) => return self.engine_error(e),
                };

                debug!(
                    method = %method,
                    row_count = read.rows.len(),
                    "gRPC query returned results"
                );

                // The engine narrows the projection when field-level RBAC withholds a
                // field, and `ColumnValue`s are positional — so the response is encoded
                // with the columns the read *used*, never the ones the table holds.
                let non_null = handler::non_null_columns(&read.columns, type_def);
                if let Some(e) = read.rows.iter().find_map(|row| {
                    handler::incomplete_row(row, &read.columns, &non_null, &op.type_name)
                }) {
                    return self.engine_error(e);
                }
                let temporals = handler::temporal_columns(&read.columns, type_def);
                if let Err(e) = read.rows.iter().try_for_each(|row| {
                    handler::serve_temporal_values(row, &temporals, &read.columns, &op.type_name)
                }) {
                    return self.engine_error(e);
                }
                let enums =
                    handler::enum_columns(&read.columns, type_def, self.executor.public_schema());
                let ids = handler::id_columns(&read.columns, type_def);
                let mut rows = read.rows;
                for row in &mut rows {
                    if let Err(e) = handler::serve_ids(row, &ids, &read.columns, &op.type_name) {
                        return self.engine_error(e);
                    }
                    if let Err(e) =
                        handler::serve_enum_members(row, &enums, &read.columns, &op.type_name)
                    {
                        return self.engine_error(FraiseQLError::internal(e));
                    }
                }
                match handler::encode_response(
                    rows,
                    &read.columns,
                    *returns_list,
                    row_descriptor,
                    &op.response_descriptor,
                ) {
                    Ok(response) => response,
                    Err(e) => return self.engine_error(e),
                }
            },
            handler::RpcKind::ServerStream { .. } => {
                // Defense in depth: streaming RPCs are routed through a
                // separate handler upstream of this match. If a refactor ever
                // breaks that invariant, fail closed with an error response
                // instead of panicking the worker.
                return grpc_error_response(
                    tonic::Code::Internal,
                    "ServerStream RPC reached unary handler",
                );
            },
            handler::RpcKind::Mutation { .. } => {
                // Under a camelCase GraphQL surface, reverse object-valued arg keys
                // to canonical snake_case before the SQL call — same contract as the
                // GraphQL/REST mutation paths (#456).
                let recase_input_keys = self.executor.public_schema().naming_convention
                    == fraiseql_core::schema::NamingConvention::CamelCase;
                // #1330: the mutation **name**, not `RpcKind::Mutation`'s SQL
                // function name. The dispatch table resolved the name at startup
                // and then carried only `sql_source`; the chokepoint needs the
                // name to find the mutation's gates, arguments and return type.
                // The principal is the one this request already authenticated —
                // it was in scope here all along and simply was not passed.
                let result = match handler::execute_grpc_mutation(
                    &self.executor,
                    &op.operation_name,
                    &request_msg,
                    recase_input_keys,
                    security_context.as_ref(),
                    &budget,
                )
                .await
                {
                    Ok(r) => r,
                    Err(e) => return self.engine_error(e),
                };

                debug!(method = %method, success = result.success, "gRPC mutation completed");

                handler::encode_mutation_response(&result, &op.response_descriptor)
            },
        };

        // Serialize to protobuf bytes with gRPC framing.
        let response_bytes = response_msg.encode_to_vec();
        let mut framed = Vec::with_capacity(5 + response_bytes.len());
        framed.push(0); // no compression
        framed.extend_from_slice(
            &(u32::try_from(response_bytes.len()).unwrap_or(u32::MAX)).to_be_bytes(),
        );
        framed.extend_from_slice(&response_bytes);

        let mut response = http::Response::new(TonicBody::new(axum::body::Body::from(framed)));
        response
            .headers_mut()
            .insert("content-type", http::HeaderValue::from_static("application/grpc"));
        // gRPC trailers: status OK
        response
            .headers_mut()
            .insert("grpc-status", http::HeaderValue::from_static("0"));
        response
    }
}

impl DynamicGrpcService {
    /// Extract and validate a Bearer JWT token.
    ///
    /// Returns `Ok(Some(SecurityContext))` when the token is valid,
    /// `Ok(None)` when no OIDC validator is configured (auth disabled), or
    /// `Err(response)` with gRPC `UNAUTHENTICATED` when auth is required but
    /// the token is missing or invalid.
    ///
    /// The caller pre-extracts `auth_header` and `request_id` from the HTTP
    /// request *before* any `.await`, so that `http::Request<TonicBody>` (which
    /// is not `Sync`) need not be held across the token-validation await point.
    // Reason: the `Err` variant IS the protocol's rejection value — it is returned to
    // the client verbatim. Boxing it to shrink the `Result` would add an allocation
    // on every rejection and force each `?` site to unbox what it is about to return.
    #[allow(clippy::result_large_err)]
    async fn authenticate(
        &self,
        auth_header: Option<String>,
        request_id: String,
        client_ip: &str,
    ) -> std::result::Result<Option<SecurityContext>, http::Response<TonicBody>> {
        let Some(validator) = self.oidc_validator.as_ref() else {
            return Ok(None); // Auth not configured — allow anonymous access.
        };
        // Who the call came from, as a refusal's record names them: no principal yet.
        let origin = Origin::new(client_ip.to_string(), None);

        let token = match auth_header.as_deref().map(fraiseql_core::security::bearer_credential) {
            Some(Some(token)) => token.to_string(),
            Some(None) => {
                debug!("gRPC request has invalid Authorization header format");
                audit::record(audit::Kind::AuthFailure, MALFORMED, &origin, AUTHENTICATE, None);
                return Err(grpc_error_response(
                    tonic::Code::Unauthenticated,
                    "Invalid Authorization header format",
                ));
            },
            None => {
                if validator.is_required() {
                    debug!("gRPC request missing required Authorization header");
                    audit::record(audit::Kind::AuthFailure, ABSENT, &origin, AUTHENTICATE, None);
                    return Err(grpc_error_response(
                        tonic::Code::Unauthenticated,
                        "Authentication required",
                    ));
                }
                return Ok(None);
            },
        };

        let user =
            Self::validate_bearer(validator, self.revocation.as_ref(), &token, &origin).await?;
        debug!(user_id = %user.user_id, "gRPC user authenticated");
        Self::principal_from_user(
            #[cfg(feature = "auth")]
            &self.identity,
            &user,
            request_id,
            self.executor.public_schema().tenant_claim(),
            #[cfg(feature = "auth")]
            client_ip,
        )
        .await
        .map(Some)
        .map_err(|refused| *refused)
    }

    /// Validate a bearer token, then ask the revocation store about it, as both HTTP
    /// auth middlewares do (GHSA-7482-9g53-rj7f). Both refusals answer the same
    /// `UNAUTHENTICATED`, so the response does not say which one fired.
    ///
    /// An associated function for the reason [`principal_from_user`](Self::principal_from_user)
    /// is one: tests drive it with a local JWKS endpoint and no descriptor pool.
    ///
    /// # Errors
    ///
    /// `UNAUTHENTICATED` when the token is invalid, expired or revoked, each refusal
    /// recorded as `origin`'s.
    // Reason: the `Err` variant is the gRPC response itself, as on `authenticate`.
    #[allow(clippy::result_large_err)]
    async fn validate_bearer(
        validator: &OidcValidator,
        revocation: Option<&Arc<crate::token_revocation::TokenRevocationManager>>,
        token: &str,
        origin: &Origin,
    ) -> std::result::Result<fraiseql_core::security::AuthenticatedUser, http::Response<TonicBody>>
    {
        let refused =
            || grpc_error_response(tonic::Code::Unauthenticated, "Invalid or expired token");
        let user = validator.validate_token(token).await.map_err(|e| {
            warn!(error = %e, "gRPC token validation failed");
            audit::refused(&Refusal::from_token_error(&e), origin, AUTHENTICATE, None);
            refused()
        })?;
        if crate::middleware::oidc_auth::check_revocation(revocation, &user, token)
            .await
            .is_err()
        {
            debug!(user_id = %user.user_id, "gRPC token is revoked");
            audit::refused(&Refusal::TokenRevoked, origin, AUTHENTICATE, None);
            return Err(refused());
        }
        Ok(user)
    }

    /// Turn a **validated** token's user into the principal this request dispatches
    /// with — the shared context build plus enrichment (#1336).
    ///
    /// Split out from [`authenticate`](Self::authenticate) because everything above it
    /// is JWKS machinery that needs a live key endpoint, while everything in it is the
    /// producer logic that has twice been wrong on this transport. Tests drive it
    /// directly, the way MCP's `call_tool_authenticated` is driven — and it takes the
    /// resolver rather than `&self` so driving it needs no descriptor pool, no dispatch
    /// table and no adapter, none of which it reads.
    ///
    /// `SecurityContext::from_token_claims` rather than `from_user`: #858's fix
    /// never reached gRPC, so `tenant_id` stayed unset and `attributes` stayed empty —
    /// the JWT's `org_id` never became a tenant and every `SessionVariableSource::Jwt`
    /// mapping resolved to nothing. It is also a *prerequisite* for the enrichment
    /// call below whenever the configured query binds anything other than `$sub`:
    /// `claims_for_binding` reads `attributes`, so against an empty map a query binding
    /// `$org_id` fails its parameter and denies every subject. A `$sub`-only query
    /// would have masked that — which is why the two are tested separately below.
    ///
    /// # Errors
    ///
    /// `PERMISSION_DENIED` when the identity is denied, `UNAVAILABLE` when resolution
    /// fails transiently — the gRPC spellings of the same two answers every other
    /// transport gives, with the same generic bodies. Each is recorded as the principal's,
    /// from `client_ip`, at the step admission resolves identities at.
    #[cfg_attr(not(feature = "auth"), allow(clippy::unused_async_trait_impl))] // Reason: the `auth` arm awaits identity resolution
    async fn principal_from_user(
        #[cfg(feature = "auth")] identity: &crate::identity::RequestIdentity,
        user: &fraiseql_core::security::AuthenticatedUser,
        request_id: String,
        tenant_claim: &str,
        #[cfg(feature = "auth")] client_ip: &str,
    ) -> std::result::Result<SecurityContext, Box<http::Response<TonicBody>>> {
        let ctx = fraiseql_core::security::SecurityContext::from_token_claims(
            user,
            request_id,
            Some(tenant_claim),
        )
        .with_transport("grpc");
        // Shadowed rather than declared `mut` up front: without `auth` there is no
        // resolver and nothing mutates it, and an unconditional `mut` warns in that
        // arm — the arm `--all-features` never builds.
        #[cfg(feature = "auth")]
        let ctx = {
            let mut ctx = ctx;
            match crate::identity::resolve_request_identity(identity, Some(&mut ctx)).await {
                crate::identity::EnrichmentOutcome::Proceed => ctx,
                crate::identity::EnrichmentOutcome::Denied => {
                    let origin = Origin::new(client_ip.to_string(), Some(&ctx));
                    audit::refused(&Refusal::IdentityDenied, &origin, IDENTIFY, None);
                    return Err(Box::new(grpc_error_response(
                        tonic::Code::PermissionDenied,
                        crate::identity::EnrichmentOutcome::DENIED_MESSAGE,
                    )));
                },
                crate::identity::EnrichmentOutcome::Unavailable => {
                    let origin = Origin::new(client_ip.to_string(), Some(&ctx));
                    audit::refused(&Refusal::IdentityUnavailable, &origin, IDENTIFY, None);
                    return Err(Box::new(grpc_error_response(
                        tonic::Code::Unavailable,
                        crate::identity::EnrichmentOutcome::UNAVAILABLE_MESSAGE,
                    )));
                },
            }
        };
        Ok(ctx)
    }
}

/// Build an HTTP response with a gRPC error status.
/// The gRPC status an engine error is answered with — one mapping for the read and
/// the mutation arm.
///
/// The two arms used to match inline and had drifted: the read arm mapped a refusal
/// (`Authorization`, #1351) to `PermissionDenied`, the mutation arm let it fall into
/// `Internal`, so a refused write told the caller the server broke. Everything without
/// a closer status is `Internal`.
pub(crate) const fn grpc_code_for(error: &FraiseQLError) -> tonic::Code {
    match error {
        FraiseQLError::Validation { .. } => tonic::Code::InvalidArgument,
        FraiseQLError::Unsupported { .. } => tonic::Code::Unimplemented,
        // A refused caller must not be told the server broke, and a client cannot
        // retry its way out of a 403.
        // A rule written in SQL refused the request: a refusal too.
        FraiseQLError::Authorization { .. } | FraiseQLError::Refused { .. } => {
            tonic::Code::PermissionDenied
        },
        // A host this server does not serve (421). gRPC has no misdirected status;
        // `NotFound` says what is true for the caller: nothing is served there.
        FraiseQLError::Misdirected => tonic::Code::NotFound,
        // A policy backend that could not decide (#1374): retryable, and not a refusal.
        FraiseQLError::ServiceUnavailable { .. } => tonic::Code::Unavailable,
        // A read over `max_response_bytes` or `per_request_max` asked for more than the
        // operator allows (#1543), or a write by a tenant over its storage quota (#633):
        // gRPC's code for an exceeded quota or size.
        // A rate limit is an exhausted quota too, and retryable once it refills.
        FraiseQLError::CostExceeded { .. }
        | FraiseQLError::RateLimited { .. }
        | FraiseQLError::ResponseTooLarge { .. }
        | FraiseQLError::StorageQuotaExceeded { .. } => tonic::Code::ResourceExhausted,
        _ => tonic::Code::Internal,
    }
}

impl DynamicGrpcService {
    /// The client `req` comes from, by the HTTP transports' rule: the forwarded
    /// client when the lent limiter trusts the proxy it came through, the transport peer
    /// otherwise, `unknown` when there is no peer.
    fn client_address<B>(&self, req: &http::Request<B>) -> String {
        let (trust_proxy, trusted_cidrs) =
            self.rate_limiter.as_ref().map_or((false, &[][..]), |limiter| {
                (limiter.config().trust_proxy_headers, &limiter.config().trusted_proxy_cidrs[..])
            });
        crate::middleware::rate_limit::extract_real_ip(
            req.headers(),
            trust_proxy,
            trusted_cidrs,
            peer_ip(req),
        )
    }

    /// The meter a call is charged to, beside `per_request_max`: the cost budgets of the
    /// caller's tenant when a registry was lent and holds one. The tenant is the
    /// authenticated principal's claim, and nothing else: a tenant named in request
    /// metadata is not one the caller has proved it belongs to, and charging it would let
    /// any caller spend another tenant's window.
    fn cost_meter(
        &self,
        security_context: Option<&SecurityContext>,
    ) -> Option<Arc<dyn fraiseql_core::security::CostMeter>> {
        self.cost_budgets.as_ref().zip(security_context).and_then(|(registry, ctx)| {
            let tenant = ctx.tenant_id.as_ref()?;
            crate::tenancy::dispatch::registry_cost_meter(
                registry,
                tenant.0.as_str(),
                Some(ctx.actor_type()),
            )
        })
    }

    /// The status for an engine error: its code, and its text as the deployment's
    /// sanitizer lets a client see it (#1638).
    fn engine_error(&self, error: FraiseQLError) -> http::Response<TonicBody> {
        engine_error_response(&self.error_sanitizer, error)
    }
}

/// The response to an engine error: its status code, and its text as `sanitizer` lets a
/// client see it.
pub(crate) fn engine_error_response(
    sanitizer: &crate::config::ErrorSanitizer,
    error: FraiseQLError,
) -> http::Response<TonicBody> {
    let code = grpc_code_for(&error);
    let wait = wait_secs(&error);
    let identifier = refusal_identifier(&error);
    let mut response = grpc_error_response(code, &sanitizer.sanitize_error(error).to_string());
    insert_wait(response.headers_mut(), wait);
    insert_identifier(response.headers_mut(), identifier.as_deref());
    response
}

/// The metadata key a refusal by a rule written in SQL names its identifier in,
/// as Arrow Flight names it.
pub(crate) const IDENTIFIER: &str = fraiseql_error::REFUSAL_IDENTIFIER_METADATA;

/// The identifier `error` names, when a rule written in SQL refused the request.
pub(crate) fn refusal_identifier(error: &FraiseQLError) -> Option<String> {
    match error {
        FraiseQLError::Refused { identifier } => Some(identifier.clone()),
        _ => None,
    }
}

/// Name a refusal's `identifier` in `metadata` as [`IDENTIFIER`]. No identifier sends nothing.
pub(crate) fn insert_identifier(metadata: &mut http::HeaderMap, identifier: Option<&str>) {
    if let Some(value) = identifier.and_then(|id| http::HeaderValue::from_str(id).ok()) {
        metadata.insert(IDENTIFIER, value);
    }
}

/// The metadata key a refusal names its wait in, in milliseconds: the wait HTTP sends in
/// `Retry-After`, as the Arrow Flight refusals name it.
const RETRY_AFTER_MS: &str = "retry-after-ms";

/// The seconds `error` says to wait before retrying: a spent cost window's or a rate
/// limit's. `0` when it names none, as a per-request cost ceiling does.
pub(crate) const fn wait_secs(error: &FraiseQLError) -> u64 {
    match error {
        FraiseQLError::CostExceeded {
            retry_after_secs: Some(secs),
            ..
        }
        | FraiseQLError::RateLimited {
            retry_after_secs: secs,
            ..
        } => *secs,
        _ => 0,
    }
}

/// Name a wait of `secs` in `metadata` as [`RETRY_AFTER_MS`]. A wait of 0 names none, and
/// sends nothing.
pub(crate) fn insert_wait(metadata: &mut http::HeaderMap, secs: u64) {
    if secs > 0 {
        metadata.insert(RETRY_AFTER_MS, http::HeaderValue::from(secs.saturating_mul(1000)));
    }
}

/// The connecting peer's address: tonic's when it serves the service, axum's when an
/// embedder mounts it in a router served with `ConnectInfo`.
fn peer_ip<B>(req: &http::Request<B>) -> Option<std::net::IpAddr> {
    req.extensions()
        .get::<tonic::transport::server::TcpConnectInfo>()
        .and_then(tonic::transport::server::TcpConnectInfo::remote_addr)
        .or_else(|| {
            req.extensions()
                .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
                .map(|info| info.0)
        })
        .map(|addr| addr.ip())
}

fn grpc_error_response(code: tonic::Code, message: &str) -> http::Response<TonicBody> {
    let mut response = http::Response::new(TonicBody::empty());
    response
        .headers_mut()
        .insert("content-type", http::HeaderValue::from_static("application/grpc"));
    response
        .headers_mut()
        .insert("grpc-status", http::HeaderValue::from(code as i32));
    if let Ok(msg) = http::HeaderValue::from_str(message) {
        response.headers_mut().insert("grpc-message", msg);
    }
    response
}

/// Implement the [`tower::Service`] trait for routing gRPC requests.
impl tower::Service<http::Request<TonicBody>> for DynamicGrpcService {
    type Error = Infallible;
    type Future = std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>,
    >;
    type Response = http::Response<TonicBody>;

    fn poll_ready(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: http::Request<TonicBody>) -> Self::Future {
        let svc = self.clone();
        let method = req.uri().path().to_string();

        Box::pin(async move {
            let span = info_span!(
                "grpc_request",
                method = %method,
                grpc.status = tracing::field::Empty,
                user_id = tracing::field::Empty,
            );
            let response = svc.handle_request(&method, req).instrument(span.clone()).await;

            // Record the gRPC status code on the span.
            let grpc_status = response
                .headers()
                .get("grpc-status")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("unknown");
            span.record("grpc.status", grpc_status);

            Ok(response)
        })
    }
}

// ---------------------------------------------------------------------------
// Service construction
// ---------------------------------------------------------------------------

/// Whether `registry`, the one lent to charge cost budgets, is one a server's requests
/// dispatch tenants through: the deployment runs the tenancy runtime.
fn lent_to_a_tenancy_runtime(registry: Option<&Arc<TenantExecutorRegistry>>) -> bool {
    registry.is_some_and(|registry| registry.serves_tenants())
}

/// Whether the deployment a [`GrpcServiceBuilder`]'s service is mounted in runs the tenancy
/// runtime (`[tenancy.runtime]`): the choice every embedder states when it builds one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrpcTenancy {
    /// One tenant: every caller is served from the one executor the service is built with.
    Single,
    /// The tenancy runtime: each request is served from its tenant's executor. The service
    /// does not dispatch tenants, so it is not built for such a deployment.
    Runtime,
}

/// Builds a [`DynamicGrpcService`] from a compiled schema and descriptor file.
///
/// The service serves the one `executor` it is given, for every caller: it does not
/// dispatch tenants (#1550). The server binary mounts no gRPC service. An embedder states
/// with [`GrpcTenancy`] whether its deployment runs the tenancy runtime, and
/// [`build`](Self::build) refuses [`GrpcTenancy::Runtime`]. It also refuses a registry lent
/// with [`cost_budgets`](Self::cost_budgets) that a server's state dispatches tenants
/// through, and a service built before its registry was installed so refuses each call
/// from then on, `FAILED_PRECONDITION`, before anything is read.
///
/// The builder sees only what it is given: an embedder that runs the tenancy runtime, names
/// [`GrpcTenancy::Single`] and lends no registry is not detected, and its service answers
/// every tenant's call from the one executor.
///
/// What [`new`](Self::new) takes, an embedder must decide about. What a setter takes is
/// optional, and leaving the setter out means the service goes without it.
pub struct GrpcServiceBuilder {
    executor:        Arc<fraiseql_core::runtime::Executor>,
    tenancy:         GrpcTenancy,
    #[cfg(feature = "auth")]
    identity:        crate::identity::RequestIdentity,
    error_sanitizer: Arc<crate::config::ErrorSanitizer>,
    oidc_validator:  Option<Arc<OidcValidator>>,
    rate_limiter:    Option<Arc<RateLimiter>>,
    revocation:      Option<Arc<crate::token_revocation::TokenRevocationManager>>,
    cost_budgets:    Option<Arc<TenantExecutorRegistry>>,
}

impl GrpcServiceBuilder {
    /// A builder for the service over `executor`'s schema, serving every call on `executor`,
    /// resolving principals against `identity`, and sanitizing error text with
    /// `error_sanitizer`, for a deployment of `tenancy`.
    ///
    /// The schema is the executor's: the one its clients are served, without the
    /// operations only the server's functions call. A method naming such an operation is
    /// not registered.
    #[must_use]
    pub const fn new(
        executor: Arc<fraiseql_core::runtime::Executor>,
        #[cfg(feature = "auth")] identity: crate::identity::RequestIdentity,
        error_sanitizer: Arc<crate::config::ErrorSanitizer>,
        tenancy: GrpcTenancy,
    ) -> Self {
        Self {
            executor,
            tenancy,
            #[cfg(feature = "auth")]
            identity,
            error_sanitizer,
            oidc_validator: None,
            rate_limiter: None,
            revocation: None,
            cost_budgets: None,
        }
    }

    /// Charge each call to the cost budgets `registry` holds for the caller's tenant: the
    /// tenant claim of an authenticated principal, never a tenant a request names in its
    /// metadata. A call with no tenant claim is charged `per_request_max` alone.
    ///
    /// Required when the schema sets `[security.cost_budget]
    /// per_tenant_per_minute_default`. `registry` holds the tenants the service charges and
    /// their own budgets, as the embedder registers them; it is never one a server's state
    /// dispatches tenants through, which refuses the service.
    #[must_use]
    pub fn cost_budgets(mut self, registry: Arc<TenantExecutorRegistry>) -> Self {
        self.cost_budgets = Some(registry);
        self
    }

    /// Require a bearer token on every call, validated by `validator`.
    #[must_use]
    pub fn oidc_validator(mut self, validator: Arc<OidcValidator>) -> Self {
        self.oidc_validator = Some(validator);
        self
    }

    /// Throttle calls per address and per user with `limiter`, the instance the HTTP
    /// transports share.
    #[must_use]
    pub fn rate_limiter(mut self, limiter: Arc<RateLimiter>) -> Self {
        self.rate_limiter = Some(limiter);
        self
    }

    /// Check each validated token against `revocation`, which must be the store the
    /// deployment's HTTP auth middlewares check (the server's `[security.token_revocation]`
    /// manager). Without it, a revoked token keeps working on this transport until it
    /// expires.
    #[must_use]
    pub fn revocation(
        mut self,
        revocation: Arc<crate::token_revocation::TokenRevocationManager>,
    ) -> Self {
        self.revocation = Some(revocation);
        self
    }

    /// Build the service.
    ///
    /// Returns `None` if gRPC is not configured or not enabled.
    /// Returns `Some(GrpcServices)` on success, containing the dynamic service,
    /// an optional reflection service, and the service name.
    ///
    /// # Errors
    ///
    /// Returns an error if the descriptor file cannot be read or decoded, names no
    /// service, or the dispatch table cannot be built from it; and if the schema sets a
    /// per-tenant cost window (`[security.cost_budget] per_tenant_per_minute_default`) and
    /// no registry was lent with [`cost_budgets`](Self::cost_budgets), whose calls would
    /// otherwise go uncharged; and if the deployment runs the tenancy runtime: the builder
    /// was given [`GrpcTenancy::Runtime`], or a registry a server's state dispatches tenants
    /// through.
    pub fn build(self) -> Result<Option<GrpcServices>, FraiseQLError> {
        let Self {
            executor,
            tenancy,
            #[cfg(feature = "auth")]
            identity,
            error_sanitizer,
            oidc_validator,
            rate_limiter,
            revocation,
            cost_budgets,
        } = self;
        let schema = executor.public_schema();
        let grpc_config = match schema.grpc_config.as_ref() {
            Some(cfg) if cfg.enabled => cfg,
            _ => return Ok(None),
        };

        if tenancy == GrpcTenancy::Runtime || lent_to_a_tenancy_runtime(cost_budgets.as_ref()) {
            return Err(FraiseQLError::validation(
                "gRPC: the service serves the one executor it is built with to every caller \
                 and dispatches no tenants, so it is not built for a deployment that runs the \
                 tenancy runtime (`[tenancy.runtime]`).",
            ));
        }

        let tenant_window = schema
            .security
            .as_ref()
            .and_then(|s| s.cost_budget.as_ref())
            .and_then(|c| c.per_tenant_per_minute_default);
        if tenant_window.is_some() && cost_budgets.is_none() {
            return Err(FraiseQLError::validation(
                "gRPC: `[security.cost_budget] per_tenant_per_minute_default` is set, and the \
                 service was built without the tenant registry that charges it. Lend it with \
                 `GrpcServiceBuilder::cost_budgets(..)`.",
            ));
        }

        // Load the FileDescriptorSet from the descriptor file.
        let descriptor_path = &grpc_config.descriptor_path;
        let descriptor_bytes = std::fs::read(descriptor_path).map_err(|e| {
            FraiseQLError::validation(format!(
                "Failed to read gRPC descriptor file '{descriptor_path}': {e}"
            ))
        })?;

        let pool = DescriptorPool::decode(descriptor_bytes.as_slice()).map_err(|e| {
            FraiseQLError::validation(format!(
                "Failed to decode gRPC descriptor file '{descriptor_path}': {e}"
            ))
        })?;

        // Find the service name. Convention: first service in the descriptor pool.
        let service_name =
            pool.services().next().map(|s| s.full_name().to_string()).ok_or_else(|| {
                FraiseQLError::validation("No gRPC service found in descriptor pool".to_string())
            })?;

        info!(
            service = %service_name,
            descriptor_path = %descriptor_path,
            "Building gRPC dispatch table"
        );

        let dispatch = build_dispatch_table(schema, &service_name, &pool)?;

        info!(
            service = %service_name,
            rpc_count = dispatch.len(),
            "gRPC dispatch table built"
        );

        for (method, op) in &dispatch {
            match &op.kind {
                handler::RpcKind::Query {
                    columns,
                    returns_list,
                    ..
                } => {
                    debug!(
                        method = %method,
                        columns = columns.len(),
                        list = returns_list,
                        "Registered gRPC query RPC"
                    );
                },
                handler::RpcKind::ServerStream { columns, .. } => {
                    debug!(
                        method = %method,
                        columns = columns.len(),
                        "Registered gRPC server-streaming RPC"
                    );
                },
                handler::RpcKind::Mutation { function_name } => {
                    debug!(
                        method = %method,
                        function = %function_name,
                        "Registered gRPC mutation RPC"
                    );
                },
            }
        }

        if oidc_validator.is_some() {
            info!("gRPC transport: OIDC authentication enabled");
        }
        // A limiter exists in every deployment for the HTTP auth endpoint rules;
        // gRPC has no auth paths, so what applies to it is the global limit.
        if rate_limiter.as_ref().is_some_and(|rl| rl.config().enabled) {
            info!("gRPC transport: rate limiting enabled");
        }

        // Preserve descriptor bytes for reflection service (built at serve time).
        let reflection_descriptor_bytes = if grpc_config.reflection {
            info!("gRPC server reflection enabled");
            Some(descriptor_bytes)
        } else {
            None
        };

        let service = DynamicGrpcService {
            executor,
            dispatch: Arc::new(dispatch),
            pool: Arc::new(pool),
            service_name: service_name.clone().into(),
            oidc_validator,
            rate_limiter,
            #[cfg(feature = "auth")]
            identity,
            revocation,
            error_sanitizer,
            cost_budgets,
        };

        Ok(Some(GrpcServices {
            service,
            reflection_descriptor_bytes,
            service_name,
        }))
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "order_by_tests.rs"]
mod order_by_tests;
