//! Runtime query executor - executes compiled queries.
//!
//! # Architecture
//!
//! The runtime loads a `CompiledSchema` and executes incoming GraphQL queries by:
//! 1. Parsing the GraphQL query
//! 2. Matching it to a compiled query template
//! 3. Binding variables
//! 4. Executing the pre-compiled SQL
//! 5. Projecting JSONB results to GraphQL response
//!
//! # Key Concepts
//!
//! - **Zero runtime compilation**: All SQL is pre-compiled
//! - **Pattern matching**: Match incoming query structure to templates
//! - **Variable binding**: Safe parameter substitution
//! - **Result projection**: JSONB → GraphQL JSON transformation
//!
//! # Example
//!
//! ```no_run
//! // Requires: a compiled schema file and a live PostgreSQL database.
//! // See: tests/integration/ for runnable examples.
//! use fraiseql_core::runtime::Executor;
//! use fraiseql_core::schema::CompiledSchema;
//! use fraiseql_core::db::postgres::PostgresAdapter;
//! use std::sync::Arc;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! # let schema_json = r#"{"types":[],"queries":[]}"#;
//! // Load compiled schema
//! let schema = CompiledSchema::from_json(schema_json, false)?;
//!
//! // Create executor with a concrete adapter implementation
//! let adapter = Arc::new(PostgresAdapter::new("postgresql://localhost/mydb").await?);
//! let executor = Executor::new(schema, adapter);
//!
//! // Execute GraphQL query
//! let query = r#"query { users { id name } }"#;
//! let result = executor.execute(query, None).await?;
//!
//! println!("{}", result);
//! # Ok(())
//! # }
//! ```

pub mod after_mutation;
mod aggregate_parser;
mod aggregate_projector;
pub mod aggregation;
/// Argument-name validation for a root field (GraphQL § 5.4.1).
mod argument_validation;
/// Argument-value validation for a root field (GraphQL § 5.6.1, § 5.8.5, § 6.1.2).
mod argument_value_validation;
mod big_int;
pub mod cascade;
pub(crate) mod completion;
mod decimal_shape;
mod embed_selection;
mod enum_coercion;
mod executor;
pub(crate) use executor::NestedPages;
#[cfg(test)]
pub(crate) use executor::test_support;
mod explain;
pub mod field_filter;
mod input_defaults;
pub mod jsonb_strategy;
mod locale_argument;
mod localized_input;
mod matcher;
pub mod mutation_result;
pub(crate) mod native_columns;
pub mod notices;
mod omitted_input_fields;
pub mod period;
mod planner;
pub(crate) mod projection;
pub mod query_function;
pub mod relay;
mod request_locale;
mod session_headers;
pub mod subscription;
/// Variable-definition validation for the executed operation (GraphQL § 5.8.3).
mod variable_position;
mod variable_usage;
#[cfg(test)]
mod variable_usage_tests;
mod variable_validation;
pub mod window;
mod window_parser;
mod window_projector;
pub mod write_gate;

use std::sync::Arc;

pub use after_mutation::{
    AfterMutationObserver, CommittedMutation, current_dispatch_depth, dispatched_at,
};
pub use aggregate_parser::AggregateQueryParser;
pub use aggregate_projector::AggregationProjector;
pub use aggregation::{AggregationSqlGenerator, ParameterizedAggregationSql};
pub use argument_validation::validate_argument_names;
pub use argument_value_validation::{
    check_scalar_value, validate_argument_values, validate_enum_argument_literals,
    validate_enum_variable_values, validate_mutation_argument_values, validate_resolved_arguments,
    validate_variable_values,
};
pub use big_int::{big_int_input, parse_big_int};
pub use completion::{CompletionRefused, id_value, temporal_refusal};
pub use decimal_shape::{DecimalIndex, is_decimal_digits};
pub use embed_selection::{CountSelection, EmbedSelection};
pub(crate) use enum_coercion::{coerce_enum_argument_object, coerce_enum_arguments};
pub(crate) use executor::field_type_to_where_type;
pub use executor::{
    // A subscriber's own read of an event's row.
    Change,
    DELIVERED_ROWS_BOUND,
    DELIVERED_ROWS_BYTES,
    DeliveredRows,
    Executor,
    JsonRowStream,
    MutationExecution,
    // A response a transport sends as it is, or serializes first.
    ResponseBody,
    // The row-shaped read's results (#1351). This list is enumerated, so a new
    // public item is invisible outside the crate until it is named here.
    RowRead,
    // One event as a subscriber's plan serves it (#1522).
    Served,
    // What a mutation's function may stamp (rulings AA 1, AG 2, AJ 1): one derivation for the
    // runner and the CLI's stamp lint.
    StampContract,
    StreamedRowRead,
    SubscriberReads,
    SubscriberRow,
    // A subscription's read plan (ruling AA 4).
    SubscriptionPlan,
    coerce_pagination_arg,
    enforce_max_offset,
    mutation::{WriteSelections, mutation_return_selections, mutation_write_cost},
    // Contract errors refused (ruling AJ 3), exported as a metric.
    mutation_contract_errors,
    pipeline::{extract_root_field_names, is_multi_root, multi_root_queries_total},
    // Exported so the admin SQL console's RLS preview (#962) resolves an
    // identity's session variables with the *same* function that sets them on a
    // real query. A preview computed by a second implementation is a preview of
    // that implementation.
    security::resolve_session_variables,
    suppressed_subscription_events,
};
pub use explain::{ExplainPlan, ExplainResult};
pub use field_filter::{
    FieldAccessResult, can_access_field, can_reference_field, classify_field_access, filter_fields,
    may_select_field,
};
pub(crate) use input_defaults::{
    apply_input_defaults, apply_input_defaults_to_object, takes_input_objects,
};
pub use jsonb_strategy::{JsonbOptimizationOptions, JsonbStrategy};
pub use locale_argument::translations;
pub(crate) use locale_argument::{
    LOCALE_ARGUMENT, mentions_locale_argument, resolve_locale_arguments, selection_chain,
    selection_chain_in, translations_read,
};
pub(crate) use localized_input::coerce_localized_arguments;
#[cfg(any(test, feature = "test-utils"))]
pub use matcher::document_checks_on_this_thread;
pub use matcher::{QueryMatch, QueryMatcher, suggest_similar, suggestions_for};
pub use mutation_result::{
    ConstraintMetadata, MutationErrorShapeCheck, mutation_error_shape_violations,
};
pub(crate) use omitted_input_fields::remove_omitted_input_fields;
pub use planner::{ExecutionPlan, PlannedProjection, QueryPlanner};
pub use projection::{
    FieldMapping, ProjectionMapper, ResultProjector, project_entity, stored_key_candidates,
};
pub(crate) use projection::{
    named_member, project_entity_paged, shape_projected, shape_unprojected_root,
};
pub use query_function::{QueryFunctionRequest, QueryFunctionResolver, RequestFunctionKind};
pub use request_locale::{
    localization_chain, localize, request_locale, scoped_request_locale, with_request_locale,
    with_request_locale_sync,
};
pub use session_headers::{
    MAX_SESSION_HEADER_BYTES, SessionHeaders, scoped_session_header, scoped_session_headers,
    with_session_headers, with_session_headers_sync,
};
pub use subscription::{
    ActiveSubscription, DeliveredEvent, DeliveryResult, KafkaAdapter, KafkaConfig,
    SubscriptionError, SubscriptionEvent, SubscriptionId, SubscriptionManager,
    SubscriptionOperation, SubscriptionPayload, TransportAdapter, TransportManager, WebhookAdapter,
    WebhookConfig, extract_rls_conditions, protocol,
};
pub use variable_position::{
    published_argument_type, type_name_argument, validate_variable_positions,
};
pub use variable_usage::{
    RootOperation, VariableUsage, collect_variable_usages, validate_variable_usages,
};
pub use variable_validation::{
    collect_variable_references, validate_variable_types, validate_variable_uses,
    validate_variables_used,
};
pub use write_gate::WriteGate;

