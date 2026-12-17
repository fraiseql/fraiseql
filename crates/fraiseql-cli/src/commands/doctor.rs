//! Doctor command — systematic diagnostic checks for common FraiseQL setup problems.
//!
//! Usage:
//!   fraiseql doctor
//!   fraiseql doctor --config fraiseql.toml --schema schema.compiled.json
//!   fraiseql doctor --json

use std::{net::TcpStream, path::Path, sync::Arc, time::Duration};

use fraiseql_core::{
    db::postgres::PostgresTlsConfig,
    runtime::{Executor, RuntimeConfig},
    schema::{ArgumentDefinition, CompiledSchema, MutationDefinition, QueryDefinition},
    utils::config_diagnostic::{ConfigDiagnostic, DiagnosticCode},
};
use fraiseql_observers::migrations::ENTITY_CHANGE_LOG_CONTRACT;
use serde::{Deserialize, Serialize};

use crate::{
    config::toml_schema::TomlSchema,
    schema::{
        database_validator::{create_introspector, validate_schema_against_database},
        mutation_contract::{ContractReport, Severity, validate_mutation_contract},
        pg_catalog::{
            CaptureFnSecurity, ChangeLogActorStats, ChangeLogRlsStatus, LiveColumn, PgCatalog,
            PlpgsqlCheckOutcome, PublicGrant, SecurityInvokerAudit,
        },
    },
};

// ─── Types ────────────────────────────────────────────────────────────────────

/// Outcome of a single diagnostic check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum CheckStatus {
    /// Check passed.
    Pass,
    /// Check produced a non-fatal warning.
    Warn,
    /// Check failed (fatal).
    Fail,
}

/// A single diagnostic check result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorCheck {
    /// Short display name shown in the report.
    pub name:       &'static str,
    /// Outcome of the check.
    pub status:     CheckStatus,
    /// One-line detail appended after the name.
    pub detail:     String,
    /// Optional actionable hint shown on the next line when status is not Pass.
    pub hint:       Option<String>,
    /// The refused configuration this check failed on, when it failed on one: the
    /// diagnostic `compile` gives for the same file. Only in JSON output.
    #[serde(default, skip_serializing_if = "Option::is_none", skip_deserializing)]
    pub diagnostic: Option<Box<ConfigDiagnostic>>,
}

impl DoctorCheck {
    pub(crate) fn pass(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            name,
            status: CheckStatus::Pass,
            detail: detail.into(),
            hint: None,
            diagnostic: None,
        }
    }

    pub(crate) fn warn(
        name: &'static str,
        detail: impl Into<String>,
        hint: impl Into<String>,
    ) -> Self {
        Self {
            name,
            status: CheckStatus::Warn,
            detail: detail.into(),
            hint: Some(hint.into()),
            diagnostic: None,
        }
    }

    pub(crate) fn fail(
        name: &'static str,
        detail: impl Into<String>,
        hint: impl Into<String>,
    ) -> Self {
        Self {
            name,
            status: CheckStatus::Fail,
            detail: detail.into(),
            hint: Some(hint.into()),
            diagnostic: None,
        }
    }
}

// ─── Individual checks ────────────────────────────────────────────────────────

/// Check that the compiled schema file exists and is readable.
pub fn check_schema_exists(path: &Path) -> DoctorCheck {
    if path.exists() {
        DoctorCheck::pass("Schema file exists", path.display().to_string())
    } else {
        DoctorCheck::fail(
            "Schema file exists",
            format!("not found: {}", path.display()),
            "Run `fraiseql compile` on the schema: `schema.json` from an SDK, or a TOML \
             schema such as `fraiseql.toml`, to generate schema.compiled.json",
        )
    }
}

/// Check that the compiled schema file is valid JSON.
pub fn check_schema_parses(path: &Path) -> DoctorCheck {
    match std::fs::read_to_string(path) {
        Err(e) => DoctorCheck::fail(
            "Schema parses",
            format!("cannot read: {e}"),
            "Check file permissions or run `fraiseql compile`",
        ),
        Ok(content) => match serde_json::from_str::<serde_json::Value>(&content) {
            Err(e) => DoctorCheck::fail(
                "Schema parses",
                format!("JSON parse error: {e}"),
                "Run `fraiseql compile` on the schema (`schema.json` from an SDK, or a TOML \
                 schema) to regenerate it",
            ),
            Ok(schema) => {
                let types = schema.get("types").and_then(|v| v.as_array()).map_or(0, Vec::len);
                let queries = schema.get("queries").and_then(|v| v.as_array()).map_or(0, Vec::len);
                let mutations =
                    schema.get("mutations").and_then(|v| v.as_array()).map_or(0, Vec::len);
                DoctorCheck::pass(
                    "Schema parses",
                    format!("types={types}, queries={queries}, mutations={mutations}"),
                )
            },
        },
    }
}

/// Check that the compiled schema was produced by *this* build (#1304).
///
/// Since #1304 the server refuses any compiled schema its own build did not
/// produce, so this answers the question an operator actually has — would this
/// file boot here? — and a schema that cannot boot is reported as an error, not
/// as advice: `doctor` exits 1 on a failed check and 0 on a warning.
///
/// It read a top-level `version` key until #1320, and nothing has ever written
/// one — the compiled field was `schema_format_version` and is now
/// `fraiseql_version`. So every schema reported "no version field (older
/// schema)" and the remedy named the command that had just produced the file.
/// The three arms were pinned against a hand-written `{"version":1}` fixture no
/// compiler emits, which is how the suite stayed green over a check that never
/// once read a real artifact; the tests now serialize a `CompiledSchema`.
pub fn check_schema_version(path: &Path) -> DoctorCheck {
    const LABEL: &str = "Compiled schema build";

    let Ok(content) = std::fs::read_to_string(path) else {
        return DoctorCheck::warn(
            LABEL,
            "could not read schema file",
            "Ensure schema.compiled.json is readable",
        );
    };
    let Ok(schema) = serde_json::from_str::<serde_json::Value>(&content) else {
        return DoctorCheck::warn(
            LABEL,
            "schema is not valid JSON — build check skipped",
            "Run `fraiseql compile` to regenerate",
        );
    };

    let current = fraiseql_core::schema::CURRENT_FRAISEQL_VERSION;
    let recompile = format!("Recompile it with fraiseql-cli {current}");

    match schema.get("fraiseql_version").and_then(serde_json::Value::as_str) {
        Some(v) if v == current => {
            DoctorCheck::pass(LABEL, format!("fraiseql_version={v} (this build)"))
        },
        Some(v) => DoctorCheck::fail(
            LABEL,
            format!(
                "produced by fraiseql {v}, but this is fraiseql {current} — the server refuses it"
            ),
            recompile,
        ),
        None => DoctorCheck::fail(
            LABEL,
            format!(
                "no fraiseql_version stamp — the server refuses it (this is fraiseql {current})"
            ),
            recompile,
        ),
    }
}

/// Check whether `fraiseql.toml` exists.
pub fn check_toml_exists(path: &Path) -> DoctorCheck {
    if path.exists() {
        DoctorCheck::pass("fraiseql.toml found", path.display().to_string())
    } else {
        DoctorCheck::warn(
            "fraiseql.toml found",
            format!("not found: {} (using defaults)", path.display()),
            "Create fraiseql.toml with `fraiseql init` or provide --config",
        )
    }
}

/// The effective database URL for connectivity checks: `--db-url`, else
/// `--against-db`, else (inside the checks) the `DATABASE_URL` env var.
///
/// `--against-db` is the URL the live passes already connect with, so a run that
/// passes only `--against-db` must not report "DATABASE_URL not set" (#488).
#[must_use]
pub fn effective_db_url<'a>(
    db_url: Option<&'a str>,
    against_db: Option<&'a str>,
) -> Option<&'a str> {
    db_url.or(against_db)
}

/// Load `fraiseql.toml` as the compiler does, in either role: the compile input, or the
/// file read beside an SDK's schema document.
fn load_config(path: &Path) -> anyhow::Result<TomlSchema> {
    TomlSchema::from_file(&path.to_string_lossy())
}

/// Validate the `--config` file: it loads as `fraiseql.toml`, whatever `--schema` is.
/// Only called when the file actually exists.
pub fn check_toml_parses(path: &Path) -> DoctorCheck {
    match load_config(path) {
        Ok(_) => DoctorCheck::pass("TOML syntax valid", ""),
        Err(e) => {
            // Keep only the first line of the error to avoid overwhelming output.
            let first_line = format!("{e:#}");
            let short = first_line.lines().next().unwrap_or("parse error");
            let diagnostic =
                e.chain().find_map(|cause| cause.downcast_ref::<ConfigDiagnostic>()).cloned();
            // A refused spelling is told what to do about it; only a file that is not TOML is
            // told to fix its syntax.
            let hint = diagnostic.as_ref().map_or_else(
                || "Fix TOML syntax in fraiseql.toml and retry".to_owned(),
                refusal_hint,
            );
            let mut check =
                DoctorCheck::fail("TOML syntax valid", format!("parse error: {short}"), hint);
            check.diagnostic = diagnostic.map(Box::new);
            check
        },
    }
}

/// What to do about a refused configuration, by its code.
pub(crate) fn refusal_hint(diagnostic: &ConfigDiagnostic) -> String {
    let spelling = match (diagnostic.table.as_str(), diagnostic.key.as_deref()) {
        (table, None) => format!("`[{table}]`"),
        ("", Some(key)) => format!("`{key}`"),
        (table, Some(key)) => format!("`[{table}] {key}`"),
    };
    let replacement = diagnostic.replacement.as_deref();
    match (diagnostic.code, replacement) {
        (DiagnosticCode::Retired, Some(instead)) => {
            format!("write {instead} instead of {spelling}")
        },
        (DiagnosticCode::Retired | DiagnosticCode::Unread, _) => {
            format!("nothing reads {spelling}; remove it")
        },
        (DiagnosticCode::Unapplied, _) => {
            format!("`fraiseql run` never applied {spelling}; remove it from fraiseql.toml")
        },
        (DiagnosticCode::Misplaced, instead) => match (diagnostic.belongs_in.as_deref(), instead) {
            (Some(file), Some(instead)) => {
                format!("{spelling} belongs in {file}; here, write {instead}")
            },
            (Some(file), None) => format!("{spelling} belongs in {file}"),
            (None, Some(instead)) => format!("write {instead} instead of {spelling}"),
            (None, None) => format!("{spelling} does not belong here; see the detail"),
        },
        (DiagnosticCode::Disagrees, _) => format!(
            "{spelling} is declared in both fraiseql.toml and the schema document, differently; \
             declare it once, in fraiseql.toml"
        ),
        (DiagnosticCode::UnknownKey, Some(instead)) => {
            format!("fraiseql.toml takes no {spelling}; did you mean {instead}?")
        },
        (DiagnosticCode::UnknownKey, None) => {
            format!("fraiseql.toml takes no {spelling}; remove it")
        },
        // `fraiseql run` raises this one, reading the server's file; doctor reads
        // fraiseql.toml alone and does not reach it.
        (DiagnosticCode::SetTwice, _) => {
            format!("{spelling} is set in a second file too; keep one of the two")
        },
        // A schema document's codes, and row isolation's: no configuration refusal carries
        // one.
        (
            DiagnosticCode::DuplicateName
            | DiagnosticCode::UnknownType
            | DiagnosticCode::UnknownField
            | DiagnosticCode::InvalidIdentifier
            | DiagnosticCode::InvalidValue
            | DiagnosticCode::Missing
            | DiagnosticCode::NoSource
            | DiagnosticCode::InjectOrder
            | DiagnosticCode::Retry
            | DiagnosticCode::RunAs
            | DiagnosticCode::SchemaRetired
            | DiagnosticCode::SchemaMisplaced
            | DiagnosticCode::OptionalTenantClaim
            | DiagnosticCode::NothingScoped
            | DiagnosticCode::MissingTenantInject
            | DiagnosticCode::SharedAndScoped
            | DiagnosticCode::UndeclaredTenancy
            | DiagnosticCode::SchemaConflict,
            _,
        ) => format!("{spelling} was refused; see the detail"),
    }
}

