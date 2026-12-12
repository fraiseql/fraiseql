//! Construction-path parity: every way of building a runtime must produce the
//! same configured runtime.
//!
//! `Server::new`, `Server::with_relay_pagination`, `Server::with_flight_service`
//! and the hot-reload rebuild are four ways to reach a serving executor. Each one
//! that drifted from the others silently dropped a different subset of the
//! compiled configuration (#750, #754, #782, #783).
//!
//! These tests build every path from **one** fully-populated compiled schema and
//! server config and assert the same set of properties on each. They are the
//! phase's durable deliverable: a fifth construction path that forgets to carry a
//! setting fails here rather than in production.
//!
//! Every public constructor also refuses what any boot gate refuses. One test per gate
//! builds a tripping schema through all three: `enrichment_consumer_without_resolver_check`,
//! `locale_enrichment_fields_check`, `static_enriched_fields_check`,
//! `session_variables_supported_check`, `locale_collations_check` and
//! `header_session_variables_in_rls_check`.
//!
//! **Execution engine:** in-memory (no database required)
//! **Infrastructure:** none — the fail-closed webhook probe targets a closed local port
//! **Parallelism:** safe
#![allow(clippy::panic)] // Reason: the relay stub is never invoked by these tests

mod constructor_gate_tests;
#[cfg(not(feature = "auth"))]
mod no_auth_enrichment_tests;
mod reload_session_variables_tests;

use std::{collections::HashMap, sync::Arc};

use async_trait::async_trait;
use fraiseql_core::{
    db::{
        DatabaseAdapter, DatabaseType, WhereClause,
        traits::{RelayCursor, RelayDatabaseAdapter, RelayPageResult},
        types::{JsonbValue, OrderByClause, PoolMetrics},
    },
    error::Result as FraiseQLResult,
    schema::{
        ChangelogConfig, CompiledSchema, SecurityConfig, SqlProjectionHint,
        SubscriptionHooksConfig, SubscriptionsConfig, ValidationConfig,
    },
};

use crate::{Server, server_config::ServerConfig};

/// A closed port on loopback. A fail-closed webhook hook pointed here must
/// *reject*; a `NoopLifecycle` accepts. This is what makes the subscription
/// assertion test the guarantee (#754: dropping the hooks is a silent fail-open)
/// rather than the type name.
const UNREACHABLE_WEBHOOK: &str = "http://127.0.0.1:9/reject";

/// The compiled `[validation] max_page_size` the fixture schema declares —
/// deliberately different from the runtime default (1000) so a path that fell
/// back to `RuntimeConfig::default()` is visible.
const FIXTURE_MAX_PAGE_SIZE: u32 = 100;

/// The compiled `[subscriptions] max_subscriptions_per_connection`.
const FIXTURE_MAX_SUBSCRIPTIONS: u32 = 7;
/// Bounds on open connections, each unlike its default and the others.
const FIXTURE_CONNECTION_CAPS: crate::subscriptions::ConnectionCaps =
    crate::subscriptions::ConnectionCaps {
        per_principal:    fraiseql_core::schema::ConnectionCap::Limit(
            std::num::NonZeroU32::new(3).unwrap(),
        ),
        per_tenant:       fraiseql_core::schema::ConnectionCap::Unlimited,
        anonymous:        fraiseql_core::schema::ConnectionCap::Limit(
            std::num::NonZeroU32::new(11).unwrap(),
        ),
        anonymous_per_ip: fraiseql_core::schema::ConnectionCap::Limit(
            std::num::NonZeroU32::new(5).unwrap(),
        ),
    };

/// Answers every read with no rows, so the catalog holds no ICU collation, except a read of
/// `pg_policies`, which it answers with `policies`.
#[derive(Debug, Clone)]
struct NoopRelayAdapter {
    /// What `applies_session_variables` reports: the input of the session-variable gate.
    applies_session_variables: bool,
    /// The rows a `pg_policies` read returns: the catalog's row-level security policies.
    policies:                  Vec<HashMap<String, serde_json::Value>>,
}

impl Default for NoopRelayAdapter {
    fn default() -> Self {
        Self {
            applies_session_variables: true,
            policies:                  Vec::new(),
        }
    }
}

#[async_trait]
impl DatabaseAdapter for NoopRelayAdapter {
    fn applies_session_variables(&self) -> bool {
        self.applies_session_variables
    }

    async fn execute_where_query(
        &self,
        _view: &str,
        _where_clause: Option<&WhereClause>,
        _limit: Option<u32>,
        _offset: Option<u32>,
        _order_by: Option<&[OrderByClause]>,
    ) -> FraiseQLResult<Vec<JsonbValue>> {
        Ok(vec![])
    }

    async fn execute_with_projection(
        &self,
        _view: &str,
        _projection: Option<&SqlProjectionHint>,
        _where_clause: Option<&WhereClause>,
        _limit: Option<u32>,
        _offset: Option<u32>,
        _order_by: Option<&[OrderByClause]>,
    ) -> FraiseQLResult<Vec<JsonbValue>> {
        Ok(vec![])
    }

    fn database_type(&self) -> DatabaseType {
        DatabaseType::PostgreSQL
    }

    async fn health_check(&self) -> FraiseQLResult<()> {
        Ok(())
    }

    fn pool_metrics(&self) -> PoolMetrics {
        PoolMetrics::default()
    }

    async fn execute_raw_query(
        &self,
        sql: &str,
    ) -> FraiseQLResult<Vec<HashMap<String, serde_json::Value>>> {
        Ok(if sql.contains("pg_policies") {
            self.policies.clone()
        } else {
            vec![]
        })
    }

    async fn execute_parameterized_aggregate(
        &self,
        _sql: &str,
        _params: &[serde_json::Value],
    ) -> FraiseQLResult<Vec<HashMap<String, serde_json::Value>>> {
        Ok(vec![])
    }
}

// async_trait: dyn-dispatch required; remove when RTN + Send is stable (RFC 3425)
#[async_trait::async_trait]
impl fraiseql_core::db::traits::Writer for NoopRelayAdapter {
    async fn execute_write(
        &self,
        request: &fraiseql_core::db::traits::WriteRequest<'_>,
        gate: fraiseql_core::db::traits::MutationRowGate<'_>,
    ) -> std::result::Result<
        Vec<std::collections::HashMap<String, serde_json::Value>>,
        fraiseql_core::error::FraiseQLError,
    > {
        let _ = (request, gate);
        Err(fraiseql_core::error::FraiseQLError::Unsupported {
            message: "this test double does not write".to_string(),
        })
    }
}

// Reason: `RelayDatabaseAdapter` is async because real adapters query a database;
// a no-op adapter used to construct a server still implements it.
#[allow(unknown_lints, clippy::unused_async_trait_impl)]
impl RelayDatabaseAdapter for NoopRelayAdapter {
    #[allow(clippy::too_many_arguments)] // Reason: mirrors the trait's full cursor/filter/sort signature
    async fn execute_relay_page(
        &self,
        _view: &str,
        _cursor_column: &str,
        _after: Option<RelayCursor>,
        _before: Option<RelayCursor>,
        _limit: u32,
        _forward: bool,
        _where_clause: Option<&WhereClause>,
        _order_by: Option<&[OrderByClause]>,
        _include_total_count: bool,
    ) -> FraiseQLResult<RelayPageResult> {
        panic!("relay queries are never executed in construction-parity tests")
    }
}

/// A compiled schema that sets **every** setting a constructor is supposed to
/// carry, each to a value distinguishable from the runtime default.
/// Runs `f` holding `temp_env`'s lock, setting nothing.
///
/// A constructor reads `Deployment::current()`, and a sibling in this binary sets
/// `FRAISEQL_ENV` inside a `temp_env` window: a read that skips the lock races it. The
/// caller boxes `f`: a server constructor's future is tens of kilobytes.
// Reason: `temp_env`'s lock guard is not `Send`; a `#[tokio::test]` runs on one thread.
#[allow(clippy::future_not_send)]
pub(super) async fn under_the_env_lock<F: std::future::Future>(f: F) -> F::Output {
    let nothing: [(&str, Option<&str>); 0] = [];
    temp_env::async_with_vars(nothing, f).await
}

fn fully_configured_schema() -> CompiledSchema {
    let security = SecurityConfig {
        enterprise: Some(fraiseql_core::schema::EnterpriseSecurityConfig {
            audit_logging_enabled: true,
        }),
        ..SecurityConfig::default()
    };

    CompiledSchema {
        security: Some(security),
        validation_config: Some(ValidationConfig {
            max_page_size: Some(FIXTURE_MAX_PAGE_SIZE),
            ..ValidationConfig::default()
        }),
        changelog: Some(ChangelogConfig {
            write_enabled: false,
            ..ChangelogConfig::default()
        }),
        subscriptions_config: Some(SubscriptionsConfig {
            max_subscriptions_per_connection: Some(FIXTURE_MAX_SUBSCRIPTIONS),
            max_connections_per_principal: Some(FIXTURE_CONNECTION_CAPS.per_principal),
            max_connections_per_tenant: Some(FIXTURE_CONNECTION_CAPS.per_tenant),
            max_anonymous_connections: Some(FIXTURE_CONNECTION_CAPS.anonymous),
            max_anonymous_connections_per_ip: Some(FIXTURE_CONNECTION_CAPS.anonymous_per_ip),
            hooks: Some(SubscriptionHooksConfig {
                on_connect: Some(UNREACHABLE_WEBHOOK.to_string()),
                on_subscribe: Some(UNREACHABLE_WEBHOOK.to_string()),
                timeout_ms: 100,
                ..SubscriptionHooksConfig::default()
            }),
            ..SubscriptionsConfig::default()
        }),
        ..CompiledSchema::default()
    }
}

