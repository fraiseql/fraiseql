//! Configuration loading and management
//!
//! This module handles loading configuration from fraiseql.toml files,
//! including security settings, project metadata, and compilation options.

pub mod discovery;
pub mod inject_defaults;
pub mod runtime;
pub mod security;
pub mod security_merge;
pub mod toml_schema;

use anyhow::Result;
pub use discovery::ConfigSource;
use fraiseql_core::utils::config_diagnostic::{ConfigDiagnostic, DiagnosticCode};
pub use runtime::{DatabaseRuntimeConfig, ServerRuntimeConfig};
use serde::{Deserialize, Serialize};
pub use toml_schema::TomlSchema;

/// `[project]`: the metadata of every `fraiseql.toml`, the compile input or the file read
/// beside a schema document.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectMetadata {
    /// Project name (`fraiseql sbom` names the component after it).
    pub name:            String,
    /// Project version (`fraiseql sbom` versions the component after it).
    pub version:         String,
    /// Target database backend. Only `"postgresql"` is accepted: MySQL, SQLite and SQL
    /// Server were removed in v2.15.0 (#374), and [`Self::validate_database_target`]
    /// refuses them.
    pub database_target: Option<String>,
}

impl ProjectMetadata {
    /// Refuse a `database_target` other than `postgresql`.
    ///
    /// # Errors
    ///
    /// Returns an error naming the removed backends and `docs/database-compatibility.md`
    /// when the target is anything but `postgresql` (compared case-insensitively).
    pub fn validate_database_target(&self) -> Result<()> {
        match &self.database_target {
            Some(target) => validate_database_target("[project]", target),
            None => Ok(()),
        }
    }
}

impl Default for ProjectMetadata {
    fn default() -> Self {
        Self {
            name:            "my-fraiseql-app".to_string(),
            version:         "1.0.0".to_string(),
            database_target: None,
        }
    }
}

/// The tables that author a schema: a TOML schema takes them, a `fraiseql.toml` read beside
/// a schema document does not, since the document authors the schema there. Each is refused
/// by name with where it belongs, where `deny_unknown_fields` would only say the key is
/// unknown.
const AUTHORING_SECTIONS: &[&str] = &[
    "types",
    "queries",
    "mutations",
    "includes",
    "domain_discovery",
    "crud",
    "analytics",
];

/// Every top-level key of [`AUTHORING_SECTIONS`] that `table` sets, each refused with where
/// it belongs.
pub(crate) fn misplaced_sections(table: &toml::Table) -> Vec<ConfigDiagnostic> {
    AUTHORING_SECTIONS
        .iter()
        .filter(|name| table.contains_key(**name))
        .map(|name| {
            ConfigDiagnostic::new(
                DiagnosticCode::Misplaced,
                name,
                "",
                format!(
                    "fraiseql.toml: `{name}` does not belong in a project configuration, the \
                     fraiseql.toml read beside a schema document: it authors the schema, which \
                     the schema document does here. Declare it there, or author the schema in \
                     TOML and pass that file as the compile input (`fraiseql compile \
                     <schema>.toml`)."
                ),
            )
            .with_belongs_in(SCHEMA_DOCUMENT)
        })
        .collect()
}

/// Keys `fraiseql.toml` once accepted that `fraiseql run` never applied: the section, the
/// key, and what to do instead.
///
/// Each is refused by name when it is written, even at its old default, so a project
/// that relied on one learns it never had an effect. Without this, `deny_unknown_fields`
/// would still refuse them, but as an unknown field, with no word of what to use.
const UNAPPLIED_KEYS: &[(&str, &str, &str)] = &[
    (
        "server",
        "request_timeout_ms",
        "set `request_timeout_secs` (in seconds) in the server configuration file, the file \
         FRAISEQL_CONFIG names",
    ),
    ("server", "keep_alive_secs", "remove it: the server has no keep-alive setting"),
    (
        "server.cors",
        "credentials",
        "remove it: the server never sends `Access-Control-Allow-Credentials`, so a \
         browser app on another origin cannot send the session cookie; serve the app \
         from the same origin as the API, or authenticate with a bearer token",
    ),
    (
        "database",
        "idle_timeout_ms",
        "remove it: the database pool has no idle timeout",
    ),
];

