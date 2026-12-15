//! `[control]`: the role that owns and writes schema `fraiseql_control`, on a pool of its own.
//!
//! The control tables decide what the server serves at its next boot, so the engine's role
//! holds nothing on them (see the `control_schema` module). This section names the role that
//! does: `[control.database] url_env` is the environment variable holding its connection
//! URL, as `[auth.database] url_env` is for first-party auth. The URL carries the control
//! role's password, so nothing here logs or returns it.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};

use super::ServerConfig;

/// `[control]`: settings for the control role.
///
/// ```toml
/// [control.database]
/// url_env = "FRAISEQL_CONTROL_DATABASE_URL"
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ControlServerConfig {
    /// The database the control role connects to (`[control.database]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<ControlDatabaseConfig>,
}

/// `[control.database]`: the control role's connection, as an environment variable's name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ControlDatabaseConfig {
    /// The environment variable that holds the control role's connection URL.
    pub url_env: String,

    /// Connections the pool keeps open. Unset: none until needed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_min: Option<u32>,

    /// The most connections the pool opens. Unset: [`Self::DEFAULT_POOL_MAX`], or
    /// [`Self::DEFAULT_REQUEST_POOL_MAX`] when a store on the request path is configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_max: Option<u32>,

    /// How long a caller waits for a connection, in seconds. Unset:
    /// [`Self::DEFAULT_ACQUIRE_TIMEOUT_SECS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acquire_timeout_secs: Option<u64>,
}

impl ControlDatabaseConfig {
    /// How long a caller waits for a connection when `acquire_timeout_secs` is unset.
    pub const DEFAULT_ACQUIRE_TIMEOUT_SECS: u64 = 30;
    /// The pool's size when `pool_max` is unset and the admin routes and the boot reload
    /// are its only users.
    pub const DEFAULT_POOL_MAX: u32 = 2;
    /// The pool's size when `pool_max` is unset and a configured store is read on the
    /// request path: every authenticated request then waits on this pool.
    pub const DEFAULT_REQUEST_POOL_MAX: u32 = 10;

    /// `[control.database]` reading its URL from `url_env`, with the default pool.
    #[must_use]
    pub fn new(url_env: impl Into<String>) -> Self {
        Self {
            url_env:              url_env.into(),
            pool_min:             None,
            pool_max:             None,
            acquire_timeout_secs: None,
        }
    }

    /// Refuse values that could not work: a `url_env` that is not an environment
    /// variable's name, a pool that can hold no connection, and a minimum above the
    /// configured maximum. A minimum above the default maximum is refused where the pool
    /// opens, which knows the default.
    ///
    /// A refusal never repeats `url_env`'s value when it is not a name, since that value
    /// may be the URL.
    ///
    /// # Errors
    ///
    /// Returns a message naming the key it refuses.
    pub fn check(&self) -> Result<(), String> {
        let name = self.url_env.trim();
        if name.is_empty() {
            return Err("[control.database] url_env is empty: name the environment variable \
                        that holds the control role's connection URL"
                .to_string());
        }
        let is_name = name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && !name.starts_with(|c: char| c.is_ascii_digit());
        if !is_name {
            return Err("[control.database] url_env is not an environment variable name: it \
                        names the variable that holds the URL, and must not hold the URL \
                        itself"
                .to_string());
        }
        if self.pool_max == Some(0) {
            return Err("[control.database] pool_max = 0 leaves the pool no connection".to_string());
        }
        if let (Some(min), Some(max)) = (self.pool_min, self.pool_max) {
            if min > max {
                return Err(format!(
                    "[control.database] pool_min = {min} is above pool_max = {max}"
                ));
            }
        }
        Ok(())
    }
}

/// Open the control pool `config` describes, reading environment variables through
/// `read_env`; `None` when `[control.database]` is absent. `default_max` is its size when
/// `pool_max` is unset ([`default_pool_max`]).
///
/// The pool connects with `[database_tls]`, as every pool on the engine's database does,
/// and with `search_path` pinned (`control_schema::connect_options`). It
/// connects on first use: building it runs no database I/O.
///
/// # Errors
///
/// Returns a message when the section is malformed; when its variable is unset, empty or
/// not a PostgreSQL URL; when `[database_tls]` or `database_url` is invalid; and when the
/// control URL connects as the role `database_url` connects as. No message quotes a URL.
pub fn open_control_pool(
    config: &ServerConfig,
    default_max: u32,
    read_env: impl Fn(&str) -> Option<String>,
) -> Result<Option<PgPool>, String> {
    let Some(database) = &config.control.database else {
        return Ok(None);
    };
    database.check()?;

    let name = database.url_env.trim();
    let url = match read_env(name) {
        Some(url) if url.trim().is_empty() => {
            return Err(format!("[control.database] url_env names `{name}`, which is empty"));
        },
        Some(url) => url,
        None => {
            return Err(format!("[control.database] url_env names `{name}`, which is not set"));
        },
    };
    // The parse error is dropped on purpose: it can quote the URL.
    let options: PgConnectOptions = url.parse().map_err(|_| {
        format!("[control.database] the value of `{name}` is not a PostgreSQL connection URL")
    })?;

    let engine = super::application_pool::connect_options(config)?;
    if options.get_username() == engine.get_username() {
        return Err(format!(
            "[control.database] connects as `{}`, the role database_url connects as: the \
             control role must be a role of its own, so the engine's role holds nothing on \
             schema `{}`",
            engine.get_username(),
            crate::control_schema::CONTROL_SCHEMA
        ));
    }

    let options = crate::control_schema::connect_options(
        super::application_pool::with_database_tls(options, config)?,
    );
    let max = database.pool_max.unwrap_or(default_max);
    let min = database.pool_min.unwrap_or(0);
    if min > max {
        return Err(format!(
            "[control.database] pool_min = {min} is above the pool's default size {max}: set \
             pool_max"
        ));
    }
    let timeout = database
        .acquire_timeout_secs
        .unwrap_or(ControlDatabaseConfig::DEFAULT_ACQUIRE_TIMEOUT_SECS);
    tracing::info!(url_env = name, pool_max = max, "The control role runs on its own pool");
    Ok(Some(
        PgPoolOptions::new()
            .min_connections(min)
            .max_connections(max)
            .acquire_timeout(Duration::from_secs(timeout))
            .connect_lazy_with(options),
    ))
}