/// The matching server config. `pool_tuning` is enabled so the paths that never
/// applied it are visible.
fn fully_configured_server_config() -> ServerConfig {
    ServerConfig {
        // The fixture adapter is not a real database; caching is off so the
        // multi-tenant/RLS gate and the live RLS verification stay out of the way.
        cache_enabled: false,
        // #874: `Server::new` now runs `ServerConfig::validate()`, and the
        // default `cors_enabled = true` with no origins is refused in
        // production mode (the test environment does not set FRAISEQL_ENV).
        cors_enabled: false,
        pool_tuning: Some(crate::config::pool_tuning::PoolPressureMonitorConfig {
            enabled: true,
            ..crate::config::pool_tuning::PoolPressureMonitorConfig::default()
        }),
        ..ServerConfig::default()
    }
}

/// Assert every property the compiled configuration promises, on a server built
/// by any construction path.
async fn assert_carries_full_config(server: &Server, path: &str) {
    let cfg = server.executor.config();

    assert!(
        cfg.audit_mutations,
        "{path}: [security.enterprise] audit_logging_enabled = true must reach the executor"
    );
    assert_eq!(
        cfg.max_page_size,
        Some(FIXTURE_MAX_PAGE_SIZE),
        "{path}: the #421 page-size ceiling from [validation] must reach the executor"
    );
    assert!(
        !cfg.changelog_enabled,
        "{path}: [changelog] write_enabled = false must reach the executor"
    );
    // The application-level RLS policies skip filtering for a role named `admin`. The
    // server installs none, so a role an `[identity.enrichment] roles` column grants
    // (#1858) never reaches that rule; only an embedder that installs a policy opts in.
    assert!(
        cfg.rls_policy.is_none(),
        "{path}: the server must not install an application-level RLS policy"
    );

    assert_eq!(
        server.max_subscriptions_per_connection,
        Some(FIXTURE_MAX_SUBSCRIPTIONS),
        "{path}: [subscriptions] max_subscriptions_per_connection must be applied (#754)"
    );
    assert_eq!(
        server.subscription_connections.caps(),
        FIXTURE_CONNECTION_CAPS,
        "{path}: the [subscriptions] bounds on open connections must be applied"
    );

    // The guarantee, not the type: a fail-closed on_connect hook pointed at a
    // closed port must reject. `NoopLifecycle` — what a drifted constructor
    // leaves behind — accepts, which is the silent fail-open #754 describes.
    let decision = server.subscription_lifecycle.on_connect(&serde_json::json!({}), "conn-1").await;
    assert!(
        decision.is_err(),
        "{path}: the compiled fail-closed [subscriptions] on_connect hook must reject an \
         unauthorised connection; a NoopLifecycle accepts it (#754)"
    );

    assert!(
        server.pool_tuning_config.is_some(),
        "{path}: [pool_tuning] must be applied (#754)"
    );
}

#[tokio::test]
async fn server_new_carries_the_full_compiled_config() {
    let server = Server::new(
        fully_configured_server_config(),
        fully_configured_schema(),
        Arc::new(NoopRelayAdapter::default()),
        None,
    )
    .await
    .expect("Server::new must boot the fixture schema");
    assert_carries_full_config(&server, "Server::new").await;
}

#[tokio::test]
async fn with_relay_pagination_carries_the_full_compiled_config() {
    under_the_env_lock(Box::pin(async {
        let server = Server::with_relay_pagination(
            fully_configured_server_config(),
            fully_configured_schema(),
            Arc::new(NoopRelayAdapter::default()),
            None,
        )
        .await
        .expect("with_relay_pagination must boot the fixture schema");
        assert_carries_full_config(&server, "Server::with_relay_pagination").await;
    }))
    .await;
}

#[cfg(feature = "arrow")]
#[tokio::test]
async fn with_flight_service_carries_the_full_compiled_config() {
    under_the_env_lock(Box::pin(async {
        let server = Server::with_flight_service(
            fully_configured_server_config(),
            fully_configured_schema(),
            Arc::new(NoopRelayAdapter::default()),
            None,
            None,
        )
        .await
        .expect("with_flight_service must boot the fixture schema");
        assert_carries_full_config(&server, "Server::with_flight_service").await;
    }))
    .await;
}

// ── #1621: an arrow build serves relay queries ───────────────────────────────
//
// Every `arrow` build boots through `with_flight_service`, never through
// `with_relay_pagination`. That constructor built a relay-less executor, so each
// relay query on an arrow build answered "Relay pagination is not supported" while
// the same schema worked on a build without `arrow`.

#[cfg(feature = "arrow")]
#[tokio::test]
async fn with_flight_service_builds_a_relay_capable_executor() {
    under_the_env_lock(Box::pin(async {
        let server = Server::with_flight_service(
            fully_configured_server_config(),
            fully_configured_schema(),
            Arc::new(NoopRelayAdapter::default()),
            None,
            None,
        )
        .await
        .expect("with_flight_service must boot the fixture schema");
        assert!(
            server.executor.relay_enabled(),
            "the arrow boot path must answer relay queries as the non-arrow binary does"
        );
    }))
    .await;
}

// ── Every constructor runs the same boot gates ───────────────────────────────

/// Build a server from `schema` and `config` through every public constructor, and
/// return each constructor's refusal, labelled by its name.
///
/// # Panics
///
/// When any constructor boots, naming each one: the schema trips a gate, so every path
/// must refuse it.
async fn refusals_through_every_constructor(
    schema: &CompiledSchema,
    config: &ServerConfig,
    adapter: &NoopRelayAdapter,
) -> Vec<(&'static str, String)> {
    let refusals = [
        (
            "Server::new",
            Server::new(config.clone(), schema.clone(), Arc::new(adapter.clone()), None)
                .await
                .err(),
        ),
        (
            "Server::with_relay_pagination",
            Server::with_relay_pagination(
                config.clone(),
                schema.clone(),
                Arc::new(adapter.clone()),
                None,
            )
            .await
            .err(),
        ),
    ]
    .into_iter();
    #[cfg(feature = "arrow")]
    let refusals = refusals.chain(std::iter::once((
        "Server::with_flight_service",
        Server::with_flight_service(
            config.clone(),
            schema.clone(),
            Arc::new(adapter.clone()),
            None,
            None,
        )
        .await
        .err(),
    )));
    let (refused, booted): (Vec<_>, Vec<_>) = refusals.partition(|(_, err)| err.is_some());
    let booted: Vec<&str> = booted.into_iter().map(|(path, _)| path).collect();
    assert!(booted.is_empty(), "{booted:?} booted a schema a boot gate refuses");
    refused
        .into_iter()
        .filter_map(|(path, err)| Some((path, err?.to_string())))
        .collect()
}

/// Assert that every constructor refuses, and that each refusal is `gate`'s.
async fn assert_every_constructor_refuses(
    schema: &CompiledSchema,
    config: &ServerConfig,
    adapter: &NoopRelayAdapter,
    gate: &str,
    needle: &str,
) {
    for (path, err) in refusals_through_every_constructor(schema, config, adapter).await {
        assert!(err.contains(needle), "{path} must refuse through {gate}, got: {err}");
    }
}

/// A `[locale]` allowing `en-US`, resolved from `sources`.
fn schema_with_locale(sources: Vec<fraiseql_core::schema::LocaleSource>) -> CompiledSchema {
    CompiledSchema {
        locale: Some(
            fraiseql_core::schema::LocaleConfig::new(
                "en-US",
                vec!["en-US".to_string()],
                std::collections::BTreeMap::new(),
                sources,
            )
            .expect("a valid [locale]"),
        ),
        ..fully_configured_schema()
    }
}

/// An `[identity.enrichment]` that is enabled and maps one column to `field`.
#[cfg(feature = "auth")]
fn config_with_enrichment(field: &str) -> ServerConfig {
    ServerConfig {
        identity: Some(crate::identity::IdentityConfig {
            enrichment: Some(crate::identity::EnrichmentQueryConfig {
                enabled:           true,
                query:             "SELECT 1 AS col".to_string(),
                map:               [("col".to_string(), field.to_string())].into(),
                cache_ttl_secs:    60,
                negative_ttl_secs: 5,
                provision:         None,
                roles:             None,
            }),
            sender:     None,
        }),
        ..fully_configured_server_config()
    }
}

#[cfg(feature = "auth")]
#[tokio::test]
async fn enrichment_consumer_without_resolver_check_refuses_through_every_constructor() {
    use fraiseql_core::schema::{SessionVariableMapping, SessionVariableSource};

    let mut schema = fully_configured_schema();
    schema.session_variables.variables.push(SessionVariableMapping {
        name:   "app.actor".to_string(),
        source: SessionVariableSource::Enrichment {
            field: "actor_id".to_string(),
        },
    });
    assert_every_constructor_refuses(
        &schema,
        &fully_configured_server_config(),
        &NoopRelayAdapter::default(),
        "enrichment_consumer_without_resolver_check",
        "`[identity.enrichment]` is not enabled",
    )
    .await;
}

#[cfg(feature = "auth")]
#[tokio::test]
async fn locale_enrichment_fields_check_refuses_through_every_constructor() {
    let schema = schema_with_locale(vec![fraiseql_core::schema::LocaleSource::Enrichment {
        enrichment: "preferred_locale".to_string(),
    }]);
    assert_every_constructor_refuses(
        &schema,
        &config_with_enrichment("actor_id"),
        &NoopRelayAdapter::default(),
        "locale_enrichment_fields_check",
        "`map` does not produce",
    )
    .await;
}

