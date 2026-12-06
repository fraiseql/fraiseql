//! Private helper functions for reading security/config from the compiled schema
//! and building subsystem objects during server construction.

use std::sync::Arc;

use fraiseql_core::{
    db::traits::DatabaseAdapter,
    schema::{CompiledSchema, redis_url},
};
use fraiseql_guard::deployment::Deployment;
use tracing::{info, warn};

use super::{RateLimiter, Server, ServerError};

/// Merge the effective query depth/complexity limits by the documented
/// precedence: runtime TOML `[validation]` > compiled schema `[validation]`,
/// **per field** — and then >
/// [`DEFAULT_MAX_QUERY_DEPTH`](fraiseql_core::schema::DEFAULT_MAX_QUERY_DEPTH), the bound the
/// executor's own gate applies when neither declares one, and >
/// [`DEFAULT_MAX_QUERY_COMPLEXITY`](fraiseql_core::schema::DEFAULT_MAX_QUERY_COMPLEXITY). Shared
/// by the HTTP stage validator and the executor gate so the two enforcement points cannot
/// disagree about the effective limits.
pub(super) fn effective_validation_limits(
    runtime: Option<&fraiseql_core::schema::ValidationConfig>,
    compiled: Option<&fraiseql_core::schema::ValidationConfig>,
) -> (Option<u32>, Option<u32>) {
    let depth = runtime
        .and_then(|v| v.max_query_depth)
        .or_else(|| compiled.and_then(|v| v.max_query_depth))
        .or(Some(fraiseql_core::schema::DEFAULT_MAX_QUERY_DEPTH));
    let complexity = runtime
        .and_then(|v| v.max_query_complexity)
        .or_else(|| compiled.and_then(|v| v.max_query_complexity))
        .or(Some(fraiseql_core::schema::DEFAULT_MAX_QUERY_COMPLEXITY));
    (depth, complexity)
}

/// Build the executor's [`RuntimeConfig`] for a server constructor (#379).
///
/// Wraps [`RuntimeConfig::with_compiled_schema`] (the H16 seam) and, when a
/// runtime `[validation]` override is configured, installs the per-field merged
/// limits as the executor's caller-set gate. Without this, the executor's
/// schema-derived gate would silently negate a runtime override that loosens a
/// compiled limit — the stage would admit the query and the engine would then
/// reject it. Reload safety: everything installed here is caller-owned on
/// [`RuntimeConfig`](fraiseql_core::runtime::RuntimeConfig), which a hot reload and
/// a tenant executor rebuild from with `with_compiled_schema`, so it is carried
/// through every rebuild rather than recomputed from the rebuilt schema. That
/// includes the response-bytes override, which used to be written over the
/// schema-derived value and was dropped by the first `SIGUSR1` (#1534).
///
/// # Errors
///
/// Returns the validation message when the schema's format version is
/// incompatible with this runtime.
pub(super) fn executor_runtime_config(
    schema: &CompiledSchema,
    config: &crate::server_config::ServerConfig,
    deployment: Deployment,
) -> Result<fraiseql_core::runtime::RuntimeConfig, String> {
    // The response-bytes ceiling takes the same runtime-over-compiled precedence as
    // the limits below. `ServerConfig::validation` is the *same* `ValidationConfig`
    // struct the schema carries, so without this an operator could write `[validation]
    // max_response_bytes` in the runtime TOML, have it parse, and have it do nothing.
    // It is installed as the operator's ceiling, caller-owned, before the schema is
    // applied: `with_compiled_schema` then lets it win here and on every later rebuild
    // (a hot reload, each tenant executor), where writing it over the schema-derived
    // value lasted only until the first rebuild (#1534).
    let mut rt = fraiseql_core::runtime::RuntimeConfig {
        operator_max_response_bytes: config.validation.as_ref().and_then(|v| v.max_response_bytes),
        ..fraiseql_core::runtime::RuntimeConfig::default()
    }
    .with_compiled_schema(schema)?;
    rt.mutation_error_shape_check = config.mutation_error_shape_check;
    rt.constraint_metadata = config.mutation_constraint_metadata;
    // #1314: operator-owned, so it survives a hot reload and reaches every tenant.
    rt.nearest_short_result = config.vector_on_short_result;
    // Operator-owned, resolved against the deployment the builder judged once.
    rt.suggestions = config.suggestions_enabled_in(deployment);
    if config.validation.is_some() {
        let (depth, complexity) = effective_validation_limits(
            config.validation.as_ref(),
            schema.validation_config.as_ref(),
        );
        if depth.is_some() || complexity.is_some() {
            rt.query_validation = Some(fraiseql_core::security::QueryValidatorConfig {
                max_depth:      depth.map_or(usize::MAX, |d| d as usize),
                max_complexity: complexity.map_or(usize::MAX, |c| c as usize),
                max_size_bytes: usize::MAX,
                max_aliases:    usize::MAX,
            });
        }
    }

    // The page-size (#421), offset (#1306) and semi-additive cell (#1459) ceilings are owned
    // by the compiled schema (and, for the first two, their environment overrides), and
    // re-derived from those on every hot reload. A runtime `[validation]` value for any would
    // be parsed and never read, so it is refused here, which `max_page_size` used not to be.
    if let Some(runtime) = config.validation.as_ref() {
        for (key, set, env) in [
            ("max_page_size", runtime.max_page_size.is_some(), Some("FRAISEQL_MAX_PAGE_SIZE")),
            ("max_offset", runtime.max_offset.is_some(), Some("FRAISEQL_MAX_OFFSET")),
            ("max_semi_additive_cells", runtime.max_semi_additive_cells.is_some(), None),
        ] {
            if set {
                let or_override = env.map(|env| format!(", or override it with {env}"));
                return Err(format!(
                    "the server configuration's [validation] {key} is not applied: set it in \
                     fraiseql.toml before compiling{}",
                    or_override.unwrap_or_default()
                ));
            }
        }
    }

    // A mutation with several roots reports a failing root inside a `200` body, which
    // the handler's sanitizer never sees: render that entry with the sanitizer the
    // handler applies to a failed request, so it carries the same code and withholds
    // the same database text.
    let sanitizer = schema_error_sanitizer(schema, deployment);
    rt.root_error_renderer = Some(std::sync::Arc::new(move |error| {
        let rendered = sanitizer.sanitize(crate::error::GraphQLError::from_fraiseql_error(error));
        serde_json::to_value(rendered)
            .unwrap_or_else(|_| serde_json::json!({ "message": "An internal error occurred" }))
    }));

    Ok(rt)
}

/// The error sanitizer of the server built for `deployment`, from the compiled schema's
/// `security.error_sanitization` (see [`build_error_sanitizer`]). The deployment is the one
/// the server was constructed for, never read again from the environment.
fn schema_error_sanitizer(
    schema: &CompiledSchema,
    deployment: Deployment,
) -> crate::config::error_sanitization::ErrorSanitizer {
    let compiled = schema.security.as_ref().and_then(|s| s.error_sanitization.clone());
    build_error_sanitizer(compiled, deployment)
}

/// Which per-replica-capable subsystems are running on per-process state (#874).
///
/// `false` means "distributed or not running" — a disabled subsystem holds no
/// state that could diverge between replicas.
pub(super) struct SharedStateBackends {
    /// PKCE OAuth state store is in-memory.
    pub pkce_in_memory:         bool,
    /// The rate limiter tracks budgets per process.
    pub rate_limiter_in_memory: bool,
    /// The token revocation store is per-process.
    pub revocation_in_memory:   bool,
    /// The SAML assertion replay store is per-process (#949). Behind more than one
    /// replica an assertion consumed by one is unknown to the others, so a captured
    /// `SAMLResponse` replays against a replica that has never seen its ID.
    pub saml_replay_in_memory:  bool,
}

impl SharedStateBackends {
    /// The names of every subsystem violating the distributed-state requirement.
    pub(super) fn per_process_subsystems(&self) -> Vec<&'static str> {
        let mut v = Vec::new();
        if self.pkce_in_memory {
            v.push("PKCE auth state ([security.pkce])");
        }
        if self.rate_limiter_in_memory {
            v.push("rate limiting ([security.rate_limiting])");
        }
        if self.revocation_in_memory {
            v.push("token revocation ([security.token_revocation])");
        }
        if self.saml_replay_in_memory {
            v.push("SAML assertion replay protection ([saml])");
        }
        v
    }
}

impl Server {
    #[cfg(feature = "auth")]
    /// Build a `StateEncryptionService` from `security.state_encryption` in the compiled
    /// schema, if the section is present and `enabled = true`.
    ///
    /// # Errors
    ///
    /// Returns `ServerError::ConfigError` when `enabled = true` but the key environment
    /// variable is absent or invalid.  The server must not start in this state.
    pub(super) fn state_encryption_from_schema(
        schema: &CompiledSchema,
    ) -> crate::Result<Option<Arc<crate::auth::state_encryption::StateEncryptionService>>> {
        use fraiseql_core::schema::{EncryptionAlgorithm as Named, KeySource};

        use crate::auth::state_encryption::{EncryptionAlgorithm, StateEncryptionService};

        let Some(section) = schema.security.as_ref().and_then(|s| s.state_encryption.as_ref())
        else {
            return Ok(None);
        };
        if !section.enabled {
            return Ok(None);
        }
        // Both enums are non-exhaustive: a variant the compiled schema gains is refused here
        // until it is mapped, rather than encrypting with some other algorithm or key.
        let algorithm = match &section.algorithm {
            Named::Chacha20Poly1305 => EncryptionAlgorithm::Chacha20Poly1305,
            Named::Aes256Gcm => EncryptionAlgorithm::Aes256Gcm,
            other => {
                return Err(ServerError::ConfigError(format!(
                    "[security.state_encryption] algorithm = \"{other}\" is not one this server \
                     encrypts with"
                )));
            },
        };
        if !matches!(section.key_source, KeySource::Env) {
            return Err(ServerError::ConfigError(format!(
                "[security.state_encryption] key_source = {:?} is not one this server reads",
                section.key_source
            )));
        }
        let key_env = section.key_env.as_deref().unwrap_or("STATE_ENCRYPTION_KEY");
        StateEncryptionService::new_from_env(key_env, algorithm)
            .map(|service| Some(Arc::new(service)))
            .map_err(|e| {
                ServerError::ConfigError(format!(
                    "state_encryption enabled but key env var '{key_env}' failed: {e}"
                ))
            })
    }

    /// Validate that distributed storage is configured when `FRAISEQL_REQUIRE_REDIS` is true.
    ///
    /// When `FRAISEQL_REQUIRE_REDIS` is true (a boolean in clap's grammar: `1`, `true`,
    /// `yes`, `on`; a value that is neither true nor false refuses boot), the server refuses
    /// to start if **any** running subsystem holding shared auth state — the PKCE state
    /// store, the rate limiter, or the token revocation manager — is per-process (#874).
    /// The gate used to inspect only the PKCE store, so the operator's explicit
    /// "all shared auth state is distributed" assertion verified one third of the claim:
    /// a logout revoked on one replica stayed accepted by the others, and per-IP limits
    /// ran at N times the configured rate.
    ///
    /// A subsystem that is *not running at all* is not a violation: absent state cannot
    /// diverge between replicas.
    ///
    /// # Errors
    ///
    /// Returns `ServerError::ConfigError` naming every per-process subsystem when the
    /// constraint is violated, or naming the variable when it is not a boolean.
    pub(super) fn check_redis_requirement(backends: &SharedStateBackends) -> crate::Result<()> {
        redis_requirement(std::env::var("FRAISEQL_REQUIRE_REDIS").ok().as_deref(), backends)
    }
}

/// [`Server::check_redis_requirement`] over the raw `FRAISEQL_REQUIRE_REDIS` value, a
/// boolean in clap's grammar.
pub(super) fn redis_requirement(
    raw: Option<&str>,
    backends: &SharedStateBackends,
) -> crate::Result<()> {
    if !fraiseql_guard::deployment::env_bool("FRAISEQL_REQUIRE_REDIS", raw, false)
        .map_err(ServerError::ConfigError)?
    {
        return Ok(());
    }
    let violations = backends.per_process_subsystems();
    if violations.is_empty() {
        return Ok(());
    }
    Err(ServerError::ConfigError(format!(
        "FraiseQL failed to start\n\n  FRAISEQL_REQUIRE_REDIS is true but the following \
         subsystems hold per-process state: {}.\n  In a multi-replica deployment that \
         means auth callbacks can fail across replicas, revoked tokens stay accepted by \
         other replicas, and rate limits multiply by the replica count.\n\n  To fix, give \
         each of them a shared backend:\n    [security.pkce]            redis_url_env = \
         \"REDIS_URL\"\n    [security.rate_limiting]   redis_url_env = \"REDIS_URL\"\n    \
         [security.token_revocation] backend = \"postgres\" (or redis_url_env = \"REDIS_URL\")\
         \n    [saml]                     uses the configured pool automatically; a \
         per-process replay store means Server was built programmatically without \
         one\n\n  To allow per-process state (single-replica only): unset \
         FRAISEQL_REQUIRE_REDIS or set it to false",
        violations.join(", ")
    )))
}

