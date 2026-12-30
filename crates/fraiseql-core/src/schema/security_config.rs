//! Security configuration types for compiled schemas.
//!
//! Contains role definitions, scope types, and injected parameter sources
//! that are compiled from `fraiseql.toml` into `schema.compiled.json`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::domain_types::{RoleName, Scope};

#[cfg(test)]
mod tests;

/// Source from which an injected SQL parameter is resolved at runtime.
///
/// Injected parameters are not exposed in the GraphQL schema. They are
/// silently added to SQL queries and function calls, resolved from the
/// authenticated request context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", content = "claim", rename_all = "snake_case")]
#[non_exhaustive]
pub enum InjectedParamSource {
    /// Extract a value from the JWT claims, through
    /// [`SecurityContext::jwt_claim`](crate::security::SecurityContext::jwt_claim): the
    /// claim as the token carried it. A claim the token does not carry is an error;
    /// no other claim and no derived value stands in for it (#1388).
    Jwt(String),
    /// A JWT claim the token may lack (#1418): `NULL` when it is absent, so one
    /// mutation serves a direct token and a delegated one (an RFC 8693 `act` claim).
    ///
    /// Valid only as a **mutation function argument**. On a query, or a type's
    /// `inject_params`, an inject param is a row filter, and an absent claim must not
    /// become one: the compiler refuses it there and the runtime refuses it too. The
    /// tenant claim is never optional.
    JwtOptional(String),
    /// Extract a DB-resolved enriched-identity field, read from the reserved
    /// `fraiseql.enriched.*` attribute namespace (#539).
    ///
    /// Unlike [`InjectedParamSource::Jwt`], there is **no** fallback to a raw
    /// claim or a well-known field: the namespace is forge-proof and a missing
    /// enriched field is a hard error, so a raw claim of the same name can never
    /// impersonate a DB-derived identity parameter. The wrapped value is the
    /// enriched field name, without the `fraiseql.enriched.` prefix.
    Enrichment(String),
}

/// Role definition for field-level RBAC.
///
/// Defines which GraphQL scopes a role grants access to.
/// Used by the runtime to determine which fields a user can access
/// based on their assigned roles.
///
/// # Example
///
/// ```json
/// {
///   "name": "admin",
///   "description": "Administrator with all scopes",
///   "scopes": ["admin:*"]
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleDefinition {
    /// Role name (e.g., "admin", "user", "viewer").
    pub name: RoleName,

    /// Optional role description for documentation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    /// List of scopes this role grants access to.
    /// Scopes follow the format: `action:resource` (e.g., "read:User.email", "admin:*")
    pub scopes: Vec<Scope>,
}

impl RoleDefinition {
    /// Create a new role definition.
    #[must_use]
    pub fn new(name: impl Into<String>, scopes: Vec<String>) -> Self {
        Self {
            name:        RoleName::new(name),
            description: None,
            scopes:      scopes.into_iter().map(Scope::new).collect(),
        }
    }

    /// Add a description to the role.
    #[must_use]
    pub fn with_description(mut self, description: String) -> Self {
        self.description = Some(description);
        self
    }

    /// Check if this role has a specific scope, by [`crate::security::scope_grants`].
    #[must_use]
    pub fn has_scope(&self, required_scope: &str) -> bool {
        self.scopes
            .iter()
            .any(|scope| crate::security::scope_grants(scope.as_str(), required_scope))
    }
}

/// Tenancy isolation mode for multi-tenant deployments.
///
/// Determines how tenant data is separated at the database level.
/// Configured via `[tenancy]` in `fraiseql.toml`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TenancyMode {
    /// Single-tenant deployment, no isolation machinery.
    #[default]
    None,

    /// Row-level isolation: shared tables with `@tenant_id` column injection.
    ///
    /// The compiler validates that all queries/mutations referencing
    /// `@tenant_id`-annotated types have `inject_params` wired correctly.
    /// At runtime, `InjectedParamSource::Jwt` resolves the tenant claim
    /// and injects a WHERE clause.
    Row,

    /// Schema-level isolation: per-tenant PostgreSQL schemas.
    ///
    /// Each tenant's connection pool is *established* with
    /// `search_path = tenant_{key},public` (lowered into the PostgreSQL startup
    /// `options` parameter), so every connection the pool opens carries it —
    /// including ones opened later to grow the pool and replacements created
    /// after a backend disconnects. `TenantExecutorFactory` provisions the
    /// schema via DDL at registration and verifies the isolation took before
    /// returning an executor.
    ///
    /// It is deliberately **not** a `SET search_path` statement: that is
    /// session-scoped, so it configures one pooled connection and leaves the
    /// rest resolving against `public` (#809).
    Schema,
}

