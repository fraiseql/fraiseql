//! Complete TOML schema configuration supporting types, queries, mutations, federation, observers,
//! caching
//!
//! This module extends FraiseQLConfig to support the full TOML-based schema definition.

pub mod caching;
pub mod domain;
pub mod federation;
pub mod functions;
pub mod json_schema;
pub mod observers;
pub mod operations;
pub mod rest;
pub(crate) mod runtime_sections;
pub mod security;
pub mod server_settings;
pub mod settings;
pub mod subscriptions;
pub mod types;

use std::collections::BTreeMap;

use anyhow::{Context, Result};

/// Format "Did you mean?" suggestions from `suggest_similar` results.
fn format_suggestions(suggestions: Vec<&str>) -> String {
    if suggestions.is_empty() {
        String::new()
    } else {
        format!(". Did you mean: {}?", suggestions.join(", "))
    }
}
pub use caching::{AnalyticsConfig, AnalyticsQuery, CacheRule, CachingConfig};
pub use domain::{Domain, DomainDiscovery, ResolvedIncludes, SchemaIncludes};
pub use federation::{
    FederationCircuitBreakerConfig, FederationConfig, FederationEntity,
    PerDatabaseCircuitBreakerOverride,
};
use fraiseql_core::{
    schema::{ChangelogConfig, CrudNamingConfig},
    utils::config_diagnostic::DiagnosticCode,
};
pub use functions::FunctionsSettings;
pub use observers::{EventHandler, ObserversConfig};
pub use operations::{
    MutationDefaults, MutationDefinition, NamingConfig, PaginationPosture, QueryDefaults,
    QueryDefinition,
};
use rest::RestTomlConfig;
pub use security::{
    ApiKeySecurityConfig, AuthorizationPolicy, AuthorizationRule, CodeChallengeMethod,
    EncryptionAlgorithm, EnterpriseSecurityConfig, ErrorSanitizationConfig, FieldAuthRule,
    KeySource, OidcClientConfig, PkceSecurityConfig, RateLimitingSecurityConfig, SecuritySettings,
    StateEncryptionConfig, StaticApiKeyEntry, TokenRevocationSecurityConfig, TrustedDocumentMode,
    TrustedDocumentsConfig,
};
use serde::{Deserialize, Serialize};
pub use server_settings::{DebugConfig, McpConfig, ValidationConfig};
pub use subscriptions::{SubscriptionHooksConfig, SubscriptionsConfig};
pub use types::{ArgumentDefinition, FieldDefinition, TypeDefinition};

use super::{
    expand_env_vars,
    runtime::{DatabaseRuntimeConfig, ServerRuntimeConfig},
};

