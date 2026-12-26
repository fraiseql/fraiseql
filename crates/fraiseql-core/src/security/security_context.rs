//! Security context for runtime authorization
//!
//! This module provides the `SecurityContext` struct that flows through the executor,
//! carrying information about the authenticated user and their permissions.
//!
//! The security context is extracted from:
//! - JWT claims (`user_id` from 'sub', roles from 'roles', etc.)
//! - HTTP headers (`request_id`, `tenant_id`, etc.)
//! - Configuration (OAuth provider, scopes, etc.)
//!
//! # Architecture
//!
//! ```text
//! HTTP Request with Authorization header
//!     ↓
//! OidcValidator → AuthenticatedUser
//!     ↓
//! SecurityContext (created from AuthenticatedUser + request metadata)
//!     ↓
//! Executor (with context available for RLS policy evaluation)
//! ```
//!
//! # RLS Integration
//!
//! The `SecurityContext` is passed to `RLSPolicy::evaluate()` to determine what
//! rows a user can access. Policies are compiled into schema.compiled.json
//! and evaluated at runtime with the `SecurityContext`.

use std::collections::HashMap;

use fraiseql_time::{Timestamp, jiff::SignedDuration};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    security::{ActorType, AuthenticatedUser, derive_actor},
    types::{TenantId, UserId},
};

/// Extract the user's roles from the (signature-verified) JWT custom claims.
///
/// Reads, in order, the scalar `role` claim, the `roles` array, and the
/// `fraiseql_roles` array, then sorts and de-duplicates. Without this, `SecurityContext.roles` was
/// always empty and every `requires_role` operation was unreachable over HTTP (#503).
fn roles_from_claims(extra_claims: &HashMap<String, serde_json::Value>) -> Vec<String> {
    let mut roles = Vec::new();

    if let Some(serde_json::Value::String(role)) = extra_claims.get("role") {
        roles.push(role.clone());
    }

    for key in ["roles", "fraiseql_roles"] {
        if let Some(serde_json::Value::Array(values)) = extra_claims.get(key) {
            roles.extend(values.iter().filter_map(|v| match v {
                serde_json::Value::String(role) => Some(role.clone()),
                _ => None,
            }));
        }
    }

    roles.sort();
    roles.dedup();
    roles
}

/// What a transport should do after an enrichment attempt (#1336).
///
/// Lives here rather than in `fraiseql-server` because a third crate needs it:
/// `fraiseql-arrow`'s Flight transport resolves through the [`CallerAdmission`] seam
/// below and must answer a denial exactly as the other six transports do (#1349).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnrichmentOutcome {
    /// Identity resolved and merged — continue to dispatch.
    Proceed,
    /// Permanent denial — fail closed (403 / `PERMISSION_DENIED`) before any data query.
    Denied,
    /// Transient resolver failure — fail the request (503 / `UNAVAILABLE`), never fall
    /// through to an unscoped query.
    Unavailable,
}

impl EnrichmentOutcome {
    /// The outward body for a denial. Generic by design: the precise reason is logged
    /// server-side, never surfaced, so the response cannot be used as an actor-table
    /// existence oracle. One constant rather than a literal per transport, because a
    /// transport that phrased it differently would leak the difference between "unknown
    /// subject" and "denied subject".
    pub const DENIED_MESSAGE: &'static str = "Access denied";
    /// The outward body for a transient resolver failure — distinct from a denial,
    /// because a client may retry this one and must not retry the other.
    pub const UNAVAILABLE_MESSAGE: &'static str = "Identity resolution temporarily unavailable";
}

/// An owned, `Send` boxed future — the object-safe async return used instead of a new
/// `async_trait`, keeping the dyn-dispatch ratchet flat (ADR-0016 §2.2).
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// Admit the user a transport's verified credential names, as the
/// [`AdmittedCaller`](crate::security::AdmittedCaller) its call runs as.
///
/// The principal is built from the user's claims, and its database identity resolved when
/// the deployment resolves identities. The implementation lives in `fraiseql-server`, as
/// admission's identity step, which every other transport's caller passes; this is the seam a crate
/// that cannot depend on the server calls. Its one caller is `fraiseql-arrow`'s Flight handlers,
/// which build a session's principal from its token. A Flight service without one runs no
/// session-authenticated call.
pub trait CallerAdmission: Send + Sync {
    /// Admit `user`, or answer why its identity did not resolve.
    ///
    /// All-or-nothing: a principal whose identity is denied, or cannot be resolved now,
    /// is answered for the transport's refusal record, and the transport stops the call.
    /// One that resolves is marked [`EnrichmentMark::Resolved`], which keeps the engine's
    /// backstop from refusing it downstream.
    ///
    /// The principal's tenant is read from the claim `tenant_claim` names.
    fn admit<'a>(
        &'a self,
        user: &'a AuthenticatedUser,
        tenant_claim: Option<&'a str>,
    ) -> BoxFuture<'a, Result<crate::security::AdmittedCaller, Unresolved>>;
}