/// Result of a bulk REST operation (collection-level PATCH/DELETE).
#[derive(Debug, Clone)]
pub struct BulkResult {
    /// Number of rows affected.
    pub affected_rows: u64,
    /// Entities returned when `Prefer: return=representation` is set.
    pub entities:      Option<Vec<serde_json::Value>>,
}
pub use window::{WindowSql, WindowSqlGenerator};
pub use window_parser::WindowQueryParser;
pub use window_projector::WindowProjector;

use crate::security::{
    Authorizer, BeforeMutationGate, FieldAuthorizer, QueryValidatorConfig, RLSPolicy,
};

/// Runtime configuration for the FraiseQL query executor.
///
/// Controls safety limits, security policies, and performance tuning. All settings
/// have production-safe defaults and can be overridden via the builder-style methods.
///
/// # Defaults
///
/// | Field | Default | Notes |
/// |-------|---------|-------|
/// | `cache_query_plans` | `true` | Caches parsed query plans for repeated queries |
/// | `query_validation` | `None` | Derived from compiled `[validation]` limits (#379) |
/// | `enable_tracing` | `false` | Emit `OpenTelemetry` spans for each query |
/// | `query_timeout_ms` | `30 000` | Hard limit; 0 disables the timeout |
/// | `rls_policy` | `None` | No row-level security |
/// | `authorizer` | `None` | No operation-level authorization |
/// | `before_mutation_gate` | `None` | No `before:mutation` enforcement |
/// | `query_function_resolver` | `None` | A function-backed root field refuses, by name |
/// | `after_mutation_observer` | `None` | No one is told a write committed |
/// | `write_gate` | `None` | Every write is admitted (no tenant storage quota) |
/// | `root_error_renderer` | `None` | A failing root's `errors` entry carries the error's text |
/// | `suggestions` | `true` | A refused name carries a "Did you mean" hint |
///
/// # Example
///
/// ```
/// use fraiseql_core::runtime::RuntimeConfig;
///
/// let config = RuntimeConfig {
///     enable_tracing: true,
///     query_timeout_ms: 5_000,
///     ..RuntimeConfig::default()
/// };
/// ```
///
/// `Clone` is derived (the trait-object fields are behind `Arc`) so a rebuild —
/// a hot-reload, a per-tenant executor — can start from the live config and
/// re-apply only what the new compiled schema owns, via
/// [`with_compiled_schema`](Self::with_compiled_schema).
#[derive(Clone)]
pub struct RuntimeConfig {
    /// Enable query plan caching.
    pub cache_query_plans: bool,

    /// Maximum number of rows a top-level `first`/`last`/`limit` argument may
    /// request, guarding against unbounded-pagination denial of service (#421):
    /// the top-level row count is the one knob that sizes the database result set
    /// and the serialized response. A request exceeding this is rejected with a
    /// [`crate::FraiseQLError::Validation`]. Default `Some(1000)`.
    ///
    /// It is also the default page: a GraphQL list read written without a page argument
    /// (at the root or nested) reads this many rows, and is scored at that size.
    /// `None` disables the ceiling and the default page with it: a list written without a
    /// page reads every row.
    pub max_page_size: Option<u32>,

    /// The deepest `offset` a client may page to (#1306): a deeper one is refused with a
    /// [`crate::FraiseQLError::Validation`] naming the relay connection, before any
    /// statement. `None` (the default) refuses none.
    pub max_offset: Option<u32>,

    /// The most (bucket, entity) cells an aggregate carrying a semi-additive measure forward
    /// may read (#1459): one index seek each. A request over more is refused before the
    /// measure is read. Schema-derived from the compiled `[validation]
    /// max_semi_additive_cells`, [`DEFAULT_MAX_SEMI_ADDITIVE_CELLS`] when unset.
    pub max_semi_additive_cells: u64,

    /// What a `nearest` search that returned fewer than `k` rows does (#1314):
    /// a notice (the default), a verified notice, or a refusal of a verified truncation.
    /// Operator-owned (the server's `vector_on_short_result`), like the vector scan settings.
    pub nearest_short_result: notices::ShortResultPolicy,

