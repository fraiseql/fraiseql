//! Admission: who a request is, which tenant it runs as, and what that tenant lets it
//! spend, decided by one set of steps every transport runs.
//!
//! The steps run in this order, and each lives only here:
//!
//! 1. [`identify`]: the credential the auth layer does not resolve (a static API key), the
//!    request's trace context, and identity enrichment.
//! 2. [`Identified::tenant`]: the tenant key, from the principal and the request's hints.
//! 3. [`Tenant::dispatch`]: the tenant's executor. An unregistered or suspended tenant is refused,
//!    and the tenant's concurrency and per-second quotas are charged.
//! 4. [`Tenant::charge`]: the tenant's cost budget, from the operation's estimated cost.
//!
//! A step takes what the one before it produced, so a transport cannot reach the tenant
//! without having identified the request. It can run its own steps between them: `/graphql`
//! resolves and validates its document, and replays an idempotent mutation, before it
//! dispatches. A transport that runs nothing between them calls [`admit`], which runs the
//! first three in order and answers the request [`Admitted`]. A transport only maps a [`Refusal`]
//! to its wire. Where transports differ, the difference is a field of their [`AdmissionPolicy`],
//! not a copy of a step.
//!
//! A step that refuses records the refusal itself, through [`audit::refused`], naming the
//! request's [`Origin`]: the client address [`identify`] resolved, and the principal.
//!
//! gRPC, which an embedder mounts beside the server and which so holds no [`AppState`], is
//! lent what these steps read as one `Admitter`, and runs them through it.
//!
//! `/ws` identifies its principal again for each subscription, from the principal the auth
//! layer produced, so a subscription is planned and scoped as its subject is identified now.

mod admitted;
#[cfg(feature = "grpc")]
mod admitter;
pub mod audit;
pub mod bearer;
pub mod credential;
#[cfg(feature = "arrow")]
pub(crate) mod flight;
pub(crate) mod revocation;

use axum::http::HeaderMap;
use fraiseql_core::security::{AdmittedCaller, EnrichmentOutcome, SecurityContext, SecurityError};
use fraiseql_error::FraiseQLError;

#[cfg(feature = "grpc")]
pub(crate) use self::admitter::Admitter;
pub use self::{admitted::Admitted, audit::Origin};
use crate::{
    routes::graphql::app_state::AppState,
    service_account::SaAuth,
    tenancy::dispatch::{self, TenantDispatch},
    tracing_utils,
};

/// The answer to a refused bearer token whose validity has passed.
pub const TOKEN_EXPIRED: &str = "Token has expired";
/// The answer to a bearer token that does not validate.
pub const TOKEN_INVALID: &str = "Token is invalid";
/// The answer to a valid bearer token whose session has been revoked.
pub const TOKEN_REVOKED: &str = "Token has been revoked";
/// The answer to a static API key that matches none.
pub const INVALID_API_KEY: &str = "Invalid API key";

/// What a transport's admission runs beyond the steps every transport runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmissionPolicy {
    /// Authenticate a static API key when the auth layer resolved no principal.
    pub api_key:     bool,
    /// Stamp the request's W3C trace context onto the principal.
    pub stamp_trace: bool,
    /// Resolve the subject's identity before the request goes further.
    pub enrich:      bool,
}