/// What a retired spelling is told.
enum Retired {
    /// The section moved: write this instead.
    Write(&'static str),
    /// The key was renamed: it is spelled this.
    SpelledAs(&'static str),
    /// Nothing reads the key: it is refused rather than accepted and ignored.
    Unread,
}

impl Retired {
    /// What `spelling` is told when the file writes it.
    fn message(&self, spelling: &str) -> String {
        match self {
            Self::Write(instead) => {
                format!("fraiseql.toml: `{spelling}` is no longer accepted; write {instead}")
            },
            Self::SpelledAs(instead) => {
                format!(
                    "fraiseql.toml: `{spelling}` is no longer accepted; it is spelled {instead}"
                )
            },
            Self::Unread => {
                format!("fraiseql.toml: `{spelling}` is no longer accepted: nothing reads it")
            },
        }
    }
}

/// Spellings `fraiseql.toml` no longer takes, each with what replaced it: the section, the
/// key (or the section itself, when `key` is empty), and what it is told.
///
/// Refused by name, with no alias, so a file that used one learns its replacement instead
/// of an unknown field. Checked in every role the file plays.
const RETIRED_SPELLINGS: &[(&str, &str, Retired)] = &[
    ("schema", "", Retired::Write("`[project]`")),
    (
        "observability",
        "",
        Retired::Write(
            "`metrics_enabled`, `metrics_token`, `tracing_enabled`, `otlp_endpoint` and \
             `tracing_service_name` at the top level of the server's configuration file, the \
             file FRAISEQL_CONFIG names (logging through `RUST_LOG`)",
        ),
    ),
    ("project", "description", Retired::Unread),
    ("auth.local", "session_transport", Retired::Write("`[auth.session] transport`")),
    ("", "naming_convention", Retired::Write("`[naming] convention`")),
    ("security.constant_time", "", Retired::Unread),
    (
        "security.audit_logging",
        "",
        Retired::Write("`[security.enterprise] audit_logging_enabled`"),
    ),
    (
        "security.rate_limiting",
        "failed_login_max_requests",
        Retired::SpelledAs("`failed_login_max_attempts`"),
    ),
    (
        "security.rate_limiting",
        "failed_login_window_secs",
        Retired::SpelledAs("`failed_login_lockout_secs`"),
    ),
    // The project configuration's former `[fraiseql]` prefix: every table it held is a
    // top-level table now, as in a TOML schema.
    ("fraiseql.security.constant_time", "", Retired::Unread),
    ("fraiseql.security", "", Retired::Write("`[security]`")),
    ("fraiseql.tenancy", "", Retired::Write("`[tenancy]`")),
    ("fraiseql.session_variables", "", Retired::Write("`[session_variables]`")),
    ("fraiseql.naming", "", Retired::Write("`[naming]`")),
    ("fraiseql.cost_weights", "", Retired::Write("`[cost_weights]`")),
    ("fraiseql.mutations", "", Retired::Write("`[mutation_defaults]`")),
    ("fraiseql", "schema_file", Retired::Unread),
    ("fraiseql", "output_file", Retired::Unread),
    (
        "fraiseql",
        "",
        Retired::Write("each of its tables at the top level, without the `fraiseql.` prefix"),
    ),
];

/// How `table` writes `key` of `section` (the section itself when `key` is empty), or `None`
/// when it does not.
fn written_spelling(table: &toml::Table, section: &str, key: &str) -> Option<String> {
    let mut found = Some(table);
    for part in section.split('.').filter(|part| !part.is_empty()) {
        found = found.and_then(|t| t.get(part)).and_then(toml::Value::as_table);
    }
    let found = found?;
    if key.is_empty() {
        Some(format!("[{section}]"))
    } else if !found.contains_key(key) {
        None
    } else if section.is_empty() {
        Some(key.to_string())
    } else {
        Some(format!("[{section}] {key}"))
    }
}

/// Where a misplaced `fraiseql.toml` setting belongs, as a refusal names it.
const SERVER_FILE: &str = "the server's configuration file (the file FRAISEQL_CONFIG names)";
/// Where a schema-authoring table beside a schema document belongs.
const SCHEMA_DOCUMENT: &str = "the schema document";

/// A configuration refusal of `table` (and `key`, when not empty), with nothing to write
/// instead.
pub(crate) fn refusal(
    code: DiagnosticCode,
    table: &str,
    key: &str,
    message: String,
) -> anyhow::Error {
    ConfigDiagnostic::new(code, table, key, message).into()
}

/// `error`, its configuration diagnostics (if it carries any) naming the file `path`.
///
/// A refusal is raised where the table is read, which does not know the path; the loader
/// that read the file names it on the way out.
pub(crate) fn name_the_file(mut error: anyhow::Error, path: &str) -> anyhow::Error {
    if let Some(diagnostic) = error.downcast_mut::<ConfigDiagnostic>() {
        diagnostic.file.get_or_insert_with(|| path.to_owned());
    }
    if let Some(refused) = error.downcast_mut::<crate::diagnostic::Refused>() {
        for config in refused.diagnostics.iter_mut().filter_map(|d| d.config.as_mut()) {
            config.file.get_or_insert_with(|| path.to_owned());
        }
    }
    error
}

/// Every refusal of `table` by name, after `prior` (refusals of the file the caller made
/// first), in the order the walks run: keys never applied, retired spellings, removed
/// `[grpc]` keys, server-file spellings, then the keys the grammar does not take. A key under
/// a table or key already refused by name is not reported again as unknown: the refusal by
/// name says what to write instead.
pub(crate) fn refusals(prior: Vec<ConfigDiagnostic>, table: &toml::Table) -> Vec<ConfigDiagnostic> {
    let mut found = prior;
    found.extend(unapplied_keys(table));
    found.extend(retired_spellings(table));
    found.extend(removed_grpc_keys(table));
    found.extend(server_file_spellings(table));
    let refused: Vec<String> = found.iter().map(dotted).collect();
    found.extend(unknown_keys(table).into_iter().filter(|unknown| {
        let path = dotted(unknown);
        !refused.iter().any(|r| path == *r || path.starts_with(&format!("{r}.")))
    }));
    found
}

/// Where `diagnostic` refuses: its table and key, dotted.
fn dotted(diagnostic: &ConfigDiagnostic) -> String {
    match (diagnostic.table.as_str(), diagnostic.key.as_deref()) {
        (table, None) => table.to_owned(),
        ("", Some(key)) => key.to_owned(),
        (table, Some(key)) => format!("{table}.{key}"),
    }
}

/// Refuse `found`: nothing when it is empty, the one refusal itself when there is one, and
/// every one of them, as one refused input, when there are more.
///
/// # Errors
///
/// Returns the refusals `found` holds.
pub(crate) fn refuse(found: Vec<ConfigDiagnostic>) -> Result<()> {
    match <[ConfigDiagnostic; 1]>::try_from(found) {
        Ok([one]) => Err(one.into()),
        Err(found) if found.is_empty() => Ok(()),
        Err(found) => Err(crate::diagnostic::Refused {
            what:        "fraiseql.toml validation",
            diagnostics: found.iter().map(Into::into).collect(),
        }
        .into()),
    }
}

/// Every spelling of [`RETIRED_SPELLINGS`] that `table` writes, each with what replaced it.
///
/// A retired table is refused only for what no other written spelling names: the catch-all
/// `[fraiseql]`, written with only `[fraiseql.tenancy]` and `[fraiseql] schema_file`, is
/// refused through those two alone.
pub(crate) fn retired_spellings(table: &toml::Table) -> Vec<ConfigDiagnostic> {
    let written: Vec<(&str, &str, &Retired, String)> = RETIRED_SPELLINGS
        .iter()
        .filter_map(|(section, key, retired)| {
            written_spelling(table, section, key)
                .map(|spelling| (*section, *key, retired, spelling))
        })
        .collect();
    written
        .iter()
        .filter(|(section, key, ..)| !key.is_empty() || !named_elsewhere(table, section, &written))
        .map(|(section, key, retired, spelling)| {
            let message = retired.message(spelling);
            match retired {
                Retired::Write(instead) | Retired::SpelledAs(instead) => {
                    ConfigDiagnostic::new(DiagnosticCode::Retired, section, key, message)
                        .with_replacement(instead)
                },
                Retired::Unread => {
                    ConfigDiagnostic::new(DiagnosticCode::Unread, section, key, message)
                },
            }
        })
        .collect()
}

/// Whether every entry of the table at `section` is named by another written spelling: a
/// key of it (`section`, key), or a table under it (`section.entry`, or deeper).
fn named_elsewhere(
    table: &toml::Table,
    section: &str,
    written: &[(&str, &str, &Retired, String)],
) -> bool {
    let mut found = Some(table);
    for part in section.split('.').filter(|part| !part.is_empty()) {
        found = found.and_then(|t| t.get(part)).and_then(toml::Value::as_table);
    }
    found.is_some_and(|entries| {
        !entries.is_empty()
            && entries.keys().all(|entry| {
                let under = format!("{section}.{entry}");
                written.iter().any(|(other, key, ..)| {
                    (*other == section && key == entry)
                        || *other == under
                        || other.starts_with(&format!("{under}."))
                })
            })
    })
}

/// Where a spelling of the server's configuration file belongs instead.
enum ServerFile {
    /// `fraiseql.toml` makes the same setting, spelled this.
    SpelledHere(&'static str),
    /// Only the server's file makes the setting.
    ReadThere,
}

impl ServerFile {
    /// What `spelling` is told when `fraiseql.toml` writes it.
    fn message(&self, spelling: &str) -> String {
        match self {
            Self::SpelledHere(instead) => format!(
                "fraiseql.toml: `{spelling}` is how the server's configuration file (the file \
                 FRAISEQL_CONFIG names) spells this setting; in fraiseql.toml write {instead}"
            ),
            Self::ReadThere => format!(
                "fraiseql.toml: `{spelling}` is read from the server's configuration file, the \
                 file FRAISEQL_CONFIG names; set it there"
            ),
        }
    }
}

/// Spellings of the server's configuration file (the file `FRAISEQL_CONFIG` names) that
/// `fraiseql.toml` does not take: the section, the key (or the section itself, when `key` is
/// empty), and where the setting belongs. The two files spell some settings differently, and
/// `[tenancy]` holds unrelated keys in each, so a key copied from one into the other is named
/// rather than reported as an unknown field.
const SERVER_FILE_SPELLINGS: &[(&str, &str, ServerFile)] = &[
    ("", "bind_addr", ServerFile::SpelledHere("`[server] host` and `port`")),
    ("", "database_url", ServerFile::SpelledHere("`[database] url`")),
    ("", "pool_min_size", ServerFile::SpelledHere("`[database] pool_min`")),
    ("", "pool_max_size", ServerFile::SpelledHere("`[database] pool_max`")),
    (
        "",
        "pool_timeout_secs",
        ServerFile::SpelledHere("`[database] connect_timeout_ms`, in milliseconds"),
    ),
    ("tls", "", ServerFile::SpelledHere("`[server.tls]`")),
    ("database_tls", "", ServerFile::SpelledHere("`[database] ssl_mode`")),
    (
        "transaction_retry",
        "",
        ServerFile::SpelledHere("`[database.transaction_retry]`"),
    ),
    ("server.tls", "cert_path", ServerFile::SpelledHere("`cert_file`")),
    ("server.tls", "key_path", ServerFile::SpelledHere("`key_file`")),
    ("database", "postgres_ssl_mode", ServerFile::SpelledHere("`ssl_mode`")),
    ("tenancy", "runtime", ServerFile::ReadThere),
    ("tenancy", "storage_quota", ServerFile::ReadThere),
];

/// Every spelling of [`SERVER_FILE_SPELLINGS`] that `table` writes, each naming the server's
/// configuration file and what `fraiseql.toml` writes instead.
pub(crate) fn server_file_spellings(table: &toml::Table) -> Vec<ConfigDiagnostic> {
    SERVER_FILE_SPELLINGS
        .iter()
        .filter_map(|(section, key, belongs)| {
            let spelling = written_spelling(table, section, key)?;
            let diagnostic = ConfigDiagnostic::new(
                DiagnosticCode::Misplaced,
                section,
                key,
                belongs.message(&spelling),
            )
            .with_belongs_in(SERVER_FILE);
            Some(match belongs {
                ServerFile::SpelledHere(instead) => diagnostic.with_replacement(instead),
                ServerFile::ReadThere => diagnostic,
            })
        })
        .collect()
}

/// Every key `fraiseql.toml`'s grammar does not take, each naming where it was written and
/// the accepted spelling nearest to it.
///
/// [`refusals`] runs it after the refusals that know a key by name (retired, never applied,
/// misplaced), and drops what they name, so such a key keeps its own advice.
pub(crate) fn unknown_keys(table: &toml::Table) -> Vec<ConfigDiagnostic> {
    toml_schema::json_schema::unknown_keys(table)
        .iter()
        .map(|unknown| {
            fraiseql_core::utils::config_diagnostic::schema::unknown_key_diagnostic(
                "fraiseql.toml",
                unknown,
            )
        })
        .collect()
}

/// What a key of [`UNAPPLIED_KEYS`] is told.
fn unapplied_message(section: &str, key: &str, instead: &str) -> String {
    format!(
        "fraiseql.toml: `[{section}] {key}` was never applied by `fraiseql run` and is no longer \
         accepted; {instead}"
    )
}

/// A key `fraiseql.toml` refuses by name in every role it plays: where it is written (the
/// section, and the key or `""` for the section itself) and what the refusal says.
pub(crate) struct RefusedKey {
    pub(crate) section: &'static str,
    pub(crate) key:     &'static str,
    pub(crate) message: String,
}

/// Keys a section's own check refuses after the file is parsed, whatever their value: the
/// section, the key, and the refusal that check gives.
///
/// The three kinds of mail template share one schema node, so their row is written at one
/// kind and its refusal names none.
const SECTION_REFUSALS: &[(&str, &str, fn() -> String)] = &[
    ("rest", "max_embedded_reads", || {
        toml_schema::rest::MAX_EMBEDDED_READS_REFUSED.to_owned()
    }),
    ("caching", "redis_url", || toml_schema::caching::REDIS_URL_REFUSED.to_owned()),
    ("observers", "redis_url", || {
        toml_schema::observers::REDIS_URL_REFUSED.to_owned()
    }),
    ("auth.local.email.otp", "text", || {
        toml_schema::security::inline_body_refused("text", "text_template")
    }),
    ("auth.local.email.otp", "html", || {
        toml_schema::security::inline_body_refused("html", "html_template")
    }),
];

/// Every row of [`RETIRED_SPELLINGS`], [`SERVER_FILE_SPELLINGS`], [`UNAPPLIED_KEYS`] and
/// [`SECTION_REFUSALS`], with the message its refusal gives for the canonical spelling. The
/// tables that author a schema are not among them: a TOML schema takes them.
pub(crate) fn refused_keys() -> Vec<RefusedKey> {
    let canonical = |section: &str, key: &str| match (section, key) {
        (section, "") => format!("[{section}]"),
        ("", key) => key.to_owned(),
        (section, key) => format!("[{section}] {key}"),
    };
    let retired = RETIRED_SPELLINGS.iter().map(|(section, key, retired)| RefusedKey {
        section,
        key,
        message: retired.message(&canonical(section, key)),
    });
    let server_file = SERVER_FILE_SPELLINGS.iter().map(|(section, key, belongs)| RefusedKey {
        section,
        key,
        message: belongs.message(&canonical(section, key)),
    });
    let unapplied = UNAPPLIED_KEYS.iter().map(|(section, key, instead)| RefusedKey {
        section,
        key,
        message: unapplied_message(section, key, instead),
    });
    let section = SECTION_REFUSALS.iter().map(|(section, key, message)| RefusedKey {
        section,
        key,
        message: message(),
    });
    retired.chain(server_file).chain(unapplied).chain(section).collect()
}

/// Every key of [`UNAPPLIED_KEYS`] that `table` sets, each with what to do instead.
pub(crate) fn unapplied_keys(table: &toml::Table) -> Vec<ConfigDiagnostic> {
    UNAPPLIED_KEYS
        .iter()
        .filter(|(section, key, _)| {
            let mut found = Some(table);
            for part in section.split('.') {
                found = found.and_then(|t| t.get(part)).and_then(toml::Value::as_table);
            }
            found.is_some_and(|t| t.contains_key(*key))
        })
        .map(|(section, key, instead)| {
            ConfigDiagnostic::new(
                DiagnosticCode::Unapplied,
                section,
                key,
                unapplied_message(section, key, instead),
            )
        })
        .collect()
}

/// Every key `[grpc]` no longer takes that `table` writes, by name rather than as the
/// `unknown field` the section's `deny_unknown_fields` would report, each with what decides
/// the served surface instead.
/// What replaces a key `[grpc]` no longer takes, in `fraiseql.toml` and in a schema document.
pub(crate) const GRPC_REMOVED_KEY_REPLACEMENT: &str =
    "the methods of the descriptor set (`protoc --descriptor_set_out`)";

pub(crate) fn removed_grpc_keys(table: &toml::Table) -> Vec<ConfigDiagnostic> {
    let Some(grpc) = table.get("grpc").and_then(toml::Value::as_table) else {
        return Vec::new();
    };
    fraiseql_core::schema::GRPC_REMOVED_KEYS
        .iter()
        .filter(|key| grpc.contains_key(**key))
        .map(|key| {
            ConfigDiagnostic::new(
                DiagnosticCode::Retired,
                "grpc",
                key,
                fraiseql_core::schema::grpc_removed_key_refusal(key),
            )
            .with_replacement(GRPC_REMOVED_KEY_REPLACEMENT)
        })
        .collect()
}

/// Refuse a `database_target` other than `postgresql` (compared case-insensitively).
///
/// The rule for `[project] database_target`, which `fraiseql init` writes into every new
/// `fraiseql.toml`. `section` names the key in the message.
///
/// # Errors
///
/// Returns an error naming the removed backends and `docs/database-compatibility.md`.
pub(crate) fn validate_database_target(section: &str, target: &str) -> Result<()> {
    let target = target.trim();
    if target.eq_ignore_ascii_case("postgresql") {
        return Ok(());
    }
    anyhow::bail!(
        "{section} database_target = {target:?} is not supported: FraiseQL targets \
         PostgreSQL only. The `mysql`, `sqlite` and `sqlserver` backends were removed in \
         v2.15.0 (#374), so a schema declaring one would compile PostgreSQL SQL. Set \
         `database_target = \"postgresql\"` or remove the key. See \
         docs/database-compatibility.md."
    )
}

/// Expand `${VAR}` environment variable placeholders in a string.
///
/// Unknown variables are left as-is: a `fraiseql.toml` is compiled where the deployment's
/// variables may not be set.
///
/// # Errors
///
/// Returns an error naming a variable whose value could break the TOML around it.
pub(crate) fn expand_env_vars(content: &str) -> Result<String> {
    fraiseql_core::utils::env_expand::expand_env_vars(
        content,
        fraiseql_core::utils::env_expand::UnsetVariable::KeepLiteral,
    )
    .map_err(anyhow::Error::msg)
}

#[cfg(test)]
mod tests;
