//! Server configuration (`*Config` types).
//!
//! These are developer-facing configuration types loaded from `fraiseql.toml`,
//! environment variables, or CLI flags. They are mutable between deployments.
//!
//! For the distinction between `*Config` (developer-facing, mutable) and
//! `*Settings` (compiled into `schema.compiled.json`, immutable at runtime),
//! see `docs/architecture/config-vs-settings.md`.

pub mod admin_sql;
pub mod application_pool;
pub mod async_operations;
pub mod auth_issuer;
#[cfg(test)]
mod build_features;
mod cache;
#[cfg(feature = "cdc-outbound")]
pub mod cdc_outbound;
pub mod control;
pub(crate) mod defaults;
pub mod egress;
pub mod json_schema;
mod methods;
pub mod observers;
mod postgres_pool;
mod project_tuning;
#[cfg(feature = "auth-saml")]
pub mod saml;
pub mod scim;
pub mod session_state;
pub mod storage;
pub mod subscription_kafka;
pub mod tls;
mod transaction_retry;

/// `[inbound_dispatch]` (#1175): the dispatch ledger's lease, sweep interval and batch.
#[cfg(feature = "inbound")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct InboundDispatchConfig {
    /// Seconds a recorded dispatch runs before the sweep may run it again (default 300).
    /// Keep it longer than a dispatch's own retries take, or a slow dispatch runs twice.
    pub lease_secs:          u64,
    /// Seconds between sweeps for dispatches whose lease ran out (default 30). A sweep also
    /// runs at startup.
    pub sweep_interval_secs: u64,
    /// Dispatches one sweep claims at most (default 100).
    pub batch_size:          u32,
}

#[cfg(feature = "inbound")]
impl Default for InboundDispatchConfig {
    fn default() -> Self {
        let defaults = crate::inbound::dispatch_ledger::LedgerSettings::default();
        Self {
            lease_secs:          defaults.lease.as_secs(),
            sweep_interval_secs: defaults.sweep_interval.as_secs(),
            batch_size:          defaults.batch_size,
        }
    }
}

#[cfg(feature = "inbound")]
impl InboundDispatchConfig {
    /// The ledger settings this configures.
    ///
    /// # Errors
    ///
    /// When a value is 0: a zero lease or interval would sweep in-flight dispatches
    /// continuously, and a zero batch would sweep nothing.
    pub fn settings(&self) -> Result<crate::inbound::dispatch_ledger::LedgerSettings, String> {
        if self.lease_secs == 0 || self.sweep_interval_secs == 0 || self.batch_size == 0 {
            return Err("[inbound_dispatch] lease_secs, sweep_interval_secs and batch_size \
                        must each be at least 1"
                .to_string());
        }
        Ok(crate::inbound::dispatch_ledger::LedgerSettings {
            lease:          std::time::Duration::from_secs(self.lease_secs),
            sweep_interval: std::time::Duration::from_secs(self.sweep_interval_secs),
            batch_size:     self.batch_size,
        })
    }
}

/// `[function_dispatch]` (#1628): the lease, sweep interval and batch of the ledger that makes
/// `after:mutation` and `after:capture` dispatch at-least-once.
#[cfg(feature = "functions-runtime")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct FunctionDispatchConfig {
    /// Seconds a recorded dispatch runs before the sweep may run it again (default 300).
    /// Keep it longer than a dispatch's own retries take, or a slow dispatch runs twice.
    pub lease_secs:          u64,
    /// Seconds between sweeps for dispatches whose lease ran out (default 30). A sweep also
    /// runs at startup.
    pub sweep_interval_secs: u64,
    /// Dispatches one sweep claims at most, per executor (default 100).
    pub batch_size:          u32,
}

#[cfg(feature = "functions-runtime")]
impl Default for FunctionDispatchConfig {
    fn default() -> Self {
        let defaults = crate::function_dispatch::LedgerSettings::default();
        Self {
            lease_secs:          defaults.lease.as_secs(),
            sweep_interval_secs: defaults.sweep_interval.as_secs(),
            batch_size:          defaults.batch_size,
        }
    }
}

#[cfg(feature = "functions-runtime")]
impl FunctionDispatchConfig {
    /// The ledger settings this configures.
    ///
    /// # Errors
    ///
    /// When a value is 0: a zero lease or interval would sweep in-flight dispatches
    /// continuously, and a zero batch would sweep nothing.
    pub fn settings(&self) -> Result<crate::function_dispatch::LedgerSettings, String> {
        if self.lease_secs == 0 || self.sweep_interval_secs == 0 || self.batch_size == 0 {
            return Err("[function_dispatch] lease_secs, sweep_interval_secs and batch_size \
                        must each be at least 1"
                .to_string());
        }
        Ok(crate::function_dispatch::LedgerSettings {
            lease:          std::time::Duration::from_secs(self.lease_secs),
            sweep_interval: std::time::Duration::from_secs(self.sweep_interval_secs),
            batch_size:     self.batch_size,
        })
    }
}

#[cfg(test)]
#[path = "admin_auth_max_failures_tests.rs"]
mod admin_auth_max_failures_tests;
#[cfg(test)]
#[path = "tenancy_persistence_tests.rs"]
mod tenancy_persistence_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
#[path = "toml_1_1_tests.rs"]
mod toml_1_1_tests;

use std::{collections::HashMap, net::SocketAddr, path::PathBuf};

pub use admin_sql::AdminSqlConfig;
pub use application_pool::ApplicationPoolConfig;
pub use async_operations::AsyncOperationsConfig;
pub use auth_issuer::IssuerConfig;
pub use cache::CacheCrossInstance;
#[cfg(feature = "cdc-outbound")]
pub use cdc_outbound::{CdcOutboundConfig, CdcSinkSectionConfig};
pub use control::{ControlDatabaseConfig, ControlServerConfig};
use defaults::{
    default_bind_addr, default_database_url, default_graphql_path, default_health_path,
    default_introspection_path, default_liveness_path, default_max_header_bytes,
    default_max_header_count, default_max_request_body_bytes, default_metrics_json_path,
    default_metrics_path, default_playground_path, default_pool_max_size, default_pool_min_size,
    default_pool_timeout, default_readiness_path, default_schema_path,
    default_shutdown_timeout_secs, default_subscription_auth_recheck_secs,
    default_subscription_path,
};
pub use egress::EgressConfig;
pub use fraiseql_core::db::postgres::TransactionRetryConfig;
use fraiseql_core::{
    db::postgres::{HnswIterativeScan, IvfflatIterativeScan},
    security::OidcConfig,
};
pub use methods::ServerConfigLoadError;
pub use observers::AdmissionConfig;
#[cfg(feature = "observers")]
pub use observers::{
    ObserverConfig, ObserverPoolConfig, ObserverRedisConfig, ObserverRuntimeSettings,
    ObserverTransportConfig,
};
pub use postgres_pool::build_postgres_adapter;
#[cfg(feature = "auth-saml")]
pub use saml::{SamlIdpEntry, SamlServerConfig};
pub use scim::ScimServerConfig;
use serde::{Deserialize, Serialize};
pub use session_state::SessionStateServerConfig;
pub use storage::{ResolvedStorage, build_storage_state, resolve_storage_section};
pub use subscription_kafka::SubscriptionKafkaConfig;
pub use tls::{DatabaseTlsConfig, PlaygroundTool, TlsServerConfig};
pub use transaction_retry::{retry_metric, retry_metrics_observer};

use crate::middleware::{RateLimitOverrides, ServerRateLimitingConfig};