impl std::fmt::Display for TenancyMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => write!(f, "none"),
            Self::Row => write!(f, "row"),
            Self::Schema => write!(f, "schema"),
        }
    }
}

/// Tenancy configuration for multi-tenant deployments.
///
/// Compiled from `[tenancy]` in `fraiseql.toml` into the
/// `security.tenancy` section of `schema.compiled.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TenancyConfig {
    /// Isolation strategy: `"none"`, `"row"`, or `"schema"`.
    #[serde(default)]
    pub mode: TenancyMode,

    /// JWT claim name that carries the tenant identifier.
    ///
    /// Defaults to `"tenant_id"`. The compiler writes it into row-mode
    /// `jwt:<tenant_claim>` injects, and the server derives
    /// `SecurityContext::tenant_id` — the key per-tenant dispatch, the default RLS
    /// policy and the caches scope by — from this claim of each validated token
    /// (#1388). Read once at boot: `security` is boot-frozen.
    #[serde(default = "default_tenant_claim")]
    pub tenant_claim: String,

    /// Types every tenant reads the same, under row isolation.
    ///
    /// Row isolation scopes a root by the `@tenant_id` field of the type it returns, so the
    /// compiler requires every type a root returns to carry one or to be listed here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_types: Vec<String>,
}

/// The JWT claim that names a request's tenant when `[tenancy]` does not
/// say otherwise.
pub const DEFAULT_TENANT_CLAIM: &str = "tenant_id";

fn default_tenant_claim() -> String {
    DEFAULT_TENANT_CLAIM.to_string()
}

impl Default for TenancyConfig {
    fn default() -> Self {
        Self {
            mode:         TenancyMode::None,
            tenant_claim: default_tenant_claim(),
            shared_types: Vec::new(),
        }
    }
}

/// Returns `true` when tenancy config equals the default (mode=none, `claim=tenant_id`).
///
/// Used by serde to skip serializing the tenancy field when it carries no information.
fn is_default_tenancy(t: &TenancyConfig) -> bool {
    *t == TenancyConfig::default()
}

/// Declaration that this deployment relies on database Row-Level Security.
///
/// Compiled from `[security.rls]` in `fraiseql.toml`. FraiseQL does not author RLS
/// policies — they live in the database, keyed on the session variables the runtime
/// sets from the request identity — so the compiled schema can only carry the
/// operator's *declaration* that they exist. The server turns that declaration into
/// a checkable claim: when a multi-tenant schema declares RLS, boot verifies against
/// the live catalog that policies really are in force, and refuses to start if they
/// are not (#762).
///
/// Before this section existed, [`CompiledSchema::has_rls_configured`] counted
/// `security.additional["policies"]` — a key #612 made a hard compile error — so it
/// answered `false` for every schema any supported workflow could produce, and the
/// gates that depend on it were inert (#758).
///
/// [`CompiledSchema::has_rls_configured`]: crate::schema::CompiledSchema::has_rls_configured
// Deliberately not `Copy`: the serde `skip_serializing_if` predicate must take a
// reference, and a config struct that gains a second field would lose `Copy` anyway.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct RlsConfig {
    /// Whether database Row-Level Security is relied upon for data isolation.
    pub enabled: bool,
}

/// Returns `true` when the RLS declaration carries no information.
fn is_default_rls(r: &RlsConfig) -> bool {
    *r == RlsConfig::default()
}

