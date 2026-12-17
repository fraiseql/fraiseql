//! Intermediate Schema Format
//!
//! Language-agnostic schema representation that all language libraries output.
//! See `docs/architecture/intermediate-schema.md` for full specification.

pub mod advanced_types;
pub mod analytics;
pub mod drift_guard;
pub mod fragments;
pub mod json_schema;
pub mod operations;
pub mod subscriptions;
pub mod types;

pub use advanced_types::{
    IntermediateInputField, IntermediateInputObject, IntermediateInterface, IntermediateUnion,
};
pub use analytics::{
    IntermediateAggregateQuery, IntermediateDimensionPath, IntermediateDimensions,
    IntermediateFactTable, IntermediateFilter, IntermediateMeasure,
};
pub use drift_guard::{drifted_keys, reject_drifted_keys};
pub use fragments::{
    IntermediateAppliedDirective, IntermediateDirective, IntermediateFragment,
    IntermediateFragmentField, IntermediateFragmentFieldDef,
};
use fraiseql_core::schema::{
    DebugConfig, McpConfig, NamingConvention, RestConfig, SessionVariablesConfig,
    SubscriptionsConfig, ValidationConfig,
};
pub use operations::{
    IntermediateArgument, IntermediateAutoParams, IntermediateInjectDefaults, IntermediateMutation,
    IntermediateQuery, IntermediateQueryDefaults, IntermediateRest,
};
use serde::{Deserialize, Serialize};
pub use subscriptions::{
    IntermediateFilterCondition, IntermediateObserver, IntermediateObserverAction,
    IntermediateRetryConfig, IntermediateSubscription, IntermediateSubscriptionFilter,
};
pub use types::{
    IntermediateDeprecation, IntermediateEnum, IntermediateEnumValue, IntermediateField,
    IntermediatePeriod, IntermediatePeriodFlags, IntermediateRelationship, IntermediateScalar,
    IntermediateType,
};

/// The `[functions]` settings lowered into the intermediate schema (#1325).
///
/// Typed rather than a raw `serde_json::Value` so a misspelled key is a compile
/// error naming it, not an empty default — the `#847` lesson applied to the newest
/// section rather than only to the ones that had already gone wrong.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IntermediateFunctionsConfig {
    /// Where the function modules live. Unset ⇒ the compiler's `functions/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module_dir: Option<std::path::PathBuf>,

    /// The directory functions import shared modules from. Unset ⇒ no imports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_dir: Option<std::path::PathBuf>,

    /// Which dead-letter store backs function dispatch (#598).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dlq_store: Option<String>,
}

