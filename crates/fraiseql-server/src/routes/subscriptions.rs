//! `WebSocket` subscription handler with protocol negotiation.
//!
//! Supports both the modern `graphql-transport-ws` protocol and the legacy
//! `graphql-ws` (Apollo subscriptions-transport-ws) protocol. Protocol
//! selection happens during the `WebSocket` upgrade via the `Sec-WebSocket-Protocol`
//! header.
//!
//! # Lifecycle Hooks
//!
//! Configurable callbacks are invoked at key points in the subscription
//! lifecycle: `on_connect`, `on_disconnect`, `on_subscribe`, `on_unsubscribe`.
//!
//! # Example
//!
//! ```text
//! // Requires: running server with initialized subscription manager.
//! use fraiseql_server::routes::subscriptions::{subscription_handler, SubscriptionState};
//!
//! let state = SubscriptionState::new(subscription_manager);
//!
//! let app = Router::new()
//!     .route("/ws", get(subscription_handler))
//!     .with_state(state);
//! ```

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use axum::{
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::HeaderMap,
    response::IntoResponse,
};
use fraiseql_core::{
    graphql::ParsedQuery,
    runtime::{
        SubscriptionId, SubscriptionManager, SubscriptionPayload,
        protocol::{
            ClientMessage, ClientMessageType, CloseCode, GraphQLError, ServerMessage,
            SubscribePayload,
        },
    },
    schema::{CompiledSchema, OwnerCondition, SubscriptionPolicy},
    security::{
        AdmittedCaller, Authorizer, AuthzOperation, OperationKind, SecurityContext,
        authorizer::enforce_authz,
    },
};
use futures::{SinkExt, StreamExt};
use tokio::sync::broadcast;
use tracing::{debug, error, info, warn};

// A subscription's principal is validated once at the upgrade and then held for an
// unbounded duration; `StreamAuthGuard` is what keeps that trust honest. It is
// re-checked periodically (every `SubscriptionState::auth_recheck_interval`) and —
// for expiry — on every event delivery. An expired or revoked token closes the socket
// with 4401, a subject the identity resolver denies with 4403, an outage with 1011.
// The guard is shared with the `@stream` delivery loop (#958), so the two long-lived
// transports cannot answer "is this principal still allowed?" differently.
use crate::middleware::stream_auth::{StreamAuthGuard, StreamPrincipal, StreamRefusal};
use crate::{
    admission::{Refusal, Tenant},
    extractors::OptionalSecurityContext,
    routes::graphql::AppState,
    subscriptions::{
        lifecycle::SubscriptionLifecycle,
        protocol::{ProtocolCodec, WsProtocol},
    },
    tenancy::TenantStatusSource,
};

// ── Subscription metrics (module-level atomics) ──────────────────────

static WS_CONNECTIONS_ACCEPTED: AtomicU64 = AtomicU64::new(0);
static WS_CONNECTIONS_REJECTED: AtomicU64 = AtomicU64::new(0);
static WS_SUBSCRIPTIONS_ACCEPTED: AtomicU64 = AtomicU64::new(0);
static WS_SUBSCRIPTIONS_REJECTED: AtomicU64 = AtomicU64::new(0);

/// Subscription metrics for Prometheus export.
#[must_use]
pub fn subscription_metrics() -> SubscriptionMetrics {
    SubscriptionMetrics {
        connections_accepted:   WS_CONNECTIONS_ACCEPTED.load(Ordering::Relaxed),
        connections_rejected:   WS_CONNECTIONS_REJECTED.load(Ordering::Relaxed),
        subscriptions_accepted: WS_SUBSCRIPTIONS_ACCEPTED.load(Ordering::Relaxed),
        subscriptions_rejected: WS_SUBSCRIPTIONS_REJECTED.load(Ordering::Relaxed),
    }
}

/// Reset all subscription counters to zero.
///
/// Call this at the start of each test that checks counter values to avoid
/// cross-test interference from the module-level statics.
#[cfg(test)]
pub fn reset_metrics_for_test() {
    WS_CONNECTIONS_ACCEPTED.store(0, Ordering::SeqCst);
    WS_CONNECTIONS_REJECTED.store(0, Ordering::SeqCst);
    WS_SUBSCRIPTIONS_ACCEPTED.store(0, Ordering::SeqCst);
    WS_SUBSCRIPTIONS_REJECTED.store(0, Ordering::SeqCst);
}

/// Snapshot of subscription counters.
pub struct SubscriptionMetrics {
    /// Total `WebSocket` connections accepted (after `on_connect`).
    pub connections_accepted:   u64,
    /// Total `WebSocket` connections rejected by lifecycle hook.
    pub connections_rejected:   u64,
    /// Total subscriptions accepted (after `on_subscribe`).
    pub subscriptions_accepted: u64,
    /// Total subscriptions rejected (by hook or limit).
    pub subscriptions_rejected: u64,
}

/// Connection initialization timeout (5 seconds per graphql-ws spec).
const CONNECTION_INIT_TIMEOUT: Duration = Duration::from_secs(5);

/// Ping/keepalive interval.
const PING_INTERVAL: Duration = Duration::from_secs(30);

/// A live source of per-subscription row-visibility policies (#611).
///
/// Returns the CURRENT compiled schema's `subscription_policy` map. Installed at mount over
/// the reload-aware executor `ArcSwap`, so a policy added or changed by a hot-reload reaches
/// the next subscribe — not only a restart. Type-erased over the database adapter.
pub type LiveSubscriptionPolicies =
    Arc<dyn Fn() -> Arc<HashMap<String, SubscriptionPolicy>> + Send + Sync>;

/// Reads the **current** compiled schema, so the type a subscription delivers is
/// read from the schema that is serving when the authorizer is asked about it.
///
/// Installed at mount from the reload-aware executor `ArcSwap`, mirroring
/// [`LiveSubscriptionPolicies`]. § 5.8.2 reads it only where no [`LiveExecutor`] is
/// installed, and then resolves a declared type against every type it declares;
/// with one, a type resolves against the schema the subscriber may see.
pub type LiveSchema = Arc<dyn Fn() -> Arc<CompiledSchema> + Send + Sync>;

/// Reads the executor currently serving.
///
/// It plans each subscription (ruling AA 4) and resolves its variables' declared types
/// against the schema the subscriber may see (§ 5.8.2). `None` in harnesses that mount no
/// executor: § 5.8.2 then reads [`LiveSchema`], or, without one either, is skipped rather
/// than guessed, and the two schema-free variable rules still run.
pub type LiveExecutor = Arc<dyn Fn() -> Arc<fraiseql_core::runtime::Executor> + Send + Sync>;

/// State for subscription `WebSocket` handler.
#[derive(Clone)]
pub struct SubscriptionState {
    /// Subscription manager.
    pub manager: Arc<SubscriptionManager>,
    /// Lifecycle hooks.
    pub lifecycle: Arc<dyn SubscriptionLifecycle>,
    /// Maximum subscriptions per connection (`None` = unlimited).
    pub max_subscriptions_per_connection: Option<u32>,
    /// What an upgrade and each subscription are admitted through, as a `/graphql`
    /// request is: the tenant the connection runs as, its registration, suspension and
    /// quotas, and each subscription's cost. `None` in a harness that mounts no
    /// application: the connection then runs as no tenant.
    pub app: Option<AppState>,
    /// Refuse an upgrade that resolved no principal.
    pub require_auth: bool,
    /// Optional operation-level authorizer (#422). When set, each subscription is
    /// authorized at establishment with [`OperationKind::Subscription`], the
    /// subscription field name, and the connection's principal. `None` until a host
    /// binary installs one (from `Executor::config().authorizer`).
    pub authorizer: Option<Arc<dyn Authorizer>>,
    /// Optional tenant-status source (M-tenant-ws-suspended). When set, a new
    /// subscription whose resolved tenant is suspended is rejected, and event
    /// delivery to a connection whose tenant is suspended is paused. `None` until
    /// a host binary installs a multi-tenant registry.
    pub tenant_status_source: Option<Arc<dyn TenantStatusSource>>,
    /// Per-subscription-field row-visibility policies (#596), keyed by subscription
    /// field name, resolved at mount time from the target entity's compiled
    /// `subscription_policy`. A subscription named here derives a **server-owned** owner
    /// condition from the connection's enriched identity at subscribe time — fail-closed
    /// when the identity is unresolvable. A subscription with no policy keeps today's
    /// behavior (no back-compat break).
    pub subscription_policies: Arc<HashMap<String, SubscriptionPolicy>>,
    /// #611: live row-visibility policy source. When set (installed at mount from the
    /// reload-aware executor `ArcSwap`), each **new** subscription is evaluated against the
    /// **current** schema's policies, so a policy added or tightened by a hot-reload takes
    /// effect on the next subscribe rather than only on restart. `None` falls back to the
    /// mount-time `subscription_policies` snapshot — the behavior tests and hosts that do
    /// not wire a live source keep. Already-connected subscriptions are handled by
    /// [`policy_reload`](Self::policy_reload) (layer-2).
    pub live_subscription_policies: Option<LiveSubscriptionPolicies>,
    /// Reads the current compiled schema, for the type the authorizer is asked about, and
    /// for § 5.8.2 where no `live_executor` is installed.
    pub live_schema: Option<LiveSchema>,
    /// The executor serving now: it plans each local subscription from the client's
    /// selection and the connection's principal (ruling AA 4), and resolves § 5.8.2
    /// against the schema that principal may see. `None` in a harness that mounts no
    /// executor: a subscription is then refused, as one its plan refuses is, and § 5.8.2
    /// reads `live_schema`.
    pub live_executor: Option<LiveExecutor>,
    /// What the connection's `SecurityContext` resolves against at subscribe time (only
    /// for policy-declaring subscriptions): the enriched-identity resolver (#539), so the
    /// `fraiseql.enriched.*` owner field is server-resolved, never client-asserted, and
    /// the assigned roles (#1632), which a policy's bypass roles are matched against.
    /// Without a resolver a policy-declaring subscription fails closed.
    #[cfg(feature = "auth")]
    pub identity: crate::identity::RequestIdentity,
    /// Service-account authenticator (ADR-0018). The auth layer in front of `/ws` admits
    /// a service account as itself (#1650); this lets the handler refuse an upgrade
    /// that carries a secret no account matched rather than serve it anonymously.
    pub service_account_authenticator:
        Option<Arc<crate::service_account::ServiceAccountAuthenticator>>,
    /// #611 (layer 2): hot-reload signal for row-visibility policies. Each bump of
    /// the watched generation makes every live connection re-derive the RLS
    /// conditions of its active subscriptions against the **current** policies
    /// (via [`live_subscription_policies`](Self::live_subscription_policies)):
    /// a subscription whose re-derivation refuses (fail-closed) is terminated
    /// with an error frame; one that re-derives is re-scoped in place. `None`
    /// leaves already-connected subscriptions on their subscribe-time boundary
    /// until they reconnect.
    pub policy_reload: Option<tokio::sync::watch::Receiver<u64>>,
    /// #571: server drain signal. When the watched value flips to `true`, every
    /// connection sends a graphql-transport-ws `Complete` frame per active
    /// operation and closes the socket with 1001 (Going Away), so clients see a
    /// clean end-of-stream during a rolling deploy instead of a transport-level
    /// abort. `None` keeps the abrupt-close behaviour (test harnesses).
    pub drain: Option<tokio::sync::watch::Receiver<bool>>,
    /// Token revocation manager (#771). When set, the periodic mid-stream
    /// authorization re-check also consults the revocation store, so revoking a
    /// token (or `revoke-all` for a user) terminates that user's live
    /// subscriptions within one [`auth_recheck_interval`](Self::auth_recheck_interval)
    /// instead of streaming until the client disconnects. `None` limits the
    /// re-check to token expiry.
    pub revocation_manager: Option<Arc<crate::token_revocation::TokenRevocationManager>>,
    /// How often the mid-stream authorization re-check runs (#771). Token expiry
    /// is additionally enforced on every event delivery, so this interval only
    /// bounds how long an idle expired stream, or a revoked-but-unexpired one,
    /// can stay open. `Duration::ZERO` disables the periodic check.
    pub auth_recheck_interval: Duration,
    /// The connections open now, against the bounds a further upgrade is admitted by: per
    /// principal, per tenant, and for connections with no principal, across the server
    /// and per client address. A connection holds its slot from the upgrade to its close.
    pub open_connections: Arc<crate::subscriptions::OpenConnections>,
    /// How an upgrade with no principal reads its client's address, for
    /// `max_anonymous_connections_per_ip`.
    pub client_address: crate::middleware::ClientAddress,
    /// How many periodic re-checks this state's connections have finished, re-derivation
    /// included: what a test waits on instead of the clock.
    #[cfg(test)]
    pub(crate) rechecks_done: Arc<tokio::sync::watch::Sender<u64>>,
}