/// Security configuration from fraiseql.toml.
///
/// Contains role definitions and other security-related settings
/// that are compiled into schema.compiled.json.
///
/// `deny_unknown_fields`: this object is the seam seven security subsystems are
/// configured through, and it used to carry a `#[serde(flatten)]` catch-all that
/// seven string lookups read — so `rate_limitting` or `token_revokation` in a
/// compiled schema landed in the catch-all, the lookup missed, and the subsystem
/// came up silently unconfigured (#977). A typo'd key must fail the load, not
/// disable the subsystem it names (the compiled-schema seam rule).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecurityConfig {
    /// Role definitions mapping role names to their granted scopes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub role_definitions: Vec<RoleDefinition>,

    /// Default role when none is specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_role: Option<String>,

    /// Whether this schema serves multiple tenants with data isolation via RLS.
    ///
    /// Declared as `[security] multi_tenant = true`. A non-`none`
    /// [`tenancy.mode`](TenancyConfig::mode) implies it, so this flag is only needed
    /// by deployments that separate tenants without FraiseQL's own tenancy
    /// machinery — read [`CompiledSchema::is_multi_tenant`], never this field, when
    /// asking whether a deployment is multi-tenant.
    ///
    /// [`CompiledSchema::is_multi_tenant`]: crate::schema::CompiledSchema::is_multi_tenant
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub multi_tenant: bool,

    /// Declaration that database Row-Level Security isolates this schema's data.
    ///
    /// Compiled from `[security.rls]`. Consumed by the boot gate: a multi-tenant
    /// schema with caching enabled and no RLS declaration refuses to start, and one
    /// that *does* declare RLS has the declaration verified against the live
    /// database catalog.
    #[serde(default, skip_serializing_if = "is_default_rls")]
    pub rls: RlsConfig,

    /// Tenancy isolation configuration for multi-tenant deployments.
    ///
    /// When present and `mode != "none"`, the runtime enforces tenant isolation
    /// at the database level (row-based or schema-based).
    #[serde(default, skip_serializing_if = "is_default_tenancy")]
    pub tenancy: TenancyConfig,

    /// Operation cost budgets (#379), compiled from `[security.cost_budget]`.
    ///
    /// `per_request_max` is enforced by the **executor** (every transport that
    /// executes a GraphQL document), not only by the HTTP handler; the
    /// per-tenant default seeds the tenant registry's rolling windows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_budget: Option<CostBudgetConfig>,

    /// Default authorization policy applied when an operation names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_policy: Option<String>,

    /// Custom authorization rules, compiled from `[[security.rules]]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<super::config_types::AuthorizationRule>,

    /// Authorization policies (RBAC/ABAC), compiled from `[[security.policies]]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub policies: Vec<super::config_types::AuthorizationPolicy>,

    /// Field-level authorization rules, compiled from `[[security.field_auth]]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub field_auth: Vec<super::config_types::FieldAuthRule>,

    /// Enterprise security flags, compiled from `[security.enterprise]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enterprise: Option<super::config_types::EnterpriseSecurityConfig>,

    /// Error sanitization, compiled from `[security.error_sanitization]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_sanitization: Option<ErrorSanitizationConfig>,

    /// Rate limiting, compiled from `[security.rate_limiting]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limiting: Option<RateLimitingSecurityConfig>,

    /// OAuth state / PKCE blob encryption, compiled from
    /// `[security.state_encryption]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_encryption: Option<StateEncryptionConfig>,

    /// PKCE for OAuth Authorization Code flows, compiled from `[security.pkce]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pkce: Option<PkceSecurityConfig>,

    /// API key authentication, compiled from `[security.api_keys]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_keys: Option<ApiKeySecurityConfig>,

    /// Token revocation, compiled from `[security.token_revocation]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_revocation: Option<TokenRevocationSecurityConfig>,

    /// Trusted documents / persisted-query allowlist, compiled from
    /// `[security.trusted_documents]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trusted_documents: Option<TrustedDocumentsConfig>,

    /// Force persisted-operations-only enforcement (#379).
    ///
    /// When `true`, the runtime forces the trusted-document store into `strict`
    /// mode regardless of `trusted_documents.mode`. Requires a configured
    /// trusted-documents manifest to have any effect.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub persisted_queries_only: bool,

    /// Machine service accounts, keyed by account name (`security.service_accounts`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_accounts: Option<BTreeMap<String, ServiceAccountConfig>>,
}

/// Controls how much error detail is exposed to API clients.
///
/// When enabled, internal error messages, SQL, and stack traces are stripped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct ErrorSanitizationConfig {
    /// Enable error sanitization (default: true).
    ///
    /// A table written to tune the sanitizer keeps it on: with a default of `false`, a
    /// section that set only `custom_error_message` switched sanitization off. A section
    /// left out is not this default; the server decides it at boot.
    pub enabled:                  bool,
    /// Replace raw database error messages with a generic message (default: true).
    pub sanitize_database_errors: bool,
    /// Replacement message shown to clients when an internal error is sanitized.
    pub custom_error_message:     Option<String>,
}

impl Default for ErrorSanitizationConfig {
    fn default() -> Self {
        Self {
            enabled:                  true,
            sanitize_database_errors: true,
            custom_error_message:     None,
        }
    }
}

/// Default per-map bucket ceiling: ~20 `MiB` of tracking state at ~200 bytes a bucket.
///
/// Named rather than inlined because the server's `RateLimitConfig` must agree with it —
/// the two defaults living in two files with different values is what #977 fixed for the
/// rest of this section.
pub const DEFAULT_RATE_LIMIT_MAX_BUCKETS: usize = 100_000;

