//! Security configuration types for `[security.*]` and `[auth]` TOML sections.

use anyhow::Context as _;
use fraiseql_core::security::oidc::MeEndpointConfig;
use serde::{Deserialize, Serialize};

/// Security configuration
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct SecuritySettings {
    /// Declare that this schema serves multiple tenants.
    ///
    /// Activates the subscription tenant fail-closed gate and the cache+RLS boot
    /// gate. Both gates named this key in their own error messages while
    /// `deny_unknown_fields` made it a compile error to set (#758).
    pub multi_tenant:           bool,
    /// Declare that database Row-Level Security isolates this schema's data.
    ///
    /// `[security.rls] enabled = true`. Verified against the live catalog at boot.
    pub rls:                    fraiseql_core::schema::RlsConfig,
    /// Field-level RBAC role definitions — `[[security.role_definitions]]` (`#897`).
    ///
    /// `role_has_scope` is the only input to field-level access, and it consults nothing
    /// else. Without a producer on this workflow, marking a field `requires_scope` in a
    /// `--schema-dir` or TOML-schema project produced a schema where no role could ever
    /// grant that scope, so every caller was denied the field with no way out but
    /// migrating to the other compile workflow.
    ///
    /// Shares `RoleDefinitionConfig` and its single lowering with the project-config
    /// producer, so the two cannot drift the way #757's did.
    pub role_definitions:       Vec<crate::config::security::RoleDefinitionConfig>,
    /// Role granted to an authenticated principal that carries none — `[security]
    /// default_role` (`#897`).
    ///
    /// Consulted by `can_access_scope` when the principal's role set is empty (#894).
    /// Never reaches an anonymous request, which is classified before that point.
    pub default_role:           Option<String>,
    /// Custom authorization rules
    pub rules:                  Vec<AuthorizationRule>,
    /// Authorization policies
    pub policies:               Vec<AuthorizationPolicy>,
    /// Field-level authorization rules
    pub field_auth:             Vec<FieldAuthRule>,
    /// Enterprise security configuration (legacy flags)
    pub enterprise:             EnterpriseSecurityConfig,
    /// Error sanitization — controls what detail clients see in error responses
    pub error_sanitization:     Option<ErrorSanitizationConfig>,
    /// Rate limiting — per-endpoint request caps
    pub rate_limiting:          Option<RateLimitingSecurityConfig>,
    /// State encryption — AEAD encryption for OAuth state and PKCE blobs
    #[serde(default, deserialize_with = "optional_state_encryption")]
    pub state_encryption:       Option<StateEncryptionConfig>,
    /// PKCE — Proof Key for Code Exchange for OAuth Authorization Code flows
    pub pkce:                   Option<PkceSecurityConfig>,
    /// API key authentication — static or database-backed key-based auth
    pub api_keys:               Option<ApiKeySecurityConfig>,
    /// Token revocation — reject JWTs by `jti` after revocation
    pub token_revocation:       Option<TokenRevocationSecurityConfig>,
    /// Trusted documents — query allowlist (strict or permissive mode)
    pub trusted_documents:      Option<TrustedDocumentsConfig>,
    /// Force persisted-operations-only enforcement (#379).
    ///
    /// When `true`, the runtime forces the trusted-document store into `strict` mode
    /// (reject any non-persisted operation) regardless of `[security.trusted_documents].mode`.
    /// Requires a configured trusted-documents manifest to have any effect.
    pub persisted_queries_only: bool,
    /// Operation cost budgets (#379): `per_request_max` (a hard per-operation
    /// ceiling the executor enforces on every transport) and
    /// `per_tenant_per_minute_default` (the rolling window seeded for tenants
    /// without their own budget). Shares the runtime's own type so the
    /// authoring and consuming shapes cannot drift.
    pub cost_budget:            Option<fraiseql_core::schema::CostBudgetConfig>,
    /// Machine service accounts, keyed by account name (`[security.service_accounts.<name>]`).
    ///
    /// ```toml
    /// [security.service_accounts.reconciler]
    /// secret_env = "FRAISEQL_SA_RECONCILER_SECRET"
    /// roles      = ["reconciler"]
    /// scopes     = ["write:Invoice"]
    /// ```
    ///
    /// The secret is never inlined: `secret_env` names the environment variable holding
    /// it (ADR-0018).
    #[serde(skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub service_accounts:
        std::collections::HashMap<String, fraiseql_core::schema::ServiceAccountConfig>,
}