impl AdmissionPolicy {
    /// A submission to `/operations/v1/{operation}`.
    pub const ASYNC_OPERATIONS: Self = Self {
        api_key:     false,
        stamp_trace: false,
        enrich:      true,
    };
    /// A read or a cancellation of a submitted operation, which looks it up for its
    /// submitter and executes nothing.
    pub const ASYNC_OPERATION_LOOKUP: Self = Self {
        api_key:     false,
        stamp_trace: false,
        enrich:      false,
    };
    /// `/graphql` over `POST`, `GET` and `QUERY`, and its SSE stream.
    pub const GRAPHQL: Self = Self {
        api_key:     true,
        stamp_trace: true,
        enrich:      true,
    };
    /// A gRPC call. The transport authenticates its bearer itself and reads no API key, and
    /// stamps no trace context onto the principal.
    pub const GRPC: Self = Self {
        api_key:     false,
        stamp_trace: false,
        enrich:      true,
    };
    /// An MCP tool call, over HTTP or stdio.
    pub const MCP: Self = Self {
        api_key:     true,
        stamp_trace: false,
        enrich:      true,
    };
    /// Any request to the MCP HTTP endpoint under `[mcp] require_auth`, before the transport
    /// reads it: whether its credential resolves to a principal at all. Identity is
    /// resolved again, enriched, on the tool call itself.
    pub const MCP_ENDPOINT: Self = Self {
        api_key:     true,
        stamp_trace: false,
        enrich:      false,
    };
    /// A REST route.
    pub const REST: Self = Self {
        api_key:     true,
        stamp_trace: false,
        enrich:      true,
    };
    /// A read of the schema as its caller may see it: `/introspection`, the SDL and JSON
    /// exports and the security metadata. It reads the principal the auth layer produced
    /// and no API key.
    pub const SCHEMA: Self = Self {
        api_key:     false,
        stamp_trace: false,
        enrich:      true,
    };
    /// A request to the storage API. Its buckets and their policies are not tenant-scoped,
    /// but the request is still dispatched to its tenant, so a suspended or unregistered
    /// tenant is refused as on every other transport.
    pub const STORAGE: Self = Self {
        api_key:     true,
        stamp_trace: false,
        enrich:      true,
    };
    /// A caller stored with deferred work, admitted again when the work runs: an async
    /// operation run by its worker, a function dispatch replayed by the ledger's sweep. Its
    /// credential is re-verified before identification, so no API key is read, and the
    /// work carries no request whose trace context could be stamped.
    pub const STORED_CALLER: Self = Self {
        api_key:     false,
        stamp_trace: false,
        enrich:      true,
    };
    /// A `/ws` upgrade, and each periodic re-check of the connection it opens. The auth
    /// layer in front of `/ws` authenticates the connection (a bearer token or a service
    /// account), so no API key is read here.
    pub const SUBSCRIPTION: Self = Self {
        api_key:     false,
        stamp_trace: false,
        enrich:      true,
    };
}

/// Why admission refused a request. A transport maps it to its own wire; the refusal
/// itself is the same whichever door the request came through.
#[derive(Debug)]
pub enum Refusal {
    /// A bearer token whose validity has passed.
    TokenExpired,
    /// A bearer token that does not validate.
    TokenInvalid,
    /// A valid bearer token whose session has been revoked.
    TokenRevoked,
    /// A bearer token and a service-account secret on one request: neither is trusted.
    AmbiguousCredentials,
    /// A static API key was presented, and it is not valid.
    InvalidApiKey,
    /// Identity enrichment denied the subject.
    IdentityDenied,
    /// Identity enrichment could not reach its source.
    IdentityUnavailable,
    /// The tenant could not be resolved: a malformed hint, or one that disagrees with
    /// the principal's tenant.
    Tenant(FraiseQLError),
    /// The tenant registry refused the request: an unregistered or suspended tenant, or
    /// an exhausted quota.
    Dispatch(FraiseQLError),
    /// The operation's estimated cost exceeds the tenant's budget.
    Cost(FraiseQLError),
}

