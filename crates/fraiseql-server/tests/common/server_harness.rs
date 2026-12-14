//! In-process test server that binds to an ephemeral port.
//!
//! Every server here is built by [`fraiseql_server::build_server`], the one way a program
//! builds a server: over PostgreSQL at the configuration's `database_url`, with the pools,
//! storage, revocation, tenancy and REST write surface the binary attaches.
//!
//! # Usage
//!
//! ```no_run
//! // `database` is the suite's own `Option<FreshDatabase>`, `None` without PostgreSQL.
//! let Some(server) = TestServer::on_database(database, config, schema).await else {
//!     return;
//! };
//! // server.url is "http://127.0.0.1:{port}"
//! // Server shuts down when TestServer is dropped.
//! ```

use std::sync::Arc;

use fraiseql_core::schema::CompiledSchema;
use fraiseql_server::{Server, build_server, server_config::ServerConfig};
use fraiseql_test_support::boot_locks::FreshDatabase;
use tokio::{net::TcpListener, sync::oneshot};

/// An in-process HTTP server bound to an ephemeral port for integration testing.
pub struct TestServer {
    /// Base URL of the running server (e.g., `"http://127.0.0.1:12345"`).
    pub url:       String,
    /// Bound port.
    pub port:      u16,
    /// The database the server was built on, when the harness created it: dropped (and
    /// the database with it) after the server.
    pub database:  Option<FreshDatabase>,
    /// The engine's database and its control role, when the harness built the server on
    /// one: dropped after the server, as `database` is.
    pub separated: Option<fraiseql_test_support::separated::SeparatedDatabase>,
    // Dropping this sender triggers graceful shutdown via the oneshot channel.
    _shutdown:     oneshot::Sender<()>,
}

/// The default configuration, with `cors_enabled` off: the default `cors_enabled = true`
/// with no origins is refused in production mode (#874).
pub fn base_config() -> ServerConfig {
    ServerConfig {
        cors_enabled: false,
        ..ServerConfig::default()
    }
}

impl TestServer {
    /// Start a server over the database at `database_url` with the default configuration.
    ///
    /// # Panics
    ///
    /// Panics if the listener cannot be bound or the server fails to start.
    pub async fn start(database_url: &str, schema: CompiledSchema) -> Self {
        Box::pin(Self::start_with_config(database_url, base_config(), schema)).await
    }

    /// Start a server from `config`, over the database at `database_url` (which replaces
    /// `config.database_url`).
    ///
    /// # Panics
    ///
    /// Panics if the listener cannot be bound or the server fails to start.
    pub async fn start_with_config(
        database_url: &str,
        mut config: ServerConfig,
        schema: CompiledSchema,
    ) -> Self {
        config.database_url = database_url.to_string();
        let server =
            Box::pin(build_server(config, schema.into())).await.expect("the server builds");
        Self::serve(server).await
    }

    /// Start a server from `config` on `database`, a database of the test's own, which
    /// the server holds until it is dropped; `None` when there is none (no PostgreSQL),
    /// so the test skips.
    ///
    /// The caller creates the database (`fresh_database`), so a suite's own source shows
    /// that it needs PostgreSQL: this module is compiled into every suite, DB-less ones too.
    ///
    /// # Panics
    ///
    /// Panics if the listener cannot be bound or the server fails to start.
    pub async fn on_database(
        database: Option<FreshDatabase>,
        config: ServerConfig,
        schema: CompiledSchema,
    ) -> Option<Self> {
        let database = database?;
        let mut server = Box::pin(Self::start_with_config(&database.url(), config, schema)).await;
        server.database = Some(database);
        Some(server)
    }

    /// Start a server from `config` on `database`, a database with an engine role and a
    /// control role of the test's own ([`super::control::on`]); `None` when there is none
    /// (no PostgreSQL), so the test skips. For a configuration that keeps state in schema
    /// `fraiseql_control`, such as an admin token.
    ///
    /// # Panics
    ///
    /// Panics if the listener cannot be bound or the server fails to start.
    pub async fn on_separated(
        database: Option<fraiseql_test_support::separated::SeparatedDatabase>,
        config: ServerConfig,
        schema: CompiledSchema,
    ) -> Option<Self> {
        let database = database?;
        let config = super::control::on(&database, config);
        let url = config.database_url.clone();
        let mut server = Box::pin(Self::start_with_config(&url, config, schema)).await;
        server.separated = Some(database);
        Some(server)
    }

    /// Start a server from `config` over `database_url` **and** a caller-held token revocation
    /// manager, so a test can revoke through the very manager the mount enforces.
    ///
    /// `[security.token_revocation]` with the `memory` backend builds a manager the test
    /// cannot reach; this installs one it can, exactly as the binary's PostgreSQL boot
    /// path installs the Postgres-backed store.
    ///
    /// # Panics
    ///
    /// Panics if the listener cannot be bound or the server fails to start.
    pub async fn start_with_revocation(
        database_url: &str,
        mut config: ServerConfig,
        schema: CompiledSchema,
        revocation: Arc<fraiseql_server::token_revocation::TokenRevocationManager>,
    ) -> Self {
        config.database_url = database_url.to_string();
        let server = Box::pin(build_server(config, schema.into()))
            .await
            .expect("the server builds")
            .with_revocation_manager(revocation);
        Self::serve(server).await
    }

    /// Serve `server` on an ephemeral port until the returned handle is dropped.
    ///
    /// # Panics
    ///
    /// Panics if the listener cannot be bound.
    pub async fn serve(server: Server) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind to ephemeral port");
        let port = listener.local_addr().expect("local addr").port();
        let (tx, rx) = oneshot::channel::<()>();

        tokio::spawn(async move {
            server
                .serve_on_listener(listener, async {
                    let _ = rx.await; // intentional
                })
                .await
                .expect("server task failed");
        });

        // Give the Tokio task time to enter the accept loop.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        Self {
            url: format!("http://127.0.0.1:{port}"),
            port,
            database: None,
            separated: None,
            _shutdown: tx,
        }
    }
}
