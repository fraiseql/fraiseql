//! `FlightService` trait implementation for `FraiseQLFlightService`.
//!
//! This file contains only the thin `#[tonic::async_trait]` impl block that
//! satisfies the `FlightService` trait.  All business logic lives in the
//! sub-modules declared below; each handler simply delegates to the
//! corresponding `handle` (or named) function.

mod actions;
mod do_exchange;
mod do_get;
mod do_put;
mod metadata;
mod metadata_session;
mod send_helpers;
#[cfg(test)]
pub(super) mod session_test_support;
mod upload_guard;

use std::sync::Arc;

use arrow_flight::{
    Action, Criteria, Empty, FlightData, FlightDescriptor, FlightInfo, HandshakeRequest, PollInfo,
    SchemaResult, Ticket, flight_service_server::FlightService,
};
use tonic::{Request, Response, Status, Streaming};

use super::{
    ActionResultStream, ActionTypeStream, FlightDataStream, FlightInfoStream,
    FraiseQLFlightService, HandshakeStream, PutResultStream,
};

#[tonic::async_trait]
impl FlightService for FraiseQLFlightService {
    type DoActionStream = ActionResultStream;
    type DoExchangeStream = FlightDataStream;
    type DoGetStream = FlightDataStream;
    type DoPutStream = PutResultStream;
    type HandshakeStream = HandshakeStream;
    type ListActionsStream = ActionTypeStream;
    type ListFlightsStream = FlightInfoStream;

    /// Handshake for JWT authentication.
    ///
    /// Extracts JWT token from client request and validates it.
    /// Returns a session token on success for authenticated Flight requests.
    ///
    /// # Request Format
    ///
    /// Client sends `HandshakeRequest` with payload in "Bearer <`JWT_TOKEN`>" format.
    ///
    /// # Response
    ///
    /// Returns `HandshakeResponse` with:
    /// - `protocol_version`: Arrow Flight protocol version
    /// - `payload`: Session token for authenticated requests
    ///
    /// # Errors
    ///
    /// Returns error if:
    /// - JWT token is missing or malformed
    /// - Token signature is invalid
    /// - Token is expired
    async fn handshake(
        &self,
        request: Request<Streaming<HandshakeRequest>>,
    ) -> std::result::Result<Response<Self::HandshakeStream>, Status> {
        metadata::handshake(self, request).await
    }

    /// List available datasets/queries.
    ///
    /// Returns information about available pre-compiled Arrow views and optimized queries.
    async fn list_flights(
        &self,
        request: Request<Criteria>,
    ) -> std::result::Result<Response<Self::ListFlightsStream>, Status> {
        metadata::list_flights(self, request).await
    }

    /// Get schema for a dataset without fetching data.
    ///
    /// This is used by clients to inspect the schema before fetching data.
    async fn get_schema(
        &self,
        request: Request<FlightDescriptor>,
    ) -> std::result::Result<Response<SchemaResult>, Status> {
        metadata::get_schema(self, request).await
    }

    /// Fetch data stream (main data retrieval method).
    ///
    /// Requires authenticated session token from handshake.
    /// All queries require valid session tokens and pass security context to executor for RLS.
    async fn do_get(
        &self,
        request: Request<Ticket>,
    ) -> std::result::Result<Response<Self::DoGetStream>, Status> {
        do_get::handle(self, request).await
    }

    /// Upload data stream (for client-to-server data transfer).
    ///
    /// Requires authenticated session token from handshake.
    /// Authenticated data uploads with RLS checks.
    async fn do_put(
        &self,
        request: Request<Streaming<FlightData>>,
    ) -> std::result::Result<Response<Self::DoPutStream>, Status> {
        do_put::handle(self, request).await
    }

    /// Execute an action (RPC method for operations beyond data transfer).
    ///
    /// Requires authenticated session token from handshake.
    /// Admin operations require appropriate scopes.
    ///
    /// Supported actions:
    /// - `ClearCache`: Clear all cached query results (requires "admin" scope)
    /// - `RefreshSchemaRegistry`: Reload schema definitions (requires "admin" scope)
    /// - `HealthCheck`: Return service health status (public, no auth required beyond session
    ///   token)
    async fn do_action(
        &self,
        request: Request<Action>,
    ) -> std::result::Result<Response<Self::DoActionStream>, Status> {
        actions::do_action(self, request).await
    }

    /// List available actions.
    ///
    /// Returns the list of supported Flight actions for admin operations.
    async fn list_actions(
        &self,
        request: Request<Empty>,
    ) -> std::result::Result<Response<Self::ListActionsStream>, Status> {
        actions::list_actions(self, request).await
    }