/// Per-endpoint and global rate limiting configuration for `[security.rate_limiting]`.
///
/// The single shape for this section: the CLI authors it from TOML and the
/// server consumes it from the compiled schema, so the two cannot drift (before
/// #977 each side kept its own copy — with different defaults).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct RateLimitingSecurityConfig {
    /// Enable the global limit (default: true, when the table is written).
    pub enabled: bool,
    /// Global request rate cap (requests per second, per client address).
    ///
    /// A request without a verified user is charged here: on Arrow Flight, the handshake
    /// and every call without a session.
    pub requests_per_second: u32,
    /// Burst allowance above the steady-state rate.
    pub burst_size: u32,
    /// Auth initiation endpoint — max requests per window.
    pub auth_start_max_requests: u32,
    /// Auth initiation window in seconds.
    pub auth_start_window_secs: u64,
    /// OAuth callback endpoint — max requests per window.
    pub auth_callback_max_requests: u32,
    /// OAuth callback window in seconds.
    pub auth_callback_window_secs: u64,
    /// Token refresh endpoint — max requests per window.
    pub auth_refresh_max_requests: u32,
    /// Token refresh window in seconds.
    pub auth_refresh_window_secs: u64,
    /// Logout endpoint — max requests per window (#893).
    pub auth_logout_max_requests: u32,
    /// Logout window in seconds.
    pub auth_logout_window_secs: u64,
    /// `OTP` send endpoint (`/auth/v1/otp`) — max requests per window, per client.
    ///
    /// Each request mails a code through the operator's account, so this bounds how many
    /// addresses one client can mail; the store's per-address cap cannot.
    pub auth_otp_send_max_requests: u32,
    /// `OTP` send window in seconds.
    pub auth_otp_send_window_secs: u64,
    /// `OTP` verify endpoint (`/auth/v1/verify`) — max requests per window, per client.
    /// Bounds guessing spread across many addresses.
    pub auth_otp_verify_max_requests: u32,
    /// `OTP` verify window in seconds.
    pub auth_otp_verify_window_secs: u64,
    /// Each local-password endpoint (`/auth/v1/password/{signup,login,reset,reset/confirm}`)
    /// — max requests per window, per client and per endpoint.
    pub auth_password_max_requests: u32,
    /// Local-password window in seconds.
    pub auth_password_window_secs: u64,
    /// Anonymous signup (`/auth/v1/signup`) — max requests per window, per client. Each
    /// request mints a guest account and a session with no credential to check.
    pub auth_anonymous_signup_max_requests: u32,
    /// Anonymous signup window in seconds.
    pub auth_anonymous_signup_window_secs: u64,
    /// MFA verification (`/auth/v1/mfa/verify`) — max attempts per window, per client.
    ///
    /// Enforced by the MFA route itself, so `auth_rules_enabled = false` does not switch
    /// it off.
    pub auth_mfa_verify_max_requests: u32,
    /// MFA verification window in seconds.
    pub auth_mfa_verify_window_secs: u64,
    /// GraphQL requests that fail validation — max per window, per client. Over the budget,
    /// a client's requests are refused as rate-limited until the window passes.
    ///
    /// Counted by the GraphQL handler of a server built with `auth`, whether or not the
    /// global limit (`enabled`) or the auth endpoint rules (`auth_rules_enabled`) are on.
    pub graphql_validation_error_max_requests: u32,
    /// GraphQL validation-error window in seconds.
    pub graphql_validation_error_window_secs: u64,
    /// Apply the per-client rules on the auth endpoints.
    ///
    /// On unless an operator writes `false`. The rules run whether or not the global
    /// limit (`enabled`) is on, and with no `[security.rate_limiting]` section at all: an
    /// absent section is not a decision to leave sign-in unthrottled.
    pub auth_rules_enabled: bool,
    /// Maximum failed first-factor login attempts before lockout.
    ///
    /// The off-the-shelf binary performs no first-factor login of its own, so it
    /// cannot enforce this; a value tuned away from the default is rejected at
    /// startup in production (#356) — see the server's `failed_login_lockout_check`.
    pub failed_login_max_attempts: u32,
    /// Lockout window in seconds after `failed_login_max_attempts` is exceeded.
    pub failed_login_lockout_secs: u64,
    /// Per-authenticated-user request rate in requests/second.
    /// Defaults to 10× `requests_per_second` if not set.
    ///
    /// A request with a verified user is charged here, and not also to its client address:
    /// on Arrow Flight, every session call. A user's budget is one budget across HTTP, gRPC
    /// and Flight.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requests_per_second_per_user: Option<u32>,
    /// Redis URL for distributed rate limiting.
    ///
    /// Optional: when unset, budgets are tracked in-memory, per process. When
    /// set, an unreachable Redis is a **boot error** in production (#770/#777
    /// class) — the server does not silently downgrade to per-process limits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redis_url: Option<String>,
    /// The environment variable holding the Redis URL, read by the server at startup.
    ///
    /// The compiled schema carries the variable's name, never its value; a URL holding a
    /// credential belongs here rather than in `redis_url`. At most one of the two is set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redis_url_env: Option<String>,
    /// Read the client address of a request from a trusted proxy from
    /// `X-Forwarded-For`. `X-Real-IP` is never read.
    ///
    /// Set to `true` only when FraiseQL is deployed behind a trusted reverse
    /// proxy that appends to that header. Enabling without a trusted proxy allows
    /// clients to spoof their IP address.
    ///
    /// Arrow Flight reads the client address by the same rule as HTTP and gRPC.
    pub trust_proxy_headers: bool,
    /// CIDR ranges trusted as proxy IPs (e.g. `["10.0.0.0/8"]`).
    ///
    /// When set and `trust_proxy_headers = true`, `X-Forwarded-For` is only
    /// honoured when the direct connection IP falls within one of these ranges.
    /// When omitted with `trust_proxy_headers = true`, all proxy IPs are trusted
    /// (less secure — the server emits a startup warning).
    ///
    /// The same ranges mark the deployment's own proxies inside `X-Forwarded-For`: the
    /// header is read from the right, and the client is the first entry outside them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trusted_proxy_cidrs: Option<Vec<String>>,
    /// Maximum tracked buckets per map — a **memory ceiling, not a security control**.
    ///
    /// The limiter keeps one token bucket per key in each of its maps (per-IP,
    /// per-user, per-path-and-IP, per-tenant). This caps how many it holds at once,
    /// at roughly 200 bytes each: the default 100 000 is about 20 `MiB` per map.
    ///
    /// Reaching the cap evicts the least-recently-used of a sample rather than
    /// refusing the newcomer (#1080/#1143), so setting it low degrades *accuracy* —
    /// a client whose bucket was evicted starts again with a full one — and never
    /// availability. It is a knob to size to the host, not to tune for protection.
    pub max_buckets: usize,
}