/// Complete TOML schema configuration
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct TomlSchema {
    /// `[project]`: the metadata every `fraiseql.toml` takes.
    #[serde(rename = "project")]
    pub project: crate::config::ProjectMetadata,

    /// Database connection pool configuration (optional — all fields have defaults).
    ///
    /// Supports `${VAR}` environment variable interpolation in the `url` field.
    #[serde(rename = "database")]
    pub database: DatabaseRuntimeConfig,

    /// HTTP server runtime configuration (optional — all fields have defaults).
    ///
    /// CLI flags (`--port`, `--bind`) take precedence over these settings.
    #[serde(rename = "server")]
    pub server: ServerRuntimeConfig,

    /// Type definitions
    #[serde(rename = "types")]
    pub types: BTreeMap<String, TypeDefinition>,

    /// Query definitions
    #[serde(rename = "queries")]
    pub queries: BTreeMap<String, QueryDefinition>,

    /// Mutation definitions
    #[serde(rename = "mutations")]
    pub mutations: BTreeMap<String, MutationDefinition>,

    /// Federation configuration
    #[serde(rename = "federation")]
    pub federation: FederationConfig,

    /// Security configuration
    #[serde(rename = "security")]
    pub security: SecuritySettings,

    /// Tenant isolation strategy (`#892`).
    ///
    /// Mirrors `[tenancy]` in a project `fraiseql.toml`, minus the prefix, and
    /// lowers into the compiled schema's `security.tenancy` — the same place, read by the
    /// same runtime. Before this existed, `tenancy.mode` was unreachable from this
    /// authoring surface *and* from every `[domain_discovery]` project, because
    /// `commands::compile` deliberately skips the project config when the compile input is
    /// itself TOML (the two formats are not compatible). An operator wanting
    /// schema-per-tenant had no knob at all: `[tenancy]` was an unknown field, and
    /// `[tenancy]` was ignored.
    ///
    /// Shares `TenancyTomlConfig` with the project-config path so there is one authoring
    /// shape and one lowering ([`crate::config::security::TenancyTomlConfig::to_runtime`]),
    /// not two that can drift.
    #[serde(default)]
    pub tenancy: crate::config::security::TenancyTomlConfig,

    /// The compiled `security` keys this file writes (`[security]` keys, `[tenancy]`),
    /// which a `--types` document's own `security` block must agree with; see
    /// [`crate::config::security_merge::reconcile`]. Filled when the TOML is parsed
    /// ([`Self::from_file`], [`Self::parse_toml`]).
    #[serde(skip)]
    pub declared_security: std::collections::BTreeSet<String>,

    /// The top-level tables this file writes, at their defaults or not: a table written
    /// is declared, so a copy in a schema document must agree with it. Filled when the
    /// TOML is parsed ([`Self::from_file`], [`Self::parse_toml`]).
    #[serde(skip)]
    pub declared_tables: std::collections::BTreeSet<String>,

    /// The `[project]` keys the file writes, which [`Self::project_name`] and
    /// [`Self::project_version`] answer from.
    #[serde(skip)]
    pub declared_project: std::collections::BTreeSet<String>,

    /// Project-wide default injected parameters (`[inject_defaults]`, #1384), in the shape
    /// the SDK config loaders read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inject_defaults: Option<crate::config::inject_defaults::InjectDefaultsToml>,

    /// The request locale (`[locale]`, #1512).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locale: Option<fraiseql_core::schema::LocaleConfig>,

    /// Accent-insensitive string filters (`[accent_insensitive]`): the function their
    /// operators fold through. Absent, the `ai*` operators are neither published nor accepted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accent_insensitive: Option<fraiseql_core::schema::AccentInsensitiveConfig>,

    /// Observers/event system configuration
    #[serde(rename = "observers")]
    pub observers: ObserversConfig,

    /// Serverless-function settings (`[functions]`, #1325).
    ///
    /// The operational half of the functions surface — where the modules live and
    /// which dead-letter store backs dispatch. The definitions themselves are
    /// schema, authored by an SDK; see [`FunctionsSettings`].
    #[serde(default)]
    pub functions: FunctionsSettings,

    /// Result caching configuration
    #[serde(rename = "caching")]
    pub caching: CachingConfig,

    /// Analytics configuration
    #[serde(rename = "analytics")]
    pub analytics: AnalyticsConfig,

    /// Schema includes configuration for multi-file composition
    #[serde(default)]
    pub includes: SchemaIncludes,

    /// Domain discovery configuration for domain-based organization
    #[serde(default)]
    pub domain_discovery: DomainDiscovery,

    /// Global defaults for list-query auto-params.
    ///
    /// Provides project-wide defaults for `where`, `order_by`, `limit`, and `offset`
    /// parameters on list queries. Per-query `auto_params` overrides are partial —
    /// only the specified flags override the defaults. Relay queries and single-item
    /// queries are never affected.
    #[serde(default)]
    pub query_defaults: QueryDefaults,

    /// OAuth2 client identity for server-side PKCE flows.
    ///
    /// Required when `[security.pkce] enabled = true`.
    /// Holds the OIDC provider discovery URL, client_id, and a reference to
    /// the env var containing the client secret. Never stores the secret itself.
    #[serde(default)]
    pub auth: Option<OidcClientConfig>,

    /// WebSocket subscription configuration (hooks, limits).
    #[serde(default)]
    pub subscriptions: SubscriptionsConfig,

    /// Query validation limits (depth, complexity).
    #[serde(default)]
    pub validation: ValidationConfig,

    /// Debug/development settings (database EXPLAIN, SQL exposure).
    #[serde(default)]
    pub debug: DebugConfig,

    /// MCP (Model Context Protocol) server configuration.
    #[serde(default)]
    pub mcp: McpConfig,

    /// REST transport configuration.
    #[serde(default)]
    pub rest: RestTomlConfig,

    /// gRPC transport configuration.
    ///
    /// `CompiledSchema.grpc_config` gates the server's entire gRPC transport, and its own
    /// doc comment said it was "compiled from `[grpc]` in `fraiseql.toml`" — but no compile
    /// path could produce it, and `TomlSchema` is `deny_unknown_fields`, so following that
    /// documentation failed with "unknown field `grpc`". Removing the section compiled, and
    /// the server then silently never mounted gRPC: there was no supported way to turn on a
    /// shipped, e2e-tested transport (#780).
    ///
    /// Reuses the compiled type directly rather than defining a TOML mirror, so the two
    /// cannot drift the way the REST pair did.
    #[serde(default)]
    pub grpc: fraiseql_core::schema::GrpcConfig,

    /// Changelog GraphQL-exposure configuration.
    ///
    /// When `[changelog] expose = true`, the compiler injects the observer
    /// entity-change-log (`EntityChangeLog` / `TransportCheckpoint`) types plus
    /// their cursor query, point-lookup query, and checkpoint upsert mutation.
    /// Requires `[observers]` to be enabled. Absent by default.
    #[serde(default)]
    pub changelog: Option<ChangelogConfig>,

    /// `[naming]`: the GraphQL surface's naming convention and casing acronyms.
    #[serde(default)]
    pub naming: NamingConfig,

    /// `[cost_weights]`: per-operation `@cost` weight overrides, root query or mutation
    /// name → manual cost weight, consulted by the runtime per-tenant cost-budget check.
    #[serde(default)]
    pub cost_weights: std::collections::HashMap<String, usize>,

    /// `[mutation_defaults]`: project-wide mutation compilation options.
    #[serde(default)]
    pub mutation_defaults: MutationDefaults,

    /// CRUD function naming config for automatic `sql_source` resolution.
    ///
    /// When set, mutations that omit `sql_source` have their PostgreSQL function
    /// name resolved at compile time using the configured template and the entity
    /// name derived from `return_type`.
    ///
    /// Example:
    /// ```toml
    /// [crud]
    /// function_schema = "app"
    /// function_naming = "trinity"
    /// ```
    #[serde(default)]
    pub crud: Option<CrudNamingConfig>,

    /// Hierarchy definitions for ID-based ltree operators (`descendantOfId`, `ancestorOfId`).
    ///
    /// Maps a hierarchy name to its table and ltree path column. Used by the compiler
    /// to generate subquery-based ltree WHERE clauses that resolve an entity's ltree
    /// path from its UUID.
    ///
    /// Example:
    /// ```toml
    /// [hierarchies.category]
    /// table = "tb_category"
    /// path_column = "category_path"
    /// ```
    #[serde(default)]
    pub hierarchies: Option<std::collections::HashMap<String, HierarchyConfig>>,

    /// Per-request PostgreSQL session variables resolved from the request identity.
    ///
    /// The runtime applies each mapping with `set_config(name, value, true)` before
    /// every query and mutation, so RLS policies can read it with
    /// `current_setting('app.tenant_id', true)`. This is the mechanism that makes
    /// database-layer tenant isolation work.
    ///
    /// ```toml
    /// [[session_variables.variables]]
    /// name = "app.tenant_id"
    /// source = "jwt"
    /// claim = "tenant_id"
    /// ```
    ///
    /// The compiled-schema field has documented itself as "compiled from the
    /// `[session_variables]` TOML section" since it was introduced; until #628 no
    /// such section existed in either TOML format, so the only way to declare the
    /// mapping was to hand-author `schema.json`.
    ///
    /// Deliberately the *same* type the runtime consumes: a CLI-side mirror struct
    /// is exactly the producer↔consumer seam that keeps dropping declarations.
    #[serde(default)]
    pub session_variables: fraiseql_core::schema::SessionVariablesConfig,
}