// The `[security.*]` section shapes are owned by `fraiseql_core::schema` (#977):
// the compiled schema's `SecurityConfig` carries them as typed fields, so the
// authoring (TOML), compiled and consuming (server) sides share one definition
// per subsystem and cannot drift. Re-exported here under their own names.
pub use fraiseql_core::schema::{
    ApiKeySecurityConfig, AuthorizationPolicy, AuthorizationRule, CodeChallengeMethod,
    EncryptionAlgorithm, EnterpriseSecurityConfig, ErrorSanitizationConfig, FieldAuthRule,
    KeySource, PkceSecurityConfig, RateLimitingSecurityConfig, StateEncryptionConfig,
    StaticApiKeyEntry, TokenRevocationSecurityConfig, TrustedDocumentMode, TrustedDocumentsConfig,
};

/// The sections of a `[security]` table both files take, as the compiled schema carries them.
///
/// A TOML schema's `[security]` and a project config's `[security]` both take these
/// sections, in these types: [`SecuritySettings::shared_sections`] is the one lowering both
/// files compile them through. Destructured where it is consumed, so a section added here
/// and not emitted is a compile error.
#[derive(Debug, Clone, Default)]
pub struct SharedSections {
    /// `role_definitions`, lowered to the runtime's roles.
    pub role_definitions:       Vec<fraiseql_core::schema::RoleDefinition>,
    /// `default_role`
    pub default_role:           Option<String>,
    /// `multi_tenant`
    pub multi_tenant:           bool,
    /// `rls`
    pub rls:                    fraiseql_core::schema::RlsConfig,
    /// `service_accounts`; absent when none is declared.
    pub service_accounts:
        Option<std::collections::HashMap<String, fraiseql_core::schema::ServiceAccountConfig>>,
    /// `enterprise`, always emitted, each key at the value in force: audit logging on, and
    /// refusal records counted 20 per 60-second window, unless written otherwise.
    pub enterprise:             EnterpriseSecurityConfig,
    /// `error_sanitization`; absent is decided by the server at boot.
    pub error_sanitization:     Option<ErrorSanitizationConfig>,
    /// `rate_limiting`; absent leaves the global limit off.
    pub rate_limiting:          Option<RateLimitingSecurityConfig>,
    /// `state_encryption`
    pub state_encryption:       Option<StateEncryptionConfig>,
    /// `pkce`
    pub pkce:                   Option<PkceSecurityConfig>,
    /// `api_keys`
    pub api_keys:               Option<ApiKeySecurityConfig>,
    /// `token_revocation`
    pub token_revocation:       Option<TokenRevocationSecurityConfig>,
    /// `trusted_documents`
    pub trusted_documents:      Option<TrustedDocumentsConfig>,
    /// `persisted_queries_only`
    pub persisted_queries_only: bool,
    /// `cost_budget`
    pub cost_budget:            Option<fraiseql_core::schema::CostBudgetConfig>,
}

impl SecuritySettings {
    /// Refuse a service account with no `secret_env`, or one that grants nothing.
    ///
    /// # Errors
    ///
    /// Returns an error naming the account.
    pub fn validate_service_accounts(&self) -> anyhow::Result<()> {
        for (name, account) in &self.service_accounts {
            if account.secret_env.trim().is_empty() {
                anyhow::bail!(
                    "service account '{name}' must set `secret_env` — the name of the \
                     environment variable holding its bearer secret. The secret itself is \
                     never written to the config."
                );
            }
            if account.roles.is_empty() && account.scopes.is_empty() {
                anyhow::bail!(
                    "service account '{name}' grants neither roles nor scopes, so it can do \
                     nothing. Give it a `run_as` ceiling, or remove it."
                );
            }
        }
        Ok(())
    }