/// Server configuration.
///
/// Deserialized **directly** from the `--config` TOML file — the keys below are
/// top-level (no `[server]`/`[database]` grouping tables), and an unknown key
/// refuses to parse rather than being silently discarded (#839: a config whose
/// every key landed in an unknown table booted on defaults with zero warnings).
#[derive(Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    /// Path to compiled schema JSON file.
    #[serde(default = "defaults::default_schema_path")]
    pub schema_path: PathBuf,

    /// Fail boot if any declared `sql_source` (query view / mutation function) is
    /// not backed by the database (#487), or the server's role may not use it (#1426).
    ///
    /// Default `false` — the boot path is unchanged. Postgres-only. The
    /// `--validate-sql-sources` CLI flag and the `FRAISEQL_VALIDATE_SQL_SOURCES`
    /// environment variable both override this (env/flag win over the config key).
    #[serde(default)]
    pub validate_sql_sources: bool,

    /// Check a failed mutation's `error_detail.errors[]` (#1425): `"off"` (default) or
    /// `"warn"`. With `"warn"`, a failure carrying no `errors` array, or an entry whose
    /// `identifier` is not a translation key, is logged at `warn` and counted in
    /// `fraiseql_mutation_error_shape_violations_total`. The response is unchanged.
    #[serde(default)]
    pub mutation_error_shape_check: fraiseql_core::runtime::MutationErrorShapeCheck,

    /// What a mutation's typed error says about the constraint its function violated
    /// (#1531): `"identifier"` (default: the constraint's name and the SQLSTATE in one
    /// `errors[]` entry), `"full"` (also the table and the constraint's columns) or `"none"`.
    /// Never the database's `DETAIL` or a row value. An unknown value is refused at boot.
    #[serde(default)]
    pub mutation_constraint_metadata: fraiseql_core::runtime::ConstraintMetadata,

    /// Database connection URL (PostgreSQL — the only supported backend since
    /// v2.15.0).
    #[serde(default = "defaults::default_database_url")]
    pub database_url: String,

    /// Server bind address.
    #[serde(default = "defaults::default_bind_addr")]
    pub bind_addr: SocketAddr,

    /// Arrow Flight gRPC bind address (requires `arrow` feature).
    ///
    /// Defaults to loopback `127.0.0.1:50051` (#874 — parity with
    /// [`bind_addr`](Self::bind_addr); binding other interfaces is an explicit
    /// operator decision). Override with the `--flight-bind-addr` flag or the
    /// `FRAISEQL_FLIGHT_BIND_ADDR` environment variable — which follow the
    /// standard CLI > env > file > default precedence and refuse startup on a
    /// malformed value — or with this field in the config file.
    #[cfg(feature = "arrow")]
    #[serde(default = "defaults::default_flight_bind_addr")]
    pub flight_bind_addr: SocketAddr,

    /// Tables an authenticated Arrow Flight client may `Upload` into (#953).
    ///
    /// **Empty (the default) disables `Upload` entirely** — the fail-closed
    /// position, and the only safe default: an `Upload` is a raw, client-directed
    /// INSERT whose target table is named by the *request*, and it does not pass
    /// through the mutation pipeline, so it carries no operation authorizer and no
    /// field RBAC. Ungated, any holder of a valid Flight session token could write
    /// every table the connection role can write.
    ///
    /// Allow-list only tables every `Upload`-capable client is permitted to write.
    /// Naming an audit, `_system` or outbox table here hands those clients the
    /// ledger.
    ///
    /// The rows and their `core.tb_entity_change_log` outbox rows are written in one
    /// transaction, so an allow-listed Upload is visible to the Change Spine and to
    /// CDC like any other write.
    ///
    /// ```toml
    /// flight_upload_tables = ["ta_measurements", "ta_events"]
    /// ```
    #[cfg(feature = "arrow")]
    #[serde(default)]
    pub flight_upload_tables: Vec<String>,

    /// Views the Arrow Flight `OptimizedView` ticket may serve (default: none).
    ///
    /// That ticket reads a view **whole**, with no row policy, field gate or authorizer
    /// (#716): every Flight-authenticated principal can read every row and column of a
    /// view named here. Name only views whose entire contents every such principal may
    /// read. Plain identifiers (resolved through the connection's `search_path`); each is
    /// typed from its columns' PostgreSQL types when Flight starts, so a view with no rows is
    /// served too. One that cannot be read, or that has a column of a type Flight does not
    /// decode, stops the start, naming the view, the column and the reason.
    ///
    /// ```toml
    /// flight_views = ["va_public_metrics"]
    /// ```
    #[cfg(feature = "arrow")]
    #[serde(default)]
    pub flight_views: Vec<String>,

    /// Enable CORS.
    #[serde(default = "defaults::default_true")]
    pub cors_enabled: bool,

    /// CORS allowed origins (if empty, allows all).
    #[serde(default)]
    pub cors_origins: Vec<String>,

    /// Enable framework-level response compression.
    ///
    /// Defaults to `false`. In production FraiseQL is typically deployed
    /// behind a reverse proxy (Nginx, Caddy, cloud load balancer) that
    /// handles compression more efficiently (brotli, shared across upstreams,
    /// cacheable). Enable this only for single-binary / no-proxy deployments.
    #[serde(default = "defaults::default_false")]
    pub compression_enabled: bool,

    /// Accept the HTTP `QUERY` method (RFC 10008) on the GraphQL endpoint (#508).
    ///
    /// Default `false`. `QUERY` is "GET with a request body": safe, idempotent and
    /// cacheable, but carrying a payload. Routing GraphQL reads over `POST` tells
    /// caches, proxies and retry layers "unsafe, do not cache, do not retry", which
    /// is the wrong signal for a deterministic read.
    ///
    /// When enabled, `QUERY` is parsed exactly like a `POST` body and then
    /// **restricted to query operations**: a `mutation` or `subscription` is
    /// refused with `405`. That restriction is the security property, not a
    /// convenience — an intermediary is entitled to retry a safe method, so a
    /// state-changing operation must never travel over one.
    ///
    /// `GET` and `POST` behaviour is unchanged whether this is on or off.
    #[serde(default = "defaults::default_false")]
    pub enable_http_query: bool,

    /// Enable request tracing.
    #[serde(default = "defaults::default_true")]
    pub tracing_enabled: bool,

    /// OTLP exporter endpoint for distributed tracing.
    ///
    /// When set (e.g. `"http://otel-collector:4317"`), the server initializes an
    /// `OpenTelemetry` OTLP exporter. When `None`, the `OTEL_EXPORTER_OTLP_ENDPOINT`
    /// environment variable is checked as a fallback. If neither is set, no OTLP
    /// export occurs (zero overhead).
    #[serde(default)]
    pub otlp_endpoint: Option<String>,

    /// OTLP exporter timeout in seconds (default: 10).
    #[serde(default = "defaults::default_otlp_timeout_secs")]
    pub otlp_export_timeout_secs: u64,

    /// Service name for distributed tracing (default: `"fraiseql"`).
    #[serde(default = "defaults::default_service_name")]
    pub tracing_service_name: String,

    /// Enable APQ (Automatic Persisted Queries).
    #[serde(default = "defaults::default_true")]
    pub apq_enabled: bool,

    /// Enable query caching.
    #[serde(default = "defaults::default_true")]
    pub cache_enabled: bool,

    /// How this server's result cache learns of the writes other servers make (#1577):
    /// `"off"` (default: correct for one server, or within each entry's TTL) or `"notify"`.
    /// See [`CacheCrossInstance`].
    #[serde(default)]
    pub cache_cross_instance: CacheCrossInstance,

    /// GraphQL endpoint path.
    #[serde(default = "defaults::default_graphql_path")]
    pub graphql_path: String,

    /// Operator-facing status endpoint path.
    ///
    /// Returns the full subsystem report: 200 when healthy or degraded, **503 when the
    /// database is unreachable**. It is not a liveness probe — see `liveness_path`, and
    /// #1217 for what pointing a `livenessProbe` at this costs during a failover.
    #[serde(default = "defaults::default_health_path")]
    pub health_path: String,

    /// Liveness probe endpoint path.
    ///
    /// Always 200, with no dependency call at all. Kubernetes `livenessProbe` points
    /// here (#1217).
    #[serde(default = "defaults::default_liveness_path")]
    pub liveness_path: String,

    /// Readiness probe endpoint path.
    ///
    /// Returns 200 when the server is ready to serve traffic (database reachable),
    /// 503 otherwise. Kubernetes `readinessProbe` should point here.
    #[serde(default = "defaults::default_readiness_path")]
    pub readiness_path: String,

    /// Introspection endpoint path.
    #[serde(default = "defaults::default_introspection_path")]
    pub introspection_path: String,

    /// Metrics endpoint path (Prometheus format).
    #[serde(default = "defaults::default_metrics_path")]
    pub metrics_path: String,

    /// Metrics JSON endpoint path.
    #[serde(default = "defaults::default_metrics_json_path")]
    pub metrics_json_path: String,

    /// Playground (GraphQL IDE) endpoint path.
    #[serde(default = "defaults::default_playground_path")]
    pub playground_path: String,

    /// Enable GraphQL playground/IDE (default: false for production safety).
    ///
    /// When enabled, serves a GraphQL IDE (`GraphiQL` or Apollo Sandbox)
    /// at the configured `playground_path`.
    ///
    /// **Security**: Disabled by default for production safety. Set to true for development
    /// environments only. The playground exposes schema information and can be a
    /// reconnaissance vector for attackers.
    #[serde(default)]
    pub playground_enabled: bool,

    /// Which GraphQL IDE to use.
    ///
    /// - `graphiql`: The classic GraphQL IDE (default)
    /// - `apollo-sandbox`: Apollo's embeddable sandbox
    #[serde(default)]
    pub playground_tool: PlaygroundTool,

    /// `WebSocket` endpoint path for GraphQL subscriptions.
    #[serde(default = "defaults::default_subscription_path")]
    pub subscription_path: String,

    /// Enable GraphQL subscriptions over `WebSocket`.
    ///
    /// When enabled, provides graphql-ws (graphql-transport-ws) protocol
    /// support for real-time subscription events.
    #[serde(default = "defaults::default_true")]
    pub subscriptions_enabled: bool,

    /// Enable metrics endpoints.
    ///
    /// **Security**: Disabled by default for production safety.
    /// When enabled, requires `metrics_token` to be set for authentication.
    #[serde(default)]
    pub metrics_enabled: bool,

    /// Bearer token for metrics endpoint authentication.
    ///
    /// Required when `metrics_enabled` is true. Requests must include:
    /// `Authorization: Bearer <token>`
    ///
    /// **Security**: Use a strong, random token (e.g., 32+ characters).
    #[serde(default)]
    pub metrics_token: Option<String>,

    /// Enable admin API endpoints (default: false for production safety).
    ///
    /// **Security**: Disabled by default. When enabled, requires `admin_token` to be set.
    /// Admin endpoints allow schema reloading, cache management, and config inspection.
    #[serde(default)]
    pub admin_api_enabled: bool,

    /// Bearer token for admin API authentication.
    ///
    /// Required when `admin_api_enabled` is true. Requests must include:
    /// `Authorization: Bearer <token>`
    ///
    /// **Security**: Use a strong, random token (minimum 32 characters).
    /// This token grants access to **destructive** admin operations:
    /// `reload-schema`, `cache/clear`.
    ///
    /// If `admin_readonly_token` is set, this token is restricted to write
    /// operations only. If `admin_readonly_token` is not set, this token
    /// also grants access to read-only endpoints (backwards-compatible).
    #[serde(default)]
    pub admin_token: Option<String>,

    /// Optional separate bearer token for read-only admin operations.
    ///
    /// When set, restricts `admin_token` to destructive operations only
    /// (`reload-schema`, `cache/clear`) and uses this token for read-only
    /// endpoints (`config`, `cache/stats`, `explain`, `grafana-dashboard`).
    ///
    /// Operators and monitoring tools can use this token without gaining
    /// the ability to modify server state or reload the schema.
    ///
    /// **Security**: Must be different from `admin_token` and at least 32
    /// characters. Requires `admin_api_enabled = true` and `admin_token` set.
    #[serde(default)]
    pub admin_readonly_token: Option<String>,

    /// Enable introspection endpoint (default: false for production safety).
    ///
    /// **Security**: Disabled by default. When enabled, the introspection endpoint
    /// exposes the complete GraphQL schema structure. Combined with `introspection_require_auth`,
    /// you can optionally protect it with OIDC authentication.
    #[serde(default)]
    pub introspection_enabled: bool,

    /// Require authentication for introspection endpoint (default: true).
    ///
    /// When true and OIDC is configured, introspection requires same auth as GraphQL endpoint.
    /// When false, introspection is publicly accessible (use only in development). It governs
    /// introspection only: schema export, metadata and the service SDL have their own
    /// switches, and the data transports follow `/graphql`.
    #[serde(default = "defaults::default_true")]
    pub introspection_require_auth: bool,

    /// Require authentication for the schema metadata endpoint (default: None).
    ///
    /// When `Some(true)`, the `/api/v1/schema/metadata` endpoint requires OIDC auth
    /// independently of introspection. When `Some(false)`, metadata is publicly
    /// accessible regardless of introspection auth. When `None` (default), it requires
    /// auth: it serves the schema, and does not follow `introspection_require_auth`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_require_auth: Option<bool>,

    /// Require authentication for schema export endpoints (default: None).
    ///
    /// Controls `/api/v1/schema.graphql` and `/api/v1/schema.json` independently of
    /// introspection auth. When `Some(true)`, schema export requires OIDC auth. When
    /// `Some(false)`, schema export is publicly accessible. When `None` (default), it
    /// requires auth: it serves the schema, and does not follow
    /// `introspection_require_auth`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_export_require_auth: Option<bool>,

    /// Require authentication for the federation service SDL (default: None).
    ///
    /// Controls `{ _service { sdl } }` on `/graphql`. The service SDL is not
    /// introspection: it is served whether `introspection_enabled` is on or off, because a
    /// gateway composes it from a subgraph whose introspection is off. When `Some(true)`,
    /// an anonymous caller is refused it, so the gateway presents a credential. When
    /// `Some(false)`, it is served to anyone. When `None` (default), it requires auth: it serves
    /// the schema, and does not follow `introspection_require_auth`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_sdl_require_auth: Option<bool>,

    /// Whether a refused name carries a "Did you mean" hint.
    ///
    /// A hint names the declared operations, arguments, variables, types, sort keys and
    /// filter fields nearest the one a request misspelt, so a client with introspection
    /// off can still map the schema by probing. When `Some`, it is honoured as written;
    /// `Some(true)` in production boots with a warning. When `None` (default), the
    /// deployment decides: off in production, on in development (`FRAISEQL_ENV`). It is
    /// the one switch whose unset value follows the deployment rather than another key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestions_enabled: Option<bool>,

    /// Require authentication for the GraphQL Playground endpoint (default: None).
    ///
    /// Controls the playground independently of introspection auth. When `Some(true)`,
    /// the playground requires OIDC auth. When `Some(false)`, the playground is publicly
    /// accessible. When `None` (default), it admits the callers `/graphql` admits: auth is
    /// required exactly when `[auth]` is configured with `required = true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playground_require_auth: Option<bool>,

    /// Require authentication for the `WebSocket` subscription endpoint (default: None).
    ///
    /// Controls the `/subscriptions` endpoint independently of introspection auth. The
    /// endpoint is authenticated by the deployment's configured authentication either
    /// way. When `Some(true)`, an upgrade that resolved no principal is
    /// refused, and the endpoint is not mounted without configured authentication. When
    /// `Some(false)`, an upgrade without a principal is served where that authentication
    /// lets it through. When `None` (default), it admits the callers `/graphql` admits:
    /// auth is required exactly when `[auth]` is configured with `required = true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription_require_auth: Option<bool>,

    /// How often (seconds) a live `WebSocket` subscription re-checks its principal's
    /// authorization — token expiry and, when a revocation store is configured,
    /// revocation (#771). Default: 30.
    ///
    /// A JWT is validated once at the upgrade; without this re-check an expired or
    /// revoked token would keep receiving policy-scoped events until the client
    /// disconnects. The check is cheap (a clock comparison, plus one revocation-store
    /// lookup per interval — never a round-trip to the `IdP`). Token expiry is
    /// additionally enforced on every event delivery regardless of this interval.
    /// `0` disables the periodic re-check (the per-delivery expiry check remains).
    ///
    /// The same interval paces an open REST `/stream` or GraphQL `@stream` delivery
    /// admitted by an API key: its key is looked up again at most once per interval, the
    /// first time one interval after it opened, and the delivery ends once the key no
    /// longer authenticates. There `0` means the opposite of the `WebSocket` case: the key
    /// is looked up at every re-check, never skipped.
    #[serde(default = "defaults::default_subscription_auth_recheck_secs")]
    pub subscription_auth_recheck_secs: u64,

    /// Require authentication for design audit API endpoints (default: true).
    ///
    /// Design audit endpoints expose system architecture and optimization opportunities.
    /// When true and OIDC is configured, design endpoints require same auth as GraphQL endpoint.
    /// When false, design endpoints are publicly accessible (use only in development).
    #[serde(default = "defaults::default_true")]
    pub design_api_require_auth: bool,

    /// Database connection pool minimum size.
    #[serde(default = "defaults::default_pool_min_size")]
    pub pool_min_size: usize,

    /// Database connection pool maximum size.
    #[serde(default = "defaults::default_pool_max_size")]
    pub pool_max_size: usize,

    /// Database connection pool timeout in seconds.
    #[serde(default = "defaults::default_pool_timeout")]
    pub pool_timeout_secs: u64,

    /// `[application_pool]`: the second pool the binary opens on `database_url`,
    /// which SCIM, async operations, the `postgres` session-state backend, sources and
    /// inbound run against. It keeps no connection idle and opens up to
    /// `max_connections` (default 5) on demand.
    #[serde(default)]
    pub application_pool: ApplicationPoolConfig,

    /// `[control]`: the role that owns and writes schema `fraiseql_control`, on its own
    /// pool. `[control.database] url_env` names the environment variable holding its URL.
    #[serde(default)]
    pub control: ControlServerConfig,

    /// How many pool connections streaming reads may hold at once (#958).
    ///
    /// `None` (the default) derives a quarter of `pool_max_size`, at least 1.
    ///
    /// A streaming read — an NDJSON/CSV/XLSX export, a gRPC server-streaming RPC —
    /// keeps its connection for as long as the client is reading, which on a large
    /// export is unbounded. Raise this on a server whose job is bulk export; lower
    /// it on one where exports are incidental and must never cost interactive
    /// requests their connections.
    #[serde(default)]
    pub pool_max_streaming_reads: Option<usize>,

    /// `hnsw.iterative_scan` for every database connection (#1116).
    ///
    /// `strict_order` (the default) makes a filtered similarity search keep
    /// scanning until `k` rows survive the filter, in exact distance order.
    /// pgvector's own default before 1.0 is `off`, which hands the filter one bounded
    /// candidate list: once the filter is selective, that list is exhausted
    /// first and the query **succeeds with fewer rows than asked for** —
    /// measured at 100 000 documents and a 1%-selective filter, two rows out of
    /// ten and a recall of 0.20.
    ///
    /// `relaxed_order` skips the ordering guarantee for a cheaper scan; `off`
    /// sets nothing at all, leaving whatever the server or `ALTER DATABASE`
    /// established.
    #[serde(default)]
    pub vector_hnsw_iterative_scan: HnswIterativeScan,

    /// `ivfflat.iterative_scan` for every database connection (#1116).
    ///
    /// The `IVFFlat` sibling of [`vector_hnsw_iterative_scan`](Self::vector_hnsw_iterative_scan),
    /// with the same failure mode and the same default posture. pgvector defines
    /// no `strict_order` for `IVFFlat`, so this setting has only `relaxed_order`
    /// (the default) and `off`.
    #[serde(default)]
    pub vector_ivfflat_iterative_scan: IvfflatIterativeScan,

    /// `hnsw.ef_search` for every database connection, or `None` to leave
    /// pgvector's default of 40 (#1116).
    ///
    /// Reach for this when filtered similarity searches still return fewer than
    /// `k` rows with `vector_hnsw_iterative_scan` on. Measured on 20 000 rows ×
    /// 64 dimensions with a 1% filter, `k = 10`: `iterative_scan` alone returned
    /// 10, 5 and 4 rows over three datasets; raising `ef_search` to 1000 returned
    /// 10 every time; raising `max_scan_tuples` 100× instead changed nothing.
    ///
    /// Unset by default because it is a latency/recall trade paid by **every**
    /// search on the deployment, and its right value is a property of the corpus
    /// rather than something FraiseQL can pick.
    #[serde(default)]
    pub vector_hnsw_ef_search: Option<u32>,

    /// What a `nearest` search that returned fewer than `k` rows does (#1314).
    ///
    /// The search keeps `vector_hnsw_ef_search` candidates and, without an iterative scan,
    /// returns at most those: a selective filter can leave fewer than `k` matches among them,
    /// and a `k` above `ef_search` is cut to it. The rows alone cannot tell that from "only
    /// these matched". `signal` (the default) serves them with an unverified
    /// `nearest_possibly_truncated` notice in the GraphQL response's `extensions.notices`;
    /// `verify` counts, in the same statement, how many rows match (up to `k`) and gives the
    /// notice only when more matched than came back; `refuse` refuses such a verified
    /// truncation.
    #[serde(default)]
    pub vector_on_short_result: fraiseql_core::runtime::notices::ShortResultPolicy,

    /// Enable incremental delivery on the GraphQL endpoint (#387, #958).
    /// Default `false`.
    ///
    /// When enabled, a request carrying `Accept: text/event-stream` or
    /// `Accept: multipart/mixed` receives its response incrementally, and
    /// `@stream(initialCount: N)` / `@defer` become live rather than advisory:
    /// `@stream` delivers an initial payload with `N` items then batches
    /// re-executed through the full pipeline (auth, validation, RLS, caching) with
    /// paginated variables; `@defer` splits the one execution's result into an
    /// immediate payload and one payload per deferred fragment.
    ///
    /// This gates the **capability**, not one framing of it: SSE and
    /// `multipart/mixed` are two envelopes over the same payload sequence, and an
    /// operator opting out of one is opting out of both. (It was
    /// `enable_graphql_sse` until #958 added the second framing, at which point
    /// the name no longer described what the flag did.)
    ///
    /// When disabled (default), both `Accept` headers are ignored and behaviour is
    /// byte-for-byte unchanged; `@stream`/`@defer` remain advisory no-ops.
    #[serde(default)]
    pub enable_graphql_incremental: bool,

    /// Continuation batch size for `@stream` deliveries (#387).
    ///
    /// Rows per incremental batch after the initial payload, on either framing.
    /// Optional; defaults to 100. Setting it while
    /// [`enable_graphql_incremental`](Self::enable_graphql_incremental) is `false` is
    /// a configuration error (the value would be inert).
    #[serde(default)]
    pub graphql_incremental_batch_size: Option<u32>,

    /// Read replica connection URLs (#407). Empty = no replicas.
    ///
    /// When set, compiled GraphQL *queries* (and every other structurally
    /// read-only adapter path) are served round-robin from these replicas, while
    /// mutations and all mixed-use surfaces stay on
    /// [`database_url`](Self::database_url). Each replica pool inherits the
    /// primary pool's sizing, timeout and `[database_tls]` settings. A replica
    /// that is unreachable at boot refuses startup; one that fails at runtime is
    /// skipped, falling back to the primary.
    #[serde(default)]
    pub read_replica_urls: Vec<String>,

    /// Read-your-writes pin window in milliseconds (#407).
    ///
    /// After any mutation, reads keep routing to the primary for this long so
    /// replication lag cannot serve a client its own stale write. Set it to at
    /// least the worst replica lag you tolerate. Defaults to 5000 ms when
    /// replicas are configured; setting it **without**
    /// [`read_replica_urls`](Self::read_replica_urls) is a configuration error.
    #[serde(default)]
    pub read_replica_pin_after_write_ms: Option<u64>,

    /// Bounded staleness for replica-served reads, in milliseconds (#957).
    ///
    /// Where [`read_replica_pin_after_write_ms`](Self::read_replica_pin_after_write_ms)
    /// is an *assertion* about worst-case lag that covers a client's own writes,
    /// this is a *measurement* that covers everyone else's: a replica whose
    /// probed replay lag — aged by how long ago it was probed — exceeds this
    /// budget is skipped, and the read is served by the primary.
    ///
    /// Unset means no lag-based routing: replicas serve reads however far behind
    /// they are. A replica whose lag cannot be measured (never probed, probe
    /// failing, promoted out of recovery by a failover) is never eligible while
    /// this is set.
    ///
    /// Must exceed
    /// [`read_replica_health_probe_interval_ms`](Self::read_replica_health_probe_interval_ms);
    /// setting it **without** [`read_replica_urls`](Self::read_replica_urls) is a
    /// configuration error.
    #[serde(default)]
    pub read_replica_max_lag_ms: Option<u64>,

    /// How often each replica is probed for recovery state and replay lag, in
    /// milliseconds (#957).
    ///
    /// Probing runs whenever replicas are configured, with or without a
    /// staleness budget: the boot health check happens once, so a replica that a
    /// failover promotes afterwards would otherwise keep taking reads as a
    /// writable server with no one ever noticing.
    ///
    /// Defaults to 1000 ms when replicas are configured; setting it **without**
    /// [`read_replica_urls`](Self::read_replica_urls) is a configuration error.
    #[serde(default)]
    pub read_replica_health_probe_interval_ms: Option<u64>,

    /// OIDC authentication configuration (optional).
    ///
    /// When set, enables JWT authentication using OIDC discovery.
    /// Supports Auth0, Keycloak, Okta, Cognito, Azure AD, and any
    /// OIDC-compliant provider.
    ///
    /// # Example (TOML)
    ///
    /// ```toml
    /// [auth]
    /// issuer = "https://your-tenant.auth0.com/"
    /// audience = "your-api-identifier"
    /// ```
    #[serde(default)]
    pub auth: Option<OidcConfig>,

    /// This server as an OIDC issuer for the sessions it mints (#1964).
    ///
    /// Required by every surface that signs a session in: `[auth.local]`,
    /// `[auth.social]`, `[saml]` and a refreshable `[auth.session]`. Its signing keys
    /// live in `auth.signing_key`, so it needs `[auth.database]` too.
    ///
    /// # Example (TOML)
    ///
    /// ```toml
    /// [auth_issuer]
    /// url = "https://api.example.com"
    /// audience = "my-api"
    /// ```
    #[serde(default)]
    pub auth_issuer: Option<IssuerConfig>,

    /// SAML 2.0 SP-initiated SSO (#381, requires the `auth-saml` feature).
    ///
    /// Mounts `GET /auth/saml/login` and `POST /auth/saml/acs`. Requires
    /// `[auth_issuer]` (assertions mint sessions the server itself signs and validates)
    /// and a database pool (sessions and account linking are Postgres-backed).
    #[cfg(feature = "auth-saml")]
    #[serde(default)]
    pub saml: Option<SamlServerConfig>,

    /// SCIM 2.0 provisioning (#946).
    ///
    /// Mounts `/scim/v2/*` behind a provisioning bearer token, and
    /// `/api/scim/tokens` behind the admin token. Requires a database pool and
    /// `admin_token`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scim: Option<ScimServerConfig>,

    /// The operator SQL console (#962).
    ///
    /// Mounts `POST /api/v1/admin/sql`, which runs statements the operator typed
    /// — the only such surface on the server. Requires the `admin-sql` cargo
    /// feature, `admin_api_enabled` and `admin_token`; each missing piece is a
    /// boot error naming itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admin_sql: Option<AdminSqlConfig>,

    /// Name of the environment variable holding the server HMAC secret.
    ///
    /// When set, the per-dispatch idempotency token surfaced to functions is
    /// HMAC-signed with a subkey derived from this secret, making it unforgeable —
    /// required before it is exposed externally as a VERP delivery-tracking
    /// Return-Path. Unset → the token is an unsigned digest (the zero-config
    /// default). The secret must be **stable across restarts and shared across
    /// instances** (a per-process random value would break resume + multi-instance
    /// idempotency); resolved from the environment at startup, never the config file.
    /// A named variable that is unset or empty refuses boot.
    ///
    /// ```toml
    /// hmac_secret_env = "FRAISEQL_HMAC_SECRET"
    /// ```
    #[serde(default)]
    pub hmac_secret_env: Option<String>,

    /// TLS/SSL configuration for HTTPS and encrypted connections.
    ///
    /// When set, enables TLS enforcement for HTTP/gRPC endpoints and
    /// optionally requires mutual TLS (mTLS) for client certificates.
    ///
    /// # Example (TOML)
    ///
    /// ```toml
    /// [tls]
    /// enabled = true
    /// cert_path = "/etc/fraiseql/cert.pem"
    /// key_path = "/etc/fraiseql/key.pem"
    /// require_client_cert = false
    /// min_version = "1.2"  # "1.2" or "1.3"
    /// ```
    #[serde(default)]
    pub tls: Option<TlsServerConfig>,

    /// Database TLS configuration.
    ///
    /// Enables TLS for database connections and configures
    /// per-database TLS settings (PostgreSQL, Redis, `ClickHouse`, etc.).
    ///
    /// # Example (TOML)
    ///
    /// ```toml
    /// [database_tls]
    /// postgres_ssl_mode = "require"  # disable, allow, prefer, require, verify-ca, verify-full
    /// redis_ssl = true               # Use rediss:// protocol
    /// clickhouse_https = true         # Use HTTPS
    /// elasticsearch_https = true      # Use HTTPS
    /// verify_certificates = true      # Verify server certificates
    /// ```
    #[serde(default)]
    pub database_tls: Option<DatabaseTlsConfig>,

    /// Re-run a mutation's transaction that PostgreSQL aborts with `40P01` or `40001`
    /// (#1879). Absent, one attempt. See [`TransactionRetryConfig`].
    #[serde(default)]
    pub transaction_retry: Option<TransactionRetryConfig>,

    /// Require `Content-Type: application/json` on POST requests (default: true).
    ///
    /// CSRF protection: rejects POST requests with non-JSON Content-Type
    /// (e.g. `text/plain`, `application/x-www-form-urlencoded`) with 415.
    #[serde(default = "defaults::default_true")]
    pub require_json_content_type: bool,

    /// Maximum request body size in bytes (default: 1 MB).
    ///
    /// Requests exceeding this limit receive 413 Payload Too Large.
    /// Set to 0 to use axum's default (no limit).
    #[serde(default = "defaults::default_max_request_body_bytes")]
    pub max_request_body_bytes: usize,

    /// Maximum number of HTTP headers per request (default: 100).
    ///
    /// Requests with more headers than this limit receive 431 Request Header Fields Too Large.
    /// Prevents header-flooding `DoS` attacks that exhaust memory.
    #[serde(default = "defaults::default_max_header_count")]
    pub max_header_count: usize,

    /// Maximum total size of all HTTP headers in bytes (default: 32 `KiB`).
    ///
    /// Requests whose combined header name+value bytes exceed this limit receive
    /// 431 Request Header Fields Too Large. Prevents memory exhaustion from
    /// oversized header values.
    #[serde(default = "defaults::default_max_header_bytes")]
    pub max_header_bytes: usize,

    /// Per-request processing timeout in seconds (default: `None` — no timeout).
    ///
    /// When set, each HTTP request must complete within this many seconds or
    /// the server returns **408 Request Timeout**.  This is a defence-in-depth
    /// measure against slow or runaway database queries.
    ///
    /// **Recommendation**: set to `60` for production deployments.
    ///
    /// It bounds Arrow Flight calls too: a call whose answer has not started within the
    /// timeout ends with a status. A stream already flowing is not bounded by it.
    ///
    /// # Why this is not defaulted
    ///
    /// Its only consumer is a `TimeoutLayer` applied to the **whole** application
    /// (`server::routing::middleware`), so a default here would also cap the responses
    /// that are long-lived by design: the NDJSON, CSV and XLSX exports, and every SSE
    /// stream. A deployment that set it to bound a runaway read would be truncating its
    /// own exports as the price, and an export cut at the timeout is a partial file
    /// delivered under a `200` — the failure this codebase refuses elsewhere by
    /// refusing up front (`RESUME_TOO_FAR_BEHIND`).
    ///
    /// So it stays opt-in, and work that needs bounding is bounded where it is decided:
    /// `?select=` embedding, the runaway this note was written for, is one composed
    /// statement scored by `[security.cost_budget] per_request_max` before it is sent.
    /// Defaulting this knob would require moving the layer off the global router and
    /// onto the non-streaming routes first.
    ///
    /// # Example (TOML)
    ///
    /// ```toml
    /// request_timeout_secs = 60
    /// ```
    #[serde(default)]
    pub request_timeout_secs: Option<u64>,

    /// Maximum byte length for a query string delivered via HTTP GET.
    ///
    /// GET queries are URL-encoded and passed as a query parameter. Very long
    /// strings are either a `DoS` attempt or a sign that the caller should use
    /// POST instead. Default: `100_000` (100 `KiB`).
    ///
    /// # Example (TOML)
    ///
    /// ```toml
    /// max_get_query_bytes = 50000
    /// ```
    #[serde(default = "defaults::default_max_get_query_bytes")]
    pub max_get_query_bytes: usize,

    /// Rate limiting for GraphQL requests and the auth endpoints (`[rate_limiting]`).
    ///
    /// The same keys and defaults as the compiled schema's `[security.rate_limiting]`, plus
    /// `cleanup_interval_secs`. Configure it in one place: the server refuses to boot when
    /// this table and the compiled section are both present.
    ///
    /// # Example (TOML)
    ///
    /// ```toml
    /// [rate_limiting]
    /// requests_per_second = 100            # per client IP
    /// requests_per_second_per_user = 1000  # per authenticated user
    /// burst_size = 200
    /// ```
    #[serde(default)]
    pub rate_limiting: Option<ServerRateLimitingConfig>,

    /// Rate-limit values supplied by CLI flags or environment variables.
    ///
    /// Not a config-file key — `#[serde(skip)]` — because it exists to record what
    /// the *operator* overrode at launch, which is the layer that must win over both
    /// `[rate_limiting]` above and the compiled schema's `[security.rate_limiting]`.
    /// These used to be merged into `rate_limiting` on arrival, which erased which
    /// fields were set and left the compiled schema shadowing them entirely (#774).
    #[serde(skip)]
    pub rate_limit_overrides: RateLimitOverrides,

    /// Observer runtime configuration (optional, requires `observers` feature).
    #[cfg(feature = "observers")]
    #[serde(default)]
    pub observers: Option<ObserverConfig>,

    /// Scheduled-ingress source scheduler configuration (optional, requires the
    /// `sources` feature). The source *definitions* live in the compiled schema;
    /// this `[sources]` section tunes the runtime (global on/off, connector SSRF
    /// allowlist).
    ///
    /// Boxed to keep `ServerConfig` small: this section is rarely set and read once
    /// at startup, so it does not belong inline in a struct that sits on the
    /// request-handling futures (an inline copy tips borderline futures past
    /// clippy's `large_futures` stack budget).
    #[cfg(feature = "sources")]
    #[serde(default)]
    pub sources: Option<Box<SourcesConfig>>,

    /// Connection pool pressure monitoring configuration.
    ///
    /// When `enabled = true`, the server spawns a background task that monitors
    /// pool metrics and emits scaling recommendations via Prometheus metrics and
    /// log lines. **The pool is not resized at runtime** — act on
    /// `fraiseql_pool_tuning_*` events by adjusting `max_connections` and restarting.
    ///
    /// # Example (TOML)
    ///
    /// ```toml
    /// [pool_tuning]
    /// enabled = true
    /// min_pool_size = 5
    /// max_pool_size = 50
    /// tuning_interval_ms = 30000
    /// ```
    #[serde(default)]
    pub pool_tuning: Option<crate::config::pool_tuning::PoolPressureMonitorConfig>,

    /// Admission control configuration.
    ///
    /// When set, enforces a maximum number of concurrent in-flight requests and
    /// a maximum queue depth.  Requests that exceed either limit receive
    /// `503 Service Unavailable` immediately instead of stalling under load.
    ///
    /// # Example (TOML)
    ///
    /// ```toml
    /// [admission_control]
    /// max_concurrent = 500
    /// max_queue_depth = 1000
    /// ```
    #[serde(default)]
    pub admission_control: Option<AdmissionConfig>,

    /// Security contact email for `/.well-known/security.txt` (RFC 9116).
    ///
    /// When set, the server exposes a `/.well-known/security.txt` endpoint
    /// with this email address as the security contact. This helps security
    /// researchers report vulnerabilities responsibly.
    ///
    /// # Example (TOML)
    ///
    /// ```toml
    /// security_contact = "security@example.com"
    /// ```
    #[serde(default)]
    pub security_contact: Option<String>,

    /// Query validation overrides (depth and complexity limits, and the response-bytes
    /// ceiling).
    ///
    /// When present, these values take precedence over the limits baked into
    /// the compiled schema, allowing operators to tune validation without
    /// recompiling. They hold across a hot reload and bind every tenant executor
    /// the server registers, whatever the tenant's own schema declares (#1534).
    /// `max_page_size` and `max_offset` are refused here: set them in
    /// `fraiseql.toml` or with their environment overrides.
    ///
    /// # Example (TOML)
    ///
    /// ```toml
    /// [validation]
    /// max_query_depth = 15
    /// max_query_complexity = 200
    /// max_response_bytes = 10485760
    /// ```
    #[serde(default)]
    pub validation: Option<fraiseql_core::schema::ValidationConfig>,

    /// Maximum failed admin bearer auth attempts per IP within a 60-second
    /// window before the IP is blocked with 429 Too Many Requests (default: 10).
    ///
    /// One budget covers every admin credential. A successful request does not
    /// clear it: failures age out when their window ends.
    ///
    /// Must be at least 1, and `0` is refused at load: the limiter blocks an address once
    /// its failures reach this number, so `0` would refuse every address after its first
    /// failure, a correct token included. No value turns the limit off.
    ///
    /// # Example (TOML)
    ///
    /// ```toml
    /// admin_auth_max_failures = 5
    /// ```
    #[serde(default = "defaults::default_admin_auth_max_failures")]
    pub admin_auth_max_failures: u32,

    /// Bearer token protecting the storage REST API (`/storage/v1/`).
    ///
    /// When set, all requests to storage endpoints must include an
    /// `Authorization: Bearer <token>` header that matches this value.  Requests
    /// without a valid token receive **401 Unauthorized**.
    ///
    /// **Security**: This token protects *all* storage operations (upload, download,
    /// delete, presigned URL).  Use a strong random string (minimum 32 characters).
    /// Omit the field (or set `None`) to leave storage endpoints open — appropriate
    /// only in development or when the storage API is behind a trusted network boundary.
    ///
    /// # Example (TOML)
    ///
    /// ```toml
    /// storage_token = "your-strong-random-token-here"
    /// ```
    #[serde(default)]
    pub storage_token: Option<String>,

    /// Graceful shutdown drain timeout in seconds (default: 30).
    ///
    /// After a SIGTERM or Ctrl+C signal, the server stops accepting new connections and
    /// waits for in-flight requests and background runtimes (observers) to finish.
    /// If the drain takes longer than this value, the process logs a warning and exits
    /// immediately instead of hanging indefinitely.
    ///
    /// Set this to match `terminationGracePeriodSeconds` in your Kubernetes pod spec
    /// minus a small buffer (e.g., 25s when `terminationGracePeriodSeconds = 30`).
    ///
    /// Override with `FRAISEQL_SHUTDOWN_TIMEOUT_SECS`.
    #[serde(default = "defaults::default_shutdown_timeout_secs")]
    pub shutdown_timeout_secs: u64,

    /// Usage counter persistence configuration (optional).
    ///
    /// When set, mutation usage counters are periodically flushed to PostgreSQL
    /// and restored on server startup.  Requires a PostgreSQL database URL.
    ///
    /// ```toml
    /// [usage]
    /// flush_interval_secs = 60
    /// ```
    ///
    /// When absent (default), counters are in-memory only and reset on restart.
    #[serde(default)]
    pub usage: Option<crate::config::UsagePersistenceConfig>,

    /// Named object-storage backend configurations, keyed by storage name.
    ///
    /// Each `[storage.<name>]` section is wired into a mounted `/storage/v1/*`
    /// route group on startup (PostgreSQL only — the object-metadata repository
    /// requires a `sqlx::PgPool`). The section name is the logical bucket name in
    /// the URL path (`/storage/v1/object/<name>/<key>`). See
    /// [`StorageSectionConfig`].
    ///
    /// **v1 supports a single section.** Configuring more than one
    /// `[storage.<name>]` is a startup error (multiplexing several physical
    /// backends behind one route group is a planned follow-up).
    ///
    /// # Example (TOML)
    ///
    /// ```toml
    /// [storage.uploads]
    /// backend = "local"
    /// path = "/var/lib/fraiseql/uploads"
    /// access = "public_read"
    /// ```
    #[serde(default)]
    pub storage: HashMap<String, StorageSectionConfig>,

    /// Named file-upload route configurations, keyed by route name.
    ///
    /// **Not yet wired into the binary** (tracked as a `[storage]` follow-up).
    /// The section is parsed only so the server can warn at startup rather than
    /// silently dropping it. See [`FileSectionConfig`].
    #[serde(default)]
    pub files: HashMap<String, FileSectionConfig>,

    /// Inbound webhook receiver routes (`[webhooks.<name>]`), keyed by route name.
    ///
    /// Each entry mounts `POST /webhooks/<name>`: the delivery is signature-verified
    /// (per `provider`, secret from `secret_env`), normalized to an `InboundMessage`,
    /// and persisted onto the durable spine. Requires the `inbound` feature and a
    /// PostgreSQL pool; empty by default.
    #[cfg(feature = "inbound")]
    #[serde(default)]
    pub webhooks: HashMap<String, crate::config::WebhookRouteConfig>,

    /// How the dispatch ledger makes `after:ingest` dispatch at-least-once (`[inbound_dispatch]`,
    /// #1175): the lease a recorded dispatch takes, how often the sweep re-runs those whose
    /// lease ran out, and how many one sweep claims. Requires the `inbound` feature.
    #[cfg(feature = "inbound")]
    #[serde(default)]
    pub inbound_dispatch: InboundDispatchConfig,

    /// How the dispatch ledger makes `after:mutation` and `after:capture` dispatch
    /// at-least-once (`[function_dispatch]`, #1628): the lease a recorded dispatch takes, how
    /// often the sweep re-runs those whose lease ran out, and how many one sweep claims.
    /// Requires the `functions-runtime` feature.
    #[cfg(feature = "functions-runtime")]
    #[serde(default)]
    pub function_dispatch: FunctionDispatchConfig,

    /// Connected mailbox accounts (`[mailbox.<name>]`), keyed by account name.
    ///
    /// Each account carries an optional poll-IMAP receive half
    /// (`[mailbox.<name>.imap]`) — a background poll worker that fetches new
    /// messages by UID watermark, normalizes their MIME to an `InboundMessage` on
    /// the durable spine, and fires `after:ingest:email` functions — and (via the
    /// hardening `send_email` transport) an SMTP send half. Requires the
    /// `inbound-email` feature and a PostgreSQL pool; empty by default.
    #[cfg(feature = "inbound-email")]
    #[serde(default)]
    pub mailbox: HashMap<String, crate::inbound::email::MailboxConfig>,

    /// Delivery-feedback send policy (`[send]`).
    ///
    /// Governs how the correlation step reacts to inbound bounces / challenges /
    /// replies — currently the challenge-suppression threshold
    /// (`challenge_suppress_after`, default 2). Requires the `inbound-email`
    /// feature; defaults apply when the section is absent.
    #[cfg(feature = "inbound-email")]
    #[serde(default)]
    pub send: crate::inbound::email::SendSettings,

    /// Multi-tenant executor runtime configuration.
    ///
    /// Off by default. Enable with `[tenancy.runtime] enabled = true` to mount the
    /// multi-tenant runtime in the off-the-shelf binary: the per-tenant executor
    /// registry, `X-Tenant-ID` / JWT `tenant_id` / Host dispatch, and the
    /// `/api/v1/admin/tenants/*` lifecycle API. Runtime tenant provisioning
    /// (registering a tenant with its own connection) is PostgreSQL-only.
    ///
    /// Registered tenants and domains are held in the process's memory only, unless
    /// `[tenancy.persistence]` keeps them in schema `fraiseql_control`: without it each
    /// replica has its own, and a restart starts with none (see
    /// `docs/operations/tenant-registry.md`).
    ///
    /// ```toml
    /// [tenancy.runtime]
    /// enabled = true
    /// ```
    #[serde(default)]
    pub tenancy: TenancyServerConfig,

    /// REST export-format settings (`[export]`).
    ///
    /// Export is a *runtime* response-serialization concern, so
    /// [`ExportConfig`](crate::routes::rest::export_config::ExportConfig) lives in this
    /// crate rather than in the compiled schema — the layering rule its module doc
    /// states. This field is the deserialization site it had been missing entirely:
    /// every consumer built `ExportConfig::default()`, so all seven keys were accepted
    /// by the config parser and then ignored (#917).
    ///
    /// ```toml
    /// [export]
    /// csv_delimiter = ";"
    /// xlsx_max_rows = 50000
    /// export_formats = ["csv"]   # an explicit list; empty disables all exports
    /// ```
    #[cfg(feature = "rest")]
    #[serde(default)]
    pub export: crate::routes::rest::export_config::ExportConfig,

    /// Enriched-identity resolution (#539): `[identity.enrichment]` /
    /// `[identity.sender]`. Top-level (not under `[auth]`) so it applies under
    /// any auth mode: `[auth]` and `[auth_issuer]` alike. Gated on `auth`
    /// because enrichment requires an authenticated subject and the auth DB pool.
    #[cfg(feature = "auth")]
    #[serde(default)]
    pub identity: Option<crate::identity::IdentityConfig>,

    /// Durable per-thread conversation / session state (#389):
    /// `[session_state]`. Presence enables the subsystem — `backend =
    /// "postgres"` requires a database pool and refuses to boot when its table
    /// cannot be initialised (never a silent in-memory downgrade). Gated on
    /// `auth` because the store lives in `fraiseql-auth` and the `session_id`
    /// comes from the authenticated context.
    #[cfg(feature = "auth")]
    #[serde(default)]
    pub session_state: Option<SessionStateServerConfig>,

    /// Durable long-running operations (#391): `[async_operations]`. Presence
    /// mounts `POST/GET/DELETE /operations/v1/…` (a new HTTP surface — an
    /// explicit operator decision) and starts the worker pool; requires a
    /// database pool and refuses to boot when `_system.async_operations`
    /// cannot be initialised. The `operations` allowlist is required and
    /// fail-closed.
    #[serde(default)]
    pub async_operations: Option<AsyncOperationsConfig>,

    /// `[egress]`: the hosts functions and source connectors may call (deny-all when
    /// empty, the default).
    #[serde(default)]
    pub egress: EgressConfig,

    /// Outbound change-data-capture to external brokers (#382).
    ///
    /// Present ⇒ the server drains the change-log outbox to the configured
    /// sinks on its own task set. Absent ⇒ no drain runs. A configured section
    /// with no database pool, an unreachable broker, or delivery-state DDL
    /// that will not apply is a boot refusal — a server that boots without its
    /// drain is silent data loss for every downstream consumer.
    #[cfg(feature = "cdc-outbound")]
    #[serde(default)]
    pub cdc_outbound: Option<CdcOutboundConfig>,

    /// `[subscription_kafka]` — mirror subscription deliveries to a Kafka topic (#1102).
    ///
    /// Present ⇒ every payload the subscription manager broadcasts is also published to
    /// Kafka. Absent ⇒ no producer is built. A configured section whose endpoint is
    /// refused by the transport guard is a **boot refusal**: this path carries entity
    /// after-images and pre-images, so falling back to an unguarded connection is the
    /// one outcome that must not be possible.
    ///
    /// Not a change stream — see [`SubscriptionKafkaConfig`] for why `[cdc_outbound]` is
    /// the section for that.
    #[cfg(feature = "subscription-kafka")]
    #[serde(default)]
    pub subscription_kafka: Option<SubscriptionKafkaConfig>,
}