/// Why a principal's identity did not resolve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unresolved {
    /// The resolver denies the subject: refused (403 / `PERMISSION_DENIED`).
    Denied,
    /// The resolver cannot answer now: refused (503 / `UNAVAILABLE`), never served
    /// unresolved.
    Unavailable,
}

/// The validation of a bearer token, for a crate that cannot depend on the server: its
/// signature, issuer, audience and expiry.
///
/// The implementation lives in `fraiseql-server`, as admission's bearer step, which every
/// transport validates a bearer token through; this is the seam Arrow Flight's handshake
/// calls, as it calls [`TokenRevocationCheck`] for the token's session. It records nothing:
/// the transport that answers the call records its refusal.
pub trait BearerAdmission: Send + Sync {
    /// The user `token` names, or why it does not validate.
    fn validate<'a>(
        &'a self,
        token: &'a str,
    ) -> BoxFuture<'a, Result<AuthenticatedUser, crate::security::SecurityError>>;
}

/// Whether a token the caller has already validated is still admissible: the revocation
/// store's verdict on its `jti`, and on its subject's revoke-all epoch.
///
/// The implementation lives in `fraiseql-server`, beside the store; this is the seam a
/// crate that cannot depend on the server calls, as [`CallerAdmission`] is. A transport
/// that admits a token through it answers a revoked one exactly as `/graphql` does.
pub trait TokenRevocationCheck: Send + Sync {
    /// `Ok` when the token may proceed; otherwise the reason it is refused, worded as the
    /// HTTP transports word it.
    ///
    /// `jti` and `iat` are the token's own claims, `None` when it has none: a missing
    /// `jti` is refused when the store requires one, and otherwise only the subject's
    /// revoke-all epoch applies.
    fn check<'a>(
        &'a self,
        jti: Option<&'a str>,
        sub: &'a str,
        iat: Option<i64>,
    ) -> BoxFuture<'a, Result<(), &'static str>>;
}

/// How a principal satisfied the enrichment requirement (#1336).
///
/// The contract `[identity.enrichment]` documents is "every authenticated
/// request resolves and fail-closes". Enforcing it needs the engine to tell an
/// *enriched* principal from one that never met a resolver — and the transports
/// that produce principals are not all in one crate, so the answer rides on the
/// context rather than on a per-deployment flag the producer might not see.
///
/// There is deliberately **no** `NotResolved` variant: the absence of a mark is
/// that state. A variant would be settable, and anything settable eventually
/// gets set by the code path that should have refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnrichmentMark {
    /// The resolver ran and the identity resolved — or the principal already
    /// carried server-injected `fraiseql.enriched.*` fields, which stand in lieu
    /// of a resolve (ADR-0018 decision 5).
    Resolved,
    /// A principal with no subject to resolve: the server acting as itself
    /// (`system_job`). Set at exactly one construction site, never as a fallback
    /// for "no resolver was available" — that case must fail closed.
    Exempt,
}

impl EnrichmentMark {
    const EXEMPT: &'static str = "exempt";
    const RESOLVED: &'static str = "resolved";

    /// The wire token stored in the context attribute.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Resolved => Self::RESOLVED,
            Self::Exempt => Self::EXEMPT,
        }
    }
}

/// Security context for authorization evaluation.
///
/// Carries information about the authenticated user and their permissions
/// throughout the request lifecycle.
///
/// # Fields
///
/// - `user_id`: Unique identifier for the authenticated user (from JWT 'sub' claim)
/// - `roles`: User's roles (e.g., `["admin", "moderator"]`, from JWT 'roles' claim)
/// - `tenant_id`: Organization/tenant identifier for multi-tenant systems
/// - `scopes`: OAuth/permission scopes (e.g., `["read:user", "write:post"]`)
/// - `attributes`: Custom claims from JWT (e.g., department, region, tier)
/// - `request_id`: Correlation ID for audit logging and tracing
/// - `ip_address`: Client IP address for geolocation and fraud detection
/// - `authenticated_at`: When the JWT was issued
/// - `expires_at`: When the JWT expires
/// - `issuer`: Token issuer for multi-issuer systems
/// - `audience`: Token audience for validation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecurityContext {
    /// User ID (from JWT 'sub' claim)
    pub user_id: UserId,

    /// User's roles (e.g., `["admin", "moderator"]`)
    ///
    /// Extracted from JWT 'roles' claim or derived from other claims.
    /// Used for role-based access control (RBAC) decisions.
    pub roles: Vec<String>,

    /// Tenant/organization ID (for multi-tenancy)
    ///
    /// When present, RLS policies can enforce tenant isolation.
    /// Extracted from JWT '`tenant_id`' or X-Tenant-Id header.
    pub tenant_id: Option<TenantId>,

    /// OAuth/permission scopes
    ///
    /// Format: `{action}:{resource}` or `{action}:{type}.{field}`
    /// Examples:
    /// - `read:user`
    /// - `write:post`
    /// - `read:User.email`
    /// - `admin:*`
    ///
    /// Extracted from JWT 'scope' claim.
    pub scopes: Vec<String>,

    /// Custom attributes from JWT claims
    ///
    /// Arbitrary key-value pairs from JWT payload.
    /// Examples: "department", "region", "tier", "country"
    ///
    /// Used by custom RLS policies that need domain-specific attributes.
    pub attributes: HashMap<String, serde_json::Value>,

    /// Request correlation ID for audit trails
    ///
    /// Extracted from X-Request-Id header or generated.
    /// Used for tracing and audit logging across services.
    pub request_id: String,

    /// Client IP address
    ///
    /// Extracted from X-Forwarded-For or connection socket.
    /// Used for geolocation and fraud detection in RLS policies.
    pub ip_address: Option<String>,

    /// When the JWT was issued
    pub authenticated_at: Timestamp,

    /// When the JWT expires
    pub expires_at: Timestamp,

    /// Token issuer (for multi-issuer systems)
    pub issuer: Option<String>,

    /// Token audience (for audience validation)
    pub audience: Option<String>,

    /// Normalised email address from the JWT `email` claim.
    ///
    /// Available as `jwt:email` in session variable mappings for RLS policies.
    pub email: Option<String>,

    /// Normalised display name from the JWT `name` claim.
    ///
    /// Available as `jwt:name` or `jwt:display_name` in session variable mappings.
    pub display_name: Option<String>,
}