impl Refusal {
    /// The words a refusal of this class is answered with, the same on every transport:
    /// `None` for a tenant, dispatch or cost refusal, whose words are its error's.
    #[must_use]
    pub const fn message(&self) -> Option<&'static str> {
        match self {
            Self::TokenExpired => Some(TOKEN_EXPIRED),
            Self::TokenInvalid => Some(TOKEN_INVALID),
            Self::TokenRevoked => Some(TOKEN_REVOKED),
            Self::AmbiguousCredentials => Some(crate::service_account::AMBIGUOUS_CREDENTIALS),
            Self::InvalidApiKey => Some(INVALID_API_KEY),
            Self::IdentityDenied => Some(EnrichmentOutcome::DENIED_MESSAGE),
            Self::IdentityUnavailable => Some(EnrichmentOutcome::UNAVAILABLE_MESSAGE),
            Self::Tenant(_) | Self::Dispatch(_) | Self::Cost(_) => None,
        }
    }

    /// The words a refusal of this class is recorded with: [`message`](Self::message), or
    /// for a tenant, dispatch or cost refusal its class. Never the request's credential.
    #[must_use]
    pub const fn audit_reason(&self) -> &'static str {
        match self {
            Self::Tenant(_) => "tenant not resolved",
            Self::Dispatch(FraiseQLError::ServiceUnavailable { .. }) => "tenant suspended",
            Self::Dispatch(FraiseQLError::RateLimited { .. }) => "tenant quota exhausted",
            Self::Dispatch(_) => "tenant not served",
            Self::Cost(_) => "cost budget exceeded",
            Self::IdentityUnavailable => "identity unavailable",
            Self::TokenExpired => TOKEN_EXPIRED,
            Self::TokenInvalid => TOKEN_INVALID,
            Self::TokenRevoked => TOKEN_REVOKED,
            Self::AmbiguousCredentials => crate::service_account::AMBIGUOUS_CREDENTIALS,
            Self::InvalidApiKey => INVALID_API_KEY,
            Self::IdentityDenied => EnrichmentOutcome::DENIED_MESSAGE,
        }
    }

    /// The credential this refusal is of, when it is a credential's: what its record says
    /// was presented, whoever the principal was.
    #[must_use]
    pub const fn presented(&self) -> Option<fraiseql_core::security::Provenance> {
        use fraiseql_core::security::Provenance;
        match self {
            Self::TokenExpired | Self::TokenInvalid | Self::TokenRevoked => {
                Some(Provenance::BearerToken)
            },
            Self::InvalidApiKey => Some(Provenance::ApiKey),
            Self::AmbiguousCredentials => Some(Provenance::ServiceAccount),
            Self::IdentityDenied
            | Self::IdentityUnavailable
            | Self::Tenant(_)
            | Self::Dispatch(_)
            | Self::Cost(_) => None,
        }
    }

    /// What a refusal of this class is recorded as: a credential or identity refusal is an
    /// authentication failure, the rest admission's.
    #[must_use]
    pub const fn audit_kind(&self) -> audit::Kind {
        match self {
            Self::TokenExpired
            | Self::TokenInvalid
            | Self::TokenRevoked
            | Self::AmbiguousCredentials
            | Self::InvalidApiKey
            | Self::IdentityDenied => audit::Kind::AuthFailure,
            Self::IdentityUnavailable | Self::Tenant(_) | Self::Dispatch(_) | Self::Cost(_) => {
                audit::Kind::AdmissionRefused
            },
        }
    }

    /// The refusal of a bearer token that did not validate: expired, or otherwise invalid.
    #[must_use]
    pub const fn from_token_error(error: &SecurityError) -> Self {
        match error {
            SecurityError::TokenExpired { .. } => Self::TokenExpired,
            _ => Self::TokenInvalid,
        }
    }
}

/// Resolve a service-account secret on `headers`, before any bearer token is validated.
///
/// A secret beside a bearer token is refused as ambiguous, fail-closed, rather than one of
/// them silently taking precedence. A secret that matches no account resolves to no one,
/// so a static API key on the same header can still be tried.
///
/// # Errors
///
/// [`Refusal::AmbiguousCredentials`], recorded as from `origin`.
pub fn service_account(
    state: &AppState,
    headers: &HeaderMap,
    bearer_presented: bool,
    origin: &Origin,
) -> Result<Option<SecurityContext>, Refusal> {
    let Some(ref accounts) = state.service_account_authenticator else {
        return Ok(None);
    };
    match accounts.resolve(headers, bearer_presented) {
        SaAuth::Authenticated(ctx) => Ok(Some(*ctx)),
        SaAuth::Ambiguous => {
            let refusal = Refusal::AmbiguousCredentials;
            audit::refused(&refusal, origin, audit::AUTHENTICATE, None);
            Err(refusal)
        },
        SaAuth::NoSecret | SaAuth::Unmatched => Ok(None),
    }
}

/// A request whose principal is known: authenticated, stamped and enriched.
#[derive(Debug)]
pub struct Identified {
    caller: Option<AdmittedCaller>,
    origin: Origin,
}

impl Identified {
    /// The principal, or `None` for an anonymous request.
    #[must_use]
    pub fn security_context(&self) -> Option<&SecurityContext> {
        self.caller.as_deref()
    }

    /// The principal, as the executor runs as it, or `None` for an anonymous request.
    #[must_use]
    pub const fn caller(&self) -> Option<&AdmittedCaller> {
        self.caller.as_ref()
    }

    /// The principal, for the execution that runs as it.
    #[must_use]
    pub fn into_caller(self) -> Option<AdmittedCaller> {
        self.caller
    }