    /// Enable performance tracing.
    pub enable_tracing: bool,

    /// Optional row-level security (RLS) policy.
    /// When set, evaluates access rules based on `SecurityContext` to determine
    /// what rows a user can access (e.g., tenant isolation, owner-based access).
    pub rls_policy: Option<Arc<dyn RLSPolicy>>,

    /// Optional dynamic field-level authorizer.
    ///
    /// When set, fields marked policy-gated in the compiled schema
    /// ([`FieldDefinition::authorize`](crate::schema::FieldDefinition)) are passed to
    /// this authorizer per row, which returns an allow/deny decision based on the
    /// principal, the parent row, and the field arguments. Composes as a logical AND
    /// with the static `requires_scope` gate and is fail-closed (any error denies).
    /// See [`FieldAuthorizer`].
    pub field_authorizer: Option<Arc<dyn FieldAuthorizer>>,

    /// Optional dynamic operation-level authorizer.
    ///
    /// When set, every operation (query, mutation, subscription) is passed to this
    /// authorizer before dispatch, which returns an allow/deny decision based on the
    /// principal (or `None` when anonymous), the operation kind and name, and the
    /// request input. Composes as a logical AND with the static `requires_role` gate
    /// and is fail-closed (any error or raise denies with HTTP 403 / `FORBIDDEN`).
    /// See [`Authorizer`].
    pub authorizer: Option<Arc<dyn Authorizer>>,

    /// Query timeout in milliseconds (0 = no timeout).
    pub query_timeout_ms: u64,

    /// JSONB field optimization strategy options
    pub jsonb_optimization: JsonbOptimizationOptions,

    /// Optional query validation config.
    ///
    /// When `Some`, `QueryValidator` runs at the start of every
    /// `Executor::execute()` call, before any parsing or SQL dispatch.
    /// This provides `DoS` protection for direct `fraiseql-core` embedders that
    /// do not route through `fraiseql-server` (which already runs `RequestValidator`
    /// at the HTTP layer). Enforces: query size, depth, complexity, and alias count
    /// (alias amplification protection).
    ///
    /// When `None` (the default), the executor derives the gate from the
    /// compiled schema's declared `[validation]` limits at construction (#379),
    /// so an operator's declared bound binds on every transport that reaches
    /// the executor. An embedder that must disable validation despite declared
    /// schema limits can install an explicit all-`usize::MAX` config.
    pub query_validation: Option<QueryValidatorConfig>,

    /// Hard ceiling on a single operation's estimated cost (#379).
    ///
    /// **Schema-derived** — recomputed from the compiled
    /// `[security.cost_budget] per_request_max` on every
    /// [`with_compiled_schema`](Self::with_compiled_schema), never set by the
    /// caller. Enforced in the executor's dispatch alongside GATE-1, so the
    /// operator's declared ceiling binds on every transport that executes a
    /// GraphQL document — not only on `/graphql`.
    pub max_operation_cost: Option<u64>,

    /// Hard ceiling on the bytes a single read may deliver.
    ///
    /// **Schema-derived** — recomputed on every
    /// [`with_compiled_schema`](Self::with_compiled_schema), never set by the
    /// caller: the operator's
    /// [`operator_max_response_bytes`](Self::operator_max_response_bytes) when one is
    /// set, otherwise the compiled `[validation] max_response_bytes`.
    ///
    /// Unlike [`max_operation_cost`](Self::max_operation_cost) this is not scored
    /// before the database runs: what a read weighs is not recoverable from the
    /// request. It is resolved at the read chokepoint and charged on the rows that
    /// come back, so it binds on every transport that returns rows — documents,
    /// REST reads and exports, and both gRPC arms — and not only on the ones that
    /// carry a document to score. See
    /// [`ResponseBudget`](crate::security::ResponseBudget).
    pub max_response_bytes: Option<u64>,

    /// The operator's response-bytes ceiling (#1534): the server configuration's runtime
    /// `[validation] max_response_bytes`.
    ///
    /// **Caller-owned**, so a hot reload and every tenant executor built from this config
    /// keep it: when set, [`max_response_bytes`](Self::max_response_bytes) is this value on
    /// every [`with_compiled_schema`](Self::with_compiled_schema), whatever the compiled
    /// schema being applied declares. Before it existed the override was written straight
    /// into `max_response_bytes` at boot, and the first rebuild recomputed it from the schema
    /// alone. `None` leaves the compiled value in force.
    pub operator_max_response_bytes: Option<u64>,

    /// Emit structured `tracing` events for every successfully-executed mutation.
    ///
    /// When `true`, a `tracing::info!` event with target `"fraiseql::mutation_audit"` is
    /// emitted at the end of every successful `execute_mutation_query_with_security()` call.
    /// The event carries fields: `mutation_name`, `entity_type`, `operation`, `tenant_id`.
    ///
    /// **Zero-cost when disabled**: the guard `if !self.config.audit_mutations { return }`
    /// short-circuits before any string formatting or allocation occurs.
    ///
    /// Set to `true` when `audit_logging_enabled = true` in the compiled schema's
    /// `[security.enterprise]` section (threaded through `build_server` at startup).
    pub audit_mutations: bool,

    /// Global switch for the Change-Spine change-log outbox write (default `true`).
    ///
    /// When `true`, every successful state-changing mutation writes one
    /// `core.tb_entity_change_log` row in-transaction (the framework owns the
    /// write). Set `false` to disable the outbox **globally** — e.g. for an
    /// application that does not consume the Change Spine — so no mutation pays
    /// the write. The per-mutation
    /// [`MutationDefinition.changelog`](crate::schema::MutationDefinition) flag
    /// composes as a logical AND on top of this: a row is written only when the
    /// global switch is on **and** the mutation is not individually opted out.
    ///
    /// Sourced from `[changelog] write_enabled` in `fraiseql.toml`, which
    /// `FRAISEQL_CHANGELOG_ENABLED` (a boolean) replaces when set.
    pub changelog_enabled: bool,