impl Server {
    /// Build the PKCE login's OIDC client from the compiled `auth.pkce` (the `[auth]`
    /// client group), when
    /// `[security.pkce]` is enabled.
    ///
    /// The client resolves the provider's discovery document here, at boot (#621). With
    /// PKCE disabled the provider is not contacted, and a declared client is reported as
    /// unused.
    ///
    /// # Errors
    ///
    /// With PKCE enabled, a `ConfigError` when the schema declares no client, or
    /// when the client cannot be built (see `OidcServerClient::from_compiled_schema`).
    /// Serving on would mount no `/auth/start` or `/auth/callback`.
    #[cfg(feature = "auth")]
    pub(super) async fn oidc_server_client_from_schema(
        schema: &CompiledSchema,
        pkce_enabled: bool,
    ) -> crate::Result<Option<Arc<crate::auth::OidcServerClient>>> {
        let declared = schema.auth.as_ref().is_some_and(|auth| auth.pkce.is_some());
        if !pkce_enabled {
            if declared {
                warn!(
                    "[auth] declares a PKCE client, but [security.pkce] is not enabled: no \
                     PKCE login is mounted, and the provider is not contacted"
                );
            }
            return Ok(None);
        }
        let schema_json = serde_json::to_value(schema).map_err(|e| {
            ServerError::ConfigError(format!(
                "[security.pkce] is enabled, but the compiled schema could not be read for \
                 its [auth] PKCE client: {e}"
            ))
        })?;
        match crate::auth::OidcServerClient::from_compiled_schema(&schema_json).await {
            Ok(Some(client)) => Ok(Some(client)),
            Ok(None) => Err(ServerError::ConfigError(
                "[security.pkce] enabled = true, but the schema declares no [auth] PKCE \
                 client: /auth/start and /auth/callback need one. Add discovery_url, \
                 client_id, client_secret_env and server_redirect_uri to [auth], or disable \
                 [security.pkce]"
                    .to_string(),
            )),
            Err(e) => Err(ServerError::ConfigError(format!(
                "[security.pkce] is enabled, but its login cannot start: {e}"
            ))),
        }
    }

    /// Build an `ErrorSanitizer` from the `security.error_sanitization` key in the
    /// compiled schema's security blob (if present).
    ///
    /// When the schema declares no explicit `error_sanitization` config, the default
    /// is **environment-aware** (H7): in production (`FRAISEQL_ENV` not
    /// `development`/`dev`) sanitization is enabled so a default deployment never
    /// leaks raw DB/SQL error text on 5xx; in development it stays disabled for
    /// verbose-error ergonomics. An explicit compiled config overrides either way.
    pub(super) fn error_sanitizer_from_schema(
        schema: &CompiledSchema,
        deployment: Deployment,
    ) -> Arc<crate::config::error_sanitization::ErrorSanitizer> {
        let compiled = schema.security.as_ref().and_then(|s| s.error_sanitization.clone());
        Arc::new(build_error_sanitizer(compiled, deployment))
    }

    /// Build a `TrustedDocumentStore` from `security.trusted_documents` in the
    /// compiled schema, if present and `enabled = true`.
    ///
    /// Any background hot-reload task spawned for the store is pushed onto
    /// `tasks` so the server can await its termination during graceful shutdown.
    ///
    /// # Errors
    ///
    /// Returns `ServerError::ConfigError` when trusted documents are asked for and
    /// would not be enforced: `enabled` with no `manifest_path`, or a manifest that
    /// cannot be loaded, or `persisted_queries_only` without enabled trusted documents.
    /// A server that booted without the store would accept every raw query.
    pub(super) fn trusted_docs_from_schema(
        schema: &CompiledSchema,
        tasks: &mut tokio::task::JoinSet<()>,
    ) -> crate::Result<Option<Arc<crate::trusted_documents::TrustedDocumentStore>>> {
        let Some(security) = schema.security.as_ref() else {
            return Ok(None);
        };

        // `[security] persisted_queries_only = true` forces the store into Strict mode
        // below, so it needs an enabled store to force.
        let persisted_queries_only = security.persisted_queries_only;

        let Some(cfg) = security.trusted_documents.as_ref().filter(|cfg| cfg.enabled) else {
            if persisted_queries_only {
                return Err(ServerError::ConfigError(
                    "security.persisted_queries_only = true needs [security.trusted_documents] \
                     with enabled = true and a manifest_path: without them no operation is \
                     restricted."
                        .to_string(),
                ));
            }
            return Ok(None);
        };

        let mode = effective_trusted_doc_mode(cfg.mode, persisted_queries_only);

        let Some(ref path) = cfg.manifest_path else {
            return Err(ServerError::ConfigError(
                "[security.trusted_documents] is enabled but sets no manifest_path, so no \
                 operation would be restricted. manifest_url only refreshes a manifest loaded \
                 from manifest_path."
                    .to_string(),
            ));
        };

        let store = crate::trusted_documents::TrustedDocumentStore::from_manifest_file(
            std::path::Path::new(path),
            mode,
        )
        .map_err(|e| {
            ServerError::ConfigError(format!(
                "[security.trusted_documents] is enabled but its manifest {path} cannot be \
                 loaded, so no operation would be restricted: {e}"
            ))
        })?;
        let store = Arc::new(store);
        if cfg.reload_interval_secs > 0 {
            if let Some(ref url) = cfg.manifest_url {
                Self::spawn_trusted_docs_reload(
                    Arc::clone(&store),
                    url.clone(),
                    cfg.reload_interval_secs,
                    tasks,
                );
            } else {
                warn!(
                    "trusted_documents.reload_interval_secs > 0 but no manifest_url set \
                     — hot-reload disabled (file-based manifests must be reloaded manually)"
                );
            }
        }
        info!(
            manifest = %path,
            mode = ?mode,
            "Trusted documents loaded"
        );
        Ok(Some(store))
    }

    /// Spawn a background task that periodically re-fetches the manifest from a URL.
    ///
    /// The spawned task is registered on `tasks` so the server can await its
    /// termination during graceful shutdown.
    pub(super) fn spawn_trusted_docs_reload(
        store: Arc<crate::trusted_documents::TrustedDocumentStore>,
        url: String,
        interval_secs: u64,
        tasks: &mut tokio::task::JoinSet<()>,
    ) {
        // SSRF guard: reject URLs that target private/loopback/link-local addresses.
        // The manifest URL is operator-configured, but a tampered compiled schema
        // could point it at internal services; block that at spawn time.
        if is_manifest_url_ssrf_blocked(&url) {
            tracing::error!(
                url = %fraiseql_guard::redact::Url(&url),
                "Trusted documents manifest URL targets a private/loopback address \
                 (SSRF protection) — hot-reload disabled"
            );
            return;
        }

        tasks.spawn(async move {
            const MANIFEST_FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
            /// Maximum byte size accepted for a hot-reloaded trusted-documents manifest.
            /// Matches the cap enforced for file-based manifests in `trusted_documents.rs`.
            const MAX_TRUSTED_DOCS_RESPONSE_BYTES: usize = 10 * 1024 * 1024; // 10 MiB

            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(interval_secs));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // Built once, outside the loop: a fresh `reqwest::Client` per tick
            // discards the connection pool and the TLS session cache, so every
            // poll paid a full handshake (#731).
            let client = manifest_client(
                MANIFEST_FETCH_TIMEOUT,
                fraiseql_guard::net::pinned::PinnedResolver::new(),
            );
            loop {
                ticker.tick().await;

                match client.get(&url).send().await {
                    Ok(resp) => {
                        let status = resp.status();
                        if status.is_success() {
                            match read_capped_body(resp, MAX_TRUSTED_DOCS_RESPONSE_BYTES).await {
                                Ok(body_bytes) => {
                                    #[derive(serde::Deserialize)]
                                    struct Manifest {
                                        documents: std::collections::HashMap<String, String>,
                                    }
                                    match serde_json::from_slice::<Manifest>(&body_bytes) {
                                        Ok(manifest) => {
                                            let count = manifest.documents.len();
                                            store.replace_documents(manifest.documents);
                                            info!(count, "Trusted documents manifest reloaded");
                                        },
                                        Err(e) => {
                                            warn!(error = %e, "Failed to parse trusted documents manifest");
                                        },
                                    }
                                },
                                Err(e) => {
                                    warn!(error = %e, "Failed to read trusted documents manifest response");
                                },
                            }
                        } else {
                            warn!(
                                %status,
                                url = %fraiseql_guard::redact::Url(&url),
                                "Trusted documents manifest fetch returned non-success — skipping reload"
                            );
                        }
                    },
                    Err(e) => {
                        warn!(
                            error = %e.without_url(),
                            url = %fraiseql_guard::redact::Url(&url),
                            "Failed to fetch trusted documents manifest"
                        );
                    },
                }
            }
        });
    }
}

// ── Trusted-documents enforcement mode (#379) ────────────────────────────────

/// Resolve the effective trusted-document enforcement mode.
///
/// `[security] persisted_queries_only = true` forces [`TrustedDocumentMode::Strict`]
/// — reject any operation that is not a persisted/trusted document — regardless of
/// the declared `[security.trusted_documents].mode`. This lets an operator lock the
/// server to persisted operations with a single top-level flag instead of having to
/// also set `mode = "strict"` (#379).
///
/// [`TrustedDocumentMode::Strict`]: crate::trusted_documents::TrustedDocumentMode::Strict
pub(super) const fn effective_trusted_doc_mode(
    declared_mode: fraiseql_core::schema::TrustedDocumentMode,
    persisted_queries_only: bool,
) -> crate::trusted_documents::TrustedDocumentMode {
    if persisted_queries_only
        || matches!(declared_mode, fraiseql_core::schema::TrustedDocumentMode::Strict)
    {
        crate::trusted_documents::TrustedDocumentMode::Strict
    } else {
        crate::trusted_documents::TrustedDocumentMode::Permissive
    }
}

// ── Error-sanitization secure default (H7) ───────────────────────────────────

/// Resolve the `ErrorSanitizer` for a deployment given the (optional) compiled
/// `error_sanitization` config and whether the server is running in production.
///
/// Precedence (H7 secure-by-default):
/// - An **explicit** compiled config always wins, in either environment — the operator opted in or
///   out deliberately.
/// - With **no** compiled config, the default is environment-aware: **enabled in production** (so a
///   default deployment does not render raw DB/SQL error text on 5xx) and **disabled in
///   development** (verbose errors aid local debugging).
///
/// `ErrorSanitizationConfig::default()` is the default of a *written* section, and is
/// enabled; an absent section is decided here, at the server boot seam.
pub(super) fn build_error_sanitizer(
    compiled: Option<crate::config::error_sanitization::ErrorSanitizationConfig>,
    deployment: Deployment,
) -> crate::config::error_sanitization::ErrorSanitizer {
    use crate::config::error_sanitization::{ErrorSanitizationConfig, ErrorSanitizer};
    match compiled {
        Some(cfg) => ErrorSanitizer::new(cfg),
        None if deployment.is_production() => ErrorSanitizer::new(ErrorSanitizationConfig {
            enabled: true,
            ..Default::default()
        }),
        None => ErrorSanitizer::disabled(),
    }
}

// ── PKCE state-encryption requirement (#360) ─────────────────────────────────

/// Enforce that PKCE is not served without `[security.state_encryption]`.
///
/// PKCE state tokens are sent to the OIDC provider; without state encryption they
/// travel as the raw 32-byte lookup key. In production this is a hard error so the
/// server does not serve `/auth/start` with a false "state encryption is enforced"
/// posture. In development (`FRAISEQL_ENV=development`/`dev`) it is downgraded to a
/// warning so local auth flows still work.
///
/// # Errors
///
/// Returns `ServerError::ConfigError` when `has_state_encryption` is false and
/// `deployment` is production.
#[cfg(feature = "auth")]
pub(super) fn pkce_state_encryption_check(
    has_state_encryption: bool,
    deployment: Deployment,
) -> crate::Result<()> {
    if has_state_encryption {
        return Ok(());
    }
    if deployment.is_production() {
        return Err(ServerError::ConfigError(
            concat!(
                "FraiseQL failed to start\n\n",
                "  [security.pkce] enabled = true but [security.state_encryption] is\n",
                "  missing or disabled. PKCE state tokens would be sent to the OIDC\n",
                "  provider unencrypted, so the documented \"state encryption is\n",
                "  enforced\" posture would be false.\n\n",
                "  To fix, enable state encryption:\n",
                "    [security.state_encryption]\n",
                "    enabled = true\n",
                // The reader is `fraiseql_auth::state_encryption`, which resolves
                // `key_env` and falls back to STATE_ENCRYPTION_KEY — never the
                // FRAISEQL_-prefixed name this message used to print (#1151).
                "    # 32-byte hex key supplied via STATE_ENCRYPTION_KEY\n",
                "    # (or set key_env to name a different variable)\n\n",
                "  For local development only:\n",
                "    Set FRAISEQL_ENV=development to downgrade this to a warning.",
            )
            .into(),
        ));
    }
    warn!(
        "pkce.enabled = true but state_encryption is disabled — PKCE state tokens are \
         sent to the OIDC provider unencrypted. Allowed only because \
         FRAISEQL_ENV=development; enable [security.state_encryption] before production."
    );
    Ok(())
}

