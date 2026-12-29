//! Server lifecycle: serve, `serve_with_shutdown`, and `shutdown_signal`.

use std::{future::Future, net::SocketAddr};

use axum::serve::ListenerExt;
use tokio::net::TcpListener;
use tracing::{info, warn};

use super::{Result, Server, ServerError, TlsSetup};

/// Disable Nagle's algorithm on an accepted connection, to minimise latency for small
/// GraphQL responses.
type NodelayTap = fn(&mut tokio::net::TcpStream);

fn set_nodelay(tcp_stream: &mut tokio::net::TcpStream) {
    if let Err(err) = tcp_stream.set_nodelay(true) {
        warn!("failed to set TCP_NODELAY: {err:#}");
    }
}

impl Server {
    /// Start server and listen for requests.
    ///
    /// Uses SIGUSR1-aware shutdown signal when a schema path is configured,
    /// enabling zero-downtime schema reloads via `kill -USR1 <pid>`.
    ///
    /// # Errors
    ///
    /// Returns error if server fails to bind or encounters runtime errors.
    pub fn serve(self) -> impl Future<Output = Result<()>> + Send {
        self.serve_with_shutdown(Self::shutdown_signal())
    }

    /// Build the resolver a stored tenant's `connection_ref` reads through, when there is a
    /// tenant registry (#1637).
    ///
    /// # Errors
    ///
    /// [`ServerError::ConfigError`] when no secrets manager is installed, or the installed
    /// one cannot confine a tenant to its own slots.
    #[cfg(feature = "secrets")]
    fn resolve_tenant_secrets(&mut self) -> Result<()> {
        if self.tenant_store.is_none() {
            return Ok(());
        }
        let Some(secrets) = self.secrets_manager.clone() else {
            return Err(ServerError::ConfigError(
                "[tenancy.persistence] enabled needs a secrets backend: set \
                 FRAISEQL_SECRETS_BACKEND to vault or file, where each tenant's credentials \
                 live under secret_ref_prefix"
                    .to_string(),
            ));
        };
        let prefix =
            self.config.tenancy.persistence.secret_ref_prefix.as_deref().unwrap_or_default();
        let scope = crate::tenancy::secret_ref::SecretRefScope::new(prefix)
            .map_err(ServerError::ConfigError)?;
        let resolver = crate::tenancy::credentials::TenantSecretResolver::new(scope, secrets)
            .map_err(ServerError::ConfigError)?;
        self.tenant_secrets = Some(std::sync::Arc::new(resolver));
        Ok(())
    }

    /// No tenant registry without the `secrets` feature: the configuration refuses one.
    #[cfg(not(feature = "secrets"))]
    #[allow(clippy::unnecessary_wraps)] // Reason: the same signature as the `secrets` build, so the call site has no cfg
    const fn resolve_tenant_secrets(&self) -> Result<()> {
        Ok(())
    }

    /// Refuse to serve when the role the executor runs as can reach schema
    /// `fraiseql_control` other than through the control role.
    ///
    /// # Errors
    ///
    /// [`ServerError::ConfigError`] listing every path found, or
    /// [`ServerError::Database`] when a role or the catalog cannot be read.
    async fn refuse_unseparated_control(&self, control: &sqlx::PgPool) -> Result<()> {
        use crate::control_schema::{CONTROL_SCHEMA, separation_refusals};

        let engine = self.executor.connected_role().await.map_err(|e| {
            ServerError::Database(format!("could not read the engine's database role: {e}"))
        })?;
        let control_role: String = sqlx::query_scalar("SELECT current_user::text")
            .fetch_one(control)
            .await
            .map_err(|e| {
                ServerError::Database(format!("could not read the control database role: {e}"))
            })?;
        let refusals = separation_refusals(control, CONTROL_SCHEMA, &engine, &control_role)
            .await
            .map_err(|e| {
            ServerError::Database(format!(
                "could not read the catalog of schema `{CONTROL_SCHEMA}`: {e}"
            ))
        })?;
        if refusals.is_empty() {
            return Ok(());
        }
        let found: Vec<String> = refusals.iter().map(|r| format!("  - {}", r.detail)).collect();
        Err(ServerError::ConfigError(format!(
            "schema `{CONTROL_SCHEMA}` holds what decides who this server lets in, and the \
             engine's role `{engine}` must not reach it other than through the control role \
             `{control_role}`. Found:\n{}",
            found.join("\n")
        )))
    }