    /// Validate-bind-without-commit mode for mutations (default `false`).
    ///
    /// When `true`, every state-changing mutation is executed inside a database
    /// transaction that is **rolled back** instead of committed: the function
    /// binds and runs (so constraints, triggers, and the `mutation_response`
    /// shape are all validated) but no writes persist and no change-log row is
    /// emitted. Powers the `fraiseql query --dry-run` CLI smoke check and the
    /// `doctor --runtime` mutation probes.
    ///
    /// A dry run is the same write in `WriteMode::DryRun` (ruling AA 6): the same
    /// transaction, session variables, outbox row and gate, ending in a rollback, and
    /// nothing that follows a commit follows it. Queries are unaffected (they never commit).
    pub dry_run_mutations: bool,

    /// Check a failed mutation's `error_detail.errors[]` (#1425): off by default, see
    /// [`MutationErrorShapeCheck`].
    ///
    /// Sourced from the server's `mutation_error_shape_check` key.
    pub mutation_error_shape_check: mutation_result::MutationErrorShapeCheck,

    /// What a mutation's typed error says about a violated constraint (#1531): the
    /// server's `mutation_constraint_metadata`. Operator-owned, so it survives a hot reload
    /// and binds every tenant.
    pub constraint_metadata: mutation_result::ConstraintMetadata,

    /// Response-size guards for the typed cascade surface (graphql-cascade
    /// `16_security`). A cascade mutation returning more affected entities than
    /// [`CascadeLimits::max_updated_entities`] is truncated with `truncated`
    /// metadata; one exceeding [`CascadeLimits::max_response_size_mb`] is
    /// rejected. Same DoS-guard family as [`max_page_size`](Self::max_page_size).
    pub cascade_limits: CascadeLimits,

    /// Optional `before:mutation` enforcement point (#1327).
    ///
    /// When set, every mutation the engine is about to execute is passed to this
    /// gate first — per root field, in document order, with the arguments the
    /// write will bind from (request variables merged with inline literals).
    /// The gate may let the write proceed, rewrite its arguments, or refuse it.
    /// Fail-closed: any error refuses the write.
    ///
    /// Enforced at `execute_mutation_impl`, the single point every mutation entry
    /// path converges on, so a transport cannot reach a write without passing it.
    /// See [`BeforeMutationGate`].
    pub before_mutation_gate: Option<Arc<dyn BeforeMutationGate>>,

    /// Optional resolver for function-backed root query fields (#1329).
    ///
    /// When a compiled query declares `function = "<name>"`, the engine asks this
    /// resolver for the field's data instead of reading a relation, then projects,
    /// field-filters and caches the answer exactly as it would a SQL-backed one.
    ///
    /// `None` means a function-backed field is **refused by name** rather than
    /// answered — an embedder who loaded a schema declaring one and wired no
    /// resolver has a field that cannot work, and the refusal says so. The stock
    /// binary wires one whenever the compiled schema carries a `functions` section,
    /// and #1326 already refuses to boot a build that cannot serve one.
    ///
    /// See [`QueryFunctionResolver`].
    pub query_function_resolver: Option<Arc<dyn QueryFunctionResolver>>,

    /// Optional observer told of every committed mutation (#1340, #1440).
    ///
    /// Called from `execute_mutation_impl` once per committed success, with the type the
    /// write produced and the full entity, so every transport fires the same
    /// `after:mutation` work and a failed write never does. See [`AfterMutationObserver`].
    pub after_mutation_observer: Option<Arc<dyn AfterMutationObserver>>,

    /// Optional gate every write passes before anything of it runs (#633): a tenant's
    /// storage quota. See [`WriteGate`].
    pub write_gate: Option<Arc<dyn WriteGate>>,

    /// Optional renderer for the `errors` entry of a failing root that the engine
    /// reports inside a response rather than as an `Err`.
    ///
    /// A mutation with more than one root reports a failing root as `null` plus an
    /// `errors` entry, and the response is still `Ok`, so the embedder's own error
    /// handling (sanitization above all) never sees that error. The renderer gives
    /// the entry the treatment a failed request gets; the engine adds its `path`.
    /// `None` renders `{"message": <the error's text>}`.
    pub root_error_renderer: Option<RootErrorRenderer>,

    /// Whether a refused name carries a "Did you mean" hint (#1717).
    ///
    /// A hint names the declared operations, arguments, variables, types and sort
    /// keys nearest the one a request misspelt, so a client with introspection off can
    /// still map the schema by probing. `false` withholds every hint and keeps the
    /// refusal. Operator-owned: the server resolves `suggestions_enabled` against the
    /// deployment, and a hot reload or a tenant's schema carries it through unchanged.
    pub suggestions: bool,
}

/// Renders an engine error as a GraphQL `errors` entry, without its `path`
/// (see [`RuntimeConfig::root_error_renderer`]).
pub type RootErrorRenderer =
    Arc<dyn Fn(&crate::error::FraiseQLError) -> serde_json::Value + Send + Sync>;

/// Response-size limits for the typed cascade surface, per the graphql-cascade
/// spec's security requirements (`specification/16_security.md`).
///
/// Defaults are the spec's: depth 3, 500 affected entities, 5 `MiB`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CascadeLimits {
    /// Maximum relationship depth a cascade may traverse (spec default `3`).
    pub max_depth:            usize,
    /// Maximum number of affected entities (`updated` + `deleted`) before the
    /// cascade is truncated and flagged `truncated` in its metadata (spec
    /// default `500`).
    pub max_updated_entities: usize,
    /// Maximum serialized cascade size in `MiB` before the mutation is rejected
    /// (spec default `5`). A value of `0` **disables** the size ceiling — set it
    /// only to intentionally lift the limit, never as an "unbounded" value reached
    /// by accident.
    pub max_response_size_mb: usize,
}

impl Default for CascadeLimits {
    fn default() -> Self {
        Self {
            max_depth:            3,
            max_updated_entities: 500,
            max_response_size_mb: 5,
        }
    }
}