    /// Bidirectional streaming with correlation ID matching.
    ///
    /// Supports request/response operations in a single bidirectional stream:
    /// - Query: Execute GraphQL queries and return Arrow-encoded results
    /// - Upload: Insert data batches into tables
    /// - Subscribe: Stream entity change events (deferred to v2.1)
    ///
    /// Each message includes a `correlation_id` to match requests to responses.
    async fn do_exchange(
        &self,
        request: Request<Streaming<FlightData>>,
    ) -> std::result::Result<Response<Self::DoExchangeStream>, Status> {
        do_exchange::handle(self, request).await
    }

    /// Get flight info for a descriptor (metadata about available data).
    ///
    /// This method provides metadata about what data is available without
    /// actually fetching it.
    ///
    /// Returns `FlightInfo` containing schema and endpoint information for a specified
    /// dataset (view, query, or observer events).
    ///
    /// # Request Format
    ///
    /// `FlightDescriptor` containing encoded `FlightTicket` in the path
    ///
    /// # Response
    ///
    /// `FlightInfo` with:
    /// - `schema`: Arrow schema in IPC format
    /// - `flight_descriptor`: Echo of request descriptor
    /// - `endpoint`: Empty (data retrieved via `DoGet` with same descriptor)
    /// - `total_records`: -1 (unknown until executed)
    /// - `total_bytes`: -1 (unknown until executed)
    ///
    /// # Errors
    ///
    /// Returns error if:
    /// - Descriptor path is empty
    /// - Ticket cannot be decoded
    /// - Schema not found for requested view
    async fn get_flight_info(
        &self,
        request: Request<FlightDescriptor>,
    ) -> std::result::Result<Response<FlightInfo>, Status> {
        metadata::get_flight_info(self, request).await
    }

    /// Poll for flight info (synchronous implementation).
    ///
    /// Executes the query inline and returns a completed `PollInfo` with
    /// `flight_descriptor = None`, which signals to the client that the result
    /// is immediately available and no further polling is needed.
    ///
    /// `progress` is set to `1.0` (100 %) to reflect that execution is complete.
    ///
    /// This satisfies the Arrow Flight SQL 1.2 contract for synchronous servers:
    /// a server that always completes within the first call is fully spec-compliant.
    async fn poll_flight_info(
        &self,
        request: Request<FlightDescriptor>,
    ) -> std::result::Result<Response<PollInfo>, Status> {
        metadata::poll_flight_info(self, request).await
    }
}

/// What admits a session on every call: the revocation check and the identity resolver
/// the service was built with, and the schema's tenant claim.
///
/// Owned, so a call that outlives its request (an exchange, which carries many requests)
/// can ask again for each of them through the same path its opening took.
#[derive(Clone)]
pub(super) struct SessionGate {
    revocation_check:  Option<Arc<dyn fraiseql_core::security::TokenRevocationCheck>>,
    identity_enricher: Option<Arc<dyn fraiseql_core::security::IdentityEnricher>>,
    tenant_claim:      Option<String>,
    call_limit:        Option<Arc<dyn super::SessionCallLimit>>,
}

impl SessionGate {
    /// The gate `svc` admits its sessions through.
    pub(super) fn of(svc: &FraiseQLFlightService) -> Self {
        Self {
            revocation_check:  svc.revocation_check.clone(),
            identity_enricher: svc.identity_enricher.clone(),
            tenant_claim:      svc.tenant_claim.clone(),
            call_limit:        svc.session_call_limit.clone(),
        }
    }

    /// See [`revocation_refusal`].
    async fn revocation_refusal(
        &self,
        source: &super::SessionSource,
        sub: &str,
    ) -> Result<(), Status> {
        let Some(check) = self.revocation_check.as_ref() else {
            return Ok(());
        };
        check
            .check(source.jti.as_deref(), sub, source.iat)
            .await
            .map_err(Status::unauthenticated)
    }

    /// See [`admit_session`].
    async fn admit_session(
        &self,
        token: &str,
        secret: &str,
    ) -> Result<fraiseql_core::security::AuthenticatedUser, Status> {
        let (user, source) = super::validate_session(token, secret)?;
        self.revocation_refusal(&source, &user.user_id.0).await?;
        // Charged to the user once the session is admitted, as HTTP and gRPC charge a
        // verified caller: to the user, not also to the address it shares.
        if let Some(limit) = self.call_limit.as_ref() {
            limit.admit(&user.user_id.0).await.map_err(Status::resource_exhausted)?;
        }
        Ok(user)
    }