impl std::fmt::Debug for RateLimitingSecurityConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RateLimitingSecurityConfig")
            .field("enabled", &self.enabled)
            .field("requests_per_second", &self.requests_per_second)
            .field("burst_size", &self.burst_size)
            .field("auth_start_max_requests", &self.auth_start_max_requests)
            .field("auth_start_window_secs", &self.auth_start_window_secs)
            .field("auth_callback_max_requests", &self.auth_callback_max_requests)
            .field("auth_callback_window_secs", &self.auth_callback_window_secs)
            .field("auth_refresh_max_requests", &self.auth_refresh_max_requests)
            .field("auth_refresh_window_secs", &self.auth_refresh_window_secs)
            .field("auth_logout_max_requests", &self.auth_logout_max_requests)
            .field("auth_logout_window_secs", &self.auth_logout_window_secs)
            .field("auth_otp_send_max_requests", &self.auth_otp_send_max_requests)
            .field("auth_otp_send_window_secs", &self.auth_otp_send_window_secs)
            .field("auth_otp_verify_max_requests", &self.auth_otp_verify_max_requests)
            .field("auth_otp_verify_window_secs", &self.auth_otp_verify_window_secs)
            .field("auth_password_max_requests", &self.auth_password_max_requests)
            .field("auth_password_window_secs", &self.auth_password_window_secs)
            .field("auth_anonymous_signup_max_requests", &self.auth_anonymous_signup_max_requests)
            .field("auth_anonymous_signup_window_secs", &self.auth_anonymous_signup_window_secs)
            .field("auth_rules_enabled", &self.auth_rules_enabled)
            .field("failed_login_max_attempts", &self.failed_login_max_attempts)
            .field("failed_login_lockout_secs", &self.failed_login_lockout_secs)
            .field("requests_per_second_per_user", &self.requests_per_second_per_user)
            .field("redis_url", &self.redis_url.as_deref().map(fraiseql_guard::redact::Url))
            .field("trust_proxy_headers", &self.trust_proxy_headers)
            .field("trusted_proxy_cidrs", &self.trusted_proxy_cidrs)
            .field("max_buckets", &self.max_buckets)
            .field("auth_mfa_verify_max_requests", &self.auth_mfa_verify_max_requests)
            .field("auth_mfa_verify_window_secs", &self.auth_mfa_verify_window_secs)
            .field(
                "graphql_validation_error_max_requests",
                &self.graphql_validation_error_max_requests,
            )
            .field(
                "graphql_validation_error_window_secs",
                &self.graphql_validation_error_window_secs,
            )
            .field("redis_url_env", &self.redis_url_env)
            .finish()
    }
}

