#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable
//! Config-coverage drift gate for the server runtime surface (#612 item M).
//!
//! The CLI-side twin lives in `fraiseql-cli/tests/config_coverage_manifest_test.rs`
//! and guards the authoring/compiled surface; this one guards `ServerConfig` — the
//! runtime config the server initialises from the compiled schema + env overrides.
//! It walks every leaf of `ServerConfig::default()` and asserts each is owned by a
//! named subsystem in the checked-in [`MANIFEST`]. A new `ServerConfig` field that
//! no subsystem consumes (the #612 defect class, server-side) fails at PR time.
//!
//! Limitation: `serde` omits `Option::None` / `skip_serializing_if`-empty fields
//! from `default()`, so an entirely-absent subtree is not walked here.

use fraiseql_server::server_config::ServerConfig;
use serde_json::Value;

/// Every leaf key-path of `ServerConfig::default()` mapped to its consuming
/// subsystem. `ServerConfig` uses flat `snake_case` keys, so a trailing `*` is a
/// plain-prefix glob (`metrics*` owns `metrics_enabled`, `metrics_path`, …); a
/// bare path is an exact leaf.
const MANIFEST: &[(&str, &str)] = &[
    // ── Bind / transport / TLS ───────────────────────────────────────────────
    ("bind_addr", "server HTTP bind address"),
    ("cors_enabled", "CORS layer toggle"),
    ("cors_origins", "CORS allowed origins"),
    ("compression_enabled", "response compression layer"),
    (
        "enable_http_query",
        "HTTP QUERY method acceptance (#508) — build_graphql_router mounts the \
         queries-only fallback and cors_layer_restricted_with advertises the method",
    ),
    ("require_json_content_type", "request content-type guard"),
    ("tls", "server TLS config (Option — HTTPS listener)"),
    ("database_tls", "database TLS config (Option)"),
    // ── Routes / endpoints ───────────────────────────────────────────────────
    ("graphql_path", "GraphQL route mount path"),
    ("health_path", "health endpoint path"),
    ("readiness_path", "readiness endpoint path"),
    (
        "liveness_path",
        "liveness endpoint path (#1217: mounted by admin_router, never DB-gated)",
    ),
    ("introspection_path", "introspection endpoint path"),
    ("subscription_path", "subscription (WS) route path"),
    (
        "subscription_auth_recheck_secs",
        "mount_subscriptions → SubscriptionState.auth_recheck_interval (#771 mid-stream re-check)",
    ),
    ("playground_path", "GraphQL playground path"),
    ("playground_enabled", "playground toggle"),
    ("playground_tool", "playground UI selection (GraphiQL/…)"),
    ("metrics_json_path", "JSON metrics endpoint path"),
    // ── Feature toggles ──────────────────────────────────────────────────────
    ("apq_enabled", "automatic persisted queries"),
    ("cache_enabled", "query result cache"),
    ("cache_cross_instance", "query result cache: cross-server feed (#1577)"),
    ("subscriptions_enabled", "subscriptions runtime toggle"),
    ("introspection_enabled", "introspection enforcer (#455)"),
    ("introspection_require_auth", "introspection auth gate"),
    ("validate_sql_sources", "compile-time SQL-source validation"),
    (
        "egress.allowed_domains",
        "EgressConfig::resolve in Server::prepare_functions_runtime: the hosts every function \
         and source connector may call",
    ),
    (
        "mutation_error_shape_check",
        "executor_runtime_config → RuntimeConfig.mutation_error_shape_check (#1425 errors[] check)",
    ),
    (
        "mutation_constraint_metadata",
        "executor_runtime_config → RuntimeConfig.constraint_metadata (#1531 constraint entry)",
    ),
    // ── Metrics / tracing ────────────────────────────────────────────────────
    ("metrics*", "server metrics (metrics-exporter-prometheus; enabled/path/token)"),
    ("tracing_enabled", "OTLP tracing toggle"),
    ("tracing_service_name", "OTLP service name"),
    ("otlp_endpoint", "OTLP exporter endpoint (Option)"),
    ("otlp_export_timeout_secs", "OTLP export timeout"),
    // ── Admin API ────────────────────────────────────────────────────────────
    ("admin_api_enabled", "admin API mount toggle"),
    ("admin_token", "admin API bearer token (Option)"),
    ("admin_readonly_token", "admin API read-only token (Option)"),
    ("admin_auth_max_failures", "admin auth brute-force lockout threshold"),
    ("design_api_require_auth", "design API auth gate"),
    // ── Auth backends ────────────────────────────────────────────────────────
    ("auth", "OIDC auth config (fraiseql-core OidcConfig, Option)"),
    (
        "auth_issuer",
        "first-party issuer (#1964): the builder seals its key ring under the key-encryption \
         key, joins it to the OIDC validator and signs every minted session with it",
    ),
    (
        "saml",
        "SAML 2.0 SP config (#381) — Server::from_executor builds SamlAuthState and \
         mount_auth_routes mounts /auth/saml/login + /auth/saml/acs",
    ),
    ("hmac_secret_env", "HMAC secret env var name (Option)"),
    ("identity", "enriched-identity resolver config (Option)"),
    (
        "async_operations*",
        "durable async operations (#391, Option) — Server::build_async_operations builds the \
         store (refusing to boot without a pool / on failed table init), mount_extensions \
         mounts /operations/v1 behind attach_auth, and spawn_async_operation_workers runs the \
         worker pool at the configured cadence",
    ),
    (
        "session_state*",
        "session-state subsystem (#389, Option) — Server::build_session_state constructs the \
         backend (postgres refuses to boot without a pool / on a failed table init) and \
         spawn_session_state_eviction sweeps at evict_interval_secs",
    ),
    // ── Database pool ────────────────────────────────────────────────────────
    ("database_url", "primary database connection URL"),
    (
        "control.*",
        "[control.database]: the control role's pool, opened by \
         server_config::control::open_control_pool (ControlServerConfig)",
    ),
    ("pool_min_size", "DB pool min size"),
    ("pool_max_size", "DB pool max size"),
    ("pool_timeout_secs", "DB pool acquire timeout"),
    (
        "application_pool*",
        "build_server → open_application_pool (#2098): the pool every \
         pool-backed capability except the observer runtime runs against",
    ),
    (
        "transaction_retry",
        "main.rs / fraiseql-cli run → build_server → build_postgres_adapter → \
         PostgresAdapter::with_transaction_retry: run_functions_in_txn runs a mutation's \
         transaction again on 40P01 / 40001 (#1879); the same boot step stamps it onto \
         tenant pools",
    ),
    (
        "inbound_dispatch*",
        "Server::spawn_inbound_dispatch_sweep → InboundDispatchConfig::settings → \
         dispatch_ledger::LedgerSettings: the lease, the sweep interval and the batch \
         (#1175); validated in provision_persistent_schemas",
    ),
    (
        "vector_hnsw_iterative_scan",
        "main.rs / fraiseql-cli run → ServerConfig::vector_scan() → \
         PoolPrewarmConfig.vector_scan → the connection startup packet (#1116)",
    ),
    (
        "vector_hnsw_ef_search",
        "main.rs / fraiseql-cli run → ServerConfig::vector_scan() → \
         PoolPrewarmConfig.vector_scan → the connection startup packet (#1116)",
    ),
    (
        "vector_on_short_result",
        "Server::new → RuntimeConfig.nearest_short_result → the `nearest` settle in \
         query_regular: notice, verify or refuse a short search (#1314)",
    ),
    (
        "vector_ivfflat_iterative_scan",
        "main.rs / fraiseql-cli run → ServerConfig::vector_scan() → \
         PoolPrewarmConfig.vector_scan → the connection startup packet (#1116)",
    ),
    (
        "pool_max_streaming_reads",
        "cap on pool connections a streaming read may hold (#958) — main.rs and \
         fraiseql-cli run → PoolConfig.max_streaming_reads; a quarter of pool_max_size \
         when unset",
    ),
    (
        "enable_graphql_incremental",
        "incremental-delivery toggle for both framings, SSE and multipart/mixed (#387, \
         #958) — build_app_state → AppState.graphql_incremental_enabled, negotiated in \
         graphql_handler/graphql_get_handler",
    ),
    (
        "graphql_incremental_batch_size",
        "@stream continuation batch size (#387; Option, defaults to 100 in \
         ServerConfig::graphql_incremental_batch_size(); inert without enable_graphql_incremental → \
         validate() error)",
    ),
    (
        "read_replica_urls",
        "read replica pool URLs (#407) — lowered by ServerConfig::read_replicas() into \
         PoolPrewarmConfig.read_replicas at both binaries' pool sites",
    ),
    (
        "read_replica_pin_after_write_ms",
        "read-your-writes pin window (#407; Option, defaults to 5000 ms in \
         ServerConfig::read_replicas(); inert without read_replica_urls → validate() error)",
    ),
    (
        "read_replica_max_lag_ms",
        "bounded staleness for replica-served reads (#957; Option, no lag gating when unset; \
         lowered by ServerConfig::read_replicas() into ReadReplicaConfig.max_lag and enforced \
         per acquisition in PostgresAdapter::acquire_read_connection_with_retry; inert without \
         read_replica_urls, and must exceed the probe interval → validate() errors)",
    ),
    (
        "read_replica_health_probe_interval_ms",
        "replica lag/recovery probe cadence (#957; Option, defaults to 1000 ms in \
         ServerConfig::read_replicas(); drives probe_read_replicas, which is what detects a \
         replica promoted out of recovery after boot; inert without read_replica_urls → \
         validate() error)",
    ),
    ("pool_tuning", "pool-pressure monitor config (Option)"),
    // ── Request limits / admission ───────────────────────────────────────────
    ("max_request_body_bytes", "request body size cap"),
    ("max_header_count", "request header count cap"),
    ("max_header_bytes", "request header size cap"),
    ("max_get_query_bytes", "GET query size cap"),
    ("request_timeout_secs", "per-request timeout (Option)"),
    ("shutdown_timeout_secs", "graceful shutdown timeout"),
    ("admission_control", "admission-control / load-shed config (Option)"),
    // ── Optional subsystems ──────────────────────────────────────────────────
    ("rate_limiting", "rate-limit middleware config (Option; #609)"),
    ("observers", "observer runtime config (Option; `observers` feature)"),
    ("cdc_outbound", "outbound CDC drains (Option; #382, `cdc-outbound` feature)"),
    (
        "subscription_kafka",
        "subscription→Kafka mirror, built at boot by crate::subscription_kafka::build_mirror \
         and started on the server's task set (Option; #1102, `subscription-kafka` feature)",
    ),
    ("storage", "object-storage config (Option; #608)"),
    ("storage_token", "storage admin token (Option)"),
    ("files", "file-serving config (Option)"),
    ("usage", "usage-metering config (Option)"),
    // #1628: `[function_dispatch]`, the dispatch ledger's lease and sweep.
    (
        "function_dispatch.lease_secs",
        "how long a recorded dispatch is leased: the after-write writer leases each row it \
         records, and the sweep leases each one it claims (function_dispatch::sweep_executor)",
    ),
    (
        "function_dispatch.sweep_interval_secs",
        "the pause between sweeps (function_dispatch::run_sweeper)",
    ),
    (
        "function_dispatch.batch_size",
        "dispatches one sweep claims at most, per executor (function_dispatch::sweep_executor)",
    ),
    ("tenancy*", "multi-tenant runtime config (tenancy.runtime.enabled)"),
    // #917: `[export]`, whose leaves are read by the REST transport. Before this phase
    // `ExportConfig` was never deserialized anywhere — every consumer built its own
    // `::default()` — so none of these keys reached a running server. Named per leaf
    // rather than with a `*` glob precisely because each one had to be shown to have a
    // consumer; a glob would have re-admitted the whole inert table in one line.
    (
        "export.csv_delimiter",
        "CSV export writer (streaming::csv::handle_csv_get via RestState::export)",
    ),
    (
        "export.csv_include_bom",
        "CSV export writer (streaming::csv::handle_csv_get via RestState::export)",
    ),
    (
        "export.export_formats",
        "export format kill-switch (ExportConfig::serves, checked by refuse_disabled_export \
         on every negotiation path)",
    ),
    (
        "export.xlsx_max_rows",
        "XLSX export row cap (streaming::xlsx::handle_xlsx_get via RestState::export)",
    ),
    (
        "export.xlsx_temp_dir",
        "XLSX temp-file directory (streaming::xlsx builder via RestState::export)",
    ),
    (
        "export.max_concurrent_xlsx",
        "XLSX concurrency semaphore, sized in derive_rest_context",
    ),
    (
        "export.parquet_max_rows",
        "Parquet export row cap (read via RestState::export alongside the other formats)",
    ),
    (
        "validation",
        "schema validation config (Option; fraiseql-core ValidationConfig)",
    ),
    ("schema_path", "compiled schema file path"),
    ("security_contact", "security.txt contact (Option)"),
    // ── Leaves that had real consumers but no manifest entry (#883) ──────────
    // Each was reachable from `serve_with_shutdown`; the gate was red on `dev` for
    // long enough that four remediation phases recorded it as a pre-existing failure
    // rather than a missing row. Naming the consumer is the whole job.
    ("flight_bind_addr", "Arrow Flight gRPC listener (lifecycle.rs, `arrow` feature)"),
    (
        "flight_upload_tables",
        "Arrow Flight `Upload` allow-list — boot.rs → FlightParts → with_upload_tables \
         (#953); empty leaves Upload disabled",
    ),
    (
        "flight_views",
        "Arrow Flight `OptimizedView` registry — boot.rs → FlightParts::into_service, at \
         Flight's start; empty serves no view",
    ),
    ("mailbox", "inbound email IMAP pollers + startup probes (lifecycle.rs)"),
    (
        "send.challenge_suppress_after",
        "delivery-feedback suppression threshold (inbound::email::sink)",
    ),
    ("send.verp_probe_on_start", "VERP startup probe toggle (lifecycle.rs)"),
    ("sources", "scheduled ingress source runtime (#573; lifecycle.rs)"),
    (
        "webhooks",
        "inbound webhook route mounting (lifecycle.rs, routing::add_inbound_routes)",
    ),
];