impl SecurityContext {
    /// Attribute key under which the delegated user's UUID is carried (string
    /// form), for an agent request acting on behalf of a human. Read back via
    /// [`acting_for`](Self::acting_for) (#390).
    pub const ACTING_FOR_ATTRIBUTE: &'static str = "fraiseql.acting_for";
    /// Attribute key under which the request's [`ActorType`] is carried (the
    /// `snake_case` token), derived at [`from_user`](Self::from_user) and read
    /// back via [`actor_type`](Self::actor_type) (#390).
    pub const ACTOR_TYPE_ATTRIBUTE: &'static str = "fraiseql.actor_type";
    /// Attribute key recording that this principal passed the enrichment seam
    /// (#1336). Absent means "no transport resolved this principal", which is
    /// the fail-closed case the engine refuses when the schema declares an
    /// enrichment consumer — see [`EnrichmentMark`].
    pub const ENRICHMENT_ATTRIBUTE: &'static str = "fraiseql.enrichment";
    /// Attribute key listing the roles the enrichment seam added to this principal, beyond
    /// the ones its credential carried: assigned roles and the enrichment row's roles.
    /// Read by [`enrichment_roles`](Self::enrichment_roles), so a principal resolved again
    /// later can drop them first and gain only what is granted then.
    pub const ENRICHMENT_ROLES_ATTRIBUTE: &'static str = "fraiseql.enrichment_roles";
    /// Attribute key recording the authenticator this principal came from (#1628). Set only
    /// by the constructors; read by [`provenance`](Self::provenance).
    pub const PROVENANCE_ATTRIBUTE: &'static str = "fraiseql.provenance";
    /// Attribute key under which the originating request's full W3C trace context
    /// is carried (a JSON object), used to populate the change-log `trace_context`
    /// JSONB column (#375).
    pub const TRACE_CONTEXT_ATTRIBUTE: &'static str = "fraiseql.trace_context";
    /// Attribute key under which the originating request's W3C trace id is
    /// stamped. Set by the server's request pipeline from the inbound
    /// `traceparent` header; read back via [`trace_id`](Self::trace_id).
    pub const TRACE_ID_ATTRIBUTE: &'static str = "fraiseql.trace_id";
    /// Attribute key under which the ingress transport is carried (#376): the
    /// door this request came through, e.g. `"mcp"`. Set by a transport that
    /// declares itself (via [`with_transport`](Self::with_transport)) — never
    /// from a client field: the `fraiseql.` namespace is stripped from token
    /// claims by the extractor, so a caller cannot forge it. Recorded into the
    /// change-log row's `extra_metadata.transport`.
    pub const TRANSPORT_ATTRIBUTE: &'static str = "fraiseql.transport";

