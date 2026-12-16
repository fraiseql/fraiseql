use fraiseql_core::{
    db::postgres::PostgresTlsConfig,
    utils::config_diagnostic::{
        ConfigDiagnostic, DiagnosticCode,
        schema::{unknown_key, unknown_key_diagnostic},
    },
};

use super::{DatabaseTlsConfig, ServerConfig};

/// How a refusal names the file it refuses.
const SERVER_FILE_NAME: &str = "the server's configuration file";

/// Grouping tables `ServerConfig` has never had, mapped to the keys that do the job.
///
/// These are the sections of the deleted `fraiseql_core::config::FraiseQLConfig`
/// (#909): a parallel config tree that parsed a whole `[server]`/`[database]`/`[cache]`
/// file and that nothing outside its own module ever read. `deny_unknown_fields`
/// already refuses them, but serde's "unknown field `cache`, expected one of …"
/// followed by a hundred names does not tell an operator that `response_cache_enabled`
/// is spelled `cache_enabled` and lives at the top level. Naming the working knob is
/// the difference between a refusal and a usable one.
const REMOVED_SECTIONS: &[(&str, &str)] = &[
    (
        "server",
        "`bind_addr`, `max_request_body_bytes` (`[server]` is fraiseql.toml's spelling, read \
         only by `fraiseql run`)",
    ),
    (
        "database",
        "`database_url`, `pool_max_size`, `pool_min_size`, `pool_timeout_secs`, `[database_tls]`, \
         `[transaction_retry]` (`[database]` is fraiseql.toml's spelling, read only by \
         `fraiseql run`)",
    ),
    ("cors", "`cors_enabled`, `cors_origins`"),
    (
        "rate_limit",
        "`[rate_limiting]`, and the compiled schema's `security.rate_limiting`",
    ),
    (
        "cache",
        "`cache_enabled` (query result cache), `apq_enabled` (persisted queries)",
    ),
    (
        "collation",
        "nothing — locale-aware collation was never wired to a config key, and the \
         unreachable mapper behind it was removed in #1009",
    ),
];

/// Sections that configured a capability the server no longer has, mapped to what
/// replaced it. `deny_unknown_fields` refuses them; the note says where to go instead.
const RETIRED_SECTIONS: &[(&str, &str)] = &[(
    "auth_hs256",
    "shared-secret token validation was removed. `[auth_issuer]` signs and validates the \
     sessions this server mints; `[auth]` validates an external OIDC provider's tokens",
)];

/// `fraiseql.toml` spellings of settings the server's file makes too: the section, the key,
/// the note, and this file's spelling when it has one. Copied into the server's file they are
/// unknown fields; the note names where they belong. `[tenancy]` holds unrelated keys in the
/// two files.
const FRAISEQL_TOML_SPELLINGS: &[(&str, &str, &str, Option<&str>)] = &[
    (
        "tls",
        "cert_file",
        "is fraiseql.toml's `[server.tls]` spelling; this file spells it `cert_path`",
        Some("`cert_path`"),
    ),
    (
        "tls",
        "key_file",
        "is fraiseql.toml's `[server.tls]` spelling; this file spells it `key_path`",
        Some("`key_path`"),
    ),
    (
        "database_tls",
        "ssl_mode",
        "is fraiseql.toml's `[database]` spelling; this file spells it `postgres_ssl_mode`",
        Some("`postgres_ssl_mode`"),
    ),
    (
        "tenancy",
        "mode",
        "is set in fraiseql.toml's `[tenancy]` and compiled into the schema; this file's \
         `[tenancy]` holds `runtime` and `storage_quota`",
        None,
    ),
    (
        "tenancy",
        "tenant_claim",
        "is set in fraiseql.toml's `[tenancy]` and compiled into the schema; this file's \
         `[tenancy]` holds `runtime` and `storage_quota`",
        None,
    ),
];

/// A key the server's file refuses by name: where it is written (the section, and the key or
/// `""` for the section itself), the note its refusal gives, and the diagnostic it carries.
pub(super) struct RefusedKey {
    pub(super) section:    &'static str,
    pub(super) key:        &'static str,
    pub(super) note:       String,
    pub(super) diagnostic: ConfigDiagnostic,
}

impl RefusedKey {
    /// Whether `table`, a parsed server file, writes this key.
    fn written_in(&self, table: &toml::Table) -> bool {
        if self.key.is_empty() {
            return table.contains_key(self.section);
        }
        table
            .get(self.section)
            .and_then(toml::Value::as_table)
            .is_some_and(|t| t.contains_key(self.key))
    }
}