/// Check whether `DATABASE_URL` is set in the environment.
pub fn check_database_url_set(explicit: Option<&str>) -> DoctorCheck {
    database_url_set(explicit, std::env::var("DATABASE_URL").ok())
}

/// [`check_database_url_set`], given the environment's `DATABASE_URL` as `from_env`.
pub(crate) fn database_url_set(explicit: Option<&str>, from_env: Option<String>) -> DoctorCheck {
    if explicit.is_some() || from_env.is_some() {
        DoctorCheck::pass("DATABASE_URL set", "")
    } else {
        DoctorCheck::fail(
            "DATABASE_URL set",
            "not set",
            "Set DATABASE_URL=postgres://user:pass@host:port/dbname in your environment",
        )
    }
}

/// Attempt a TCP connection to the database host:port extracted from the URL.
///
/// This does **not** run any SQL — it only validates that a TCP socket can be
/// opened within a 5-second timeout.
pub fn check_db_reachable(db_url_override: Option<&str>) -> DoctorCheck {
    let url_str = match db_url_override
        .map(std::borrow::Cow::Borrowed)
        .or_else(|| std::env::var("DATABASE_URL").ok().map(std::borrow::Cow::Owned))
    {
        Some(u) => u.into_owned(),
        None => {
            return DoctorCheck::fail(
                "DATABASE_URL reachable",
                "DATABASE_URL not set — cannot check connectivity",
                "Set DATABASE_URL first",
            );
        },
    };

    match parse_host_port(&url_str) {
        None => DoctorCheck::warn(
            "DATABASE_URL reachable",
            format!("could not parse host:port from URL: {url_str}"),
            "Ensure DATABASE_URL is a valid postgres:// or mysql:// URL",
        ),
        Some((host, port)) => {
            let addr = format!("{host}:{port}");
            match probe_tcp(&host, port) {
                Ok(()) => DoctorCheck::pass("DATABASE_URL reachable", addr),
                Err(ProbeError::Resolution(e)) => DoctorCheck::fail(
                    "DATABASE_URL reachable",
                    format!("host does not resolve ({addr}): {e}"),
                    format!("Check the hostname in DATABASE_URL — DNS lookup of '{host}' failed"),
                ),
                Err(ProbeError::Connect(e)) => DoctorCheck::fail(
                    "DATABASE_URL reachable",
                    format!("connection refused ({addr}): {e}"),
                    format!(
                        "Check that the database is running: pg_isready -h {host} -p {port}\n\
                         Or set DATABASE_URL=postgres://user:pass@host:port/dbname"
                    ),
                ),
            }
        },
    }
}

/// Why a TCP probe failed: the name never resolved, or every resolved address
/// refused the connection. The two need different operator guidance.
enum ProbeError {
    /// DNS/name resolution failed (or yielded no addresses).
    Resolution(String),
    /// The name resolved but no address accepted a connection.
    Connect(std::io::Error),
}

/// Resolve `host:port` through the system resolver (hostnames, IPv4 and IPv6
/// literals alike) and try a 5-second TCP connect to each resolved address.
///
/// `str::parse::<SocketAddr>` performs **no** name resolution, so the previous
/// implementation dialed a sentinel `0.0.0.0:0` for every hostname-based URL
/// and reported a healthy database as "connection refused" (#819). A sentinel
/// address is never substituted: resolution failure is reported as its own
/// failure mode.
fn probe_tcp(host: &str, port: u16) -> std::result::Result<(), ProbeError> {
    use std::net::ToSocketAddrs;

    let addrs: Vec<std::net::SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| ProbeError::Resolution(e.to_string()))?
        .collect();
    if addrs.is_empty() {
        return Err(ProbeError::Resolution("no addresses returned".to_string()));
    }

    let mut last_err: Option<std::io::Error> = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
            Ok(_) => return Ok(()),
            Err(e) => last_err = Some(e),
        }
    }
    // `addrs` is non-empty, so at least one connect ran and set `last_err`.
    Err(ProbeError::Connect(last_err.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "no address accepted")
    })))
}

/// Check Redis if `REDIS_URL` is set.
pub fn check_redis_reachable() -> DoctorCheck {
    let Ok(url_str) = std::env::var("REDIS_URL") else {
        return DoctorCheck::pass("FRAISEQL_REDIS_URL", "not set (OK: cache disabled)");
    };

    match parse_host_port(&url_str) {
        None => DoctorCheck::warn(
            "FRAISEQL_REDIS_URL",
            format!("could not parse host:port from REDIS_URL: {url_str}"),
            "Ensure REDIS_URL is a valid redis:// URL",
        ),
        Some((host, port)) => {
            let addr = format!("{host}:{port}");
            match probe_tcp(&host, port) {
                Ok(()) => DoctorCheck::pass("FRAISEQL_REDIS_URL", format!("reachable ({addr})")),
                Err(ProbeError::Resolution(e)) => DoctorCheck::fail(
                    "FRAISEQL_REDIS_URL",
                    format!("host does not resolve ({addr}): {e}"),
                    "Check the hostname in REDIS_URL, or unset REDIS_URL to disable caching",
                ),
                Err(ProbeError::Connect(e)) => DoctorCheck::fail(
                    "FRAISEQL_REDIS_URL",
                    format!("set but not reachable ({addr}): {e}"),
                    "Check that Redis is running or unset REDIS_URL to disable caching",
                ),
            }
        },
    }
}

/// Check TLS: if `[server.tls]` is enabled, the cert file must exist.
///
/// A check that could not run, the file unreadable or not loading, is a **warning**, never
/// a pass: `print_text_report` renders a pass as `[✓]`, and a missing certificate aborts
/// server boot.
pub fn check_tls(config_path: &Path) -> DoctorCheck {
    let config = match load_config(config_path) {
        Ok(config) => config,
        Err(e) => {
            return DoctorCheck::warn(
                "TLS certificate",
                format!("{} does not load ({e}): TLS not verified", config_path.display()),
                "Fix the config file (see the config check) so the TLS check can run",
            );
        },
    };
    let tls = &config.server.tls;
    if !tls.enabled {
        return DoctorCheck::pass("TLS certificate", "not configured (OK: TLS disabled)");
    }
    let cert = &tls.cert_file;
    if cert.is_empty() {
        return DoctorCheck::fail(
            "TLS certificate",
            "TLS enabled but cert_file is empty",
            "Set [server.tls] cert_file and key_file in fraiseql.toml",
        );
    }
    if Path::new(cert).exists() {
        DoctorCheck::pass("TLS certificate", format!("found: {cert}"))
    } else {
        DoctorCheck::fail(
            "TLS certificate",
            format!("TLS enabled but cert_file not found: {cert}"),
            "Provide a valid PEM certificate at the configured path",
        )
    }
}

/// Cross-check: warn if caching is enabled without any authorization policy.
///
/// When caching is active but no authorization policies are configured, cached
/// results may be served to unauthenticated users — a potential data-leak.
/// Warns rather than passes when the check cannot run, as [`check_tls`] does.
pub fn check_rls_cache_coherence(config_path: &Path) -> DoctorCheck {
    let config = match load_config(config_path) {
        Ok(config) => config,
        Err(e) => {
            return DoctorCheck::warn(
                "Cache + auth coherence",
                format!("{} does not load ({e}): coherence not verified", config_path.display()),
                "Fix the config file (see the config check) so the cache/auth check can run",
            );
        },
    };
    let caching_enabled = config.caching.enabled;
    // Keyed on the mechanisms that actually gate a cached read: database RLS, and role
    // definitions backing `requires_scope`.
    let has_rls = config.security.rls.enabled;
    let has_roles = !config.security.role_definitions.is_empty();
    let has_auth_policy = has_rls || has_roles;

    match (caching_enabled, has_auth_policy) {
        (false, _) => {
            DoctorCheck::pass("Cache + auth coherence", "cache disabled — no cross-user risk")
        },
        (true, true) => {
            DoctorCheck::pass("Cache + auth coherence", "caching + auth policy both configured")
        },
        (true, false) => DoctorCheck::warn(
            "Cache + auth coherence",
            "caching enabled without authorization policy — cached results may leak across users",
            "Declare [security.rls] enabled = true (with policies in the database), or \
             define [[security.role_definitions]] and mark fields `requires_scope`",
        ),
    }
}

// ─── Helpers ─────────────────────────────────────────────────────────────────

/// Extract (host, port) from a URL like `postgres://user:pass@host:5432/db`.
///
/// Returns `None` if the URL cannot be parsed.
pub(crate) fn parse_host_port(url: &str) -> Option<(String, u16)> {
    // Strip the scheme prefix and credentials; we only need the host:port.
    let after_scheme = url.split("://").nth(1)?;
    // Drop path/query after the first `/` following host:port.
    let host_part = after_scheme.split('/').next()?;
    // Drop user:pass@.
    let host_port = host_part.split('@').next_back()?;

    // Handle IPv6 addresses: [::1]:5432
    if let Some(bracketed) = host_port.strip_prefix('[') {
        let (host, after_bracket) = bracketed.split_once(']')?;
        let host = host.to_string();
        let port = after_bracket.trim_start_matches(':').parse::<u16>().ok()?;
        return Some((host, port));
    }

    let mut parts = host_port.rsplitn(2, ':');
    let port = parts.next()?.parse::<u16>().ok()?;
    let host = parts.next().unwrap_or("localhost").to_string();
    Some((host, port))
}

// ─── Output ───────────────────────────────────────────────────────────────────

/// Print the doctor report in text format to stdout.
pub fn print_text_report(checks: &[DoctorCheck]) {
    println!("\nChecking FraiseQL setup...\n");

    for check in checks {
        let symbol = match check.status {
            CheckStatus::Pass => "✓",
            CheckStatus::Warn => "!",
            CheckStatus::Fail => "✗",
        };
        let detail = if check.detail.is_empty() {
            String::new()
        } else {
            format!("    {}", check.detail)
        };
        println!("  [{symbol}] {:<30}{detail}", check.name);
        if let Some(hint) = &check.hint {
            for line in hint.lines() {
                println!("       → {line}");
            }
        }
    }

    let errors = checks.iter().filter(|c| c.status == CheckStatus::Fail).count();
    let warnings = checks.iter().filter(|c| c.status == CheckStatus::Warn).count();

    println!();
    match (errors, warnings) {
        (0, 0) => println!("All checks passed."),
        (0, w) => println!("Summary: 0 errors, {w} warning(s)"),
        (e, 0) => println!("Summary: {e} error(s), 0 warnings"),
        (e, w) => println!("Summary: {e} error(s), {w} warning(s)"),
    }
}