    /// See [`session_principal`].
    fn session_principal(
        &self,
        user: &fraiseql_core::security::AuthenticatedUser,
    ) -> fraiseql_core::security::SecurityContext {
        fraiseql_core::security::SecurityContext::from_token_claims(
            user,
            uuid::Uuid::new_v4().to_string(),
            self.tenant_claim.as_deref(),
        )
    }

    /// See [`resolve_identity`].
    async fn resolve_identity(
        &self,
        ctx: &mut fraiseql_core::security::SecurityContext,
    ) -> std::result::Result<(), Status> {
        use fraiseql_core::security::EnrichmentOutcome;

        let Some(enricher) = self.identity_enricher.as_ref() else {
            return Ok(());
        };
        match enricher.enrich(ctx).await {
            EnrichmentOutcome::Proceed => Ok(()),
            EnrichmentOutcome::Denied => {
                Err(Status::permission_denied(EnrichmentOutcome::DENIED_MESSAGE))
            },
            EnrichmentOutcome::Unavailable => {
                Err(Status::unavailable(EnrichmentOutcome::UNAVAILABLE_MESSAGE))
            },
        }
    }

    /// The session's principal, admitted ([`admit_session`]) and resolved
    /// ([`resolve_identity`]): what a session-authenticated call runs as.
    ///
    /// # Errors
    ///
    /// The refusals of [`admit_session`] and [`resolve_identity`].
    pub(super) async fn admit_principal(
        &self,
        token: &str,
        secret: &str,
    ) -> Result<
        (
            fraiseql_core::security::AuthenticatedUser,
            fraiseql_core::security::SecurityContext,
        ),
        Status,
    > {
        let user = self.admit_session(token, secret).await?;
        let mut ctx = self.session_principal(&user);
        self.resolve_identity(&mut ctx).await?;
        Ok((user, ctx))
    }
}

/// Refuse a token the revocation store no longer admits.
///
/// The one place Flight consults the store: the handshake asks about the bearer token it
/// is about to open a session for, and [`admit_session`] asks about the token each
/// session was opened with. `None` store, nothing to consult, as on HTTP.
///
/// # Errors
///
/// `Unauthenticated`, worded as the HTTP transports word the store's refusal.
pub(super) async fn revocation_refusal(
    svc: &FraiseQLFlightService,
    source: &super::SessionSource,
    sub: &str,
) -> Result<(), Status> {
    SessionGate::of(svc).revocation_refusal(source, sub).await
}

/// The principal of a session token, admitted: a valid session whose source token the
/// revocation store still admits.
///
/// Every session-authenticated call goes through this, so revoking the token a session
/// was opened with ends the session at its next call; an exchange asks again for each
/// request it carries.
///
/// # Errors
///
/// `Unauthenticated` for an invalid or expired session, one that does not carry its
/// source, or one whose source token is revoked.
pub(super) async fn admit_session(
    svc: &FraiseQLFlightService,
    token: &str,
    secret: &str,
) -> Result<fraiseql_core::security::AuthenticatedUser, Status> {
    SessionGate::of(svc).admit_session(token, secret).await
}

/// The principal a validated session token names, built as every transport builds one
/// from a token: its claims become attributes and roles, and its tenant comes from the
/// schema's tenant claim.
pub(super) fn session_principal(
    svc: &FraiseQLFlightService,
    user: &fraiseql_core::security::AuthenticatedUser,
) -> fraiseql_core::security::SecurityContext {
    SessionGate::of(svc).session_principal(user)
}

/// Resolve the request subject's database identity before dispatch (#1349).
///
/// `[identity.enrichment]`'s contract is that when enrichment is enabled, **every**
/// authenticated request resolves and fail-closes — whether or not the operation reads an
/// enriched field. Flight was the last transport not honouring it: it built a principal
/// and dispatched it, so an unknown subject was served the rows `/graphql` refuses, and an
/// enriched read failed for every caller.
///
/// `None` means the deployment configured no resolver, which leaves the context unmarked —
/// correct, and what the engine's backstop expects: it refuses an unmarked principal only
/// when the schema declares an enrichment consumer, and such a schema cannot boot without
/// enrichment enabled.
///
/// The two refusals use the shared bodies, so a Flight client cannot learn from the wording
/// anything a GraphQL client could not.
///
/// # Errors
///
/// `PERMISSION_DENIED` on a denial, `UNAVAILABLE` on a transient resolver failure.
pub(super) async fn resolve_identity(
    svc: &super::FraiseQLFlightService,
    ctx: &mut fraiseql_core::security::SecurityContext,
) -> std::result::Result<(), Status> {
    SessionGate::of(svc).resolve_identity(ctx).await
}