impl RateLimitingSecurityConfig {
    /// The defaults, as a constant so the CLI's own table can mirror them.
    ///
    /// The auth endpoint budgets are **per client address**, and they apply
    /// with no section written. One address can carry many people: an office or campus
    /// NAT, a mobile carrier's CGNAT, or every client at once behind a reverse proxy the
    /// operator has not declared in `trusted_proxy_cidrs`. So they are sized for a shared
    /// egress, not for one browser — about one sign-in start, callback, logout or password
    /// request every two seconds, one refresh a second, and two `OTP` mails a minute —
    /// and they still cap a single client far below what brute force or mail abuse needs.
    /// The per-address limits inside the stores are what protect one account.
    pub const DEFAULT: Self = Self {
        // A table written to tune the limit keeps it on: with `false` here, a section
        // that set only `requests_per_second` switched the global limit off. A section
        // left out is not this default (the server leaves the global limit off).
        enabled: true,
        requests_per_second: 100,
        requests_per_second_per_user: None,
        burst_size: 200,
        auth_start_max_requests: 30,
        auth_start_window_secs: 60,
        auth_callback_max_requests: 30,
        auth_callback_window_secs: 60,
        auth_refresh_max_requests: 300,
        auth_refresh_window_secs: 300,
        auth_logout_max_requests: 30,
        auth_logout_window_secs: 60,
        auth_otp_send_max_requests: 30,
        auth_otp_send_window_secs: 900,
        auth_otp_verify_max_requests: 60,
        auth_otp_verify_window_secs: 900,
        auth_password_max_requests: 30,
        auth_password_window_secs: 60,
        auth_anonymous_signup_max_requests: 30,
        auth_anonymous_signup_window_secs: 600,
        auth_mfa_verify_max_requests: 50,
        auth_mfa_verify_window_secs: 60,
        graphql_validation_error_max_requests: 100,
        graphql_validation_error_window_secs: 60,
        auth_rules_enabled: true,
        failed_login_max_attempts: 10,
        failed_login_lockout_secs: 900,
        redis_url: None,
        redis_url_env: None,
        trust_proxy_headers: false,
        trusted_proxy_cidrs: None,
        max_buckets: DEFAULT_RATE_LIMIT_MAX_BUCKETS,
    };
}

impl Default for RateLimitingSecurityConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// AEAD algorithm for OAuth state and PKCE state blobs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[non_exhaustive]
pub enum EncryptionAlgorithm {
    /// ChaCha20-Poly1305 (recommended — constant-time, software-friendly).
    #[default]
    #[serde(rename = "chacha20-poly1305")]
    Chacha20Poly1305,
    /// AES-256-GCM (hardware-accelerated on modern CPUs).
    #[serde(rename = "aes-256-gcm")]
    Aes256Gcm,
}

impl std::fmt::Display for EncryptionAlgorithm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Chacha20Poly1305 => f.write_str("chacha20-poly1305"),
            Self::Aes256Gcm => f.write_str("aes-256-gcm"),
        }
    }
}

/// Where the state-encryption key is sourced from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum KeySource {
    /// Read the key from an environment variable.
    #[default]
    Env,
}

/// AEAD encryption for the OAuth state parameter and PKCE code challenges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct StateEncryptionConfig {
    /// Enable state encryption.
    pub enabled:    bool,
    /// AEAD algorithm to use.
    pub algorithm:  EncryptionAlgorithm,
    /// Where to source the encryption key.
    pub key_source: KeySource,
    /// Environment variable holding the 32-byte hex-encoded key.
    pub key_env:    Option<String>,
}

impl Default for StateEncryptionConfig {
    fn default() -> Self {
        Self {
            enabled:    false,
            algorithm:  EncryptionAlgorithm::default(),
            key_source: KeySource::Env,
            key_env:    Some("STATE_ENCRYPTION_KEY".to_string()),
        }
    }
}

/// PKCE code challenge method.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[non_exhaustive]
pub enum CodeChallengeMethod {
    /// SHA-256 (required in production).
    #[default]
    #[serde(rename = "S256")]
    S256,
    /// Plain (spec-allowed but insecure — warns at runtime).
    #[serde(rename = "plain")]
    Plain,
}

impl CodeChallengeMethod {
    /// The method name as it appears on the wire (`S256` / `plain`).
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::S256 => "S256",
            Self::Plain => "plain",
        }
    }
}