/// #1989: a service account presenting an enriched field the schema never reads.
#[tokio::test]
async fn static_enriched_fields_check_refuses_through_every_constructor() {
    let mut schema = fully_configured_schema();
    schema.security.get_or_insert_with(SecurityConfig::default).service_accounts =
        Some(HashMap::from([(
            "sidecar".to_string(),
            fraiseql_core::schema::ServiceAccountConfig {
                secret_env:      "SIDECAR_SECRET".to_string(),
                roles:           vec!["manager".to_string()],
                scopes:          Vec::new(),
                tenant:          None,
                static_enriched: HashMap::from([(
                    "agent_role".to_string(),
                    serde_json::json!("manager"),
                )]),
            },
        )]));
    assert_every_constructor_refuses(
        &schema,
        &fully_configured_server_config(),
        &NoopRelayAdapter::default(),
        "static_enriched_fields_check",
        "service account `sidecar` declares `agent_role`",
    )
    .await;
}

#[tokio::test]
async fn session_variables_supported_check_refuses_through_every_constructor() {
    use fraiseql_core::schema::{SessionVariableMapping, SessionVariableSource};

    let mut schema = fully_configured_schema();
    schema.session_variables.variables.push(SessionVariableMapping {
        name:   "app.tenant_id".to_string(),
        source: SessionVariableSource::Jwt {
            claim: "tenant_id".to_string(),
        },
    });
    assert_every_constructor_refuses(
        &schema,
        &fully_configured_server_config(),
        &NoopRelayAdapter {
            applies_session_variables: false,
            ..NoopRelayAdapter::default()
        },
        "session_variables_supported_check",
        "cannot apply session variables",
    )
    .await;
}

/// A row-level security policy that reads a session variable taken from a request header
/// scopes rows by a value any client chooses: every constructor refuses to boot, and names
/// the policy.
#[tokio::test]
async fn header_session_variables_in_rls_check_refuses_through_every_constructor() {
    use fraiseql_core::schema::{SessionVariableMapping, SessionVariableSource};

    let mut schema = fully_configured_schema();
    schema.session_variables.variables.push(SessionVariableMapping {
        name:   "app.region".to_string(),
        source: SessionVariableSource::Header {
            header: "x-region".to_string(),
        },
    });
    let policy = [
        ("schema_name", "public"),
        ("table_name", "tb_order"),
        ("policy_name", "by_region"),
        ("setting", "app.region"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), serde_json::Value::from(v)))
    .collect();
    assert_every_constructor_refuses(
        &schema,
        &fully_configured_server_config(),
        &NoopRelayAdapter {
            policies: vec![policy],
            ..NoopRelayAdapter::default()
        },
        "header_session_variables_in_rls_check",
        "policy by_region on public.tb_order reads app.region",
    )
    .await;
}

#[tokio::test]
async fn locale_collations_check_refuses_through_every_constructor() {
    let schema = schema_with_locale(vec![fraiseql_core::schema::LocaleSource::Header {
        header: "accept-language".to_string(),
    }]);
    assert_every_constructor_refuses(
        &schema,
        &fully_configured_server_config(),
        &NoopRelayAdapter::default(),
        "locale_collations_check",
        "no ICU collation",
    )
    .await;
}

// ── #783: the Flight service must receive the OIDC validator ─────────────────
//
// `create_flight_service` builds the service with `oidc_validator: None` and
// `main.rs` hands it to `with_flight_service`, which stored it without wiring
// the validator it had just constructed. The Flight handshake is fail-closed on
// a missing validator, so the entire Arrow Flight surface was dead in every
// arrow binary — `Status::internal("Authentication not configured")` regardless
// of `[auth]`.

/// An `[auth]` block with the JWKS URI pinned, so `OidcValidator::new` performs
/// no `OIDC` discovery and the test needs no network.
#[cfg(all(feature = "arrow", feature = "auth"))]
fn offline_oidc_config() -> fraiseql_core::security::OidcConfig {
    fraiseql_core::security::OidcConfig {
        issuer: None,
        audience: Some("https://api.example.test".to_string()),
        jwks_uri: Some("https://idp.example.test/.well-known/jwks.json".to_string()),
        ..Default::default()
    }
}

#[cfg(all(feature = "arrow", feature = "auth"))]
#[tokio::test]
async fn with_flight_service_wires_the_oidc_validator_into_the_passed_service() {
    under_the_env_lock(Box::pin(async {
        use fraiseql_arrow::FraiseQLFlightService;

        let config = ServerConfig {
            auth: Some(offline_oidc_config()),
            ..fully_configured_server_config()
        };
        // Exactly what `main.rs` does: build the service with its session secret (validator
        // `None`) and pass it in.
        let flight_service =
            FraiseQLFlightService::new().with_session_secret("parity-flight-session-secret");
        assert!(
            !flight_service.has_oidc_validator(),
            "precondition: create_flight_service builds the service without a validator"
        );

        let server = Server::with_flight_service(
            config,
            fully_configured_schema(),
            Arc::new(NoopRelayAdapter::default()),
            None,
            Some(flight_service),
        )
        .await
        .expect("with_flight_service must boot with [auth] configured");

        assert!(
            server.oidc_validator.is_some(),
            "precondition: [auth] must produce an OIDC validator on the server"
        );
        let starting = server.starting_message();
        assert!(starting.contains("(HTTP + Arrow Flight)"), "a kept Flight is named: {starting}");
        assert!(
            server
                .flight_service
                .as_ref()
                .is_some_and(FraiseQLFlightService::has_oidc_validator),
            "#783: with_flight_service must install the OIDC validator into the Flight service; \
             without it every Flight handshake fails closed with 'Authentication not configured'"
        );
    }))
    .await;
}

// ── #750 / #782: hot-reload is a construction path too ───────────────────────

/// A schema identical to [`fully_configured_schema`] except for one added type,
/// so its content hash differs while every configuration section is unchanged.
/// This is the reload a running server must accept.
fn hot_reloadable_variant() -> CompiledSchema {
    use fraiseql_core::schema::TypeDefinition;

    let mut schema = fully_configured_schema();
    schema.types.push(TypeDefinition::new("Widget", "v_widget"));
    schema
}

async fn write_schema(dir: &std::path::Path, schema: &CompiledSchema) -> std::path::PathBuf {
    let path = dir.join("schema.compiled.json");
    let json = serde_json::to_string(schema).expect("fixture schema must serialize");
    tokio::fs::write(&path, json).await.expect("fixture schema must be writable");
    path
}

#[tokio::test]
async fn hot_reload_preserves_the_full_runtime_config() {
    let server = Server::new(
        fully_configured_server_config(),
        fully_configured_schema(),
        Arc::new(NoopRelayAdapter::default()),
        None,
    )
    .await
    .expect("Server::new must boot the fixture schema");
    let state = server.build_app_state();

    let dir = tempfile::tempdir().expect("tempdir");
    let path = write_schema(dir.path(), &hot_reloadable_variant()).await;

    state.reload_schema(&path).await.expect("a config-identical schema must reload");

    let cfg_holder = state.executor.load();
    let cfg = cfg_holder.config();
    assert!(
        cfg.audit_mutations,
        "#750: reload must not drop [security.enterprise] audit_logging_enabled"
    );
    assert_eq!(
        cfg.max_page_size,
        Some(FIXTURE_MAX_PAGE_SIZE),
        "#750: reload must not reset the #421 page-size ceiling to the default"
    );
    assert!(
        !cfg.changelog_enabled,
        "#750: reload must not re-enable the change-log outbox write"
    );
}

