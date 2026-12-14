//! A server whose control tables sit on a role of their own, as `[control.database]`
//! requires: the suites that configure an admin token boot on a [`SeparatedDatabase`].

use fraiseql_server::server_config::{ControlDatabaseConfig, ControlServerConfig, ServerConfig};
pub use fraiseql_test_support::separated::{SeparatedDatabase, separated_database};

/// `config` on `db`: the engine logs in as `db`'s engine role, and `[control.database]`
/// names a variable, of `db`'s own, that holds the control role's URL.
///
/// The variable is set here. Its name carries the engine role's, so parallel tests, each
/// on a database of its own, never read another's.
#[must_use]
pub fn on(db: &SeparatedDatabase, config: ServerConfig) -> ServerConfig {
    let url_env = format!("FRAISEQL_TEST_CONTROL_URL_{}", db.engine_role().to_uppercase());
    std::env::set_var(&url_env, db.control_url());
    ServerConfig {
        database_url: db.engine_url(),
        control: ControlServerConfig {
            database: Some(ControlDatabaseConfig::new(url_env)),
        },
        ..config
    }
}

/// A separated database for the test tagged `tag`, or `None` after printing why the test
/// skips.
#[allow(clippy::print_stderr)] // Reason: a skipped test says why on stderr.
pub async fn database_or_skip(tag: &str) -> Option<SeparatedDatabase> {
    let db = separated_database(tag).await;
    if db.is_none() {
        eprintln!("SKIP {tag}: DATABASE_URL not set");
    }
    db
}