/// PKCE (Proof Key for Code Exchange) configuration for `[security.pkce]`.
///
/// Requires `state_encryption` to be enabled for secure state storage.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct PkceSecurityConfig {
    /// Enable PKCE for OAuth Authorization Code flows.
    pub enabled:               bool,
    /// Code challenge method (`S256` recommended).
    pub code_challenge_method: CodeChallengeMethod,
    /// How long the PKCE state is valid before the auth flow expires (seconds).
    pub state_ttl_secs:        u64,
    /// Redis URL for distributed PKCE state storage across multiple replicas.
    ///
    /// Required for multi-replica deployments; without Redis, `/auth/start` and
    /// `/auth/callback` must hit the same replica. Requires the `redis-pkce`
    /// Cargo feature.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redis_url:             Option<String>,
    /// The environment variable holding the Redis URL, read by the server at startup.
    ///
    /// The compiled schema carries the variable's name, never its value; a URL holding a
    /// credential belongs here rather than in `redis_url`. At most one of the two is set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redis_url_env:         Option<String>,
}

impl std::fmt::Debug for PkceSecurityConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PkceSecurityConfig")
            .field("enabled", &self.enabled)
            .field("code_challenge_method", &self.code_challenge_method)
            .field("state_ttl_secs", &self.state_ttl_secs)
            .field("redis_url", &self.redis_url.as_deref().map(fraiseql_guard::redact::Url))
            .field("redis_url_env", &self.redis_url_env)
            .finish()
    }
}

impl Default for PkceSecurityConfig {
    fn default() -> Self {
        Self {
            enabled:               false,
            code_challenge_method: CodeChallengeMethod::S256,
            state_ttl_secs:        600,
            redis_url:             None,
            redis_url_env:         None,
        }
    }
}

/// API key authentication configuration for `[security.api_keys]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct ApiKeySecurityConfig {
    /// Enable API key authentication.
    pub enabled:        bool,
    /// HTTP header name to read the API key from.
    pub header:         String,
    /// Hash algorithm for key verification (`sha256`).
    pub hash_algorithm: String,
    /// Storage backend: `"env"` for static keys, `"postgres"` for DB-backed.
    pub storage:        String,
    /// Static API key entries (only for `storage = "env"`).
    #[serde(rename = "static")]
    pub static_keys:    Vec<StaticApiKeyEntry>,
}

impl Default for ApiKeySecurityConfig {
    fn default() -> Self {
        Self {
            enabled:        false,
            header:         "X-API-Key".to_string(),
            hash_algorithm: "sha256".to_string(),
            storage:        "env".to_string(),
            static_keys:    vec![],
        }
    }
}

/// A single static API key entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StaticApiKeyEntry {
    /// Hex-encoded hash, optionally prefixed with the algorithm (`sha256:…`).
    pub key_hash: String,
    /// OAuth-style scopes granted by this key.
    #[serde(default)]
    pub scopes:   Vec<String>,
    /// Human-readable name (for audit logging).
    pub name:     String,
}

/// Trusted document enforcement mode.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum TrustedDocumentMode {
    /// Only documentId requests allowed; raw query strings rejected.
    Strict,
    /// documentId requests use the manifest; raw queries fall through.
    #[default]
    Permissive,
}

/// Trusted documents / query allowlist configuration for
/// `[security.trusted_documents]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct TrustedDocumentsConfig {
    /// Enable trusted documents.
    pub enabled:              bool,
    /// Enforcement mode: `strict` or `permissive`.
    pub mode:                 TrustedDocumentMode,
    /// Path to the trusted documents manifest JSON file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest_path:        Option<String>,
    /// URL the manifest is re-fetched from every `reload_interval_secs`. The manifest is
    /// loaded at startup from `manifest_path`, which an enabled store requires. A host
    /// that is, or whose name resolves on a poll to, a loopback, private or link-local
    /// address is not fetched; no proxy is used and no redirect followed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest_url:         Option<String>,
    /// Poll interval in seconds for hot-reloading the manifest (0 = no reload).
    pub reload_interval_secs: u64,
}

impl Default for TrustedDocumentsConfig {
    fn default() -> Self {
        Self {
            enabled:              false,
            mode:                 TrustedDocumentMode::Permissive,
            manifest_path:        None,
            manifest_url:         None,
            reload_interval_secs: 0,
        }
    }
}