    /// Create a security context from an authenticated user and request metadata.
    ///
    /// # Arguments
    ///
    /// * `user` - Authenticated user from JWT validation
    /// * `request_id` - Correlation ID for this request
    ///
    /// # Example
    ///
    /// ```no_run
    /// // Requires: a live AuthenticatedUser from JWT validation.
    /// // See: tests/integration/ for runnable examples.
    /// # use fraiseql_core::security::SecurityContext;
    /// # use fraiseql_core::security::AuthenticatedUser;
    /// # let authenticated_user: AuthenticatedUser = panic!("example");
    /// let context = SecurityContext::from_user(&authenticated_user, "req-123".to_string());
    /// ```
    #[must_use]
    pub fn from_user(user: &AuthenticatedUser, request_id: String) -> Self {
        // Classify the actor from the (signature-verified) JWT material at
        // construction time, so every auth path (OIDC, HS256, gRPC, MCP) that
        // builds a context from a user gets it. The API-key path overrides to
        // ServiceAccount at its own construction site (#390).
        let (actor_type, acting_for) =
            derive_actor(user.user_id.as_str(), &user.scopes, &user.extra_claims);
        SecurityContext {
            user_id: user.user_id.clone(),
            roles: roles_from_claims(&user.extra_claims),
            tenant_id: None,
            scopes: user.scopes.clone(),
            attributes: HashMap::new(),
            request_id,
            ip_address: None,
            authenticated_at: Timestamp::now(),
            expires_at: user.expires_at,
            // The issuer that vouched for the token (#1400); the validator forwards
            // `iss` among the claims it verified.
            issuer: user.extra_claims.get("iss").and_then(|v| v.as_str()).map(String::from),
            audience: None,
            email: user.email.clone(),
            display_name: user.display_name.clone(),
        }
        .with_actor_type(actor_type)
        .with_acting_for(acting_for)
        .with_provenance(user.provenance)
    }