    /// The shared sections, lowered for the compiled `security` section.
    #[must_use]
    pub fn shared_sections(&self) -> SharedSections {
        SharedSections {
            role_definitions:       self
                .role_definitions
                .iter()
                .map(crate::config::security::RoleDefinitionConfig::to_runtime)
                .collect(),
            default_role:           self.default_role.clone(),
            multi_tenant:           self.multi_tenant,
            rls:                    self.rls.clone(),
            service_accounts:       (!self.service_accounts.is_empty())
                .then(|| self.service_accounts.clone()),
            enterprise:             self.enterprise.clone(),
            error_sanitization:     self.error_sanitization.clone(),
            rate_limiting:          self.rate_limiting.clone(),
            state_encryption:       self.state_encryption.clone(),
            pkce:                   self.pkce.clone(),
            api_keys:               self.api_keys.clone(),
            token_revocation:       self.token_revocation.clone(),
            trusted_documents:      self.trusted_documents.clone(),
            persisted_queries_only: self.persisted_queries_only,
            cost_budget:            self.cost_budget.clone(),
        }
    }

    /// `[security]` and `[tenancy]` lowered to the compiled `security` block.
    ///
    /// Built as the typed `fraiseql_core::schema::SecurityConfig`, which owns every
    /// section's shape and is `deny_unknown_fields`, so a key emitted under the wrong name
    /// is a compile error here rather than a block the server cannot read.
    #[must_use]
    pub fn to_compiled(
        &self,
        tenancy: &crate::config::security::TenancyTomlConfig,
    ) -> fraiseql_core::schema::SecurityConfig {
        let SharedSections {
            role_definitions,
            default_role,
            multi_tenant,
            rls,
            service_accounts,
            enterprise,
            error_sanitization,
            rate_limiting,
            state_encryption,
            pkce,
            api_keys,
            token_revocation,
            trusted_documents,
            persisted_queries_only,
            cost_budget,
        } = self.shared_sections();
        fraiseql_core::schema::SecurityConfig {
            role_definitions,
            default_role,
            multi_tenant,
            rls,
            // `tenant_claim` names the request's tenant whatever the mode, so the section
            // is lowered even under `mode = "none"`.
            tenancy: tenancy.to_runtime(),
            cost_budget,
            // No consumer reads it; a default here reads as an enforced boundary.
            default_policy: None,
            rules: self.rules.clone(),
            policies: self.policies.clone(),
            field_auth: self.field_auth.clone(),
            enterprise: Some(enterprise),
            error_sanitization,
            rate_limiting,
            state_encryption,
            pkce,
            api_keys,
            token_revocation,
            trusted_documents,
            persisted_queries_only,
            service_accounts,
        }
    }

    /// Warn when PKCE is enabled without state encryption: the PKCE state would be stored
    /// unencrypted, which the server refuses to boot with in production.
    pub fn warn_pkce_without_state_encryption(&self) {
        let pkce = self.pkce.as_ref().is_some_and(|pkce| pkce.enabled);
        let encrypted = self.state_encryption.as_ref().is_some_and(|e| e.enabled);
        if pkce && !encrypted {
            tracing::warn!(
                "pkce.enabled = true but state_encryption.enabled = false. PKCE state will be \
                 stored unencrypted. Set [security.state_encryption] enabled = true (in a \
                 project config, [security.state_encryption]) for production."
            );
        }
    }
}

/// The AEAD algorithms `state_encryption.algorithm` takes.
const STATE_ENCRYPTION_ALGORITHMS: &[&str] = &["chacha20-poly1305", "aes-256-gcm"];