fn collect_leaves(value: &Value, prefix: &str, out: &mut Vec<String>) {
    match value {
        Value::Object(map) if !map.is_empty() => {
            for (k, v) in map {
                let path = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                collect_leaves(v, &path, out);
            }
        },
        _ => out.push(prefix.to_string()),
    }
}

/// True if `pattern` covers `path`. `foo.*` is a dotted-section prefix; a bare
/// trailing `*` (`metrics*`) is a plain string prefix for flat `snake_case` keys;
/// otherwise an exact match.
fn pattern_covers(pattern: &str, path: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix(".*") {
        path == prefix || path.starts_with(&format!("{prefix}."))
    } else if let Some(prefix) = pattern.strip_suffix('*') {
        path.starts_with(prefix)
    } else {
        pattern == path
    }
}

fn is_covered(path: &str) -> bool {
    MANIFEST.iter().any(|(pattern, _)| pattern_covers(pattern, path))
}

#[test]
fn every_server_config_leaf_has_a_named_consumer() {
    let default_json = serde_json::to_value(ServerConfig::default()).unwrap();
    let mut leaves = Vec::new();
    collect_leaves(&default_json, "", &mut leaves);
    leaves.sort();
    leaves.dedup();

    let uncovered: Vec<&String> = leaves.iter().filter(|p| !is_covered(p)).collect();
    assert!(
        uncovered.is_empty(),
        "ServerConfig has runtime leaves with no named consumer (#612 item M). Add each to \
         MANIFEST in {} naming who consumes it:\n{}",
        file!(),
        uncovered
            .iter()
            .map(|p| format!("    (\"{p}\", \"<consumer>\"),"))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn every_manifest_entry_matches_a_real_leaf() {
    let default_json = serde_json::to_value(ServerConfig::default()).unwrap();
    let mut leaves = Vec::new();
    collect_leaves(&default_json, "", &mut leaves);

    let matches_a_leaf =
        |pattern: &str| -> bool { leaves.iter().any(|l| pattern_covers(pattern, l)) };
    let stale: Vec<&str> =
        MANIFEST.iter().map(|(p, _)| *p).filter(|p| !matches_a_leaf(p)).collect();
    assert!(
        stale.is_empty(),
        "manifest entries no longer match any ServerConfig leaf: {stale:?}"
    );
}

#[test]
fn an_unmanifested_key_is_flagged_as_uncovered() {
    assert!(!is_covered("brand_new_knob"), "a new server config key must be uncovered");
}