#[tokio::test]
async fn hot_reload_preserves_relay_dispatch() {
    under_the_env_lock(Box::pin(async {
        let server = Server::with_relay_pagination(
            fully_configured_server_config(),
            fully_configured_schema(),
            Arc::new(NoopRelayAdapter::default()),
            None,
        )
        .await
        .expect("with_relay_pagination must boot the fixture schema");
        let state = server.build_app_state();
        assert!(
            state.executor.load().relay_enabled(),
            "precondition: with_relay_pagination builds a relay-capable executor"
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_schema(dir.path(), &hot_reloadable_variant()).await;

        state.reload_schema(&path).await.expect("a config-identical schema must reload");

        assert!(
            state.executor.load().relay_enabled(),
            "#750: reload must preserve relay dispatch; without it every relay query fails \
             validation until the process restarts"
        );
    }))
    .await;
}

#[tokio::test]
async fn hot_reload_refuses_a_schema_whose_boot_frozen_config_changed() {
    let server = Server::new(
        fully_configured_server_config(),
        fully_configured_schema(),
        Arc::new(NoopRelayAdapter::default()),
        None,
    )
    .await
    .expect("Server::new must boot the fixture schema");
    let state = server.build_app_state();

    // `[naming] acronyms` is installed into a process-global `OnceLock`
    // at boot; only the first call wins. A reload cannot apply a change, so it
    // must refuse rather than serve a schema whose JSONB-key resolution disagrees
    // with the compiled surface (#782).
    let mut drifted = hot_reloadable_variant();
    drifted.naming_acronyms = vec!["db2".to_string()];

    let dir = tempfile::tempdir().expect("tempdir");
    let path = write_schema(dir.path(), &drifted).await;

    let err = state
        .reload_schema(&path)
        .await
        .expect_err("#782: a reload that changes boot-frozen config must be refused");
    assert!(
        err.contains("naming_acronyms"),
        "the refusal must name the section that cannot be hot-reloaded: {err}"
    );
    assert!(
        err.to_lowercase().contains("restart"),
        "the refusal must tell the operator what to do instead: {err}"
    );
}

/// The project a schema belongs to is the identity what it declares is owned under; a
/// reload may not hand the running server another one.
#[tokio::test]
async fn hot_reload_refuses_a_schema_naming_another_project() {
    let server = Server::new(
        fully_configured_server_config(),
        fully_configured_schema(),
        Arc::new(NoopRelayAdapter::default()),
        None,
    )
    .await
    .expect("Server::new must boot the fixture schema");
    let state = server.build_app_state();

    let mut drifted = hot_reloadable_variant();
    drifted.project_name = Some("another-project".to_string());

    let dir = tempfile::tempdir().expect("tempdir");
    let path = write_schema(dir.path(), &drifted).await;

    let err = state
        .reload_schema(&path)
        .await
        .expect_err("a reload that changes the project must be refused");
    assert!(err.contains("project_name"), "the refusal must name the field: {err}");
}

#[tokio::test]
async fn hot_reload_runs_the_boot_safety_gates() {
    use fraiseql_core::schema::{
        FieldDefinition, FieldEncryptionConfig, FieldType, TypeDefinition,
    };

    let server = Server::new(
        fully_configured_server_config(),
        fully_configured_schema(),
        Arc::new(NoopRelayAdapter::default()),
        None,
    )
    .await
    .expect("Server::new must boot the fixture schema");
    let state = server.build_app_state();

    // Boot refuses a field marked for at-rest encryption (H12): the write path
    // stores plaintext. A reload that accepts one moves the server into a state
    // boot would have refused.
    let mut encrypted = fully_configured_schema();
    let mut user = TypeDefinition::new("User", "v_user");
    user.fields
        .push(FieldDefinition::new("email", FieldType::String).with_encryption(
            FieldEncryptionConfig {
                key_reference: "keys/user-email".to_string(),
                algorithm:     "AES-256-GCM".to_string(),
            },
        ));
    encrypted.types.push(user);

    let dir = tempfile::tempdir().expect("tempdir");
    let path = write_schema(dir.path(), &encrypted).await;

    let err = state
        .reload_schema(&path)
        .await
        .expect_err("#782: reload must run the boot-time safety gates");
    assert!(
        err.contains("User.email"),
        "the refusal must name the offending field, as boot does: {err}"
    );
}

/// A reload under the result cache is refused a mutation the cache cannot attribute, as
/// boot is: its writes would evict nothing, and every cached read of what it changes
/// would be served stale.
#[tokio::test]
async fn hot_reload_refuses_an_unattributable_mutation_under_the_cache() {
    use fraiseql_core::schema::{
        FieldDefinition, FieldType, MutationDefinition, QueryDefinition, TypeDefinition,
    };

    // A cached read the reload keeps, so only the mutation changes.
    let mut cached = CompiledSchema::new();
    let mut users = QueryDefinition::new("users", "User").returning_list();
    users.sql_source = Some("v_user".to_string());
    users.cache_ttl_seconds = Some(60);
    cached.queries.push(users);

    let config = ServerConfig {
        cache_enabled: true,
        cors_enabled: false,
        ..ServerConfig::default()
    };
    let server = Server::new(config, cached.clone(), Arc::new(NoopRelayAdapter::default()), None)
        .await
        .expect("Server::new must boot a cached read with the cache on");
    let state = server.build_app_state();

    let mut next = cached;
    let mut result = TypeDefinition::new("RebuildResult", "");
    result.fields.push(FieldDefinition::new("rows", FieldType::Int));
    next.types.push(result);
    next.mutations.push(MutationDefinition::new("rebuildPricing", "RebuildResult"));

    let dir = tempfile::tempdir().expect("tempdir");
    let path = write_schema(dir.path(), &next).await;

    let err = state
        .reload_schema(&path)
        .await
        .expect_err("a reload must run the gates boot runs");
    assert!(err.contains("rebuildPricing"), "the refusal must name the mutation: {err}");
}

/// A cached read, and `rebuildPricing`, a mutation only functions call that the cache
/// cannot attribute: a function's write evicts nothing either.
fn with_an_unattributable_function_only_mutation() -> CompiledSchema {
    use fraiseql_core::schema::{
        FieldDefinition, FieldType, MutationDefinition, OperationAudience, QueryDefinition,
        TypeDefinition,
    };

    let mut schema = CompiledSchema::new();
    let mut users = QueryDefinition::new("users", "User").returning_list();
    users.sql_source = Some("v_user".to_string());
    users.cache_ttl_seconds = Some(60);
    schema.queries.push(users);
    let mut result = TypeDefinition::new("RebuildResult", "");
    result.fields.push(FieldDefinition::new("rows", FieldType::Int));
    schema.types.push(result);
    let mut rebuild = MutationDefinition::new("rebuildPricing", "RebuildResult");
    rebuild.expose = OperationAudience::Functions;
    schema.mutations.push(rebuild);
    assert!(
        schema.public_view().find_mutation("rebuildPricing").is_none(),
        "no client may call the mutation"
    );
    schema
}

/// The gates boot runs read the whole schema: a mutation only functions call is refused
/// under the cache it cannot attribute, by every constructor.
#[tokio::test]
async fn an_unattributable_function_only_mutation_is_refused_through_every_constructor() {
    let config = ServerConfig {
        cache_enabled: true,
        cors_enabled: false,
        ..ServerConfig::default()
    };
    assert_every_constructor_refuses(
        &with_an_unattributable_function_only_mutation(),
        &config,
        &NoopRelayAdapter::default(),
        "unattributable_mutation_check",
        "rebuildPricing",
    )
    .await;
}

/// A reload under the cache is refused a mutation only functions call that the cache
/// cannot attribute, as boot is.
#[tokio::test]
async fn hot_reload_refuses_an_unattributable_function_only_mutation_under_the_cache() {
    let mut cached = with_an_unattributable_function_only_mutation();
    cached.mutations.clear();
    cached.types.clear();
    let config = ServerConfig {
        cache_enabled: true,
        cors_enabled: false,
        ..ServerConfig::default()
    };
    let server = Server::new(config, cached, Arc::new(NoopRelayAdapter::default()), None)
        .await
        .expect("Server::new must boot a cached read with the cache on");
    let state = server.build_app_state();

    let dir = tempfile::tempdir().expect("tempdir");
    let path = write_schema(dir.path(), &with_an_unattributable_function_only_mutation()).await;
    let err = state
        .reload_schema(&path)
        .await
        .expect_err("a reload must run the gates boot runs, on the whole schema");
    assert!(err.contains("rebuildPricing"), "the refusal must name the mutation: {err}");
}

/// A reload is refused a header-sourced session variable a row-level security policy
/// reads, as boot is: the live half of the gates runs on reload too.
#[tokio::test]
async fn hot_reload_refuses_a_header_variable_a_policy_reads() {
    use fraiseql_core::schema::{SessionVariableMapping, SessionVariableSource};

    let policy = [
        ("schema_name", "public"),
        ("table_name", "tb_order"),
        ("policy_name", "by_region"),
        ("setting", "app.region"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), serde_json::Value::from(v)))
    .collect();
    let server = Server::new(
        fully_configured_server_config(),
        fully_configured_schema(),
        Arc::new(NoopRelayAdapter {
            policies: vec![policy],
            ..NoopRelayAdapter::default()
        }),
        None,
    )
    .await
    .expect("no header-sourced variable is declared, so no policy reads one");
    let state = server.build_app_state();

    let mut next = fully_configured_schema();
    next.session_variables.variables.push(SessionVariableMapping {
        name:   "app.region".to_string(),
        source: SessionVariableSource::Header {
            header: "x-region".to_string(),
        },
    });

    let dir = tempfile::tempdir().expect("tempdir");
    let path = write_schema(dir.path(), &next).await;

    let err = state
        .reload_schema(&path)
        .await
        .expect_err("a reload must run the live gates boot runs");
    assert!(
        err.contains("policy by_region on public.tb_order reads app.region"),
        "the refusal must name the policy, as boot does: {err}"
    );
}

/// #874: `ServerConfig::validate()` must run on the library construction path,
/// not only in `main.rs`. A downstream embedder following the documented
/// `from_file` + `Server::new` flow used to skip every production safety gate —
/// a `pool_timeout_secs = 0` (or a public playground) booted happily as a library
/// while the binary refused it.
///
/// `pool_timeout_secs = 0` is the probe because it is environment-independent:
/// the production-mode gates depend on `FRAISEQL_ENV`, which the parallel test
/// runner must not touch.
#[tokio::test]
async fn library_construction_path_runs_config_validate() {
    let config = ServerConfig {
        pool_timeout_secs: 0,
        ..fully_configured_server_config()
    };
    let result =
        Server::new(config, fully_configured_schema(), Arc::new(NoopRelayAdapter::default()), None)
            .await;
    assert!(
        result.is_err(),
        "Server::new must refuse the config validate() refuses — the library \
         path skipped every production safety gate (#874)"
    );
    let msg = result.err().map_or_default(|e| e.to_string());
    assert!(
        msg.contains("pool_timeout_secs"),
        "the refusal must name the offending key, got: {msg}"
    );
}