// ── Failed-login lockout enforceability (#356) ────────────────────────────────

/// Reject a `failed_login_*` brute-force configuration the binary cannot enforce.
///
/// The off-the-shelf `fraiseql-server` binary performs no first-factor login of its
/// own: OIDC/JWT bearer tokens are validated cryptographically (first-factor auth is
/// delegated to the identity provider), API keys and admin bearer tokens are
/// high-entropy machine credentials (the admin paths already have their own
/// `admin_auth_max_failures` lockout), and TOTP MFA is a library-only feature that
/// `main.rs` never mounts. There is therefore no place to apply
/// `failed_login_max_attempts` / `failed_login_lockout_secs`.
///
/// When an operator tunes these away from the documented defaults they expect a
/// brute-force control the binary cannot provide, so in production this refuses to
/// boot (a silently-ignored security control is the exact failure mode #356
/// reports). Development mode (`FRAISEQL_ENV=development`/`dev`) downgrades it to a
/// warning. Untouched (default) values are accepted silently — they ride along with
/// any `[security.rate_limiting]` section and signal no intent.
///
/// # Errors
///
/// Returns `ServerError::ConfigError` when the values are non-default and
/// `deployment` is production.
pub(super) fn failed_login_lockout_check(
    max_attempts: u32,
    lockout_secs: u64,
    deployment: Deployment,
) -> crate::Result<()> {
    let tuned = max_attempts != crate::middleware::rate_limit::DEFAULT_FAILED_LOGIN_MAX_ATTEMPTS
        || lockout_secs != crate::middleware::rate_limit::DEFAULT_FAILED_LOGIN_LOCKOUT_SECS;
    if !tuned {
        return Ok(());
    }
    if deployment.is_production() {
        return Err(crate::ServerError::ConfigError(
            concat!(
                "FraiseQL failed to start\n\n",
                "  [security.rate_limiting] failed_login_max_attempts / failed_login_lockout_secs\n",
                "  are set, but the fraiseql-server binary performs no first-factor login and\n",
                "  cannot enforce a failed-login lockout. OIDC/JWT is validated cryptographically\n",
                "  (first-factor auth is delegated to your identity provider), and TOTP MFA is a\n",
                "  library-only feature this binary does not mount.\n\n",
                "  Enforce brute-force protection where the first factor is actually checked:\n",
                "    - at your identity provider (login attempt limits / lockout), or\n",
                "    - at the edge (nginx / Cloudflare / a WAF) in front of FraiseQL.\n\n",
                "  Then remove failed_login_max_attempts / failed_login_lockout_secs from\n",
                "  [security.rate_limiting] (per-IP / per-endpoint rate limits still apply).\n\n",
                "  For local development only:\n",
                "    Set FRAISEQL_ENV=development to downgrade this to a warning.",
            )
            .into(),
        ));
    }
    warn!(
        "[security.rate_limiting] failed_login_* is set but this binary performs no \
         first-factor login and cannot enforce a failed-login lockout. Allowed only because \
         FRAISEQL_ENV=development; enforce brute-force protection at your identity provider or \
         edge proxy. Per-IP / per-endpoint rate limits still apply."
    );
    Ok(())
}

/// Startup check for an unrestricted `X-Forwarded-For` trust posture (#609/#618).
///
/// When `trust_proxy_headers` is enabled but no CIDR range restricts which direct peers
/// may set `X-Forwarded-For` — the trust-every-proxy-by-omission posture — any client can
/// spoof its IP and bypass per-IP rate limiting (or poison IP-derived logging). In
/// **production** this refuses to boot (`ServerError::ConfigError`); in **development** it
/// downgrades to a warning, matching [`failed_login_lockout_check`].
///
/// Safe configurations return `Ok(())` with no warning: proxy trust off, or a **non-empty**
/// CIDR list — including `["0.0.0.0/0"]`, the sanctioned explicit "trust every proxy" opt-in,
/// a valid CIDR that `extract_real_ip` already treats as trust-all.
///
/// 2.13 shipped this as a deprecation warning promising a 2.14 refuse-to-boot (#618); this
/// is that promotion. Operators who genuinely want trust-all keep it working by writing
/// `trusted_proxy_cidrs = ["0.0.0.0/0"]` explicitly.
///
/// # Errors
///
/// Returns `ServerError::ConfigError` when `trust_proxy_headers = true`, the resolved CIDR
/// list is empty, and `deployment` is production.
/// Build a `PkceStateStore` from the compiled schema if `security.pkce.enabled = true`.
///
/// When `redis_url` is set and the `redis-pkce` feature is compiled in, initialises
/// a Redis-backed distributed store.
///
/// `deployment` is a parameter rather than an `env::var` read so the guards can
/// be exercised for both modes without mutating process-global state (mirrors
/// [`resolve_rate_limiter`]).
///
/// # Errors
///
/// Returns `ServerError::ConfigError` when:
///
/// * the `pkce` section is present but does not deserialize — a malformed section used to be a
///   warning that silently disabled PKCE, the #778 fail-open;
/// * `pkce.enabled = true` but `[security.state_encryption]` is missing or disabled in production
///   (#360) — PKCE state tokens would otherwise be sent to the OIDC provider as the raw,
///   unencrypted lookup key;
/// * `pkce.redis_url` is configured but the Redis store cannot be built — the URL is malformed, the
///   connection fails, or the `redis-pkce` feature is not compiled in — in production (#777). The
///   operator asked for distributed PKCE state; an in-memory store is not a degraded version of
///   that behind a load balancer, it is a broken login flow. Development mode downgrades this to a
///   warning.
#[cfg(feature = "auth")]
#[allow(clippy::cognitive_complexity)] // Reason: conditional backend selection (Redis vs in-memory) with feature-gated branches
pub(super) async fn pkce_store_from_schema_in(
    schema: &CompiledSchema,
    state_encryption: Option<&Arc<crate::auth::state_encryption::StateEncryptionService>>,
    deployment: Deployment,
) -> crate::Result<Option<Arc<crate::auth::PkceStateStore>>> {
    let Some(security) = schema.security.as_ref() else {
        return Ok(None);
    };
    let Some(cfg) = security.pkce.as_ref() else {
        return Ok(None);
    };
    if !cfg.enabled {
        return Ok(None);
    }

    // SECURITY (#360): PKCE state tokens are sent to the OIDC provider; without
    // [security.state_encryption] they travel as the raw 32-byte lookup key. Refuse
    // to boot in production rather than serve /auth/start with a false "state
    // encryption is enforced" posture; development mode downgrades this to a warning.
    pkce_state_encryption_check(state_encryption.is_some(), deployment)?;

    if matches!(cfg.code_challenge_method, fraiseql_core::schema::CodeChallengeMethod::Plain) {
        warn!(
            "pkce.code_challenge_method = \"plain\" is insecure. \
             Use \"S256\" in all production environments."
        );
    }

    let enc = state_encryption.cloned();
    let redis_url =
        configured_redis_url("pkce", cfg.redis_url.as_deref(), cfg.redis_url_env.as_deref())?;

    // Prefer the Redis backend when a Redis URL is configured and the feature is compiled in.
    #[cfg(feature = "redis-pkce")]
    if let Some(ref url) = redis_url {
        match crate::auth::PkceStateStore::new_redis(url, cfg.state_ttl_secs, enc.clone()).await {
            Ok(store) => {
                info!(redis_host = %redis_url::host_of(url), "PKCE state store: Redis backend");
                return Ok(Some(Arc::new(store)));
            },
            Err(e) => {
                redis_backend_unavailable_check(
                    "[security.pkce] redis_url",
                    &e.to_string(),
                    PKCE_REDIS_CONSEQUENCE,
                    deployment,
                )?;
            },
        }
    }

    #[cfg(not(feature = "redis-pkce"))]
    if redis_url.is_some() {
        redis_backend_unavailable_check(
            "[security.pkce] redis_url",
            "the `redis-pkce` Cargo feature is not compiled into this binary",
            PKCE_REDIS_CONSEQUENCE,
            deployment,
        )?;
    }

    if redis_url.is_none() {
        warn!(
            "PKCE state store: in-memory. In a multi-replica deployment, auth flows will fail \
             if /auth/start and /auth/callback hit different replicas. \
             Set [security.pkce] redis_url_env (or redis_url) to enable the Redis backend, \
             or FRAISEQL_REQUIRE_REDIS=1 to enforce it at startup."
        );
    }

    Ok(Some(Arc::new(crate::auth::PkceStateStore::new(cfg.state_ttl_secs, enc))))
}

/// What breaks when configured-Redis PKCE state silently lands in memory (#777).
#[cfg(feature = "auth")]
const PKCE_REDIS_CONSEQUENCE: &str = "PKCE login state would live only in this process's memory: \
     behind a load balancer, /auth/callback fails with \"state not found\" whenever it lands on a \
     different replica than /auth/start, and a restart drops every in-flight login";

/// Resolve the rate limiter both server constructors use.
///
/// Replaces a block that was duplicated verbatim in `builder.rs` and
/// `extensions.rs` and that carried two defects between them:
///
/// * the boot guards ran only inside `rate_limiter_from_schema`, so a `[rate_limiting]` table in
///   `fraiseql.toml` reached `RateLimiter::new` with no gate at all — `trust_proxy_headers = true`
///   and an empty `trusted_proxy_cidrs` booted happily in production and trusted every peer's
///   `X-Real-IP`, while the identical intent expressed in the compiled schema refused to boot
///   (#837); and
/// * the compiled schema won unconditionally, so the documented CLI > env > config precedence was
///   inverted and `FRAISEQL_RATE_LIMITING_ENABLED=false` could not turn throttling off (#774).
///
/// The policy comes from one file: the compiled schema's `[security.rate_limiting]` or the
/// server's `[rate_limiting]`, which share one type. Both present is refused rather than one
/// replacing the other. CLI/env overrides then apply over it, and the guards run on whatever
/// comes out.
///
/// # Errors
///
/// Returns `ServerError::ConfigError` when both files configure rate limiting, the
/// section is malformed, a CIDR does not parse, or a boot guard refuses the effective
/// configuration.
///
/// `deployment` is a parameter rather than an `env::var` read: the server reads it once,
/// and a test exercises both deployments without mutating process-global state.
pub(super) async fn resolve_rate_limiter(
    schema: &CompiledSchema,
    config: &crate::ServerConfig,
    deployment: Deployment,
) -> crate::Result<Option<Arc<RateLimiter>>> {
    let section = rate_limiting_section(schema, config)?;

    // The auth endpoint rules come from the section when there is one and from
    // the defaults when there is not: an absent section is not a decision to leave
    // sign-in unthrottled. Only `auth_rules_enabled = false`, written, turns them off.
    let auth_rules = section.clone().unwrap_or_default();
    auth_rule_budgets_check(&auth_rules)?;

    let effective = effective_rate_limit_config(section.as_ref(), config, deployment)?;
    bucket_cap_check(&effective)?;

    if !effective.enabled {
        if !auth_rules.auth_rules_enabled {
            info!("Rate limiting disabled by configuration, auth endpoint rules included");
            return Ok(None);
        }
        info!("Global rate limit off; the auth endpoint rules still apply");
    } else {
        zero_global_budget_check(&effective)?;
    }

    // Re-check: an override can turn proxy-header trust on over a base that was
    // clean, and a guard that only ran on the base would miss it. It guards the auth
    // rules too: they key on the same client address.
    proxy_trust_check_parsed(
        effective.trust_proxy_headers,
        &effective.trusted_proxy_cidrs,
        deployment,
    )?;

    let limiter = build_rate_limiter(effective, &auth_rules, section.as_ref(), deployment).await?;
    Ok(Some(Arc::new(limiter)))
}

/// The rate limit that takes effect: the one configured section, which faces the guards
/// whichever file it came from, with the CLI and environment values applied.
fn effective_rate_limit_config(
    section: Option<&crate::middleware::RateLimitingSecurityConfig>,
    config: &crate::ServerConfig,
    deployment: Deployment,
) -> crate::Result<crate::middleware::RateLimitConfig> {
    let overrides = &config.rate_limit_overrides;
    let mut effective = match section {
        Some(sec) => rate_limit_config_checked(sec, deployment)?,
        // Nothing configured anywhere. An override may still switch it on, in which
        // case the defaults apply; otherwise the global limit is off and only the auth
        // rules run.
        None if overrides.enables() => crate::middleware::RateLimitConfig::default(),
        None => crate::middleware::RateLimitConfig {
            enabled: false,
            ..crate::middleware::RateLimitConfig::default()
        },
    };
    if let Some(server_table) = &config.rate_limiting {
        effective.cleanup_interval_secs = server_table.cleanup_interval_secs;
    }
    overrides.apply_to(&mut effective);
    Ok(effective)
}