/// Every key the server's file refuses by name, with the note and diagnostic its refusal
/// gives: the rows of [`REMOVED_SECTIONS`], [`FRAISEQL_TOML_SPELLINGS`] and
/// [`RETIRED_SECTIONS`], the `[rate_limiting]` keys renamed to `[security.rate_limiting]`'s
/// spelling, and the flat `[observers]` keys that moved to `[observers.runtime]`, in that
/// order. The loader's refusals and the configuration schema's refused keys are both read
/// from here.
pub(super) fn refused_keys() -> Vec<RefusedKey> {
    let removed = REMOVED_SECTIONS.iter().map(|(key, replacement)| {
        let note = format!(
            "there is no `[{key}]` table in a server config file; the keys are top-level. Use \
             {replacement}."
        );
        RefusedKey {
            section: key,
            key: "",
            diagnostic: ConfigDiagnostic::new(DiagnosticCode::Misplaced, key, "", note.clone())
                .with_replacement(replacement),
            note,
        }
    });
    let spellings = FRAISEQL_TOML_SPELLINGS.iter().map(|(section, key, note, spelled)| {
        let note = format!("`[{section}] {key}` {note}.");
        let diagnostic =
            ConfigDiagnostic::new(DiagnosticCode::Misplaced, section, key, note.clone());
        // A setting this file spells otherwise is fixed here; one it does not make at all
        // belongs in fraiseql.toml.
        let diagnostic = match spelled {
            Some(spelled) => diagnostic.with_replacement(spelled),
            None => diagnostic.with_belongs_in("fraiseql.toml"),
        };
        RefusedKey {
            section,
            key,
            note,
            diagnostic,
        }
    });
    let retired = RETIRED_SECTIONS.iter().map(|(key, replacement)| {
        let note = format!("`[{key}]` is no longer supported: {replacement}.");
        RefusedKey {
            section: key,
            key: "",
            diagnostic: ConfigDiagnostic::new(DiagnosticCode::Retired, key, "", note.clone())
                .with_replacement(replacement),
            note,
        }
    });
    let renamed = crate::middleware::rate_limit::RENAMED_SERVER_KEYS.iter().map(|(old, new)| {
        let note = crate::middleware::rate_limit::renamed_key_note(old, new);
        RefusedKey {
            section: "rate_limiting",
            key: old,
            diagnostic: ConfigDiagnostic::new(
                DiagnosticCode::Misplaced,
                "rate_limiting",
                old,
                note.clone(),
            )
            .with_replacement(&format!("`{new}`")),
            note,
        }
    });
    let keys: Vec<RefusedKey> = removed.chain(spellings).chain(retired).chain(renamed).collect();
    #[cfg(feature = "observers")]
    let keys = {
        let mut keys = keys;
        keys.extend(super::observers::LEGACY_RUNTIME_KEYS.iter().map(|key| {
            let note = format!(
                "`[observers] {key}` moved to `[observers.runtime]` in v2.5.0: write it under \
                 an `[observers.runtime]` table"
            );
            RefusedKey {
                section: "observers",
                key,
                diagnostic: ConfigDiagnostic::new(
                    DiagnosticCode::Misplaced,
                    "observers",
                    key,
                    note.clone(),
                )
                .with_replacement("`[observers.runtime]`"),
                note,
            }
        }));
        keys
    };
    keys
}

/// Append a build-feature hint to a config parse error for every compiled-out
/// section the raw TOML declares.
///
/// Takes the section table as a parameter so the mechanism is testable under any
/// feature set — a test gated on `cfg(not(feature = …))` would silently never run
/// in the all-features CI leg.
///
/// With the message, the refusal the first note names, in the order the notes are checked: a
/// table this file never had, a `fraiseql.toml` spelling, a retired section. A section this
/// build compiled out is not a refused configuration, and carries none.
pub(super) fn enrich_parse_error(
    sections: &[(&str, &str, bool)],
    content: &str,
    mut msg: String,
) -> (String, Option<ConfigDiagnostic>) {
    use std::fmt::Write as _;
    let mut first: Option<ConfigDiagnostic> = None;
    let mut refused = |diagnostic: ConfigDiagnostic| {
        first.get_or_insert(diagnostic);
    };
    if let Ok(table) = toml::from_str::<toml::Table>(content) {
        for (key, feature, compiled_in) in sections {
            if !compiled_in && table.contains_key(*key) {
                // Infallible on String; the write! form avoids format!'s extra allocation.
                let _ = write!(
                    msg,
                    "\nnote: `{key}` requires a binary built with the `{feature}` feature; \
                     this build compiled it out, so the key is unknown here. Rebuild with \
                     `--features {feature}` or remove the section."
                );
            }
        }
        for refused_key in refused_keys() {
            if refused_key.written_in(&table) {
                // A refusal the parser already gave in these words is not repeated.
                if !msg.contains(&refused_key.note) {
                    let _ = write!(msg, "\nnote: {}", refused_key.note);
                }
                refused(refused_key.diagnostic);
            }
        }
        // A key no table takes, when no refusal names it. A section this build compiled out
        // is not one: its note above says which feature it needs.
        let compiled_out = |key: &str| sections.iter().any(|(k, _, on)| !on && *k == key);
        if first.is_none() {
            if let Some(unknown) = unknown_key(super::json_schema::schema(), &table)
                .filter(|u| !(u.table.is_empty() && compiled_out(&u.key)))
            {
                let diagnostic = unknown_key_diagnostic(SERVER_FILE_NAME, &unknown);
                let _ = write!(msg, "\nnote: {}", diagnostic.message);
                first = Some(diagnostic);
            }
        }
    }
    (msg, first)
}