    /// Provision the persistent schemas the router is about to depend on.
    ///
    /// Everything here is async, must happen before the first request is served, and
    /// must **fail the boot** rather than leave an endpoint mounted over a table that
    /// does not exist. `build_router` is synchronous, so it cannot do any of it.
    ///
    /// Reached only through `provisioned_app_state`, which every serve entry point —
    /// [`Self::serve_with_shutdown`], [`Self::serve_on_listener`] and `serve_mcp_stdio`
    /// — obtains its state from. It used to be inlined in the first only, so the
    /// in-process test harness — which serves on a listener — reached the routes
    /// without ever running the DDL behind them. #748 (a parse error in the RBAC schema
    /// that aborted boot outright) was therefore invisible to every integration test in
    /// the workspace: they got a happily-running server that answered `500` on the RBAC
    /// routes. A boot step that only some entry points perform is the same class of
    /// defect as a guard only some call sites consult; #1332 was the stdio transport
    /// skipping it.
    ///
    /// **Scope is deliberately "what the mounted routes need in place", not "every
    /// startup step".** Subsystem startup that opens external connections — the
    /// observer runtime, Flight, the IMAP/cron/source pollers — is
    /// `start_capabilities`, which every entry point calls after building its router.
    /// The functions runtime moved here in #896, once it stopped needing a file on
    /// disk: every entry point must mount the same before-mutation hooks, or the
    /// in-process one greens a dispatch surface that never ran.
    ///
    /// # Errors
    ///
    /// Returns [`ServerError::Database`] if any subsystem's schema cannot be created,
    /// and [`ServerError::ConfigError`] if a setting cannot be honoured. Usage
    /// persistence is the one deliberate exception: it degrades to in-memory counters
    /// with a warning, because losing metering is not worth refusing to serve traffic.
    pub(super) async fn provision_persistent_schemas(&mut self) -> Result<()> {
        // A password reset ends the access tokens the old password signed through the token
        // revocation; without it, a reset would leave them valid. Refused here, the step
        // every serve entry point takes, once the binary has installed its revocation store.
        #[cfg(feature = "auth")]
        if self.local_password_state.is_some() && self.access_denial().is_none() {
            return Err(ServerError::ConfigError(
                "[auth.local] password = true needs [security.token_revocation] enabled: a \
                 password reset ends the access tokens of the old password through it"
                    .to_string(),
            ));
        }
        // #1175: refused before anything mounts, so the router, the email pollers and the
        // dispatch sweep can read the ledger settings without failing.
        #[cfg(feature = "inbound")]
        self.config.inbound_dispatch.settings().map_err(ServerError::ConfigError)?;
        // The function-dispatch ledger's settings, refused here for the same reason.
        #[cfg(feature = "functions-runtime")]
        self.config.function_dispatch.settings().map_err(ServerError::ConfigError)?;

        // First-party auth refuses a database an earlier release provisioned, before
        // provisioning creates its empty tables in schema `auth`.
        #[cfg(feature = "auth")]
        if let Some(pool) = self.auth_pool.as_ref() {
            crate::auth_database::refuse_earlier_auth_tables(pool).await?;
        }

        // Every table a mounted route depends on, one ordered step per configured
        // subsystem, each under the migration lock.
        super::provision::run(self.provision_steps()).await?;

        // The control tables exist now: refuse to serve when the engine's role could reach
        // them. Every path found is named, not only the first.
        if let Some(control) = self.pools.control() {
            self.refuse_unseparated_control(control.pool()).await?;
        }

        // A stored tenant's credentials are read through the secrets manager, which the
        // binary installs after construction: resolved here, before anything is served.
        self.resolve_tenant_secrets()?;

        // [auth_issuer]: the ring's first read, now that its table exists. A ring
        // that cannot be read refuses the boot: every sign-in would fail.
        #[cfg(feature = "auth")]
        if let Some(ref issuer) = self.first_party {
            issuer.ring().tick(crate::first_party::unix_now()?).await.map_err(|e| {
                ServerError::ConfigError(format!("[auth_issuer]: the signing keys: {e}"))
            })?;
        }

        // Initialize usage persistence backend if configured.
        // Must run before build_router() so the aggregator is populated before
        // serving requests, but after the DB pool is available (async context).
        if let Some(ref usage_cfg) = self.config.usage.clone() {
            use std::time::Duration;

            use sqlx::postgres::PgPoolOptions;

            use crate::usage::aggregator::{PostgresBackend, global_aggregator};

            match PgPoolOptions::new()
                .max_connections(2) // small dedicated pool — only used for periodic flushes
                .connect(&self.config.database_url)
                .await
            {
                Ok(pool) => {
                    match PostgresBackend::new(pool).await {
                        Ok(backend) => {
                            let backend = std::sync::Arc::new(backend);
                            // Upgrade global aggregator's backend from NoopBackend.
                            global_aggregator().set_backend(backend.clone());
                            // Restore persisted counters before serving requests.
                            // A failed load is NOT recoverable-by-continuing: the
                            // flush loop would then be writing to a store this
                            // process could not read. Revert to the in-memory
                            // NoopBackend and do not arm the loop at all, so
                            // billing counters are never touched by a process that
                            // does not know what they were (#861).
                            if let Err(e) = global_aggregator().load_from_backend().await {
                                tracing::error!(
                                    error = %e,
                                    "Usage persistence: startup load failed — persistence is \
                                     DISABLED for this process. Counters are in-memory only and \
                                     will not be written back. Restart once the store is \
                                     reachable."
                                );
                                global_aggregator().set_backend(std::sync::Arc::new(
                                    crate::usage::aggregator::NoopBackend,
                                ));
                            } else {
                                info!("Usage persistence: loaded counters from PostgreSQL");
                                // The flush loop starts with the other provisioned tasks.
                                self.usage_flush_interval =
                                    Some(Duration::from_secs(usage_cfg.flush_interval_secs));
                            }
                        },
                        Err(e) => {
                            warn!(
                                error = %e,
                                "Usage persistence: PostgresBackend initialization failed — \
                                 continuing with in-memory (NoopBackend)"
                            );
                        },
                    }
                },
                Err(e) => {
                    warn!(
                        error = %e,
                        "Usage persistence: failed to connect to PostgreSQL — \
                         continuing with in-memory (NoopBackend)"
                    );
                },
            }
        }

        // Prepare functions-runtime dispatch (load modules, register runtimes, attach
        // the `send_email` wiring) before the router is built, so `build_app_state`
        // mounts the before-mutation hooks and after:mutation functions actually fire.
        //
        // This step lived on `serve_with_shutdown` alone until #896, because it
        // re-read the compiled schema from `config.schema_path` and `serve_on_listener`
        // is driven with an in-memory schema and no file on disk. It now reads the
        // functions section the server was built with, so it belongs here with every
        // other provisioning step — and the in-process entry point stops silently
        // mounting no functions at all.
        #[cfg(feature = "functions-runtime")]
        self.prepare_functions_runtime().await?;

        Ok(())
    }