/// #368: fixture for a compiled `[auth.social.github]` block. `GitHub` is used
/// (not `Google`) because its construction is network-free — no discovery fetch
/// can stall or fail these DB-less unit tests.
#[cfg(feature = "auth")]
fn schema_with_github_social(secret_env: &str) -> CompiledSchema {
    let mut schema = fully_configured_schema();
    schema.auth = Some(fraiseql_core::schema::AuthClientConfig {
        pkce:     None,
        local:    None,
        session:  Some(session_lifetime()),
        database: Some(unreachable_auth_database()),
        social:   Some(fraiseql_core::schema::SocialAuthConfig {
            redirect_uri_allowlist: Vec::new(),
            google:                 None,
            github:                 Some(fraiseql_core::schema::GitHubSocialConfig {
                client_id:         "gh-client".to_string(),
                client_secret_env: secret_env.to_string(),
                redirect_uri:      "https://app.example.com/auth/v1/callback".to_string(),
                base_url:          None,
                api_base_url:      None,
            }),
            apple:                  None,
            discord:                None,
            facebook:               None,
        }),
    });
    schema
}

/// #368: a compiled `[auth.social]` block on a config without `[auth_issuer]`
/// must refuse to boot: the callback mints sessions this server itself signs and
/// validates, so without the signing config every login would 500 (or
/// worse, mint tokens nothing can validate).
#[cfg(feature = "auth")]
#[tokio::test]
async fn social_login_without_auth_issuer_refuses_to_boot() {
    // A fixed valid value, set unconditionally: safe under the parallel runner
    // because every reader wants exactly this value.
    std::env::set_var("FRAISEQL_TEST_P26_SOCIAL_GH_SECRET", "gh-secret");
    let schema = schema_with_github_social("FRAISEQL_TEST_P26_SOCIAL_GH_SECRET");
    let result = Server::new(
        fully_configured_server_config(),
        schema,
        Arc::new(NoopRelayAdapter::default()),
        None,
    )
    .await;
    let msg = result.err().map_or_default(|e| e.to_string());
    assert!(
        msg.contains("[auth_issuer]"),
        "[auth.social] without [auth_issuer] must refuse naming the missing section, got: {msg}"
    );
}

/// #368: a provider whose `client_secret_env` is unset must refuse to boot —
/// the alternative is a mounted login flow whose every token exchange fails.
#[cfg(feature = "auth")]
#[tokio::test]
async fn social_login_with_unset_secret_env_refuses_to_boot() {
    let schema = schema_with_github_social("__FRAISEQL_TEST_P26_DEFINITELY_UNSET__");
    let result = Server::new(
        first_party_server_config(),
        schema,
        Arc::new(NoopRelayAdapter::default()),
        None,
    )
    .await;
    let msg = result.err().map_or_default(|e| e.to_string());
    assert!(
        msg.contains("__FRAISEQL_TEST_P26_DEFINITELY_UNSET__"),
        "an unset client_secret_env must refuse naming the env var, got: {msg}"
    );
}

/// A provider whose `client_secret_env` is set but empty refuses as an unset one does:
/// every token exchange would fail at the provider.
#[cfg(feature = "auth")]
#[tokio::test]
#[allow(clippy::future_not_send)] // Reason: `temp_env`'s lock guard is not `Send`.
async fn social_login_with_an_empty_secret_env_refuses_to_boot() {
    let schema = schema_with_github_social("FRAISEQL_TEST_2133_EMPTY_SOCIAL_SECRET");
    let result = temp_env::async_with_vars(
        [("FRAISEQL_TEST_2133_EMPTY_SOCIAL_SECRET", Some(""))],
        Box::pin(Server::new(
            first_party_server_config(),
            schema,
            Arc::new(NoopRelayAdapter::default()),
            None,
        )),
    )
    .await;
    let msg = result.err().map_or_default(|e| e.to_string());
    assert!(
        msg.contains("FRAISEQL_TEST_2133_EMPTY_SOCIAL_SECRET"),
        "names the variable: {msg}"
    );
    assert!(msg.contains("empty"), "says it is empty: {msg}");
}

/// #368: `[auth.social]` without `[auth.database]` must refuse to boot —
/// sessions and account linking live in schema `auth`, reached through auth's own pool.
#[cfg(feature = "auth")]
#[tokio::test]
async fn social_login_without_auth_database_refuses_to_boot() {
    std::env::set_var("FRAISEQL_TEST_P26_SOCIAL_GH_SECRET", "gh-secret");
    let schema =
        without_auth_database(schema_with_github_social("FRAISEQL_TEST_P26_SOCIAL_GH_SECRET"));
    let result = Server::new(
        first_party_server_config(),
        schema,
        Arc::new(NoopRelayAdapter::default()),
        None,
    )
    .await;
    let msg = result.err().map_or_default(|e| e.to_string());
    assert!(
        msg.contains("[auth.social]") && msg.contains("[auth.database]"),
        "[auth.social] without [auth.database] must refuse naming both, got: {msg}"
    );
}

/// #367: fixture for a compiled `[auth.local]` block.
#[cfg(feature = "auth")]
fn schema_with_local_auth(local: fraiseql_core::schema::LocalAuthConfig) -> CompiledSchema {
    let mut schema = fully_configured_schema();
    schema.auth = Some(fraiseql_core::schema::AuthClientConfig {
        pkce:     None,
        social:   None,
        local:    Some(local),
        session:  Some(session_lifetime()),
        database: Some(unreachable_auth_database()),
    });
    schema
}

/// `[auth.database]` naming a URL nothing listens on: the pool connects on first use,
/// and these tests never reach one.
#[cfg(feature = "auth")]
fn unreachable_auth_database() -> fraiseql_core::schema::AuthDatabaseConfig {
    // A fixed valid value, set unconditionally: every reader wants exactly this value.
    std::env::set_var("FRAISEQL_TEST_PARITY_AUTH_URL", "postgres://fraiseql_auth@127.0.0.1:1/auth");
    fraiseql_core::schema::AuthDatabaseConfig {
        url_env:              "FRAISEQL_TEST_PARITY_AUTH_URL".to_string(),
        pool_min:             None,
        pool_max:             None,
        acquire_timeout_secs: None,
    }
}

/// `schema` with its `[auth.database]` removed.
#[cfg(feature = "auth")]
fn without_auth_database(mut schema: CompiledSchema) -> CompiledSchema {
    if let Some(auth) = schema.auth.as_mut() {
        auth.database = None;
    }
    schema
}

/// The `[auth.session]` a server signing its sessions needs.
#[cfg(feature = "auth")]
fn session_lifetime() -> fraiseql_core::schema::SessionConfig {
    fraiseql_core::schema::SessionConfig {
        ttl_secs: Some(900),
        ..fraiseql_core::schema::SessionConfig::default()
    }
}

/// A `ServerConfig` with `[auth_issuer]` set — the shape `[auth.local]` and
/// `[auth.social]` require.
#[cfg(feature = "auth")]
fn first_party_server_config() -> ServerConfig {
    // A fixed valid value, set unconditionally: every reader wants exactly this value.
    std::env::set_var("FRAISEQL_TEST_P26_SIGNING_KEK", "07".repeat(32));
    ServerConfig {
        auth_issuer: Some(crate::server_config::IssuerConfig {
            url:                    "https://sp.example.com".to_string(),
            audience:               "fraiseql".to_string(),
            key_encryption_key_env: "FRAISEQL_TEST_P26_SIGNING_KEK".to_string(),
        }),
        ..fully_configured_server_config()
    }
}

/// #367: `[auth.local]` without `[auth.database]` must refuse to boot —
/// credentials, `MFA` enrollments, `OTP` budgets and sessions all live in schema `auth`.
#[cfg(feature = "auth")]
#[tokio::test]
async fn local_auth_without_auth_database_refuses_to_boot() {
    let schema =
        without_auth_database(schema_with_local_auth(fraiseql_core::schema::LocalAuthConfig {
            mfa: true,
            ..fraiseql_core::schema::LocalAuthConfig::default()
        }));
    let result = Server::new(
        first_party_server_config(),
        schema,
        Arc::new(NoopRelayAdapter::default()),
        None,
    )
    .await;
    let msg = result.err().map_or_default(|e| e.to_string());
    assert!(
        msg.contains("[auth.local]") && msg.contains("[auth.database]"),
        "[auth.local] without [auth.database] must refuse naming both, got: {msg}"
    );
}

/// #367: `[auth.local]` without `[auth_issuer]` must refuse — every local
/// sign-in mints sessions this server itself signs and validates.
#[cfg(feature = "auth")]
#[tokio::test]
async fn local_auth_without_auth_issuer_refuses_to_boot() {
    let schema = schema_with_local_auth(fraiseql_core::schema::LocalAuthConfig {
        mfa: true,
        ..fraiseql_core::schema::LocalAuthConfig::default()
    });
    let result = Server::new(
        fully_configured_server_config(), // no [auth_issuer]
        schema,
        Arc::new(NoopRelayAdapter::default()),
        None,
    )
    .await;
    let msg = result.err().map_or_default(|e| e.to_string());
    assert!(
        msg.contains("[auth_issuer]"),
        "[auth.local] without [auth_issuer] must refuse naming the missing section, got: {msg}"
    );
}

/// #367: a mail-sending method (`otp`) naming a mailbox that does not exist must
/// refuse to boot — the alternative is a mounted login flow that mails nobody.
#[cfg(all(feature = "auth", feature = "inbound-email"))]
#[tokio::test]
async fn local_auth_otp_with_an_unknown_mailbox_refuses_to_boot() {
    let schema = schema_with_local_auth(fraiseql_core::schema::LocalAuthConfig {
        otp: true,
        email_from: Some("no-such-mailbox".to_string()),
        ..fraiseql_core::schema::LocalAuthConfig::default()
    });
    let result = Server::new(
        first_party_server_config(),
        schema,
        Arc::new(NoopRelayAdapter::default()),
        None,
    )
    .await;
    let msg = result.err().map_or_default(|e| e.to_string());
    // The pool check fires first (it guards every method); with a pool present
    // the mailbox check is what the live-PG suite proves. Either refusal is a
    // refusal — what must never happen is a successful boot.
    assert!(
        !msg.is_empty(),
        "[auth.local] otp naming an unknown mailbox must refuse to boot"
    );
}