/// How the transports that key a client by its address read it: the proxy trust the
/// rate limit takes effect with, whether or not any limit is on.
///
/// # Errors
///
/// The rate limiter's own boot refusals: a section the guards refuse, or proxy-header
/// trust a deployment may not have.
pub(super) fn resolve_client_address(
    schema: &CompiledSchema,
    config: &crate::ServerConfig,
    deployment: Deployment,
) -> crate::Result<crate::middleware::ClientAddress> {
    let section = rate_limiting_section(schema, config)?;
    let effective = effective_rate_limit_config(section.as_ref(), config, deployment)?;
    proxy_trust_check_parsed(
        effective.trust_proxy_headers,
        &effective.trusted_proxy_cidrs,
        deployment,
    )?;
    Ok(crate::middleware::ClientAddress::new(
        effective.trust_proxy_headers,
        &effective.trusted_proxy_cidrs,
    ))
}

/// Refuse a global limit whose budget is zero.
fn zero_global_budget_check(effective: &crate::middleware::RateLimitConfig) -> crate::Result<()> {
    // A limiter enabled with a budget of zero denies every request. Nobody configures
    // that on purpose — it is what a producer omitting `requests_per_second` used to
    // yield, since the consumer struct's derived `Default` made the missing key `0`
    // (#893). Refusing is the difference between a boot error naming the key and a
    // deployment that 429s all traffic with a healthy-looking startup log.
    if effective.rps_per_ip == 0 || effective.burst_size == 0 {
        return Err(crate::ServerError::ConfigError(format!(
            "rate limiting is enabled but its budget is zero (requests_per_second = {}, \
             burst_size = {}), \
             so every request would be rejected. Set a positive requests_per_second and \
             burst_size, or disable rate limiting.",
            effective.rps_per_ip, effective.burst_size
        )));
    }
    Ok(())
}

/// Refuse a bucket cap of zero, with the global limit on or off.
///
/// Every limiter map evicts a bucket when it holds `max_buckets` of them, so with a cap of
/// zero each new client key evicts another key's bucket before taking its own and no
/// bucket lasts. The auth endpoint rules keep theirs under the same cap when the global
/// limit is off, so the refusal does not wait for `enabled`.
fn bucket_cap_check(effective: &crate::middleware::RateLimitConfig) -> crate::Result<()> {
    if effective.max_buckets == 0 {
        return Err(crate::ServerError::ConfigError(format!(
            "rate limiting max_buckets = 0 would evict a bucket on every new client, so no \
             limit would hold. Set a positive max_buckets (the default is {}).",
            fraiseql_core::schema::DEFAULT_RATE_LIMIT_MAX_BUCKETS
        )));
    }
    Ok(())
}

/// Refuse an auth endpoint budget of zero.
///
/// A zero used to drop its rule, so writing `0` meant "unlimited": the opposite of
/// how it reads, and the permissive value reached by omission rather than by choice.
/// The one way to switch the rules off is `auth_rules_enabled = false`.
fn auth_rule_budgets_check(
    sec: &crate::middleware::RateLimitingSecurityConfig,
) -> crate::Result<()> {
    // The budgets a handler spends itself run whether or not the endpoint rules do, so
    // `auth_rules_enabled = false` does not excuse a zero in them.
    let handler_budgets: [(&str, u64); 4] = [
        ("auth_mfa_verify_max_requests", u64::from(sec.auth_mfa_verify_max_requests)),
        ("auth_mfa_verify_window_secs", sec.auth_mfa_verify_window_secs),
        (
            "graphql_validation_error_max_requests",
            u64::from(sec.graphql_validation_error_max_requests),
        ),
        ("graphql_validation_error_window_secs", sec.graphql_validation_error_window_secs),
    ];
    if let Some((key, _)) = handler_budgets.iter().find(|(_, v)| *v == 0) {
        return Err(crate::ServerError::ConfigError(format!(
            "[security.rate_limiting] {key} = 0. A zero does not mean unlimited: the budget \
             needs a positive count and window."
        )));
    }
    if !sec.auth_rules_enabled {
        return Ok(());
    }
    let budgets: [(&str, u64); 16] = [
        ("auth_start_max_requests", u64::from(sec.auth_start_max_requests)),
        ("auth_start_window_secs", sec.auth_start_window_secs),
        ("auth_callback_max_requests", u64::from(sec.auth_callback_max_requests)),
        ("auth_callback_window_secs", sec.auth_callback_window_secs),
        ("auth_refresh_max_requests", u64::from(sec.auth_refresh_max_requests)),
        ("auth_refresh_window_secs", sec.auth_refresh_window_secs),
        ("auth_logout_max_requests", u64::from(sec.auth_logout_max_requests)),
        ("auth_logout_window_secs", sec.auth_logout_window_secs),
        ("auth_otp_send_max_requests", u64::from(sec.auth_otp_send_max_requests)),
        ("auth_otp_send_window_secs", sec.auth_otp_send_window_secs),
        ("auth_otp_verify_max_requests", u64::from(sec.auth_otp_verify_max_requests)),
        ("auth_otp_verify_window_secs", sec.auth_otp_verify_window_secs),
        ("auth_password_max_requests", u64::from(sec.auth_password_max_requests)),
        ("auth_password_window_secs", sec.auth_password_window_secs),
        (
            "auth_anonymous_signup_max_requests",
            u64::from(sec.auth_anonymous_signup_max_requests),
        ),
        ("auth_anonymous_signup_window_secs", sec.auth_anonymous_signup_window_secs),
    ];
    match budgets.iter().find(|(_, v)| *v == 0) {
        Some((key, _)) => Err(crate::ServerError::ConfigError(format!(
            "[security.rate_limiting] {key} = 0. A zero does not mean unlimited: every auth \
             endpoint rule needs a positive budget and window. To switch the auth endpoint \
             rules off, write auth_rules_enabled = false."
        ))),
        None => Ok(()),
    }
}

/// Construct the limiter, choosing the Redis or in-memory backend.
///
/// # Errors
///
/// Returns `ServerError::ConfigError` when `redis_url` is configured but the Redis
/// backend cannot be built and `deployment` is production (#770/#777 class): the
/// operator asked for one shared budget across replicas, and an in-memory fallback
/// enforces N times the configured rate while the startup log reads healthy.
async fn build_rate_limiter(
    config: crate::middleware::RateLimitConfig,
    auth_rules: &crate::middleware::RateLimitingSecurityConfig,
    sec: Option<&crate::middleware::RateLimitingSecurityConfig>,
    deployment: Deployment,
) -> crate::Result<RateLimiter> {
    let with_rules = |limiter: RateLimiter| limiter.with_path_rules_from_security(auth_rules);

    let redis_url = match sec {
        Some(s) => configured_redis_url(
            "rate_limiting",
            s.redis_url.as_deref(),
            s.redis_url_env.as_deref(),
        )?,
        None => None,
    };

    #[cfg(feature = "redis-rate-limiting")]
    if let Some(url) = redis_url.as_deref() {
        match RateLimiter::new_redis(url, config.clone()).await {
            Ok(rl) => {
                info!(
                    redis_host = %redis_url::host_of(url),
                    rps_per_ip = config.rps_per_ip,
                    burst_size = config.burst_size,
                    "Rate limiting: using Redis distributed backend"
                );
                return Ok(with_rules(rl));
            },
            Err(e) => {
                redis_backend_unavailable_check(
                    "[security.rate_limiting] redis_url",
                    &e.to_string(),
                    RATE_LIMIT_REDIS_CONSEQUENCE,
                    deployment,
                )?;
            },
        }
    }

    #[cfg(not(feature = "redis-rate-limiting"))]
    if redis_url.is_some() {
        redis_backend_unavailable_check(
            "[security.rate_limiting] redis_url",
            "the `redis-rate-limiting` Cargo feature is not compiled into this binary",
            RATE_LIMIT_REDIS_CONSEQUENCE,
            deployment,
        )?;
    }

    info!(
        rps_per_ip = config.rps_per_ip,
        burst_size = config.burst_size,
        "Rate limiting: using in-memory backend"
    );
    Ok(with_rules(RateLimiter::new(config)))
}

/// The Redis URL `[security.<section>]` names, reading `redis_url_env` from the process
/// environment.
///
/// # Errors
///
/// Returns `ServerError::ConfigError` naming the key and variable, never a value, when the
/// section names its URL both ways or the variable is unset or empty.
pub fn configured_redis_url(
    section: &str,
    url: Option<&str>,
    url_env: Option<&str>,
) -> crate::Result<Option<String>> {
    redis_url::resolve(section, url, url_env, |name| std::env::var(name).ok())
        .map_err(crate::ServerError::ConfigError)
}

/// What breaks when configured-Redis rate limiting silently lands in memory.
const RATE_LIMIT_REDIS_CONSEQUENCE: &str = "rate-limit budgets would be tracked per process, so a \
     deployment of N replicas enforces N times the configured rate while every replica's \
     startup log reads healthy";

/// Read `security.rate_limiting` out of the compiled schema.
///
/// The section is a typed field on `SecurityConfig` (#977), so a malformed or
/// misspelled section is a **load** error before this function is reached — the
/// history matters: an earlier string lookup ended in `.ok()`, which turned any
/// type mismatch into `None`, indistinguishable from "no rate limiting
/// configured", so the server booted with throttling silently off *and* skipped
/// the `#609`/`#618` proxy-trust and `#356` failed-login boot guards that live
/// behind this parse (#778).
fn rate_limiting_from_schema(
    schema: &CompiledSchema,
) -> Option<crate::middleware::RateLimitingSecurityConfig> {
    schema.security.as_ref().and_then(|s| s.rate_limiting.clone())
}

/// The rate-limit policy, from whichever of the two files configures it.
///
/// # Errors
///
/// Returns `ServerError::ConfigError` when both do: the compiled section used to replace the
/// server's table whole, with no message, so the table's values did nothing.
pub(super) fn rate_limiting_section(
    schema: &CompiledSchema,
    config: &crate::ServerConfig,
) -> crate::Result<Option<crate::middleware::RateLimitingSecurityConfig>> {
    match (rate_limiting_from_schema(schema), &config.rate_limiting) {
        (Some(_), Some(_)) => Err(crate::ServerError::ConfigError(
            "rate limiting is configured twice: the compiled schema carries \
             `[security.rate_limiting]` (from fraiseql.toml) and the server's configuration \
             file has a `[rate_limiting]` table. Neither replaces the other; keep one of them. \
             They take the same keys."
                .to_string(),
        )),
        (Some(compiled), None) => Ok(Some(compiled)),
        (None, server_table) => Ok(server_table.as_ref().map(|table| table.policy.clone())),
    }
}

/// Lower a security-block rate-limit section onto a `RateLimitConfig`, running every
/// boot guard that applies to it.
///
/// The single place the `#356` failed-login and `#609`/`#618` proxy-trust checks run,
/// so that a config reaching the limiter by any route faces the same gate.
///
/// # Errors
///
/// Returns `ServerError::ConfigError` when a CIDR does not parse, when
/// `trust_proxy_headers` is on without a trusted-proxy list in production, or when
/// the `failed_login_*` settings are tuned away from their defaults in production.
fn rate_limit_config_checked(
    sec: &crate::middleware::RateLimitingSecurityConfig,
    deployment: Deployment,
) -> crate::Result<crate::middleware::RateLimitConfig> {
    // SECURITY (#356): the binary performs no first-factor login, so it cannot
    // honour failed_login_max_attempts / failed_login_lockout_secs. Refuse to
    // boot in production when an operator has tuned them away from the defaults
    // (development downgrades to a warning).
    failed_login_lockout_check(
        sec.failed_login_max_attempts,
        sec.failed_login_lockout_secs,
        deployment,
    )?;

    // Parse before checking. `proxy_trust_check` reads the *string* list, so an
    // unparseable entry would make it look non-empty while the parsed list the
    // middleware actually consults came out empty — trusting every peer.
    let config = crate::middleware::RateLimitConfig::try_from_security_config(sec)
        .map_err(crate::ServerError::ConfigError)?;

    // Refuse to boot in production when trust_proxy_headers is enabled without
    // restricting which IPs are trusted proxies — any client could then spoof
    // X-Forwarded-For and bypass per-IP rate limits (#609/#618). Explicit
    // ["0.0.0.0/0"] opts into trust-all deliberately; development downgrades to a warning.
    proxy_trust_check_parsed(config.trust_proxy_headers, &config.trusted_proxy_cidrs, deployment)?;

    Ok(config)
}

/// Refuse `[debug] database_explain` in production.
///
/// With it, the explain endpoint runs `EXPLAIN` against the database for any text an
/// operator token sends it: a development aid, not a production surface. It takes effect
/// only with `[debug] enabled`, so that is what is judged. Development downgrades the
/// refusal to a warning.
///
/// # Errors
///
/// `ServerError::ConfigError` when both keys are on and `deployment` is production.
pub(super) fn database_explain_check(
    debug: Option<&fraiseql_core::schema::DebugConfig>,
    deployment: Deployment,
) -> crate::Result<()> {
    if !debug.is_some_and(|debug| debug.enabled && debug.database_explain) {
        return Ok(());
    }
    if deployment.is_production() {
        return Err(crate::ServerError::ConfigError(
            concat!(
                "FraiseQL failed to start\n\n",
                "  [debug] enabled = true and database_explain = true: the explain endpoint\n",
                "  would run EXPLAIN against the database for any text it is sent. It is a\n",
                "  development aid.\n\n",
                "  To fix, turn it off for this deployment:\n",
                "    [debug]\n",
                "    database_explain = false\n\n",
                "  For local development only:\n",
                "    Set FRAISEQL_ENV=development to downgrade this to a warning.",
            )
            .into(),
        ));
    }
    warn!(
        "[debug] database_explain is on: the explain endpoint runs EXPLAIN against the \
         database. A production deployment refuses to start with it."
    );
    Ok(())
}