impl std::fmt::Debug for RuntimeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeConfig")
            .field("cache_query_plans", &self.cache_query_plans)
            .field("max_page_size", &self.max_page_size)
            .field("max_offset", &self.max_offset)
            .field("max_semi_additive_cells", &self.max_semi_additive_cells)
            .field("nearest_short_result", &self.nearest_short_result)
            .field("enable_tracing", &self.enable_tracing)
            .field("rls_policy", &self.rls_policy.is_some())
            .field("field_authorizer", &self.field_authorizer.is_some())
            .field("authorizer", &self.authorizer.is_some())
            .field("query_timeout_ms", &self.query_timeout_ms)
            .field("jsonb_optimization", &self.jsonb_optimization)
            .field("query_validation", &self.query_validation)
            .field("max_operation_cost", &self.max_operation_cost)
            .field("max_response_bytes", &self.max_response_bytes)
            .field("operator_max_response_bytes", &self.operator_max_response_bytes)
            .field("audit_mutations", &self.audit_mutations)
            .field("changelog_enabled", &self.changelog_enabled)
            .field("dry_run_mutations", &self.dry_run_mutations)
            .field("mutation_error_shape_check", &self.mutation_error_shape_check)
            .field("constraint_metadata", &self.constraint_metadata)
            .field("cascade_limits", &self.cascade_limits)
            .field("before_mutation_gate", &self.before_mutation_gate.is_some())
            .field("query_function_resolver", &self.query_function_resolver.is_some())
            .field("after_mutation_observer", &self.after_mutation_observer.is_some())
            .field("write_gate", &self.write_gate.is_some())
            .field("root_error_renderer", &self.root_error_renderer.is_some())
            .field("suggestions", &self.suggestions)
            .finish()
    }
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            cache_query_plans:           true,
            max_page_size:               Some(1000),
            max_offset:                  None,
            max_semi_additive_cells:     DEFAULT_MAX_SEMI_ADDITIVE_CELLS,
            nearest_short_result:        notices::ShortResultPolicy::Signal,
            enable_tracing:              false,
            rls_policy:                  None,
            field_authorizer:            None,
            authorizer:                  None,
            query_timeout_ms:            30_000, // 30 second default timeout
            jsonb_optimization:          JsonbOptimizationOptions::default(),
            query_validation:            None,
            max_operation_cost:          None,
            max_response_bytes:          None,
            operator_max_response_bytes: None,
            audit_mutations:             false,
            changelog_enabled:           true,
            dry_run_mutations:           false,
            mutation_error_shape_check:  mutation_result::MutationErrorShapeCheck::Off,
            constraint_metadata:         mutation_result::ConstraintMetadata::Identifier,
            cascade_limits:              CascadeLimits::default(),
            before_mutation_gate:        None,
            query_function_resolver:     None,
            after_mutation_observer:     None,
            write_gate:                  None,
            root_error_renderer:         None,
            suggestions:                 true,
        }
    }
}

impl RuntimeConfig {
    /// Configure row-level security (RLS) policy for access control.
    ///
    /// When set, the executor will evaluate the RLS policy before executing queries,
    /// applying WHERE clause filters based on the user's `SecurityContext`.
    ///
    /// # Example
    ///
    /// ```rust
    /// use fraiseql_core::runtime::RuntimeConfig;
    /// use fraiseql_core::security::DefaultRLSPolicy;
    /// use std::sync::Arc;
    ///
    /// let config = RuntimeConfig::default()
    ///     .with_rls_policy(Arc::new(DefaultRLSPolicy::new()));
    /// ```
    #[must_use = "builder method returns modified builder"]
    pub fn with_rls_policy(mut self, policy: Arc<dyn RLSPolicy>) -> Self {
        self.rls_policy = Some(policy);
        self
    }

    /// Configure a dynamic field-level authorizer.
    ///
    /// When set, fields marked policy-gated in the compiled schema
    /// ([`FieldDefinition::authorize`](crate::schema::FieldDefinition)) are evaluated
    /// per row by this authorizer. The decision composes as a logical AND with the
    /// static `requires_scope` gate and is fail-closed (any error or raise denies
    /// with HTTP 403 / `FORBIDDEN`). Parallel to [`with_rls_policy`](Self::with_rls_policy).
    ///
    /// # Example
    ///
    /// ```rust
    /// use fraiseql_core::runtime::RuntimeConfig;
    /// use fraiseql_core::security::{
    ///     FieldAuthorizer, FieldAuthzRequest, FieldAuthzDecision,
    /// };
    /// use fraiseql_core::error::Result;
    /// use std::sync::Arc;
    ///
    /// struct AllowAll;
    /// impl FieldAuthorizer for AllowAll {
    ///     fn authorize_field(&self, _req: &FieldAuthzRequest<'_>) -> Result<FieldAuthzDecision> {
    ///         Ok(FieldAuthzDecision::Allow)
    ///     }
    /// }
    ///
    /// let config = RuntimeConfig::default().with_field_authorizer(Arc::new(AllowAll));
    /// ```
    #[must_use = "builder method returns modified builder"]
    pub fn with_field_authorizer(mut self, authorizer: Arc<dyn FieldAuthorizer>) -> Self {
        self.field_authorizer = Some(authorizer);
        self
    }

    /// Override the cascade response-size limits (graphql-cascade `16_security`).
    #[must_use = "builder method returns modified builder"]
    pub const fn with_cascade_limits(mut self, limits: CascadeLimits) -> Self {
        self.cascade_limits = limits;
        self
    }