    /// Who sent the request, as a refusal's record names them.
    #[must_use]
    pub const fn origin(&self) -> &Origin {
        &self.origin
    }

    /// Resolve the tenant the request runs as: the principal's for an authenticated
    /// caller, the request's hints otherwise. Strict cross-source validation is on exactly
    /// when the compiled schema configures RLS.
    ///
    /// # Errors
    ///
    /// [`Refusal::Tenant`] for a malformed hint, or hints that disagree under strict
    /// validation.
    pub fn tenant(&self, state: &AppState, headers: &HeaderMap) -> Result<Tenant, Refusal> {
        Tenant::of(state, self.security_context(), headers, self.origin.clone())
    }
}

/// What a transport knows of a request when it asks for its admission.
#[derive(Debug)]
pub struct RequestFacts<'a> {
    /// The request's headers: its trace context, an API key, its tenant hints, and the
    /// forwarded address a trusted proxy names.
    pub headers:   &'a HeaderMap,
    /// The transport peer the request came from.
    pub peer:      Option<std::net::IpAddr>,
    /// The principal the transport's authentication resolved, or `None` for none.
    pub principal: Option<SecurityContext>,
}

/// Admit a request: [`identify`] it under `policy`, resolve its tenant
/// ([`Identified::tenant`]), and dispatch it to that tenant ([`Tenant::dispatch`]).
///
/// For a transport that runs nothing of its own between the steps. One that does, as
/// `/graphql` resolves its document before it dispatches, runs the steps itself. The
/// tenant's cost budget is charged afterwards, through [`Admitted::tenant`], once the
/// operation's cost is known.
///
/// # Errors
///
/// The refusal of the step that refused, recorded by that step.
pub async fn admit(
    state: &AppState,
    facts: RequestFacts<'_>,
    policy: &AdmissionPolicy,
) -> Result<Admitted, Refusal> {
    let identified = identify(state, facts.headers, facts.peer, facts.principal, policy).await?;
    let tenant = identified.tenant(state, facts.headers)?;
    let dispatch = tenant.dispatch(state)?;
    Ok(Admitted::new(identified, tenant, dispatch))
}

/// The tenant a request runs as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tenant {
    key:    Option<String>,
    origin: Origin,
}

impl Tenant {
    /// The tenant `security_context` runs as: the principal's for an authenticated caller,
    /// the request's hints otherwise, as [`Identified::tenant`] resolves it.
    ///
    /// # Errors
    ///
    /// [`Refusal::Tenant`] for a malformed hint, or hints that disagree under strict
    /// validation, recorded as from `origin`.
    pub fn of(
        state: &AppState,
        security_context: Option<&SecurityContext>,
        headers: &HeaderMap,
        origin: Origin,
    ) -> Result<Self, Refusal> {
        match dispatch::resolve_tenant_key(state, security_context, headers) {
            Ok(key) => Ok(Self { key, origin }),
            Err(error) => {
                let refusal = Refusal::Tenant(error);
                let requested = audit::requested_tenant(headers);
                audit::refused(&refusal, &origin, "tenant", requested.as_deref());
                Err(refusal)
            },
        }
    }

    /// The tenant work stored under `key` runs in, for work that runs after the request that
    /// stored it, as from `origin`: `None` is the default tenant.
    ///
    /// It reads no headers: the key was resolved from the request that stored the work when
    /// that request was admitted, and nothing the work carries may name another tenant.
    pub(crate) const fn stored(key: Option<String>, origin: Origin) -> Self {
        Self { key, origin }
    }

    /// A tenant named by `key`, for a unit test of what runs after admission.
    #[cfg(all(test, feature = "rest"))]
    pub(crate) fn named(key: &str) -> Self {
        Self {
            key:    Some(key.to_string()),
            origin: Origin::default(),
        }
    }

    /// Record `refusal` at `step`, as a request for this tenant: the default tenant by
    /// [`audit::DEFAULT_TENANT_NAME`]. No step refuses the default tenant today (it has no
    /// quota or cost budget); its name here keeps such a refusal's record the same shape.
    fn refused(&self, refusal: Refusal, step: &'static str) -> Refusal {
        audit::refused(
            &refusal,
            &self.origin,
            step,
            Some(self.key().unwrap_or(audit::DEFAULT_TENANT_NAME)),
        );
        refusal
    }