/// Print the doctor report as JSON to stdout.
pub fn print_json_report(checks: &[DoctorCheck]) {
    let json = serde_json::to_string_pretty(checks).unwrap_or_else(|_| "[]".to_string());
    println!("{json}");
}

// ─── Entry point ──────────────────────────────────────────────────────────────

/// Run all doctor checks and return the list of results.
pub fn run_checks(
    config_path: &Path,
    schema_path: &Path,
    db_url_override: Option<&str>,
) -> Vec<DoctorCheck> {
    let mut checks = Vec::new();

    // Schema checks
    checks.push(check_schema_exists(schema_path));
    if schema_path.exists() {
        checks.push(check_schema_parses(schema_path));
        checks.push(check_schema_version(schema_path));
    }

    // The `--config` file loads as `fraiseql.toml`, the compile input or the file read
    // beside an SDK's schema document.
    checks.push(check_toml_exists(config_path));
    if config_path.exists() {
        checks.push(check_toml_parses(config_path));
    }

    // Environment / connectivity checks
    checks.push(check_database_url_set(db_url_override));
    checks.push(check_db_reachable(db_url_override));
    checks.push(check_redis_reachable());

    // TLS and coherence checks (only meaningful when config is present)
    checks.push(check_tls(config_path));
    checks.push(check_rls_cache_coherence(config_path));

    checks
}

/// Name of the check that reports an unusable `[database] ssl_mode`.
const DATABASE_TLS_NAME: &str = "Database TLS settings";

/// `[database] ssl_mode` from the doctor's config file (#1429), or the default (the URL's
/// own `sslmode` decides) when there is no such file.
///
/// # Errors
///
/// Returns the failed check when the file cannot be read or loaded as `fraiseql.toml`, or
/// names a mode the connector cannot honour. The database checks are then skipped rather
/// than run without the file's `ssl_mode`.
pub(crate) fn database_tls_check(config: &Path) -> Result<PostgresTlsConfig, DoctorCheck> {
    if !config.exists() {
        return Ok(PostgresTlsConfig::default());
    }
    let loaded = load_config(config).map_err(|e| {
        DoctorCheck::fail(
            DATABASE_TLS_NAME,
            format!("failed to load {}: {e:#}", config.display()),
            "The config file does not load as fraiseql.toml (see \"TOML syntax valid\"); \
             database checks were skipped rather than run without its [database] ssl_mode.",
        )
    })?;
    loaded.database.postgres_tls().map_err(|e| {
        DoctorCheck::fail(
            DATABASE_TLS_NAME,
            format!("{e:#}"),
            "Fix [database] ssl_mode in the config file; database checks were skipped.",
        )
    })
}

/// Execute the doctor command.
///
/// Returns `true` if all checks passed (exit 0), `false` if any check failed
/// (exit 1). Warnings do not trigger an exit-1.
/// Execute the doctor command including the optional `--against-db` live-DB
/// passes: the change-log contract drift check (#380), the PL/pgSQL
/// body-resolution pass (#409), and the mutation→function contract drift check
/// (#384).
///
/// Runs the standard checks, then — when `against_db` is set — appends the
/// change-log contract/RLS/grant/capture reports, the internal-call resolution
/// results for `schemas`, and the mutation→function contract drift report.
/// With `server`, appends one check per tenant that server holds, read through its
/// admin API with `admin_token`.
///
/// Returns `true` if all checks passed (exit 0), `false` if any failed (exit 1).
pub async fn run_with_db_checks(run: &DoctorRun<'_>) -> bool {
    let DoctorRun {
        config,
        schema,
        db_url,
        against_db,
        runtime,
        schemas,
        server,
        admin_token,
        json,
    } = *run;
    // Connectivity prefers the explicit URL the run already connected with, so a
    // `--against-db`-only run no longer reports "DATABASE_URL not set" (#488).
    // Precedence: --db-url > --against-db > env (the env fallback lives in the
    // checks themselves, for the no-flag case).
    let mut checks = run_checks(config, schema, effective_db_url(db_url, against_db));
    let wants_database = against_db.is_some() || runtime;
    // `[database] ssl_mode` from the same config the static checks read (#1429). A mode
    // that cannot be honoured stops the database checks rather than falling back to a
    // weaker one.
    let tls = if wants_database {
        match database_tls_check(config) {
            Ok(tls) => Some(tls),
            Err(check) => {
                checks.push(check);
                None
            },
        }
    } else {
        None
    };
    if let (Some(url), Some(tls)) = (against_db, tls.as_ref()) {
        checks.extend(against_db_checks(url, tls, schema, schemas).await);
    }

    // Runtime smoke (#501): actually execute each probeable root operation. Prefers
    // the live `--against-db` URL, falling back to `--db-url`.
    if let (true, Some(tls)) = (runtime, tls.as_ref()) {
        checks.extend(runtime_probe_checks(against_db.or(db_url), tls, schema).await);
    }

    if let Some(server) = server {
        checks.extend(held_tenant_checks(server, admin_token).await);
    }

    if json {
        print_json_report(&checks);
    } else {
        print_text_report(&checks);
    }

    checks.iter().all(|c| c.status != CheckStatus::Fail)
}

/// What one `fraiseql doctor` run checks, from its flags.
#[derive(Debug, Clone, Copy)]
pub struct DoctorRun<'a> {
    /// `fraiseql.toml`.
    pub config:      &'a Path,
    /// `schema.compiled.json`.
    pub schema:      &'a Path,
    /// The database URL for the connectivity check.
    pub db_url:      Option<&'a str>,
    /// The database the live passes run against.
    pub against_db:  Option<&'a str>,
    /// Whether to run the runtime smoke.
    pub runtime:     bool,
    /// The schemas the body-resolution pass scans.
    pub schemas:     &'a [String],
    /// The base URL of a running server whose held tenants are reported.
    pub server:      Option<&'a str>,
    /// The bearer token for `server`'s admin API.
    pub admin_token: Option<&'a str>,
    /// Whether to print JSON.
    pub json:        bool,
}

/// The checks `doctor --against-db` runs against the live database at `url`.
pub async fn against_db_checks(
    url: &str,
    tls: &PostgresTlsConfig,
    schema: &Path,
    schemas: &[String],
) -> Vec<DoctorCheck> {
    let mut checks = Vec::new();
    checks.extend(changelog_contract_checks(url, tls).await);
    checks.extend(changelog_rls_checks(url, tls).await);
    checks.extend(changelog_public_grants_checks(url, tls).await);
    checks.extend(changelog_actor_checks(url, tls).await);
    checks.extend(capture_fn_security_checks(url, tls).await);
    checks.extend(body_resolution_checks(url, tls, schemas).await);
    checks.extend(mutation_contract_checks(url, tls, schema).await);
    checks.extend(view_drift_checks(url, tls, schema).await);
    checks.extend(rls_security_invoker_checks(url, tls, schema).await);
    checks.extend(pagination_index_checks(url, tls, schema).await);
    // A schema that does not parse is reported by the checks above.
    if let Ok(compiled) = std::fs::read_to_string(schema)
        .map_err(|e| e.to_string())
        .and_then(|c| serde_json::from_str::<CompiledSchema>(&c).map_err(|e| e.to_string()))
    {
        checks.extend(localized_index_checks(url, tls, &compiled).await);
        checks.extend(semi_additive_index_checks(url, tls, &compiled).await);
        checks.extend(pg_tviews_health_checks(url, tls, &compiled).await);
        checks.extend(header_variable_policy_checks(url, tls, &compiled).await);
    }
    checks.extend(account_email_checks(url, tls).await);
    checks
}

// ─── Account email spelling ───────────────────────────────────────────────────

const ACCOUNT_EMAIL_NAME: &str = "Account email spelling";

/// Warn for accounts a sign-in by email cannot reach as one.
///
/// Two accounts in one space whose emails differ only in case or surrounding spaces, and
/// accounts whose email is not stored lowercased and trimmed.
///
/// Account linking looks an email up lowercased and trimmed. An account stored otherwise
/// is not found, and the sign-in opens a new one beside it. Names accounts by `user_id`,
/// never by email. No check when the database has no `auth.tb_user`.
pub async fn account_email_checks(db_url: &str, tls: &PostgresTlsConfig) -> Vec<DoctorCheck> {
    let spellings = match PgCatalog::connect(db_url, tls).await {
        Ok(catalog) => catalog.account_email_spellings().await,
        Err(e) => Err(e),
    };
    let spellings = match spellings {
        Ok(Some(spellings)) => spellings,
        Ok(None) => return Vec::new(),
        Err(e) => {
            return vec![DoctorCheck::warn(
                ACCOUNT_EMAIL_NAME,
                format!("could not read auth.tb_user: {e:#}"),
                "Run doctor as a role that reads every row of auth.tb_user (its owner), so \
                 no row policy hides an account from the check.",
            )];
        },
    };
    if spellings.same_address.is_empty() && spellings.not_normalised == 0 {
        return vec![DoctorCheck::pass(
            ACCOUNT_EMAIL_NAME,
            "every account email is stored lowercased and trimmed, and no two accounts in one \
             space share an address",
        )];
    }
    let mut checks: Vec<DoctorCheck> = spellings
        .same_address
        .iter()
        .map(|(tenant, user_ids)| {
            let space = tenant
                .as_ref()
                .map_or_else(|| "platform".to_string(), |t| format!("tenant {t}"));
            DoctorCheck::warn(
                ACCOUNT_EMAIL_NAME,
                format!(
                    "{space}: accounts {} have the same email in different case",
                    user_ids.join(", ")
                ),
                "A sign-in reaches only the account whose email is stored lowercased. Merge \
                 these accounts by hand, then store the survivor's email lowercased.",
            )
        })
        .collect();
    if spellings.not_normalised > 0 {
        checks.push(DoctorCheck::warn(
            ACCOUNT_EMAIL_NAME,
            format!(
                "{} account(s) store an email with capitals or surrounding spaces",
                spellings.not_normalised
            ),
            "A sign-in looks the email up lowercased, does not find these accounts and opens \
             a new one. Provision them again from the IdP (SCIM stores the email \
             lowercased), or run UPDATE auth.tb_user SET email = lower(btrim(email)) once no \
             two accounts share an address.",
        ));
    }
    checks
}

// ─── Header-sourced session variables in RLS policies (#1520) ──────────────────

const HEADER_VARIABLE_POLICY_NAME: &str = "Header variable in RLS";