/// Configuration for a single hierarchy used by ID-based ltree operators.
///
/// Defines the database table and ltree path column for a named hierarchy.
/// The `id` column is always `id` (UUID) per the trinity pattern — not configurable.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HierarchyConfig {
    /// Database table containing the ltree column (e.g., `"tb_category"`).
    pub table: String,

    /// Name of the ltree column in the table (e.g., `"category_path"`).
    pub path_column: String,
}

impl HierarchyConfig {
    /// Validate that required fields are non-empty.
    ///
    /// # Errors
    ///
    /// Returns an error if `table` or `path_column` is empty.
    pub fn validate(&self) -> Result<()> {
        if self.table.is_empty() {
            anyhow::bail!("hierarchy table must not be empty");
        }
        if self.path_column.is_empty() {
            anyhow::bail!("hierarchy path_column must not be empty");
        }
        Ok(())
    }
}

impl TomlSchema {
    /// `[project] name`, when the file writes it: compiled as the schema's `project_name`,
    /// never at its default.
    #[must_use]
    pub fn project_name(&self) -> Option<&str> {
        self.declared_project.contains("name").then_some(self.project.name.as_str())
    }

    /// `[project] version`, when the file writes it, never at its default.
    #[must_use]
    pub fn project_version(&self) -> Option<&str> {
        self.declared_project
            .contains("version")
            .then_some(self.project.version.as_str())
    }