/// Intermediate schema - universal format from all language libraries
///
/// # `deny_unknown_fields` is the load-bearing attribute on this struct
///
/// Every field below carries `#[serde(default)]`, because an SDK legitimately omits most of
/// them. Without `deny_unknown_fields`, that combination means **any** key the compiler does
/// not read binds to an empty default and the compile reports success. That is not a
/// hypothetical: it is the mechanism behind nine separate shipped defects.
///
/// * `#847` — seven SDKs emitted `inject_defaults`; the compiler had never heard of the key. An
///   operator configuring a project-wide tenant predicate got `✓ Schema compiled successfully` and
///   not one operation with a tenant filter.
/// * `#848` — four SDKs emitted `is_input`; the type compiled as an *output* type and the served
///   schema violated GraphQL §3.10.
/// * `#756` — the merger wrote `args`/`required`, this struct read `arguments`/`nullable`. Every
///   TOML-declared operation argument disappeared.
/// * `#806`/`#807` — `inject` vs `inject_params`, and five spellings of `requires_scope`. Queries
///   compiled with no tenant predicate; gated fields compiled as public.
///
/// In each case the *author was explicit* and the compiler was silent. Denying unknown
/// fields converts every one of those into an error naming the offending key, and — the
/// point of putting it here rather than patching each instance — it does the same for the
/// tenth key, which has not been invented yet.
///
/// Consequence to accept deliberately: a key an SDK emits that this struct does not declare
/// now **fails the compile**. That is the intended breaking change. A producer emitting a
/// key no consumer reads was never doing anything; now it says so.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IntermediateSchema {
    /// The JSON Schema the document is written against, for an editor to check it with
    /// (`docs/schemas/fraiseql-authoring.schema.json` at a release). The compiler reads
    /// nothing from it and does not write it out.
    #[serde(rename = "$schema", default, skip_serializing)]
    pub json_schema: Option<String>,

    /// Schema format version
    #[serde(default = "default_version")]
    pub version: String,

    /// GraphQL object types
    #[serde(default)]
    pub types: Vec<IntermediateType>,

    /// GraphQL enum types
    #[serde(default)]
    pub enums: Vec<IntermediateEnum>,

    /// GraphQL input object types
    #[serde(default)]
    pub input_types: Vec<IntermediateInputObject>,

    /// GraphQL interface types (per GraphQL spec §3.7)
    #[serde(default)]
    pub interfaces: Vec<IntermediateInterface>,

    /// GraphQL union types (per GraphQL spec §3.10)
    #[serde(default)]
    pub unions: Vec<IntermediateUnion>,

    /// GraphQL queries
    #[serde(default)]
    pub queries: Vec<IntermediateQuery>,

    /// GraphQL mutations
    #[serde(default)]
    pub mutations: Vec<IntermediateMutation>,

    /// GraphQL subscriptions
    #[serde(default)]
    pub subscriptions: Vec<IntermediateSubscription>,

    /// GraphQL fragments (reusable field selections)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fragments: Option<Vec<IntermediateFragment>>,

    /// GraphQL directive definitions (custom directives)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directives: Option<Vec<IntermediateDirective>>,

    /// Analytics fact tables (optional)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fact_tables: Option<Vec<IntermediateFactTable>>,

    /// Analytics aggregate queries (optional)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aggregate_queries: Option<Vec<IntermediateAggregateQuery>>,

    /// Observer definitions (database change event listeners)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observers: Option<Vec<IntermediateObserver>>,

    /// Scheduled ingress source definitions (#573) — the dual of `observers`.
    /// Reuses the compiled [`SourceDefinition`](fraiseql_core::schema::`SourceDefinition`)
    /// shape directly (it already carries serde defaults); the converter copies them
    /// into the compiled schema.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sources: Option<Vec<fraiseql_core::schema::SourceDefinition>>,

    /// Serverless function definitions (#1325) — the authoring dual of the compiled
    /// `functions` section.
    ///
    /// Reuses the runtime shape
    /// ([`FunctionDefinition`](fraiseql_functions::FunctionDefinition)) directly, as
    /// `sources` does, so an authored declaration and the one the server dispatches
    /// are the same struct. The compiler pairs this list with the `[functions]` TOML
    /// group (`module_dir`, `dlq_store`) to emit the compiled section; the two halves
    /// have one owner each and neither may set the other's keys.
    ///
    /// Before #1325 nothing could write this section: `IntermediateSchema` had no
    /// field for it, so the only way to ship a function was to hand-edit
    /// `schema.compiled.json` — which the next `fraiseql compile` overwrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub functions: Option<Vec<fraiseql_functions::FunctionDefinition>>,

    /// Functions settings from the `[functions]` TOML table (#1325).
    ///
    /// **Injected by the merger, never present in `schema.json`** — the same
    /// arrangement `query_defaults` has. The compiler pairs it with
    /// [`functions`](Self::functions) to emit the compiled section: the definitions
    /// are schema and these are deployment settings, one owner each
    /// (`docs/architecture/config-vs-settings.md`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub functions_config: Option<IntermediateFunctionsConfig>,

    /// Custom scalar type definitions
    ///
    /// Defines custom GraphQL scalar types with validation rules.
    /// Custom scalars can be defined in Python, `TypeScript`, Java, Go, and Rust SDKs,
    /// and are compiled into the CompiledSchema's `CustomTypeRegistry`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_scalars: Option<Vec<IntermediateScalar>>,

    /// Security configuration (from fraiseql.toml)
    /// Compiled from the security section of fraiseql.toml at compile time.
    /// Optional - if not provided, defaults are used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub security: Option<serde_json::Value>,

    /// PKCE OAuth-client configuration (the `[auth]` PKCE group, #621).
    ///
    /// The TOML merger emits the compiled `auth` object here (`discovery_url`,
    /// `client_id`, `client_secret_env`, `server_redirect_uri`); the converter
    /// carries it verbatim into `CompiledSchema.auth`. `None` when the group is
    /// absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<serde_json::Value>,

    /// Observers/event system configuration (from fraiseql.toml).
    ///
    /// Contains backend connection settings (redis_url, nats_url, etc.) compiled
    /// from the `[observers]` TOML section. Embedded verbatim into the compiled schema.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observers_config: Option<serde_json::Value>,

    /// Federation configuration.
    ///
    /// Two authoring workflows feed this field:
    /// - The TOML merger embeds the `[federation]` section under `federation_config`.
    /// - Language SDKs (e.g. the Python SDK's `export_schema(federation=...)`) emit the block
    ///   under the top-level `federation` key in `schema.json`; the `alias` binds it here so the
    ///   legacy JSON workflow does not silently drop it.
    ///
    /// Carried verbatim by the converter into `CompiledSchema.federation`.
    #[serde(default, alias = "federation", skip_serializing_if = "Option::is_none")]
    pub federation_config: Option<serde_json::Value>,

    /// WebSocket subscription configuration (hooks, limits).
    ///
    /// Compiled from the `[subscriptions]` TOML section. Embedded verbatim into
    /// the compiled schema for server-side consumption.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscriptions_config: Option<SubscriptionsConfig>,

    /// Query validation config (depth/complexity limits).
    ///
    /// Compiled from `[validation]` in `fraiseql.toml`. Embedded into the compiled
    /// schema for server-side consumption.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation_config: Option<ValidationConfig>,

    /// Debug/development configuration.
    ///
    /// Compiled from `[debug]` in `fraiseql.toml`. Embedded into the compiled
    /// schema for server-side consumption.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub debug_config: Option<DebugConfig>,

    /// MCP (Model Context Protocol) server configuration.
    ///
    /// Compiled from `[mcp]` in `fraiseql.toml`. Embedded into the compiled
    /// schema for server-side consumption.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_config: Option<McpConfig>,

    /// REST transport configuration.
    ///
    /// Compiled from `[rest]` in `fraiseql.toml`. Embedded into the compiled
    /// schema for server-side consumption.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rest_config: Option<RestConfig>,

    /// gRPC transport configuration.
    ///
    /// Compiled from `[grpc]` in `fraiseql.toml`. Embedded verbatim into the compiled
    /// schema, whose `grpc_config` gates the transport (#780).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grpc_config: Option<fraiseql_core::schema::GrpcConfig>,

    /// Global auto-param defaults for list queries (injected from TOML by the merger).
    ///
    /// Never present in `schema.json` — populated at compile time from `[query_defaults]`
    /// in `fraiseql.toml`. Used by the converter to resolve per-query `auto_params`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_defaults: Option<IntermediateQueryDefaults>,

    /// Project-wide default injected parameters, from `[inject_defaults]`.
    ///
    /// Emitted as a top-level key by seven SDKs' `ConfigLoader`s and consumed by the
    /// converter. See [`IntermediateInjectDefaults`] for the precedence rules and for why
    /// the merge happens after `[tenancy]` validation rather than before it
    /// (#847).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inject_defaults: Option<IntermediateInjectDefaults>,

    /// Naming convention for GraphQL operation names.
    ///
    /// Compiled from `fraiseql.toml` top-level `naming_convention` setting.
    #[serde(default)]
    pub naming_convention: NamingConvention,

    /// Session variable injection configuration.
    ///
    /// When populated, the executor calls `set_config()` before each query and
    /// mutation to inject per-request values (JWT claims, HTTP headers, or literals)
    /// as `PostgreSQL` transaction-scoped settings.
    ///
    /// Embedded verbatim from the `session_variables` key in `schema.json`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_variables: Option<SessionVariablesConfig>,

    /// The request locale (`[locale]`, #1512), carried from `fraiseql.toml`. Validated by the
    /// same `LocaleConfig::validate` the server runs at load.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locale: Option<fraiseql_core::schema::LocaleConfig>,

    /// The project's period settings (`[periods]`), carried from `fraiseql.toml`: the zone a
    /// row with none of its own is read in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub periods: Option<fraiseql_core::schema::PeriodsConfig>,

    /// Accent-insensitive string filters (`[accent_insensitive]`), carried from
    /// `fraiseql.toml`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accent_insensitive: Option<fraiseql_core::schema::AccentInsensitiveConfig>,

    /// Hierarchy definitions for ID-based ltree operators.
    ///
    /// Compiled from the `[hierarchies]` TOML section. Maps hierarchy names
    /// to table/path_column pairs for subquery generation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hierarchies_config: Option<fraiseql_core::schema::HierarchiesConfig>,

    /// Changelog GraphQL-exposure configuration.
    ///
    /// Compiled from the `[changelog]` TOML section by the merger. Drives the
    /// converter's injection of the `EntityChangeLog` / `TransportCheckpoint`
    /// types and their operations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changelog_config: Option<fraiseql_core::schema::ChangelogConfig>,
}