/// Fail for each row-level security policy that reads a `source = "header"` session
/// variable.
///
/// A header is client-controlled: any caller sends any value, so a policy keyed on one
/// scopes rows by what the client claims. The server refuses to boot on the same policies
/// (`header_session_variables_refusal`), with the same query and the same words. No
/// check when the schema declares no header source.
///
/// Matches the policy's stored expression (see
/// [`header_variables_read_by_policies`](fraiseql_core::schema::header_variables_read_by_policies)):
/// a policy that reads the setting only through a function it calls, or that builds the
/// setting's name from parts, is not seen.
pub async fn header_variable_policy_checks(
    db_url: &str,
    tls: &PostgresTlsConfig,
    schema: &CompiledSchema,
) -> Vec<DoctorCheck> {
    let settings = fraiseql_core::schema::header_sourced_settings(schema);
    if settings.is_empty() {
        return Vec::new();
    }
    let reads = match PgCatalog::connect(db_url, tls).await {
        Ok(catalog) => catalog.policies_reading_settings(&settings).await,
        Err(e) => Err(e),
    };
    match reads {
        Ok(reads) if reads.is_empty() => vec![DoctorCheck::pass(
            HEADER_VARIABLE_POLICY_NAME,
            format!(
                "no RLS policy reads a header-sourced session variable ({})",
                settings.join(", ")
            ),
        )],
        Ok(reads) => reads
            .into_iter()
            .map(|read| {
                DoctorCheck::fail(
                    HEADER_VARIABLE_POLICY_NAME,
                    read.described(),
                    fraiseql_core::schema::HEADER_VARIABLE_POLICY_REMEDY,
                )
            })
            .collect(),
        Err(e) => vec![DoctorCheck::fail(
            HEADER_VARIABLE_POLICY_NAME,
            format!("introspection failed: {e}"),
            "Ensure the connecting role can read pg_policies.",
        )],
    }
}

// ─── Localized field indexes (#1513) ────────────────────────────────────────────

const LOCALIZED_INDEX_NAME: &str = "Localized index";

/// Name each (localized field, allowed locale) whose filter and sort no index serves.
///
/// Judged by plan, not by name: for each pair the key `compile` reports is probed with
/// `enable_seqscan = off`, so an equivalent index the operator created under any name counts.
/// Warnings, never failures: the query is correct either way. A view's pairs are skipped:
/// its index belongs on a base table the schema does not name.
pub async fn localized_index_checks(
    db_url: &str,
    tls: &PostgresTlsConfig,
    schema: &CompiledSchema,
) -> Vec<DoctorCheck> {
    let report = schema.localized_index_report();
    if report.is_empty() {
        return Vec::new();
    }
    let catalog = match crate::schema::pg_catalog::PgCatalog::connect(db_url, tls).await {
        Ok(c) => c,
        Err(e) => {
            return vec![DoctorCheck::fail(
                LOCALIZED_INDEX_NAME,
                format!("cannot connect: {e}"),
                "Pass a reachable postgres:// URL to --against-db",
            )];
        },
    };
    let mut checks = Vec::new();
    let mut indexed = 0_usize;
    for advice in &report {
        let Some(index) = &advice.index else {
            continue;
        };
        let subject = format!(
            "{}.{} [{}] on {}",
            advice.type_name, advice.field, advice.locale, advice.table
        );
        let probe = format!(
            "SELECT 1 FROM {} WHERE {} = ''",
            fraiseql_db::quote_postgres_identifier(&advice.table),
            index.key
        );
        match catalog.plan_reads_an_index(&probe).await {
            Ok(true) => indexed += 1,
            Ok(false) => checks.push(DoctorCheck::warn(
                LOCALIZED_INDEX_NAME,
                format!("{subject}: no index serves a filter or sort on it"),
                index.ddl.clone(),
            )),
            Err(e) => checks.push(DoctorCheck::warn(
                LOCALIZED_INDEX_NAME,
                format!("{subject}: could not plan a probe — {e}"),
                "Check that the table exists and the role can read it",
            )),
        }
    }
    if checks.is_empty() {
        checks.push(DoctorCheck::pass(
            LOCALIZED_INDEX_NAME,
            format!("{indexed} localized (field, locale) pairs are indexed"),
        ));
    }
    checks
}

// ─── pg_tviews physical health (#1392) ────────────────────────────────────────────

const PG_TVIEWS_HEALTH_NAME: &str = "pg_tviews health";

/// Report `tviews.pg_tviews_profile()`'s advice for every TVIEW the schema reads (#1392).
///
/// One warning per piece of advice, a pass when they have none, nothing at all when the
/// schema reads no TVIEW. Warnings, never failures: the reads are correct either way.
pub async fn pg_tviews_health_checks(
    db_url: &str,
    tls: &PostgresTlsConfig,
    schema: &CompiledSchema,
) -> Vec<DoctorCheck> {
    let introspector =
        match crate::commands::compile::build_postgres_introspector(db_url, tls).await {
            Ok(i) => i,
            Err(e) => {
                return vec![DoctorCheck::fail(
                    PG_TVIEWS_HEALTH_NAME,
                    format!("cannot connect: {e}"),
                    "Pass a reachable postgres:// URL to --against-db",
                )];
            },
        };
    let profiles = match introspector.tview_profiles(&schema.read_sources()).await {
        Ok(p) => p,
        Err(e) => {
            return vec![DoctorCheck::warn(
                PG_TVIEWS_HEALTH_NAME,
                format!("could not read pg_tviews_profile(): {e}"),
                "Check that the role can execute tviews.pg_tviews_profile()",
            )];
        },
    };
    if profiles.is_empty() {
        return Vec::new();
    }
    let mut checks: Vec<DoctorCheck> = profiles
        .iter()
        .flat_map(|p| {
            p.warnings.iter().map(move |w| {
                DoctorCheck::warn(
                    PG_TVIEWS_HEALTH_NAME,
                    format!("{}: {w}", p.tview),
                    "See pg_tviews docs/reference/profile.md for the advice",
                )
            })
        })
        .collect();
    if checks.is_empty() {
        checks.push(DoctorCheck::pass(
            PG_TVIEWS_HEALTH_NAME,
            format!("{} TVIEW(s) the schema reads have no pg_tviews advice", profiles.len()),
        ));
    }
    checks
}

// ─── Semi-additive seek index (#1459) ────────────────────────────────────────────

const SEMI_ADDITIVE_INDEX_NAME: &str = "Semi-additive index";

/// Warn for each fact table whose carried-forward measures no index serves.
///
/// An aggregate over a measure reduced by `last` or `first` reads one row per (bucket,
/// entity) cell by a seek on `(entity…, over)`; without an index leading with that key each
/// cell scans the entity's rows. Warnings, never failures: the answer is correct either way.
///
/// Indexes are read from the fact table's base relation when it is a view, else from the
/// table itself.
pub async fn semi_additive_index_checks(
    db_url: &str,
    tls: &PostgresTlsConfig,
    schema: &CompiledSchema,
) -> Vec<DoctorCheck> {
    use crate::commands::semi_additive_index_advice::{advise, has_carried_forward_measure};

    let mut facts: Vec<_> =
        schema.fact_tables.values().filter(|f| has_carried_forward_measure(f)).collect();
    if facts.is_empty() {
        return Vec::new();
    }
    facts.sort_by(|a, b| a.table_name.cmp(&b.table_name));
    let introspector =
        match crate::commands::compile::build_postgres_introspector(db_url, tls).await {
            Ok(i) => i,
            Err(e) => {
                return vec![DoctorCheck::fail(
                    SEMI_ADDITIVE_INDEX_NAME,
                    format!("cannot connect: {e}"),
                    "Pass a reachable postgres:// URL to --against-db",
                )];
            },
        };

    let mut checks = Vec::new();
    for fact in &facts {
        let table = &fact.table_name;
        let relation = match introspector.resolve_base_relations(table).await {
            Ok(bases) => match bases.as_slice() {
                [] => table.clone(),
                [base] => base.clone(),
                _ => {
                    checks.push(DoctorCheck::warn(
                        SEMI_ADDITIVE_INDEX_NAME,
                        format!(
                            "{table}: reads {} relations — cannot attribute its rows to one",
                            bases.len()
                        ),
                        "Index (entity…, over) on the relation holding the rows, by hand",
                    ));
                    continue;
                },
            },
            Err(e) => {
                checks.push(DoctorCheck::warn(
                    SEMI_ADDITIVE_INDEX_NAME,
                    format!("{table}: could not resolve — {e}"),
                    "Check that the relation exists and the role can read the catalog",
                ));
                continue;
            },
        };
        let indexes = match introspector.get_index_definitions(&relation).await {
            Ok(i) => i,
            Err(e) => {
                checks.push(DoctorCheck::warn(
                    SEMI_ADDITIVE_INDEX_NAME,
                    format!("{table}: could not read indexes on '{relation}' — {e}"),
                    "Check that the role can read the catalog",
                ));
                continue;
            },
        };
        for found in advise(fact, &relation, &indexes) {
            checks.push(DoctorCheck::warn(
                SEMI_ADDITIVE_INDEX_NAME,
                format!(
                    "{table}: {} carried forward per ({}) — nothing on '{relation}' leads with \
                     those keys, so every cell scans its entity's rows",
                    found.measures.join(", "),
                    found.key.join(", ")
                ),
                found.ddl,
            ));
        }
    }
    if checks.is_empty() {
        checks.push(DoctorCheck::pass(
            SEMI_ADDITIVE_INDEX_NAME,
            format!("{} fact table(s) with carried-forward measures are indexed", facts.len()),
        ));
    }
    checks
}

// ─── Pagination index advice (#1307) ────────────────────────────────────────────

const PAGINATION_INDEX_NAME: &str = "Pagination index";