    /// Record that a resource of tenant `owner` was asked for as this tenant at `step`, and
    /// answered as absent: a transport's own tenant check, which refuses without a
    /// [`Refusal`]. The answer stays the absent one; only the record names the owner.
    /// `owner` is `None` for the default tenant, which the record names
    /// [`audit::DEFAULT_TENANT_NAME`].
    pub fn record_another_tenants(&self, owner: Option<&str>, step: &'static str) {
        audit::record(
            audit::Kind::AdmissionRefused,
            "another tenant's resource",
            &self.origin,
            step,
            Some(owner.unwrap_or(audit::DEFAULT_TENANT_NAME)),
        );
    }

    /// Record that the principal was denied `resource` by the operation named `operation`:
    /// a selection its scope does not grant. The record names the principal's tenant as its
    /// own and this tenant, the default one by [`audit::DEFAULT_TENANT_NAME`], as the one
    /// requested.
    pub fn record_denied(&self, resource: &str, operation: &str) {
        audit::denied(
            &self.origin,
            resource,
            operation,
            Some(self.key().unwrap_or(audit::DEFAULT_TENANT_NAME)),
        );
    }

    /// The tenant's key, or `None` for the default executor.
    #[must_use]
    pub fn key(&self) -> Option<&str> {
        self.key.as_deref()
    }

    /// The tenant's executor, for reading its compiled schema before the request is
    /// dispatched. It charges none of the tenant's quotas and holds no permit.
    ///
    /// # Errors
    ///
    /// [`Refusal::Dispatch`] for an unregistered key or a suspended tenant.
    pub fn executor(
        &self,
        state: &AppState,
    ) -> Result<arc_swap::Guard<std::sync::Arc<fraiseql_core::runtime::Executor>>, Refusal> {
        state
            .executor_for_tenant(self.key())
            .map_err(|error| self.refused(Refusal::Dispatch(error), "dispatch"))
    }

    /// The tenant's executor, holding its concurrency permit for as long as the returned
    /// value lives.
    ///
    /// # Errors
    ///
    /// [`Refusal::Dispatch`] for an unregistered key, a suspended tenant or an exhausted
    /// quota.
    pub fn dispatch(&self, state: &AppState) -> Result<TenantDispatch, Refusal> {
        dispatch::dispatch_to_tenant(state, self.key())
            .map_err(|error| self.refused(Refusal::Dispatch(error), "dispatch"))
    }

    /// The meter a request whose cost the engine scores read by read lends with its request
    /// budget: `dispatch::registry_cost_meter` over the state's registry, keyed on the
    /// principal's actor class. `None` when the request names no registered tenant with a
    /// cost budget.
    #[must_use]
    pub fn cost_meter(
        &self,
        state: &AppState,
        security_context: Option<&SecurityContext>,
    ) -> Option<std::sync::Arc<dyn fraiseql_core::security::CostMeter>> {
        dispatch::registry_cost_meter(
            state.tenant_registry()?,
            self.key()?,
            security_context.map(SecurityContext::actor_type),
        )
    }

    /// Charge the tenant's cost budget with the operation's estimated `cost`, keyed on the
    /// principal's actor class. `None` is a document that does not parse, which the
    /// executor refuses.
    ///
    /// # Errors
    ///
    /// [`Refusal::Cost`] when `cost` exceeds the tenant's per-request budget or exhausts
    /// its window.
    pub fn charge(
        &self,
        state: &AppState,
        security_context: Option<&SecurityContext>,
        cost: Option<u64>,
    ) -> Result<(), Refusal> {
        dispatch::charge_cost_budget(state, self.key(), security_context, cost)
            .map_err(|error| self.refused(Refusal::Cost(error), "charge"))
    }
}