/// Token revocation configuration for `[security.token_revocation]`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct TokenRevocationSecurityConfig {
    /// Enable token revocation.
    pub enabled:             bool,
    /// Storage backend: `"redis"`, `"postgres"`, or `"memory"`.
    pub backend:             String,
    /// Reject JWTs without a `jti` claim when revocation is enabled.
    pub require_jti:         bool,
    /// If the revocation store is unreachable: `false` = reject (fail-closed),
    /// `true` = allow (fail-open).
    pub fail_open:           bool,
    /// Redis URL for distributed revocation (inherited from `[fraiseql.redis]`
    /// if absent).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redis_url:           Option<String>,
    /// The environment variable holding the Redis URL, read by the server at startup.
    ///
    /// The compiled schema carries the variable's name, never its value; a URL holding a
    /// credential belongs here rather than in `redis_url`. At most one of the two is set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redis_url_env:       Option<String>,
    /// How long (seconds) a `revoke-all` epoch is retained.
    ///
    /// `revoke-all` records a per-user epoch rather than deleting individual
    /// tokens, so the entry must outlive every token that could have been issued
    /// before the revocation. Once it expires a pre-revocation token would resume
    /// working (until its own `exp`).
    ///
    /// Unset, the server keeps it as long as a session it signs is accepted, and
    /// at least 86400 (24h). Set, a server with `[auth_issuer]` refuses a value
    /// shorter than that; for tokens from another issuer, set it above their
    /// longest validity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revoke_all_ttl_secs: Option<u64>,
}

impl std::fmt::Debug for TokenRevocationSecurityConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenRevocationSecurityConfig")
            .field("enabled", &self.enabled)
            .field("backend", &self.backend)
            .field("require_jti", &self.require_jti)
            .field("fail_open", &self.fail_open)
            .field("redis_url", &self.redis_url.as_deref().map(fraiseql_guard::redact::Url))
            .field("revoke_all_ttl_secs", &self.revoke_all_ttl_secs)
            .field("redis_url_env", &self.redis_url_env)
            .finish()
    }
}

impl Default for TokenRevocationSecurityConfig {
    fn default() -> Self {
        Self {
            enabled:             false,
            backend:             "memory".to_string(),
            require_jti:         true,
            fail_open:           false,
            redis_url:           None,
            redis_url_env:       None,
            revoke_all_ttl_secs: None,
        }
    }
}

/// A machine service account (`security.service_accounts.<name>`).
///
/// The bearer secret is **never** inlined — `secret_env` names the environment
/// variable that holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ServiceAccountConfig {
    /// Name of the environment variable holding the plaintext bearer secret.
    pub secret_env:      String,
    /// The `run_as` ceiling — roles granted. Empty ⇒ no role authority.
    #[serde(default)]
    pub roles:           Vec<String>,
    /// The `run_as` ceiling — scopes granted. Empty ⇒ no scope authority.
    #[serde(default)]
    pub scopes:          Vec<String>,
    /// Optional tenant pin. Omitted ⇒ global / NULL tenant.
    #[serde(default)]
    pub tenant:          Option<String>,
    /// Optional server-injected `fraiseql.enriched.*` fields, the **only**
    /// sanctioned deviation from uniform enrichment (ADR-0016 decision 6 /
    /// ADR-0018 decision 5) — for a daemon with no natural actor row.
    /// Server-injected, never token-asserted.
    #[serde(default)]
    pub static_enriched: BTreeMap<String, serde_json::Value>,
}

/// Compiled `[security.cost_budget]` (#379).
///
/// `deny_unknown_fields`: a typo'd budget key must fail the load, not silently
/// leave the budget unenforced (the compiled-schema seam rule).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CostBudgetConfig {
    /// Hard ceiling on a single operation's estimated cost, enforced in the
    /// executor's dispatch for **every** transport. `None` = no ceiling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_request_max: Option<u64>,

    /// Default rolling per-minute cost budget for registered tenants that do
    /// not set their own `cost_budget_per_minute`. `None` = no default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_tenant_per_minute_default: Option<u64>,
}

impl SecurityConfig {
    /// Create a new empty security configuration.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a role definition.
    pub fn add_role(&mut self, role: RoleDefinition) {
        self.role_definitions.push(role);
    }

    /// Find a role definition by name.
    #[must_use]
    pub fn find_role(&self, name: &str) -> Option<&RoleDefinition> {
        self.role_definitions.iter().find(|r| r.name == name)
    }

    /// Get all scopes granted to a role.
    #[must_use]
    pub fn get_role_scopes(&self, role_name: &str) -> Vec<String> {
        self.find_role(role_name).map_or_default(|role| {
            role.scopes.iter().map(|s| s.to_string()).collect::<Vec<String>>()
        })
    }

    /// Check if a role has a specific scope.
    #[must_use]
    pub fn role_has_scope(&self, role_name: &str, scope: &str) -> bool {
        self.find_role(role_name).is_some_and(|role| role.has_scope(scope))
    }
}