    /// Start the background tasks every serve entry point runs once provisioning is done.
    ///
    /// Spawned here rather than at construction so a built-but-never-served `Server`
    /// leaves no task (and no connection) behind.
    ///
    /// # Errors
    ///
    /// Returns [`ServerError::ConfigError`] if a change-feed connector cannot be built
    /// from the configured database URL and TLS settings.
    pub(super) fn start_provisioned_tasks(&mut self) -> Result<()> {
        // #1577: the result cache's feed to every other server. Here, like the refreshers
        // below, so every serve entry point starts it and a built-but-never-served Server
        // leaves no task (and no connection) behind; its cache stays suspended.
        if let Some(parts) = self.cache_feed.take() {
            let tls = self.config.postgres_tls().map_err(ServerError::ConfigError)?;
            let connector =
                fraiseql_core::db::postgres::NotifyConnector::new(&self.config.database_url, tls)
                    .map_err(|e| ServerError::ConfigError(e.to_string()))?;
            let instance = uuid::Uuid::new_v4().to_string();
            info!(%instance, "Query result cache: starting the feed to other servers");
            self.tasks.spawn(super::cache_feed::run(connector, parts, instance));
        }

        // #1589: the listener on pg_tviews' change feed, here for the same reason.
        if let Some(listener) = self.tviews_feed.take() {
            let tls = self.config.postgres_tls().map_err(ServerError::ConfigError)?;
            let connector =
                fraiseql_core::db::postgres::NotifyConnector::new(&self.config.database_url, tls)
                    .map_err(|e| ServerError::ConfigError(e.to_string()))?
                    .serving(fraiseql_core::cache::tviews_feed::CHANNEL);
            let instance = uuid::Uuid::new_v4().to_string();
            info!(%instance, "Query result cache: starting the listener on pg_tviews' changes");
            self.tasks.spawn(super::tviews_feed::run(connector, listener, instance));
        }

        // Flush usage counters to the backend provisioning loaded them from, on the
        // server's JoinSet so graceful shutdown can await its termination.
        if let Some(flush_interval) = self.usage_flush_interval.take() {
            use tokio::time::MissedTickBehavior;

            let agg = std::sync::Arc::clone(crate::usage::aggregator::global_aggregator());
            self.tasks.spawn(async move {
                let mut ticker = tokio::time::interval(flush_interval);
                ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
                ticker.tick().await; // skip immediate first tick
                loop {
                    ticker.tick().await;
                    if let Err(e) = agg.flush_to_backend().await {
                        warn!(error = %e, "Usage persistence: background flush failed");
                    }
                }
            });
            info!(
                flush_interval_secs = flush_interval.as_secs(),
                "Usage persistence: PostgreSQL backend active"
            );
        }

        // Keep stored bucket policies current (#974), for the same reason the
        // SAML IdP refresher exists: a policy pushed at one replica applies
        // there immediately, and an access control that reached one replica out
        // of three is not an access control. This bounds how long the rest of
        // the deployment lags.
        if let Some(ref storage_state) = self.storage_state {
            let state = storage_state.clone();
            self.tasks.spawn(
                state.policy_refresh_loop(fraiseql_storage::DEFAULT_POLICY_REFRESH_INTERVAL),
            );
            info!(
                refresh_interval_secs = fraiseql_storage::DEFAULT_POLICY_REFRESH_INTERVAL.as_secs(),
                "Storage bucket policy refresher started"
            );
        }

        Ok(())
    }

