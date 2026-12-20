//! Authentication middleware.
//!
//! Provides bearer token authentication for protected endpoints.

use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    body::Body,
    extract::State,
    http::{Request, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use dashmap::DashMap;
use subtle::ConstantTimeEq as _;

use crate::{
    admission::{audit, credential::Authorization},
    api::admin_principal::ForeignTenant,
};

/// Window length (in seconds) for the admin brute-force rate limiter.
const ADMIN_AUTH_WINDOW_SECS: u64 = 60;

/// Per-IP failure record for the admin brute-force guard.
#[derive(Clone)]
struct FailureRecord {
    count:        u32,
    window_start: u64,
}

/// Count `refused` as one `admin` refusal when it is `true`.
fn counted(refused: bool) -> bool {
    if refused {
        crate::middleware::rate_limit::record_rejected(
            crate::middleware::rate_limit::RejectedScope::Admin,
        );
    }
    refused
}

/// Per-IP sliding-window counter for failed bearer token attempts.
///
/// Shared inside `BearerAuthState` via an `Arc`-wrapped `DashMap` so that
/// the state can be `Clone`d cheaply across requests.
///
/// A successful authentication leaves the record alone: a failure ages out with
/// its window and nothing else. One limiter counts failures against every admin
/// credential, the platform token and lower ones alike, so a success with a lower
/// credential must not give back the failures spent against the platform token.
#[derive(Clone)]
pub(crate) struct FailureLimiter {
    records:      Arc<DashMap<String, FailureRecord>>,
    max_failures: u32,
}

impl FailureLimiter {
    /// The window length, exposed so tests age records by a real multiple of it.
    #[cfg(test)]
    pub(super) const WINDOW_SECS: u64 = ADMIN_AUTH_WINDOW_SECS;

    pub(crate) fn new(max_failures: u32) -> Self {
        Self {
            records: Arc::new(DashMap::new()),
            max_failures,
        }
    }

    fn now_secs() -> u64 {
        SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
    }

    /// Drop records whose window expired long enough ago to be irrelevant.
    ///
    /// The map is keyed by client IP and only ever had entries removed on a
    /// *successful* auth, so a stream of failed attempts from changing source
    /// addresses grew it without bound — a slow memory leak reachable by any
    /// unauthenticated caller (#731). Sweeping is amortised: it runs on insert,
    /// and only once the map is large enough for the scan to be worth it.
    pub(super) fn evict_expired(&self, now: u64) {
        /// Only sweep once the map is big enough that a scan is worth its cost.
        const EVICTION_THRESHOLD: usize = 1024;
        /// Keep an expired window around for one further window, so a burst that
        /// straddles the boundary is still counted against the same IP.
        const RETENTION_WINDOWS: u64 = 2;

        if self.records.len() < EVICTION_THRESHOLD {
            return;
        }
        let cutoff = ADMIN_AUTH_WINDOW_SECS * RETENTION_WINDOWS;
        self.records
            .retain(|_, record| now.saturating_sub(record.window_start) < cutoff);
    }

    /// Record a failed attempt and return `true` if the IP is now rate-limited.
    ///
    /// A `true` answer refuses the request, and is counted as an `admin` refusal in
    /// `fraiseql_rate_limit_rejected_total`.
    pub(crate) fn record_failure(&self, ip: &str) -> bool {
        counted(self.spend(ip))
    }

    fn spend(&self, ip: &str) -> bool {
        let now = Self::now_secs();
        // Before inserting a potentially new key, drop the dead ones.
        self.evict_expired(now);
        let mut entry = self.records.entry(ip.to_string()).or_insert_with(|| FailureRecord {
            count:        0,
            window_start: now,
        });

        if now >= entry.window_start + ADMIN_AUTH_WINDOW_SECS {
            // Window expired — start fresh
            entry.count = 1;
            entry.window_start = now;
            false
        } else {
            entry.count = entry.count.saturating_add(1);
            entry.count >= self.max_failures
        }
    }

    /// Return `true` if the IP is already rate-limited (without recording a new failure).
    ///
    /// A `true` answer is counted as an `admin` refusal, so call it only to refuse a
    /// request.
    pub(crate) fn is_blocked(&self, ip: &str) -> bool {
        counted(self.blocked(ip))
    }

    fn blocked(&self, ip: &str) -> bool {
        let now = Self::now_secs();
        if let Some(entry) = self.records.get(ip) {
            if now < entry.window_start + ADMIN_AUTH_WINDOW_SECS {
                return entry.count >= self.max_failures;
            }
        }
        false
    }

    /// Return the current failure count for an IP (used in tests).
    #[cfg(test)]
    pub(crate) fn failure_count(&self, ip: &str) -> u32 {
        self.records.get(ip).map_or(0, |e| e.count)
    }

    /// Number of per-IP records held (used in tests to pin eviction).
    #[cfg(test)]
    pub(super) fn record_count(&self) -> usize {
        self.records.len()
    }

    /// Record a failure with an explicit clock reading (used in tests to age
    /// records without sleeping).
    #[cfg(test)]
    pub(super) fn record_failure_at(&self, ip: &str, now: u64) {
        self.records.insert(
            ip.to_string(),
            FailureRecord {
                count:        1,
                window_start: now,
            },
        );
    }
}

/// Shared state for bearer token authentication.
#[derive(Clone)]
pub struct BearerAuthState {
    /// Expected bearer token.
    pub token:       Arc<String>,
    /// Per-IP brute-force guard.
    failure_limiter: FailureLimiter,
}

impl BearerAuthState {
    /// Create new bearer auth state with the default max-failures limit (10).
    #[must_use]
    pub fn new(token: String) -> Self {
        Self::with_max_failures(token, 10)
    }

    /// Create new bearer auth state with a custom max-failures limit.
    ///
    /// After `max_failures` failed attempts from the same IP within a 60-second
    /// window, further requests receive **429 Too Many Requests**.
    #[must_use]
    pub fn with_max_failures(token: String, max_failures: u32) -> Self {
        Self::with_limiter(token, FailureLimiter::new(max_failures))
    }

    /// Bearer auth state drawing on `failure_limiter`, a budget it may share with other
    /// routers checking the same client (#1760).
    pub(crate) fn with_limiter(token: String, failure_limiter: FailureLimiter) -> Self {
        Self {
            token: Arc::new(token),
            failure_limiter,
        }
    }
}

/// Bearer token authentication middleware.
///
/// Validates that requests include a valid `Authorization: Bearer <token>` header.
///
/// # Response
///
/// - **401 Unauthorized**: Missing or malformed Authorization header
/// - **403 Forbidden**: Invalid token
///
/// # Example
///
/// ```text
/// // Requires: running Axum application with a route handler.
/// use axum::{Router, middleware};
/// use fraiseql_server::middleware::{bearer_auth_middleware, BearerAuthState};
///
/// let auth_state = BearerAuthState::new("my-secret-token".to_string());
///
/// let app = Router::new()
///     .route("/protected", get(handler))
///     .layer(middleware::from_fn_with_state(auth_state, bearer_auth_middleware));
/// ```
pub async fn bearer_auth_middleware(
    State(auth_state): State<BearerAuthState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    // Derive the peer key for the brute-force limiter from the validated transport peer
    // only. ConnectInfo is the real socket address (present in the shipped binary, which
    // starts with `into_make_service_with_connect_info`). We deliberately do NOT fall back
    // to `X-Forwarded-For`: that header is attacker-controlled, so keying on it would let a
    // caller rotate it to mint a fresh failure budget per value, defeating the limiter
    // (M-xff-limiter). When ConnectInfo is absent (some library embeddings), all callers
    // share the single `unknown` bucket — fail-closed (more restrictive), not bypassable.
    use std::net::SocketAddr;

    use axum::extract::ConnectInfo;
    let peer_key = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map_or_else(|| "unknown".to_string(), |ci| ci.0.ip().to_string());

    // Reject immediately if already rate-limited (avoids any header work).
    if auth_state.failure_limiter.is_blocked(&peer_key) {
        return (StatusCode::TOO_MANY_REQUESTS, "Too many failed auth attempts").into_response();
    }

    // Extract Authorization header
    match crate::admission::credential::authorization(request.headers()) {
        Authorization::Absent => {
            record_admin(audit::Kind::AuthFailure, MISSING, &peer_key);
            return (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Bearer")],
                "Missing Authorization header",
            )
                .into_response();
        },
        Authorization::Malformed(_) => {
            record_admin(audit::Kind::AuthFailure, MALFORMED, &peer_key);
            return (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Bearer")],
                "Invalid Authorization header format. Expected: Bearer <token>",
            )
                .into_response();
        },
        Authorization::Bearer(token) => {
            // Constant-time comparison to prevent timing attacks
            if !constant_time_compare(token, &auth_state.token) {
                record_admin(audit::Kind::AuthFailure, INVALID, &peer_key);
                // Record failure; return 429 once the limit is crossed.
                if auth_state.failure_limiter.record_failure(&peer_key) {
                    return (StatusCode::TOO_MANY_REQUESTS, "Too many failed auth attempts")
                        .into_response();
                }
                return (StatusCode::FORBIDDEN, "Invalid token").into_response();
            }
        },
    }

    // Token is valid, proceed with request
    next.run(request).await
}

/// State for [`admin_principal_middleware`] (#1089).
#[derive(Clone)]
pub struct AdminPrincipalState {
    /// The deployment `admin_token`, which authenticates as the platform.
    platform_token:  Arc<String>,
    /// Tenant admin credentials. `None` when the deployment has no database pool, in which
    /// case only the platform token authenticates.
    tokens:          Option<Arc<crate::api::admin_principal::PgAdminTokenStore>>,
    /// Per-IP brute-force guard, as for the bearer gate.
    failure_limiter: FailureLimiter,
}

impl AdminPrincipalState {
    /// Accept the platform token and, when `tokens` is set, tenant admin tokens.
    #[must_use]
    pub fn new(
        platform_token: String,
        tokens: Option<Arc<crate::api::admin_principal::PgAdminTokenStore>>,
        max_failures: u32,
    ) -> Self {
        Self::with_limiter(platform_token, tokens, FailureLimiter::new(max_failures))
    }

    /// As [`new`](Self::new), drawing on `failure_limiter`, a budget it may share with
    /// other routers checking the same client (#1760).
    pub(crate) fn with_limiter(
        platform_token: String,
        tokens: Option<Arc<crate::api::admin_principal::PgAdminTokenStore>>,
        failure_limiter: FailureLimiter,
    ) -> Self {
        Self {
            platform_token: Arc::new(platform_token),
            tokens,
            failure_limiter,
        }
    }
}

/// Admin authentication for routers that accept tenant administrators (#1089).
///
/// Accepts the deployment `admin_token`, which authenticates as
/// [`AdminPrincipal::Platform`](crate::api::admin_principal::AdminPrincipal::Platform), or a
/// tenant admin token, which authenticates as
/// [`AdminPrincipal::Tenant`](crate::api::admin_principal::AdminPrincipal::Tenant). Inserts the
/// principal as a request extension. Status codes and the brute-force limiter match
/// [`bearer_auth_middleware`]: 401 missing or malformed, 403 unknown, 429 throttled, and 503
/// if the credential store cannot be read, so a store outage fails closed.
pub async fn admin_principal_middleware(
    State(state): State<AdminPrincipalState>,
    mut request: Request<Body>,
    next: Next,
) -> Response {
    use std::net::SocketAddr;

    use axum::extract::ConnectInfo;

    use crate::api::admin_principal::AdminPrincipal;

    // Same peer keying as the bearer gate: the transport peer only, never X-Forwarded-For.
    let peer_key = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map_or_else(|| "unknown".to_string(), |ci| ci.0.ip().to_string());
    if state.failure_limiter.is_blocked(&peer_key) {
        return (StatusCode::TOO_MANY_REQUESTS, "Too many failed auth attempts").into_response();
    }

    let token = match crate::admission::credential::authorization(request.headers()) {
        Authorization::Bearer(token) => token,
        Authorization::Absent => {
            record_admin(audit::Kind::AuthFailure, MISSING, &peer_key);
            return (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Bearer")],
                "Missing Authorization header",
            )
                .into_response();
        },
        Authorization::Malformed(_) => {
            record_admin(audit::Kind::AuthFailure, MALFORMED, &peer_key);
            return (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Bearer")],
                "Invalid Authorization header format. Expected: Bearer <token>",
            )
                .into_response();
        },
    };

    let principal = if constant_time_compare(token, &state.platform_token) {
        Some(AdminPrincipal::Platform)
    } else if let Some(tokens) = state.tokens.as_ref() {
        match tokens.authenticate(token).await {
            Ok(tenant) => tenant.map(AdminPrincipal::Tenant),
            Err(e) => {
                tracing::error!(error = %e, "tenant admin credential lookup failed");
                record_admin(audit::Kind::AdmissionRefused, STORE_UNAVAILABLE, &peer_key);
                // The token is not the platform's and could not be checked: a failure, so
                // an unavailable store does not suspend the budget.
                let spent = state.failure_limiter.record_failure(&peer_key);
                if spent {
                    return (StatusCode::TOO_MANY_REQUESTS, "Too many failed auth attempts")
                        .into_response();
                }
                return (StatusCode::SERVICE_UNAVAILABLE, "Admin credential store unavailable")
                    .into_response();
            },
        }
    } else {
        None
    };

    let Some(principal) = principal else {
        record_admin(audit::Kind::AuthFailure, INVALID, &peer_key);
        if state.failure_limiter.record_failure(&peer_key) {
            return (StatusCode::TOO_MANY_REQUESTS, "Too many failed auth attempts")
                .into_response();
        }
        return (StatusCode::FORBIDDEN, "Invalid token").into_response();
    };
    request.extensions_mut().insert(principal);
    let mut response = next.run(request).await;
    // A router refused a tenant the principal does not administer: recorded here, where the
    // transport peer is known, naming both tenants.
    if let Some(foreign) = response.extensions_mut().remove::<ForeignTenant>() {
        let origin = audit::Origin::new(peer_key, None).bound_to(foreign.own.to_string());
        let named = foreign.named.to_string();
        audit::record(
            audit::Kind::AdmissionRefused,
            "a tenant this credential does not administer",
            &origin,
            "admin_scope",
            Some(&named),
        );
    }
    response
}

/// The record of an admin request with no `Authorization` header.
const MISSING: &str = "Missing Authorization header";
/// The record of an admin `Authorization` header that is not a bearer credential.
const MALFORMED: &str = "Invalid Authorization header format";
/// The record of an admin bearer token that authenticates no one.
const INVALID: &str = "Invalid token";
/// The record of an admin token that could not be checked: the credential store did not
/// answer.
const STORE_UNAVAILABLE: &str = "identity unavailable";

/// Record a refusal of an admin credential, classed `kind` and `reason`, from `peer_key`:
/// the transport peer the admin failure budget keys, never a forwarded address. Every
/// refused credential is recorded, also the one whose failure spends the budget and is
/// answered `429`.
fn record_admin(kind: audit::Kind, reason: &'static str, peer_key: &str) {
    audit::record(kind, reason, &audit::Origin::new(peer_key.to_string(), None), STEP, None);
}

/// The step an admin credential refusal is recorded at.
const STEP: &str = "admin_authenticate";

/// Constant-time string comparison to prevent timing attacks.
///
/// Uses [`subtle::ConstantTimeEq`] to compare the byte representations of
/// both strings, preventing the compiler from optimising the comparison into
/// an early-exit branch that would leak information about where the strings
/// differ (timing oracle, RFC 6749 §10.12).
///
/// Strings of different lengths return `false` without inspecting bytes;
/// token lengths are considered non-secret (administrators choose them).
pub(crate) fn constant_time_compare(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

/// Which admin credential authenticated a request to the SQL console (#962).
///
/// Every other admin route is on one of two routers, each authenticated by one
/// token, so "which token" is answered by which router matched. The console is a
/// single route that both tokens may reach and that must behave *differently* for
/// each, so the answer has to travel from the middleware to the handler. It does
/// so as a request extension the middleware inserts and nothing else constructs
/// — a client cannot supply it, because it is a Rust type and not a header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminPrivilege {
    /// Authenticated by `admin_readonly_token`. The transaction runs `READ ONLY`.
    ReadOnly,
    /// Authenticated by `admin_token`. Writes are permitted; committing is still
    /// opt-in per request.
    ReadWrite,
}

/// What [`admin_dual_auth_middleware`] establishes about a request.
///
/// Inserted as a request extension on success and constructed nowhere else, so a
/// handler reading it is reading the middleware's conclusion rather than
/// re-deriving one. The peer address travels with the privilege because the
/// middleware has already resolved it (from `ConnectInfo`, never from
/// `X-Forwarded-For`), and both belong in the same audit record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminCaller {
    /// Which admin credential authenticated.
    pub privilege: AdminPrivilege,
    /// The transport peer's IP, or `"unknown"` when there is no `ConnectInfo`.
    pub peer_ip:   String,
}