impl std::fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut s = f.debug_struct("ServerConfig");
        s.field("schema_path", &self.schema_path);
        s.field("validate_sql_sources", &self.validate_sql_sources);
        s.field("mutation_error_shape_check", &self.mutation_error_shape_check);
        s.field("mutation_constraint_metadata", &self.mutation_constraint_metadata);
        s.field("database_url", &fraiseql_guard::redact::Url(&self.database_url));
        s.field("bind_addr", &self.bind_addr);
        #[cfg(feature = "arrow")]
        s.field("flight_bind_addr", &self.flight_bind_addr);
        #[cfg(feature = "arrow")]
        s.field("flight_upload_tables", &self.flight_upload_tables);
        #[cfg(feature = "arrow")]
        s.field("flight_views", &self.flight_views);
        s.field("cors_enabled", &self.cors_enabled);
        s.field("cors_origins", &self.cors_origins);
        s.field("compression_enabled", &self.compression_enabled);
        s.field("enable_http_query", &self.enable_http_query);
        s.field("tracing_enabled", &self.tracing_enabled);
        s.field("otlp_endpoint", &self.otlp_endpoint.as_deref().map(fraiseql_guard::redact::Url));
        s.field("otlp_export_timeout_secs", &self.otlp_export_timeout_secs);
        s.field("tracing_service_name", &self.tracing_service_name);
        s.field("apq_enabled", &self.apq_enabled);
        s.field("cache_enabled", &self.cache_enabled);
        s.field("cache_cross_instance", &self.cache_cross_instance);
        s.field("graphql_path", &self.graphql_path);
        s.field("health_path", &self.health_path);
        s.field("liveness_path", &self.liveness_path);
        s.field("readiness_path", &self.readiness_path);
        s.field("introspection_path", &self.introspection_path);
        s.field("metrics_path", &self.metrics_path);
        s.field("metrics_json_path", &self.metrics_json_path);
        s.field("playground_path", &self.playground_path);
        s.field("playground_enabled", &self.playground_enabled);
        s.field("playground_tool", &self.playground_tool);
        s.field("subscription_path", &self.subscription_path);
        s.field("subscriptions_enabled", &self.subscriptions_enabled);
        s.field("metrics_enabled", &self.metrics_enabled);
        s.field("metrics_token", &self.metrics_token);
        s.field("admin_api_enabled", &self.admin_api_enabled);
        s.field("admin_token", &self.admin_token);
        s.field("admin_readonly_token", &self.admin_readonly_token);
        s.field("introspection_enabled", &self.introspection_enabled);
        s.field("introspection_require_auth", &self.introspection_require_auth);
        s.field("metadata_require_auth", &self.metadata_require_auth);
        s.field("schema_export_require_auth", &self.schema_export_require_auth);
        s.field("service_sdl_require_auth", &self.service_sdl_require_auth);
        s.field("suggestions_enabled", &self.suggestions_enabled);
        s.field("playground_require_auth", &self.playground_require_auth);
        s.field("subscription_require_auth", &self.subscription_require_auth);
        s.field("subscription_auth_recheck_secs", &self.subscription_auth_recheck_secs);
        s.field("design_api_require_auth", &self.design_api_require_auth);
        s.field("pool_min_size", &self.pool_min_size);
        s.field("pool_max_size", &self.pool_max_size);
        s.field("pool_timeout_secs", &self.pool_timeout_secs);
        s.field("application_pool", &self.application_pool);
        s.field("control", &self.control);
        s.field("pool_max_streaming_reads", &self.pool_max_streaming_reads);
        s.field("vector_hnsw_iterative_scan", &self.vector_hnsw_iterative_scan);
        s.field("vector_ivfflat_iterative_scan", &self.vector_ivfflat_iterative_scan);
        s.field("vector_hnsw_ef_search", &self.vector_hnsw_ef_search);
        s.field("vector_on_short_result", &self.vector_on_short_result);
        s.field("enable_graphql_incremental", &self.enable_graphql_incremental);
        s.field("graphql_incremental_batch_size", &self.graphql_incremental_batch_size);
        s.field(
            "read_replica_urls",
            &self
                .read_replica_urls
                .iter()
                .map(String::as_str)
                .map(fraiseql_guard::redact::Url)
                .collect::<Vec<_>>(),
        );
        s.field("read_replica_pin_after_write_ms", &self.read_replica_pin_after_write_ms);
        s.field("read_replica_max_lag_ms", &self.read_replica_max_lag_ms);
        s.field(
            "read_replica_health_probe_interval_ms",
            &self.read_replica_health_probe_interval_ms,
        );
        s.field("auth", &self.auth);
        s.field("auth_issuer", &self.auth_issuer);
        #[cfg(feature = "auth-saml")]
        s.field("saml", &self.saml);
        s.field("scim", &self.scim);
        s.field("admin_sql", &self.admin_sql);
        s.field("hmac_secret_env", &self.hmac_secret_env);
        s.field("tls", &self.tls);
        s.field("database_tls", &self.database_tls);
        s.field("transaction_retry", &self.transaction_retry);
        s.field("require_json_content_type", &self.require_json_content_type);
        s.field("max_request_body_bytes", &self.max_request_body_bytes);
        s.field("max_header_count", &self.max_header_count);
        s.field("max_header_bytes", &self.max_header_bytes);
        s.field("request_timeout_secs", &self.request_timeout_secs);
        s.field("max_get_query_bytes", &self.max_get_query_bytes);
        s.field("rate_limiting", &self.rate_limiting);
        s.field("rate_limit_overrides", &self.rate_limit_overrides);
        #[cfg(feature = "observers")]
        s.field("observers", &self.observers);
        #[cfg(feature = "sources")]
        s.field("sources", &self.sources);
        s.field("pool_tuning", &self.pool_tuning);
        s.field("admission_control", &self.admission_control);
        s.field("security_contact", &self.security_contact);
        s.field("validation", &self.validation);
        s.field("admin_auth_max_failures", &self.admin_auth_max_failures);
        s.field("storage_token", &self.storage_token);
        s.field("shutdown_timeout_secs", &self.shutdown_timeout_secs);
        s.field("usage", &self.usage);
        s.field("storage", &self.storage);
        s.field("files", &self.files);
        #[cfg(feature = "inbound")]
        s.field("webhooks", &self.webhooks);
        #[cfg(feature = "inbound")]
        s.field("inbound_dispatch", &self.inbound_dispatch);
        #[cfg(feature = "functions-runtime")]
        s.field("function_dispatch", &self.function_dispatch);
        #[cfg(feature = "inbound-email")]
        s.field("mailbox", &self.mailbox);
        #[cfg(feature = "inbound-email")]
        s.field("send", &self.send);
        s.field("tenancy", &self.tenancy);
        #[cfg(feature = "rest")]
        s.field("export", &self.export);
        #[cfg(feature = "auth")]
        s.field("identity", &self.identity);
        #[cfg(feature = "auth")]
        s.field("session_state", &self.session_state);
        s.field("async_operations", &self.async_operations);
        s.field("egress", &self.egress);
        #[cfg(feature = "cdc-outbound")]
        s.field("cdc_outbound", &self.cdc_outbound);
        #[cfg(feature = "subscription-kafka")]
        s.field("subscription_kafka", &self.subscription_kafka);
        s.finish()
    }
}