/// #627: `[security.api_keys] storage = "postgres"` configured on a server with
/// no database pool must refuse to boot. Before the Postgres store existed, the
/// CLI rejected the value at compile time; now that the server accepts it, a
/// missing pool would otherwise reproduce the original defect — an authenticator
/// with zero keys that authenticates nothing, silently.
#[tokio::test]
async fn postgres_api_keys_without_a_pool_refuse_to_boot() {
    let mut schema = fully_configured_schema();
    if let Some(ref mut sec) = schema.security {
        sec.api_keys = Some(fraiseql_core::schema::ApiKeySecurityConfig {
            enabled: true,
            storage: "postgres".to_string(),
            ..Default::default()
        });
    }
    let result = Server::new(
        fully_configured_server_config(),
        schema,
        Arc::new(NoopRelayAdapter::default()),
        None, // no db_pool
    )
    .await;
    assert!(
        result.is_err(),
        "storage = \"postgres\" with no database pool must refuse to boot, \
         not authenticate nothing silently (#627)"
    );
    let msg = result.err().map_or_default(|e| e.to_string());
    assert!(msg.contains("api_keys"), "the refusal must name the config section, got: {msg}");
}

/// The JSON log lines `Server::new` writes while booting over `schema` with the cache on.
async fn boot_log(schema: CompiledSchema) -> String {
    let config = ServerConfig {
        cache_enabled: true,
        cors_enabled: false,
        ..ServerConfig::default()
    };
    boot_log_with(config, schema).await
}

/// The JSON log lines `Server::new` writes while booting `config` over `schema`.
async fn boot_log_with(config: ServerConfig, schema: CompiledSchema) -> String {
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("log buffer").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt().json().with_writer(move || writer.clone()).finish();
    let guard = fraiseql_test_support::tracing_capture::set_default(subscriber);
    Box::pin(Server::new(config, schema, Arc::new(NoopRelayAdapter::default()), None))
        .await
        .expect("the server boots");
    drop(guard);

    let bytes = captured.0.lock().expect("log buffer").clone();
    String::from_utf8(bytes).expect("utf-8 log")
}

/// #1555: building a server whose result cache is on over a schema no query of which declares
/// `cache_ttl_seconds` reports it, at boot.
#[tokio::test]
async fn server_new_reports_a_cache_no_query_opts_into() {
    let log = boot_log(CompiledSchema::default()).await;
    let reported = log
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .any(|event| event["level"] == "WARN" && event["fields"]["cacheable_queries"] == 0);
    assert!(reported, "{log}");
}

/// A schema with federation enabled: the service SDL is served from it.
#[cfg(feature = "federation")]
fn federated_schema() -> CompiledSchema {
    CompiledSchema {
        federation: Some(fraiseql_core::schema::FederationConfig {
            enabled: true,
            ..Default::default()
        }),
        ..CompiledSchema::default()
    }
}

/// Whether `log` carries the warning that no caller can read the service SDL.
#[cfg(feature = "federation")]
fn reports_an_unreachable_service_sdl(log: &str) -> bool {
    log.lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .any(|event| event["level"] == "WARN" && event["fields"]["service_sdl_reachable"] == false)
}

/// #1717: a federated server that requires authentication for its service SDL, and
/// authenticates nobody, says at boot that a gateway cannot read the SDL.
#[cfg(feature = "federation")]
#[tokio::test]
async fn server_new_reports_a_service_sdl_no_caller_can_read() {
    let config = ServerConfig {
        cors_enabled: false,
        ..ServerConfig::default()
    };
    let log = boot_log_with(config, federated_schema()).await;
    assert!(reports_an_unreachable_service_sdl(&log), "{log}");
}

/// #1717: the same server with any one authentication layer configured has a caller who
/// can read it, so it says nothing. Each layer is its own boot: the warning reads them as a
/// disjunction, and a layer the condition forgot would warn on a server that authenticates.
#[cfg(feature = "federation")]
#[tokio::test]
async fn server_new_is_silent_when_a_caller_can_authenticate() {
    const SECRET_ENV: &str = "FRAISEQL_TEST_1717_SERVICE_SDL_SECRET";
    let anonymous = || ServerConfig {
        cors_enabled: false,
        ..ServerConfig::default()
    };
    let with_security = |configure: &dyn Fn(&mut SecurityConfig)| {
        let mut security = SecurityConfig::default();
        configure(&mut security);
        CompiledSchema {
            security: Some(security),
            ..federated_schema()
        }
    };
    let layers: [(&str, ServerConfig, CompiledSchema); 3] = [
        (
            "oidc",
            ServerConfig {
                // The JWKS URI is pinned, so the validator performs no discovery.
                auth: Some(fraiseql_core::security::OidcConfig {
                    issuer: None,
                    audience: Some("https://api.example.test".to_string()),
                    jwks_uri: Some("https://idp.example.test/.well-known/jwks.json".to_string()),
                    ..Default::default()
                }),
                ..anonymous()
            },
            federated_schema(),
        ),
        (
            "api key",
            anonymous(),
            with_security(&|security| {
                security.api_keys = Some(fraiseql_core::schema::ApiKeySecurityConfig {
                    enabled: true,
                    storage: "env".to_string(),
                    static_keys: vec![fraiseql_core::schema::StaticApiKeyEntry {
                        key_hash: format!("sha256:{}", "0".repeat(64)),
                        scopes:   vec!["read:*".to_string()],
                        name:     "gateway".to_string(),
                    }],
                    ..Default::default()
                });
            }),
        ),
        (
            "service account",
            anonymous(),
            with_security(&|security| {
                security.service_accounts = Some(HashMap::from([(
                    "gateway".to_string(),
                    fraiseql_core::schema::ServiceAccountConfig {
                        secret_env:      SECRET_ENV.to_string(),
                        roles:           Vec::new(),
                        scopes:          Vec::new(),
                        tenant:          None,
                        static_enriched: HashMap::new(),
                    },
                )]));
            }),
        ),
    ];
    Box::pin(temp_env::async_with_vars(
        [(SECRET_ENV, Some("service-sdl-secret-32bytes-long!!"))],
        async {
            for (layer, config, schema) in layers {
                let log = boot_log_with(config, schema).await;
                assert!(!reports_an_unreachable_service_sdl(&log), "{layer}: {log}");
            }
        },
    ))
    .await;
}

/// #1717: a federated server that serves its service SDL to anyone, or one that is not
/// federated (no `[federation]`, or one with `enabled = false`), has nothing to warn about.
#[cfg(feature = "federation")]
#[tokio::test]
async fn server_new_is_silent_when_the_service_sdl_is_served_or_absent() {
    let open = ServerConfig {
        cors_enabled: false,
        service_sdl_require_auth: Some(false),
        ..ServerConfig::default()
    };
    let log = boot_log_with(open, federated_schema()).await;
    assert!(!reports_an_unreachable_service_sdl(&log), "served to anyone: {log}");

    let anonymous = ServerConfig {
        cors_enabled: false,
        ..ServerConfig::default()
    };
    let log = boot_log_with(anonymous.clone(), CompiledSchema::default()).await;
    assert!(!reports_an_unreachable_service_sdl(&log), "not federated: {log}");

    let disabled = CompiledSchema {
        federation: Some(fraiseql_core::schema::FederationConfig {
            enabled: false,
            ..Default::default()
        }),
        ..CompiledSchema::default()
    };
    let log = boot_log_with(anonymous, disabled).await;
    assert!(!reports_an_unreachable_service_sdl(&log), "federation disabled: {log}");
}

/// #1577: building a server whose result cache is on names, at boot, the queries cached with
/// no expiry, which another server's write would leave stale.
#[tokio::test]
async fn server_new_names_a_query_cached_without_expiry() {
    let mut schema = CompiledSchema::default();
    let mut users = fraiseql_core::schema::QueryDefinition::new("users", "User").returning_list();
    users.sql_source = Some("v_user".to_string());
    users.cache_ttl_seconds = Some(0);
    schema.queries.push(users);

    let log = boot_log(schema).await;
    let named = log
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .any(|event| event["level"] == "WARN" && event["fields"]["queries"] == "[\"users\"]");
    assert!(named, "{log}");
}

/// Build the server `config` and `schema` describe, for `deployment`.
///
/// Through `new_inner` with the deployment named, because the parallel runner must not
/// touch `FRAISEQL_ENV`.
async fn build_for(
    config: ServerConfig,
    schema: CompiledSchema,
    deployment: fraiseql_guard::deployment::Deployment,
) -> crate::Result<Server> {
    Box::pin(Server::new_inner(
        config,
        schema.into(),
        Arc::new(NoopRelayAdapter::default()),
        crate::server::pools::ServerPools::default(),
        deployment,
        fraiseql_core::runtime::Executor::with_config,
        #[cfg(feature = "arrow")]
        None,
    ))
    .await
}