/// Shared state for the dual-token admin authentication used by the SQL console.
///
/// Holds both tokens and **one** failure limiter, deliberately: the limiter
/// counts failed attempts per peer, and two limiters would let a caller spend a
/// fresh budget by guessing against each token in turn.
#[derive(Clone)]
pub struct AdminDualAuthState {
    write_token:     Arc<String>,
    readonly_token:  Option<Arc<String>>,
    failure_limiter: FailureLimiter,
}

impl AdminDualAuthState {
    /// Build the state from the two configured tokens.
    ///
    /// `readonly_token` is `None` in single-token mode, where `admin_token`
    /// grants everything — the console then has no read-only credential at all,
    /// which is the honest reading of "one token, all operations" and matches how
    /// the rest of the admin API already behaves.
    #[must_use]
    pub fn new(write_token: String, readonly_token: Option<String>, max_failures: u32) -> Self {
        Self::with_limiter(write_token, readonly_token, FailureLimiter::new(max_failures))
    }

    /// As [`new`](Self::new), drawing on `failure_limiter`, a budget it may share with
    /// other routers checking the same client (#1760).
    pub(crate) fn with_limiter(
        write_token: String,
        readonly_token: Option<String>,
        failure_limiter: FailureLimiter,
    ) -> Self {
        Self {
            write_token: Arc::new(write_token),
            readonly_token: readonly_token.map(Arc::new),
            failure_limiter,
        }
    }