/// [`proxy_trust_check`] over the parsed CIDR list the middleware will actually use.
pub(super) fn proxy_trust_check_parsed(
    trust_proxy_headers: bool,
    trusted_proxy_cidrs: &[ipnet::IpNet],
    deployment: Deployment,
) -> crate::Result<()> {
    let as_strings: Vec<String> = trusted_proxy_cidrs.iter().map(ToString::to_string).collect();
    proxy_trust_check(trust_proxy_headers, Some(&as_strings), deployment)
}

pub(super) fn proxy_trust_check(
    trust_proxy_headers: bool,
    trusted_proxy_cidrs: Option<&[String]>,
    deployment: Deployment,
) -> crate::Result<()> {
    let trust_all_by_omission =
        trust_proxy_headers && trusted_proxy_cidrs.is_none_or(<[String]>::is_empty);
    if !trust_all_by_omission {
        return Ok(());
    }
    if deployment.is_production() {
        return Err(crate::ServerError::ConfigError(
            concat!(
                "FraiseQL failed to start\n\n",
                "  [security.rate_limiting] trust_proxy_headers = true, but trusted_proxy_cidrs\n",
                "  is empty or unset. Every direct peer would be trusted to set X-Forwarded-For,\n",
                "  so any client could spoof its IP and bypass per-IP rate limiting (and poison\n",
                "  IP-derived logging).\n\n",
                "  Restrict which peers are trusted proxies:\n",
                "    trusted_proxy_cidrs = [\"10.0.0.0/8\"]   # your load balancer / proxy ranges\n\n",
                "  Or, to keep trusting every proxy on purpose, opt in explicitly:\n",
                "    trusted_proxy_cidrs = [\"0.0.0.0/0\"]\n\n",
                "  For local development only:\n",
                "    Set FRAISEQL_ENV=development to downgrade this to a warning.",
            )
            .into(),
        ));
    }
    warn!(
        "[security.rate_limiting] trust_proxy_headers = true but trusted_proxy_cidrs is empty. \
         Any client can spoof X-Forwarded-For and bypass per-IP rate limits. Allowed only \
         because FRAISEQL_ENV=development; set trusted_proxy_cidrs to your proxy ranges (e.g. \
         [\"10.0.0.0/8\"]), or [\"0.0.0.0/0\"] to keep trusting every proxy explicitly."
    );
    Ok(())
}

// ── Configured Redis backend unavailable (#770 / #777) ───────────────────────

/// Refuse a configured-but-unavailable Redis backend instead of silently
/// downgrading to in-memory state.
///
/// An operator who configured a Redis URL asked for state shared across
/// replicas. Whatever the subsystem — PKCE login state, rate-limit budgets,
/// token revocation — a per-process fallback is not a degraded version of that
/// service; it is a silently absent one wearing a healthy startup log. The only
/// sanctioned fallback is an explicit one: remove the Redis configuration, or
/// declare a development environment.
///
/// In production this is a hard error so the server refuses to boot; in
/// development (`FRAISEQL_ENV=development`/`dev`) it is downgraded to a warning
/// so local runs still come up. Pure and race-free like its siblings
/// ([`pkce_state_encryption_check`], [`observer_transport_check`]): the caller
/// passes the deployment mode, the config key it read, the failure cause, and
/// the subsystem-specific consequence line.
///
/// # Errors
///
/// Returns `ServerError::ConfigError` when `deployment` is production.
pub fn redis_backend_unavailable_check(
    config_key: &str,
    cause: &str,
    consequence: &str,
    deployment: Deployment,
) -> crate::Result<()> {
    if deployment.is_production() {
        return Err(crate::ServerError::ConfigError(format!(
            "FraiseQL failed to start\n\n  \
             {config_key} is configured but the Redis backend is unavailable: {cause}.\n\n  \
             Falling back to in-memory would silently disable what the configuration \
             promises:\n  {consequence}.\n\n  \
             To fix, choose one:\n    \
             - make Redis reachable at the configured URL (and build with the matching \
             Cargo feature)\n    \
             - remove the Redis URL from {config_key} to accept per-process, \
             single-replica state\n\n  \
             For local development only:\n    \
             Set FRAISEQL_ENV=development to downgrade this to a warning."
        )));
    }
    warn!(
        config_key,
        cause,
        "configured Redis backend is unavailable — falling back to in-memory. {consequence}. \
         Allowed only because FRAISEQL_ENV=development."
    );
    Ok(())
}

// ── Observer transport selection (#350) ──────────────────────────────────────

/// Reject a configured observer transport the binary cannot run.
///
/// The off-the-shelf binary ships with PostgreSQL LISTEN/NOTIFY always
/// available; NATS `JetStream` is gated behind the `observers-nats` feature and
/// needs a broker URL. When an operator selects `transport = "nats"` (via
/// `[observers.runtime.transport]` or `FRAISEQL_OBSERVER_TRANSPORT`) but the
/// binary cannot actually run it — the feature is not compiled in, or no URL is
/// configured — the server must say so loudly rather than silently fall back to
/// PostgreSQL and serve with a false "running on NATS" posture (the #350 bug).
///
/// In production this is a hard error so the server refuses to boot; in
/// development (`FRAISEQL_ENV=development`/`dev`) it is downgraded to a warning
/// so local runs still come up (on PostgreSQL). `Postgres` and the testing-only
/// `InMemory` transport need no broker and are always accepted. A future
/// (`#[non_exhaustive]`) transport the binary does not understand is treated as
/// unsupported.
///
/// This is a pure, race-free decision function (mirrors
/// [`pkce_state_encryption_check`] and [`failed_login_lockout_check`]): the
/// caller supplies the resolved transport, whether the feature is compiled in,
/// whether a NATS URL is present, and the production flag.
///
/// # Errors
///
/// Returns `ServerError::ConfigError` when a non-Postgres transport cannot run
/// and `deployment` is production.
#[cfg(feature = "observers")]
pub(super) fn observer_transport_check(
    kind: fraiseql_observers::config::TransportKind,
    compiled_in: bool,
    nats_url_present: bool,
    deployment: Deployment,
) -> crate::Result<()> {
    use fraiseql_observers::config::TransportKind;

    // Postgres (default) and the in-memory testing transport need no broker.
    match kind {
        TransportKind::Postgres | TransportKind::InMemory => return Ok(()),
        TransportKind::Nats => {},
        // A transport variant added in a future fraiseql-observers release that
        // this binary was not built to drive: refuse it rather than guess.
        _ => {
            return refuse_or_warn_transport(
                deployment,
                UNKNOWN_TRANSPORT_MSG,
                UNKNOWN_TRANSPORT_WARN,
            );
        },
    }

    if !compiled_in {
        return refuse_or_warn_transport(deployment, NATS_NOT_COMPILED_MSG, NATS_NOT_COMPILED_WARN);
    }
    if !nats_url_present {
        return refuse_or_warn_transport(deployment, NATS_NO_URL_MSG, NATS_NO_URL_WARN);
    }
    Ok(())
}

#[cfg(feature = "observers")]
const NATS_NOT_COMPILED_MSG: &str = concat!(
    "FraiseQL failed to start\n\n",
    "  fraiseql.toml [observers] backend = \"nats\" (or\n",
    "  FRAISEQL_OBSERVER_TRANSPORT=nats) was selected, but this binary was not\n",
    "  built with NATS support, so the observer runtime cannot run on NATS and\n",
    "  would silently fall back to PostgreSQL LISTEN/NOTIFY.\n\n",
    "  To fix, build/run a binary with the NATS transport compiled in:\n",
    "    cargo build -p fraiseql-server --features observers-nats\n\n",
    "  Or select the PostgreSQL transport in fraiseql.toml and recompile:\n",
    "    [observers]\n",
    "    backend = \"postgres\"\n\n",
    "  For local development only:\n",
    "    Set FRAISEQL_ENV=development to downgrade this to a warning (runs on PostgreSQL).",
);

#[cfg(feature = "observers")]
const NATS_NOT_COMPILED_WARN: &str = "observer transport = \"nats\" selected but this binary lacks the observers-nats feature; \
     the observer runtime will run on PostgreSQL. Allowed only because FRAISEQL_ENV=development; \
     build with --features observers-nats before production.";

#[cfg(feature = "observers")]
const NATS_NO_URL_MSG: &str = concat!(
    "FraiseQL failed to start\n\n",
    "  fraiseql.toml [observers] backend = \"nats\" was selected, but no NATS\n",
    "  broker URL is configured, so the observer runtime cannot connect.\n\n",
    "  To fix, set the broker URL in fraiseql.toml and recompile:\n",
    "    [observers]\n",
    "    nats_url = \"nats://your-broker:4222\"\n",
    "  (or export FRAISEQL_NATS_URL).\n\n",
    "  For local development only:\n",
    "    Set FRAISEQL_ENV=development to downgrade this to a warning (runs on PostgreSQL).",
);

#[cfg(feature = "observers")]
const NATS_NO_URL_WARN: &str = "observer transport = \"nats\" selected but no NATS broker URL is configured; the observer \
     runtime will run on PostgreSQL. Allowed only because FRAISEQL_ENV=development; set \
     fraiseql.toml [observers] nats_url before production.";

#[cfg(feature = "observers")]
const UNKNOWN_TRANSPORT_MSG: &str = concat!(
    "FraiseQL failed to start\n\n",
    "  The observer transport selected is one this binary\n",
    "  does not know how to run. Upgrade fraiseql-server, or select a supported\n",
    "  transport (\"postgres\" or \"nats\").\n\n",
    "  For local development only:\n",
    "    Set FRAISEQL_ENV=development to downgrade this to a warning (runs on PostgreSQL).",
);

#[cfg(feature = "observers")]
const UNKNOWN_TRANSPORT_WARN: &str = "observer transport selection is not supported by this binary; the observer runtime will run \
     on PostgreSQL. Allowed only because FRAISEQL_ENV=development; upgrade fraiseql-server or \
     select a supported transport before production.";

/// Either refuse to boot (production) or warn and continue on PostgreSQL (dev).
#[cfg(feature = "observers")]
fn refuse_or_warn_transport(
    deployment: Deployment,
    prod_msg: &'static str,
    dev_warn: &'static str,
) -> crate::Result<()> {
    if deployment.is_production() {
        return Err(crate::ServerError::ConfigError(prod_msg.into()));
    }
    warn!("{dev_warn}");
    Ok(())
}