/// A single `[storage.<name>]` configuration section.
///
/// Combines the storage *backend* connection settings (mapped to
/// [`fraiseql_storage::config::StorageConfig`] and passed to
/// `fraiseql_storage::create_backend`) with the optional *logical-bucket* access
/// policy (mapped to `fraiseql_storage::config::BucketConfig`). The section name
/// becomes the logical bucket name in the URL path.
///
/// `[sources]` — runtime configuration for the scheduled-ingress source scheduler
/// (#573, requires the `sources` feature).
///
/// The source *definitions* (name, schedule, function, `run_as`) come from the
/// compiled schema; this section is operator-facing runtime tuning. Both fields are
/// overridable by environment variables (env > TOML > default) so production can
/// tune without recompiling:
///
/// - `FRAISEQL_SOURCES_ENABLED` — global on/off, a boolean (`true`/`false`, `1`/`0`, `yes`/`no`,
///   `on`/`off`); any other value refuses boot.
/// - `FRAISEQL_SOURCES_ALLOWED_ENV_VARS` — comma-separated env-var allowlist (#840).
#[cfg(feature = "sources")]
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SourcesConfig {
    /// Global on/off for the source scheduler. Per-source `enabled` in the compiled
    /// schema still applies; this disables the whole scheduler without recompiling.
    /// Default: `true`.
    #[serde(default = "defaults::default_true")]
    pub enabled: bool,

    /// Refused: the hosts a connector may call are `[egress] allowed_domains`, the
    /// list functions share. Held only so the boot can name where the key went
    /// ([`ServerConfig::validate`]) instead of failing on an unknown key.
    #[serde(default, rename = "allowed_domains", skip_serializing)]
    #[schemars(skip)]
    pub(crate) replaced_allowed_domains: Option<toml::Value>,

    /// Environment variables source connectors may read via `fraiseql_env_var`
    /// (#840). Deny-by-default: empty grants no variable. Overridable by
    /// `FRAISEQL_SOURCES_ALLOWED_ENV_VARS` (comma-separated).
    #[serde(default)]
    pub allowed_env_vars: Vec<String>,

    /// Log each firing's trigger payload at debug (default: `false`).
    ///
    /// Off-by-default mirrors the observer `log_payloads` gate. A source's trigger
    /// payload carries only schedule context (the external data the connector fetches
    /// never reaches the poller), so the risk is low — but payload logging stays an
    /// operator opt-in for a uniform PII stance.
    #[serde(default)]
    pub log_payloads: bool,
}