/// Report the indexes that would remove a sort from every paginated read.
///
/// Since #1287 a client sort over a non-unique key is tie-broken by the entity
/// identity, and where the sort key is indexed without the tie-break the plan
/// degrades to an incremental sort. The author is the only one who can create the
/// index, and nothing told them. Measured on 200k rows, `ORDER BY status, pk`:
/// separate indexes give `Incremental Sort`, the composite gives `Index Scan`.
///
/// Warnings, never failures: the query is correct either way, and `doctor` exits
/// non-zero only on a failed check — performance advice must not break a pipeline.
///
/// Indexes are read from the view's **base** relation, resolved through
/// `pg_rewrite`: a view carries no indexes of its own, so introspecting the
/// `sql_source` directly could only ever report "no index".
async fn pagination_index_checks(
    db_url: &str,
    tls: &PostgresTlsConfig,
    schema_path: &Path,
) -> Vec<DoctorCheck> {
    use crate::commands::pagination_index_advice::{Advice, advise};

    let schema = match std::fs::read_to_string(schema_path)
        .map_err(|e| format!("cannot read schema: {e}"))
        .and_then(|c| {
            serde_json::from_str::<CompiledSchema>(&c)
                .map_err(|e| format!("schema parse error: {e}"))
        }) {
        Ok(s) => s,
        Err(detail) => {
            return vec![DoctorCheck::warn(
                PAGINATION_INDEX_NAME,
                format!("skipped — {detail}"),
                "Run `fraiseql compile` to produce a valid schema.compiled.json",
            )];
        },
    };

    let introspector =
        match crate::commands::compile::build_postgres_introspector(db_url, tls).await {
            Ok(i) => i,
            Err(e) => {
                return vec![DoctorCheck::fail(
                    PAGINATION_INDEX_NAME,
                    format!("cannot connect: {e}"),
                    "Pass a reachable postgres:// URL to --against-db",
                )];
            },
        };

    let mut checks = Vec::new();
    let mut examined = 0_usize;

    for query in &schema.queries {
        let (Some(view), true) = (query.sql_source.as_deref(), query.pagination_order.is_some())
        else {
            continue;
        };

        let bases = match introspector.resolve_base_relations(view).await {
            Ok(b) => b,
            Err(e) => {
                checks.push(DoctorCheck::warn(
                    PAGINATION_INDEX_NAME,
                    format!("{}: could not resolve '{view}' — {e}", query.name),
                    "Check that the view exists and the role can read the catalog",
                ));
                continue;
            },
        };

        // A join has no single relation to index, and guessing one would produce a
        // `CREATE INDEX` against a table that may not carry the sort key at all.
        let [base] = bases.as_slice() else {
            if bases.len() > 1 {
                checks.push(DoctorCheck::warn(
                    PAGINATION_INDEX_NAME,
                    format!(
                        "{}: '{view}' reads {} relations — cannot attribute the page order to one",
                        query.name,
                        bases.len()
                    ),
                    "Index the relation the ORDER BY resolves against, by hand",
                ));
            }
            continue;
        };

        let indexes = match introspector.get_index_definitions(base).await {
            Ok(i) => i,
            Err(e) => {
                checks.push(DoctorCheck::warn(
                    PAGINATION_INDEX_NAME,
                    format!("{}: could not read indexes on '{base}' — {e}", query.name),
                    "Check that the role can read the catalog",
                ));
                continue;
            },
        };

        examined += 1;
        for found in advise(query, base, &indexes) {
            let detail = match &found.advice {
                Advice::TieBreakUnindexed { tie_break } => format!(
                    "{}: nothing on '{base}' leads with {tie_break}, so every page sorts the whole relation",
                    query.name
                ),
                Advice::MissingComposite {
                    sort_keys,
                    tie_break,
                } => format!(
                    "{}: {} indexed on '{base}' without {tie_break} following — an incremental sort per page",
                    query.name,
                    sort_keys.join(", ")
                ),
            };
            // Every key advised here is a column (the identity is `pk_<type>` or `id`, a sort
            // key a native column, #1569), never `data`: the TVIEW HOT-update cost of an index
            // on `data` (#1392) cannot arise from it.
            checks.push(DoctorCheck::warn(PAGINATION_INDEX_NAME, detail, found.ddl.join(" ")));
        }
    }

    if checks.is_empty() {
        let subject = if examined == 1 {
            "query is"
        } else {
            "queries are"
        };
        checks.push(DoctorCheck::pass(
            PAGINATION_INDEX_NAME,
            format!("{examined} paginated {subject} ordered by an index"),
        ));
    }
    checks
}

// ─── Runtime smoke (#501) ───────────────────────────────────────────────────────

const RUNTIME_NAME: &str = "Runtime smoke";
const RUNTIME_QUERY_LABEL: &str = "Runtime query probe";
const RUNTIME_MUTATION_LABEL: &str = "Runtime mutation probe (dry-run)";

/// Boot the compiled schema in-process and probe each root operation end-to-end.
///
/// For every root query (and every mutation, dry-run / rolled back) that takes no
/// required arguments, a minimal operation is executed against the database; a
/// success becomes a `Pass`, a resolution error a `Fail`. Operations that require
/// arguments cannot be probed automatically (input would have to be fabricated)
/// and are reported as `Warn` (skipped) — `Warn` never fails the overall run.
///
/// Never panics: a missing URL, an unreadable schema, or a connection failure all
/// become a single `Fail` check.
pub async fn runtime_probe_checks(
    db_url: Option<&str>,
    tls: &PostgresTlsConfig,
    schema_path: &Path,
) -> Vec<DoctorCheck> {
    let Some(url) = db_url else {
        return vec![DoctorCheck::fail(
            RUNTIME_NAME,
            "no database URL provided for --runtime",
            "Pass --against-db <postgres-url> (or --db-url) together with --runtime.",
        )];
    };
    if let Err(e) = crate::connection::require_postgres(url) {
        return vec![DoctorCheck::fail(
            RUNTIME_NAME,
            format!("runtime smoke supports PostgreSQL only: {e}"),
            "Pass a postgresql:// URL or a libpq key=value string to --against-db.",
        )];
    }

    let schema = match load_compiled_schema(schema_path) {
        Ok(schema) => schema,
        Err(detail) => {
            return vec![DoctorCheck::fail(
                RUNTIME_NAME,
                detail,
                "Run `fraiseql compile` to (re)generate the compiled schema.",
            )];
        },
    };

    let adapter = match crate::connection::postgres_adapter(url, "the runtime smoke", tls).await {
        Ok(adapter) => Arc::new(adapter),
        Err(e) => {
            return vec![DoctorCheck::fail(
                RUNTIME_NAME,
                format!("cannot connect: {e}"),
                "Pass a reachable postgres:// URL to --against-db.",
            )];
        },
    };

    // dry_run_mutations: mutation probes run inside a rolled-back transaction so a
    // smoke check never commits side effects.
    let config = RuntimeConfig {
        dry_run_mutations: true,
        ..RuntimeConfig::default()
    };
    // Clone for iteration so the borrow is independent of the executor that owns
    // the schema (one-shot CLI; the clone cost is negligible).
    let probe_schema = schema.clone();
    let executor = Executor::with_config(schema, adapter, config);

    let mut checks = Vec::new();
    for query in &probe_schema.queries {
        if let Some(op) = minimal_query_probe(query, &probe_schema) {
            let result = executor.execute(&op, None).await;
            checks.push(probe_outcome(RUNTIME_QUERY_LABEL, &query.name, &result));
        } else {
            checks.push(DoctorCheck::warn(
                RUNTIME_QUERY_LABEL,
                format!("{} skipped — requires arguments", query.name),
                format!("Probe manually: fraiseql query '{{ {}(…) {{ … }} }}'", query.name),
            ));
        }
    }
    for mutation in &probe_schema.mutations {
        if let Some(op) = minimal_mutation_probe(mutation, &probe_schema) {
            let result = executor.execute(&op, None).await;
            checks.push(probe_outcome(RUNTIME_MUTATION_LABEL, &mutation.name, &result));
        } else {
            checks.push(DoctorCheck::warn(
                RUNTIME_MUTATION_LABEL,
                format!("{} skipped — requires arguments", mutation.name),
                format!(
                    "Dry-run manually: fraiseql query --dry-run 'mutation {{ {}(…) {{ … }} }}'",
                    mutation.name
                ),
            ));
        }
    }

    if checks.is_empty() {
        checks.push(DoctorCheck::warn(
            RUNTIME_NAME,
            "no root queries or mutations to probe",
            "Compile a schema that declares queries or mutations.",
        ));
    }
    checks
}

/// Read and parse a compiled schema, mapping any failure to a display string.
fn load_compiled_schema(path: &Path) -> Result<CompiledSchema, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    CompiledSchema::from_json_with_function_operations(&text, false)
        .map_err(|e| format!("cannot parse {}: {e}", path.display()))
}

/// Map a single probe execution result to a doctor check.
fn probe_outcome(
    label: &'static str,
    op_name: &str,
    result: &fraiseql_core::error::Result<serde_json::Value>,
) -> DoctorCheck {
    match result {
        Ok(value) if !crate::commands::query::has_errors(value) => {
            DoctorCheck::pass(label, format!("{op_name} resolves"))
        },
        Ok(value) => DoctorCheck::fail(
            label,
            format!(
                "{op_name}: {}",
                first_error_message(value).unwrap_or_else(|| "resolution error".to_string())
            ),
            "Inspect with `fraiseql query`.",
        ),
        Err(e) => {
            DoctorCheck::fail(label, format!("{op_name}: {e}"), "Inspect with `fraiseql query`.")
        },
    }
}

/// Extract the first GraphQL error message from a response envelope, if any.
fn first_error_message(value: &serde_json::Value) -> Option<String> {
    value
        .get("errors")?
        .as_array()?
        .first()?
        .get("message")?
        .as_str()
        .map(ToString::to_string)
}

/// Whether any declared argument is required (non-null and has no default), in
/// which case the operation cannot be probed without fabricating input.
pub(crate) fn probe_requires_arguments(args: &[ArgumentDefinition]) -> bool {
    args.iter().any(|a| !a.nullable && a.default_value.is_none())
}

/// Build a minimal sub-selection for a composite return type: the first scalar
/// field, falling back to `__typename`. Returns `None` when `type_name` is a leaf
/// (scalar / enum) that needs no sub-selection.
///
/// The three branches mirror `requires_selection_set` in
/// `fraiseql-core`'s `selection_validation` — object, union, unknown — because a
/// probe document this builds is adjudicated by that rule (§ 5.3.3, #1357). They
/// disagreed for exactly one shape: a mutation returning a **union** is absent from
/// `schema.types` (unions live in `schema.unions`), so this emitted a bare
/// `mutation { createUser }` for it, which the engine now refuses. Union payloads
/// are the ordinary shape for a mutation that reports success-or-error (#212,
/// #450/#451, #698), so doctor probed them into a validation failure rather than
/// the write it was checking for.
pub(crate) fn minimal_selection_for_type(
    type_name: &str,
    schema: &CompiledSchema,
) -> Option<String> {
    if let Some(type_def) = schema.types.iter().find(|t| t.name.as_str() == type_name) {
        let field = type_def.fields.iter().find(|f| f.field_type.is_scalar());
        return Some(
            field.map_or_else(|| "__typename".to_string(), |f| f.name.as_str().to_string()),
        );
    }
    // A union has no fields of its own to probe, but `__typename` is valid on every
    // composite selection set and is enough to make the document well-formed.
    if schema.unions.iter().any(|u| u.name.as_str() == type_name) {
        return Some("__typename".to_string());
    }
    // A leaf, or a type the compiled schema does not carry: no sub-selection is the
    // correct document, and the engine passes both for the same reason.
    None
}

/// Build a minimal probe document for a root query, or `None` if it requires args.
pub(crate) fn minimal_query_probe(
    query: &QueryDefinition,
    schema: &CompiledSchema,
) -> Option<String> {
    if probe_requires_arguments(&query.arguments) {
        return None;
    }
    Some(match minimal_selection_for_type(&query.return_type, schema) {
        Some(sel) => format!("{{ {} {{ {sel} }} }}", query.name),
        None => format!("{{ {} }}", query.name),
    })
}

/// Build a minimal probe document for a root mutation, or `None` if it requires args.
pub(crate) fn minimal_mutation_probe(
    mutation: &MutationDefinition,
    schema: &CompiledSchema,
) -> Option<String> {
    if probe_requires_arguments(&mutation.arguments) {
        return None;
    }
    Some(match minimal_selection_for_type(&mutation.return_type, schema) {
        Some(sel) => format!("mutation {{ {} {{ {sel} }} }}", mutation.name),
        None => format!("mutation {{ {} }}", mutation.name),
    })
}