fn default_version() -> String {
    "2.0.0".to_string()
}

#[cfg(test)]
mod tests;

impl IntermediateSchema {
    /// The copy of a runtime section this document carries under `key`, as JSON: one of
    /// [`RUNTIME_SECTIONS`](crate::config::toml_schema::runtime_sections::RUNTIME_SECTIONS).
    ///
    /// # Errors
    ///
    /// When the section does not serialize, which no declared section does.
    pub(crate) fn runtime_section(&self, key: &str) -> anyhow::Result<Option<serde_json::Value>> {
        fn json<T: serde::Serialize>(
            section: Option<&T>,
        ) -> anyhow::Result<Option<serde_json::Value>> {
            Ok(section.map(serde_json::to_value).transpose()?)
        }
        match key {
            "federation_config" => Ok(self.federation_config.clone()),
            "auth" => Ok(self.auth.clone()),
            "subscriptions_config" => json(self.subscriptions_config.as_ref()),
            "validation_config" => json(self.validation_config.as_ref()),
            "debug_config" => json(self.debug_config.as_ref()),
            "mcp_config" => json(self.mcp_config.as_ref()),
            "rest_config" => json(self.rest_config.as_ref()),
            "grpc_config" => json(self.grpc_config.as_ref()),
            "changelog_config" => json(self.changelog_config.as_ref()),
            "hierarchies_config" => json(self.hierarchies_config.as_ref()),
            "query_defaults" => json(self.query_defaults.as_ref()),
            _ => Ok(None),
        }
    }