/// #1717: a server built for a deployment gives every consumer of the hint switch the
/// same resolved value: the executor (queries, mutations, `explain`) and the subscription
/// manager (`/ws`). Unset, production withholds hints; set, both honour it.
#[tokio::test]
async fn suggestions_reach_every_consumer_as_the_deployment_resolves_them() {
    use fraiseql_guard::deployment::Deployment;

    for (set, deployment, expected) in [
        (None, Deployment::Production, false),
        (None, Deployment::Development, true),
        (Some(true), Deployment::Production, true),
        (Some(false), Deployment::Development, false),
    ] {
        let config = ServerConfig {
            suggestions_enabled: set,
            ..fully_configured_server_config()
        };
        let server = build_for(config, CompiledSchema::default(), deployment)
            .await
            .expect("a bare schema boots");
        assert_eq!(server.executor.config().suggestions, expected, "{set:?} in {deployment:?}");
        assert_eq!(
            server.subscription_manager.suggestions(),
            expected,
            "{set:?} in {deployment:?}"
        );
    }
}

/// The JSON log lines building the server `config` describes, for `deployment`, writes.
async fn boot_log_for(
    config: ServerConfig,
    deployment: fraiseql_guard::deployment::Deployment,
) -> String {
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("log buffer").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt().json().with_writer(move || writer.clone()).finish();
    let guard = fraiseql_test_support::tracing_capture::set_default(subscriber);
    build_for(config, CompiledSchema::default(), deployment)
        .await
        .expect("the server boots");
    drop(guard);
    let bytes = captured.0.lock().expect("log buffer").clone();
    String::from_utf8(bytes).expect("utf-8 log")
}

/// Whether `log` carries the warning that a production server gives hints.
fn reports_production_suggestions(log: &str) -> bool {
    log.lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .any(|event| event["level"] == "WARN" && event["fields"]["suggestions_enabled"] == true)
}

/// #1717: a production server told to give hints boots, and says what that costs; one
/// left to the deployment says nothing.
#[tokio::test]
async fn a_production_server_told_to_give_suggestions_warns_at_boot() {
    use fraiseql_guard::deployment::Deployment;

    let on = ServerConfig {
        suggestions_enabled: Some(true),
        ..fully_configured_server_config()
    };
    let log = boot_log_for(on, Deployment::Production).await;
    assert!(reports_production_suggestions(&log), "{log}");

    let log = boot_log_for(fully_configured_server_config(), Deployment::Production).await;
    assert!(!reports_production_suggestions(&log), "unset: {log}");
}

/// `fully_configured_schema` with `section` set under `security` as `key`.
fn schema_with_security(key: &str, section: serde_json::Value) -> CompiledSchema {
    let mut schema = fully_configured_schema();
    let mut security = serde_json::to_value(schema.security.take().unwrap_or_default())
        .expect("security serialises");
    security[key] = section;
    schema.security = Some(serde_json::from_value(security).expect("valid security section"));
    schema
}

/// The deployment a server is built for is the one its boot guards judge.
///
/// A server reads its deployment once, at construction, and hands that answer to each
/// guard. Each case is a configuration one guard refuses in production and lets boot in
/// development, built both ways: a guard handed a deployment other than the server's
/// boots the production build or refuses the development one.
#[tokio::test]
async fn every_boot_guard_judges_the_deployment_the_server_was_built_for() {
    use fraiseql_guard::deployment::Deployment;

    // Each case: the guard, then the configuration that trips it. A case whose guard
    // is feature-gated is compiled in with its feature.
    let cases: Vec<(&str, ServerConfig, CompiledSchema)> = vec![
        (
            "rate limiting: proxy headers trusted with no trusted proxy",
            fully_configured_server_config(),
            schema_with_security(
                "rate_limiting",
                serde_json::json!({
                    "enabled": true,
                    "requests_per_second": 100,
                    "burst_size": 50,
                    "trust_proxy_headers": true,
                    "trusted_proxy_cidrs": [],
                }),
            ),
        ),
        #[cfg(feature = "redis-rate-limiting")]
        (
            "token revocation on a malformed Redis URL",
            fully_configured_server_config(),
            schema_with_security(
                "token_revocation",
                serde_json::json!({
                    "enabled": true,
                    "backend": "redis",
                    "redis_url": "rediss//cache:6379",
                    "fail_open": false,
                }),
            ),
        ),
        #[cfg(feature = "inbound")]
        (
            "an inbound webhook route whose secret is unset",
            ServerConfig {
                webhooks: [(
                    "slack".to_string(),
                    crate::config::WebhookRouteConfig {
                        provider: "slack".to_string(),
                        secret_env: Some("__FRAISEQL_TEST_DEPLOYMENT_UNSET_SECRET__".to_string()),
                        ..Default::default()
                    },
                )]
                .into(),
                ..fully_configured_server_config()
            },
            fully_configured_schema(),
        ),
    ];

    for (guard, config, schema) in cases {
        for (deployment, refused) in [
            (Deployment::Production, true),
            (Deployment::Development, false),
        ] {
            let outcome = build_for(config.clone(), schema.clone(), deployment)
                .await
                .err()
                .map(|error| error.to_string());
            assert_eq!(
                outcome.is_some(),
                refused,
                "{guard}: built for {deployment:?}, the server must {}boot; got {outcome:?}",
                if refused { "refuse to " } else { "" },
            );
        }
    }

    // PKCE without state encryption: production is refused by the state guard;
    // development passes it, and is then refused for the login client the fixture does
    // not declare. A state guard judging another deployment refuses development too.
    #[cfg(feature = "auth")]
    {
        let state_refusal = "[security.state_encryption] is\n  missing or disabled";
        let schema = schema_with_security("pkce", serde_json::json!({ "enabled": true }));
        let refusal = |deployment| {
            let schema = schema.clone();
            async move {
                Box::pin(build_for(fully_configured_server_config(), schema, deployment))
                    .await
                    .err()
                    .map_or_else(
                        || panic!("PKCE with no client booted for {deployment:?}"),
                        |error| error.to_string(),
                    )
            }
        };
        let production = refusal(Deployment::Production).await;
        assert!(production.contains(state_refusal), "production: {production}");
        let development = refusal(Deployment::Development).await;
        assert!(!development.contains(state_refusal), "development: {development}");
        assert!(development.contains("no [auth] PKCE client"), "development: {development}");
    }

    // The error sanitizer refuses nothing: its default is what the deployment decides.
    for (deployment, sanitized) in [
        (Deployment::Production, true),
        (Deployment::Development, false),
    ] {
        let server =
            build_for(fully_configured_server_config(), CompiledSchema::default(), deployment)
                .await
                .expect("a bare schema boots");
        assert_eq!(
            server.error_sanitizer.is_enabled(),
            sanitized,
            "built for {deployment:?}, the default error sanitizer must be {}",
            if sanitized { "on" } else { "off" },
        );
    }
}

/// A server nothing declares the deployment of boots as production, through every
/// public constructor.
///
/// `FRAISEQL_ENV`, `FRAISEQL_PROFILE` and `KUBERNETES_SERVICE_HOST` unset is the shape of an
/// operator who sets none of them. Each constructor reads the deployment itself, so each is
/// driven: a configuration only production refuses (proxy headers trusted with no trusted
/// proxy) is refused through every one by that guard, and boots once `FRAISEQL_ENV`
/// declares development.
#[tokio::test]
#[allow(clippy::future_not_send)] // Reason: `temp_env`'s lock guard is not `Send`.
async fn every_constructor_boots_as_production_when_nothing_declares_the_deployment() {
    let schema = schema_with_security(
        "rate_limiting",
        serde_json::json!({
            "enabled": true,
            "requests_per_second": 100,
            "burst_size": 50,
            "trust_proxy_headers": true,
            "trusted_proxy_cidrs": [],
        }),
    );
    let config = fully_configured_server_config();
    let adapter = NoopRelayAdapter::default();
    let refusal = "trusted_proxy_cidrs\n  is empty or unset";

    let undeclared: [(&str, Option<&str>); 3] = [
        ("FRAISEQL_ENV", None),
        ("FRAISEQL_PROFILE", None),
        ("KUBERNETES_SERVICE_HOST", None),
    ];
    temp_env::async_with_vars(undeclared, async {
        Box::pin(assert_every_constructor_refuses(
            &schema,
            &config,
            &adapter,
            "the proxy trust guard",
            refusal,
        ))
        .await;
        let read_only = Box::pin(Server::new_read_only(
            config.clone(),
            schema.clone(),
            Arc::new(adapter.clone()),
            None,
        ))
        .await;
        let err = read_only.err().map(|e| e.to_string());
        assert!(
            err.as_deref().is_some_and(|e| e.contains(refusal)),
            "Server::new_read_only must refuse through the proxy trust guard, got: {err:?}"
        );
    })
    .await;

    let development: [(&str, Option<&str>); 3] = [
        ("FRAISEQL_ENV", Some("development")),
        ("FRAISEQL_PROFILE", None),
        ("KUBERNETES_SERVICE_HOST", None),
    ];
    temp_env::async_with_vars(development, async {
        let booted =
            Box::pin(Server::new(config.clone(), schema.clone(), Arc::new(adapter.clone()), None))
                .await;
        assert!(booted.is_ok(), "declared development boots: {:?}", booted.err());
    })
    .await;
}

/// The server configuration's own production checks judge the same undeclared
/// deployment: a playground left on is refused by `Server::new`, and boots once
/// `FRAISEQL_ENV` declares development.
#[tokio::test]
#[allow(clippy::future_not_send)] // Reason: `temp_env`'s lock guard is not `Send`.
async fn a_playground_left_on_is_refused_when_nothing_declares_the_deployment() {
    let config = ServerConfig {
        playground_enabled: true,
        ..fully_configured_server_config()
    };
    let boot = |env: Option<&'static str>| {
        let config = config.clone();
        let vars: [(&str, Option<&str>); 3] = [
            ("FRAISEQL_ENV", env),
            ("FRAISEQL_PROFILE", None),
            ("KUBERNETES_SERVICE_HOST", None),
        ];
        temp_env::async_with_vars(vars, async move {
            Box::pin(Server::new(
                config,
                fully_configured_schema(),
                Arc::new(NoopRelayAdapter::default()),
                None,
            ))
            .await
            .err()
            .map(|e| e.to_string())
        })
    };
    let refused = boot(None).await;
    assert!(
        refused
            .as_deref()
            .is_some_and(|e| e.contains("playground_enabled is true in production")),
        "production must refuse the playground, got: {refused:?}"
    );
    let booted = boot(Some("development")).await;
    assert!(booted.is_none(), "declared development boots: {booted:?}");
}