    /// The addresses this server binds, filled in as each listener binds: take the handle
    /// before the server is moved into its serve call. Lets a configuration name port `0`
    /// and its caller learn the port the system chose.
    #[must_use]
    pub fn bound_addresses(&self) -> super::BoundAddresses {
        super::BoundAddresses {
            http: std::sync::Arc::clone(&self.http_bound_addr),
            #[cfg(feature = "arrow")]
            flight: std::sync::Arc::clone(&self.flight_bound_addr),
        }
    }

    /// Start server with a custom shutdown future.
    ///
    /// Enables programmatic shutdown (e.g., for `--watch` hot-reload) by accepting any
    /// future that resolves when the server should stop.
    ///
    /// # Errors
    ///
    /// Returns error if server fails to bind or encounters runtime errors.
    pub fn serve_with_shutdown<F>(self, shutdown: F) -> impl Future<Output = Result<()>> + Send
    where
        F: Future<Output = ()> + Send + 'static,
    {
        // Boxed here, once, rather than by every caller: the future holds the whole
        // `Server` by value, past clippy::large_futures' 16 KiB threshold in a release
        // build, so an unboxed one makes every future that awaits it large too.
        Box::pin(self.serve_with_shutdown_unboxed(shutdown))
    }

    #[allow(clippy::cognitive_complexity)] // Reason: server lifecycle with TLS/non-TLS binding, signal handling, and graceful shutdown
    async fn serve_with_shutdown_unboxed<F>(mut self, shutdown: F) -> Result<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        // Server-side TLS is unsupported; database TLS is applied where the pool is built.
        let tls_setup = TlsSetup::new(self.config.tls.clone());