/// Read a response body, refusing as soon as it exceeds `max_bytes`.
///
/// `Response::bytes()` buffers the **whole** body and only then can the caller
/// check its size, so a hostile or misbehaving manifest server could make the
/// server allocate arbitrarily much before the 10 `MiB` cap was consulted (#731).
/// Streaming the chunks and bailing at the ceiling makes the cap an actual limit
/// on memory rather than a post-hoc verdict — the `Content-Length` header is only
/// an advisory pre-check because a chunked response has none.
async fn read_capped_body(
    response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    if let Some(declared) = response.content_length() {
        if declared > max_bytes as u64 {
            return Err(format!("response declares {declared} bytes, max {max_bytes}"));
        }
    }
    let mut body = Vec::new();
    let mut response = response;
    while let Some(chunk) = response.chunk().await.map_err(|e| e.without_url().to_string())? {
        if body.len() + chunk.len() > max_bytes {
            return Err(format!("response exceeds {max_bytes} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

// ── SSRF guard for manifest hot-reload URL ────────────────────────────────────

/// Returns `true` when `url` resolves to a private, loopback, or link-local
/// address that the server must not fetch (SSRF protection).
///
/// The address ranges are [`fraiseql_guard::net`]'s, shared with every other
/// outbound guard. The copy this replaced claimed to use "the same pattern as the
/// federation and Vault SSRF guards" and had in fact drifted from both: it missed
/// CGNAT, `0.0.0.0/8`, `IPv6` link-local and every `IPv4`-mapped form, so
/// `http://[::ffff:169.254.169.254]/manifest.json` was accepted.
/// The client the trusted-documents manifest is polled with. The URL check covers the URL
/// configured, so the client follows no redirect: a 3xx is the server's answer, logged as
/// a status that is not a success, and the reload skipped.
///
/// The URL check sees the host as written; a name is checked here instead, on every
/// lookup the client makes, by `resolver`, and the client connects only to the addresses
/// that passed. It uses no proxy: through one, the proxy would resolve the name
/// unchecked.
pub(super) fn manifest_client(
    timeout: std::time::Duration,
    resolver: fraiseql_guard::net::pinned::PinnedResolver,
) -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(std::sync::Arc::new(resolver))
        .no_proxy()
        .build()
        .expect("reqwest client with timeout should always build")
}

pub(super) fn is_manifest_url_ssrf_blocked(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        // Unparseable URL — block it; the actual fetch would fail anyway.
        return true;
    };
    let Some(host) = parsed.host_str() else {
        return true;
    };
    fraiseql_guard::net::blocked_host_reason(host).is_some()
}

/// Refuse to boot when a multi-tenant schema cannot isolate its tenants.
///
/// This is the static half of the gate — declarations only, no database access.
/// Multi-tenant + caching + no RLS declaration is a hard refusal: cache keys carry
/// no tenant, so isolation rests entirely on RLS producing different WHERE clauses
/// per caller. Without it, two tenants issuing the same query share one cache entry.
///
/// It lives here, and every constructor calls it, because it previously existed
/// twice inline (`Server::new` and `with_relay_pagination`) and **not at all** in
/// `with_flight_service`. That drift was invisible while the gate was dead: nothing
/// could set `security.multi_tenant`, so `is_multi_tenant()` was universally false
/// and all three constructors behaved identically (#758). Giving the flag a producer
/// makes the drift live, so the duplication had to go with it.
///
/// # Errors
///
/// Returns `ServerError::ConfigError` when the schema is multi-tenant, caching is
/// on, and no RLS is declared.
pub fn tenant_isolation_declaration_check(
    schema: &CompiledSchema,
    cache_enabled: bool,
) -> crate::Result<()> {
    if !cache_enabled || schema.has_rls_configured() {
        return Ok(());
    }

    if schema.is_multi_tenant() {
        return Err(crate::ServerError::ConfigError(format!(
            "Cache is enabled for a multi-tenant schema (tenancy.mode = {}) but no \
             Row-Level Security is declared. Cache keys do not carry a tenant, so two \
             tenants issuing the same query would share one cached response. In \
             fraiseql.toml either declare `[security.rls] enabled = true` (and define the \
             policies in the database), disable caching with `cache_enabled = false` in the \
             server configuration, or \
             set `[security] multi_tenant = false` with `[tenancy] mode = \"none\"` to \
             acknowledge single-tenant mode.",
            schema.tenancy_mode()
        )));
    }

    // Single-tenant with cache and no RLS: safe, but warn in case of misconfiguration.
    warn!(
        "Query-result caching is enabled but no Row-Level Security is declared in the \
         compiled schema. This is safe for single-tenant deployments. For multi-tenant \
         deployments, declare `[security.rls] enabled = true` and set `[security] \
         multi_tenant = true`."
    );
    Ok(())
}

/// Build the query-result cache and wrap the adapter in it — the one place any
/// constructor decides what `cache_enabled` means.
///
/// Three constructors used to make this decision independently, and they disagreed:
/// `Server::new` logged the cache state, `with_relay_pagination` did not, and
/// `with_flight_service` built no cache at all, so `cache_enabled = true` was accepted
/// and silently ignored on the arrow boot path (#889). That is the #750 builder-drift
/// shape: a decision duplicated per constructor drifts, and the constructor nobody
/// reads is the one that loses a step.
///
/// Runs, in order, every gate that depends on the effective cache state:
/// [`tenant_isolation_declaration_check`], [`warn_on_inert_cache_ttls`], and
/// [`verify_declared_rls`] against the live catalog.
///
/// The adapter is unwrapped from its `Arc` when this is its only handle and cloned
/// otherwise. A `DatabaseAdapter + Clone` is a pool handle — `PostgresAdapter` clones
/// share one `deadpool` `Pool` — so the clone costs a refcount bump, and the arrow
/// path genuinely holds a second handle: `main.rs` passes the same adapter to
/// `create_flight_service`. The previous `Arc::into_inner(...).expect(...)` would have
/// panicked at boot there.
///
/// # Errors
///
/// Returns `ServerError::ConfigError` when the schema is multi-tenant and caching
/// cannot be made safe for it, or when a declared RLS posture is not true of the
/// live database.
pub(super) async fn build_cached_adapter<A: DatabaseAdapter + Clone + Send + Sync + 'static>(
    schema: &CompiledSchema,
    cache_enabled: bool,
    cross_instance: crate::server_config::CacheCrossInstance,
    adapter: Arc<A>,
) -> crate::Result<(
    fraiseql_core::cache::CachedDatabaseAdapter<A>,
    fraiseql_core::cache::CacheConfig,
    Option<super::cache_feed::CacheFeedParts>,
    Option<fraiseql_core::cache::tviews_feed::TviewsListener>,
)> {
    use fraiseql_core::cache::{CacheConfig, CachedDatabaseAdapter, QueryResultCache};

    // Validate cache + RLS safety at startup — the static, declarations-only half.
    tenant_isolation_declaration_check(schema, cache_enabled)?;
    // #910's boot-time backstop. The compiler refuses this shape, so a schema that
    // reaches here carrying it was hand-authored or compiled by an older CLI.
    unattributable_mutation_check(schema, cache_enabled)?;
    // #623: declared cache TTLs with the cache off are silently inert — say so.
    warn_on_inert_cache_ttls(schema, cache_enabled);
    // #1555: and the converse: the cache is on and no query opted into it.
    warn_when_nothing_is_cacheable(schema, cache_enabled);
    // #1577: the cache is per process, so an entry without expiry is stale on every other.
    warn_on_entries_no_other_server_evicts(schema, cache_enabled, cross_instance);

    let cache_config = CacheConfig::from(cache_enabled);
    if cache_config.enabled {
        info!(
            max_entries = cache_config.max_entries,
            ttl_seconds = cache_config.ttl_seconds,
            rls_enforcement = ?cache_config.rls_enforcement,
            "Query result cache: active"
        );
    } else {
        info!("Query result cache: disabled");
    }

    let inner = Arc::try_unwrap(adapter).unwrap_or_else(|shared| (*shared).clone());
    let cached = CachedDatabaseAdapter::new(
        inner,
        QueryResultCache::new(cache_config),
        schema.content_hash(),
    )
    .with_cache_metadata_from_schema(schema)
    .with_rls(schema.has_rls_configured());

    // Turn the RLS *declaration* into a checked claim against the live catalog.
    verify_declared_rls(schema, &cached, cache_config.rls_enforcement).await?;
    // A relation-scoped fact table gets no tenant predicate: its relation must filter.
    fraiseql_core::schema::refuse_unfiltered_relation_scopes(&cached, schema)
        .await
        .map_err(|e| crate::ServerError::ConfigError(e.to_string()))?;
    // #1390: with read replicas, every source must be readable on a hot standby.
    fraiseql_core::schema::refuse_standby_unreadable_sources(&cached, schema)
        .await
        .map_err(|e| crate::ServerError::ConfigError(e.to_string()))?;
    // #1587: the native joins `compile --database` proved must exist in this database.
    fraiseql_core::schema::refuse_unproven_native_joins(&cached, schema)
        .await
        .map_err(|e| crate::ServerError::ConfigError(e.to_string()))?;

    // #1575: a write also evicts the cached reads of views that embed what it wrote.
    // #1576: a read of one TVIEW row by id is evicted by that row, as the write reports it.
    let cached = if cache_config.enabled {
        install_by_id_sources(install_embedding_graph(cached, schema).await, schema).await
    } else {
        cached
    };

    // #1589: writes this server does not run, heard from pg_tviews' change feed.
    let tviews_feed = if cache_config.enabled {
        tviews_listener(&cached, schema).await
    } else {
        None
    };

    // #1577: last, so the evictor expands another server's sweeps through the graph above.
    let (cached, feed) = attach_cache_feed(cached, cache_config.enabled, cross_instance);
    Ok((cached, cache_config, feed, tviews_feed))
}

/// The cache's listener on `pg_tviews`' change feed, when the database publishes rows (#1589).
///
/// Unreadable, the cache keeps hearing only this server's writes, and the log says so.
async fn tviews_listener<A: DatabaseAdapter + Clone + Send + Sync + 'static>(
    cached: &fraiseql_core::cache::CachedDatabaseAdapter<A>,
    schema: &CompiledSchema,
) -> Option<fraiseql_core::cache::tviews_feed::TviewsListener> {
    match fraiseql_core::cache::tviews_feed::read_feed_catalog(cached, schema).await {
        Ok(Some(catalog)) => {
            info!(
                types = catalog.type_views.len(),
                "Query result cache: the database publishes pg_tviews' changes; writes this \
                 server does not run evict too"
            );
            Some(cached.tviews_listener(catalog))
        },
        Ok(None) => None,
        Err(error) => {
            warn!(
                %error,
                "Query result cache: cannot read pg_tviews' change feed catalog; writes this \
                 server does not run are not heard"
            );
            None
        },
    }
}

/// How many announcements wait for the feed before the next one is lost (and the feed
/// evicts everything on every other server instead).
const CACHE_FEED_QUEUE: usize = 16_384;

/// Give the cache a feed to every other server, when `cross_instance` asks for one (#1577).
///
/// The cache is suspended (stores nothing) from here until the feed's task first hears
/// its own message: until then this server cannot know what other servers' writes made
/// stale.
fn attach_cache_feed<A: DatabaseAdapter>(
    cached: fraiseql_core::cache::CachedDatabaseAdapter<A>,
    cache_enabled: bool,
    cross_instance: crate::server_config::CacheCrossInstance,
) -> (
    fraiseql_core::cache::CachedDatabaseAdapter<A>,
    Option<super::cache_feed::CacheFeedParts>,
) {
    use crate::server_config::CacheCrossInstance;

    match cross_instance {
        CacheCrossInstance::Off => (cached, None),
        CacheCrossInstance::Notify if !cache_enabled => {
            warn!(
                "`cache_cross_instance = \"notify\"` has no effect: the result cache is \
                 disabled (`cache_enabled = false`)"
            );
            (cached, None)
        },
        CacheCrossInstance::Notify => {
            let (outbox, queue) = fraiseql_core::cache::feed::outbox(CACHE_FEED_QUEUE);
            let cached = cached.with_feed(outbox);
            let evictor = cached.evictor();
            evictor.suspend();
            (cached, Some(super::cache_feed::CacheFeedParts { queue, evictor }))
        },
    }
}

/// Install the cache's view-embedding graph, read from the database's catalog (#1575).
///
/// Unreadable, the cache keeps the sweep of the views a mutation names, and the log says
/// that cached reads of views embedding them are then evicted only by their TTL.
async fn install_embedding_graph<A: DatabaseAdapter + Clone + Send + Sync + 'static>(
    cached: fraiseql_core::cache::CachedDatabaseAdapter<A>,
    schema: &CompiledSchema,
) -> fraiseql_core::cache::CachedDatabaseAdapter<A> {
    match fraiseql_core::cache::read_embedding_graph(&cached, schema).await {
        Ok(graph) => {
            info!(
                views = graph.view_count(),
                edges = graph.dependency_count(),
                "Query result cache: view-embedding graph installed"
            );
            cached.with_cascade_invalidator(graph)
        },
        Err(error) => {
            warn!(
                %error,
                "Query result cache: the view-embedding graph could not be read from the \
                 catalog; a write evicts only the views it names, and cached reads of views \
                 embedding them are evicted by their TTL alone"
            );
            cached
        },
    }
}

/// Install the TVIEW sources a read of one row by id is evicted by that row for (#1576).
///
/// Unreadable, or with no such source, every read keeps the sweep and writes ask for no
/// report: the cache is as before, and the log says so.
async fn install_by_id_sources<A: DatabaseAdapter + Clone + Send + Sync + 'static>(
    cached: fraiseql_core::cache::CachedDatabaseAdapter<A>,
    schema: &CompiledSchema,
) -> fraiseql_core::cache::CachedDatabaseAdapter<A> {
    match fraiseql_core::cache::read_by_id_sources(&cached, schema).await {
        Ok(sources) => {
            if !sources.is_empty() {
                info!(
                    sources = sources.len(),
                    "Query result cache: reads of one TVIEW row by id are evicted by the rows \
                     pg_tviews reports each write changed"
                );
            }
            cached.with_by_id_sources(sources)
        },
        Err(error) => {
            warn!(
                %error,
                "Query result cache: the TVIEW sources could not be read from the catalog; \
                 a write evicts every cached read of the views it touches"
            );
            cached
        },
    }
}

/// Refuse to boot when a mutation could invalidate nothing and something is cached (#910).
///
/// `fraiseql compile` already refuses this shape, so in practice this fires only for a
/// hand-authored `schema.compiled.json` or one produced by an older CLI. It is here
/// because the consequence is silent and permanent: a successful mutation whose views
/// resolve to nothing leaves every entry for a `cache_ttl_seconds = 0` view warm for
/// the process lifetime, and nothing in the response or the log says so.
///
/// Only fires when the result cache is on. With `cache_enabled = false` there is no
/// entry to strand.
///
/// # Errors
///
/// Returns `ServerError::ConfigError` naming every unattributable mutation.
pub(super) fn unattributable_mutation_check(
    schema: &CompiledSchema,
    cache_enabled: bool,
) -> crate::Result<()> {
    if !cache_enabled || !fraiseql_core::cache::declares_cacheable_views(schema) {
        return Ok(());
    }
    let unattributable = fraiseql_core::cache::unattributable_mutations(schema);
    if unattributable.is_empty() {
        return Ok(());
    }
    Err(crate::ServerError::ConfigError(format!(
        "The compiled schema declares cacheable views and mutation(s) whose invalidation \
         cannot be resolved from it: {}. A successful mutation that resolves to no view \
         invalidates nothing — permanently, for a view annotated `cache_ttl_seconds = 0`. \
         Declare `invalidates_views` on each mutation and recompile, or disable the result \
         cache with `cache_enabled = false`.",
        unattributable.join(", ")
    )))
}