/// Run the PL/pgSQL body-resolution pass and map its outcome to doctor checks.
///
/// Never panics: connection or analysis failures become `Fail` checks, an
/// absent `plpgsql_check` extension becomes a `Warn` (skipped), and each
/// unresolved internal call becomes its own `Fail`.
async fn body_resolution_checks(
    db_url: &str,
    tls: &PostgresTlsConfig,
    schemas: &[String],
) -> Vec<DoctorCheck> {
    const NAME: &str = "PL/pgSQL body resolution";

    let catalog = match PgCatalog::connect(db_url, tls).await {
        Ok(c) => c,
        Err(e) => {
            return vec![DoctorCheck::fail(
                NAME,
                format!("cannot connect: {e}"),
                "Pass a reachable postgres:// URL to --against-db",
            )];
        },
    };

    match catalog.plpgsql_check_unresolved_calls(schemas).await {
        Err(e) => vec![DoctorCheck::fail(
            NAME,
            format!("pass failed: {e}"),
            "Ensure the connecting role may CREATE EXTENSION plpgsql_check",
        )],
        Ok(PlpgsqlCheckOutcome::Unavailable) => vec![DoctorCheck::warn(
            NAME,
            "plpgsql_check not installed — skipped",
            "Install the plpgsql_check extension to enable internal-call checking",
        )],
        Ok(PlpgsqlCheckOutcome::Ran { errors }) if errors.is_empty() => vec![DoctorCheck::pass(
            NAME,
            format!("all internal calls resolve in {}", schemas.join(", ")),
        )],
        Ok(PlpgsqlCheckOutcome::Ran { errors }) => errors
            .iter()
            .map(|e| {
                let location = e.lineno.map_or_else(String::new, |l| format!(" (line {l})"));
                DoctorCheck::fail(
                    NAME,
                    format!("{}{location}: {}", e.caller, e.message),
                    "A migration changed a function signature — update its internal callers",
                )
            })
            .collect(),
    }
}

const MUTATION_CONTRACT_NAME: &str = "Mutation→function contract";

/// Convert a mutation-contract [`ContractReport`] into doctor checks (#384).
///
/// A clean report (no violations) yields a single `Pass` summarising how many
/// DB-backed mutations resolved. Otherwise each violation becomes its own
/// `Fail`/`Warn` naming the mutation and its `sql_source`, so a declared
/// mutation with a missing or mismatched backing function — the most common
/// "failed to prepare" root cause — is surfaced at check time, not first call.
///
/// Pure (no I/O) so it is unit-tested without a database.
pub(crate) fn mutation_contract_drift(report: &ContractReport) -> Vec<DoctorCheck> {
    if report.mutations.is_empty() {
        return vec![DoctorCheck::pass(
            MUTATION_CONTRACT_NAME,
            format!(
                "all {} DB-backed mutation(s) resolve to a matching function ({} skipped)",
                report.checked, report.skipped
            ),
        )];
    }
    report
        .mutations
        .iter()
        .flat_map(|m| {
            m.violations.iter().map(move |v| {
                let detail = format!("{} (sql_source: {}): {v}", m.mutation, m.sql_source);
                match v.severity() {
                    Severity::Error => DoctorCheck::fail(
                        MUTATION_CONTRACT_NAME,
                        detail,
                        "Declared mutation does not match its backing function — create or fix \
                         the function, or correct the schema",
                    ),
                    Severity::Warn => DoctorCheck::warn(
                        MUTATION_CONTRACT_NAME,
                        detail,
                        "The backing function differs from the declaration (non-fatal)",
                    ),
                }
            })
        })
        .collect()
}

/// Run the mutation→function contract drift check against a live database (#384).
///
/// Loads the compiled schema, then for every DB-backed mutation verifies its
/// `sql_source` resolves to exactly one function whose argument arity/shape and
/// `mutation_response` return columns match what the runtime will send and
/// decode — the same static check as `fraiseql validate --against-db`, surfaced
/// in `doctor` so it is the single drift report.
///
/// Never panics: a schema-load, connection, or catalog failure becomes a single
/// check rather than aborting the doctor run.
async fn mutation_contract_checks(
    db_url: &str,
    tls: &PostgresTlsConfig,
    schema_path: &Path,
) -> Vec<DoctorCheck> {
    let schema = match std::fs::read_to_string(schema_path)
        .map_err(|e| format!("cannot read schema: {e}"))
        .and_then(|c| {
            serde_json::from_str::<CompiledSchema>(&c)
                .map_err(|e| format!("schema parse error: {e}"))
        }) {
        Ok(s) => s,
        Err(detail) => {
            return vec![DoctorCheck::warn(
                MUTATION_CONTRACT_NAME,
                format!("skipped — {detail}"),
                "Run `fraiseql compile` to produce a valid schema.compiled.json",
            )];
        },
    };

    let catalog = match PgCatalog::connect(db_url, tls).await {
        Ok(c) => c,
        Err(e) => {
            return vec![DoctorCheck::fail(
                MUTATION_CONTRACT_NAME,
                format!("cannot connect: {e}"),
                "Pass a reachable postgres:// URL to --against-db",
            )];
        },
    };

    match validate_mutation_contract(&schema, &catalog).await {
        Ok(report) => mutation_contract_drift(&report),
        Err(e) => vec![DoctorCheck::fail(
            MUTATION_CONTRACT_NAME,
            format!("contract check failed: {e}"),
            "Ensure the connecting role can read pg_catalog for the function schema",
        )],
    }
}

const VIEW_DRIFT_NAME: &str = "View drift";

/// Run the view-composition linter against a live database (#384: L1
/// `sql_source` relation existence, L2 column shape, L3 JSONB key sampling).
///
/// The same pass `compile --database` runs, surfaced as structured checks so
/// CI can consume the report via `--json`: an error-severity finding becomes a
/// `Fail`, a warn-severity finding a `Warn`, a clean report a single `Pass`.
/// A connection or introspection failure becomes a single `Fail` check (never
/// panics).
async fn view_drift_checks(
    db_url: &str,
    tls: &PostgresTlsConfig,
    schema_path: &Path,
) -> Vec<DoctorCheck> {
    let schema = match std::fs::read_to_string(schema_path)
        .map_err(|e| format!("cannot read schema: {e}"))
        .and_then(|c| {
            serde_json::from_str::<CompiledSchema>(&c)
                .map_err(|e| format!("schema parse error: {e}"))
        }) {
        Ok(s) => s,
        Err(detail) => {
            return vec![DoctorCheck::warn(
                VIEW_DRIFT_NAME,
                format!("skipped — {detail}"),
                "Run `fraiseql compile` to produce a valid schema.compiled.json",
            )];
        },
    };

    let introspector = match create_introspector(db_url, tls).await {
        Ok(i) => i,
        Err(e) => {
            return vec![DoctorCheck::fail(
                VIEW_DRIFT_NAME,
                format!("cannot connect: {e}"),
                "Pass a reachable postgres:// URL to --against-db",
            )];
        },
    };

    match validate_schema_against_database(&schema, &introspector).await {
        Ok(report) if report.warnings.is_empty() => {
            vec![DoctorCheck::pass(
                VIEW_DRIFT_NAME,
                "no schema↔database drift found",
            )]
        },
        Ok(report) => report
            .warnings
            .iter()
            .map(|w| match w.severity() {
                Severity::Error => DoctorCheck::fail(
                    VIEW_DRIFT_NAME,
                    w.to_string(),
                    "Fix the declaration or the database object it names",
                ),
                Severity::Warn => DoctorCheck::warn(
                    VIEW_DRIFT_NAME,
                    w.to_string(),
                    "Advisory — see `compile --database` for the same finding at build time",
                ),
            })
            .collect(),
        Err(e) => vec![DoctorCheck::fail(
            VIEW_DRIFT_NAME,
            format!("view-drift check failed: {e}"),
            "Ensure the connecting role can read the relation catalogs",
        )],
    }
}

const CHANGELOG_CONTRACT_NAME: &str = "Change-log contract";

/// Run the change-log contract drift check against a live database (#380).
///
/// Connects, reads `core.tb_entity_change_log` from `information_schema.columns`,
/// and classifies the drift via [`changelog_contract_drift`]. A connection or
/// introspection failure becomes a single `Fail` check (never panics).
async fn changelog_contract_checks(db_url: &str, tls: &PostgresTlsConfig) -> Vec<DoctorCheck> {
    let catalog = match PgCatalog::connect(db_url, tls).await {
        Ok(c) => c,
        Err(e) => {
            return vec![DoctorCheck::fail(
                CHANGELOG_CONTRACT_NAME,
                format!("cannot connect: {e}"),
                "Pass a reachable postgres:// URL to --against-db",
            )];
        },
    };

    match catalog.table_columns("core", "tb_entity_change_log").await {
        Ok(live) => changelog_contract_drift(&live),
        Err(e) => vec![DoctorCheck::fail(
            CHANGELOG_CONTRACT_NAME,
            format!("introspection failed: {e}"),
            "Ensure the connecting role can read information_schema for the core schema",
        )],
    }
}

const CHANGELOG_RLS_NAME: &str = "Change-log RLS";

/// Run the change-log RLS posture check against a live database (#437 F6 / #443).
///
/// Connects, reads whether RLS is enabled on `core.tb_entity_change_log` and
/// whether the connecting role can read it, and classifies via
/// [`changelog_rls_check`]. A connection or introspection failure becomes a single
/// `Fail` check (never panics).
async fn changelog_rls_checks(db_url: &str, tls: &PostgresTlsConfig) -> Vec<DoctorCheck> {
    let catalog = match PgCatalog::connect(db_url, tls).await {
        Ok(c) => c,
        Err(e) => {
            return vec![DoctorCheck::fail(
                CHANGELOG_RLS_NAME,
                format!("cannot connect: {e}"),
                "Pass a reachable postgres:// URL to --against-db",
            )];
        },
    };

    match catalog.change_log_rls_status().await {
        Ok(status) => vec![changelog_rls_check(status.as_ref())],
        Err(e) => vec![DoctorCheck::fail(
            CHANGELOG_RLS_NAME,
            format!("introspection failed: {e}"),
            "Ensure the connecting role can read pg_class and pg_roles",
        )],
    }
}

/// Classify the change-log RLS posture into a doctor check.
///
/// Pure — no database access — so the matrix is unit-tested without a connection.
/// The high-value case is the **silent-empty footgun**: RLS is enabled but the
/// connecting role neither owns the table nor has `BYPASSRLS`, so the change-log
/// poller, the NATS bridges, and the admin change-log query read **zero** rows
/// without any error. That is a `Warn`. An absent table or RLS-disabled posture is
/// an informational `Pass` (single-tenant deployments, or RLS not turned on), naming the
/// command that turns it on.
pub(crate) fn changelog_rls_check(status: Option<&ChangeLogRlsStatus>) -> DoctorCheck {
    let Some(s) = status else {
        return DoctorCheck::pass(
            CHANGELOG_RLS_NAME,
            "core.tb_entity_change_log not present — skipped",
        );
    };
    if !s.rls_enabled {
        return DoctorCheck::pass(
            CHANGELOG_RLS_NAME,
            "Row-Level Security is not enabled on core.tb_entity_change_log (single-tenant, or not \
             turned on). `fraiseql setup --change-log-rls` turns it on, so a role reads only its \
             own tenant's rows.",
        );
    }
    if s.can_bypass || s.is_owner {
        let how = if s.is_owner {
            "owns the table"
        } else {
            "has BYPASSRLS"
        };
        return DoctorCheck::pass(
            CHANGELOG_RLS_NAME,
            format!(
                "RLS enabled; the connecting role '{}' {how} — change-log consumers read all tenants.",
                s.role_name
            ),
        );
    }
    DoctorCheck::warn(
        CHANGELOG_RLS_NAME,
        format!(
            "RLS is enabled on core.tb_entity_change_log but the connecting role '{}' is neither \
             the table owner nor BYPASSRLS — the change-log poller, the NATS bridges, and the admin \
             change-log query will silently read ZERO rows.",
            s.role_name
        ),
        "Grant BYPASSRLS to this role (ALTER ROLE … BYPASSRLS) or connect the change-log consumers \
         as the table owner.",
    )
}