    /// Configure a dynamic operation-level authorizer.
    ///
    /// When set, every operation (query, mutation, subscription) is passed to this
    /// authorizer before dispatch. The decision composes as a logical AND with the
    /// static `requires_role` gate and is fail-closed (any error or raise denies with
    /// HTTP 403 / `FORBIDDEN`). Parallel to
    /// [`with_field_authorizer`](Self::with_field_authorizer) and
    /// [`with_rls_policy`](Self::with_rls_policy).
    ///
    /// # Example
    ///
    /// ```rust
    /// use fraiseql_core::runtime::RuntimeConfig;
    /// use fraiseql_core::security::{Authorizer, AuthzRequest, AuthzDecision};
    /// use fraiseql_core::error::Result;
    /// use std::sync::Arc;
    ///
    /// struct AllowAll;
    /// impl Authorizer for AllowAll {
    ///     fn authorize(&self, _req: &AuthzRequest<'_>) -> Result<AuthzDecision> {
    ///         Ok(AuthzDecision::Allow)
    ///     }
    /// }
    ///
    /// let config = RuntimeConfig::default().with_authorizer(Arc::new(AllowAll));
    /// ```
    #[must_use = "builder method returns modified builder"]
    pub fn with_authorizer(mut self, authorizer: Arc<dyn Authorizer>) -> Self {
        self.authorizer = Some(authorizer);
        self
    }

    /// Configure the `before:mutation` enforcement point (#1327).
    ///
    /// When set, every mutation the engine executes is adjudicated by this gate
    /// first — per root field, in document order, with the arguments the write
    /// will bind from. It may proceed, rewrite the arguments, or refuse. Installed
    /// at `execute_mutation_impl`, the chokepoint every transport converges on, so
    /// no route can execute a write without running it. Fail-closed: any error
    /// refuses the write.
    ///
    /// # Example
    ///
    /// ```rust
    /// use fraiseql_core::runtime::RuntimeConfig;
    /// use fraiseql_core::security::{
    ///     BeforeMutationGate, BeforeMutationOutcome, BeforeMutationRequest,
    /// };
    /// use fraiseql_core::error::Result;
    /// use std::sync::Arc;
    ///
    /// struct AllowAll;
    ///
    /// #[async_trait::async_trait]
    /// impl BeforeMutationGate for AllowAll {
    ///     async fn before_mutation(
    ///         &self,
    ///         _req: &BeforeMutationRequest<'_>,
    ///     ) -> Result<BeforeMutationOutcome> {
    ///         Ok(BeforeMutationOutcome::Proceed)
    ///     }
    /// }
    ///
    /// let config = RuntimeConfig::default().with_before_mutation_gate(Arc::new(AllowAll));
    /// ```
    #[must_use = "builder method returns modified builder"]
    pub fn with_before_mutation_gate(mut self, gate: Arc<dyn BeforeMutationGate>) -> Self {
        self.before_mutation_gate = Some(gate);
        self
    }

    /// Register the resolver for function-backed root query fields (#1329).
    ///
    /// Parallel to [`with_before_mutation_gate`](Self::with_before_mutation_gate).
    /// Without one, a query declaring `function = "<name>"` is refused by name
    /// rather than answered.
    #[must_use]
    pub fn with_query_function_resolver(
        mut self,
        resolver: Arc<dyn QueryFunctionResolver>,
    ) -> Self {
        self.query_function_resolver = Some(resolver);
        self
    }

    /// Register the observer told of every committed mutation (#1340, #1440).
    ///
    /// Parallel to [`with_before_mutation_gate`](Self::with_before_mutation_gate): one
    /// slot on the config, consulted at the write chokepoint every transport converges on.
    #[must_use]
    pub fn with_after_mutation_observer(
        mut self,
        observer: Arc<dyn AfterMutationObserver>,
    ) -> Self {
        self.after_mutation_observer = Some(observer);
        self
    }

    /// Install the gate every write passes before anything of it runs (#633).
    #[must_use]
    pub fn with_write_gate(mut self, gate: Arc<dyn WriteGate>) -> Self {
        self.write_gate = Some(gate);
        self
    }

    /// Register the renderer for a failing root's in-response `errors` entry.
    ///
    /// Parallel to [`with_before_mutation_gate`](Self::with_before_mutation_gate). See
    /// [`root_error_renderer`](Self::root_error_renderer).
    #[must_use]
    pub fn with_root_error_renderer(mut self, renderer: RootErrorRenderer) -> Self {
        self.root_error_renderer = Some(renderer);
        self
    }

    /// Build a [`RuntimeConfig`] from a compiled schema, applying every
    /// schema-derived runtime setting that an executor must honor.
    ///
    /// This is the **single seam** every server entry point routes through so
    /// the config can never drift by constructor (H16): `Server::new`,
    /// `with_relay_pagination`, and `with_flight_service` previously built the
    /// executor with [`RuntimeConfig::default`], silently dropping the
    /// compiled audit-logging flag, the #421 page-size ceiling, and the
    /// change-log toggle, and skipping the schema-format-version check.
    ///
    /// Applied in order:
    /// 1. **Schema-format-version validation** — a legacy schema (no version) warns; an
    ///    incompatible future version is rejected. Coupling the check into the constructor means a
    ///    caller cannot obtain a config while skipping the validation.
    /// 2. **Audit logging** — `audit_mutations` from the compiled `[security.enterprise]
    ///    audit_logging_enabled`.
    /// 3. **Page-size and offset ceilings (#421, #1306)** — `FRAISEQL_MAX_PAGE_SIZE` and
    ///    `FRAISEQL_MAX_OFFSET` override the compiled `[validation]` keys, and take the same
    ///    values: a positive integer.
    /// 4. **Change-log outbox toggle** — `FRAISEQL_CHANGELOG_ENABLED`, a boolean, replaces the
    ///    compiled `[changelog] write_enabled` (default `true`).
    ///
    /// # Errors
    ///
    /// Returns the validation message when the compiled schema was produced by
    /// a different fraiseql build (#1304), when `FRAISEQL_MAX_PAGE_SIZE` or
    /// `FRAISEQL_MAX_OFFSET` is set but is not a positive integer, or when
    /// `FRAISEQL_CHANGELOG_ENABLED` is set but is not a boolean.
    pub fn from_compiled_schema(schema: &crate::schema::CompiledSchema) -> Result<Self, String> {
        Self::default().with_compiled_schema(schema)
    }