    /// Load the `fraiseql.toml` read beside a schema document.
    ///
    /// The same grammar as [`Self::from_file`], less the tables that author a schema, which
    /// the document does: each is refused by name with where it belongs.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read, writes a table that authors a schema,
    /// or cannot be parsed as a valid `TomlSchema`.
    pub fn from_project_file(path: &str) -> Result<Self> {
        Self::read_project_file(path).map_err(|e| crate::config::name_the_file(e, path))
    }

    fn read_project_file(path: &str) -> Result<Self> {
        let content =
            std::fs::read_to_string(path).context(format!("Failed to read TOML file: {path}"))?;
        if let Ok(table) = expand_env_vars(&content)?.parse::<toml::Table>() {
            crate::config::refuse_misplaced_sections(&table)?;
        }
        let project = std::path::Path::new(path).parent().unwrap_or(std::path::Path::new(""));
        Self::parse_toml_in(&content, project)
    }

    /// Load schema from TOML file
    ///
    /// Files the TOML names, such as mail templates, are read relative to the TOML file.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read or cannot be parsed as a
    /// valid `TomlSchema`.
    pub fn from_file(path: &str) -> Result<Self> {
        let content =
            std::fs::read_to_string(path).context(format!("Failed to read TOML file: {path}"))?;
        let project = std::path::Path::new(path).parent().unwrap_or(std::path::Path::new(""));
        Self::parse_toml_in(&content, project).map_err(|e| crate::config::name_the_file(e, path))
    }

    /// Parse schema from TOML string.
    ///
    /// Expands `${VAR}` environment variable placeholders before parsing. Files the TOML
    /// names, such as mail templates, are read relative to the working directory: for a
    /// `fraiseql.toml` on disk, use [`Self::from_file`], which reads them beside it.
    ///
    /// # Errors
    ///
    /// Returns an error if the TOML string cannot be deserialized into a
    /// `TomlSchema`, or a file it names cannot be read.
    pub fn parse_toml(content: &str) -> Result<Self> {
        Self::parse_toml_in(content, std::path::Path::new(""))
    }

    /// [`Self::parse_toml`], reading the files the TOML names relative to `project`.
    pub(crate) fn parse_toml_in(content: &str, project: &std::path::Path) -> Result<Self> {
        let tracked = fraiseql_core::utils::env_expand::expand(
            content,
            fraiseql_core::utils::env_expand::UnsetVariable::KeepLiteral,
        )
        .map_err(anyhow::Error::msg)?;
        let expanded = tracked.text.as_str();
        // A file that is not TOML at all is reported by the typed parse below.
        let table = expanded.parse::<toml::Table>().ok();
        if let Some(table) = &table {
            crate::config::refuse_unapplied_keys(table)?;
            crate::config::refuse_retired_spellings(table)?;
            crate::config::refuse_removed_grpc_keys(table)?;
            crate::config::refuse_server_file_spellings(table)?;
            crate::config::refuse_unknown_keys(table)?;
        }
        let mut schema: Self = toml::from_str(expanded)
            .map_err(|e| anyhow::anyhow!(tracked.parse_error(&e, "fraiseql.toml")))
            .context("Failed to parse TOML schema")?;
        if let Some(table) = &table {
            schema.declared_security =
                crate::config::security_merge::declared_in_toml_schema(table);
            schema.declared_tables = table.keys().cloned().collect();
            schema.declared_project = table
                .get("project")
                .and_then(toml::Value::as_table)
                .map_or_default(|project| project.keys().cloned().collect());
        }
        if let Some(local) = schema.auth.as_mut().and_then(|auth| auth.local.as_mut()) {
            security::embed_email_templates(local, project)?;
        }
        Ok(schema)
    }