const CHANGELOG_ACTOR_NAME: &str = "Change-log actor attribution";

/// Run the change-log actor-attribution check against a live database (#390).
///
/// Connects, reads how the live `core.tb_entity_change_log` rows are attributed
/// (NULL / out-of-contract `actor_type` values, CHECK constraint presence), and
/// classifies via [`changelog_actor_check`]. A connection or introspection
/// failure becomes a single `Fail` check (never panics).
async fn changelog_actor_checks(db_url: &str, tls: &PostgresTlsConfig) -> Vec<DoctorCheck> {
    let catalog = match PgCatalog::connect(db_url, tls).await {
        Ok(c) => c,
        Err(e) => {
            return vec![DoctorCheck::fail(
                CHANGELOG_ACTOR_NAME,
                format!("cannot connect: {e}"),
                "Pass a reachable postgres:// URL to --against-db",
            )];
        },
    };

    let tokens: Vec<String> = fraiseql_core::security::ActorType::ALL
        .iter()
        .map(|a| a.as_str().to_string())
        .collect();
    match catalog.change_log_actor_stats(&tokens).await {
        Ok(stats) => changelog_actor_check(stats.as_ref()),
        Err(e) => vec![DoctorCheck::fail(
            CHANGELOG_ACTOR_NAME,
            format!("introspection failed: {e}"),
            "Ensure the connecting role can read core.tb_entity_change_log and pg_constraint",
        )],
    }
}

/// Classify the change-log actor-attribution posture into doctor checks (#390).
///
/// Pure — no database access — so the matrix is unit-tested without a connection.
/// Severity model:
/// - **out-of-contract `actor_type` values → `Fail`**: only a rogue writer (or a pre-constraint
///   one) can produce them, and every downstream per-actor forensic query silently mis-buckets
///   those rows;
/// - **missing CHECK constraint → `Warn`**: the domain is enforced only by application-layer
///   discipline until migration 08 is (re-)applied;
/// - **NULL `actor_type` rows → `Warn`**: pre-actor-model rows or writes made without an
///   authenticated security context — the actor model cannot attribute them retroactively;
/// - otherwise → `Pass`.
pub(crate) fn changelog_actor_check(stats: Option<&ChangeLogActorStats>) -> Vec<DoctorCheck> {
    let Some(s) = stats else {
        return vec![DoctorCheck::pass(
            CHANGELOG_ACTOR_NAME,
            "core.tb_entity_change_log not present — skipped",
        )];
    };

    let mut checks = Vec::new();

    if s.unknown_values.is_empty() {
        if !s.constraint_installed {
            checks.push(DoctorCheck::warn(
                CHANGELOG_ACTOR_NAME,
                "chk_entity_change_log_actor_type is not installed — an arbitrary string can \
                 reach actor_type",
                "Re-apply migration 08 (08_create_entity_change_log_contract.sql) or re-run \
                 `fraiseql setup`",
            ));
        }
    } else {
        checks.push(DoctorCheck::fail(
            CHANGELOG_ACTOR_NAME,
            format!(
                "out-of-contract actor_type values in core.tb_entity_change_log: {} — a rogue \
                 or pre-constraint writer{}",
                s.unknown_values.join(", "),
                if s.constraint_installed {
                    " (the CHECK constraint now blocks new ones)"
                } else {
                    "; chk_entity_change_log_actor_type is also missing, so new ones are NOT \
                     blocked"
                }
            ),
            "Identify the writer; valid tokens are human_user, service_account, ai_agent, \
             system_job. Re-apply migration 08 if the constraint is missing",
        ));
    }

    if s.null_rows > 0 {
        checks.push(DoctorCheck::warn(
            CHANGELOG_ACTOR_NAME,
            format!(
                "{} change-log row(s) carry no actor attribution (actor_type IS NULL) — \
                 pre-actor-model rows, or writes made without an authenticated security context",
                s.null_rows
            ),
            "New writes through the mutation runner are stamped from the SecurityContext; \
             unauthenticated deployments record NULL. Enable authentication to attribute every \
             action",
        ));
    }

    if checks.is_empty() {
        checks.push(DoctorCheck::pass(
            CHANGELOG_ACTOR_NAME,
            "every change-log row carries a canonical actor_type and the domain CHECK \
             constraint is installed",
        ));
    }
    checks
}

const CHANGELOG_PUBLIC_GRANTS_NAME: &str = "Change-log PUBLIC grants";

/// Run the change-log PUBLIC-grants check against a live database (#443).
///
/// Connects, reads which privileges `PUBLIC` holds on the change-log table and its
/// two views, and classifies via [`changelog_public_grants_check`]. A connection
/// or introspection failure becomes a single `Fail` check (never panics).
async fn changelog_public_grants_checks(db_url: &str, tls: &PostgresTlsConfig) -> Vec<DoctorCheck> {
    let catalog = match PgCatalog::connect(db_url, tls).await {
        Ok(c) => c,
        Err(e) => {
            return vec![DoctorCheck::fail(
                CHANGELOG_PUBLIC_GRANTS_NAME,
                format!("cannot connect: {e}"),
                "Pass a reachable postgres:// URL to --against-db",
            )];
        },
    };

    match catalog.change_log_public_grants().await {
        Ok(grants) => vec![changelog_public_grants_check(&grants)],
        Err(e) => vec![DoctorCheck::fail(
            CHANGELOG_PUBLIC_GRANTS_NAME,
            format!("introspection failed: {e}"),
            "Ensure the connecting role can read pg_class.relacl for the core schema",
        )],
    }
}

/// Classify the PUBLIC-grants posture of the change-log relations into a doctor
/// check (#443).
///
/// Pure — no database access — so the matrix is unit-tested without a connection.
/// `REVOKE ALL … FROM PUBLIC` (migration 12) keeps the change-log — every tenant's
/// before/after payload — off the world-readable `PUBLIC` pseudo-role, making
/// explicit grants the primary control and RLS defence-in-depth. A relation that
/// still grants any privilege to PUBLIC is the **world-readable footgun** → `Warn`.
/// An empty input (none of the three relations present) is an informational `Pass`
/// (single-tenant or pre-migration deployments).
pub(crate) fn changelog_public_grants_check(grants: &[PublicGrant]) -> DoctorCheck {
    if grants.is_empty() {
        return DoctorCheck::pass(
            CHANGELOG_PUBLIC_GRANTS_NAME,
            "change-log table/views not present — skipped",
        );
    }

    let exposed: Vec<String> = grants
        .iter()
        .filter(|g| !g.privileges.is_empty())
        .map(|g| {
            // array_agg order is unspecified; sort so the message is deterministic.
            let mut privs = g.privileges.clone();
            privs.sort();
            format!("core.{} ({})", g.relname, privs.join(", "))
        })
        .collect();

    if exposed.is_empty() {
        return DoctorCheck::pass(
            CHANGELOG_PUBLIC_GRANTS_NAME,
            "no PUBLIC privileges on the change-log table or views (least-privilege baseline \
             intact)",
        );
    }

    DoctorCheck::warn(
        CHANGELOG_PUBLIC_GRANTS_NAME,
        format!(
            "PUBLIC can still access the change-log — every tenant's before/after payload is \
             world-readable: {}",
            exposed.join("; ")
        ),
        "REVOKE ALL ON <relation> FROM PUBLIC (or run `fraiseql setup --change-log-rls`) so \
         only explicitly granted roles read the change-log.",
    )
}

const SECURITY_INVOKER_NAME: &str = "RLS view security_invoker";

/// Warn when any `sql_source` view lacks `security_invoker` while the database uses
/// RLS. A default view runs as the view owner and BYPASSES the caller's RLS, so
/// ordinary reads — and cascades assembled from that view — silently leak
/// cross-tenant rows. Turns that silent leak class into a diagnosable one.
///
/// A connection or introspection failure becomes a single `Fail` (never panics).
async fn rls_security_invoker_checks(
    db_url: &str,
    tls: &PostgresTlsConfig,
    schema_path: &Path,
) -> Vec<DoctorCheck> {
    let schema = match load_compiled_schema(schema_path) {
        Ok(s) => s,
        Err(e) => {
            return vec![DoctorCheck::fail(
                SECURITY_INVOKER_NAME,
                format!("cannot load compiled schema: {e}"),
                "Compile the schema before running --against-db.",
            )];
        },
    };
    // Distinct bare view names backing entity types (strip any schema qualifier).
    let mut views: Vec<String> = schema
        .types
        .iter()
        .map(|t| t.sql_source.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.rsplit('.').next().unwrap_or(s).to_string())
        .collect();
    views.sort();
    views.dedup();
    if views.is_empty() {
        return vec![DoctorCheck::pass(
            SECURITY_INVOKER_NAME,
            "no sql_source views to audit",
        )];
    }

    let catalog = match PgCatalog::connect(db_url, tls).await {
        Ok(c) => c,
        Err(e) => {
            return vec![DoctorCheck::fail(
                SECURITY_INVOKER_NAME,
                format!("cannot connect: {e}"),
                "Pass a reachable postgres:// URL to --against-db.",
            )];
        },
    };
    match catalog.security_invoker_audit(&views).await {
        Ok(audit) => vec![security_invoker_check(&audit)],
        Err(e) => vec![DoctorCheck::fail(
            SECURITY_INVOKER_NAME,
            format!("introspection failed: {e}"),
            "Ensure the connecting role can read pg_class and pg_policies.",
        )],
    }
}

/// Classify a [`SecurityInvokerAudit`] into a doctor check.
pub(crate) fn security_invoker_check(audit: &SecurityInvokerAudit) -> DoctorCheck {
    if !audit.rls_in_use {
        return DoctorCheck::pass(
            SECURITY_INVOKER_NAME,
            "No RLS policies in the database — security_invoker views are not required for \
             row isolation.",
        );
    }
    if audit.views_without_invoker.is_empty() {
        return DoctorCheck::pass(
            SECURITY_INVOKER_NAME,
            "RLS is in use and every sql_source view is security_invoker — base-table RLS is \
             honoured on reads and in cascades.",
        );
    }
    DoctorCheck::warn(
        SECURITY_INVOKER_NAME,
        format!(
            "RLS is in use, but these sql_source views are NOT security_invoker, so they run as \
             the view owner and BYPASS the caller's RLS — a cross-tenant leak on ordinary reads \
             AND in cascades: {}",
            audit.views_without_invoker.join(", ")
        ),
        "Recreate each as `CREATE VIEW <v> WITH (security_invoker = true) AS …` (or \
         `ALTER VIEW <v> SET (security_invoker = true)`).",
    )
}