impl SubscriptionState {
    /// Create new subscription state.
    pub fn new(manager: Arc<SubscriptionManager>) -> Self {
        Self {
            manager,
            lifecycle: Arc::new(crate::subscriptions::lifecycle::NoopLifecycle),
            max_subscriptions_per_connection: None,
            app: None,
            require_auth: false,
            authorizer: None,
            tenant_status_source: None,
            subscription_policies: Arc::new(HashMap::new()),
            live_subscription_policies: None,
            live_schema: None,
            live_executor: None,
            #[cfg(feature = "auth")]
            identity: crate::identity::RequestIdentity::default(),
            service_account_authenticator: None,
            policy_reload: None,
            drain: None,
            revocation_manager: None,
            auth_recheck_interval: Duration::from_secs(
                crate::server_config::defaults::default_subscription_auth_recheck_secs(),
            ),
            open_connections: crate::subscriptions::OpenConnections::new(
                crate::subscriptions::ConnectionCaps::DEFAULT,
            ),
            client_address: crate::middleware::ClientAddress::default(),
            #[cfg(test)]
            rechecks_done: Arc::new(tokio::sync::watch::channel(0).0),
        }
    }

    /// Count open connections in `open`, against its bounds. Every state sharing one
    /// count enforces them together.
    #[must_use]
    pub fn with_open_connections(
        mut self,
        open: Arc<crate::subscriptions::OpenConnections>,
    ) -> Self {
        self.open_connections = open;
        self
    }

    /// Read an unauthenticated client's address by `client_address`.
    #[must_use]
    pub fn with_client_address(mut self, client_address: crate::middleware::ClientAddress) -> Self {
        self.client_address = client_address;
        self
    }

    /// Install the hot-reload policy signal (#611 layer 2). Each bump of the
    /// watched generation makes live connections re-derive (or terminate) their
    /// active subscriptions against the current row-visibility policies.
    #[must_use]
    pub fn with_policy_reload(
        mut self,
        policy_reload: Option<tokio::sync::watch::Receiver<u64>>,
    ) -> Self {
        self.policy_reload = policy_reload;
        self
    }

    /// Install the server drain signal (#571). When it flips to `true`, live
    /// connections complete their operations and close gracefully (1001).
    #[must_use]
    pub fn with_drain_signal(mut self, drain: Option<tokio::sync::watch::Receiver<bool>>) -> Self {
        self.drain = drain;
        self
    }

    /// Install the token revocation manager (#771) consulted by the periodic
    /// mid-stream authorization re-check. `None` limits the re-check to expiry.
    #[must_use]
    pub fn with_revocation_manager(
        mut self,
        manager: Option<Arc<crate::token_revocation::TokenRevocationManager>>,
    ) -> Self {
        self.revocation_manager = manager;
        self
    }

    /// Set how often the mid-stream authorization re-check runs (#771).
    /// `Duration::ZERO` disables the periodic check (per-delivery expiry
    /// enforcement remains).
    #[must_use]
    pub const fn with_auth_recheck_interval(mut self, interval: Duration) -> Self {
        self.auth_recheck_interval = interval;
        self
    }

    /// Install the per-subscription row-visibility policies (#596). Typically built by
    /// [`build_subscription_policies`] from the compiled schema at mount time. Used as the
    /// fallback when no live source (`with_live_subscription_policies`) is installed.
    #[must_use]
    pub fn with_subscription_policies(
        mut self,
        policies: Arc<HashMap<String, SubscriptionPolicy>>,
    ) -> Self {
        self.subscription_policies = policies;
        self
    }

    /// Install the live row-visibility policy source (#611). When set, each new subscription
    /// is evaluated against the current schema's policies, so a hot-reloaded policy applies
    /// on the next subscribe rather than only on restart. `None` keeps the mount-time
    /// snapshot behavior.
    #[must_use]
    pub fn with_live_subscription_policies(
        mut self,
        live: Option<LiveSubscriptionPolicies>,
    ) -> Self {
        self.live_subscription_policies = live;
        self
    }

    /// Install the live compiled-schema source, so the authorizer is asked about the
    /// type the schema actually serving delivers, and § 5.8.2 resolves against it where
    /// no executor is installed.
    #[must_use]
    pub fn with_live_schema(mut self, live: Option<LiveSchema>) -> Self {
        self.live_schema = live;
        self
    }

    /// Install the executor that plans each subscription (ruling AA 4): its selection is
    /// classified and projected as a read of its type, per subscriber.
    #[must_use]
    pub fn with_live_executor(mut self, live: Option<LiveExecutor>) -> Self {
        self.live_executor = live;
        self
    }

    /// Install the service-account authenticator (ADR-0018), so an upgrade carrying a
    /// secret that the auth layer matched to no account is refused.
    #[must_use]
    pub fn with_service_account_authenticator(
        mut self,
        authenticator: Option<Arc<crate::service_account::ServiceAccountAuthenticator>>,
    ) -> Self {
        self.service_account_authenticator = authenticator;
        self
    }

    /// Install what a principal resolves against (#539, #1632) when it derives
    /// row-visibility owner boundaries at subscribe time. Without a resolver,
    /// policy-declaring subscriptions stay fail-closed (refused).
    #[cfg(feature = "auth")]
    #[must_use]
    pub fn with_identity(mut self, identity: crate::identity::RequestIdentity) -> Self {
        self.identity = identity;
        self
    }

    /// Install the tenant-status source (M-tenant-ws-suspended). When set, new
    /// subscriptions for a suspended tenant are rejected and event delivery to a
    /// suspended tenant is paused. Typically the `TenantExecutorRegistry`.
    #[must_use]
    pub fn with_tenant_status_source(
        mut self,
        source: Option<Arc<dyn TenantStatusSource>>,
    ) -> Self {
        self.tenant_status_source = source;
        self
    }

    /// Install the operation-level authorizer (#422). When set, every subscription is
    /// authorized at establishment; a `Deny` (or any policy error) rejects the
    /// subscription with a `FORBIDDEN` GraphQL-WS error. Typically populated from
    /// `Executor::config().authorizer`.
    #[must_use]
    pub fn with_authorizer(mut self, authorizer: Option<Arc<dyn Authorizer>>) -> Self {
        self.authorizer = authorizer;
        self
    }

    /// Install the application the upgrade and each subscription are admitted through.
    #[must_use]
    pub fn with_app(mut self, app: AppState) -> Self {
        self.app = Some(app);
        self
    }

    /// Refuse an upgrade that resolved no principal.
    #[must_use]
    pub const fn with_require_auth(mut self, require_auth: bool) -> Self {
        self.require_auth = require_auth;
        self
    }

    /// Set lifecycle hooks.
    #[must_use]
    pub fn with_lifecycle(mut self, lifecycle: Arc<dyn SubscriptionLifecycle>) -> Self {
        self.lifecycle = lifecycle;
        self
    }

    /// Set maximum subscriptions per connection.
    #[must_use]
    pub const fn with_max_subscriptions(mut self, max: Option<u32>) -> Self {
        self.max_subscriptions_per_connection = max;
        self
    }
}

/// Build the per-subscription row-visibility policy map (#596) from the compiled schema.
///
/// For each subscription field, resolve its target entity's `subscription_policy` (if
/// any) and key it by the subscription field name. The `/ws` handler consults this map
/// at subscribe time; an entry means "derive a server-owned owner condition and refuse
/// if the identity is unresolvable", absence means "unchanged behavior".
#[must_use]
pub fn build_subscription_policies(schema: &CompiledSchema) -> HashMap<String, SubscriptionPolicy> {
    let mut policies = HashMap::new();
    for sub in &schema.subscriptions {
        if let Some(type_def) = schema.types.iter().find(|t| t.name.as_str() == sub.return_type) {
            if let Some(policy) = &type_def.subscription_policy {
                policies.insert(sub.name.clone(), policy.clone());
            }
        }
    }
    policies
}

/// Resolve the server-owned RLS conditions to enforce for a subscribe request (#596).
///
/// - `Ok(vec![])` — the subscription declares no policy (back-compat) **or** the principal holds a
///   bypass role (full visibility);
/// - `Ok(vec![(owner_field, identity_value)])` — a scoped subscriber sees only its rows;
/// - `Err(error)` — the policy applies but the identity is unresolvable, or (on a `/ws` mounted
///   without the application) the identity resolver refuses the subject; the caller **refuses** the
///   subscription (fail-closed, never deliver-all).
async fn resolve_subscription_rls(
    state: &SubscriptionState,
    tenant_executor: Option<&fraiseql_core::runtime::Executor>,
    subscription_name: &str,
    principal: Option<&SecurityContext>,
) -> Result<Vec<(String, serde_json::Value)>, GraphQLError> {
    // #611: when a live source is installed, evaluate against the CURRENT schema's policies
    // so a hot-reloaded policy applies to this new subscription; otherwise the mount-time
    // snapshot. Fail-closed is preserved downstream: a policy that applies but whose owner
    // identity is unresolvable refuses the subscription (never deliver-all).
    // A tenant's subscriber is scoped by the tenant's own policies.
    let policies = match tenant_executor {
        Some(executor) => Arc::new(build_subscription_policies(executor.public_schema())),
        None => state
            .live_subscription_policies
            .as_ref()
            .map_or_else(|| Arc::clone(&state.subscription_policies), |live| live()),
    };
    let Some(policy) = policies.get(subscription_name) else {
        return Ok(Vec::new());
    };

    // The owner boundary derives from the server-resolved `fraiseql.enriched.*` namespace,
    // never a client claim. With the application mounted, `principal` is the subject as
    // admission identified it for this subscription. Without it, the principal is identified
    // here, for policy-declaring subscriptions only, so unscoped streams pay nothing. A
    // subject the resolver denies, or cannot answer for, is refused either way, before any
    // role is read; an identity with no owner field refuses at derivation (fail-closed).
    #[cfg(feature = "auth")]
    let identified = match state.app {
        Some(_) => None,
        None => crate::admission::enrich_for_policy(&state.identity, principal)
            .await
            .map_err(|refusal| refusal_error(&refusal))?,
    };
    #[cfg(feature = "auth")]
    let effective = identified.as_ref().or(principal);
    #[cfg(not(feature = "auth"))]
    let effective = principal;

    derive_policy_conditions(policy, effective)
        .map_err(|reason| GraphQLError::with_code(reason, "SUBSCRIPTION_REFUSED"))
}