/// A server configuration file the loader refused: the message [`ServerConfig::from_file`]
/// returns, and the refused spelling, when the refusal is one.
///
/// The diagnostic is this error's [`source`](std::error::Error::source), so a caller that
/// wraps the error still finds it in the chain.
#[derive(Debug)]
pub struct ServerConfigLoadError {
    message:    String,
    diagnostic: Option<Box<ConfigDiagnostic>>,
}

impl ServerConfigLoadError {
    const fn plain(message: String) -> Self {
        Self {
            message,
            diagnostic: None,
        }
    }

    /// The refused spelling, when the file was refused for one.
    #[must_use]
    pub fn diagnostic(&self) -> Option<&ConfigDiagnostic> {
        self.diagnostic.as_deref()
    }
}

impl std::fmt::Display for ServerConfigLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ServerConfigLoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.diagnostic.as_deref().map(|d| d as &(dyn std::error::Error + 'static))
    }
}

impl ServerConfig {
    /// Load server configuration from a TOML file.
    ///
    /// The file is deserialized directly into `ServerConfig` — keys are top-level,
    /// and an unknown key is a hard error rather than a silent drop (#839). When
    /// the unknown key is a section this build compiled out (e.g. `[observers]`
    /// without the `observers` feature), the error names the missing build feature;
    /// when it is one of the grouping tables this file has never had (`[cache]`,
    /// `[database]`, …), it names the keys that do the job (#909).
    ///
    /// # Errors
    ///
    /// Returns an error string if the file cannot be read or the TOML cannot be parsed.
    pub fn from_file(path: impl AsRef<std::path::Path>) -> Result<Self, String> {
        Self::load_file(path).map_err(|e| e.to_string())
    }

    /// [`Self::from_file`], its error carrying the refused spelling when the refusal is one,
    /// with the file named.
    ///
    /// # Errors
    ///
    /// As [`Self::from_file`].
    pub fn load_file(path: impl AsRef<std::path::Path>) -> Result<Self, ServerConfigLoadError> {
        let path = path.as_ref();
        let named = |mut error: ServerConfigLoadError| {
            if let Some(diagnostic) = error.diagnostic.as_mut() {
                diagnostic.file.get_or_insert_with(|| path.display().to_string());
            }
            error
        };
        let written = std::fs::read_to_string(path)
            .map_err(|e| ServerConfigLoadError::plain(format!("Cannot read config file: {e}")))?;
        // An unset variable refuses the file: kept as written, `${ADMIN_TOKEN}` would become
        // the token.
        let expanded = fraiseql_core::utils::env_expand::expand(
            &written,
            fraiseql_core::utils::env_expand::UnsetVariable::Refuse,
        )
        .map_err(|e| ServerConfigLoadError::plain(format!("Invalid config file: {e}")))?;
        let content = &expanded.text;
        let config: Self = toml::from_str(content).map_err(|e| {
            let (message, diagnostic) = enrich_parse_error(
                &crate::capability::feature_gated_keys(),
                content,
                expanded.parse_error(&e, "Invalid TOML config"),
            );
            named(ServerConfigLoadError {
                message,
                diagnostic: diagnostic.map(Box::new),
            })
        })?;
        #[cfg(feature = "observers")]
        config.refuse_misplaced_observer_keys().map_err(named)?;
        Ok(config)
    }