/// #2005: a reload is checked against the configuration boot was checked against. With
/// `[identity.enrichment]` enabled and no auth pool the server attaches no resolver, so
/// only the recorded setting tells a reload that boot accepted enriched readers.
#[cfg(feature = "auth")]
#[tokio::test]
async fn enrichment_enabled_reaches_the_reload_check_without_a_resolver() {
    let schema = fraiseql_test_utils::schema_builder::TestSchemaBuilder::new()
        .with_simple_query("users", "User", true)
        .build();
    let enabled = Box::pin(Server::new(
        ServerConfig {
            cors_enabled: false,
            ..config_with_enrichment("actor_id")
        },
        schema.clone(),
        Arc::new(NoopRelayAdapter::default()),
        None,
    ))
    .await
    .expect("Server::new");
    assert!(enabled.build_app_state().identity.resolves_enrichment());

    let disabled = Box::pin(Server::new(
        ServerConfig {
            cors_enabled: false,
            ..ServerConfig::default()
        },
        schema,
        Arc::new(NoopRelayAdapter::default()),
        None,
    ))
    .await
    .expect("Server::new");
    assert!(!disabled.build_app_state().identity.resolves_enrichment());
}

/// A schema with `[security.pkce]` (`enabled` as given), state encryption keyed by
/// `P2133_STATE_KEY`, and, when `discovery_url` is given, the `[auth]` PKCE client
/// reading its secret from `secret_env`.
#[cfg(feature = "auth")]
fn schema_with_pkce(enabled: bool, client: Option<(&str, &str)>) -> CompiledSchema {
    let mut schema = schema_with_security("pkce", serde_json::json!({ "enabled": enabled }));
    let mut security =
        serde_json::to_value(schema.security.take().expect("the fixture has a [security]"))
            .expect("security serialises");
    security["state_encryption"] =
        serde_json::json!({ "enabled": true, "key_env": "P2133_STATE_KEY" });
    schema.security = Some(serde_json::from_value(security).expect("valid security section"));
    schema.auth =
        client.map(|(discovery_url, secret_env)| fraiseql_core::schema::AuthClientConfig {
            pkce:     Some(fraiseql_core::schema::PkceClientConfig {
                discovery_url:       discovery_url.to_string(),
                client_id:           "p2133".to_string(),
                client_secret_env:   secret_env.to_string(),
                server_redirect_uri: "https://api.example.com/auth/callback".to_string(),
            }),
            social:   None,
            local:    None,
            session:  None,
            database: None,
        });
    schema
}

/// Build for `deployment` with `vars` set, returning the refusal if any.
#[cfg(feature = "auth")]
#[allow(clippy::future_not_send)] // Reason: `temp_env`'s lock guard is not `Send`.
async fn pkce_boot(
    schema: CompiledSchema,
    deployment: fraiseql_guard::deployment::Deployment,
    vars: Vec<(&'static str, Option<&'static str>)>,
) -> Option<String> {
    let mut window = vec![(
        "P2133_STATE_KEY",
        Some("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"),
    )];
    window.extend(vars);
    Box::pin(temp_env::async_with_vars(window, async {
        Box::pin(build_for(fully_configured_server_config(), schema, deployment))
            .await
            .err()
            .map(|error| error.to_string())
    }))
    .await
}

/// `[security.pkce]` mounts a login that needs the `[auth]` client: without one the
/// server refuses to start, in production and in development.
#[cfg(feature = "auth")]
#[tokio::test]
#[allow(clippy::future_not_send)] // Reason: see `pkce_boot`
async fn pkce_without_a_client_refuses_to_boot_in_both_deployments() {
    use fraiseql_guard::deployment::Deployment;
    for deployment in [Deployment::Production, Deployment::Development] {
        let refused = pkce_boot(schema_with_pkce(true, None), deployment, vec![])
            .await
            .unwrap_or_else(|| panic!("booted for {deployment:?} with no PKCE client"));
        assert!(refused.contains("no [auth] PKCE client"), "{deployment:?}: {refused}");
    }
}

/// A client whose secret is unset refuses to start in both deployments, before the
/// provider is contacted.
#[cfg(feature = "auth")]
#[tokio::test]
#[allow(clippy::future_not_send)] // Reason: see `pkce_boot`
async fn a_pkce_client_with_an_unset_secret_refuses_to_boot_in_both_deployments() {
    use fraiseql_guard::deployment::Deployment;
    for deployment in [Deployment::Production, Deployment::Development] {
        let schema = schema_with_pkce(true, Some(("https://idp.example", "P2133_UNSET")));
        let refused = pkce_boot(schema, deployment, vec![("P2133_UNSET", None)])
            .await
            .unwrap_or_else(|| panic!("booted for {deployment:?} with the secret unset"));
        assert!(refused.contains("P2133_UNSET"), "{deployment:?}: {refused}");
    }
}

/// A provider whose discovery answers an error status refuses the boot, naming it.
#[cfg(feature = "auth")]
#[tokio::test]
#[allow(clippy::future_not_send)] // Reason: see `pkce_boot`
async fn a_pkce_discovery_error_status_refuses_to_boot() {
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };
    let provider = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/.well-known/openid-configuration"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&provider)
        .await;
    let schema = schema_with_pkce(true, Some((&provider.uri(), "P2133_SECRET")));
    let refused = pkce_boot(
        schema,
        fraiseql_guard::deployment::Deployment::Development,
        vec![
            ("P2133_SECRET", Some("p2133-secret")),
            ("FRAISEQL_ENV", Some("development")),
            ("FRAISEQL_PROFILE", None),
            ("KUBERNETES_SERVICE_HOST", None),
            ("FRAISEQL_OIDC_ALLOW_INSECURE", Some("1")),
        ],
    )
    .await
    .expect("booted with the provider answering 503");
    assert!(refused.contains("503"), "names the status: {refused}");
    assert!(!refused.contains("p2133-secret"), "quotes the secret: {refused}");
}

/// A provider whose discovery document names another issuer refuses the boot, naming
/// the configured issuer and the document's.
#[cfg(feature = "auth")]
#[tokio::test]
#[allow(clippy::future_not_send)] // Reason: see `pkce_boot`
async fn a_pkce_discovery_naming_another_issuer_refuses_to_boot() {
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };
    let provider = MockServer::start().await;
    let base = provider.uri();
    Mock::given(method("GET"))
        .and(path("/.well-known/openid-configuration"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "issuer":                 "https://other.example",
            "authorization_endpoint": format!("{base}/authorize"),
            "token_endpoint":         format!("{base}/token"),
            "userinfo_endpoint":      format!("{base}/userinfo"),
        })))
        .mount(&provider)
        .await;
    let schema = schema_with_pkce(true, Some((&base, "P2135_SECRET")));
    let refused = pkce_boot(
        schema,
        fraiseql_guard::deployment::Deployment::Development,
        vec![
            ("P2135_SECRET", Some("p2135-secret")),
            ("FRAISEQL_ENV", Some("development")),
            ("FRAISEQL_PROFILE", None),
            ("KUBERNETES_SERVICE_HOST", None),
            ("FRAISEQL_OIDC_ALLOW_INSECURE", Some("1")),
        ],
    )
    .await
    .expect("booted with a discovery document naming another issuer");
    assert!(refused.contains("\"https://other.example\""), "names the document's: {refused}");
    assert!(refused.contains(&format!("{base:?}")), "names the configured: {refused}");
    assert!(!refused.contains("p2135-secret"), "quotes the secret: {refused}");
}

/// With PKCE disabled the declared client is not built: the boot never contacts the
/// provider, though the provider is reachable and the secret set.
#[cfg(feature = "auth")]
#[tokio::test]
#[allow(clippy::future_not_send)] // Reason: see `pkce_boot`
async fn a_declared_client_with_pkce_disabled_is_not_contacted() {
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };
    let provider = MockServer::start().await;
    let base = provider.uri();
    Mock::given(method("GET"))
        .and(path("/.well-known/openid-configuration"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "issuer": base,
            "authorization_endpoint": format!("{base}/authorize"),
            "token_endpoint": format!("{base}/token"),
            "userinfo_endpoint": format!("{base}/userinfo"),
        })))
        .mount(&provider)
        .await;
    let schema = schema_with_pkce(false, Some((&base, "P2133_SECRET")));
    let refused = pkce_boot(
        schema,
        fraiseql_guard::deployment::Deployment::Development,
        vec![
            ("P2133_SECRET", Some("p2133-secret")),
            ("FRAISEQL_ENV", Some("development")),
            ("FRAISEQL_PROFILE", None),
            ("KUBERNETES_SERVICE_HOST", None),
            ("FRAISEQL_OIDC_ALLOW_INSECURE", Some("1")),
        ],
    )
    .await;
    assert_eq!(refused, None, "refused with PKCE disabled");
    let requests = provider.received_requests().await.unwrap_or_default();
    assert!(requests.is_empty(), "contacted the provider {} times", requests.len());
}