/// Verify a declared RLS posture against the live database, and refuse to boot when
/// the declaration is not true.
///
/// A declaration in the compiled schema is only an operator's claim — FraiseQL does
/// not author RLS policies. This turns the claim into something checkable:
/// [`CachedDatabaseAdapter::validate_rls_active`] reads the catalog and reports every
/// source relation that is not actually protected.
///
/// Only runs when the schema is multi-tenant *and* declares RLS; a schema that
/// declares nothing has already been handled by
/// [`tenant_isolation_declaration_check`].
///
/// # Errors
///
/// Returns `ServerError::ConfigError` when `enforcement` is
/// [`RlsEnforcement::Error`] and any source relation is unprotected.
pub(super) async fn verify_declared_rls<A: DatabaseAdapter>(
    schema: &CompiledSchema,
    cached: &fraiseql_core::cache::CachedDatabaseAdapter<A>,
    enforcement: fraiseql_core::cache::RlsEnforcement,
) -> crate::Result<()> {
    if !declares_rls_isolation(schema) {
        return Ok(());
    }
    cached
        .enforce_rls(schema, enforcement)
        .await
        .map_err(|e| crate::ServerError::ConfigError(e.to_string()))
}

/// Whether `schema` rests its tenant isolation on database Row-Level Security: it is
/// multi-tenant and declares `[security.rls]`.
pub fn declares_rls_isolation(schema: &CompiledSchema) -> bool {
    schema.is_multi_tenant() && schema.has_rls_configured()
}

/// [`verify_declared_rls`] for a schema reached after boot — a hot reload, or a tenant
/// registration — through an executor that reads as the roles of its pools.
///
/// Boot always enforces with [`RlsEnforcement::Error`](fraiseql_core::cache::RlsEnforcement),
/// so this refuses as boot would.
///
/// # Errors
///
/// `ServerError::ConfigError` naming every source the declared RLS does not bind.
pub async fn refuse_unbound_declared_rls(
    schema: &CompiledSchema,
    executor: &fraiseql_core::runtime::Executor,
) -> crate::Result<()> {
    if !declares_rls_isolation(schema) {
        return Ok(());
    }
    executor
        .refuse_unbound_rls_sources(schema)
        .await
        .map_err(|e| crate::ServerError::ConfigError(e.to_string()))
}

/// Warn when the compiled schema declares per-query cache TTLs but the server's
/// result cache is off (#623): every `cache_ttl_seconds` — SDK-authored or
/// lowered from `[[caching.rules]]` — is silently inert then, and an operator
/// who wrote cache rules believes caching is active.
pub(super) fn warn_on_inert_cache_ttls(schema: &CompiledSchema, cache_enabled: bool) {
    if cache_enabled {
        return;
    }
    let declared: Vec<&str> = schema
        .queries
        .iter()
        .filter(|q| q.cache_ttl_seconds.is_some())
        .map(|q| q.name.as_str())
        .collect();
    if !declared.is_empty() {
        warn!(
            queries = ?declared,
            "The compiled schema declares cache TTLs for {} query/queries, but the server's \
             result cache is disabled (`cache_enabled = false`) — the TTLs (and any \
             [[caching.rules]] they came from) have no effect. Enable `cache_enabled` or \
             remove the declarations.",
            declared.len()
        );
    }
}

/// Warn when the server's result cache is on but no query can use it (#1555).
///
/// The cache is opt-in per query: a read is cached only when its query declares
/// `cache_ttl_seconds` (SDK-authored or lowered from `[[caching.rules]]`), and every other
/// read bypasses it. A deployment that sets `cache_enabled = true` (the default) over a schema
/// that declares none caches nothing, and nothing said so. The converse of
/// [`warn_on_inert_cache_ttls`]; "opted in" is the cache adapter's own definition
/// ([`declares_cacheable_views`](fraiseql_core::cache::declares_cacheable_views)).
pub(super) fn warn_when_nothing_is_cacheable(schema: &CompiledSchema, cache_enabled: bool) {
    if !cache_enabled || fraiseql_core::cache::declares_cacheable_views(schema) {
        return;
    }
    warn!(
        cacheable_queries = 0_usize,
        "The server's result cache is enabled, but no query declares `cache_ttl_seconds`, so \
         nothing is cached: the cache is opt-in per query. Declare a TTL on the queries to \
         cache (or `[[caching.rules]]`), or set `cache_enabled = false`."
    );
}

/// Warn that the federation service SDL is refused to every caller this server can see (#1717).
///
/// With `service_sdl_require_auth` in effect, `{ _service { sdl } }` is served only to an
/// authenticated caller. A server with no authentication layer configured authenticates
/// nobody, so a gateway composing from it is refused the SDL on every attempt. That is
/// not unsafe, so the server boots; it says so, and names both ways out.
pub(super) fn warn_when_no_caller_can_read_the_service_sdl(
    federation_enabled: bool,
    service_sdl_requires_auth: bool,
    authenticates: bool,
) {
    if !federation_enabled || !service_sdl_requires_auth || authenticates {
        return;
    }
    warn!(
        service_sdl_reachable = false,
        "Federation is enabled and the service SDL (`{{ _service {{ sdl }} }}`) requires an \
         authenticated caller, but no authentication is configured, so every request for it \
         is refused and a gateway cannot compose this subgraph from it. Configure \
         authentication and give the gateway a credential, set \
         `service_sdl_require_auth = false` to serve it to anyone, or compose offline with \
         `fraiseql federation sdl`."
    );
}

/// Refuse `[scim] enabled = true` on a server that cannot mount SCIM.
///
/// SCIM group sync writes role assignments through the RBAC backend, which is built on
/// the server's database pool, and the routes exist only in builds with the `auth`
/// feature. Without either, the boot used to succeed, create SCIM's tables and serve no
/// SCIM route.
///
/// # Errors
///
/// Returns `ServerError::ConfigError` naming what the server lacks when `[scim]` is
/// enabled on a build without `auth` or a server without a database pool.
pub(super) fn refuse_scim_it_cannot_mount(
    config: &crate::ServerConfig,
    auth_built: bool,
    has_db_pool: bool,
) -> crate::Result<()> {
    if !config.scim.as_ref().is_some_and(|scim| scim.enabled) {
        return Ok(());
    }
    if !auth_built {
        return Err(ServerError::ConfigError(
            "[scim] enabled = true needs a build with the `auth` feature".to_string(),
        ));
    }
    if !has_db_pool {
        return Err(ServerError::ConfigError(
            "[scim] enabled = true requires a database pool: SCIM group sync writes role \
             assignments through the RBAC backend, which is built on it. The fraiseql-server \
             binary opens one only in builds with the `observers` feature; library embedders \
             must pass a PgPool to Server::new."
                .to_string(),
        ));
    }
    Ok(())
}

/// Refuse a federated server whose trusted documents are strict.
///
/// A strict store refuses every request without a registered `documentId`, and a gateway
/// sends its subgraphs operations it planned itself: the fetches of a query plan,
/// `{ _service { sdl } }` and `_entities`. No manifest lists them, so such a subgraph
/// would refuse every request its gateway sends.
///
/// # Errors
///
/// Returns `ServerError::ConfigError` naming both ways out when federation is enabled and
/// the store in effect is strict.
pub(super) fn refuse_strict_trusted_documents_under_federation(
    federation_enabled: bool,
    trusted_docs: Option<&crate::trusted_documents::TrustedDocumentStore>,
) -> crate::Result<()> {
    let strict = trusted_docs
        .is_some_and(|store| store.mode() == crate::trusted_documents::TrustedDocumentMode::Strict);
    if !federation_enabled || !strict {
        return Ok(());
    }
    Err(ServerError::ConfigError(
        "Federation is enabled and trusted documents are strict (`mode = \"strict\"` or \
         `persisted_queries_only = true`), so every request a gateway sends this subgraph is \
         refused: its query-plan fetches, `_service` and `_entities` carry no registered \
         `documentId`. Enforce trusted documents at the gateway and make them permissive \
         here, or disable federation on this subgraph."
            .to_string(),
    ))
}

/// Refuse `[async_operations]` beside trusted documents that admit registered documents only.
///
/// An async submission carries only document text, never a registered `documentId`, so a
/// strict store would refuse every submission and the mounted surface could run nothing.
///
/// # Errors
///
/// Returns `ServerError::ConfigError` naming both ways out when the surface is configured
/// and the store in effect is strict.
pub(super) fn refuse_async_operations_under_strict_trusted_documents(
    async_operations: bool,
    trusted_docs: Option<&crate::trusted_documents::TrustedDocumentStore>,
) -> crate::Result<()> {
    let strict = trusted_docs
        .is_some_and(|store| store.mode() == crate::trusted_documents::TrustedDocumentMode::Strict);
    if !async_operations || !strict {
        return Ok(());
    }
    Err(ServerError::ConfigError(
        "[async_operations] is configured and trusted documents are strict (`mode = \
         \"strict\"` or `persisted_queries_only = true`). An async submission carries only \
         document text, never a registered `documentId`, so the store would refuse every \
         one. Make trusted documents permissive, or remove [async_operations]."
            .to_string(),
    ))
}

/// Warn that a production server gives "Did you mean" hints because it was told to.
///
/// Unset, `suggestions_enabled` is off in production: a hint names the declared names
/// nearest a misspelt one, which maps the schema for a client with introspection off.
/// An operator who sets it on there is honoured, and told what it costs.
pub(super) fn warn_when_production_gives_suggestions(
    suggestions_enabled: Option<bool>,
    deployment: Deployment,
) {
    if suggestions_enabled != Some(true) || deployment != Deployment::Production {
        return;
    }
    warn!(
        suggestions_enabled = true,
        "`suggestions_enabled = true` in production: a refusal of a misspelt name lists the \
         declared names nearest it, which maps the schema for any client even with \
         introspection off. Unset it to follow the deployment."
    );
}

/// Warn naming the queries cached with no expiry, which no other server's write evicts (#1577).
///
/// Without the feed (`cache_cross_instance = "off"`), the result cache lives in this process:
/// a mutation evicts entries on the server that ran it and nowhere else. With several
/// servers, an entry's TTL is all that bounds its staleness, and a query declaring
/// `cache_ttl_seconds = 0` has none: another server's write leaves it stale until this
/// server restarts. The server cannot know it has peers, so it names the queries and says
/// when that is correct.
pub(super) fn warn_on_entries_no_other_server_evicts(
    schema: &CompiledSchema,
    cache_enabled: bool,
    cross_instance: crate::server_config::CacheCrossInstance,
) {
    if !cache_enabled || cross_instance == crate::server_config::CacheCrossInstance::Notify {
        return;
    }
    let unbounded: Vec<&str> = schema
        .queries
        .iter()
        .filter(|q| q.cache_ttl_seconds == Some(0) && q.sql_source.is_some())
        .map(|q| q.name.as_str())
        .collect();
    if unbounded.is_empty() {
        return;
    }
    warn!(
        queries = ?unbounded,
        "{} query/queries are cached with `cache_ttl_seconds = 0` (no expiry). The result \
         cache is per server: only a mutation run by this server evicts their entries, so a \
         write through another server leaves them stale until this server restarts. That is \
         correct with one server; with several, set `cache_cross_instance = \"notify\"` or \
         give them a TTL above 0.",
        unbounded.len()
    );
}

/// Refuse to boot when the compiled schema marks any field for at-rest encryption.
///
/// Write-path field encryption is **not implemented** in this release (H12): the mutation
/// executor never encrypts on write — `FieldEncryptionService::encrypt_variables` has no
/// caller — so a field marked `encryption` is stored in **plaintext** while the read path
/// attempts to decrypt it, returning a 500 (`Field decryption failed`) on every read. Worse,
/// when the `secrets` feature is absent the field round-trips silently in plaintext, so an
/// operator believes sensitive columns are encrypted at rest when they are not.
///
/// Rather than silently storing sensitive data in plaintext, the server refuses to start and
/// names the offending field(s). This is the honest interim until end-to-end field encryption
/// (write-path call, array/nested recursion, `(type, field)` keying, ciphertext versioning,
/// and key KDF/zeroize) is implemented.
///
/// # Errors
///
/// Returns `ServerError::ConfigError` when any field in the schema declares `encryption`.
pub fn field_encryption_unsupported_check(schema: &CompiledSchema) -> crate::Result<()> {
    let encrypted: Vec<String> = schema
        .types
        .iter()
        .flat_map(|t| {
            t.fields
                .iter()
                .filter(|f| f.encryption.is_some())
                .map(move |f| format!("{}.{}", t.name, f.name))
        })
        .collect();

    if encrypted.is_empty() {
        return Ok(());
    }

    Err(crate::ServerError::ConfigError(format!(
        "Field-level at-rest encryption is configured for {} but is not supported in this \
         release: the mutation path does not encrypt on write, so these field(s) would be \
         stored in plaintext and then fail to decrypt on read (HTTP 500). Remove the \
         `encryption` marker from these field(s) to start the server.",
        encrypted.join(", ")
    )))
}