const CAPTURE_FN_SECURITY_NAME: &str = "Change-log capture function";

/// Run the capture-function security check against a live database (#443 /
/// #437 F6).
///
/// Connects, reads whether `core.fn_entity_change_log_capture()` is
/// `SECURITY DEFINER` with a pinned `search_path`, and classifies via
/// [`capture_fn_security_check`]. A connection or introspection failure becomes a
/// single `Fail` check (never panics).
async fn capture_fn_security_checks(db_url: &str, tls: &PostgresTlsConfig) -> Vec<DoctorCheck> {
    let catalog = match PgCatalog::connect(db_url, tls).await {
        Ok(c) => c,
        Err(e) => {
            return vec![DoctorCheck::fail(
                CAPTURE_FN_SECURITY_NAME,
                format!("cannot connect: {e}"),
                "Pass a reachable postgres:// URL to --against-db",
            )];
        },
    };

    match catalog.capture_fn_security().await {
        Ok(status) => vec![capture_fn_security_check(status.as_ref())],
        Err(e) => vec![DoctorCheck::fail(
            CAPTURE_FN_SECURITY_NAME,
            format!("introspection failed: {e}"),
            "Ensure the connecting role can read pg_proc for the core schema",
        )],
    }
}

/// Classify the capture-function security posture into a doctor check (#443 /
/// #437 F6).
///
/// Pure — no database access — so the matrix is unit-tested without a connection.
/// `core.fn_entity_change_log_capture()` runs from triggers on arbitrary tables
/// and must be `SECURITY DEFINER` (so external-write capture runs as the table
/// owner, exempt under change-log RLS) **with a pinned `search_path`** (a DEFINER
/// function with a mutable `search_path` is a classic privilege-escalation
/// vector). An absent function is an informational `Pass` (single-tenant or
/// pre-migration-11). `SECURITY INVOKER`, or DEFINER without a pinned
/// `search_path`, is a `Warn`.
pub(crate) fn capture_fn_security_check(status: Option<&CaptureFnSecurity>) -> DoctorCheck {
    let Some(s) = status else {
        return DoctorCheck::pass(
            CAPTURE_FN_SECURITY_NAME,
            "core.fn_entity_change_log_capture not present — skipped",
        );
    };

    if !s.security_definer {
        return DoctorCheck::warn(
            CAPTURE_FN_SECURITY_NAME,
            "core.fn_entity_change_log_capture is SECURITY INVOKER — under change-log RLS, an \
             external write by a NOBYPASSRLS role runs the capture as that role instead of the \
             table owner, so the capture row is not written.",
            "Re-apply migration 11_create_change_log_capture_trigger.sql so the capture function \
             is SECURITY DEFINER with a pinned search_path.",
        );
    }

    match &s.search_path {
        None => DoctorCheck::warn(
            CAPTURE_FN_SECURITY_NAME,
            "core.fn_entity_change_log_capture is SECURITY DEFINER but has no pinned search_path — \
             a DEFINER function reachable from a trigger on any schema with a mutable search_path \
             is a privilege-escalation vector.",
            "ALTER FUNCTION core.fn_entity_change_log_capture() SET search_path = pg_catalog, core \
             (or re-apply migration 11).",
        ),
        Some(sp) => DoctorCheck::pass(
            CAPTURE_FN_SECURITY_NAME,
            format!("SECURITY DEFINER with pinned search_path = {sp}"),
        ),
    }
}

/// Compare a live `core.tb_entity_change_log` against the shipped contract and
/// map the drift to doctor checks.
///
/// Pure — no database access — so the full classification matrix is unit-tested
/// without a connection. The expected column set is the single source of truth
/// in [`fraiseql_observers::migrations::ENTITY_CHANGE_LOG_CONTRACT`].
///
/// - **Type mismatch** on a pre-existing column → `Fail`. The contract migration is purely additive
///   (`ADD COLUMN IF NOT EXISTS`), so it no-ops on a column that already exists and **cannot retype
///   it** — e.g. a legacy `object_id text` the contract wants as `uuid` (this bit the #149 e2e). A
///   manual `ALTER COLUMN … TYPE` is required.
/// - **Missing** contract column → `Warn`: `fraiseql migrate up` adds it.
/// - **Extra** non-contract column → `Warn`: the migration leaves it untouched.
/// - Otherwise → `Pass`.
///
/// An empty `live` means the table is absent → a single `Warn` pointing at the
/// migration.
pub(crate) fn changelog_contract_drift(live: &[LiveColumn]) -> Vec<DoctorCheck> {
    if live.is_empty() {
        return vec![DoctorCheck::warn(
            CHANGELOG_CONTRACT_NAME,
            "core.tb_entity_change_log not found",
            "Run `fraiseql setup` (installs the change-log contract) or `fraiseql migrate up`. \
             Every default mutation writes this table via its transactional-outbox CTE, so \
             without it the first mutation fails at prepare time (#569).",
        )];
    }

    let mut checks = Vec::new();

    // Type drift on pre-existing columns — the additive migration cannot fix it.
    for contract in ENTITY_CHANGE_LOG_CONTRACT {
        let Some(col) = live.iter().find(|c| c.name == contract.name) else {
            continue;
        };
        if col.udt_name == contract.udt {
            continue;
        }
        checks.push(DoctorCheck::fail(
            CHANGELOG_CONTRACT_NAME,
            format!(
                "column `{}` is `{}`, contract expects `{}`",
                contract.name, col.udt_name, contract.udt
            ),
            format!(
                "The additive migration cannot retype an existing column; ALTER it manually, \
                 e.g. ALTER TABLE core.tb_entity_change_log ALTER COLUMN {name} TYPE {udt} \
                 USING {name}::{udt};",
                name = contract.name,
                udt = contract.udt,
            ),
        ));
    }

    // Missing contract columns — the migration adds them (additive).
    let missing: Vec<&str> = ENTITY_CHANGE_LOG_CONTRACT
        .iter()
        .map(|c| c.name)
        .filter(|name| !live.iter().any(|c| c.name == *name))
        .collect();
    if !missing.is_empty() {
        checks.push(DoctorCheck::warn(
            CHANGELOG_CONTRACT_NAME,
            format!("{} contract column(s) missing: {}", missing.len(), missing.join(", ")),
            "Run `fraiseql migrate up` — the additive migration adds these columns",
        ));
    }

    // Extra columns — present live, not in the contract; the migration keeps them.
    let extra: Vec<&str> = live
        .iter()
        .map(|c| c.name.as_str())
        .filter(|name| !ENTITY_CHANGE_LOG_CONTRACT.iter().any(|c| c.name == *name))
        .collect();
    if !extra.is_empty() {
        checks.push(DoctorCheck::warn(
            CHANGELOG_CONTRACT_NAME,
            format!("{} non-contract column(s) present: {}", extra.len(), extra.join(", ")),
            "Left untouched by the migration — app-specific columns are safe to keep",
        ));
    }

    if checks.is_empty() {
        checks.push(DoctorCheck::pass(
            CHANGELOG_CONTRACT_NAME,
            format!(
                "all {} contract columns present and correctly typed",
                ENTITY_CHANGE_LOG_CONTRACT.len()
            ),
        ));
    }

    checks
}

// ─── Held tenants ─────────────────────────────────────────────────────────────

/// The name of the checks `doctor --server` reports.
pub const HELD_TENANTS_NAME: &str = "Held tenants";

/// `GET /api/v1/admin/tenants`, as far as `doctor` reads it.
#[derive(Debug, Deserialize)]
pub struct TenantList {
    /// The tenants the server holds: stored, and not served.
    pub held: Vec<HeldTenant>,
}

/// One tenant a server holds, and why.
#[derive(Debug, Deserialize)]
pub struct HeldTenant {
    /// The tenant key.
    pub key:     String,
    /// What failed when the server restored it.
    pub reason:  String,
    /// Whether the server retries it in the background.
    pub retried: bool,
}

/// One check per tenant `list` holds; one passing check when it holds none.
///
/// A tenant held for the background retry warns: it is served once its database answers
/// and its secrets are read. A tenant a check refused fails: nothing serves it again until
/// it is registered again or deleted.
#[must_use]
pub fn held_tenant_report(list: &TenantList) -> Vec<DoctorCheck> {
    if list.held.is_empty() {
        return vec![DoctorCheck::pass(
            HELD_TENANTS_NAME,
            "the server holds no tenant",
        )];
    }
    list.held
        .iter()
        .map(|tenant| {
            if tenant.retried {
                DoctorCheck::warn(
                    HELD_TENANTS_NAME,
                    format!("{} is held and retried: {}", tenant.key, tenant.reason),
                    "The server serves it once its database answers and its secrets are read.",
                )
            } else {
                DoctorCheck::fail(
                    HELD_TENANTS_NAME,
                    format!("{} is held: {}", tenant.key, tenant.reason),
                    format!(
                        "It is not retried. Fix what refused it and register it again \
                         (PUT /api/v1/admin/tenants/{}), or delete it.",
                        tenant.key
                    ),
                )
            }
        })
        .collect()
}

/// The tenants the server at `server` holds, read through its admin API with
/// `admin_token`.
///
/// Never panics: a server that does not answer, a refused token and an answer without
/// the list of held tenants each become one failing check. An answer without the list is
/// never read as holding none.
pub async fn held_tenant_checks(server: &str, admin_token: Option<&str>) -> Vec<DoctorCheck> {
    let url = format!("{}/api/v1/admin/tenants", server.trim_end_matches('/'));
    let client = match reqwest::Client::builder().timeout(Duration::from_secs(10)).build() {
        Ok(client) => client,
        Err(e) => {
            return vec![DoctorCheck::fail(
                HELD_TENANTS_NAME,
                format!("no HTTP client: {e}"),
                "Report this: the CLI could not build an HTTP client.",
            )];
        },
    };
    let mut request = client.get(&url);
    if let Some(token) = admin_token {
        request = request.bearer_auth(token);
    }
    let response = match request.send().await {
        Ok(response) => response,
        Err(e) => {
            return vec![DoctorCheck::fail(
                HELD_TENANTS_NAME,
                format!("{server} did not answer: {e}"),
                "Pass the base URL of a running server to --server, e.g. http://localhost:8080.",
            )];
        },
    };
    let status = response.status();
    if !status.is_success() {
        let hint = match status.as_u16() {
            401 | 403 => {
                "Pass the server's admin_readonly_token, or its admin_token, to --admin-token."
            },
            404 => "The server answers 404 when its admin API or multi-tenancy is not enabled.",
            _ => "Read the server's log for the refusal.",
        };
        return vec![DoctorCheck::fail(
            HELD_TENANTS_NAME,
            format!("{url} answered {status}"),
            hint,
        )];
    }
    match response.json::<TenantList>().await {
        Ok(list) => held_tenant_report(&list),
        Err(e) => vec![DoctorCheck::fail(
            HELD_TENANTS_NAME,
            format!("{url} answered without a list of held tenants: {e}"),
            "Run a server and a CLI of the same version.",
        )],
    }
}