/// Adapt a policy's seam-neutral [`OwnerCondition`] to the `/ws` seam's `(field, value)`
/// condition channel (#596). Fail-closed: `Refuse` → `Err`. A `None` principal (or one
/// lacking the enriched field) derives to `Refuse`, so anonymous subscribers cannot see
/// a policy-scoped entity's rows.
fn derive_policy_conditions(
    policy: &SubscriptionPolicy,
    principal: Option<&SecurityContext>,
) -> Result<Vec<(String, serde_json::Value)>, String> {
    let empty = HashMap::new();
    let attributes = principal.map_or(&empty, |ctx| &ctx.attributes);
    let roles: &[String] = principal.map_or(&[], |ctx| ctx.roles.as_slice());
    match policy.derive(attributes, roles) {
        OwnerCondition::Bypass => Ok(Vec::new()),
        OwnerCondition::Eq { field, value } => Ok(vec![(field, value)]),
        OwnerCondition::Refuse(reason) => Err(reason),
    }
}

/// Refuse an upgrade no principal authenticated, recorded by the auth layer's record of a
/// request with no credential where one is required.
fn refuse_unauthenticated(
    state: &SubscriptionState,
    headers: &HeaderMap,
    peer: Option<std::net::IpAddr>,
) -> axum::response::Response {
    use crate::middleware::oidc_auth::{ABSENT, record_unauthenticated, unauthenticated_origin};
    record_unauthenticated(&unauthenticated_origin(&state.client_address, headers, peer), ABSENT);
    axum::http::StatusCode::UNAUTHORIZED.into_response()
}

/// `WebSocket` upgrade handler for subscriptions.
///
/// Negotiates the `WebSocket` sub-protocol from the `Sec-WebSocket-Protocol`
/// header. Supports `graphql-transport-ws` (modern) and `graphql-ws` (legacy).
/// Defaults to `graphql-transport-ws` when no header is present.
/// Returns `400 Bad Request` for unrecognised protocols.
pub async fn subscription_handler(
    headers: HeaderMap,
    OptionalSecurityContext(security_context): OptionalSecurityContext,
    token_claims: Option<axum::Extension<crate::middleware::oidc_auth::SessionTokenClaims>>,
    peer: Option<axum::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    ws: WebSocketUpgrade,
    State(state): State<SubscriptionState>,
) -> impl IntoResponse {
    let protocol_header = headers.get("sec-websocket-protocol").and_then(|v| v.to_str().ok());

    let protocol = match protocol_header {
        None => WsProtocol::GraphqlTransportWs,
        Some(header) => {
            if let Some(p) = WsProtocol::from_header(Some(header)) {
                p
            } else {
                warn!(header = %header, "Unknown WebSocket sub-protocol requested");
                return axum::http::StatusCode::BAD_REQUEST.into_response();
            }
        },
    };

    let peer = peer.map(|axum::Extension(axum::extract::ConnectInfo(addr))| addr.ip());

    // ADR-0018: a service account holds a policy-scoped subscription as itself. The
    // auth layer admitted it (#1650) and refused a secret beside a bearer as ambiguous
    // (#602); an upgrade that still carries a secret but no principal presented one no
    // account matched → 401 (indistinguishable from an unknown account, no oracle).
    if security_context.is_none()
        && state
            .service_account_authenticator
            .as_ref()
            .is_some_and(|sa| sa.header_present(&headers))
    {
        warn!("Subscription upgrade rejected: unmatched service-account secret");
        return refuse_unauthenticated(&state, &headers, peer);
    }

    if state.require_auth && security_context.is_none() {
        warn!("Subscription upgrade rejected: no principal");
        return refuse_unauthenticated(&state, &headers, peer);
    }

    // The connection's principal is identified as a `/graphql` request's is: resolved
    // through `[identity.enrichment]` and refused when the resolver denies it. Everything
    // the connection does after this (planning, authorization, row policies) runs as it.
    // The principal as authenticated is kept too: the periodic re-check identifies it
    // again, so a subject the resolver no longer admits stops being served.
    let authenticated = security_context.clone();
    let mut origin = crate::admission::Origin::new(String::new(), security_context.as_ref());
    let security_context = match state.app.as_ref() {
        Some(app) => match crate::admission::identify(
            app,
            &headers,
            peer,
            security_context,
            &crate::admission::AdmissionPolicy::SUBSCRIPTION,
        )
        .await
        {
            Ok(identified) => {
                origin = identified.origin().clone();
                identified.into_caller()
            },
            Err(refusal) => {
                warn!(?refusal, "Subscription upgrade refused by admission");
                return crate::error::ErrorResponse::from_error(
                    crate::routes::graphql::admission_error(&refusal),
                )
                .into_response();
            },
        },
        None => security_context.map(crate::admission::not_identified),
    };

    let tenant = match admit_upgrade(&state, security_context.as_deref(), &headers, origin) {
        Ok(tenant) => tenant,
        Err(refusal) => {
            warn!(?refusal, "Subscription upgrade refused by admission");
            return crate::error::ErrorResponse::from_error(
                crate::routes::graphql::admission_error(&refusal),
            )
            .into_response();
        },
    };

    // Held by the closure below, so it is given back when the connection closes, or when
    // the upgrade never completes and the closure is dropped unrun.
    let slot = match take_connection_slot(
        &state,
        security_context.as_deref(),
        tenant.as_ref(),
        &headers,
        peer,
    ) {
        Ok(slot) => slot,
        Err(exhausted) => {
            warn!(%exhausted, "Subscription upgrade refused: open connections at their bound");
            return crate::error::ErrorResponse::from_error(
                crate::error::GraphQLError::subscription_connections_exhausted(
                    exhausted.to_string(),
                ),
            )
            .into_response();
        },
    };

    // #771 (was A44): authorization for the life of the stream. The principal was
    // validated once at the upgrade; this guard re-checks token expiry, revocation when a
    // store is configured, and the subject's identity periodically, and expiry again on
    // every event delivery. The identity re-check starts from the principal as
    // authenticated, before enrichment.
    let auth_guard = StreamAuthGuard::new(
        security_context.as_deref(),
        token_claims.map(|axum::Extension(claims)| claims),
        state.revocation_manager.clone(),
    )
    .with_identity(
        state.app.as_ref(),
        &headers,
        peer,
        authenticated,
        crate::admission::AdmissionPolicy::SUBSCRIPTION,
    );

    ws.protocols([protocol.as_str()])
        .on_upgrade(move |socket| async move {
            let _slot = slot;
            handle_subscription_connection(
                socket,
                state,
                protocol,
                tenant,
                StreamPrincipal::new(auth_guard, security_context),
                headers,
            )
            .await;
        })
        .into_response()
}

/// A slot among the open connections for an upgrade the admission above let through.
///
/// A principal's connection counts against the principal, within its tenant, and against
/// that tenant: the one its token binds, since a request may name no other. A connection
/// with no principal counts against the anonymous connections and its client address,
/// never against the tenant a hint names: anyone can write a hint.
///
/// # Errors
///
/// The bound the connection would go over.
fn take_connection_slot(
    state: &SubscriptionState,
    security_context: Option<&SecurityContext>,
    tenant: Option<&Tenant>,
    headers: &HeaderMap,
    peer: Option<std::net::IpAddr>,
) -> Result<crate::subscriptions::ConnectionSlot, crate::subscriptions::Exhausted> {
    use crate::subscriptions::Holder;
    let address;
    let holder = if let Some(ctx) = security_context {
        let key = tenant.and_then(Tenant::key);
        let tenant_cap = key.and_then(|key| {
            let registry = state.app.as_ref()?.tenant_registry()?;
            registry.tenant_quota(key).ok()?.max_subscription_connections
        });
        Holder::Principal {
            tenant: key,
            user: ctx.user_id.as_str(),
            tenant_cap,
        }
    } else {
        address = state.client_address.of(headers, peer);
        Holder::Anonymous { address: &address }
    };
    state.open_connections.admit(holder)
}

/// Admit an upgrade as `/graphql` admits a request: resolve the tenant the connection
/// runs as, then pass it through the tenant registry, which refuses an unregistered key,
/// a suspended tenant or an exhausted quota. The concurrency permit is released when
/// this returns: a connection holds no permit for as long as it stays open.
///
/// # Errors
///
/// [`Refusal::Tenant`] or [`Refusal::Dispatch`], recorded as from `origin`.
fn admit_upgrade(
    state: &SubscriptionState,
    security_context: Option<&SecurityContext>,
    headers: &HeaderMap,
    origin: crate::admission::Origin,
) -> Result<Option<Tenant>, Refusal> {
    let Some(app) = state.app.as_ref() else {
        return Ok(None);
    };
    let tenant = Tenant::of(app, security_context, headers, origin)?;
    drop(tenant.dispatch(app)?);
    Ok(Some(tenant))
}

/// The executor of the tenant a connection runs as, when it runs as one: its subscriptions
/// are validated, planned and scoped against the tenant's own compiled schema, as the
/// tenant's `/graphql` requests are. `None` for a connection on the default executor,
/// which keeps reading the live default (`live_executor`, `live_schema`, the live
/// policies).
///
/// # Errors
///
/// [`Refusal::Dispatch`] for a tenant unregistered or suspended since the upgrade.
fn tenant_executor(
    state: &SubscriptionState,
    tenant: Option<&Tenant>,
) -> Result<Option<Arc<fraiseql_core::runtime::Executor>>, Refusal> {
    match (state.app.as_ref(), tenant) {
        (Some(app), Some(tenant)) if tenant.key().is_some() => {
            tenant.executor(app).map(|executor| Some(Arc::clone(&executor)))
        },
        _ => Ok(None),
    }
}

/// Charge a subscription to its tenant, as `/graphql` charges an operation: the tenant
/// must still be registered and active, and the document's estimated cost must fit the
/// tenant's budget.
///
/// # Errors
///
/// [`Refusal::Dispatch`] or [`Refusal::Cost`].
fn admit_subscription(
    app: &AppState,
    tenant: &Tenant,
    document: &crate::trusted_documents::AdmittedDocument,
    variables: &serde_json::Value,
    principal: Option<&SecurityContext>,
) -> Result<(), Refusal> {
    let executor = tenant.executor(app)?;
    let cost = crate::tenancy::dispatch::estimate_request_cost(
        document.text(),
        Some(variables),
        &executor,
    );
    tenant.charge(app, principal, cost)
}

/// The `/ws` error frame for an admission refusal: `/graphql`'s words and code.
fn refusal_error(refusal: &Refusal) -> GraphQLError {
    let error = crate::routes::graphql::admission_error(refusal);
    let code = serde_json::to_value(error.code)
        .ok()
        .and_then(|code| code.as_str().map(str::to_owned))
        .unwrap_or_default();
    GraphQLError::with_code(error.message, code)
}

/// What the pre-ack wait produced (#786): the init message, a client close,
/// or a spec violation that must close with the named code — 4400 for an
/// undecodable message, 4401 for anything valid that is not `connection_init`.
/// The old loop silently discarded both violation shapes and kept waiting, so
/// a misbehaving client saw only the generic init timeout.
/// What a `/ws` connection keeps to resolve each subscriber's locale (#1512): the upgrade
/// request's headers and the `connection_init` payload, whose keys are the explicit
/// argument channel (a browser cannot set a `WebSocket` header).
struct ConnectionLocale<'a> {
    headers:      &'a HeaderMap,
    init_payload: Option<&'a serde_json::Value>,
}

enum InitWait {
    Init(Box<ClientMessage>),
    ClientClosed,
    Violation(CloseCode),
}