/// Identify a request from the principal the auth layer resolved: authenticate a static
/// API key when it resolved none, stamp the trace context, and enrich the identity, each
/// when `policy` says to.
///
/// The auth layer has already authenticated a JWT or a service account, and refused a
/// bearer presented beside a service-account secret as ambiguous. A service account's
/// `run_as` ceiling takes precedence over a static API key on the same header (ADR-0018),
/// so the key is tried only for a request the layer resolved to no one.
///
/// The request comes from `peer`; its client address is resolved from it and `headers` by
/// the server's proxy rule, the one the rate limiter keys on.
///
/// # Errors
///
/// [`Refusal::InvalidApiKey`], [`Refusal::IdentityDenied`] or
/// [`Refusal::IdentityUnavailable`], recorded.
pub async fn identify(
    state: &AppState,
    headers: &HeaderMap,
    peer: Option<std::net::IpAddr>,
    security_context: Option<SecurityContext>,
    policy: &AdmissionPolicy,
) -> Result<Identified, Refusal> {
    identify_from(
        Sources {
            #[cfg(feature = "auth")]
            identity: &state.identity,
            api_keys: state.api_key_authenticator.as_ref(),
        },
        Origin::deferred(state.client_address.deferred(headers, peer)),
        headers,
        security_context,
        policy,
        None,
    )
    .await
}

/// What identification reads: the server's, or what an [`Admitter`] was lent.
struct Sources<'a> {
    /// What a principal resolves against.
    #[cfg(feature = "auth")]
    identity: &'a crate::identity::RequestIdentity,
    /// The static API keys, when the deployment configures them.
    api_keys: Option<&'a std::sync::Arc<crate::api_key::ApiKeyAuthenticator>>,
}

/// [`identify`]'s body, for a request from `client` (its address, no principal yet) that
/// named `requested` as its tenant, when that is known before identification.
///
/// A refusal names the principal known when it was refused; an admitted request has the
/// principal's names copied once, into the [`Identified`] it returns.
async fn identify_from(
    sources: Sources<'_>,
    client: Origin,
    headers: &HeaderMap,
    security_context: Option<SecurityContext>,
    policy: &AdmissionPolicy,
    requested: Option<&str>,
) -> Result<Identified, Refusal> {
    let mut security_context = security_context;
    if policy.api_key && security_context.is_none() {
        // Only a request with no principal is tried, so its refusal names none.
        security_context = authenticate_api_key(sources.api_keys, headers)
            .await
            .inspect_err(|refusal| audit::refused(refusal, &client, audit::IDENTIFY, requested))?;
    }
    if policy.stamp_trace {
        security_context = stamp_trace_context(headers, security_context);
    }
    #[cfg(feature = "auth")]
    if policy.enrich {
        // Enrichment changes the principal's roles and attributes, never the subject,
        // tenant or credential a record names.
        enrich_identity(sources.identity, security_context.as_mut()).await.inspect_err(
            |refusal| {
                let origin = client.as_principal(security_context.as_ref());
                audit::refused(refusal, &origin, audit::IDENTIFY, requested);
            },
        )?;
    }
    Ok(Identified {
        origin: client.as_principal(security_context.as_ref()),
        caller: security_context.map(admitted),
    })
}

/// `principal`, as admission produced it: what the executor runs as.
///
/// The one place a request's principal becomes an [`AdmittedCaller`]: [`identify_from`]
/// for every transport inside this crate, and Flight's admission of a session's user.
#[allow(clippy::disallowed_methods)] // Reason: admission is the one producer of an admitted caller
pub(crate) const fn admitted(principal: SecurityContext) -> AdmittedCaller {
    AdmittedCaller::from_admission(principal)
}

/// `principal`, run as by a door that does not identify it through admission: a
/// subscription served with no application state, and stored work replayed without the
/// `auth` feature. Listed in `tools/admission-calls.allow` at each caller.
pub(crate) const fn not_identified(principal: SecurityContext) -> AdmittedCaller {
    admitted(principal)
}

/// The principal a static API key on `headers` names, or `None` when none is presented.
async fn authenticate_api_key(
    api_keys: Option<&std::sync::Arc<crate::api_key::ApiKeyAuthenticator>>,
    headers: &HeaderMap,
) -> Result<Option<SecurityContext>, Refusal> {
    let Some(authenticator) = api_keys else {
        return Ok(None);
    };
    match authenticator.authenticate(headers).await {
        crate::api_key::ApiKeyResult::Authenticated(ctx) => {
            tracing::debug!("Authenticated via API key");
            Ok(Some(*ctx))
        },
        crate::api_key::ApiKeyResult::Invalid => Err(Refusal::InvalidApiKey),
        crate::api_key::ApiKeyResult::NotPresent => Ok(None),
    }
}

