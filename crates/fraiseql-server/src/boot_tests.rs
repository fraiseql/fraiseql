//! `build_server`'s order of refusals: what the configuration alone shows is wrong is
//! reported before anything connects.

use super::build_server;
use crate::server_config::ServerConfig;

/// A configuration the server refuses on its own (a `"*"` CORS origin), over a database
/// nothing listens for: the refusal names the configuration, not the connection.
#[tokio::test]
async fn a_configuration_error_is_reported_before_the_database_is_reached() {
    let config = ServerConfig {
        database_url: "postgresql://127.0.0.1:1/unreachable".to_string(),
        cors_enabled: true,
        cors_origins: vec!["*".to_string()],
        ..ServerConfig::default()
    };

    let refusal =
        Box::pin(build_server(config, fraiseql_core::schema::CompiledSchema::new().into()))
            .await
            .err()
            .expect("a wildcard CORS origin must refuse the boot");

    let message = refusal.to_string();
    assert!(message.contains("cors_origins"), "the configuration error first: {message}");
}