    /// Re-apply every schema-derived setting on top of an existing config.
    ///
    /// [`from_compiled_schema`](Self::from_compiled_schema) is this method over
    /// [`Self::default`]. The split exists for **rebuilds**: a hot-reload must
    /// re-derive the settings the new compiled schema owns while preserving the
    /// ones the embedder installed programmatically (authorizers, RLS policy,
    /// field filter, validator). Reconstructing from `default()` on reload is
    /// what silently reverted audit logging, the page-size ceiling and the
    /// change-log toggle on every `SIGUSR1` (#750).
    ///
    /// # Errors
    ///
    /// Returns the validation message when the compiled schema was produced by
    /// a different fraiseql build (#1304), when `FRAISEQL_MAX_PAGE_SIZE` or
    /// `FRAISEQL_MAX_OFFSET` is set but is not a positive integer, or when
    /// `FRAISEQL_CHANGELOG_ENABLED` is set but is not a boolean.
    pub fn with_compiled_schema(
        self,
        schema: &crate::schema::CompiledSchema,
    ) -> Result<Self, String> {
        self.with_compiled_schema_from(schema, |var| std::env::var(var).ok())
    }

    /// [`with_compiled_schema`](Self::with_compiled_schema), reading the environment
    /// through `get_env`, so a test supplies variables without setting them on the
    /// process every other test reads.
    pub(crate) fn with_compiled_schema_from(
        self,
        schema: &crate::schema::CompiledSchema,
        get_env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, String> {
        schema.validate_producer_version()?;

        // Audit logging: security.enterprise.audit_logging_enabled.
        let audit_mutations = schema
            .security
            .as_ref()
            .and_then(|s| s.enterprise.as_ref())
            .is_some_and(|e| e.audit_logging_enabled);
        if audit_mutations {
            tracing::info!("Mutation audit logging enabled (target: fraiseql::mutation_audit)");
        }

        // #421: FRAISEQL_MAX_PAGE_SIZE > compiled [validation] max_page_size > default.
        let max_page_size = page_size_precedence(
            get_env("FRAISEQL_MAX_PAGE_SIZE").as_deref(),
            schema.validation_config.as_ref().and_then(|v| v.max_page_size),
        )?;

        // #1306: FRAISEQL_MAX_OFFSET > compiled [validation] max_offset > none.
        let max_offset = offset_precedence(
            get_env("FRAISEQL_MAX_OFFSET").as_deref(),
            schema.validation_config.as_ref().and_then(|v| v.max_offset),
        )?;

        // #1459: the compiled [validation] max_semi_additive_cells > default.
        let max_semi_additive_cells = schema
            .validation_config
            .as_ref()
            .and_then(|v| v.max_semi_additive_cells)
            .unwrap_or(DEFAULT_MAX_SEMI_ADDITIVE_CELLS);

        // Change-Spine outbox write toggle (default on): FRAISEQL_CHANGELOG_ENABLED
        // overrides the compiled [changelog] write_enabled.
        let changelog_enabled = changelog_precedence(
            get_env("FRAISEQL_CHANGELOG_ENABLED").as_deref(),
            schema.changelog.as_ref().map(|c| c.write_enabled),
        )?;
        if !changelog_enabled {
            tracing::info!(
                "Change-log outbox write disabled (FRAISEQL_CHANGELOG_ENABLED / [changelog] write_enabled)"
            );
        }

        // Exhaustive destructuring, deliberately without `..`: adding a field to
        // `RuntimeConfig` is a compile error here until it is classified as
        // schema-derived (recomputed above, so the binding is discarded) or
        // caller-owned (carried through unchanged). A `..Self::default()` tail
        // would instead make a new schema-derived field silently revert to its
        // default on every construction and every reload — the H16 drift this
        // seam exists to prevent, one level down.
        // Declaration order throughout (clippy::inconsistent_struct_constructor).
        // `_`-bound fields are the schema-derived ones, recomputed above; every
        // other field is caller-owned and carried through unchanged.
        // #379: the per-request cost ceiling is declared in the compiled
        // [security.cost_budget] and owned by the schema.
        let max_operation_cost = schema
            .security
            .as_ref()
            .and_then(|s| s.cost_budget.as_ref())
            .and_then(|c| c.per_request_max);

        // The response-bytes ceiling is declared in the compiled [validation], and the
        // operator may override it at runtime (#1534). The override is caller-owned and
        // carried through below; the compiled value is recomputed here. The ceiling in
        // force is the override when there is one, so neither a hot reload nor a tenant's
        // own schema can drop it.
        let compiled_max_response_bytes =
            schema.validation_config.as_ref().and_then(|v| v.max_response_bytes);

        let Self {
            cache_query_plans,
            max_page_size: _,           // schema-derived
            max_offset: _,              // schema-derived
            max_semi_additive_cells: _, // schema-derived
            nearest_short_result,
            enable_tracing,
            rls_policy,
            field_authorizer,
            authorizer,
            query_timeout_ms,
            jsonb_optimization,
            query_validation,
            max_operation_cost: _, // schema-derived
            max_response_bytes: _, // schema-derived
            operator_max_response_bytes,
            audit_mutations: _,   // schema-derived
            changelog_enabled: _, // schema-derived
            dry_run_mutations,
            mutation_error_shape_check,
            constraint_metadata,
            cascade_limits,
            before_mutation_gate,
            query_function_resolver,
            after_mutation_observer,
            write_gate,
            root_error_renderer,
            suggestions,
        } = self;

        Ok(Self {
            cache_query_plans,
            max_page_size,
            max_offset,
            max_semi_additive_cells,
            nearest_short_result,
            enable_tracing,
            rls_policy,
            field_authorizer,
            authorizer,
            query_timeout_ms,
            jsonb_optimization,
            query_validation,
            max_operation_cost,
            max_response_bytes: operator_max_response_bytes.or(compiled_max_response_bytes),
            operator_max_response_bytes,
            audit_mutations,
            changelog_enabled,
            dry_run_mutations,
            mutation_error_shape_check,
            constraint_metadata,
            cascade_limits,
            before_mutation_gate,
            query_function_resolver,
            after_mutation_observer,
            write_gate,
            root_error_renderer,
            suggestions,
        })
    }
}

/// The cells a semi-additive aggregate may carry forward by default (#1459).
///
/// Applies when the compiled `[validation]` sets none. Measured on PostgreSQL 18: about 3 µs
/// a cell (2,000 entities by 731 days, 1.46 M cells, in 4.5 s), so the default bounds such a
/// request near one second.
pub const DEFAULT_MAX_SEMI_ADDITIVE_CELLS: u64 = 250_000;

/// Resolve the offset ceiling (#1306) by precedence.
///
/// `env` is the raw `FRAISEQL_MAX_OFFSET` value when set. It overrides `compiled` (the
/// `[validation] max_offset` from the compiled schema). Unset in both, there is no
/// ceiling.
///
/// # Errors
///
/// When `env` is set but is not a positive integer: the variable takes the meaning the
/// `[validation]` key has, so `0`, `none` or an unparseable value is refused rather
/// than lifting the ceiling or falling back to the compiled value.
pub fn offset_precedence(env: Option<&str>, compiled: Option<u32>) -> Result<Option<u32>, String> {
    match env {
        Some(raw) => positive_ceiling("FRAISEQL_MAX_OFFSET", "max_offset", raw).map(Some),
        None => Ok(compiled),
    }
}

/// Resolve the top-level page-size ceiling (#421) by precedence.
///
/// `env` is the raw `FRAISEQL_MAX_PAGE_SIZE` value when set. It overrides `compiled`
/// (the `[validation] max_page_size` from the compiled schema), which overrides the
/// runtime default (1000).
///
/// # Errors
///
/// When `env` is set but is not a positive integer: the variable takes the meaning the
/// `[validation]` key has, so `0`, `none` or an unparseable value is refused rather
/// than lifting the ceiling or falling back to the compiled value.
pub fn page_size_precedence(
    env: Option<&str>,
    compiled: Option<u32>,
) -> Result<Option<u32>, String> {
    match env {
        Some(raw) => positive_ceiling("FRAISEQL_MAX_PAGE_SIZE", "max_page_size", raw).map(Some),
        None => Ok(compiled.or(RuntimeConfig::default().max_page_size)),
    }
}

/// Whether the change-log outbox is written: `FRAISEQL_CHANGELOG_ENABLED` when set (a
/// boolean in [`fraiseql_guard::deployment::boolish`]'s grammar), else the compiled
/// `[changelog] write_enabled`, else on.
fn changelog_precedence(raw: Option<&str>, compiled: Option<bool>) -> Result<bool, String> {
    fraiseql_guard::deployment::env_bool(
        "FRAISEQL_CHANGELOG_ENABLED",
        raw,
        compiled.unwrap_or(true),
    )
}

/// A ceiling from the environment: a positive integer, as its `[validation]` key takes.
fn positive_ceiling(var: &str, key: &str, raw: &str) -> Result<u32, String> {
    match raw.trim().parse::<u32>() {
        Ok(n) if n > 0 => Ok(n),
        _ => Err(format!(
            "{var} = {raw:?} is not a positive integer. It overrides [validation] {key} and \
             takes the same values; unset it to use the compiled value."
        )),
    }
}

/// Execution context for query cancellation support.
///
/// This struct provides a mechanism for gracefully cancelling long-running queries
/// via cancellation tokens, enabling proper cleanup and error reporting when:
/// - A client connection closes
/// - A user explicitly cancels a query
/// - A system shutdown is initiated
///
/// # Example
///
/// ```no_run
/// // Requires: a running tokio runtime and an Executor with a live database adapter.
/// // See: tests/integration/ for runnable examples.
/// use fraiseql_core::runtime::ExecutionContext;
/// use std::time::Duration;
///
/// let ctx = ExecutionContext::new("query-123".to_string());
///
/// // Spawn a task that cancels after 5 seconds
/// let cancel_token = ctx.cancellation_token().clone();
/// tokio::spawn(async move {
///     tokio::time::sleep(Duration::from_secs(5)).await;
///     cancel_token.cancel();
/// });
///
/// // Execute query with cancellation support
/// // let result = executor.execute_with_context(query, None, &ctx).await;
/// ```
#[derive(Debug, Clone)]
pub struct ExecutionContext {
    /// Unique identifier for tracking the query execution
    query_id: String,