    /// Reject config sections the CLI accepts but no runtime consumes (#612).
    ///
    /// Each of these validated-then-did-nothing: the compiler embedded (or silently
    /// dropped) the section and the server never read it, so an operator who set it
    /// was misled. Per the fix-forward "honest-loud over silently-wrong" stance, each
    /// now fails at load with a pointer to the real mechanism or the tracking issue,
    /// rather than compiling a dishonest configuration. Mirrors the v2.7.0
    /// field-encryption precedent (refuse rather than run an unsupported config).
    ///
    /// # Errors
    ///
    /// Returns an error if any of `[security.rules]` / `[security.policies]` /
    /// `[security.field_auth]` (declared-but-unenforced authorization), `[caching]`,
    /// `[analytics]`, or a non-`env`
    /// `[security.api_keys] storage` is present.
    ///
    /// Called from both [`Self::validate`] and the merger's `merge_values` so that no
    /// compile path can bypass it — the `--types` path (`merge_files`) deliberately
    /// skips the rest of `validate()` (queries may reference types from `types.json`),
    /// but these sections are self-contained and must be rejected there too.
    pub(crate) fn reject_accepted_but_unconsumed_config(&self) -> Result<()> {
        // A removed `[rest]` key, refused with its replacement named rather than as the
        // `unknown field` the section's `deny_unknown_fields` would otherwise report.
        self.rest.reject_retired_keys()?;

        // #4 (security-shaped, highest-stakes): declared authorization the runtime does
        // not enforce. `RuntimeConfig::from_compiled_schema` pins the operation- and
        // field-authorizers to None, so any access boundary these blocks imply does not
        // exist. Fail loud rather than let a deployment believe it enforces authz.
        let unenforced = [
            ("security.rules", self.security.rules.is_empty()),
            ("security.policies", self.security.policies.is_empty()),
            ("security.field_auth", self.security.field_auth.is_empty()),
        ];
        if let Some((table, _)) = unenforced.iter().find(|(_, empty)| !empty) {
            return Err(crate::config::refusal(
                DiagnosticCode::Unread,
                table,
                "",
                "[security.rules] / [security.policies] / [security.field_auth] declare \
                 authorization that the FraiseQL runtime does NOT enforce: the server pins \
                 the operation- and field-authorizers to None, so the access boundary these \
                 blocks imply does not exist. Remove the block(s). Enforce authorization at \
                 the database layer (RLS policies keyed on the session variables FraiseQL \
                 sets from the request identity) until a compiled-schema declarative \
                 authorization engine ships — tracked at \
                 https://github.com/fraiseql/fraiseql/issues/626."
                    .to_owned(),
            ));
        }

        // #1 [caching] (#623): `[[caching.rules]]` are lowered by the merger onto the
        // compiled per-query `cache_ttl_seconds` and per-mutation `invalidates_views`.
        // What is refused here is every configuration that would silently do nothing
        // or claim a backend that does not exist.
        if self.caching.backend != "memory" {
            anyhow::bail!(
                "[caching] backend = \"{}\" has no runtime counterpart: the result cache is \
                 in-process; only \"memory\" exists (there is no Redis-backed result cache \
                 anywhere in the runtime). Remove the `backend` key or set it to \"memory\".",
                self.caching.backend
            );
        }
        if self.caching.redis_url.is_some() {
            return Err(crate::config::refusal(
                DiagnosticCode::Unread,
                "caching",
                "redis_url",
                caching::REDIS_URL_REFUSED.to_owned(),
            ));
        }
        if !self.caching.enabled && !self.caching.rules.is_empty() {
            anyhow::bail!(
                "[caching] declares {} [[caching.rules]] but `enabled = false`, so none of \
                 them would take effect. Set `enabled = true` or remove the rules.",
                self.caching.rules.len()
            );
        }
        if self.caching.enabled && self.caching.rules.is_empty() {
            anyhow::bail!(
                "[caching] enabled = true with no [[caching.rules]] does nothing: runtime \
                 cache enablement is the server's `cache_enabled`, and per-query TTLs come \
                 from the rules. Add [[caching.rules]] or remove the section."
            );
        }

        // #2 [analytics] (#624): [[analytics.queries]] are lowered by the merger into
        // ordinary compiled queries. What is refused here is every shape that would
        // silently do nothing.
        if !self.analytics.enabled && !self.analytics.queries.is_empty() {
            anyhow::bail!(
                "[analytics] declares {} [[analytics.queries]] but `enabled = false`, so none \
                 of them would be compiled. Set `enabled = true` or remove the queries.",
                self.analytics.queries.len()
            );
        }
        if self.analytics.enabled && self.analytics.queries.is_empty() {
            anyhow::bail!(
                "[analytics] enabled = true with no [[analytics.queries]] does nothing. Add \
                 queries or remove the section."
            );
        }

        // #7 [security.api_keys] storage: `env` (static keys) and `postgres` (#627,
        // the server-side PgApiKeyStore) are implemented; anything else would
        // deserialize into an authenticator that authenticates nothing, silently.
        if let Some(api_keys) = &self.security.api_keys {
            if api_keys.storage != "env" && api_keys.storage != "postgres" {
                anyhow::bail!(
                    "[security.api_keys] storage = \"{}\" is not implemented: supported values \
                     are \"env\" (static hashed keys) and \"postgres\" (database-backed store, \
                     #627). Any other value would authenticate nothing.",
                    api_keys.storage
                );
            }
        }

        // Compiled handlers are refused; `[observers] enabled` is still consumed as a
        // changelog gate.
        self.observers.refuse_handlers()?;
        self.observers.refuse_redis_url()?;

        Ok(())
    }