/// A configured subsystem that keeps its state in schema `fraiseql_control`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlStore {
    /// The configuration that turns it on, as a refusal names it.
    pub name:        &'static str,
    /// Whether requests read it as they are served, rather than the admin routes alone.
    pub per_request: bool,
}

/// The configured subsystems that keep their state in schema `fraiseql_control`: from the
/// server's configuration and from the compiled schema's `security` section.
#[must_use]
pub fn control_stores(
    config: &ServerConfig,
    schema: &fraiseql_core::schema::CompiledSchema,
) -> Vec<ControlStore> {
    let mut stores = Vec::new();
    if config.admin_token.is_some() {
        stores.push(ControlStore {
            name:        "admin_token (tenant admin tokens and role assignments)",
            per_request: false,
        });
    }
    if crate::api_key::api_key_config_from_schema(schema)
        .is_some_and(|keys| keys.enabled && keys.storage == "postgres")
    {
        stores.push(ControlStore {
            name:        "[security.api_keys] storage = \"postgres\"",
            per_request: true,
        });
    }
    if !config.storage.is_empty() {
        stores.push(ControlStore {
            name:        "[storage.<name>] (its stored bucket policies)",
            per_request: false,
        });
    }
    if config.tenancy.persistence.enabled {
        stores.push(ControlStore {
            name:        "[tenancy.persistence] (stored tenants, their domains and their events)",
            per_request: false,
        });
    }
    if crate::token_revocation::revocation_backend_is_postgres(schema) {
        stores.push(ControlStore {
            name:        "[security.token_revocation] backend = \"postgres\"",
            per_request: true,
        });
    }
    stores
}

/// The control pool's size when `pool_max` is unset.
///
/// [`ControlDatabaseConfig::DEFAULT_POOL_MAX`] for the admin routes alone, and
/// [`ControlDatabaseConfig::DEFAULT_REQUEST_POOL_MAX`] when a store in `stores` is read on
/// the request path.
#[must_use]
pub fn default_pool_max(stores: &[ControlStore]) -> u32 {
    if stores.iter().any(|store| store.per_request) {
        ControlDatabaseConfig::DEFAULT_REQUEST_POOL_MAX
    } else {
        ControlDatabaseConfig::DEFAULT_POOL_MAX
    }
}

/// The refusal for `stores` configured with no control pool to keep their state through.
#[must_use]
pub fn missing_control_database(stores: &[ControlStore]) -> String {
    let names: Vec<&str> = stores.iter().map(|store| store.name).collect();
    format!(
        "{} keep their state in schema `{}`, which the server reaches through a role of its \
         own: add [control.database] with url_env naming the environment variable that holds \
         that role's connection URL",
        names.join(", "),
        crate::control_schema::CONTROL_SCHEMA
    )
}

/// The control pool the binary opens: [`open_control_pool`] over the process environment,
/// when a configured subsystem keeps its state in schema `fraiseql_control`.
///
/// # Errors
///
/// [`missing_control_database`] when a subsystem needs the pool and `[control.database]` is
/// absent; a refusal when the section is set and nothing needs it; and every refusal of
/// [`open_control_pool`].
pub fn open_for_control_stores(
    config: &ServerConfig,
    schema: &fraiseql_core::schema::CompiledSchema,
) -> Result<Option<crate::ControlPool>, String> {
    let stores = control_stores(config, schema);
    match (config.control.database.is_some(), stores.is_empty()) {
        (false, true) => return Ok(None),
        (false, false) => return Err(missing_control_database(&stores)),
        (true, true) => {
            return Err("[control.database] is set, but nothing configured keeps its state in \
                        schema `fraiseql_control`: nothing would use it"
                .to_string());
        },
        (true, false) => {},
    }
    Ok(
        open_control_pool(config, default_pool_max(&stores), |name| std::env::var(name).ok())?
            .map(crate::ControlPool::new),
    )
}

#[cfg(test)]
#[path = "control_tests.rs"]
mod tests;