    /// Cancellation token for gracefully stopping the query
    /// When cancelled, ongoing query execution should stop and return a Cancelled error
    token: tokio_util::sync::CancellationToken,
}

impl ExecutionContext {
    /// Create a new execution context with a cancellation token.
    ///
    /// # Arguments
    ///
    /// * `query_id` - Unique identifier for this query execution
    ///
    /// # Example
    ///
    /// ```rust
    /// # use fraiseql_core::runtime::ExecutionContext;
    /// let ctx = ExecutionContext::new("user-query-001".to_string());
    /// assert_eq!(ctx.query_id(), "user-query-001");
    /// ```
    #[must_use]
    pub fn new(query_id: String) -> Self {
        Self {
            query_id,
            token: tokio_util::sync::CancellationToken::new(),
        }
    }

    /// Get the query ID.
    #[must_use]
    pub fn query_id(&self) -> &str {
        &self.query_id
    }

    /// Get a reference to the cancellation token.
    ///
    /// The returned token can be used to:
    /// - Clone and pass to background tasks
    /// - Check if cancellation was requested
    /// - Propagate cancellation through the call stack
    #[must_use]
    pub const fn cancellation_token(&self) -> &tokio_util::sync::CancellationToken {
        &self.token
    }

    /// Check if cancellation has been requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.token.is_cancelled()
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "env_ceiling_tests.rs"]
mod env_ceiling_tests;

#[cfg(test)]
#[path = "changelog_env_tests.rs"]
mod changelog_env_tests;

#[cfg(test)]
mod suggestions_tests;