/// Stamp the request's W3C trace context onto the principal.
///
/// The change-log write records both the scalar `trace_id` and the full parsed
/// `trace_context` (#375), which is what makes a row traceable to the request that wrote
/// it. An anonymous request has no principal to stamp, so its change-log rows keep
/// `trace_id` NULL, as they keep `tenant_id`.
fn stamp_trace_context(
    headers: &HeaderMap,
    security_context: Option<SecurityContext>,
) -> Option<SecurityContext> {
    let mut security_context = security_context;
    if let Some(trace_id) = tracing_utils::extract_trace_id(headers) {
        security_context = security_context.map(|ctx| ctx.with_trace_id(trace_id));
    }
    if let Some(trace_context) = tracing_utils::extract_trace_context_json(headers) {
        security_context = security_context.map(|ctx| ctx.with_trace_context(trace_context));
    }
    security_context
}

/// Resolve the subject's database identity and merge it under the forge-proof
/// `fraiseql.enriched.*` namespace (#539), before the request is dispatched, so RLS, views
/// and injected parameters scope on a database-derived identity. An anonymous request has
/// no subject and proceeds unchanged.
#[cfg(feature = "auth")]
async fn enrich_identity(
    identity: &crate::identity::RequestIdentity,
    security_context: Option<&mut SecurityContext>,
) -> Result<(), Refusal> {
    match crate::identity::resolve_request_identity(identity, security_context).await {
        crate::identity::EnrichmentOutcome::Proceed => Ok(()),
        crate::identity::EnrichmentOutcome::Denied => Err(Refusal::IdentityDenied),
        crate::identity::EnrichmentOutcome::Unavailable => Err(Refusal::IdentityUnavailable),
    }
}

/// `principal` identified against `identity` for a subscription's row policy (#596), on a
/// `/ws` mounted without the application: the server-resolved `fraiseql.enriched.*` field
/// its owner is derived from, and the roles matched against those the policy lets see every
/// row. `None` when there is no principal, or nothing to identify it against. A `/ws`
/// mounted with the application identifies each subscription's principal through
/// [`identify`] instead, from the principal the auth layer produced.
///
/// # Errors
///
/// [`Refusal::IdentityDenied`] or [`Refusal::IdentityUnavailable`] when the resolver denies
/// the subject or cannot answer, recorded at the `identify` step: the subscription is
/// refused, as `/graphql` refuses a request, whatever roles the principal carries.
#[cfg(feature = "auth")]
pub(crate) async fn enrich_for_policy(
    identity: &crate::identity::RequestIdentity,
    principal: Option<&SecurityContext>,
) -> Result<Option<SecurityContext>, Refusal> {
    if identity.is_empty() || principal.is_none() {
        return Ok(None);
    }
    identify_from(
        Sources {
            identity,
            api_keys: None,
        },
        Origin::new(String::new(), None),
        &HeaderMap::new(),
        principal.cloned(),
        &AdmissionPolicy::SUBSCRIPTION,
        None,
    )
    .await
    .map(|identified| identified.into_caller().map(AdmittedCaller::into_context))
}

/// Identify `principal`, a caller stored with deferred work whose credential has just been
/// re-verified, against `identity` when the work runs: from `address`, the work's own (the
/// async worker or the function ledger's replay), in tenant `requested`, the one the work
/// was recorded for. A refusal is recorded once, at the `identify` step, as a request's is.
///
/// # Errors
///
/// [`Refusal::IdentityDenied`] or [`Refusal::IdentityUnavailable`], recorded.
#[cfg(feature = "auth")]
pub(crate) async fn identify_stored(
    identity: &crate::identity::RequestIdentity,
    address: &str,
    requested: &str,
    principal: SecurityContext,
) -> Result<Identified, Refusal> {
    identify_from(
        Sources {
            identity,
            api_keys: None,
        },
        Origin::new(address.to_owned(), None),
        &HeaderMap::new(),
        Some(principal),
        &AdmissionPolicy::STORED_CALLER,
        Some(requested),
    )
    .await
}

#[cfg(test)]
mod tests;

#[cfg(all(test, feature = "arrow"))]
#[path = "flight_tests.rs"]
mod flight_tests;

#[cfg(test)]
#[path = "admission_calls_guard_tests.rs"]
mod admission_calls_guard_tests;

#[cfg(test)]
#[path = "audit_guard_tests.rs"]
mod audit_guard_tests;