/// A `state_encryption` table, refusing an unsupported `algorithm` by the names it takes.
///
/// Both files read the table through this, so an unsupported algorithm is refused with one
/// text, where the compiled type alone would answer with serde's unknown-variant message.
///
/// # Errors
///
/// Returns the deserializer's error for an unsupported `algorithm`, or for anything the
/// compiled [`StateEncryptionConfig`] refuses.
pub(crate) fn state_encryption<'de, D>(deserializer: D) -> Result<StateEncryptionConfig, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;

    let table = toml::Table::deserialize(deserializer)?;
    if let Some(algorithm) = table.get("algorithm") {
        if !algorithm
            .as_str()
            .is_some_and(|name| STATE_ENCRYPTION_ALGORITHMS.contains(&name))
        {
            return Err(D::Error::custom(format!(
                "algorithm {algorithm} is not supported; must be one of: {}",
                STATE_ENCRYPTION_ALGORITHMS.join(", ")
            )));
        }
    }
    toml::Value::Table(table).try_into().map_err(D::Error::custom)
}

/// [`state_encryption`] for a table that may be left out.
fn optional_state_encryption<'de, D>(
    deserializer: D,
) -> Result<Option<StateEncryptionConfig>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    state_encryption(deserializer).map(Some)
}

/// OIDC configuration for `[auth]`.
///
/// This is the CLI's **compile-time view** of the `[auth]` block. The server
/// reads the same `[auth]` block independently into its own
/// [`OidcConfig`](fraiseql_core::security::OidcConfig) at runtime, so this
/// schema exists to *accept and structurally validate* the same block the
/// server consumes — not to lower it into the compiled schema (the compiled
/// schema carries no auth). Every JWT-validation field here must therefore stay
/// field-compatible with `OidcConfig`, or `deny_unknown_fields` would reject a
/// config the server accepts.
///
/// Two independent groups may be configured, together or separately:
///
/// - **JWT validation** — `issuer` **or** `jwks_uri`, plus `audience` and the rest of
///   `OidcConfig`'s JWT settings (`additional_audiences`, `allowed_algorithms`,
///   `jwks_cache_ttl_secs`, `clock_skew_secs`, `required`, `scope_claim`, `require_jti`,
///   `[auth.me]`). The server consumes these to validate incoming bearer tokens; the CLI accepts
///   them so the same file parses under both. Accepted and functional. `issuer` may be omitted for
///   identity providers whose access tokens carry no `iss` claim (e.g. self-hosted Hanko); in that
///   **issuer-less** mode `jwks_uri` must be pinned, since discovery cannot locate the JWKS
///   endpoint without an issuer.
/// - **PKCE OAuth client** (server-side login) — `discovery_url`, `client_id`, `client_secret_env`,
///   `server_redirect_uri`, configured all four together. **Not yet functional on the compiled path
///   (tracked in #621):** the compiled schema carries no `auth`/`auth_endpoints` for the server to
///   consume, so a complete client group is *rejected at compile time* rather than silently
///   accepted.
///
/// At least one group must be present; an empty `[auth]` is a load error. The client
/// secret itself must never appear here — `client_secret_env` names the environment
/// variable that holds it.
///
/// ```toml
/// [auth]
/// issuer   = "https://accounts.google.com"
/// audience = "my-api"
/// ```
///
/// Issuer-less (e.g. Hanko), pinning the JWKS endpoint:
///
/// ```toml
/// [auth]
/// jwks_uri = "https://hanko.example.com/.well-known/jwks.json"
/// audience = "my-relying-party-id"
/// ```
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct OidcClientConfig {
    /// OIDC issuer URL for JWT validation (e.g. `"https://accounts.google.com"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issuer:   Option<String>,
    /// Expected `aud` claim for JWT validation. Required at runtime by the
    /// server's `OidcConfig` to prevent token-confusion attacks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audience: Option<String>,
    /// Pinned JWKS endpoint for JWT validation (skips OIDC discovery).
    ///
    /// Required for **issuer-less** identity providers — IdPs whose access
    /// tokens omit the `iss` claim (e.g. self-hosted Hanko). With `issuer`
    /// unset, discovery cannot locate the JWKS endpoint, so it must be pinned
    /// here. May also be set alongside `issuer` to skip discovery.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jwks_uri: Option<String>,

    // JWT-validation fields below mirror the server's `OidcConfig` so a single
    // config file's `[auth]` block parses under both. They are accepted and
    // structurally validated here but consumed by the server (which re-reads the
    // same block); the CLI does not act on their values. `cli_auth_schema_...`
    // in tests pins that this list stays complete as `OidcConfig` evolves.
    /// Additional accepted `aud` values (union-compat with `OidcConfig`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_audiences: Vec<String>,
    /// Allowed JWT signing algorithms (union-compat; the server defaults to RS256).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_algorithms:   Vec<String>,
    /// JWKS cache TTL in seconds (union-compat with `OidcConfig`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jwks_cache_ttl_secs:  Option<u64>,
    /// Clock-skew tolerance in seconds (union-compat with `OidcConfig`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock_skew_secs:      Option<u64>,
    /// Require authentication for all requests (union-compat with `OidcConfig`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required:             Option<bool>,
    /// JWT scope-claim name (union-compat with `OidcConfig`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_claim:          Option<String>,
    /// Require the `jti` claim on every token (union-compat with `OidcConfig`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_jti:          Option<bool>,
    /// `[auth.me]` session-identity endpoint config (union-compat with `OidcConfig`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub me:                   Option<MeEndpointConfig>,
    /// `[[auth.additional_issuers]]` further trusted token issuers (#1400; union-compat
    /// with `OidcConfig`). The server's own type, so the two cannot drift.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_issuers:   Vec<fraiseql_core::security::oidc::TrustedIssuer>,

    /// PKCE: OIDC provider discovery URL. **Not yet functional (#621).**
    #[serde(skip_serializing_if = "Option::is_none")]
    pub discovery_url:       Option<String>,
    /// PKCE: OAuth2 `client_id` registered with the provider. **Not yet functional (#621).**
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id:           Option<String>,
    /// PKCE: name of the environment variable that holds the client secret.
    /// The secret itself must never appear in TOML or the compiled schema.
    /// **Not yet functional (#621).**
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_secret_env:   Option<String>,
    /// PKCE: the full URL of this server's `/auth/callback` endpoint.
    /// **Not yet functional (#621).**
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_redirect_uri: Option<String>,

    /// Social-login providers (`[auth.social.google]` / `[auth.social.github]`,
    /// #368). Deserializes directly into the **compiled** type so the authored
    /// and compiled shapes cannot drift; the merger embeds it verbatim under
    /// the compiled `auth.social` object. An unimplemented provider key
    /// (`apple`, `discord`, …) is an unknown-field load error, not a
    /// silently-ignored table.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub social: Option<fraiseql_core::schema::SocialAuthConfig>,

    /// First-party auth methods the server operates itself (`[auth.local]`,
    /// #367): email+password, email `OTP`/magic link, `TOTP` `MFA`, anonymous
    /// guest sessions. Deserializes directly into the compiled type so the
    /// authored and compiled shapes cannot drift.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local: Option<fraiseql_core::schema::LocalAuthConfig>,

    /// How long the sessions the server mints last, and whether they can be refreshed
    /// (`[auth.session]`, #1853). Deserializes directly into the compiled type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<fraiseql_core::schema::SessionConfig>,

    /// The database first-party auth connects to, as its own role (`[auth.database]`,
    /// #1965). Deserializes directly into the compiled type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<fraiseql_core::schema::AuthDatabaseConfig>,
}