#[cfg(feature = "sources")]
impl Default for SourcesConfig {
    fn default() -> Self {
        Self {
            enabled:                  true,
            replaced_allowed_domains: None,
            allowed_env_vars:         Vec::new(),
            log_payloads:             false,
        }
    }
}

/// The connection fields mirror [`fraiseql_storage::config::StorageConfig`].
///
/// The policy fields (`access`, `max_object_bytes`, `allowed_mime_types`,
/// `serve_inline`) are optional and default to a private, force-download bucket.
#[derive(Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StorageSectionConfig {
    /// Backend type: `"local"`, `"s3"` (and S3-compatible providers `"hetzner"`,
    /// `"scaleway"`, `"ovh"`, `"exoscale"`, `"backblaze"`, `"r2"`), `"gcs"`,
    /// `"azure"`. Non-local backends require the matching Cargo feature
    /// (`aws-s3`, `gcs`, `azure-blob`) to be compiled in.
    pub backend: String,

    /// Filesystem path for the `local` backend.
    #[serde(default)]
    pub path: Option<String>,

    /// Physical bucket name for S3/GCS/Azure backends.
    #[serde(default)]
    pub bucket: Option<String>,

    /// Region for S3-compatible backends.
    #[serde(default)]
    pub region: Option<String>,

    /// Custom endpoint URL for S3-compatible services and cloud emulators.
    #[serde(default)]
    pub endpoint: Option<String>,

    /// GCP project ID for the GCS backend.
    #[serde(default)]
    pub project_id: Option<String>,

    /// Azure storage account name.
    #[serde(default)]
    pub account_name: Option<String>,

    /// Access policy for the logical bucket: `"private"` (default) or
    /// `"public_read"`. An unrecognised value is a startup error.
    #[serde(default)]
    pub access: Option<String>,

    /// Maximum object size in bytes for the logical bucket (None = unlimited,
    /// subject to the route-wide body limit).
    #[serde(default)]
    pub max_object_bytes: Option<u64>,

    /// Allowed MIME types for uploads (None = any). Supports `image/*`-style
    /// wildcards.
    #[serde(default)]
    pub allowed_mime_types: Option<Vec<String>>,

    /// Serve downloads with `Content-Disposition: inline` instead of the default
    /// `attachment`. Active-content types (`text/html`, `image/svg+xml`, …) are
    /// always served as `attachment` regardless of this flag.
    #[serde(default)]
    pub serve_inline: Option<bool>,

    /// Lifetime of a resumable-upload session in seconds (#369; default 24
    /// hours). An expired session answers `410 Gone` and is reaped: staged
    /// bytes are discarded and a reservation the session created is released.
    #[serde(default)]
    pub upload_ttl_secs: Option<u64>,

    /// Per-bucket access policy (#371): a list of permit rules that REPLACES
    /// the coarse `access` mode for this bucket. Every request is denied
    /// unless a rule permits it.
    ///
    /// ```toml
    /// [[storage.docs.policies]]
    /// methods = ["read"]
    /// principal = "role:auditor"
    /// key_prefix = "reports/"
    /// ```
    ///
    /// An unknown method or principal spelling is a startup error, never a
    /// silently-denying rule.
    #[serde(default)]
    pub policies: Option<Vec<PolicyRuleConfig>>,

    /// Named transform presets for the render endpoint (#370), e.g.
    /// `transform_presets = [{ name = "thumb", width = 200, format = "webp" }]`.
    /// Served only when the server is built with the `storage-transforms`
    /// feature; configuring presets without it is a startup error, not a
    /// silently absent endpoint.
    #[serde(default)]
    pub transform_presets: Option<Vec<TransformPresetConfig>>,

    /// Resize mode applied to a render that names none (#973). Defaults to
    /// `contain`, the behaviour the render endpoint shipped with. An unknown
    /// name is a startup error, not a silently different rendering.
    #[serde(default)]
    pub default_resize_mode: Option<String>,

    /// Path to the font file backing text watermarks (#973). Read and parsed
    /// at boot: a missing or unreadable font refuses to start rather than
    /// failing on the first render. Buckets without one refuse
    /// `?watermark_text=` by name.
    #[serde(default)]
    pub watermark_font: Option<String>,

    /// The functions that may mint a download link to this bucket's objects, by name.
    /// A named function's own check decides who gets a link; the bucket's read rule is
    /// not applied to the mint. Unset or empty: every mint is refused.
    ///
    /// ```toml
    /// [storage.reports]
    /// backend = "s3"
    /// bucket = "acme-reports"
    /// link_functions = ["reportDownload"]
    /// link_max_secs = 600
    /// ```
    #[serde(default)]
    pub link_functions: Option<Vec<String>>,

    /// The longest a minted download link may live, in seconds (default 300). A value
    /// above 3600, or 0, is a startup error rather than clamped.
    #[serde(default)]
    pub link_max_secs: Option<u64>,
}