    /// Refuse the pre-#342 flat `[observers]` server-tuning layout, naming the first flat key
    /// in the words of its [`refused_keys`] row.
    ///
    /// As of v2.5.0 the server's runtime tuning (`poll_interval_ms`, `batch_size`,
    /// `channel_capacity`, `auto_reload`, `reload_interval_secs`, `pool`) lives under
    /// `[observers.runtime]`, so the `[observers]` table can be shared with the compiler
    /// schema (#342). A flat key is captured as a migration trap rather than silently
    /// ignored. The loader refuses it, so every reader of a config file does.
    #[cfg(feature = "observers")]
    fn refuse_misplaced_observer_keys(&self) -> Result<(), ServerConfigLoadError> {
        let Some(observers) = &self.observers else {
            return Ok(());
        };
        let Some(first) = observers.misplaced_runtime_keys().first().copied() else {
            return Ok(());
        };
        // A captured key with no row is still refused: the row only supplies the words.
        let refusal = refused_keys()
            .into_iter()
            .find(|r| r.section == "observers" && r.key == first)
            .map_or_else(
                || ServerConfigLoadError::plain(format!("`[observers] {first}` is not read here")),
                |r| ServerConfigLoadError {
                    message:    r.note,
                    diagnostic: Some(Box::new(r.diagnostic)),
                },
            );
        Err(refusal)
    }

    /// Check if running in production mode.
    ///
    /// Delegates to [`fraiseql_guard::deployment::is_production`], the workspace's
    /// single production detector. Behaviour is unchanged for this crate — unset
    /// or unrecognised `FRAISEQL_ENV` means production — but `fraiseql-observers`
    /// used to answer the opposite for the same variable, which is what let an
    /// SSRF bypass survive into production deployments (#836).
    #[must_use]
    pub fn is_production_mode() -> bool {
        fraiseql_guard::deployment::is_production()
    }

    /// Transport security for the PostgreSQL connection pool.
    ///
    /// The single reader of `[database_tls]`. Absent the section, this is libpq's
    /// `prefer`: negotiate TLS when the server offers it, fall back to cleartext
    /// otherwise — the behaviour a deployment that terminates TLS at a proxy
    /// already relies on.
    ///
    /// # Errors
    ///
    /// Returns a human-readable message when the section names an ssl mode the
    /// connector cannot honour, contradicts itself, or still sets one of the
    /// removed URL-scheme switches.
    pub fn postgres_tls(&self) -> Result<PostgresTlsConfig, String> {
        self.database_tls
            .as_ref()
            .map_or_else(|| Ok(PostgresTlsConfig::default()), DatabaseTlsConfig::postgres_tls)
    }

    /// The replica **routing policy** this server applies — the pin window, the
    /// staleness budget and the probe cadence, without any URLs (#957).
    ///
    /// Split out from [`read_replicas`](Self::read_replicas) because tenant pools
    /// carry their own replica topology but must not carry their own policy: the
    /// tenant executor factory stamps this onto every tenant pool, the way it
    /// already stamps `[database_tls]` (#801).
    ///
    /// The defaults themselves live on
    /// [`ReadReplicaPolicy::default`](fraiseql_core::db::postgres::ReadReplicaPolicy) —
    /// one seam, so the server pool and every tenant pool cannot drift on them.
    #[must_use]
    pub fn read_replica_policy(&self) -> fraiseql_core::db::postgres::ReadReplicaPolicy {
        let defaults = fraiseql_core::db::postgres::ReadReplicaPolicy::default();
        fraiseql_core::db::postgres::ReadReplicaPolicy {
            pin_after_write:       self
                .read_replica_pin_after_write_ms
                .map_or(defaults.pin_after_write, std::time::Duration::from_millis),
            max_lag:               self
                .read_replica_max_lag_ms
                .map(std::time::Duration::from_millis),
            health_probe_interval: self
                .read_replica_health_probe_interval_ms
                .map_or(defaults.health_probe_interval, std::time::Duration::from_millis),
        }
    }

    /// Read-replica configuration for the primary pool set, lowered onto the
    /// `fraiseql-db` type both binaries hand to `PostgresAdapter::with_pool_config`
    /// (#407). `None` when no replicas are configured.
    #[must_use]
    pub fn read_replicas(&self) -> Option<fraiseql_core::db::postgres::ReadReplicaConfig> {
        self.read_replica_policy().with_urls(self.read_replica_urls.clone())
    }

    /// pgvector scan behaviour for every pool this server builds (#1116).
    ///
    /// The single seam, like [`read_replicas`](Self::read_replicas) above it: the
    /// server binary, `fraiseql run` and every per-tenant pool read this rather
    /// than assembling the struct themselves, so a filtered similarity search
    /// cannot silently under-return on one of them and not the others.
    #[must_use]
    pub const fn vector_scan(&self) -> fraiseql_core::db::postgres::VectorScanConfig {
        fraiseql_core::db::postgres::VectorScanConfig {
            hnsw:      self.vector_hnsw_iterative_scan,
            ivfflat:   self.vector_ivfflat_iterative_scan,
            ef_search: self.vector_hnsw_ef_search,
        }
    }