/// Handle a `WebSocket` subscription connection.
#[allow(clippy::cognitive_complexity)] // Reason: WebSocket protocol state machine with message routing and lifecycle management
async fn handle_subscription_connection(
    socket: WebSocket,
    state: SubscriptionState,
    protocol: WsProtocol,
    tenant: Option<Tenant>,
    mut principal: StreamPrincipal,
    // The upgrade request's headers, for the request locale (#1512): a subscription is
    // planned, and its events served, long after the upgrade returned.
    headers: HeaderMap,
) {
    let connection_id = uuid::Uuid::new_v4().to_string();
    let codec = ProtocolCodec::new(protocol);
    let tenant_id = tenant.as_ref().and_then(Tenant::key).map(str::to_owned);
    info!(
        connection_id = %connection_id,
        protocol = %protocol.as_str(),
        "WebSocket connection established"
    );

    let (mut sender, mut receiver) = socket.split();

    // Wait for connection_init with timeout
    let init_result = tokio::time::timeout(CONNECTION_INIT_TIMEOUT, async {
        while let Some(msg) = receiver.next().await {
            match msg {
                Ok(Message::Text(text)) => match codec.decode(&text) {
                    Ok(client_msg) => {
                        if client_msg.parsed_type() == Some(ClientMessageType::ConnectionInit) {
                            return InitWait::Init(Box::new(client_msg));
                        }
                        warn!(
                            message_type = %client_msg.message_type,
                            "Message before connection_init; closing 4401"
                        );
                        return InitWait::Violation(CloseCode::Unauthorized);
                    },
                    Err(e) => {
                        warn!(error = %e, "Undecodable message before connection_init; closing 4400");
                        return InitWait::Violation(CloseCode::BadRequest);
                    },
                },
                Ok(Message::Close(_)) => return InitWait::ClientClosed,
                Err(e) => {
                    error!(error = %e, "WebSocket error during init");
                    return InitWait::ClientClosed;
                },
                _ => {},
            }
        }
        InitWait::ClientClosed
    })
    .await;

    // Handle init timeout or failure
    let init_payload = match init_result {
        Ok(InitWait::Init(msg)) => {
            // Call lifecycle on_connect hook
            let params = msg.payload.clone().unwrap_or(serde_json::json!({}));
            if let Err(reason) = state.lifecycle.on_connect(&params, &connection_id).await {
                warn!(
                    connection_id = %connection_id,
                    reason = %reason,
                    "Lifecycle on_connect rejected connection"
                );
                WS_CONNECTIONS_REJECTED.fetch_add(1, Ordering::Relaxed);
                // Best-effort: connection is already being terminated.
                let _ = sender
                    .send(Message::Close(Some(axum::extract::ws::CloseFrame {
                        code:   4400,
                        reason: reason.into(),
                    })))
                    .await;
                return;
            }

            // Send connection_ack
            let ack = ServerMessage::connection_ack(None);
            if let Err(send_err) = send_server_message(&codec, &mut sender, ack).await {
                error!(connection_id = %connection_id, error = %send_err, "Failed to send connection_ack");
                return;
            }
            WS_CONNECTIONS_ACCEPTED.fetch_add(1, Ordering::Relaxed);
            info!(connection_id = %connection_id, "Connection initialized");
            msg.payload
        },
        Ok(InitWait::ClientClosed) => {
            warn!(connection_id = %connection_id, "Connection closed during init");
            return;
        },
        Ok(InitWait::Violation(code)) => {
            WS_CONNECTIONS_REJECTED.fetch_add(1, Ordering::Relaxed);
            // Best-effort: connection is already being terminated.
            let _ = sender
                .send(Message::Close(Some(axum::extract::ws::CloseFrame {
                    code:   code.code(),
                    reason: code.reason().into(),
                })))
                .await;
            return;
        },
        Err(_) => {
            warn!(connection_id = %connection_id, "Connection init timeout");
            // Best-effort: connection is already being terminated.
            let _ = sender
                .send(Message::Close(Some(axum::extract::ws::CloseFrame {
                    code:   CloseCode::ConnectionInitTimeout.code(),
                    reason: CloseCode::ConnectionInitTimeout.reason().into(),
                })))
                .await;
            return;
        },
    };

    // Track active operations (operation_id -> subscription id + name)
    let mut active_operations: HashMap<String, ActiveOperation> = HashMap::new();
    // One event's reads, shared by this connection's subscriptions that read it alike.
    let mut subscriber_reads = fraiseql_core::runtime::SubscriberReads::default();

    // #611 (layer 2): watch for hot-reloaded row-visibility policies. On each bump,
    // every active operation re-derives its conditions against the current policies —
    // re-scoped in place, or terminated when the new policy refuses (fail-closed).
    let mut policy_reload = state.policy_reload.clone();

    // #571: watch for server drain. On the signal, complete every active operation
    // and close gracefully instead of letting the shutdown abort the socket.
    let mut drain = state.drain.clone();

    // Subscribe to event broadcast
    let mut event_receiver = state.manager.receiver();

    // Ping/keepalive timer
    let mut ping_interval = tokio::time::interval(PING_INTERVAL);
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let auth_recheck_enabled = principal.applies() && !state.auth_recheck_interval.is_zero();
    let mut auth_recheck =
        tokio::time::interval(state.auth_recheck_interval.max(Duration::from_millis(1)));
    auth_recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // The first `interval` tick fires immediately; consume it so the branch below
    // only fires after a full interval has elapsed (the token was just validated).
    auth_recheck.tick().await;

    // Main message loop
    loop {
        tokio::select! {
            msg = receiver.next() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        // A client acts as its principal only while the principal's token
                        // is valid: nothing it sends is served once it has expired.
                        if let Err(refusal) = principal.unexpired() {
                            warn!(
                                connection_id = %connection_id,
                                "Token expired before a client message; closing WebSocket"
                            );
                            // Best-effort: the connection is being terminated either way.
                            let _ = sender.send(Message::Close(Some(axum::extract::ws::CloseFrame {
                                code: CloseCode::Unauthorized.code(),
                                reason: refusal.reason().into(),
                            }))).await;
                            break;
                        }
                        if let Err(close_code) = handle_client_message(
                            &text,
                            &connection_id,
                            &state,
                            &codec,
                            &mut active_operations,
                            &mut sender,
                            tenant.as_ref(),
                            &mut principal,
                            &ConnectionLocale { headers: &headers, init_payload: init_payload.as_ref() },
                        ).await {
                            // Best-effort: connection is already being closed.
                            let _ = sender.send(Message::Close(Some(axum::extract::ws::CloseFrame {
                                code: close_code.code(),
                                reason: close_code.reason().into(),
                            }))).await;
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(data))) => {
                        // Best-effort: if the connection is already dead the pong will fail.
                        let _ = sender.send(Message::Pong(data)).await;
                    }
                    Some(Ok(Message::Close(_))) => {
                        info!(connection_id = %connection_id, "Client closed connection");
                        break;
                    }
                    Some(Err(e)) => {
                        error!(connection_id = %connection_id, error = %e, "WebSocket error");
                        break;
                    }
                    None => {
                        info!(connection_id = %connection_id, "WebSocket stream ended");
                        break;
                    }
                    _ => {}
                }
            }

            draining = drain_signalled(&mut drain), if drain.is_some() => {
                if draining {
                    // #571: graceful drain — complete every active operation, then
                    // close with 1001 (Going Away) so clients see a clean
                    // end-of-stream rather than a transport abort.
                    info!(
                        connection_id = %connection_id,
                        active_operations = active_operations.len(),
                        "Server draining; completing active subscriptions"
                    );
                    for (op_id, op) in active_operations.drain() {
                        let complete = ServerMessage::complete(&op_id);
                        if let Err(e) = send_server_message(&codec, &mut sender, complete).await {
                            debug!(connection_id = %connection_id, error = %e, "Could not send Complete during drain");
                        }
                        if let Err(e) = state.manager.unsubscribe(op.subscription_id) {
                            debug!(connection_id = %connection_id, operation_id = %op_id, error = %e, "Failed to unsubscribe during drain");
                        }
                        state.lifecycle.on_unsubscribe(&op_id, &connection_id).await;
                    }
                    // Best-effort: the connection is being terminated either way.
                    let _ = sender.send(Message::Close(Some(axum::extract::ws::CloseFrame {
                        code: CloseCode::GoingAway.code(),
                        reason: CloseCode::GoingAway.reason().into(),
                    }))).await;
                    break;
                }
                // Sender gone without signalling: stop watching, keep serving.
                drain = None;
            }

            changed = policy_watch_changed(&mut policy_reload), if policy_reload.is_some() => {
                if changed {
                    // Each operation is derived again as its subject is identified now, which
                    // the connection serves as from then on; a refused subject ends every
                    // operation.
                    let identified =
                        principal.identified_now().await.map_err(|refusal| refusal_error(&refusal));
                    rederive_operations_after_policy_reload(
                        &state,
                        &codec,
                        &mut sender,
                        &mut active_operations,
                        &connection_id,
                        tenant.as_ref(),
                        identified,
                    ).await;
                } else {
                    // Sender gone (state torn down): stop watching, keep serving.
                    policy_reload = None;
                }
            }

            _ = auth_recheck.tick(), if auth_recheck_enabled => {
                // #771: periodic mid-stream authorization re-check. Bounds how long
                // an idle expired stream, or a revoked-but-unexpired one, stays open.
                if let Err(refusal) = principal.recheck().await {
                    warn!(
                        connection_id = %connection_id,
                        ?refusal,
                        "Mid-stream authorization re-check failed; closing WebSocket"
                    );
                    // The close code of the refusal the upgrade would now get: 4401 for a
                    // token that no longer authenticates, 4403 for a subject no longer
                    // admitted, 1011 when the identity resolver cannot answer.
                    let code = match refusal {
                        StreamRefusal::Unauthenticated(_) => CloseCode::Unauthorized,
                        StreamRefusal::Forbidden(_) => CloseCode::Forbidden,
                        StreamRefusal::Unavailable(_) => CloseCode::InternalError,
                    };
                    // Best-effort: the connection is being terminated either way.
                    let _ = sender.send(Message::Close(Some(axum::extract::ws::CloseFrame {
                        code: code.code(),
                        reason: refusal.reason().into(),
                    }))).await;
                    break;
                }
                // The connection serves as its subject is identified now: a role or field
                // the resolver no longer grants stops applying. Every operation is planned
                // and scoped again as that principal, narrowed in place or ended when it is
                // now refused, on every re-check: no comparison decides it.
                rederive_operations_after_policy_reload(
                    &state,
                    &codec,
                    &mut sender,
                    &mut active_operations,
                    &connection_id,
                    tenant.as_ref(),
                    Ok(principal.current()),
                ).await;
                #[cfg(test)]
                state.rechecks_done.send_modify(|done| *done += 1);
            }

            event = event_receiver.recv() => {
                match event {
                    Ok(payload) => {
                        // #771: never deliver an event on an expired token, regardless
                        // of where the periodic re-check is in its interval.
                        if let Err(refusal) = principal.unexpired() {
                            warn!(
                                connection_id = %connection_id,
                                "Token expired at delivery time; closing WebSocket"
                            );
                            // Best-effort: the connection is being terminated either way.
                            let _ = sender.send(Message::Close(Some(axum::extract::ws::CloseFrame {
                                code: CloseCode::Unauthorized.code(),
                                reason: refusal.reason().into(),
                            }))).await;
                            break;
                        }
                        // Defense-in-depth tenant guard: when both the connection and the
                        // event carry an explicit tenant_id they must agree. Primary
                        // isolation is already guaranteed by subscription_id UUIDs, but
                        // this check catches any future path that introduces deterministic
                        // subscription IDs (which could collide across tenants).
                        let tenant_matches = match (
                            tenant_id.as_deref(),
                            payload.event.tenant_id.as_deref(),
                        ) {
                            (Some(conn_tid), Some(evt_tid)) => conn_tid == evt_tid,
                            _ => true, // either side absent → no conflict
                        };
                        // M-tenant-ws-suspended: pause delivery while this
                        // connection's tenant is suspended (re-checked per event so a
                        // suspension mid-stream stops further delivery).
                        let tenant_active = match (
                            tenant_id.as_deref(),
                            state.tenant_status_source.as_ref(),
                        ) {
                            (Some(tid), Some(src)) => !src.is_suspended(tid),
                            _ => true,
                        };
                        if tenant_matches
                            && tenant_active
                            && deliver_to_operation(
                                &state,
                                &codec,
                                &mut sender,
                                &mut active_operations,
                                &mut subscriber_reads,
                                &connection_id,
                                payload,
                            )
                            .await
                            .is_err()
                        {
                            warn!(connection_id = %connection_id, "Failed to send event");
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        // #772: this connection's receiver fell behind the broadcast
                        // channel and events for its own subscriptions were skipped. A
                        // client that is not told cannot distinguish "nothing happened"
                        // from "events were dropped" — for a change-feed that is silent
                        // data loss. Terminate every active operation with an explicit
                        // EVENTS_LAGGED error so the client knows it must re-subscribe
                        // and re-query to resynchronize.
                        warn!(
                            connection_id = %connection_id,
                            lagged = n,
                            active_operations = active_operations.len(),
                            "Event receiver lagged; terminating operations with EVENTS_LAGGED"
                        );
                        terminate_operations_after_lag(
                            &state,
                            &codec,
                            &mut sender,
                            &mut active_operations,
                            &connection_id,
                            n,
                        )
                        .await;
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        error!(connection_id = %connection_id, "Event channel closed");
                        break;
                    }
                }
            }

            _ = ping_interval.tick() => {
                let msg = ServerMessage::ping(None);
                if send_server_message(&codec, &mut sender, msg).await.is_err() {
                    warn!(connection_id = %connection_id, "Failed to send ping/keepalive");
                    break;
                }
            }
        }
    }

    // Cleanup
    state.manager.unsubscribe_connection(&connection_id);
    state.lifecycle.on_disconnect(&connection_id).await;
    info!(connection_id = %connection_id, "WebSocket connection closed");
}