impl OidcClientConfig {
    /// Validate the `[auth]` group structure (#612 item 9).
    ///
    /// The JWT group (`issuer` or a pinned `jwks_uri`, plus optional `audience`) is
    /// accepted and functional. The PKCE client group is all-four-or-none, and a
    /// *complete* client group is rejected — it is not yet functional on the compiled
    /// path (#621), so it is refused rather than silently accepted. At least one group
    /// must be present.
    ///
    /// # Errors
    ///
    /// Returns an error naming the specific problem: an incomplete client group (with the
    /// missing fields), a complete-but-unsupported client group, `audience` without a JWT
    /// group (neither `issuer` nor `jwks_uri`), or an empty `[auth]` block.
    pub fn validate(&self) -> anyhow::Result<()> {
        let client_fields = [
            ("discovery_url", self.discovery_url.is_some()),
            ("client_id", self.client_id.is_some()),
            ("client_secret_env", self.client_secret_env.is_some()),
            ("server_redirect_uri", self.server_redirect_uri.is_some()),
        ];
        let client_set = client_fields.iter().filter(|(_, set)| *set).count();
        let has_client_group = client_set > 0;
        let has_social_group = self.social.is_some();
        let has_local_group = self.local.is_some();
        // A JWT-validation group exists if either `issuer` (used for discovery
        // and `iss` validation) or a pinned `jwks_uri` (issuer-less mode, for
        // IdPs that omit `iss`) is set. Mirrors the server's `OidcConfig`.
        let has_jwt_group = self.issuer.is_some() || self.jwks_uri.is_some();

        if has_client_group && client_set < client_fields.len() {
            let missing: Vec<&str> =
                client_fields.iter().filter(|(_, set)| !*set).map(|(name, _)| *name).collect();
            anyhow::bail!(
                "[auth] PKCE OAuth-client config is incomplete: discovery_url, client_id, \
                 client_secret_env, and server_redirect_uri must be set together (missing: {}).",
                missing.join(", ")
            );
        }

        // #621: a complete PKCE client group is now functional on the compiled
        // path — the merger emits the compiled `auth` object, and the runtime
        // resolves the OIDC discovery document at boot from `discovery_url`
        // (fetch-at-boot, so the compiler stays hermetic). It no longer bails.
        // (`has_client_group` with `client_set == 4` is accepted.)

        if self.audience.is_some() && !has_jwt_group {
            anyhow::bail!(
                "[auth] audience is set but neither issuer nor jwks_uri is configured. JWT \
                 validation needs an issuer (used for discovery and `iss` validation) or a pinned \
                 jwks_uri (for IdPs whose tokens omit `iss`, e.g. Hanko) — add one, or remove \
                 audience."
            );
        }

        // #368: [auth.social] must name at least one provider, and every named
        // provider's fields must be non-empty — an empty block or blank
        // client_id would compile into a registry that can never serve a login.
        if let Some(social) = &self.social {
            if social.google.is_none()
                && social.github.is_none()
                && social.apple.is_none()
                && social.discord.is_none()
                && social.facebook.is_none()
            {
                anyhow::bail!(
                    "[auth.social] is configured but names no provider. Add an \
                     [auth.social.{{google,github,apple,discord,facebook}}] block."
                );
            }
            // #943: Apple has no client_secret_env — the client secret is an
            // ES256 assertion the runtime signs with the `.p8` key. Exactly one
            // key source, refused at compile time so the operator hears it at
            // the file they are editing rather than at server boot.
            if let Some(apple) = &social.apple {
                match (&apple.private_key_env, &apple.private_key_path) {
                    (Some(_), None) | (None, Some(_)) => {},
                    (Some(_), Some(_)) => anyhow::bail!(
                        "[auth.social.apple] names both private_key_env and private_key_path — \
                         set exactly one."
                    ),
                    (None, None) => anyhow::bail!(
                        "[auth.social.apple] needs exactly one of private_key_env / \
                         private_key_path: the .p8 key is what signs the client-secret assertion."
                    ),
                }
            }
            let mut providers: Vec<(&str, Vec<(&str, &String)>)> = Vec::new();
            if let Some(g) = social.google.as_ref() {
                providers.push((
                    "google",
                    vec![
                        ("client_id", &g.client_id),
                        ("client_secret_env", &g.client_secret_env),
                        ("redirect_uri", &g.redirect_uri),
                    ],
                ));
            }
            if let Some(g) = social.github.as_ref() {
                providers.push((
                    "github",
                    vec![
                        ("client_id", &g.client_id),
                        ("client_secret_env", &g.client_secret_env),
                        ("redirect_uri", &g.redirect_uri),
                    ],
                ));
            }
            if let Some(a) = social.apple.as_ref() {
                providers.push((
                    "apple",
                    vec![
                        ("client_id", &a.client_id),
                        ("team_id", &a.team_id),
                        ("key_id", &a.key_id),
                        ("redirect_uri", &a.redirect_uri),
                    ],
                ));
            }
            if let Some(d) = social.discord.as_ref() {
                providers.push((
                    "discord",
                    vec![
                        ("client_id", &d.client_id),
                        ("client_secret_env", &d.client_secret_env),
                        ("redirect_uri", &d.redirect_uri),
                    ],
                ));
            }
            if let Some(f) = social.facebook.as_ref() {
                providers.push((
                    "facebook",
                    vec![
                        ("client_id", &f.client_id),
                        ("client_secret_env", &f.client_secret_env),
                        ("redirect_uri", &f.redirect_uri),
                    ],
                ));
            }
            for (provider, fields) in providers {
                for (field, value) in fields {
                    if value.trim().is_empty() {
                        anyhow::bail!("[auth.social.{provider}] {field} must not be empty.");
                    }
                }
            }
        }

        if let Some(session) = &self.session {
            session.check().map_err(|message| anyhow::anyhow!(message))?;
        }
        if let Some(social) = &self.social {
            let transport = self.session.as_ref().map_or_default(|s| s.transport);
            social.check_transport(transport).map_err(|message| anyhow::anyhow!(message))?;
        }

        if let Some(database) = &self.database {
            database.check().map_err(|message| anyhow::anyhow!(message))?;
        }

        // #367: [auth.local] must enable at least one method, and every method
        // that sends mail or issues links must have what it needs to do so.
        // Refusing at compile time keeps the operator's feedback loop at the
        // file they are editing rather than at server boot.
        if let Some(local) = &self.local {
            if !local.password && !local.otp && !local.mfa && !local.anonymous {
                anyhow::bail!(
                    "[auth.local] is configured but enables no method. Set at least one of \
                     password / otp / mfa / anonymous, or remove the block."
                );
            }
            // #945: verification proves the address a *local* identity claims. Without
            // password auth there is no local identity, so the routes would mount over
            // nothing — the accepted-and-unconsumed shape, refused at the file being
            // edited rather than discovered at runtime.
            if local.email_verification && !local.password {
                anyhow::bail!(
                    "[auth.local] email_verification = true needs password = true: \
                     verification proves the address a local password identity claims, and \
                     there is no such identity without it."
                );
            }
            if local.email_verification && local.verification_url_template.is_none() {
                anyhow::bail!(
                    "[auth.local] email_verification = true needs verification_url_template \
                     — the verification link points at your front end, which FraiseQL cannot \
                     guess. Example: verification_url_template = \
                     \"https://app.example.com/verify-email?token={{token}}\""
                );
            }
            if (local.otp || local.password || local.email_verification)
                && local.email_from.is_none()
            {
                anyhow::bail!(
                    "[auth.local] enables {} but sets no email_from. These flows deliver mail \
                     (OTP codes, reset links, verification links); name the [mailbox.<name>] \
                     account whose SMTP half should send them.",
                    if local.otp {
                        "otp"
                    } else if local.password {
                        "password"
                    } else {
                        "email_verification"
                    }
                );
            }
            if local.password && local.reset_url_template.is_none() {
                anyhow::bail!(
                    "[auth.local] password = true needs reset_url_template — the reset link \
                     points at your front end, which FraiseQL cannot guess. Example: \
                     reset_url_template = \"https://app.example.com/reset?token={{token}}\""
                );
            }
            if let Some(query) = &local.otp_allowed_query {
                if !local.otp {
                    anyhow::bail!(
                        "[auth.local] otp_allowed_query decides who may sign in by OTP, but otp \
                         is not enabled. Set otp = true, or remove the key."
                    );
                }
                fraiseql_core::schema::otp_allowed_statement(query).map_err(|problem| {
                    anyhow::anyhow!("[auth.local] otp_allowed_query is refused: {problem}: {query}")
                })?;
                if local.password || self.social.is_some() {
                    tracing::warn!(
                        "[auth.local] otp_allowed_query governs OTP only: password signup and \
                         social sign-in still create accounts for any address"
                    );
                }
            }
            if let Some(t) = &local.magic_link_template {
                if !t.contains("{token}") && !t.contains("{code}") {
                    anyhow::bail!(
                        "[auth.local] magic_link_template must contain the {{token}} \
                         placeholder, or every link it builds is the same dead link: {t}"
                    );
                }
                if !t.contains("{token}") {
                    tracing::warn!(
                        "[auth.local] magic_link_template carries only {{code}}: the link \
                         signs in only where the address is known. Use {{token}}, which \
                         signs in alone from any device"
                    );
                }
            }
            local.check_email().map_err(anyhow::Error::msg)?;
            for (field, template, placeholder) in [
                ("reset_url_template", local.reset_url_template.as_ref(), "{token}"),
                ("verification_url_template", local.verification_url_template.as_ref(), "{token}"),
            ] {
                if let Some(t) = template {
                    if !t.contains(placeholder) {
                        anyhow::bail!(
                            "[auth.local] {field} must contain the {placeholder} placeholder, \
                             or every link it builds is the same dead link: {t}"
                        );
                    }
                }
            }
        }

        // A PKCE client group alone (no JWT group) is a valid configuration:
        // server-side OAuth login without also validating bearer JWTs. Only an
        // entirely empty block is refused. `[auth.database]` alone serves a `[saml]` or
        // `[scim]` the server configuration enables.
        let has_database = self.database.is_some();
        if !has_jwt_group
            && !has_client_group
            && !has_social_group
            && !has_local_group
            && !has_database
        {
            anyhow::bail!(
                "[auth] is empty. Configure JWT validation with issuer (or jwks_uri for IdPs \
                 whose tokens omit `iss`, e.g. Hanko), a PKCE OAuth-client group \
                 (discovery_url, client_id, client_secret_env, server_redirect_uri), or \
                 [auth.social.*] providers. An empty [auth] block does nothing."
            );
        }

        Ok(())
    }
}