    /// Classify a presented token.
    ///
    /// Both comparisons always run: returning early on the write-token match
    /// would make the response time depend on which token was presented, and the
    /// whole point of [`constant_time_compare`] is that it does not.
    fn classify(&self, presented: &str) -> Option<AdminPrivilege> {
        let is_write = constant_time_compare(presented, &self.write_token);
        let is_readonly = self
            .readonly_token
            .as_ref()
            .is_some_and(|t| constant_time_compare(presented, t));
        match (is_write, is_readonly) {
            (true, _) => Some(AdminPrivilege::ReadWrite),
            (false, true) => Some(AdminPrivilege::ReadOnly),
            (false, false) => None,
        }
    }
}

/// Bearer authentication that reports *which* admin token authenticated (#962).
///
/// Same refusals and the same per-peer brute-force guard as
/// [`bearer_auth_middleware`]; the difference is that a success inserts an
/// [`AdminPrivilege`] into the request extensions instead of discarding the
/// distinction. Used only by the SQL console, whose behaviour depends on it.
///
/// # Response
///
/// - **401 Unauthorized**: missing or malformed `Authorization` header
/// - **403 Forbidden**: the token matches neither admin credential
/// - **429 Too Many Requests**: too many failures from this peer
pub async fn admin_dual_auth_middleware(
    State(auth_state): State<AdminDualAuthState>,
    mut request: Request<Body>,
    next: Next,
) -> Response {
    use std::net::SocketAddr;

    use axum::extract::ConnectInfo;

    // Keyed on the transport peer only, never on `X-Forwarded-For` — see
    // `bearer_auth_middleware` for why (M-xff-limiter).
    let peer_key = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map_or_else(|| "unknown".to_string(), |ci| ci.0.ip().to_string());

    if auth_state.failure_limiter.is_blocked(&peer_key) {
        return (StatusCode::TOO_MANY_REQUESTS, "Too many failed auth attempts").into_response();
    }

    let token = match crate::admission::credential::authorization(request.headers()) {
        Authorization::Bearer(token) => token,
        Authorization::Absent => {
            record_admin(audit::Kind::AuthFailure, MISSING, &peer_key);
            return (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Bearer")],
                "Missing Authorization header",
            )
                .into_response();
        },
        Authorization::Malformed(_) => {
            record_admin(audit::Kind::AuthFailure, MALFORMED, &peer_key);
            return (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Bearer")],
                "Invalid Authorization header format. Expected: Bearer <token>",
            )
                .into_response();
        },
    };

    let Some(privilege) = auth_state.classify(token) else {
        record_admin(audit::Kind::AuthFailure, INVALID, &peer_key);
        if auth_state.failure_limiter.record_failure(&peer_key) {
            return (StatusCode::TOO_MANY_REQUESTS, "Too many failed auth attempts")
                .into_response();
        }
        return (StatusCode::FORBIDDEN, "Invalid token").into_response();
    };

    request.extensions_mut().insert(AdminCaller {
        privilege,
        peer_ip: peer_key,
    });
    next.run(request).await
}

#[cfg(test)]
#[path = "auth_xff_tests.rs"]
mod xff_tests;

#[cfg(test)]
#[path = "auth_shared_limiter_tests.rs"]
mod shared_limiter_tests;

#[cfg(test)]
#[path = "auth_failure_budget_tests.rs"]
mod failure_budget_tests;

#[cfg(all(test, feature = "auth"))]
#[path = "auth_audit_tests.rs"]
mod audit_tests;
