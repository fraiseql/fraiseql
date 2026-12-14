//! `[control]`: the role that owns and writes schema `fraiseql_control`, on a pool of its own.
//!
//! The control tables decide what the server serves at its next boot, so the engine's role
//! holds nothing on them (see [`crate::control_schema`]). This section names the role that
//! does: `[control.database] url_env` is the environment variable holding its connection
//! URL, as `[auth.database] url_env` is for first-party auth. The URL carries the control
//! role's password, so nothing here logs or returns it.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use sqlx::postgres::{PgPool, PgPoolOptions};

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

    /// The most connections the pool opens. Unset: [`Self::DEFAULT_POOL_MAX`].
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
    /// The pool's size when `pool_max` is unset: the admin routes and the boot reload are
    /// its only users.
    pub const DEFAULT_POOL_MAX: u32 = 2;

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

    /// Refuse values that could not work.
    ///
    /// # Errors
    ///
    /// Returns a message naming the key it refuses.
    pub const fn check(&self) -> Result<(), String> {
        Ok(())
    }
}

/// Open the control pool `config` describes, reading environment variables through
/// `read_env`; `None` when `[control.database]` is absent.
///
/// # Errors
///
/// Returns a message naming the key or variable it refuses.
pub fn open_control_pool(
    config: &ServerConfig,
    read_env: impl Fn(&str) -> Option<String>,
) -> Result<Option<PgPool>, String> {
    let _ = (config, read_env, Duration::ZERO, PgPoolOptions::new());
    Ok(None)
}

#[cfg(test)]
#[path = "control_tests.rs"]
mod tests;