/// A live operation on a connection: the manager-side subscription id, the
/// subscription field name it was established for (needed to re-derive its
/// row-visibility conditions on a policy hot-reload, #611), and the response key
/// the client asked its data under (#906).
struct ActiveOperation {
    subscription_id:   SubscriptionId,
    subscription_name: String,
    /// The root field's alias when the client wrote one, else its name. Every
    /// `next` frame for this operation is keyed by it.
    response_key:      String,
    /// The document and variables the operation was planned from, so a policy reload can
    /// plan it again against the executor then serving (ruling AC 7).
    planned_from:      (ParsedQuery, serde_json::Value),
}

/// Wait for the next policy-reload signal (#611). Returns `true` when the
/// generation changed, `false` when the sender is gone. Pends forever when no
/// watch is installed, so the `select!` branch never fires.
async fn policy_watch_changed(rx: &mut Option<tokio::sync::watch::Receiver<u64>>) -> bool {
    match rx {
        Some(rx) => rx.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}

/// Wait for the server drain signal (#571). Returns `true` once draining is
/// signalled, `false` when the sender is gone without ever signalling. Pends
/// forever when no watch is installed.
async fn drain_signalled(rx: &mut Option<tokio::sync::watch::Receiver<bool>>) -> bool {
    match rx {
        Some(rx) => {
            // `wait_for` also observes a value set before this connection started
            // watching (a connection opened mid-drain still drains promptly).
            rx.wait_for(|draining| *draining).await.is_ok()
        },
        None => std::future::pending().await,
    }
}

/// Re-derive every active operation's row-visibility conditions after a policy
/// hot-reload (#611, layer 2).
///
/// For each operation, the current policies (via the live source) are re-derived
/// with the connection's principal — the same fail-closed path used at subscribe
/// time. An operation whose derivation still succeeds is re-scoped **in place**
/// (the manager swaps its conditions, effective from the next event); one whose
/// derivation now refuses is terminated with a `SUBSCRIPTION_REFUSED` error frame
/// and unsubscribed, so a tightened policy can never be outlived by a
/// pre-reload connection.
///
/// A planned operation (ruling AC 7) is also planned again, against the executor serving
/// after the reload, and its new plan replaces the old one in place; a plan the reload
/// refuses terminates it the same way.
///
/// `principal` is the subject as identified now: by the periodic re-check that runs it, or
/// by admission for a reload. A subject refused there (`Err`) ends every operation with
/// that refusal.
async fn rederive_operations_after_policy_reload(
    state: &SubscriptionState,
    codec: &ProtocolCodec,
    sender: &mut futures::stream::SplitSink<WebSocket, Message>,
    active_operations: &mut HashMap<String, ActiveOperation>,
    connection_id: &str,
    tenant: Option<&Tenant>,
    principal: Result<Option<&AdmittedCaller>, GraphQLError>,
) {
    let principal = match principal {
        Ok(principal) => principal,
        Err(refusal) => {
            end_every_operation(state, codec, sender, active_operations, connection_id, &refusal)
                .await;
            return;
        },
    };
    // A tenant's operations are planned again against the tenant's executor serving now;
    // a tenant suspended or removed since ends them, as a refused plan does.
    let tenant_executor = tenant_executor(state, tenant);
    let ops: Vec<(String, SubscriptionId, String, (ParsedQuery, serde_json::Value))> =
        active_operations
            .iter()
            .map(|(op_id, op)| {
                (
                    op_id.clone(),
                    op.subscription_id,
                    op.subscription_name.clone(),
                    op.planned_from.clone(),
                )
            })
            .collect();

    for (op_id, sub_id, name, planned_from) in ops {
        // Ruling AC 7: a planned operation is planned again against the executor serving
        // now, with the same document, variables and principal. A plan the reload refuses
        // ends the operation exactly as a refused row-visibility derivation does.
        let refused = |reason: String| GraphQLError::with_code(reason, "SUBSCRIPTION_REFUSED");
        let planner = match &tenant_executor {
            Ok(Some(executor)) => Ok(Some(Arc::clone(executor))),
            Ok(None) => Ok(state.live_executor.as_ref().map(|live| live())),
            Err(refusal) => Err(refusal_error(refusal)),
        };
        let replanned = match (planned_from, planner) {
            (_, Err(error)) => Some(Err(error)),
            ((document, variables), Ok(Some(executor))) => {
                match executor.plan_subscription(&document, Some(&variables), principal) {
                    Ok(plan) => Some(Ok(Arc::new(plan))),
                    Err(refusal) => Some(Err(refused(refusal.to_string()))),
                }
            },
            (_, Ok(None)) => None,
        };
        let scoped_by = tenant_executor.as_ref().ok().and_then(Option::as_deref);
        let derived = match replanned {
            Some(Err(error)) => Err(error),
            Some(Ok(plan)) => resolve_subscription_rls(
                state,
                scoped_by,
                &name,
                principal.map(AdmittedCaller::context),
            )
            .await
            .map(|conditions| (conditions, Some(plan))),
            None => resolve_subscription_rls(
                state,
                scoped_by,
                &name,
                principal.map(AdmittedCaller::context),
            )
            .await
            .map(|conditions| (conditions, None)),
        };
        match derived.and_then(|(conditions, plan)| {
            if let Some(plan) = plan {
                state.manager.replace_plan(sub_id, plan).map_err(|e| refused(e.to_string()))?;
            }
            Ok(conditions)
        }) {
            Ok(conditions) => {
                // Re-scope in place; `NotActive` means the op raced a disconnect.
                if let Err(e) = state.manager.update_rls_conditions(sub_id, conditions) {
                    debug!(
                        connection_id = %connection_id,
                        operation_id = %op_id,
                        error = %e,
                        "Subscription gone during policy re-derivation"
                    );
                    active_operations.remove(&op_id);
                }
            },
            Err(error) => {
                warn!(
                    connection_id = %connection_id,
                    operation_id = %op_id,
                    subscription = %name,
                    "Hot-reloaded row-visibility policy refused an active subscription \
                     (fail-closed); terminating the operation"
                );
                end_operation(
                    state,
                    codec,
                    sender,
                    active_operations,
                    connection_id,
                    &op_id,
                    sub_id,
                    error,
                )
                .await;
            },
        }
    }
}

/// End an active operation now refused, with `error`: the client is told, and the
/// operation is unsubscribed.
#[allow(clippy::too_many_arguments)] // Reason: the connection's parts an operation is ended through
async fn end_operation(
    state: &SubscriptionState,
    codec: &ProtocolCodec,
    sender: &mut futures::stream::SplitSink<WebSocket, Message>,
    active_operations: &mut HashMap<String, ActiveOperation>,
    connection_id: &str,
    op_id: &str,
    sub_id: SubscriptionId,
    error: GraphQLError,
) {
    active_operations.remove(op_id);
    let error = ServerMessage::error(op_id, vec![error]);
    if let Err(e) = send_server_message(codec, sender, error).await {
        debug!(connection_id = %connection_id, error = %e, "Could not send policy refusal to client");
    }
    if let Err(e) = state.manager.unsubscribe(sub_id) {
        debug!(connection_id = %connection_id, operation_id = %op_id, error = %e, "Failed to unsubscribe policy-refused operation");
    }
    state.lifecycle.on_unsubscribe(op_id, connection_id).await;
}

/// End every active operation with `refusal`: its subject is refused.
async fn end_every_operation(
    state: &SubscriptionState,
    codec: &ProtocolCodec,
    sender: &mut futures::stream::SplitSink<WebSocket, Message>,
    active_operations: &mut HashMap<String, ActiveOperation>,
    connection_id: &str,
    refusal: &GraphQLError,
) {
    let running: Vec<(String, SubscriptionId)> = active_operations
        .iter()
        .map(|(op_id, op)| (op_id.clone(), op.subscription_id))
        .collect();
    for (op_id, sub_id) in running {
        end_operation(
            state,
            codec,
            sender,
            active_operations,
            connection_id,
            &op_id,
            sub_id,
            refusal.clone(),
        )
        .await;
    }
}

/// Handle a client message.
///
/// Returns `Ok(())` on success, or `Err(CloseCode)` if the connection should be closed.
#[allow(clippy::cognitive_complexity)] // Reason: WebSocket message dispatch with subscribe/unsubscribe/query protocol handling
#[allow(clippy::too_many_arguments)] // Reason: WebSocket handler needs connection state, protocol codec, and tenant context
async fn handle_client_message(
    text: &str,
    connection_id: &str,
    state: &SubscriptionState,
    codec: &ProtocolCodec,
    active_operations: &mut HashMap<String, ActiveOperation>,
    sender: &mut futures::stream::SplitSink<WebSocket, Message>,
    tenant: Option<&Tenant>,
    principal: &mut StreamPrincipal,
    locale: &ConnectionLocale<'_>,
) -> Result<(), CloseCode> {
    let tenant_id = tenant.and_then(Tenant::key);
    let client_msg: ClientMessage = codec.decode(text).map_err(|e| {
        warn!(error = %e, "Failed to parse client message");
        // graphql-transport-ws: undecodable message → 4400 Bad Request (#786).
        CloseCode::BadRequest
    })?;

    match client_msg.parsed_type() {
        Some(ClientMessageType::Ping) => {
            let pong = ServerMessage::pong(client_msg.payload);
            // Best-effort: if the connection is already dead the pong will fail.
            let _ = send_server_message(codec, sender, pong).await;
        },

        Some(ClientMessageType::Pong) => {
            debug!(connection_id = %connection_id, "Received pong");
        },

        Some(ClientMessageType::Subscribe) => {
            let payload: SubscribePayload = client_msg.subscription_payload().ok_or_else(|| {
                warn!("Invalid subscribe payload");
                // Malformed subscribe → 4400 Bad Request, not 1002 (#786).
                CloseCode::BadRequest
            })?;

            let op_id = client_msg.id.ok_or_else(|| {
                warn!("Subscribe message missing operation ID");
                CloseCode::BadRequest
            })?;

            // Check for duplicate operation ID
            if active_operations.contains_key(&op_id) {
                warn!(operation_id = %op_id, "Duplicate operation ID");
                return Err(CloseCode::SubscriberAlreadyExists);
            }

            // Enforce per-connection subscription limit
            if let Some(max) = state.max_subscriptions_per_connection {
                if active_operations.len() >= max as usize {
                    warn!(
                        connection_id = %connection_id,
                        active = active_operations.len(),
                        max = max,
                        "Subscription limit reached"
                    );
                    WS_SUBSCRIPTIONS_REJECTED.fetch_add(1, Ordering::Relaxed);
                    let error = ServerMessage::error(
                        &op_id,
                        vec![GraphQLError::with_code(
                            format!("Maximum subscriptions per connection ({max}) reached"),
                            "SUBSCRIPTION_LIMIT_REACHED",
                        )],
                    );
                    if let Err(e) = send_server_message(codec, sender, error).await {
                        debug!(connection_id = %connection_id, error = %e, "Could not send subscription limit error to client");
                    }
                    return Ok(());
                }
            }

            // The subscription is admitted as its subject is identified now, from the
            // principal the auth layer produced, as `/graphql` identifies each request, and
            // the connection serves as what that found from then on: a role or field the
            // resolver no longer grants is not applied. A subject it denies, or cannot answer
            // for, is refused this subscription and every running one, recorded once by
            // admission; the connection stays open.
            let principal = match principal.identified_now().await {
                Ok(identified) => identified,
                Err(refusal) => {
                    WS_SUBSCRIPTIONS_REJECTED.fetch_add(1, Ordering::Relaxed);
                    warn!(connection_id = %connection_id, ?refusal, "Admission refused the subscription's subject");
                    let refusal = refusal_error(&refusal);
                    let error = ServerMessage::error(&op_id, vec![refusal.clone()]);
                    if let Err(e) = send_server_message(codec, sender, error).await {
                        debug!(connection_id = %connection_id, error = %e, "Could not send admission refusal to client");
                    }
                    end_every_operation(
                        state,
                        codec,
                        sender,
                        active_operations,
                        connection_id,
                        &refusal,
                    )
                    .await;
                    return Ok(());
                },
            };
            // The admitted caller plans the subscription; every check before the plan reads
            // the principal it holds.
            let caller = principal;
            let principal = caller.map(AdmittedCaller::context);

            // The tenant's own executor, when the connection runs as a tenant: its schema
            // validates, authorizes, plans and scopes this subscription.
            let tenant_executor = match tenant_executor(state, tenant) {
                Ok(executor) => executor,
                Err(refusal) => {
                    WS_SUBSCRIPTIONS_REJECTED.fetch_add(1, Ordering::Relaxed);
                    warn!(connection_id = %connection_id, ?refusal, "Admission refused the subscription");
                    let error = ServerMessage::error(&op_id, vec![refusal_error(&refusal)]);
                    if let Err(e) = send_server_message(codec, sender, error).await {
                        debug!(connection_id = %connection_id, error = %e, "Could not send admission refusal to client");
                    }
                    return Ok(());
                },
            };

            // The document is admitted as `/graphql` admits a request's: under the
            // trusted-documents policy, a manifest document named by its id, or text where
            // the mode allows it. A refusal answers this operation with `/graphql`'s code.
            let document_id = crate::trusted_documents::requested_document_id(
                payload.document_id.as_deref(),
                serde_json::to_value(&payload.extensions).ok().as_ref(),
            );
            let admitted = match crate::trusted_documents::admit(
                state.app.as_ref().and_then(|app| app.trusted_docs.as_deref()),
                document_id.as_deref(),
                Some(payload.query.as_str()).filter(|query| !query.is_empty()),
            ) {
                Ok(admitted) => admitted,
                Err(refusal) => {
                    let code = serde_json::to_value(refusal.code)
                        .ok()
                        .and_then(|code| code.as_str().map(str::to_owned))
                        .unwrap_or_default();
                    let error = ServerMessage::error(
                        &op_id,
                        vec![GraphQLError::with_code(refusal.message, code)],
                    );
                    if let Err(e) = send_server_message(codec, sender, error).await {
                        debug!(connection_id = %connection_id, error = %e, "Could not send a document refusal to the client");
                    }
                    return Ok(());
                },
            };

            // The structural limits `/graphql` applies (depth, complexity, alias count, the
            // variables payload), with its message, before the subscription is planned:
            // scored against the schema of the executor it runs on, the tenant's own when
            // the connection runs as one.
            if let Some(app) = state.app.as_ref() {
                let variables = serde_json::to_value(&payload.variables).ok();
                let scored_by =
                    tenant_executor.clone().unwrap_or_else(|| Arc::clone(&app.executor()));
                if let Err(refusal) = crate::routes::graphql::handler::stages::document_refusal(
                    app,
                    &scored_by,
                    admitted.text(),
                    variables.as_ref(),
                    payload.operation_name.as_deref(),
                ) {
                    let code = serde_json::to_value(refusal.code)
                        .ok()
                        .and_then(|code| code.as_str().map(str::to_owned))
                        .unwrap_or_default();
                    let error = ServerMessage::error(
                        &op_id,
                        vec![GraphQLError::with_code(refusal.message, code)],
                    );
                    if let Err(e) = send_server_message(codec, sender, error).await {
                        debug!(connection_id = %connection_id, error = %e, "Could not send a document refusal to the client");
                    }
                    return Ok(());
                }
            }

            // Extract the root field from the query: the name to resolve, and the
            // key the client asked its data under (#906).
            // Parse and select the subscription operation, then validate its
            // fragments, its field merging and its variable definitions before
            // anything is established.
            // `/ws` reaches neither `execute_dispatch` nor `classify_query`, so
            // this is the only place the rules the `/graphql` surface enforces
            // can be applied to a subscription.
            let document = extract_subscription_root(&admitted).and_then(|(root, parsed)| {
                // The tenant's executor when the connection runs as a tenant, else the
                // live default.
                let serving =
                    tenant_executor.clone().or_else(|| state.live_executor.as_ref().map(|f| f()));
                // Read only when no executor is installed: it clones the whole schema.
                let schema = match serving {
                    Some(_) => None,
                    None => state.live_schema.as_ref().map(|f| f()),
                };
                validate_subscription_document(
                    &parsed,
                    serving.as_deref(),
                    principal,
                    schema.as_deref(),
                    state.manager.suggestions(),
                )?;
                Ok((root, parsed))
            });
            let (
                SubscriptionRoot {
                    name: subscription_name,
                    response_key,
                },
                parsed,
            ) = match document {
                Ok(root) => root,
                Err(refusal) => {
                    let error = ServerMessage::error(
                        &op_id,
                        vec![GraphQLError::with_code(
                            refusal.message().to_string(),
                            refusal.code(),
                        )],
                    );
                    if let Err(e) = send_server_message(codec, sender, error).await {
                        debug!(connection_id = %connection_id, error = %e, "Could not send document error to client");
                    }
                    return Ok(());
                },
            };

            // Call lifecycle on_subscribe hook
            // HashMap<String, Value> serialization is infallible; the error path cannot occur.
            let variables_value = serde_json::to_value(&payload.variables)
                .expect("HashMap<String, serde_json::Value> serialization is infallible");
            // § 6.4.1 (#1504): an omitted variable takes its declared default before
            // anything below reads the variables: the authorizer, the plan, the lifecycle
            // hook, the tenant check and the registered subscription.
            let variables_value =
                fraiseql_core::graphql::value_json::variable_defaults(&parsed.variables)
                    .ok()
                    .and_then(|defaults| {
                        fraiseql_core::graphql::value_json::with_variable_defaults(
                            &defaults,
                            Some(&variables_value),
                        )
                    })
                    .unwrap_or(variables_value);

            // #1158: what the subscription's filter compares, by argument name: the values
            // the document gives its root field, inline or through a variable of any name.
            // Reading the variables by argument name instead dropped both, and the
            // subscription delivered every event. An argument the subscription does not
            // declare is refused here, as on a query field.
            let arguments = match state
                .manager
                .subscription_arguments(&parsed, Some(&variables_value))
            {
                Ok(arguments) => arguments,
                Err(e) => {
                    let refusal = SubscriptionDocumentError::Validation(e.to_string());
                    let error = ServerMessage::error(
                        &op_id,
                        vec![GraphQLError::with_code(
                            refusal.message().to_string(),
                            refusal.code(),
                        )],
                    );
                    if let Err(e) = send_server_message(codec, sender, error).await {
                        debug!(connection_id = %connection_id, error = %e, "Could not send document error to client");
                    }
                    return Ok(());
                },
            };

            // #422: operation-level authorization at subscription establishment.
            // The per-event delivery does not route through the executor, so the
            // subscription is authorized once, here, with the connection's principal
            // (or `None` when anonymous). Fail-closed: a `Deny` or any policy error
            // rejects the subscription with a `FORBIDDEN` GraphQL-WS error.
            if let Some(authorizer) = state.authorizer.as_ref() {
                // The type it delivers, from the schema serving now; `None` in a harness
                // that mounts no schema.
                let live = match tenant_executor.as_ref() {
                    Some(executor) => Some(Arc::new(executor.public_schema().clone())),
                    None => state.live_schema.as_ref().map(|f| f()),
                };
                let target = live
                    .as_deref()
                    .and_then(|schema| schema.find_subscription(&subscription_name))
                    .map(|sub| sub.return_type.clone());
                let ops = [AuthzOperation::root(
                    OperationKind::Subscription,
                    subscription_name.clone(),
                    target.as_deref(),
                )];
                if let Err(err) =
                    enforce_authz(authorizer.as_ref(), principal, &ops, Some(&variables_value))
                {
                    warn!(
                        connection_id = %connection_id,
                        subscription = %subscription_name,
                        code = err.error_code(),
                        "Operation authorizer refused the subscription"
                    );
                    WS_SUBSCRIPTIONS_REJECTED.fetch_add(1, Ordering::Relaxed);
                    // The error's own class: FORBIDDEN for a deny, SERVICE_UNAVAILABLE
                    // for a policy backend that could not decide (#1374).
                    let error = ServerMessage::error(
                        &op_id,
                        vec![GraphQLError::with_code(err.to_string(), err.error_code())],
                    );
                    if let Err(e) = send_server_message(codec, sender, error).await {
                        debug!(connection_id = %connection_id, error = %e, "Could not send authorization denial to client");
                    }
                    return Ok(());
                }
            }

            // Each subscription is admitted as a `/graphql` operation is: its tenant must be
            // registered and active, and its estimated cost must fit the tenant's budget.
            if let (Some(app), Some(tenant)) = (state.app.as_ref(), tenant) {
                if let Err(refusal) =
                    admit_subscription(app, tenant, &admitted, &variables_value, principal)
                {
                    WS_SUBSCRIPTIONS_REJECTED.fetch_add(1, Ordering::Relaxed);
                    warn!(
                        connection_id = %connection_id,
                        subscription = %subscription_name,
                        ?refusal,
                        "Admission refused the subscription"
                    );
                    let error = ServerMessage::error(&op_id, vec![refusal_error(&refusal)]);
                    if let Err(e) = send_server_message(codec, sender, error).await {
                        debug!(connection_id = %connection_id, error = %e, "Could not send admission refusal to client");
                    }
                    return Ok(());
                }
            }

            // Ruling AA 4: a subscription is a read of its type. The executor plans it from
            // the client's selection and this connection's principal — before any lifecycle
            // side effect — and every event is served through the plan. A refusal is the
            // subscription's error frame, as for a query. Every subscribe is this server's
            // own (ruling AE 1: nothing is forwarded to another subgraph).
            let planner = tenant_executor
                .clone()
                .or_else(|| state.live_executor.as_ref().map(|live| live()));
            // A harness that mounts no executor has nothing to plan with, and nothing is
            // served unplanned: refused as a plan refuses.
            let Some(executor) = planner else {
                WS_SUBSCRIPTIONS_REJECTED.fetch_add(1, Ordering::Relaxed);
                let error = ServerMessage::error(
                    &op_id,
                    vec![GraphQLError::with_code(
                        "No executor is mounted to plan this subscription",
                        "SUBSCRIPTION_REFUSED",
                    )],
                );
                if let Err(e) = send_server_message(codec, sender, error).await {
                    debug!(connection_id = %connection_id, error = %e, "Could not send subscription plan refusal to client");
                }
                return Ok(());
            };
            // Planned in the subscriber's locale, which the plan keeps for every event it
            // serves.
            let request_locale = crate::request_scope::resolve(
                executor.public_schema(),
                Some(locale.headers),
                Some(&crate::request_scope::json_argument(locale.init_payload)),
                principal,
            );
            let plan = match fraiseql_core::runtime::with_request_locale_sync(
                request_locale,
                || executor.plan_subscription(&parsed, Some(&variables_value), caller),
            ) {
                Ok(plan) => Arc::new(plan),
                Err(err) => {
                    WS_SUBSCRIPTIONS_REJECTED.fetch_add(1, Ordering::Relaxed);
                    let code =
                        if matches!(err, fraiseql_core::error::FraiseQLError::Authorization { .. })
                        {
                            "FORBIDDEN"
                        } else {
                            "SUBSCRIPTION_REFUSED"
                        };
                    let error = ServerMessage::error(
                        &op_id,
                        vec![GraphQLError::with_code(err.to_string(), code)],
                    );
                    if let Err(e) = send_server_message(codec, sender, error).await {
                        debug!(connection_id = %connection_id, error = %e, "Could not send subscription plan refusal to client");
                    }
                    return Ok(());
                },
            };

            if let Err(reason) = state
                .lifecycle
                .on_subscribe(&subscription_name, &variables_value, connection_id)
                .await
            {
                warn!(
                    connection_id = %connection_id,
                    subscription = %subscription_name,
                    reason = %reason,
                    "Lifecycle on_subscribe rejected subscription"
                );
                WS_SUBSCRIPTIONS_REJECTED.fetch_add(1, Ordering::Relaxed);
                let error = ServerMessage::error(
                    &op_id,
                    vec![GraphQLError::with_code(reason, "SUBSCRIPTION_REJECTED")],
                );
                if let Err(e) = send_server_message(codec, sender, error).await {
                    debug!(connection_id = %connection_id, error = %e, "Could not send subscription rejection to client");
                }
                return Ok(());
            }

            // Validate client-provided tenant variable against server-resolved
            if let Some(server_tid) = tenant_id {
                // A `tenant_id` given inline is an argument, not a variable: check both.
                if let Some(client_tid) = [&variables_value, &arguments]
                    .into_iter()
                    .filter_map(|source| source.get("tenant_id").and_then(|v| v.as_str()))
                    .find(|client_tid| *client_tid != server_tid)
                {
                    let error = ServerMessage::error(
                        &op_id,
                        vec![GraphQLError::with_code(
                            format!(
                                "Tenant mismatch: client provided '{client_tid}', server resolved '{server_tid}'"
                            ),
                            "TENANT_MISMATCH",
                        )],
                    );
                    if let Err(send_err) = send_server_message(codec, sender, error).await {
                        debug!(connection_id = %connection_id, error = %send_err, "Could not send tenant mismatch error to client");
                    }
                    return Ok(());
                }
            }

            // #596: derive the server-owned row-visibility condition for this
            // subscription from the target entity's `subscription_policy`. Fail-closed —
            // a policy that applies but whose identity is unresolvable refuses the
            // subscription rather than falling back to delivering every row.
            let rls_conditions = match resolve_subscription_rls(
                state,
                tenant_executor.as_deref(),
                &subscription_name,
                principal,
            )
            .await
            {
                Ok(conditions) => conditions,
                Err(refused) => {
                    WS_SUBSCRIPTIONS_REJECTED.fetch_add(1, Ordering::Relaxed);
                    warn!(
                        connection_id = %connection_id,
                        subscription = %subscription_name,
                        "Row-visibility policy refused the subscription (fail-closed)"
                    );
                    let error = ServerMessage::error(&op_id, vec![refused]);
                    if let Err(send_err) = send_server_message(codec, sender, error).await {
                        debug!(connection_id = %connection_id, error = %send_err, "Could not send row-visibility refusal to client");
                    }
                    return Ok(());
                },
            };

            // Build context with server-resolved tenant_id
            let mut context = serde_json::json!({});
            if let Some(tid) = tenant_id {
                context["tenant_id"] = serde_json::Value::String(tid.to_string());
            }

            // Subscribe locally (field is owned by this subgraph). The server-owned
            // `rls_conditions` (#596) are enforced on every delivered event (AND
            // semantics) and cannot be overridden by client-supplied variables/filters.
            let planned_from = (parsed.clone(), variables_value.clone());
            let registered = state.manager.subscribe_planned(
                plan,
                context,
                arguments,
                connection_id,
                rls_conditions,
            );
            match registered {
                Ok(sub_id) => {
                    active_operations.insert(
                        op_id.clone(),
                        ActiveOperation {
                            subscription_id: sub_id,
                            subscription_name: subscription_name.clone(),
                            response_key: response_key.clone(),
                            planned_from,
                        },
                    );
                    WS_SUBSCRIPTIONS_ACCEPTED.fetch_add(1, Ordering::Relaxed);
                    info!(
                        connection_id = %connection_id,
                        operation_id = %op_id,
                        subscription = %subscription_name,
                        "Subscription started"
                    );
                },
                Err(e) => {
                    let error = ServerMessage::error(
                        &op_id,
                        vec![GraphQLError::with_code(e.to_string(), "SUBSCRIPTION_ERROR")],
                    );
                    if let Err(send_err) = send_server_message(codec, sender, error).await {
                        debug!(connection_id = %connection_id, error = %send_err, "Could not send subscription error to client");
                    }
                },
            }
        },

        Some(ClientMessageType::Complete) => {
            let op_id = client_msg.id.ok_or_else(|| {
                warn!("Complete message missing operation ID");
                CloseCode::ProtocolError
            })?;

            if let Some(op) = active_operations.remove(&op_id) {
                if let Err(e) = state.manager.unsubscribe(op.subscription_id) {
                    warn!(connection_id = %connection_id, operation_id = %op_id, error = %e, "Failed to unsubscribe; subscription may be leaked");
                }
                state.lifecycle.on_unsubscribe(&op_id, connection_id).await;
                info!(
                    connection_id = %connection_id,
                    operation_id = %op_id,
                    "Subscription completed"
                );
            }
        },

        Some(ClientMessageType::ConnectionInit) => {
            warn!(connection_id = %connection_id, "Duplicate connection_init");
            return Err(CloseCode::TooManyInitRequests);
        },

        Some(ClientMessageType::ConnectionTerminate) => {
            // Legacy graphql-ws termination: close gracefully so the
            // connection and its subscriptions do not outlive the client's
            // stated intent (#786). The caller's cleanup path unsubscribes
            // every active operation.
            info!(connection_id = %connection_id, "connection_terminate received; closing");
            return Err(CloseCode::Normal);
        },

        None => {
            warn!(message_type = %client_msg.message_type, "Unknown message type");
        },
        // Reason: non_exhaustive requires catch-all for cross-crate matches
        _ => {
            warn!(message_type = %client_msg.message_type, "Unrecognized message type");
        },
    }

    Ok(())
}

/// Terminate every active operation on a connection whose broadcast receiver
/// lagged (#772).
///
/// Broadcast lag means events for this connection's own subscriptions were
/// skipped; the stream can no longer be trusted as a complete change-feed. Each
/// operation receives a terminal `error` frame with the `EVENTS_LAGGED` code (a
/// documented resync signal: re-subscribe, then re-query for the missed state)
/// and is unsubscribed server-side. The connection itself stays open so the
/// client can re-subscribe immediately.
async fn terminate_operations_after_lag(
    state: &SubscriptionState,
    codec: &ProtocolCodec,
    sender: &mut futures::stream::SplitSink<WebSocket, Message>,
    active_operations: &mut HashMap<String, ActiveOperation>,
    connection_id: &str,
    lagged: u64,
) {
    for (op_id, op) in active_operations.drain() {
        let error = ServerMessage::error(
            &op_id,
            vec![GraphQLError::with_code(
                format!(
                    "Event stream lagged: {lagged} events were dropped for this connection. \
                     Re-subscribe and re-query to resynchronize."
                ),
                "EVENTS_LAGGED",
            )],
        );
        if let Err(e) = send_server_message(codec, sender, error).await {
            debug!(connection_id = %connection_id, error = %e, "Could not send EVENTS_LAGGED to client");
        }
        if let Err(e) = state.manager.unsubscribe(op.subscription_id) {
            warn!(connection_id = %connection_id, operation_id = %op_id, error = %e, "Failed to unsubscribe lagged operation");
        }
        state.lifecycle.on_unsubscribe(&op_id, connection_id).await;
    }
}

/// How long one subscriber's read of an event's row may take before its operation ends.
const SUBSCRIBER_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Deliver `payload` to the operation it is for, served from the subscriber's own read of the
/// row. A read that fails or does not finish ends that operation with an error: nothing is
/// served in its place. `Err` only when the frame could not be sent.
async fn deliver_to_operation(
    state: &SubscriptionState,
    codec: &ProtocolCodec,
    sender: &mut futures::stream::SplitSink<WebSocket, Message>,
    active_operations: &mut HashMap<String, ActiveOperation>,
    reads: &mut fraiseql_core::runtime::SubscriberReads,
    connection_id: &str,
    payload: fraiseql_core::runtime::subscription::SubscriptionPayload,
) -> Result<(), ()> {
    let Some(op_id) = active_operations
        .iter()
        .find(|(_, op)| op.subscription_id == payload.subscription_id)
        .map(|(op_id, _)| op_id.clone())
    else {
        return Ok(());
    };
    let subscription_id = payload.subscription_id;
    let refusal = match tokio::time::timeout(
        SUBSCRIBER_READ_TIMEOUT,
        state.manager.serve(payload, reads),
    )
    .await
    {
        Ok(Ok(None)) => return Ok(()),
        Ok(Ok(Some(served))) => {
            let Some(op) = active_operations.get(&op_id) else {
                return Ok(());
            };
            let msg = create_next_message(&op_id, &op.response_key, &served);
            return send_server_message(codec, sender, msg).await.map_err(|_| ());
        },
        Ok(Err(e)) => {
            warn!(connection_id = %connection_id, operation_id = %op_id, error = %e, "A subscriber's read of a changed row failed; ending the operation");
            GraphQLError::with_code(
                "The subscription ended: reading a changed row failed. Re-subscribe to resume.",
                "DATABASE_ERROR",
            )
        },
        Err(_) => {
            warn!(connection_id = %connection_id, operation_id = %op_id, "A subscriber's read of a changed row timed out; ending the operation");
            GraphQLError::with_code(
                "The subscription ended: reading a changed row timed out. Re-subscribe to resume.",
                "TIMEOUT",
            )
        },
    };
    active_operations.remove(&op_id);
    if let Err(e) = state.manager.unsubscribe(subscription_id) {
        warn!(connection_id = %connection_id, operation_id = %op_id, error = %e, "Failed to unsubscribe an ended operation");
    }
    state.lifecycle.on_unsubscribe(&op_id, connection_id).await;
    send_server_message(codec, sender, ServerMessage::error(&op_id, vec![refusal]))
        .await
        .map_err(|_| ())
}

/// Send a server message through the codec, handling protocol translation.
async fn send_server_message(
    codec: &ProtocolCodec,
    sender: &mut futures::stream::SplitSink<WebSocket, Message>,
    msg: ServerMessage,
) -> Result<(), String> {
    match codec.encode(&msg) {
        Ok(Some(json)) => sender.send(Message::Text(json.into())).await.map_err(|e| e.to_string()),
        Ok(None) => Ok(()), // Message suppressed by codec (e.g. pong in legacy mode)
        Err(e) => Err(e.to_string()),
    }
}

/// Create a "next" message for a subscription event.
///
/// When the event carries a Change-Spine envelope (#425), it rides in the
/// graphql-transport-ws `ExecutionResult` `extensions` slot as `changeSpine` —
/// the spec-blessed, client-ignorable channel — leaving the resolved entity
/// `data` untouched. Events without an envelope produce the plain `next` message.
///
/// `response_key` is the key the client asked its data under: the root field's
/// alias when it wrote one, the field name otherwise (#906). Keying by the
/// subscription's own name instead delivers under a key the client never wrote,
/// so a conformant client reading its alias sees nothing arrive.
fn create_next_message(
    operation_id: &str,
    response_key: &str,
    payload: &SubscriptionPayload,
) -> ServerMessage {
    let data = serde_json::json!({
        response_key.to_owned(): payload.data
    });
    let mut message = match &payload.event.change_spine {
        Some(envelope) => {
            let extensions = serde_json::json!({ "changeSpine": envelope });
            ServerMessage::next_with_extensions(operation_id, data, extensions)
        },
        None => ServerMessage::next(operation_id, data),
    };
    // § 6.4.4 (#1522): an event that could not be completed is `null` with its errors, each
    // path rooted at the key the client asked under rather than the subscription's name.
    if !payload.event.errors.is_empty() {
        let errors: Vec<serde_json::Value> = payload
            .event
            .errors
            .iter()
            .cloned()
            .map(|mut error| {
                if let Some(root) = error.pointer_mut("/path/0") {
                    *root = serde_json::Value::String(response_key.to_owned());
                }
                error
            })
            .collect();
        if let Some(body) = message.payload.as_mut().and_then(serde_json::Value::as_object_mut) {
            body.insert("errors".to_string(), serde_json::Value::Array(errors));
        }
    }
    message
}

/// The root field of a subscription document.
///
/// The two are not the same string whenever the client aliases its root field,
/// and conflating them is #906: `name` is what the schema is searched for, and
/// `response_key` is what the delivered payload must be keyed by.
pub(crate) struct SubscriptionRoot {
    /// The field name — what `SchemaLookup::find_subscription` is given.
    pub name:         String,
    /// The response key — the alias when the client wrote one, else the field
    /// name (GraphQL spec § Response: an alias renames only the response key).
    pub response_key: String,
}

/// Extract the root field of a GraphQL subscription document.
///
/// Parses with the real GraphQL parser (#786) — the previous hand-rolled scan
/// took the first `{` after the literal `subscription` as the selection-set
/// brace, so an object literal in a variable default or directive argument
/// yielded a bogus name and a valid subscription was rejected. That scan also
/// took the first identifier inside the selection set as the name, which for
/// `order: orderCreated` is the *alias* (#906).
///
/// Returns a *parse* error for unparseable documents, documents with no
/// subscription operation, and — explicitly — subscriptions with multiple root
/// fields or multiple subscription operations: the runtime serves exactly one
/// root per connection operation, and silently dropping the second field would
/// be a silent-loss bug.
///
/// The returned [`ParsedQuery`] is the **selected subscription operation**, so a
/// caller can validate the operation that will actually run. Reaching for
/// `parse_query` instead would take the document's *first* operation: on a
/// document mixing `query Q {…}` with `subscription S {…}` that validates `Q`
/// and leaves `S` unchecked — a fix with the same shape as the bug.
///
/// # Errors
///
/// [`SubscriptionDocumentError::Parse`] in every case above. Variable-definition
/// validation is [`validate_subscription_variables`]'s job and reports
/// [`SubscriptionDocumentError::Validation`], because a client reading
/// `PARSE_ERROR` for a well-formed document with a bad variable goes looking for
/// a syntax error that is not there.
pub(crate) fn extract_subscription_root(
    document: &crate::trusted_documents::AdmittedDocument,
) -> Result<(SubscriptionRoot, ParsedQuery), SubscriptionDocumentError> {
    use fraiseql_core::graphql::document::OperationKind;

    let parse_err = |msg: &str| {
        SubscriptionDocumentError::Parse(format!("Could not parse subscription: {msg}"))
    };

    // Through the request's shared parse, the one entry point to the parser.
    let query = document.text();
    let doc = fraiseql_core::graphql::complexity::parse_graphql_document(query).map_err(|e| {
        if let fraiseql_core::graphql::complexity::ComplexityValidationError::InvalidDocument(m) = e
        {
            SubscriptionDocumentError::Validation(m)
        } else {
            parse_err(&e.to_string())
        }
    })?;

    let mut sub_ops = doc.operations.iter().filter(|op| op.kind == OperationKind::Subscription);
    let sub = sub_ops
        .next()
        .ok_or_else(|| parse_err("no subscription operation in document"))?;
    if sub_ops.next().is_some() {
        return Err(parse_err(
            "more than one subscription operation; one connection operation serves exactly one",
        ));
    }

    let mut root_fields = sub.selections.iter().filter(|sel| !sel.name.starts_with("..."));
    let first = root_fields.next().ok_or_else(|| parse_err("subscription has no root field"))?;
    if root_fields.next().is_some() {
        return Err(parse_err(
            "more than one root field; one connection operation serves exactly one",
        ));
    }

    let root = SubscriptionRoot {
        name:         first.name.clone(),
        response_key: first.response_key().to_string(),
    };

    // The operation is already selected, so this builds the AST for *it* rather
    // than re-selecting from the document.
    let parsed = fraiseql_core::graphql::parse_selected_operation(sub, &doc, query)
        .map_err(|e| parse_err(&e.to_string()))?;

    Ok((root, parsed))
}

/// Why a subscription document was refused, and therefore which GraphQL-WS error
/// code the client sees.
///
/// The split is the point: collapsing both into `PARSE_ERROR` — which is what
/// this path did for every failure — sends a client hunting for a syntax error
/// in a document that parses perfectly well.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SubscriptionDocumentError {
    /// Malformed GraphQL, or a document shape one connection operation cannot serve.
    Parse(String),
    /// A well-formed document the schema refuses (GraphQL § 5.8.x).
    Validation(String),
}