    /// Set the runtime section under `key` to `value`.
    ///
    /// # Errors
    ///
    /// When `value` does not have the section's shape.
    pub(crate) fn set_runtime_section(
        &mut self,
        key: &str,
        value: serde_json::Value,
    ) -> anyhow::Result<()> {
        use anyhow::Context as _;
        let shape = || format!("`{key}` does not have its section's shape");
        match key {
            "federation_config" => self.federation_config = Some(value),
            "auth" => self.auth = Some(value),
            "subscriptions_config" => {
                self.subscriptions_config =
                    Some(serde_json::from_value(value).with_context(shape)?);
            },
            "validation_config" => {
                self.validation_config = Some(serde_json::from_value(value).with_context(shape)?);
            },
            "debug_config" => {
                self.debug_config = Some(serde_json::from_value(value).with_context(shape)?);
            },
            "mcp_config" => {
                self.mcp_config = Some(serde_json::from_value(value).with_context(shape)?);
            },
            "rest_config" => {
                self.rest_config = Some(serde_json::from_value(value).with_context(shape)?);
            },
            "grpc_config" => {
                self.grpc_config = Some(serde_json::from_value(value).with_context(shape)?);
            },
            "changelog_config" => {
                self.changelog_config = Some(serde_json::from_value(value).with_context(shape)?);
            },
            "hierarchies_config" => {
                self.hierarchies_config = Some(serde_json::from_value(value).with_context(shape)?);
            },
            "query_defaults" => {
                self.query_defaults = Some(serde_json::from_value(value).with_context(shape)?);
            },
            _ => anyhow::bail!("`{key}` is not a runtime section"),
        }
        Ok(())
    }
}