    /// Validate schema
    ///
    /// # Errors
    ///
    /// Returns an error if any accepted-but-unconsumed config section is present
    /// (see `reject_accepted_but_unconsumed_config`), if any query or mutation
    /// references an undefined type, if a federation entity references an undefined
    /// type, or if server/database/circuit-breaker configuration values are invalid.
    pub fn validate(&self) -> Result<()> {
        self.validate_self_contained()?;
        self.validate_type_references()
    }

    /// Validate everything that needs no knowledge of the merged type set.
    ///
    /// This half runs on **every** compile path, called from the merger's
    /// `merge_values` — the funnel all six `merge_*` entry points share (#1017).
    ///
    /// The `--types` workflow (`SchemaMerger::merge_files`) cannot call
    /// [`Self::validate`] before the merge, because a query in the TOML may
    /// legitimately name a type that only `types.json` defines. That exemption
    /// justifies skipping the *type-reference* checks and nothing else, but for
    /// a long time it skipped all of them: an invalid `[server]` port, a
    /// `pool_min` above `pool_max`, an incomplete `[auth]` PKCE group and an
    /// unparseable proxy CIDR were refused by five workflows and compiled by the
    /// sixth. Splitting the function is what makes the exemption cover only what
    /// it actually justifies — and makes a check added here later run
    /// everywhere by default, rather than on whichever path someone remembers.
    ///
    /// **Add self-contained checks here, not in [`Self::validate_type_references`].**
    ///
    /// # Errors
    ///
    /// Returns an error if an accepted-but-unconsumed config section is present,
    /// if tenancy/role/hierarchy/server/database/federation-circuit-breaker/auth
    /// or rate-limiting configuration is invalid.
    pub(crate) fn validate_self_contained(&self) -> Result<()> {
        self.reject_accepted_but_unconsumed_config()?;

        // A password reset ends the access tokens the old password signed through the token
        // revocation. The server refuses to boot without it; refused here first, at the file
        // being edited.
        let password_sign_in = self
            .auth
            .as_ref()
            .and_then(|auth| auth.local.as_ref())
            .is_some_and(|l| l.password);
        let token_revocation = self.security.token_revocation.as_ref().is_some_and(|t| t.enabled);
        if password_sign_in && !token_revocation {
            anyhow::bail!(
                "[auth.local] password = true needs [security.token_revocation] enabled = true: \
                 a password reset ends the access tokens of the old password through it. Add \
                 [security.token_revocation] with enabled = true and a backend (\"postgres\", \
                 \"redis\" or \"memory\")."
            );
        }
        self.project.validate_database_target()?;

        // #892: the same validation the project-config path runs (`config::mod`'s
        // `self.fraiseql.tenancy.validate()`). An empty `tenant_claim` under a non-`none`
        // mode would compile to a tenancy config that resolves no tenant at all.
        self.tenancy.validate()?;

        // #897: a role with no name or no scopes grants nothing and cannot be
        // referenced, so it is refused rather than compiled into a
        // `role_definitions` entry that can never match.
        for role in &self.security.role_definitions {
            role.validate()?;
        }
        self.security.validate_service_accounts()?;

        // Validate hierarchy configs have non-empty values
        if let Some(ref hierarchies) = self.hierarchies {
            for (name, config) in hierarchies {
                config
                    .validate()
                    .map_err(|e| anyhow::anyhow!("Invalid hierarchy config '{name}': {e}"))?;
            }
        }

        self.server.validate()?;
        self.database.validate()?;
        self.validation.validate()?;

        self.validate_circuit_breaker()?;

        // Validate the [auth] block's group structure (#612 item 9): JWT group
        // (issuer/audience) is functional; a PKCE client group is all-four-or-none and
        // a complete one is rejected (not yet functional on the compiled path — #621).
        if let Some(auth) = &self.auth {
            auth.validate()?;
        }

        // Validate trusted_proxy_cidrs are parseable CIDR ranges (#609). The server
        // parses these into `ipnet::IpNet`; catching a bad value here surfaces the
        // error where the operator is authoring rather than at server boot.
        if let Some(rate_limiting) = &self.security.rate_limiting {
            refuse_unusable_rate_limit_budgets(rate_limiting)?;
            if let Some(cidrs) = &rate_limiting.trusted_proxy_cidrs {
                for cidr in cidrs {
                    if cidr.parse::<ipnet::IpNet>().is_err() {
                        anyhow::bail!(
                            "[security.rate_limiting] trusted_proxy_cidrs contains an invalid \
                             CIDR range '{cidr}'. Use CIDR notation such as \"10.0.0.0/8\", or \
                             \"0.0.0.0/0\" to trust every proxy IP explicitly."
                        );
                    }
                }
            }
        }

        Ok(())
    }