    /// The principal a validated token names, as every transport builds it: [`from_user`],
    /// plus the token's claims.
    ///
    /// - The token's extra claims become `attributes`, so custom claims (`org_id`, roles, …) reach
    ///   RLS policies and session-variable injection.
    /// - A claim in the framework-reserved `fraiseql.` namespace is skipped, so a token carrying a
    ///   claim literally named `fraiseql.actor_type` cannot forge the recorded actor.
    /// - `tenant_id` comes from `tenant_claim`, the claim the compiled schema names its tenant by
    ///   (`[tenancy] tenant_claim`). A tenant is a non-empty string or a number spelled in decimal;
    ///   any other shape names none. `None` means no claim is configured on this path, so there is
    ///   no tenant, and everything that scopes by tenant fails closed instead of guessing.
    ///
    /// [`from_user`]: Self::from_user
    #[must_use]
    pub fn from_token_claims(
        user: &AuthenticatedUser,
        request_id: String,
        tenant_claim: Option<&str>,
    ) -> Self {
        let mut context = Self::from_user(user, request_id);
        for (key, value) in &user.extra_claims {
            if key.starts_with("fraiseql.") {
                continue;
            }
            context.attributes.insert(key.clone(), value.clone());
        }
        context.tenant_id = tenant_claim
            .and_then(|claim| context.jwt_claim(claim, claim))
            .and_then(|value| match value {
                serde_json::Value::String(s) if !s.is_empty() => Some(s),
                serde_json::Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
            .map(crate::types::TenantId::new);
        context
    }

    /// Construct the context for an internal scheduled / system job (#573 D6).
    ///
    /// Unlike [`from_user`](Self::from_user), this carries **no JWT and no request**
    /// — it is the server acting *as itself* for background work: a scheduled
    /// [`Source`](crate::schema::SourceDefinition), and (in future) `after:ingest`
    /// handlers and saga steps. It is the first and, at introduction, only
    /// construction of [`ActorType::SystemJob`].
    ///
    /// Its authority is **exactly** the `roles` + `scopes` the caller grants (the
    /// source's `run_as` ceiling). With neither, it is **fail-closed**: no roles and
    /// no scopes mean every RBAC / field-authz check denies and — with no `tenant` —
    /// tenant-scoped RLS admits nothing. A source therefore cannot write until an
    /// operator grants it a ceiling.
    ///
    /// `tenant` scopes writes for a single-tenant or global source (`None` = global
    /// / NULL tenant); a multi-tenant source leaves it `None` and re-scopes each
    /// write per message via [`with_tenant`](Self::with_tenant). `job_id` names the
    /// job (the source name) and becomes the `system_job:<id>` principal for the
    /// audit envelope; `request_id` correlates a single firing.
    ///
    /// The [`ActorType`] is *recorded* for audit, never an authorization input — the
    /// authority comes solely from `roles`/`scopes`.
    #[must_use]
    pub fn system_job(
        job_id: impl Into<String>,
        request_id: impl Into<String>,
        roles: Vec<String>,
        scopes: Vec<String>,
        tenant: Option<TenantId>,
    ) -> Self {
        let mut ctx = Self::principal_from_ceiling(
            format!("system_job:{}", job_id.into()),
            request_id,
            roles,
            scopes,
            tenant,
            ActorType::SystemJob,
        )
        .with_provenance(crate::security::Provenance::SystemJob);
        // #1336: the server acting as itself has no subject a resolver could look
        // up, so it is exempt from the enrichment requirement — stated here, at the
        // one site that mints such a principal, rather than inferred downstream from
        // "nothing resolved it".
        ctx.mark_enrichment(EnrichmentMark::Exempt);
        ctx
    }

    /// Mint a **service-account** context from a `run_as` ceiling (ADR-0018).
    ///
    /// A service account is an *external* credentialed caller — a daemon or service
    /// authenticated by a static secret — as opposed to an internal
    /// [`system_job`](Self::system_job) firing. Authority is **exactly** the `run_as`
    /// ceiling (`roles`/`scopes`/`tenant`); an absent/empty ceiling ⇒ no authority (RLS
    /// and field-authz deny its writes). The identity is `service_account:<name>` and the
    /// [`ActorType`] is [`ServiceAccount`](ActorType::ServiceAccount) — recorded for audit
    /// (`tb_entity_change_log.actor_type`), never an authorization input.
    #[must_use]
    pub fn service_account(
        name: impl Into<String>,
        request_id: impl Into<String>,
        roles: Vec<String>,
        scopes: Vec<String>,
        tenant: Option<TenantId>,
    ) -> Self {
        Self::principal_from_ceiling(
            format!("service_account:{}", name.into()),
            request_id,
            roles,
            scopes,
            tenant,
            ActorType::ServiceAccount,
        )
        .with_provenance(crate::security::Provenance::ServiceAccount)
    }

    /// Shared body for a machine principal minted from a `run_as` ceiling. The authority
    /// is exactly `roles`/`scopes`/`tenant`; `user_id` + `actor_type` carry the
    /// provenance (audit-only). Wrapped by [`system_job`](Self::system_job) and
    /// [`service_account`](Self::service_account).
    fn principal_from_ceiling(
        user_id: String,
        request_id: impl Into<String>,
        roles: Vec<String>,
        scopes: Vec<String>,
        tenant: Option<TenantId>,
        actor_type: ActorType,
    ) -> Self {
        let now = Timestamp::now();
        SecurityContext {
            user_id: UserId(user_id),
            roles,
            tenant_id: tenant,
            scopes,
            attributes: HashMap::new(),
            request_id: request_id.into(),
            ip_address: None,
            authenticated_at: now,
            // A machine principal's identity is minted fresh per request/firing and does
            // not outlive it; a generous window keeps any TTL check from tripping
            // mid-run (mirrors the live host's default context).
            expires_at: now + SignedDuration::from_hours(24),
            issuer: None,
            audience: None,
            email: None,
            display_name: None,
        }
        .with_actor_type(actor_type)
    }

    /// Check if the user has a specific role.
    ///
    /// # Arguments
    ///
    /// * `role` - Role name to check (e.g., "admin", "moderator")
    ///
    /// # Returns
    ///
    /// `true` if the user has the specified role, `false` otherwise.
    #[must_use]
    pub fn has_role(&self, role: &str) -> bool {
        self.roles.iter().any(|r| r == role)
    }

    /// Check if the user has a specific scope, by [`super::scope_grants`]: `admin:*`
    /// matches any `admin:…` scope.
    ///
    /// # Arguments
    ///
    /// * `scope` - Scope to check (e.g., "read:user", "write:post")
    ///
    /// # Returns
    ///
    /// `true` if the user has the specified scope, `false` otherwise.
    #[must_use]
    pub fn has_scope(&self, scope: &str) -> bool {
        self.scopes.iter().any(|granted| super::scope_grants(granted, scope))
    }

    /// Get a custom attribute from the JWT claims.
    ///
    /// # Arguments
    ///
    /// * `key` - Attribute name
    ///
    /// # Returns
    ///
    /// The attribute value if present, `None` otherwise.
    #[must_use]
    pub fn get_attribute(&self, key: &str) -> Option<&serde_json::Value> {
        self.attributes.get(key)
    }

    /// The originating request's W3C trace id, when the server stamped one from
    /// the inbound `traceparent` header.
    ///
    /// Used to populate the change-log `trace_id` column so an outbox row links
    /// back to its distributed trace (#375); the #392 perf tooling surfaces it as
    /// the investigation handle. `None` when the request carried no trace context.
    #[must_use]
    pub fn trace_id(&self) -> Option<&str> {
        self.attributes
            .get(Self::TRACE_ID_ATTRIBUTE)
            .and_then(serde_json::Value::as_str)
    }

    /// Stamp the originating request's W3C trace id onto the context (carried in
    /// `attributes`). Read back via [`trace_id`](Self::trace_id).
    #[must_use]
    pub fn with_trace_id(mut self, trace_id: impl Into<String>) -> Self {
        self.attributes.insert(
            Self::TRACE_ID_ATTRIBUTE.to_string(),
            serde_json::Value::String(trace_id.into()),
        );
        self
    }

    /// The originating request's full W3C trace context (a JSON object), when the
    /// server stamped one from the inbound `traceparent`/`tracestate` headers.
    ///
    /// Used to populate the change-log `trace_context` JSONB column so an outbox
    /// row carries enough to re-propagate the distributed trace (#375). `None` when
    /// the request carried no valid trace context.
    #[must_use]
    pub fn trace_context(&self) -> Option<&serde_json::Value> {
        self.attributes.get(Self::TRACE_CONTEXT_ATTRIBUTE)
    }

    /// Stamp the originating request's full W3C trace context (a JSON object) onto
    /// the context (carried in `attributes`). Read back via
    /// [`trace_context`](Self::trace_context).
    #[must_use]
    pub fn with_trace_context(mut self, trace_context: serde_json::Value) -> Self {
        self.attributes.insert(Self::TRACE_CONTEXT_ATTRIBUTE.to_string(), trace_context);
        self
    }

    /// The request's actor classification (#390). Derived at
    /// [`from_user`](Self::from_user); [`ActorType::HumanUser`] when unset (e.g. a
    /// context built directly without derivation).
    #[must_use]
    pub fn actor_type(&self) -> ActorType {
        self.attributes
            .get(Self::ACTOR_TYPE_ATTRIBUTE)
            .and_then(serde_json::Value::as_str)
            .and_then(ActorType::from_token)
            .unwrap_or_default()
    }

    /// Stamp the request's [`ActorType`] onto the context (carried in
    /// `attributes`). Read back via [`actor_type`](Self::actor_type).
    #[must_use]
    pub fn with_actor_type(mut self, actor_type: ActorType) -> Self {
        self.attributes.insert(
            Self::ACTOR_TYPE_ATTRIBUTE.to_string(),
            serde_json::Value::String(actor_type.as_str().to_string()),
        );
        self
    }

    /// The delegated user (the human a delegated agent acts for), when the request
    /// carried an RFC 8693 `act` claim (#390). `None` for a non-delegated request,
    /// or when the underlying subject was not UUID-shaped.
    #[must_use]
    pub fn acting_for(&self) -> Option<Uuid> {
        self.attributes
            .get(Self::ACTING_FOR_ATTRIBUTE)
            .and_then(serde_json::Value::as_str)
            .and_then(|s| Uuid::parse_str(s).ok())
    }

    /// Stamp the delegated user's UUID onto the context (carried in `attributes`).
    /// `None` removes any prior stamp. Read back via [`acting_for`](Self::acting_for).
    #[must_use]
    pub fn with_acting_for(mut self, acting_for: Option<Uuid>) -> Self {
        match acting_for {
            Some(uuid) => {
                self.attributes.insert(
                    Self::ACTING_FOR_ATTRIBUTE.to_string(),
                    serde_json::Value::String(uuid.to_string()),
                );
            },
            None => {
                self.attributes.remove(Self::ACTING_FOR_ATTRIBUTE);
            },
        }
        self
    }

    /// The ingress transport this request declared (#376), e.g. `"mcp"`.
    /// `None` for transports that do not stamp one (today: everything except
    /// MCP), and for contexts built without a server pipeline.
    #[must_use]
    pub fn transport(&self) -> Option<&str> {
        self.attributes
            .get(Self::TRANSPORT_ATTRIBUTE)
            .and_then(serde_json::Value::as_str)
    }

    /// Stamp the ingress transport onto the context (carried in `attributes`,
    /// forge-safe: the extractor strips the `fraiseql.` namespace from token
    /// claims). Read back via [`transport`](Self::transport) and recorded into
    /// the change-log's `extra_metadata.transport` by the mutation runner.
    #[must_use]
    pub fn with_transport(mut self, transport: &str) -> Self {
        self.attributes.insert(
            Self::TRANSPORT_ATTRIBUTE.to_string(),
            serde_json::Value::String(transport.to_string()),
        );
        self
    }

    /// How this principal satisfied the enrichment requirement (#1336), or
    /// `None` when it never passed the seam.
    ///
    /// `None` is the fail-closed state, and it is the *default* precisely
    /// because the defect this guards against is a transport that builds a
    /// principal and dispatches it without resolving. A context that skipped
    /// the seam cannot claim to have passed it by saying nothing.
    #[must_use]
    pub fn enrichment_mark(&self) -> Option<EnrichmentMark> {
        match self
            .attributes
            .get(Self::ENRICHMENT_ATTRIBUTE)
            .and_then(serde_json::Value::as_str)
        {
            Some(EnrichmentMark::RESOLVED) => Some(EnrichmentMark::Resolved),
            Some(EnrichmentMark::EXEMPT) => Some(EnrichmentMark::Exempt),
            _ => None,
        }
    }

    /// The authenticator this principal came from, or `None` when none was recorded or the
    /// value is not one this build knows: a principal of unknown provenance.
    #[must_use]
    pub fn provenance(&self) -> Option<crate::security::Provenance> {
        self.attributes
            .get(Self::PROVENANCE_ATTRIBUTE)
            .and_then(serde_json::Value::as_str)
            .and_then(crate::security::Provenance::parse)
    }

    fn with_provenance(mut self, provenance: crate::security::Provenance) -> Self {
        self.attributes.insert(
            Self::PROVENANCE_ATTRIBUTE.to_string(),
            serde_json::Value::String(provenance.as_str().to_string()),
        );
        self
    }

    /// Record that this principal passed the enrichment seam.
    ///
    /// Carried in `attributes` under the reserved `fraiseql.` namespace, which
    /// the token-claim builder strips — so a caller cannot mint this mark from a
    /// JWT claim. Only server code on the request path sets it.
    pub fn mark_enrichment(&mut self, mark: EnrichmentMark) {
        self.attributes.insert(
            Self::ENRICHMENT_ATTRIBUTE.to_string(),
            serde_json::Value::String(mark.as_str().to_string()),
        );
    }

    /// Record that the enrichment seam added `added` to [`roles`](Self::roles).
    ///
    /// Kept with the ones recorded before, sorted. Carried under the reserved `fraiseql.`
    /// namespace, which the token-claim builder strips: a credential cannot name a role
    /// of its own as one the seam added.
    pub fn record_enrichment_roles(&mut self, added: &[String]) {
        if added.is_empty() {
            return;
        }
        let mut recorded = self.enrichment_roles();
        for role in added {
            if !recorded.contains(role) {
                recorded.push(role.clone());
            }
        }
        recorded.sort_unstable();
        self.attributes.insert(
            Self::ENRICHMENT_ROLES_ATTRIBUTE.to_string(),
            serde_json::Value::from(recorded),
        );
    }

    /// The roles the enrichment seam added to this principal: none when it added none.
    #[must_use]
    pub fn enrichment_roles(&self) -> Vec<String> {
        self.attributes
            .get(Self::ENRICHMENT_ROLES_ATTRIBUTE)
            .and_then(serde_json::Value::as_array)
            .map_or_else(Vec::new, |roles| {
                roles.iter().filter_map(serde_json::Value::as_str).map(str::to_owned).collect()
            })
    }

    /// Check if the token has expired.
    ///
    /// # Returns
    ///
    /// `true` if the JWT has expired, `false` otherwise.
    #[must_use]
    pub fn is_expired(&self) -> bool {
        self.expires_at <= Timestamp::now()
    }

    /// Get time until expiry in seconds.
    ///
    /// # Returns
    ///
    /// Seconds until JWT expiry, negative if already expired.
    #[must_use]
    pub fn ttl_secs(&self) -> i64 {
        (self.expires_at - Timestamp::now()).as_secs()
    }

    /// Check if the user is an admin.
    ///
    /// # Returns
    ///
    /// `true` if the user has the "admin" role, `false` otherwise.
    #[must_use]
    pub fn is_admin(&self) -> bool {
        self.has_role("admin")
    }

    /// Check if the context has a tenant ID (multi-tenancy enabled).
    ///
    /// # Returns
    ///
    /// `true` if `tenant_id` is present, `false` otherwise.
    #[must_use]
    pub const fn is_multi_tenant(&self) -> bool {
        self.tenant_id.is_some()
    }

    /// Set or override a role (for testing or runtime role modification).
    #[must_use]
    pub fn with_role(mut self, role: String) -> Self {
        self.roles.push(role);
        self
    }

    /// Set or override scopes (for testing or runtime permission modification).
    #[must_use]
    pub fn with_scopes(mut self, scopes: Vec<String>) -> Self {
        self.scopes = scopes;
        self
    }

    /// Set tenant ID (for multi-tenancy).
    pub fn with_tenant(mut self, tenant_id: impl Into<TenantId>) -> Self {
        self.tenant_id = Some(tenant_id.into());
        self
    }

    /// Present `subject` as this principal's `sub` and `user_id` claims (#1700).
    ///
    /// A machine principal's [`user_id`](Self::user_id) is its provenance
    /// (`system_job:<name>`), recorded in the change log and the audit envelope, and
    /// no SQL parameter typed as a user id can receive it. This sets what the
    /// principal *answers* when a mutation injects `jwt:sub` or `jwt:user_id`, or a
    /// session variable is mapped from either: [`jwt_claim`](Self::jwt_claim) reads
    /// `attributes` first. The provenance and the [`ActorType`] are unchanged.
    #[must_use]
    pub fn with_subject(mut self, subject: impl Into<String>) -> Self {
        let subject = serde_json::Value::String(subject.into());
        self.attributes.insert("user_id".to_string(), subject.clone());
        self.attributes.insert("sub".to_string(), subject);
        self
    }

    /// Set a custom attribute (for testing or runtime attribute addition).
    #[must_use]
    pub fn with_attribute(mut self, key: String, value: serde_json::Value) -> Self {
        self.attributes.insert(key, value);
        self
    }

    /// The value of JWT claim `claim` for this request.
    ///
    /// The one answer to "what is claim X" (#1388). Inject parameters (`jwt:<claim>`),
    /// session variables (`source = "jwt"`) and identity-enrichment bindings all read
    /// claims through this, so a claim name means the same thing on every path. Three
    /// copies used to answer differently, and two of them answered both `tenant_id` and
    /// `org_id` with [`Self::tenant_id`] whatever the schema's tenant claim was, so a
    /// token carrying both scoped a query by the wrong one.
    ///
    /// A claim whose value is JSON `null` has no value, and is treated as absent: it is
    /// never a value, so every reader refuses it, or leaves it unset, as it does a claim
    /// the token omits.
    ///
    /// Resolution, first match wins:
    /// 1. the raw claim, from [`Self::attributes`] (every non-reserved claim lands there), unless
    ///    it has no value;
    /// 2. a **registered** claim the validator lifts out of the claim map into its own field, so it
    ///    never reaches `attributes`: `sub` (also spelled `user_id`) → [`Self::user_id`], `email` →
    ///    [`Self::email`], `name` (also `display_name`) → [`Self::display_name`], `iss` →
    ///    [`Self::issuer`], `scope` → [`Self::scopes`] as the space-separated string an OAuth token
    ///    carries (#1417; absent when no scope is granted);
    /// 3. `tenant_claim` — the schema's configured tenant claim, and only that name — →
    ///    [`Self::tenant_id`].
    ///
    /// Step 3 is what lets a principal the server mints itself (a service account, a
    /// system job, a source's per-message tenant, an admin preview) answer row-mode
    /// tenancy's `jwt:<tenant_claim>` with the tenant it was assigned. For a principal
    /// built from a token it changes nothing: its tenant *is* that claim's value (see
    /// the server's context builder), so step 1 already answered. No other name reads
    /// the tenant.
    #[must_use]
    pub fn jwt_claim(&self, claim: &str, tenant_claim: &str) -> Option<serde_json::Value> {
        if let Some(value) = self.attributes.get(claim).filter(|value| !value.is_null()) {
            return Some(value.clone());
        }
        let field = match claim {
            "sub" | "user_id" => Some(self.user_id.0.clone()),
            "email" => self.email.clone(),
            "name" | "display_name" => self.display_name.clone(),
            "iss" => self.issuer.clone(),
            "scope" => (!self.scopes.is_empty()).then(|| self.scopes.join(" ")),
            _ if claim == tenant_claim => self.tenant_id.as_ref().map(|t| t.0.clone()),
            _ => None,
        };
        field.map(serde_json::Value::String)
    }

    /// Check if user can access a field based on role definitions.
    ///
    /// Takes a required scope and checks if any of the user's roles grant that scope.
    ///
    /// # Arguments
    ///
    /// * `security_config` - Security config from compiled schema with role definitions
    /// * `required_scope` - Scope required to access the field (e.g., "read:User.email")
    ///
    /// # Returns
    ///
    /// `true` if the user's roles grant the required scope, `false` otherwise.
    ///
    /// # `default_role`
    ///
    /// A principal carrying **no role at all** falls back to
    /// `SecurityConfig::default_role` (#894). The condition is an *empty* role set,
    /// not a failed lookup: a principal that has been assigned roles has been given
    /// its authority, and quietly widening it when those roles fall short would make
    /// `default_role` a floor under every principal rather than a default.
    ///
    /// The fallback reaches authenticated principals only, because a
    /// `SecurityContext` exists only for one — an anonymous request has no principal
    /// and is classified by `apply_anonymous_field_rbac_filtering`, which never calls
    /// this method. That is deliberate: extending the fallback to anonymous callers
    /// would re-open #743's privilege inversion from the other side, handing every
    /// `requires_scope` field to callers who presented no credential.
    ///
    /// # Example
    ///
    /// ```no_run
    /// // Requires: a SecurityConfig from a compiled schema.
    /// // See: tests/integration/ for runnable examples.
    /// # use fraiseql_core::security::SecurityContext;
    /// # use fraiseql_core::schema::SecurityConfig;
    /// # let context: SecurityContext = panic!("example");
    /// # let config: SecurityConfig = panic!("example");
    /// let can_access = context.can_access_scope(&config, "read:User.email");
    /// ```
    #[must_use]
    pub fn can_access_scope(
        &self,
        security_config: &crate::schema::SecurityConfig,
        required_scope: &str,
    ) -> bool {
        // Check if any of user's roles grant this scope
        if self
            .roles
            .iter()
            .any(|role_name| security_config.role_has_scope(role_name, required_scope))
        {
            return true;
        }

        // #894: no role at all → the schema's declared default, if it declared one.
        if self.roles.is_empty() {
            if let Some(default_role) = security_config.default_role.as_deref() {
                return security_config.role_has_scope(default_role, required_scope);
            }
        }

        false
    }
}

impl std::fmt::Display for SecurityContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "SecurityContext(user_id={}, roles={:?}, scopes={}, tenant={:?})",
            self.user_id,
            self.roles,
            self.scopes.len(),
            self.tenant_id
        )
    }
}

#[cfg(test)]
#[path = "security_context_time_text_tests.rs"]
mod time_text_tests;