    /// Effective `service_sdl_require_auth` (#1717): as written when set, else required.
    ///
    /// The SDL serves the schema, so it answers its own switch and no other's:
    /// opening introspection does not open it. The single seam: the gate on
    /// `{ _service { sdl } }` and the boot warning that a gateway has no credential to
    /// present both read this, so they cannot disagree.
    #[must_use]
    pub fn service_sdl_requires_auth(&self) -> bool {
        self.service_sdl_require_auth.unwrap_or(true)
    }

    /// Effective `schema_export_require_auth`: as written when set, else required.
    ///
    /// Schema export serves the schema, so it answers its own switch and no other's.
    #[must_use]
    pub fn schema_export_requires_auth(&self) -> bool {
        self.schema_export_require_auth.unwrap_or(true)
    }

    /// Effective `metadata_require_auth`: as written when set, else required.
    ///
    /// The metadata endpoint describes the schema, so it answers its own switch and no
    /// other's.
    #[must_use]
    pub fn metadata_requires_auth(&self) -> bool {
        self.metadata_require_auth.unwrap_or(true)
    }

    /// Effective `subscription_require_auth`: as written when set, else
    /// `graphql_requires_auth`, whether `/graphql` refuses a caller that presents no
    /// credential.
    ///
    /// Subscriptions carry data, so unset they admit exactly the callers `/graphql`
    /// admits: one posture per server, whatever the introspection switches say.
    #[must_use]
    pub fn subscription_requires_auth(&self, graphql_requires_auth: bool) -> bool {
        self.subscription_require_auth.unwrap_or(graphql_requires_auth)
    }

    /// Effective `playground_require_auth`: as written when set, else
    /// `graphql_requires_auth`, as for
    /// [`subscription_requires_auth`](Self::subscription_requires_auth).
    #[must_use]
    pub fn playground_requires_auth(&self, graphql_requires_auth: bool) -> bool {
        self.playground_require_auth.unwrap_or(graphql_requires_auth)
    }

    /// Effective `suggestions_enabled` in `deployment`: as written when set, else
    /// off in production and on in development.
    ///
    /// The single seam: the executor, the subscription manager and the boot warning all
    /// read this, and the builder resolves the deployment once and passes it here.
    #[must_use]
    pub const fn suggestions_enabled_in(
        &self,
        deployment: fraiseql_guard::deployment::Deployment,
    ) -> bool {
        match self.suggestions_enabled {
            Some(on) => on,
            None => matches!(deployment, fraiseql_guard::deployment::Deployment::Development),
        }
    }

    /// Effective `@stream` continuation batch size (#387).
    ///
    /// The 100-row default lives here — the single seam — so every consumer
    /// agrees on it.
    #[must_use]
    pub fn graphql_incremental_batch_size(&self) -> u32 {
        self.graphql_incremental_batch_size.unwrap_or(100)
    }

    /// `[tenancy.persistence]`: persistence needs the tenancy runtime and a usable
    /// `secret_ref_prefix`, and a prefix needs persistence to be read at all.
    fn validate_tenancy_persistence(&self) -> Result<(), String> {
        let persistence = &self.tenancy.persistence;
        if let Some(prefix) = &persistence.secret_ref_prefix {
            crate::tenancy::secret_ref::SecretRefScope::new(prefix)?;
            if !persistence.enabled {
                return Err("[tenancy.persistence] secret_ref_prefix is set but enabled is \
                            false: nothing would read it"
                    .to_string());
            }
        }
        if !persistence.enabled {
            return Ok(());
        }
        if !self.tenancy.runtime.enabled {
            return Err("[tenancy.persistence] enabled requires [tenancy.runtime] enabled: \
                        there are no tenants to keep without it"
                .to_string());
        }
        if persistence.secret_ref_prefix.is_none() {
            return Err("[tenancy.persistence] enabled requires secret_ref_prefix: the path \
                        under which each tenant's secrets live in the secrets backend"
                .to_string());
        }
        if persistence.retry_interval_secs == 0 {
            return Err("[tenancy.persistence] retry_interval_secs must be at least 1: a held \
                        tenant's database would be tried again without pause"
                .to_string());
        }
        if cfg!(not(feature = "secrets")) {
            return Err("[tenancy.persistence] enabled needs a build with the `secrets` \
                        feature: each tenant's credentials are read from the secrets backend"
                .to_string());
        }
        Ok(())
    }