        // Refuse to boot if server-side `[tls]` is enabled. FraiseQL does not terminate TLS
        // itself — it serves plaintext and expects a reverse proxy / load balancer / service
        // mesh to terminate TLS in front of it. Previously an enabled `[tls]` built a rustls
        // config that was silently discarded while the server kept serving plaintext and
        // logged `mtls_required = true` (M-tls-enforce); failing loud is honest.
        if tls_setup.is_tls_enabled() {
            return Err(ServerError::ConfigError(
                "[tls] (server-side TLS termination) is enabled but not supported: FraiseQL \
                 serves plaintext HTTP and expects TLS to be terminated by a reverse proxy, \
                 load balancer, or service mesh. Remove the [tls] section (or set its \
                 `enabled = false`) and terminate TLS in front of the server. Database \
                 connection TLS ([database_tls]) is unaffected."
                    .to_string(),
            ));
        }

        let app_state = self.provisioned_app_state().await?;
        let app = self.build_router(&app_state);
        Box::pin(self.start_capabilities(&app_state, super::start::EntryPoint::Http)).await?;

        info!(
            bind_addr = %self.config.bind_addr,
            graphql_path = %self.config.graphql_path,
            "Starting FraiseQL server"
        );

        // Explicitly enable TCP_NODELAY (disable Nagle's algorithm) on every
        // accepted connection to minimise latency for small GraphQL responses.
        let listener = TcpListener::bind(self.config.bind_addr)
            .await
            .map_err(|e| ServerError::BindError(e.to_string()))?;
        let bound = listener.local_addr().map_err(|e| ServerError::BindError(e.to_string()))?;
        let _ = self.http_bound_addr.set(bound);
        let listener = listener.tap_io(set_nodelay as NodelayTap);

        // Warn if the process file descriptor limit is below the recommended minimum.
        // A low limit causes "too many open files" errors under load.
        #[cfg(target_os = "linux")]
        {
            if let Ok(limits) = std::fs::read_to_string("/proc/self/limits") {
                for line in limits.lines() {
                    if line.starts_with("Max open files") {
                        let parts: Vec<&str> = line.split_whitespace().collect();
                        if let Some(soft) = parts.get(3) {
                            if let Ok(n) = soft.parse::<u64>() {
                                if n < 65_536 {
                                    warn!(
                                        current_fd_limit = n,
                                        recommended = 65_536,
                                        "File descriptor limit is low; consider raising ulimit -n"
                                    );
                                }
                            }
                        }
                        break;
                    }
                }
            }
        }

        // Deliberately no "database TLS applied" line here. `serve()` does not build the
        // connection pool — it is handed one — so it is in no position to report what
        // transport security that pool negotiated. The line that used to be here read
        // `postgres_ssl_mode=verify-full … Database connection TLS configuration applied`
        // over a pool constructed with `NoTls`, which is the whole of #801. The pool now
        // reports its own mode from the site that builds it.

        info!("Server listening on http://{bound}");