impl std::fmt::Debug for StorageSectionConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut s = f.debug_struct("StorageSectionConfig");
        s.field("backend", &self.backend);
        s.field("path", &self.path);
        s.field("bucket", &self.bucket);
        s.field("region", &self.region);
        s.field("endpoint", &self.endpoint.as_deref().map(fraiseql_guard::redact::Url));
        s.field("project_id", &self.project_id);
        s.field("account_name", &self.account_name);
        s.field("access", &self.access);
        s.field("max_object_bytes", &self.max_object_bytes);
        s.field("allowed_mime_types", &self.allowed_mime_types);
        s.field("serve_inline", &self.serve_inline);
        s.field("upload_ttl_secs", &self.upload_ttl_secs);
        s.field("policies", &self.policies);
        s.field("transform_presets", &self.transform_presets);
        s.field("default_resize_mode", &self.default_resize_mode);
        s.field("watermark_font", &self.watermark_font);
        s.field("link_functions", &self.link_functions);
        s.field("link_max_secs", &self.link_max_secs);
        s.finish()
    }
}

/// One permit rule in a `[[storage.<name>.policies]]` list (#371).
///
/// There is deliberately no `effect` field: rules permit, and denial is the
/// fallthrough. See `fraiseql_storage::policy` for why.
///
/// This *is* `fraiseql_storage::PolicyRuleSpec`, not a config-side copy of its
/// shape. A policy now reaches the runtime through two doors — this section at
/// boot and `PUT /api/v1/admin/storage/{bucket}/policies` at runtime (#974) —
/// and one type means one parse, so the two cannot come to disagree about which
/// policies are valid.
pub type PolicyRuleConfig = fraiseql_storage::PolicyRuleSpec;