    /// Validate configuration.
    ///
    /// # Errors
    ///
    /// Returns error if:
    /// - `metrics_enabled` is true but `metrics_token` is not set
    /// - `[database_tls]` cannot be lowered onto a working connector
    /// - `metrics_token` is set but too short (< 16 characters)
    /// - `admin_auth_max_failures` is 0
    /// - `auth` config is set but invalid (e.g., empty issuer)
    /// - `tls` is enabled but cert or key path is missing
    /// - TLS minimum version is invalid
    /// - In production mode: `playground_enabled` is true
    /// - `cors_enabled` is true and `cors_origins` contains `"*"`
    /// - In production mode: `cors_enabled` is true but `cors_origins` is empty
    /// - `[tenancy.runtime] default_hosts` holds an entry that is not a bare host name
    pub fn validate(&self) -> Result<(), String> {
        // A Flight view name reaches SQL as a quoted identifier; only a plain identifier
        // names the view an operator meant.
        #[cfg(feature = "arrow")]
        if let Some(bad) = self.flight_views.iter().find(|v| !is_plain_identifier(v)) {
            return Err(format!(
                "flight_views: {bad:?} is not a plain SQL identifier ([A-Za-z_][A-Za-z0-9_]*)"
            ));
        }

        #[cfg(feature = "auth")]
        if let Some(ref ss) = self.session_state {
            ss.validate()?;
        }

        #[cfg(feature = "inbound-email")]
        for (name, mailbox) in &self.mailbox {
            if let Some(ref imap) = mailbox.imap {
                imap.validate(name)?;
            }
        }

        if let Some(ref ao) = self.async_operations {
            ao.validate()?;
        }

        // `[egress]` replaced the sources-only list, with no alias: two lists were how a
        // host came to be allowed for one guest and refused for another.
        #[cfg(feature = "sources")]
        if self.sources.as_ref().is_some_and(|s| s.replaced_allowed_domains.is_some()) {
            return Err("[sources] allowed_domains moved to [egress] allowed_domains, the one \
                        list functions and source connectors call out under. Move the list \
                        there"
                .to_string());
        }

        self.tenancy.runtime.normalised_default_hosts()?;

        // #633: a zero interval would measure in a busy loop.
        if self.tenancy.storage_quota.interval_secs == 0 {
            return Err("[tenancy.storage_quota] interval_secs must be at least 1".to_string());
        }

        self.validate_tenancy_persistence()?;

        // Enriched identity (#1324): `provision` is legal on one of the two
        // profiles that share `EnrichmentQueryConfig`.
        #[cfg(feature = "auth")]
        if let Some(ref identity) = self.identity {
            identity.validate()?;
        }

        if self.metrics_enabled {
            match &self.metrics_token {
                None => {
                    return Err("metrics_enabled is true but metrics_token is not set. \
                         Set FRAISEQL_METRICS_TOKEN or metrics_token in config."
                        .to_string());
                },
                Some(token) if token.len() < 16 => {
                    return Err(
                        "metrics_token must be at least 16 characters for security.".to_string()
                    );
                },
                Some(_) => {},
            }
        }

        // The limiter blocks an address once its failures reach the budget, so 0 would
        // refuse every address after its first failure, a correct token included.
        if self.admin_auth_max_failures == 0 {
            return Err("admin_auth_max_failures must be a positive number of failed admin \
                        authentication attempts: 0 would block every address after its \
                        first failure. Set it to 1 or more."
                .to_string());
        }

        // Admin API validation
        if self.admin_api_enabled && self.admin_token.is_none() {
            return Err("admin_api_enabled is true but admin_token is not set. \
                 Set FRAISEQL_ADMIN_TOKEN or admin_token in config."
                .to_string());
        }
        // The strength rules hold whenever a token is set, not only with the admin API on:
        // `admin_token` alone gates the RBAC, API-key, SAML-IdP, SCIM-token, identity and
        // suppression routers.
        if self.admin_token.as_ref().is_some_and(|token| token.len() < 32) {
            return Err("admin_token must be at least 32 characters for security.".to_string());
        }
        if let Some(ref ro_token) = self.admin_readonly_token {
            if ro_token.len() < 32 {
                return Err(
                    "admin_readonly_token must be at least 32 characters for security.".to_string()
                );
            }
            if Some(ro_token) == self.admin_token.as_ref() {
                return Err("admin_readonly_token must differ from admin_token.".to_string());
            }
        }

        // Incremental delivery (#387, #958): refuse inert or degenerate shapes loudly.
        match self.graphql_incremental_batch_size {
            Some(_) if !self.enable_graphql_incremental => {
                return Err("graphql_incremental_batch_size is set but \
                     enable_graphql_incremental is false — the batch size only applies to \
                     an incremental delivery. Enable enable_graphql_incremental or remove \
                     the setting."
                    .to_string());
            },
            Some(0) => {
                return Err("graphql_incremental_batch_size must be at least 1.".to_string());
            },
            _ => {},
        }

        // Read replicas (#407): refuse inert or malformed shapes loudly.
        if self.read_replica_pin_after_write_ms.is_some() && self.read_replica_urls.is_empty() {
            return Err("read_replica_pin_after_write_ms is set but read_replica_urls is \
                 empty — the pin window only applies to replica routing. Configure \
                 read_replica_urls or remove the pin setting."
                .to_string());
        }
        if self.read_replica_urls.iter().any(|u| u.trim().is_empty()) {
            return Err("read_replica_urls contains an empty URL.".to_string());
        }
        // Bounded staleness (#957): same rule — a lag budget or a probe cadence
        // without replicas describes routing that does not happen.
        if self.read_replica_max_lag_ms.is_some() && self.read_replica_urls.is_empty() {
            return Err("read_replica_max_lag_ms is set but read_replica_urls is empty — a \
                 staleness budget only applies to replica routing. Configure \
                 read_replica_urls or remove the budget."
                .to_string());
        }
        if self.read_replica_health_probe_interval_ms.is_some() && self.read_replica_urls.is_empty()
        {
            return Err("read_replica_health_probe_interval_ms is set but read_replica_urls \
                 is empty — there is nothing to probe. Configure read_replica_urls or remove \
                 the interval."
                .to_string());
        }
        // The adapter refuses these too, at pool construction. Refusing here as
        // well is what makes it a *configuration* error the operator sees from
        // `validate()`, before any pool is built.
        if self.read_replica_health_probe_interval_ms == Some(0) {
            return Err("read_replica_health_probe_interval_ms is 0 — probing every replica \
                 in a tight loop is never intended. Set a positive interval or remove it."
                .to_string());
        }
        if let Some(max_lag) = self.read_replica_max_lag_ms {
            let probe = self.read_replica_health_probe_interval_ms.unwrap_or(1000);
            if max_lag <= probe {
                return Err(format!(
                    "read_replica_max_lag_ms ({max_lag}) must be greater than \
                     read_replica_health_probe_interval_ms ({probe}): a replica's eligibility \
                     ages its last probe, so a staleness budget no larger than the probe \
                     period would drop even a fully caught-up replica out of rotation for \
                     part of every cycle. Lower the probe interval or raise the budget."
                ));
            }
        }

        // Validate OIDC config if present
        if let Some(ref auth) = self.auth {
            auth.validate().map_err(|e| e.to_string())?;
        }

        if let Some(ref issuer) = self.auth_issuer {
            issuer.validate()?;
        }

        // Validate TLS config if present and enabled
        if let Some(ref tls) = self.tls {
            if tls.enabled {
                if !tls.cert_path.exists() {
                    return Err(format!(
                        "TLS enabled but certificate file not found: {}",
                        tls.cert_path.display()
                    ));
                }
                if !tls.key_path.exists() {
                    return Err(format!(
                        "TLS enabled but key file not found: {}",
                        tls.key_path.display()
                    ));
                }

                // Validate TLS version
                if !["1.2", "1.3"].contains(&tls.min_version.as_str()) {
                    return Err("TLS min_version must be '1.2' or '1.3'".to_string());
                }

                // Validate mTLS config if required
                if tls.require_client_cert {
                    if let Some(ref ca_path) = tls.client_ca_path {
                        if !ca_path.exists() {
                            return Err(format!("Client CA file not found: {}", ca_path.display()));
                        }
                    } else {
                        return Err(
                            "require_client_cert is true but client_ca_path is not set".to_string()
                        );
                    }
                }
            }
        }

        // Pool invariants
        if self.pool_max_size == 0 {
            return Err("pool_max_size must be at least 1".to_string());
        }
        if self.pool_min_size > self.pool_max_size {
            return Err(format!(
                "pool_min_size ({}) must not exceed pool_max_size ({})",
                self.pool_min_size, self.pool_max_size
            ));
        }
        if self.pool_timeout_secs == 0 {
            return Err("pool_timeout_secs must be > 0. A zero-second timeout would cause every \
                 connection acquisition to fail immediately. Use a positive value (e.g. 30) \
                 or remove the field to use the default (30s)."
                .to_string());
        }

        // Validate database TLS config by *building* it, rather than by checking the
        // ssl mode against a second, hand-maintained allow-list. The old list accepted
        // `allow` and `verify-ca`, which the connector cannot honour, so validation
        // passing said nothing about whether the setting could take effect (#801).
        self.postgres_tls()?;
        self.transaction_retry()?;
        if let Some(ref db_tls) = self.database_tls {
            if let Some(ref ca_path) = db_tls.ca_bundle_path {
                if !ca_path.exists() {
                    return Err(format!("CA bundle file not found: {}", ca_path.display()));
                }
            }
        }

        // Rate limiting sanity check
        if let Some(ref rl) = self.rate_limiting {
            let per_ip = rl.policy.requests_per_second;
            let per_user = rl.policy.requests_per_second_per_user;
            if let Some(per_user) = per_user.filter(|&u| per_ip > 0 && u > 0 && per_ip > u) {
                tracing::warn!(
                    requests_per_second = per_ip,
                    requests_per_second_per_user = per_user,
                    "requests_per_second exceeds requests_per_second_per_user — authenticated \
                     users are more restricted than anonymous IPs"
                );
            }
        }

        // Production safety validation
        #[cfg(feature = "auth-saml")]
        if let Some(ref saml) = self.saml {
            saml.validate()?;
            if self.auth_issuer.is_none() {
                return Err("[saml] requires [auth_issuer]: a verified assertion mints a \
                            session token that this server signs and must itself be able \
                            to validate. Configure [auth_issuer] (url, audience) or remove \
                            [saml]."
                    .to_string());
            }
        }

        self.application_pool.validate()?;
        if let Some(ref database) = self.control.database {
            database.check()?;
        }

        if let Some(ref scim) = self.scim {
            scim.validate()?;
            if scim.enabled && self.admin_token.is_none() {
                return Err("[scim] enabled = true requires admin_token: provisioning \
                            credentials are minted through /api/scim/tokens, which sits \
                            behind the admin bearer. Without it the SCIM surface would be \
                            mounted with no way to issue a credential for it."
                    .to_string());
            }
        }

        // The SQL console (#962). Three separate things have to be true for the
        // most powerful endpoint on the server to exist, and each missing one is
        // refused by name at boot rather than producing a route that quietly is
        // not there — an operator who configured a console and got a 404 has no
        // way to tell "not mounted" from "wrong URL".
        if let Some(ref admin_sql) = self.admin_sql {
            admin_sql.validate()?;
            if admin_sql.enabled {
                if !cfg!(feature = "admin-sql") {
                    return Err("[admin_sql] enabled = true requires the `admin-sql` cargo \
                                feature, which this binary was not built with. The endpoint \
                                executes operator-supplied SQL, so it is not compiled in by \
                                default. Rebuild with --features admin-sql, or set \
                                [admin_sql] enabled = false."
                        .to_string());
                }
                if !self.admin_api_enabled {
                    return Err("[admin_sql] enabled = true requires admin_api_enabled = true: \
                                the SQL console is mounted on the admin API and authenticated \
                                by its tokens."
                        .to_string());
                }
                // No `admin_token.is_none()` check here: the branch above has
                // already established `admin_api_enabled`, and this function
                // refuses that with no `admin_token` further up. The mount is
                // structurally inside `if let Some(write_token) = admin_token`,
                // so "never reachable without a credential" is enforced by
                // construction rather than by a check that could drift.
            }
        }

        // The CORS layer allows exactly the listed origins, and tower-http panics on a
        // wildcard among them, so `"*"` would crash the boot instead of allowing anything.
        if self.cors_enabled && self.cors_origins.iter().any(|o| o == "*") {
            return Err("cors_origins contains \"*\", which the server does not support: \
                 list each origin a browser app is served from, \
                 e.g. cors_origins = [\"https://app.example.com\"]"
                .to_string());
        }

        if Self::is_production_mode() {
            // Playground should be disabled in production
            if self.playground_enabled {
                return Err("playground_enabled is true in production mode. \
                     Disable the playground or set FRAISEQL_ENV=development. \
                     The playground exposes sensitive schema information."
                    .to_string());
            }

            // CORS origins must be explicitly configured in production
            if self.cors_enabled && self.cors_origins.is_empty() {
                return Err("cors_enabled is true but cors_origins is empty in production mode. \
                     This allows requests from ANY origin, which is a security risk. \
                     Explicitly configure cors_origins with your allowed domains, \
                     or disable CORS and set FRAISEQL_ENV=development to bypass this check."
                    .to_string());
            }
        }

        Ok(())
    }

    /// Check if authentication is enabled.
    #[must_use]
    pub const fn auth_enabled(&self) -> bool {
        self.auth.is_some()
    }
}

/// `[A-Za-z_][A-Za-z0-9_]*`.
#[cfg(feature = "arrow")]
fn is_plain_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}