/// The refusal of a mail template's body written inline: `inline` (`text` or `html`) with no
/// file to come from, `key` the key that names the file. It names no kind of template: the
/// three kinds share one schema node, and the diagnostic names the table written.
pub(crate) fn inline_body_refused(inline: &str, key: &str) -> String {
    format!(
        "[auth.local.email] {inline} is the compiled body of a mail template. In \
         fraiseql.toml, write it in a file and name the file with {key}."
    )
}

/// Read each `[auth.local.email]` template file, relative to `project`, into the body the
/// compiled schema carries, and drop its path: the server may run where the files are not.
///
/// # Errors
///
/// Returns an error naming the key and the file when a file cannot be read, and refuses a body
/// written inline, which has no file to come from.
pub(crate) fn embed_email_templates(
    local: &mut fraiseql_core::schema::LocalAuthConfig,
    project: &std::path::Path,
) -> anyhow::Result<()> {
    let Some(email) = local.email.as_mut() else {
        return Ok(());
    };
    for (kind, template) in [
        ("otp", email.otp.as_mut()),
        ("reset", email.reset.as_mut()),
        ("verification", email.verification.as_mut()),
    ] {
        let Some(template) = template else {
            continue;
        };
        for (key, inline, path, body) in [
            ("text_template", "text", &mut template.text_template, &mut template.text),
            ("html_template", "html", &mut template.html_template, &mut template.html),
        ] {
            if body.is_some() {
                return Err(fraiseql_core::utils::config_diagnostic::ConfigDiagnostic::new(
                    fraiseql_core::utils::config_diagnostic::DiagnosticCode::Misplaced,
                    &format!("auth.local.email.{kind}"),
                    inline,
                    inline_body_refused(inline, key),
                )
                .with_replacement(&format!("`{key}`"))
                .into());
            }
            if let Some(file) = path.take() {
                let read = project.join(&file);
                let contents = std::fs::read_to_string(&read).with_context(|| {
                    format!(
                        "[auth.local.email.{kind}] {key} = {file:?}: cannot read {}",
                        read.display()
                    )
                })?;
                *body = Some(contents);
            }
        }
    }
    Ok(())
}