/// One named transform preset in a `[storage.<name>]` section (#370).
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TransformPresetConfig {
    /// The preset name used as `?preset=<name>`.
    pub name:        String,
    /// Target width in pixels.
    #[serde(default)]
    pub width:       Option<u32>,
    /// Target height in pixels.
    #[serde(default)]
    pub height:      Option<u32>,
    /// Output format: `webp` | `jpeg` | `png` | `avif`.
    #[serde(default)]
    pub format:      Option<String>,
    /// Encoder quality (1-100) for lossy formats. Refused at boot for `png`
    /// and `webp`, which this server encodes losslessly (#973).
    #[serde(default)]
    pub quality:     Option<u8>,
    /// How the resize fills the box: `contain` (default) | `stretch` | `fit` |
    /// `fill` | `cover-blur` | `cover-mirror` (#973).
    #[serde(default)]
    pub resize_mode: Option<String>,
    /// Where a `fill` keeps its content, or a crop is taken from: a compass
    /// point, `center`, or `smart` (#973).
    #[serde(default)]
    pub gravity:     Option<String>,
}

/// A single `[files.<name>]` configuration section.
///
/// File-upload routes are **not yet wired** into the binary; this type exists so
/// the server can warn rather than silently ignore the section. All fields are
/// optional to keep parsing tolerant.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FileSectionConfig {
    /// Named storage backend this upload route writes to.
    #[serde(default)]
    pub storage: Option<String>,

    /// Maximum upload size (e.g. `"50MB"`).
    #[serde(default)]
    pub max_size: Option<String>,

    /// URL path prefix override.
    #[serde(default)]
    pub path: Option<String>,
}

/// Multi-tenant runtime configuration (`[tenancy]`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TenancyServerConfig {
    /// Per-tenant executor runtime settings (`[tenancy.runtime]`).
    #[serde(default)]
    pub runtime:       TenancyRuntimeConfig,
    /// How often tenant storage quotas are measured (`[tenancy.storage_quota]`, #633).
    #[serde(default)]
    pub storage_quota: TenancyStorageQuotaConfig,
    /// Whether registered tenants and domains are kept across restarts
    /// (`[tenancy.persistence]`, #1637).
    #[serde(default)]
    pub persistence:   TenancyPersistenceConfig,
}