        Box::pin(self.serve_until(listener, app, shutdown)).await
    }

    /// Start server on an externally created listener.
    ///
    /// Used in tests to discover the bound port before serving. Starts what
    /// [`Self::serve_with_shutdown`] starts except Arrow Flight, which would bind a port
    /// of its own; skips the `[tls]` refusal, which concerns the binary's listener.
    ///
    /// It does **not** skip `provision_persistent_schemas`: the tables the
    /// mounted routes read from are created here exactly as they are under
    /// [`Self::serve_with_shutdown`], so a boot-time provisioning failure fails this
    /// entry point too. Skipping it was how #748 reached a release — the RBAC DDL did
    /// not parse, and every test in the workspace served the RBAC routes over tables
    /// that had never been created.
    ///
    /// # Errors
    ///
    /// Returns error if the server encounters a runtime error, or if
    /// `provision_persistent_schemas` cannot provision a configured subsystem.
    pub fn serve_on_listener<F>(
        self,
        listener: TcpListener,
        shutdown: F,
    ) -> impl Future<Output = Result<()>> + Send
    where
        F: Future<Output = ()> + Send + 'static,
    {
        // Boxed for the reason `serve_with_shutdown` gives.
        Box::pin(self.serve_on_listener_unboxed(listener, shutdown))
    }

    async fn serve_on_listener_unboxed<F>(
        mut self,
        listener: TcpListener,
        shutdown: F,
    ) -> Result<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let app_state = self.provisioned_app_state().await?;
        let app = self.build_router(&app_state);
        // The same start as `serve_with_shutdown`, so a suite serving through here runs
        // the observers, pollers and schedulers its configuration enables.
        Box::pin(self.start_capabilities(&app_state, super::start::EntryPoint::Listener)).await?;
        if let Ok(bound) = listener.local_addr() {
            let _ = self.http_bound_addr.set(bound);
        }
        let listener = listener.tap_io(set_nodelay as NodelayTap);
        Box::pin(self.serve_until(listener, app, shutdown)).await
    }

    /// Serve `app` until `shutdown` fires, then stop and drain everything started.
    async fn serve_until<F>(
        self,
        listener: axum::serve::TapIo<TcpListener, NodelayTap>,
        app: axum::Router,
        shutdown: F,
    ) -> Result<()>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        // #571: signal live subscription connections as soon as shutdown fires, so they
        // can send their Complete/close frames while the graceful-shutdown window is
        // still open.
        let subscription_drain = std::sync::Arc::clone(&self.subscription_drain);
        let shutdown_with_drain = async move {
            shutdown.await;
            let _ = subscription_drain.send(true);
        };
        axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(shutdown_with_drain)
            .await
            .map_err(|e| ServerError::IoError(std::io::Error::other(e)))?;

        info!(
            timeout_secs = self.config.shutdown_timeout_secs,
            "HTTP server stopped, draining remaining work"
        );
        self.stop_capabilities().await;
        // Abort and await every lifecycle task (Flight, the pollers, the SIGUSR1
        // handler, PKCE cleanup, trusted-docs reload, usage flush, …).
        drain_lifecycle_tasks(self.tasks, self.config.shutdown_timeout_secs).await;
        // The summaries of refusals not yet recorded; a killed process loses them.
        #[cfg(feature = "auth")]
        crate::admission::audit::limiter::flush();
        Ok(())
    }

    /// Listen for shutdown signals (Ctrl+C or SIGTERM)
    pub async fn shutdown_signal() {
        use tokio::signal;

        let ctrl_c = async {
            match signal::ctrl_c().await {
                Ok(()) => {},
                Err(e) => {
                    warn!(error = %e, "Failed to install Ctrl+C handler");
                    std::future::pending::<()>().await;
                },
            }
        };

        #[cfg(unix)]
        let terminate = async {
            match signal::unix::signal(signal::unix::SignalKind::terminate()) {
                Ok(mut s) => {
                    s.recv().await;
                },
                Err(e) => {
                    warn!(error = %e, "Failed to install SIGTERM handler");
                    std::future::pending::<()>().await;
                },
            }
        };

        #[cfg(not(unix))]
        let terminate = std::future::pending::<()>();

        tokio::select! {
            () = ctrl_c => info!("Received Ctrl+C"),
            () = terminate => info!("Received SIGTERM"),
        }
    }
}

/// Abort every lifecycle task on the supplied [`tokio::task::JoinSet`] and await
/// the resulting `JoinError`s so the runtime is fully drained before
/// `serve_with_shutdown` returns.
///
/// Tasks are awaited under an outer timeout so a stuck task cannot prevent
/// process exit. A `JoinError::is_cancelled()` after `JoinSet::abort_all` is
/// the expected case — only unexpected panics are logged.
pub(super) async fn drain_lifecycle_tasks(
    mut tasks: tokio::task::JoinSet<()>,
    shutdown_timeout_secs: u64,
) {
    if tasks.is_empty() {
        return;
    }

    tasks.abort_all();
    let timeout = std::time::Duration::from_secs(shutdown_timeout_secs);
    let drained = tokio::time::timeout(timeout, async {
        while let Some(res) = tasks.join_next().await {
            if let Err(e) = res {
                if !e.is_cancelled() {
                    warn!(error = %e, "Lifecycle task terminated with a non-cancellation error");
                }
            }
        }
    })
    .await;
    if drained.is_err() {
        warn!(
            timeout_secs = shutdown_timeout_secs,
            "Lifecycle task drain timed out; some background tasks did not stop in time"
        );
    } else {
        info!("All lifecycle background tasks drained");
    }
}