impl SubscriptionDocumentError {
    /// The GraphQL-WS error code for this failure.
    pub(crate) const fn code(&self) -> &'static str {
        match self {
            Self::Parse(_) => "PARSE_ERROR",
            Self::Validation(_) => "VALIDATION_ERROR",
        }
    }

    /// The message shown to the client.
    pub(crate) fn message(&self) -> &str {
        match self {
            Self::Parse(m) | Self::Validation(m) => m,
        }
    }
}

/// Validate a subscription operation's variable definitions — GraphQL § 5.8.3,
/// § 5.8.2 and § 5.8.4.
///
/// `/ws` reaches neither `execute_dispatch` nor `classify_query`, so until this
/// existed a subscription referencing a variable it never defined was accepted
/// and the argument carrying it was silently dropped — the same silent-loss the
/// `/graphql` surface stopped doing in this release. A release headlined
/// "documents are validated" cannot ship a surface that does not.
///
/// Run in the same order as `classify.rs`: an undefined *reference* is the one
/// that changed the answer, so it is the one worth reporting first.
///
/// # Scope
///
/// **Variables only.** The other document rules bind at argument resolution,
/// which this path never reaches — whether subscription *filters* need the same
/// treatment is a separate audit, filed rather than folded in.
///
/// § 5.8.2 resolves each declared type against the schema `principal` may see on
/// `serving`, the executor serving now, as `/graphql` does: a type the
/// subscriber is not shown is unknown to it. A host that installs no executor
/// passes `None`, and the types resolve against every type `schema` declares. With
/// neither, § 5.8.2 — the only rule of the three that needs a schema — is skipped,
/// and the other two still run. `suggestions` is the manager's
/// switch: off, a refusal carries no "Did you mean" hint.
///
/// # Errors
///
/// [`SubscriptionDocumentError::Validation`] naming the offending variable.
pub(crate) fn validate_subscription_variables(
    parsed: &ParsedQuery,
    serving: Option<&fraiseql_core::runtime::Executor>,
    principal: Option<&SecurityContext>,
    schema: Option<&CompiledSchema>,
    suggestions: bool,
) -> Result<(), SubscriptionDocumentError> {
    use fraiseql_core::runtime::{
        collect_variable_references, validate_variable_types, validate_variable_uses,
        validate_variables_used,
    };

    let fail = |e: fraiseql_core::error::FraiseQLError| {
        SubscriptionDocumentError::Validation(e.to_string())
    };

    let operation_name = parsed.operation_name.as_deref();
    let defined: Vec<String> = parsed.variables.iter().map(|v| v.name.clone()).collect();
    let referenced = collect_variable_references(parsed).map_err(fail)?;

    validate_variable_uses(operation_name, &defined, &referenced, suggestions).map_err(fail)?;
    match (serving, schema) {
        (Some(serving), _) => serving
            .validate_variable_types_for(principal, operation_name, &parsed.variables, suggestions)
            .map_err(fail)?,
        (None, Some(schema)) => {
            validate_variable_types(schema, schema, operation_name, &parsed.variables, suggestions)
                .map_err(fail)?;
        },
        (None, None) => {},
    }
    validate_variables_used(operation_name, &defined, &referenced).map_err(fail)?;

    Ok(())
}