    /// Validate the federation circuit-breaker block.
    ///
    /// Self-contained: `per_database` overrides are matched against declared
    /// federation *entity* names, which live in this TOML, not in `types.json`.
    ///
    /// # Errors
    ///
    /// Returns an error if any threshold is zero or a `per_database` entry names
    /// no declared federation entity.
    fn validate_circuit_breaker(&self) -> Result<()> {
        let Some(cb) = &self.federation.circuit_breaker else {
            return Ok(());
        };

        if cb.failure_threshold == 0 {
            anyhow::bail!("federation.circuit_breaker.failure_threshold must be greater than 0");
        }
        if cb.recovery_timeout_secs == 0 {
            anyhow::bail!(
                "federation.circuit_breaker.recovery_timeout_secs must be greater than 0"
            );
        }
        if cb.success_threshold == 0 {
            anyhow::bail!("federation.circuit_breaker.success_threshold must be greater than 0");
        }

        // Validate per-database overrides reference defined entity names
        let entity_names: std::collections::HashSet<&str> =
            self.federation.entities.iter().map(|e| e.name.as_str()).collect();
        for override_cfg in &cb.per_database {
            if !entity_names.contains(override_cfg.database.as_str()) {
                anyhow::bail!(
                    "federation.circuit_breaker.per_database entry '{}' does not match any \
                     defined federation entity",
                    override_cfg.database
                );
            }
            if override_cfg.failure_threshold == Some(0) {
                anyhow::bail!(
                    "federation.circuit_breaker.per_database['{}'].failure_threshold must be \
                     greater than 0",
                    override_cfg.database
                );
            }
            if override_cfg.recovery_timeout_secs == Some(0) {
                anyhow::bail!(
                    "federation.circuit_breaker.per_database['{}'].recovery_timeout_secs must \
                     be greater than 0",
                    override_cfg.database
                );
            }
            if override_cfg.success_threshold == Some(0) {
                anyhow::bail!(
                    "federation.circuit_breaker.per_database['{}'].success_threshold must be \
                     greater than 0",
                    override_cfg.database
                );
            }
        }

        Ok(())
    }

    /// Validate everything that resolves a name against the merged type set.
    ///
    /// This is the half the `--types` workflow genuinely cannot run before the
    /// merge: `self.types` is empty there, because the types arrive in
    /// `types.json`. The compiler runs `SchemaValidator::validate` on the merged
    /// intermediate schema instead.
    ///
    /// # Errors
    ///
    /// Returns an error if a query, mutation, field hierarchy reference or
    /// federation entity names a type or hierarchy that is not defined.
    fn validate_type_references(&self) -> Result<()> {
        use fraiseql_core::runtime::suggest_similar;

        let type_names: Vec<&str> = self.types.keys().map(String::as_str).collect();

        // Validate that all query return types exist
        for (query_name, query_def) in &self.queries {
            if !self.types.contains_key(&query_def.return_type) {
                let hint = format_suggestions(suggest_similar(&query_def.return_type, &type_names));
                anyhow::bail!(
                    "Query '{query_name}' references undefined type '{}'{hint}",
                    query_def.return_type
                );
            }
        }

        // Validate that all mutation return types exist
        for (mut_name, mut_def) in &self.mutations {
            if !self.types.contains_key(&mut_def.return_type) {
                let hint = format_suggestions(suggest_similar(&mut_def.return_type, &type_names));
                anyhow::bail!(
                    "Mutation '{mut_name}' references undefined type '{}'{hint}",
                    mut_def.return_type
                );
            }
        }

        // Validate field hierarchy references exist in hierarchies config
        let hierarchy_names: std::collections::HashSet<&str> = self
            .hierarchies
            .as_ref()
            .map_or_default(|h| h.keys().map(String::as_str).collect());
        for (type_name, type_def) in &self.types {
            for (field_name, field_def) in &type_def.fields {
                if let Some(ref h_name) = field_def.hierarchy {
                    if !hierarchy_names.contains(h_name.as_str()) {
                        let hint = format_suggestions(suggest_similar(
                            h_name,
                            &hierarchy_names.iter().copied().collect::<Vec<_>>(),
                        ));
                        anyhow::bail!(
                            "Field '{type_name}.{field_name}' references undefined hierarchy \
                             '{h_name}'{hint}"
                        );
                    }
                }
            }
        }

        Ok(())
    }