/// `[tenancy.persistence]`: keep registered tenants, their domains and their events in
/// schema `fraiseql_control`, and restore them at boot (#1637).
///
/// A stored tenant names its database through a reference into the server's secrets
/// backend, never a URL: `<secret_ref_prefix>/<key>/primary` for its pool, and
/// `<secret_ref_prefix>/<key>/replica/<n>` for a read replica.
///
/// ```toml
/// [tenancy.persistence]
/// enabled = true
/// secret_ref_prefix = "fraiseql/tenants"
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TenancyPersistenceConfig {
    /// Keep registrations across restarts. Defaults to `false`: tenants live in memory.
    #[serde(default)]
    pub enabled:             bool,
    /// The path under which each tenant's secrets live in the secrets backend. Required
    /// when `enabled`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_ref_prefix:   Option<String>,
    /// Seconds between two attempts to serve a stored tenant that is held because its
    /// database did not answer at boot. Defaults to 30.
    #[serde(default = "default_held_retry_interval_secs")]
    pub retry_interval_secs: u64,
}

const fn default_held_retry_interval_secs() -> u64 {
    30
}

impl Default for TenancyPersistenceConfig {
    fn default() -> Self {
        Self {
            enabled:             false,
            secret_ref_prefix:   None,
            retry_interval_secs: default_held_retry_interval_secs(),
        }
    }
}

/// Tenant storage-quota measurement (`[tenancy.storage_quota]`, #633).
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TenancyStorageQuotaConfig {
    /// Seconds between two measurements of every tenant that has a `max_storage_bytes`.
    /// A tenant over its quota is refused writes from one measurement until a later one
    /// finds it back under. Default 300; `0` is refused.
    #[serde(default = "default_storage_quota_interval_secs")]
    pub interval_secs: u64,
}

const fn default_storage_quota_interval_secs() -> u64 {
    300
}

impl Default for TenancyStorageQuotaConfig {
    fn default() -> Self {
        Self {
            interval_secs: default_storage_quota_interval_secs(),
        }
    }
}

/// Per-tenant executor runtime settings (`[tenancy.runtime]`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TenancyRuntimeConfig {
    /// Mount the multi-tenant executor runtime (registry + admin tenant API +
    /// `X-Tenant-ID` / JWT / Host dispatch). Defaults to `false`.
    #[serde(default)]
    pub enabled: bool,

    /// What an anonymous request is answered when it names no tenant and its host is not
    /// served: no `X-Tenant-ID`, and a `Host` (or HTTP/2 `:authority`) that no tenant's
    /// domain maps and that is not in `default_hosts`, or no host
    /// at all. `"refuse"` (the default) answers `421 Misdirected Request`; `"default"`
    /// serves it from the default tenant. Read only when the runtime is enabled.
    #[serde(default)]
    pub unmapped_host: UnmappedHost,

    /// The hosts the default tenant answers an anonymous request on, such as the apex or
    /// API host. Each is a bare host name, with no scheme, port or path; matching ignores
    /// case, one trailing dot and the request's port.
    #[serde(default)]
    pub default_hosts: Vec<String>,
}

/// What the tenancy runtime answers a request whose host it does not serve
/// (`[tenancy.runtime] unmapped_host`).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum UnmappedHost {
    /// `421 Misdirected Request`: the default tenant is never reached.
    #[default]
    Refuse,
    /// Serve the request from the default tenant.
    Default,
}

impl TenancyRuntimeConfig {
    /// [`default_hosts`](Self::default_hosts), each normalised as a request's host is.
    ///
    /// # Errors
    ///
    /// Names the first entry that is not a bare host name.
    pub fn normalised_default_hosts(&self) -> Result<std::collections::HashSet<String>, String> {
        self.default_hosts
            .iter()
            .map(|entry| {
                crate::tenancy::key::normalise_bare_host(entry).ok_or_else(|| {
                    format!(
                        "[tenancy.runtime] default_hosts: {entry:?} is not a bare host name \
                         (no scheme, port or path)"
                    )
                })
            })
            .collect()
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            schema_path: default_schema_path(),
            validate_sql_sources: false,
            mutation_error_shape_check: fraiseql_core::runtime::MutationErrorShapeCheck::Off,
            mutation_constraint_metadata: fraiseql_core::runtime::ConstraintMetadata::default(),
            database_url: default_database_url(),
            bind_addr: default_bind_addr(),
            #[cfg(feature = "arrow")]
            flight_bind_addr: defaults::default_flight_bind_addr(),
            // #953: fail-closed — Upload is off until an operator names tables.
            #[cfg(feature = "arrow")]
            flight_upload_tables: Vec::new(),
            // Fail-closed: `OptimizedView` serves nothing until an operator names views.
            #[cfg(feature = "arrow")]
            flight_views: Vec::new(),
            cors_enabled: true,
            cors_origins: Vec::new(),
            compression_enabled: false,
            enable_http_query: false, // #508: opt-in; POST/GET unchanged
            tracing_enabled: true,
            otlp_endpoint: None,
            otlp_export_timeout_secs: defaults::default_otlp_timeout_secs(),
            tracing_service_name: defaults::default_service_name(),
            apq_enabled: true,
            cache_enabled: true,
            cache_cross_instance: CacheCrossInstance::Off,
            graphql_path: default_graphql_path(),
            health_path: default_health_path(),
            liveness_path: default_liveness_path(),
            readiness_path: default_readiness_path(),
            introspection_path: default_introspection_path(),
            metrics_path: default_metrics_path(),
            metrics_json_path: default_metrics_json_path(),
            playground_path: default_playground_path(),
            playground_enabled: false, // Disabled by default for security
            playground_tool: PlaygroundTool::default(),
            subscription_path: default_subscription_path(),
            subscriptions_enabled: true,
            metrics_enabled: false, // Disabled by default for security
            metrics_token: None,
            admin_api_enabled: false, // Disabled by default for security
            admin_token: None,
            admin_readonly_token: None,
            introspection_enabled: false, // Disabled by default for security
            introspection_require_auth: true, // Require auth when enabled
            metadata_require_auth: None,  // Required unless set
            schema_export_require_auth: None, // Required unless set
            service_sdl_require_auth: None, // Required unless set
            suggestions_enabled: None,    // The deployment decides
            playground_require_auth: None, // Follows /graphql unless set
            subscription_require_auth: None, // Follows /graphql unless set
            subscription_auth_recheck_secs: default_subscription_auth_recheck_secs(),
            design_api_require_auth: true, // Require auth for design endpoints
            pool_min_size: default_pool_min_size(),
            pool_max_size: default_pool_max_size(),
            pool_timeout_secs: default_pool_timeout(),
            pool_max_streaming_reads: None, // a quarter of pool_max_size (#958)
            vector_hnsw_iterative_scan: HnswIterativeScan::default(),
            vector_ivfflat_iterative_scan: IvfflatIterativeScan::default(),
            vector_hnsw_ef_search: None,
            vector_on_short_result: fraiseql_core::runtime::notices::ShortResultPolicy::Signal,
            enable_graphql_incremental: false, // incremental delivery is opt-in (#387)
            graphql_incremental_batch_size: None, // 100 when incremental delivery is enabled
            read_replica_urls: Vec::new(),     // Primary-only by default
            read_replica_pin_after_write_ms: None, // 5000 ms when replicas are set
            read_replica_max_lag_ms: None,     // No lag-based routing by default (#957)
            read_replica_health_probe_interval_ms: None, // 1000 ms when replicas are set

            auth: None, // No auth by default
            auth_issuer: None,
            #[cfg(feature = "auth-saml")]
            saml: None, // SAML sign-in is opt-in
            scim: None, // Provisioning is opt-in
            application_pool: ApplicationPoolConfig::default(),
            control: ControlServerConfig::default(),
            admin_sql: None,       // The SQL console is opt-in (#962)
            hmac_secret_env: None, // No HMAC secret → unsigned idempotency token
            tls: None,             // TLS disabled by default
            database_tls: None,    /* Database TLS disabled
                                    * by default */
            transaction_retry: None, // One attempt, as without the section
            require_json_content_type: true, // CSRF protection
            max_request_body_bytes: default_max_request_body_bytes(), // 1 MB
            max_header_count: default_max_header_count(), // 100 headers
            max_header_bytes: default_max_header_bytes(), // 32 KiB
            rate_limiting: None,     // Rate limiting uses defaults
            rate_limit_overrides: RateLimitOverrides::default(), // Set from CLI flags / env vars
            #[cfg(feature = "observers")]
            observers: None, // Observers disabled by default
            #[cfg(feature = "sources")]
            sources: None, /* Source scheduler configured from the compiled
                                      * schema by default */
            pool_tuning: None,       // Pool pressure monitoring disabled by default
            admission_control: None, // Admission control disabled by default
            security_contact: None,  // No security.txt by default
            validation: None,        // Use compiled schema defaults
            shutdown_timeout_secs: default_shutdown_timeout_secs(),
            request_timeout_secs: None,
            max_get_query_bytes: defaults::default_max_get_query_bytes(),
            admin_auth_max_failures: defaults::default_admin_auth_max_failures(),
            storage_token: None,
            usage: None,             // Usage persistence disabled by default
            storage: HashMap::new(), // No storage backends wired by default
            files: HashMap::new(),   // No file-upload routes by default
            #[cfg(feature = "inbound")]
            webhooks: HashMap::new(), // No inbound webhook routes by default
            #[cfg(feature = "inbound")]
            inbound_dispatch: InboundDispatchConfig::default(),
            #[cfg(feature = "functions-runtime")]
            function_dispatch: FunctionDispatchConfig::default(),
            #[cfg(feature = "inbound-email")]
            mailbox: HashMap::new(), // No connected mailboxes by default
            #[cfg(feature = "inbound-email")]
            send: crate::inbound::email::SendSettings::default(),
            tenancy: TenancyServerConfig::default(),
            #[cfg(feature = "rest")]
            export: crate::routes::rest::export_config::ExportConfig::default(), /* Multi-tenant runtime off by default */
            #[cfg(feature = "auth")]
            identity: None, // Enriched-identity resolution off by default
            #[cfg(feature = "auth")]
            session_state: None, // Session-state subsystem off by default
            async_operations: None, // Async-operations surface off by default
            egress: EgressConfig::default(),
            // Outbound CDC drains only when [cdc_outbound] is configured (#382).
            #[cfg(feature = "cdc-outbound")]
            cdc_outbound: None,
            // No Kafka producer unless [subscription_kafka] asks for one (#1102).
            #[cfg(feature = "subscription-kafka")]
            subscription_kafka: None,
        }
    }
}