/// Validate a subscription document as `/graphql` validates one before it runs: every
/// fragment's type condition names a type that can apply where it stands (§ 5.5.1.2,
/// § 5.5.2.3) and each response key's fields can merge into one (§ 5.3.2), then its
/// variables ([`validate_subscription_variables`]), in the order `/graphql` checks them.
///
/// A fragment's type resolves against the schema `principal` may see on `serving`, as on
/// `/graphql`. A host that installs no executor passes `None`, and it resolves against
/// every type `schema` declares. With neither, there is no type to hold a fragment
/// against, and only the variable rules that need no schema run.
///
/// # Errors
///
/// [`SubscriptionDocumentError::Validation`] naming the fragment and its type, the
/// response key, or the variable.
pub(crate) fn validate_subscription_document(
    parsed: &ParsedQuery,
    serving: Option<&fraiseql_core::runtime::Executor>,
    principal: Option<&SecurityContext>,
    schema: Option<&CompiledSchema>,
    suggestions: bool,
) -> Result<(), SubscriptionDocumentError> {
    use fraiseql_core::graphql::{field_merging, fragment_conditions};

    let fail = |e: fraiseql_core::error::FraiseQLError| {
        SubscriptionDocumentError::Validation(e.to_string())
    };
    match (serving, schema) {
        (Some(serving), _) => serving.check_fragment_conditions(parsed, principal).map_err(fail)?,
        (None, Some(schema)) => {
            let (roots, fragments, kind) =
                (&parsed.selections, &parsed.fragments, &parsed.operation_type);
            fragment_conditions::check(roots, fragments, kind, schema, schema)
                .and_then(|()| field_merging::check(roots, fragments, kind, schema))
                .map_err(fail)?;
        },
        (None, None) => {},
    }
    validate_subscription_variables(parsed, serving, principal, schema, suggestions)
}

#[cfg(test)]
mod tests;