    /// Convert to intermediate schema format (compatible with language-generated types.json)
    ///
    /// # Panics
    ///
    /// Panics if serializing an
    /// [`IntermediateArgument`](crate::schema::intermediate::IntermediateArgument) fails. That
    /// struct holds only strings, bools and `serde_json::Value`s, none of which can
    /// error, so the panic is unreachable — it is an assertion rather than a failure mode. The
    /// arguments are serialized *through* the typed struct precisely so their wire keys cannot
    /// drift from the ones the consumer reads (#756).
    pub fn to_intermediate_schema(&self) -> serde_json::Value {
        let mut types_json = serde_json::Map::new();

        for (type_name, type_def) in &self.types {
            // One emitter for every TOML path (#959, widened to the whole type by #1266).
            // `merge_values` reshapes the field array back into a map on its object
            // branch, so emitting the array form here is not a behaviour change.
            types_json.insert(type_name.clone(), type_def.to_intermediate_json(type_name));
        }

        let mut queries_json = serde_json::Map::new();

        for (query_name, query_def) in &self.queries {
            let args: Vec<serde_json::Value> = query_def
                .args
                .iter()
                .map(|arg| {
                    // Serialized from the typed intermediate form so the wire keys are the
                    // ones the consumer reads. The hand-written `args`/`required` literal
                    // this replaces never bound (#756).
                    serde_json::to_value(crate::schema::intermediate::IntermediateArgument::from(
                        arg,
                    ))
                    .expect(
                        "IntermediateArgument holds only strings, bools and JSON values, \
                             so serializing it cannot fail",
                    )
                })
                .collect();

            queries_json.insert(
                query_name.clone(),
                serde_json::json!({
                    "name": query_name,
                    "return_type": query_def.return_type,
                    "returns_list": query_def.return_array,
                    "sql_source": query_def.sql_source,
                    "description": query_def.description,
                    "arguments": args,
                }),
            );
        }

        serde_json::json!({
            "types": types_json,
            "queries": queries_json,
        })
    }
}

/// Refuse a rate-limit window of zero seconds, or an endpoint budget of zero requests.
///
/// A zero window divides the budget by nothing, and a zero budget refuses every request to
/// the endpoint for good; neither is a setting anyone means.
///
/// # Errors
///
/// Returns an error naming the first such key.
fn refuse_unusable_rate_limit_budgets(
    rl: &fraiseql_core::schema::RateLimitingSecurityConfig,
) -> Result<()> {
    for (name, window) in [
        ("auth_start_window_secs", rl.auth_start_window_secs),
        ("auth_callback_window_secs", rl.auth_callback_window_secs),
        ("auth_refresh_window_secs", rl.auth_refresh_window_secs),
        ("auth_logout_window_secs", rl.auth_logout_window_secs),
        ("auth_otp_send_window_secs", rl.auth_otp_send_window_secs),
        ("auth_otp_verify_window_secs", rl.auth_otp_verify_window_secs),
        ("auth_password_window_secs", rl.auth_password_window_secs),
        ("auth_anonymous_signup_window_secs", rl.auth_anonymous_signup_window_secs),
        ("failed_login_lockout_secs", rl.failed_login_lockout_secs),
    ] {
        if window == 0 {
            anyhow::bail!("[security.rate_limiting] {name} must be positive");
        }
    }
    for (name, budget) in [
        ("auth_start_max_requests", rl.auth_start_max_requests),
        ("auth_callback_max_requests", rl.auth_callback_max_requests),
        ("auth_refresh_max_requests", rl.auth_refresh_max_requests),
        ("auth_logout_max_requests", rl.auth_logout_max_requests),
        ("auth_otp_send_max_requests", rl.auth_otp_send_max_requests),
        ("auth_otp_verify_max_requests", rl.auth_otp_verify_max_requests),
        ("auth_password_max_requests", rl.auth_password_max_requests),
        ("auth_anonymous_signup_max_requests", rl.auth_anonymous_signup_max_requests),
        ("failed_login_max_attempts", rl.failed_login_max_attempts),
    ] {
        if budget == 0 {
            anyhow::bail!(
                "[security.rate_limiting] {name} must be at least 1; setting it to 0 blocks all \
                 requests permanently"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
#[cfg(test)]
#[path = "toml_1_1_tests.rs"]
mod toml_1_1_tests;