/// Refuse a schema whose reads carry session variables on an adapter that cannot apply them
/// (#1115).
///
/// `[locale]` puts `fraiseql.locale` on every read, and declared session variables put
/// theirs; the adapter would refuse each such read (its session defaults do), so the server
/// would answer nothing. Refused here instead, naming both. Today that is the
/// `fraiseql-wire` backend.
///
/// # Errors
///
/// `ServerError::ConfigError` naming what needs session variables.
pub fn session_variables_supported_check<A: fraiseql_core::db::DatabaseAdapter + ?Sized>(
    schema: &CompiledSchema,
    adapter: &A,
) -> crate::Result<()> {
    session_variables_applied_check(schema, adapter.applies_session_variables())
}

/// [`session_variables_supported_check`]'s rule, given whether the adapter applies session
/// variables: boot asks the adapter it was handed, a reload the running executor's.
///
/// # Errors
///
/// `ServerError::ConfigError` naming what needs session variables.
pub fn session_variables_applied_check(
    schema: &CompiledSchema,
    applies_session_variables: bool,
) -> crate::Result<()> {
    if applies_session_variables {
        return Ok(());
    }
    let mut needs = Vec::new();
    if schema.locale.is_some() {
        needs.push("`[locale]` (every read carries `fraiseql.locale`)".to_string());
    }
    if !schema.session_variables.variables.is_empty() {
        needs.push("`[session_variables]` (each read carries them)".to_string());
    }
    if needs.is_empty() {
        return Ok(());
    }
    Err(crate::ServerError::ConfigError(format!(
        "this database backend cannot apply session variables, which {} needs; serve this \
         schema with the PostgreSQL adapter",
        needs.join(" and ")
    )))
}

/// Refuse to boot when a row-level security policy reads a session variable the schema takes
/// from a request header.
///
/// A header is client-controlled: any caller sends any value, so such a policy scopes rows
/// by what the client claims. Every policy in the database is checked, whatever the tenancy
/// mode and whether or not RLS is declared, because the read is the defect.
///
/// Matches the policy's stored expression (see
/// [`header_variables_read_by_policies`](fraiseql_core::schema::header_variables_read_by_policies)):
/// a policy that reads the setting only through a function it calls, or that builds the
/// setting's name from parts, is not seen. `doctor --against-db` runs the same check.
///
/// # Errors
///
/// `ServerError::ConfigError` naming each policy, its table and the setting it reads;
/// `ServerError::Database` when the catalog cannot be read.
pub async fn header_session_variables_in_rls_check<
    A: fraiseql_core::db::DatabaseAdapter + ?Sized,
>(
    schema: &CompiledSchema,
    adapter: &A,
) -> crate::Result<()> {
    let reads = fraiseql_core::schema::header_variables_read_by_policies(schema, adapter)
        .await
        .map_err(|e| crate::ServerError::Database(format!("reading pg_policies: {e}")))?;
    if reads.is_empty() {
        return Ok(());
    }
    Err(crate::ServerError::ConfigError(format!(
        "A row-level security policy reads a session variable taken from a request header:\n  \
         - {}\n{}",
        reads
            .iter()
            .map(fraiseql_core::schema::PolicySettingRead::described)
            .collect::<Vec<_>>()
            .join("\n  - "),
        fraiseql_core::schema::HEADER_VARIABLE_POLICY_REMEDY
    )))
}

/// Refuse to boot when an allowed locale has no ICU collation in the database (#1512).
///
/// A text sort in a locale runs `… COLLATE "<tag>-x-icu"`; PostgreSQL creates those
/// collations for the ICU locales it was built with, and a tag it has none for (`tlh-Latn`)
/// would fail the first sorted query in that locale with `collation does not exist`. Checked
/// once, here, against `pg_collation`.
///
/// # Errors
///
/// `ServerError::ConfigError` naming each missing collation and the tag that needs it;
/// `ServerError::Database` when the catalog cannot be read.
pub async fn locale_collations_check<A: fraiseql_core::db::DatabaseAdapter + ?Sized>(
    schema: &CompiledSchema,
    adapter: &A,
) -> crate::Result<()> {
    let Some(locale) = schema.locale.as_ref() else {
        return Ok(());
    };
    let wanted: Vec<(&str, String)> = locale.collations().collect();
    // Tags are validated BCP 47 (letters, digits, hyphens) at compile and at load, so the
    // names are safe literals; doubled quotes regardless.
    let literals: Vec<String> = wanted
        .iter()
        .map(|(_, name)| format!("'{}'", name.replace('\'', "''")))
        .collect();
    let rows = adapter
        .execute_raw_query(&format!(
            "SELECT collname FROM pg_catalog.pg_collation WHERE collname IN ({})",
            literals.join(", ")
        ))
        .await
        .map_err(|e| crate::ServerError::Database(format!("reading pg_collation: {e}")))?;
    let present: Vec<&str> = rows.iter().filter_map(|r| r.get("collname")?.as_str()).collect();
    let missing: Vec<String> = wanted
        .iter()
        .filter(|(_, name)| !present.contains(&name.as_str()))
        .map(|(tag, name)| format!("`{name}` (for `{tag}`)"))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(crate::ServerError::ConfigError(format!(
        "[locale] allows locales this database has no ICU collation for: {}. Text sorts in \
         those locales would fail. Remove them from [locale] allowed, or use a PostgreSQL built \
         with ICU support for them.",
        missing.join(", ")
    )))
}

/// Refuse to boot when a `[locale]` resolve entry reads an enriched field the enrichment
/// query's `map` does not produce (#1512).
///
/// The source would never match, so every request would silently skip it: a deployment
/// that resolves the locale from the user's profile would serve every user the default.
///
/// # Errors
///
/// Returns `ServerError::ConfigError` naming each such field and the fields `map` produces.
#[cfg(feature = "auth")]
pub fn locale_enrichment_fields_check(
    schema: &CompiledSchema,
    config: &crate::ServerConfig,
) -> crate::Result<()> {
    let Some(locale) = schema.locale.as_ref() else {
        return Ok(());
    };
    let produced: Vec<&str> = config
        .identity
        .as_ref()
        .and_then(|identity| identity.enrichment.as_ref())
        .map_or_default(|enrichment| enrichment.map.values().map(String::as_str).collect());
    let missing: Vec<&str> =
        locale.enrichment_fields().filter(|field| !produced.contains(field)).collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(crate::ServerError::ConfigError(format!(
        "[locale] resolve reads the enriched field(s) {}, which [identity.enrichment] `map` \
         does not produce (it produces: {}). The source would never match, and every request \
         would get the next source or the default. Add the field to `map`, or remove the \
         `enrichment` entry from [locale] resolve.",
        missing.join(", "),
        if produced.is_empty() {
            "nothing".to_string()
        } else {
            produced.join(", ")
        }
    )))
}

/// Refuse to boot when a service account or a source's `run_as` declares a
/// `static_enriched` field nothing in the compiled schema reads (#1989).
///
/// The readers are [`CompiledSchema::enriched_fields_read`]. A field outside them is a
/// typo or a leftover: it answers no session variable, inject param, `[locale]` source or
/// subscription policy, so the read it was meant for is refused at runtime instead. Not
/// conditional on `[identity.enrichment]`: a schema read only by `static_enriched`
/// identities needs no resolver.
///
/// The functions' `run_as` ceilings arrive with the functions section, after construction;
/// [`functions_static_enriched_fields_check`] refuses those where it is read.
///
/// # Errors
///
/// Returns `ServerError::ConfigError` naming each such field and who declares it.
pub fn static_enriched_fields_check(schema: &CompiledSchema) -> crate::Result<()> {
    let accounts = schema
        .security
        .iter()
        .flat_map(|security| security.service_accounts.iter().flatten())
        .flat_map(|(name, account)| {
            account
                .static_enriched
                .keys()
                .map(move |field| (format!("service account `{name}`"), field.as_str()))
        });
    let sources = schema.sources.iter().flat_map(|source| {
        source.run_as.iter().flat_map(move |run_as| {
            run_as
                .static_enriched
                .keys()
                .map(move |field| (format!("source `{}`", source.name), field.as_str()))
        })
    });
    refuse_unread_static_enriched(accounts.chain(sources), schema)
}

/// [`static_enriched_fields_check`] for the functions' `run_as` ceilings (#1989).
///
/// # Errors
///
/// Returns `ServerError::ConfigError` naming each such field and the function declaring it.
#[cfg(feature = "functions-runtime")]
pub fn functions_static_enriched_fields_check(
    functions: &crate::schema::loader::FunctionsConfig,
    schema: &CompiledSchema,
) -> crate::Result<()> {
    let declared = functions.definitions.iter().flat_map(|function| {
        function.run_as.iter().flat_map(move |run_as| {
            run_as
                .static_enriched
                .keys()
                .map(move |field| (format!("function `{}`", function.name), field.as_str()))
        })
    });
    refuse_unread_static_enriched(declared, schema)
}

/// Refuse every `(owner, field)` in `declared` whose field `schema` never reads.
fn refuse_unread_static_enriched<'a>(
    declared: impl Iterator<Item = (String, &'a str)>,
    schema: &CompiledSchema,
) -> crate::Result<()> {
    let read = schema.enriched_fields_read();
    let mut unread: Vec<String> = declared
        .filter(|(_, field)| !read.contains(field))
        .map(|(owner, field)| format!("{owner} declares `{field}`"))
        .collect();
    if unread.is_empty() {
        return Ok(());
    }
    unread.sort();
    Err(crate::ServerError::ConfigError(format!(
        "static_enriched names enriched fields the schema never reads: {}. The schema reads {}: \
         an enrichment-sourced session variable, inject param, [locale] source or subscription \
         policy names each field it reads. Correct the field name, or remove the entry.",
        unread.join("; "),
        if read.is_empty() {
            "no enriched field".to_string()
        } else {
            read.into_iter().collect::<Vec<_>>().join(", ")
        }
    )))
}

/// Refuse to boot when the compiled schema reads enriched identity but the deployment
/// never configured a resolver (#1336).
///
/// A schema that reads the enriched identity, through any reader
/// [`CompiledSchema::enriched_fields_read`] lists, is saying reads are scoped by a
/// DB-derived identity. Without `[identity.enrichment].enabled` nothing resolves one,
/// and the outcome before this check was a 100% failure rate discovered in production:
/// every request touching an enriched field answered "enrichment did not run", while
/// requests that touched none were served to subjects the actor table would have
/// refused.
///
/// Refusing at boot also makes the engine's backstop sound. That guard treats an
/// unresolved principal as a transport that skipped the seam — a diagnosis that only
/// holds if a resolver exists whenever the schema declares a consumer, which is exactly
/// what this check establishes.
///
/// # Errors
///
/// Returns `ServerError::ConfigError` naming the fields read when the schema reads the
/// enriched identity and `[identity.enrichment].enabled` is not set.
#[cfg(feature = "auth")]
pub fn enrichment_consumer_without_resolver_check(
    schema: &CompiledSchema,
    config: &crate::ServerConfig,
) -> crate::Result<()> {
    let enabled = config
        .identity
        .as_ref()
        .and_then(|identity| identity.enrichment.as_ref())
        .is_some_and(|enrichment| enrichment.enabled);
    enrichment_readers_resolved_check(schema, enabled)
}

/// [`enrichment_consumer_without_resolver_check`]'s rule, given whether the deployment
/// resolves the enriched identity: boot reads it from `[identity.enrichment].enabled`,
/// a reload from the running server (#2005).
///
/// # Errors
///
/// Returns `ServerError::ConfigError` naming the fields read when the schema reads the
/// enriched identity and `enabled` is false.
#[cfg(feature = "auth")]
pub fn enrichment_readers_resolved_check(
    schema: &CompiledSchema,
    enabled: bool,
) -> crate::Result<()> {
    if enabled || !schema.declares_enrichment_consumer() {
        return Ok(());
    }
    let read = schema
        .enriched_fields_read()
        .into_iter()
        .map(|field| format!("`{field}`"))
        .collect::<Vec<_>>()
        .join(", ");
    Err(crate::ServerError::ConfigError(format!(
        "The compiled schema reads the enriched fields {read} (through an `enrichment`-sourced \
         session variable or inject param, a [locale] source, or a subscription policy), but \
         `[identity.enrichment]` is not enabled. Nothing would resolve an identity, so every \
         request reading an enriched field would fail and every other request would be served \
         without the fail-closed check the schema implies. A service account's or `run_as`'s \
         `static_enriched` answers these reads in lieu of the resolver, not instead of one. \
         Enable `[identity.enrichment]` in fraiseql.toml, or remove the readers from the \
         schema."
    )))
}

#[cfg(test)]
#[path = "initialization_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "sanitizer_deployment_tests.rs"]
mod sanitizer_deployment_tests;
