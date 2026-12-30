//! Schema Converter
//!
//! Converts `IntermediateSchema` (language-agnostic) to `CompiledSchema` (Rust-specific)

mod cascade_types;
mod directives;
mod found;
pub mod functions;
mod identity;
mod interface_conformance;
mod mutation_error_union;
mod mutations;
mod observers;
mod queries;
mod relay;
mod shared_dir;
mod subscriptions;
pub(crate) mod tenancy;
mod types;

#[cfg(test)]
mod expose_tests;
#[cfg(test)]
mod period_tests;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use fraiseql_core::{
    compiler::fact_table::{
        DimensionColumn, DimensionPath, FactTableMetadata, FilterColumn, MeasureColumn, SqlType,
    },
    schema::{CompiledSchema, FieldType},
    utils::config_diagnostic::DiagnosticCode,
};
use fraiseql_functions::FunctionsConfig;
use tracing::{info, warn};

use super::{
    artifact::CompiledArtifact,
    intermediate::{IntermediateFactTable, IntermediateInjectDefaults, IntermediateSchema},
};

/// The directory a project's function modules live in when nothing says otherwise.
///
/// The default lives here, in the compiler, rather than on the wire type: every
/// compiled artifact carries an explicit `module_dir`, so a *hand-written*
/// `schema.compiled.json` that omits it still fails loudly instead of quietly
/// resolving somewhere its author did not choose.
const DEFAULT_FUNCTION_MODULE_DIR: &str = "functions";

/// Converts intermediate format to compiled format
pub struct SchemaConverter;

/// Where each converted declaration is written in the document, for a refusal found
/// once the schema is assembled: a type by its name, a query or mutation by its index in
/// the assembled schema. What the compiler adds itself has no place: a refusal of it is
/// pathed to its section.
pub(crate) struct Places {
    types:     HashMap<String, usize>,
    queries:   Vec<usize>,
    mutations: usize,
}

impl Places {
    /// The type named `name`.
    fn of_type(&self, name: &str) -> String {
        self.types
            .get(name)
            .map_or_else(|| "types".to_owned(), |place| format!("types[{place}]"))
    }

    /// The assembled schema's query at `index`. A count sibling is its query's.
    fn of_query(&self, index: usize) -> String {
        self.queries
            .get(index)
            .map_or_else(|| "queries".to_owned(), |place| format!("queries[{place}]"))
    }

    /// The assembled schema's mutation at `index`.
    fn of_mutation(&self, index: usize) -> String {
        if index < self.mutations {
            format!("mutations[{index}]")
        } else {
            "mutations".to_owned()
        }
    }
}

/// The project's `[periods] default_zone`, as a type that declares periods reads it.
#[derive(Debug, Clone, Copy)]
pub(crate) enum DefaultZone<'a> {
    /// The project declares no zone.
    Unset,
    /// The project's zone was refused, once, where it is declared.
    Refused,
    /// A zone the time-zone database knows.
    Known(&'a str),
}

/// The author-declared enum, interface, union and custom-scalar names of one schema
/// (`#923`, extended by `#1018`).
///
/// `parse_field_type` matched the twelve builtin scalar names and routed everything else
/// to `FieldType::Object`, because it is a free function with no view of the document it
/// is parsing a name from. So `status: OrderStatus`, where the same file declares
/// `enum OrderStatus`, compiled to `{"Object": "OrderStatus"}` — and
/// `FieldType::Enum`/`Interface`/`Union` had **no producer at all** for authored schemas;
/// their only writers were the compiler's own synthesized cascade types.
///
/// Everything downstream branches on the variant:
///
/// * introspection (`field_resolver`) reports `TypeKind::Object` for an enum-typed field, so an
///   introspection-driven client (Apollo, Relay, graphql-codegen) is told a scalar enum is an
///   object with no fields;
/// * the TypeScript client generator treats `Object` as requiring a nested selection and emits
///   `status { … }` for a scalar value;
/// * `--emit-ddl` maps `Object` to `JSONB` rather than to the enum's own Postgres type.
///
/// `#1018` is the same defect one variant over: a name declared in `custom_scalars` also
/// fell through to `Object`, so `FieldType::Scalar` had no producer either.
///
/// Held by name rather than by definition because that is all resolution needs, and
/// because it must be built *before* the type arrays are consumed by conversion.
#[derive(Debug, Default)]
pub(crate) struct DeclaredTypeNames {
    objects:    HashSet<String>,
    enums:      HashSet<String>,
    interfaces: HashSet<String>,
    unions:     HashSet<String>,
    scalars:    HashSet<String>,
}

impl DeclaredTypeNames {
    /// Collect the names an intermediate schema declares.
    fn collect(schema: &IntermediateSchema) -> Self {
        Self {
            objects:    schema.types.iter().map(|t| t.name.clone()).collect(),
            enums:      schema.enums.iter().map(|e| e.name.clone()).collect(),
            interfaces: schema.interfaces.iter().map(|i| i.name.clone()).collect(),
            unions:     schema.unions.iter().map(|u| u.name.clone()).collect(),
            scalars:    schema.custom_scalars.iter().flatten().map(|s| s.name.clone()).collect(),
        }
    }

    /// Resolve a non-builtin type name to the variant the rest of the codebase branches on.
    ///
    /// Falls back to `FieldType::Object` for a name declared nowhere. That never reaches an
    /// artifact: `SchemaValidator` refuses an undeclared field type by name (#1530), and the
    /// server refuses an artifact whose field names an undeclared object at load.
    ///
    /// A name declared in `custom_scalars` resolves to `FieldType::Scalar` (#1018). Without
    /// it that variant had no producer for an authored schema — the #923 defect, one variant
    /// over — and three consumers branched on the wrong answer: `--emit-ddl` emitted `JSONB`
    /// where `TEXT` is correct, introspection reported `OBJECT` for a leaf, and the
    /// TypeScript generator emitted a sub-selection for a scalar.
    fn resolve(&self, name: &str) -> FieldType {
        let owned = || name.to_string();
        if self.objects.contains(name) {
            // A declared type keeps its name, even one the engine also knows as a rich
            // scalar (`Money`, `Image`, `Color`, …): the author declared it.
            FieldType::Object(owned())
        } else if self.enums.contains(name) {
            FieldType::Enum(owned())
        } else if self.interfaces.contains(name) {
            FieldType::Interface(owned())
        } else if self.unions.contains(name) {
            FieldType::Union(owned())
        } else if self.scalars.contains(name) || fraiseql_core::schema::is_known_scalar(name) {
            // A declared custom scalar (#1018), or one of the engine's own rich scalars
            // (#1530): `Email`, `Hostname`, … are scalars without anyone declaring them, and
            // fell through to an object reference that was served without its value.
            FieldType::Scalar(owned())
        } else {
            FieldType::Object(owned())
        }
    }
}

/// Optional, default-off behaviours for [`SchemaConverter::convert_with_options`].
///
/// Threaded here rather than on [`IntermediateSchema`] so adding an option never
/// breaks the many full-literal `IntermediateSchema { .. }` constructions, and
/// the plain [`SchemaConverter::convert`] keeps its historical signature.
#[derive(Debug, Clone, Default)]
pub struct ConvertOptions {
    /// Auto-synthesize a shared `MutationError` type + per-mutation result unions
    /// and rewrite object-returning mutations to those unions (`[mutation_defaults]
    /// auto_error_union`).
    pub auto_error_union: bool,
}

impl SchemaConverter {
    /// Convert `IntermediateSchema` to `CompiledSchema` with default options.
    ///
    /// # Errors
    ///
    /// See [`SchemaConverter::convert_with_options`].
    pub fn convert(intermediate: IntermediateSchema) -> Result<CompiledSchema> {
        Self::convert_with_options(intermediate, &ConvertOptions::default())
    }

    /// Convert `IntermediateSchema` into the whole compiled **artifact** — the
    /// schema plus the platform sections written beside it (#1325).
    ///
    /// [`convert_with_options`](Self::convert_with_options) produces only the
    /// `CompiledSchema`, which is what almost every caller wants. The sections that
    /// are *siblings* of it in `schema.compiled.json` — currently `functions` — are
    /// assembled here, so there is exactly one place where an authored section
    /// becomes a compiled one and exactly one place a probe has to look.
    ///
    /// The `[functions]` TOML settings (`module_dir`, `dlq_store`) are paired with
    /// the authored definitions here; the two halves have one owner each.
    ///
    /// # Errors
    ///
    /// See [`convert_with_options`](Self::convert_with_options).
    pub fn convert_artifact(
        mut intermediate: IntermediateSchema,
        options: &ConvertOptions,
    ) -> Result<CompiledArtifact> {
        let functions = Self::take_functions_section(&mut intermediate)?;
        let (schema, places, mut found) = Self::assemble(intermediate, options)?;
        // Unconditional, including when the project declares no function at all:
        // a query whose `function = "<name>"` names nothing is exactly the case an
        // `if let Some(functions)` here would wave through, and it is the one an
        // author hits by deleting a function and forgetting the query (#1329).
        found.extend(functions::refusals(functions.as_ref(), &schema, &places));
        found::unless_found(found)?;
        info!("Schema conversion successful");
        Ok(CompiledArtifact { schema, functions })
    }

    /// Pair the authored function declarations with their `[functions]` settings.
    ///
    /// Returns `None` when the project declares no functions and no enabled source, so
    /// a schema that has never heard of them serialises exactly as it did before.
    ///
    /// # Errors
    ///
    /// Refuses a `[functions]` table when neither a function nor an enabled source would
    /// use it.
    /// There is nothing to apply the settings to, so carrying them would write a
    /// section the server reads and cannot act on, and dropping them would be the
    /// silent-default failure this whole seam exists to remove (#1008 refuses a
    /// `storage` section on the same grounds).
    fn take_functions_section(
        intermediate: &mut IntermediateSchema,
    ) -> Result<Option<FunctionsConfig>> {
        let settings = intermediate.functions_config.take().unwrap_or_default();
        // An empty list is absence, not an empty section, and two producers reach this.
        // Some SDKs always emit the key and some omit it, so without this rule the same
        // project compiled through two of them yields different artifacts. More
        // importantly `seam::empty_accumulator` seeds EVERY array section with `[]`, so
        // every TOML-workflow compile arrives here with an empty list whether or not the
        // project has ever heard of functions — and an emitted section is one #1326
        // refuses to boot on a build that cannot serve it.
        let definitions = intermediate.functions.take().unwrap_or_default();
        // An enabled source's connector is loaded from `module_dir` too (#1399), so a
        // project whose only code is a connector still needs the section — with no
        // definitions in it. Refusing the table here made the documented connector
        // layout impossible to compile.
        let runs_a_connector = intermediate.sources.iter().flatten().any(|source| source.enabled);
        if definitions.is_empty() && !runs_a_connector {
            anyhow::ensure!(
                settings.module_dir.is_none()
                    && settings.shared_dir.is_none()
                    && settings.dlq_store.is_none(),
                "the `[functions]` table configures the functions subsystem but the schema \
                 declares no function and no enabled source, so nothing would use it. Declare \
                 a function or a source, or remove the table."
            );
            return Ok(None);
        }

        Ok(Some(FunctionsConfig {
            module_dir: settings
                .module_dir
                .unwrap_or_else(|| std::path::PathBuf::from(DEFAULT_FUNCTION_MODULE_DIR)),
            shared_dir: settings.shared_dir,
            definitions,
            dlq_store: settings.dlq_store,
        }))
    }

    /// Convert `IntermediateSchema` to `CompiledSchema`.
    ///
    /// This performs:
    /// 1. Type conversion (intermediate types → compiled types)
    /// 2. Field name normalization (type → `field_type`)
    /// 3. Optional mutation-error-union synthesis (`options.auto_error_union`)
    /// 4. Validation (type references, circular refs, etc.)
    ///
    /// # Errors
    ///
    /// Returns an error if any type, query, mutation, interface, subscription,
    /// or directive conversion fails, if federation/security/observer config JSON
    /// cannot be deserialized, or if compiled schema validation detects unknown
    /// type references.
    pub fn convert_with_options(
        intermediate: IntermediateSchema,
        options: &ConvertOptions,
    ) -> Result<CompiledSchema> {
        let (compiled, _, found) = Self::assemble(intermediate, options)?;
        found::unless_found(found)?;
        info!("Schema conversion successful");
        Ok(compiled)
    }

    /// The assembled schema, where its declarations are written, and each refusal of
    /// it (stage I). A refusal of A–H returns no schema: I reads what they convert.
    fn assemble(
        intermediate: IntermediateSchema,
        options: &ConvertOptions,
    ) -> Result<(CompiledSchema, Places, Vec<crate::diagnostic::Diagnostic>)> {
        info!("Converting intermediate schema to compiled format");

        // Aggregate the per-type `@subscribable(tables=[...])` annotations (#366)
        // into the top-level `CompiledSchema.subscribable` list BEFORE the types
        // are consumed below. Empty `tables` is treated as "not subscribable".
        let subscribable: Vec<fraiseql_core::schema::SubscribableEntity> = intermediate
            .types
            .iter()
            .filter_map(|t| {
                t.subscribable_tables
                    .as_ref()
                    .filter(|tables| !tables.is_empty())
                    .map(|tables| fraiseql_core::schema::SubscribableEntity {
                        entity_type: t.name.clone(),
                        tables:      tables.clone(),
                        pre_image:   t.subscribable_pre_image,
                    })
            })
            .collect();

        let declared_observers = intermediate.observers.clone().unwrap_or_default();

        // Refuse a schema that declares `aggregate_queries`, rather than carrying it through
        // the seam and dropping it (#956).
        //
        // `aggregate_queries` is listed in `AUTHORABLE_ARRAY_SECTIONS`, so it is valid input
        // on every compile path and every loader and merger carries it faithfully — and then
        // this converter maps `fact_tables` and never reads it. `CompiledSchema` has no
        // corresponding field, so the definitions reach the end of the seam and evaporate
        // under a `✓ Schema compiled successfully`. That is the #755 shape surviving inside
        // the very seam built to kill it.
        //
        // #624 gave `[[analytics.queries]]` real semantics by lowering each entry onto an
        // ordinary `QueryDefinition`, so the capability exists and has a supported spelling.
        // Refusing here — the `#779` disposition — names it, instead of accepting a second
        // spelling that does nothing.
        //
        // Every refusal of the stages below is collected in `found`; a stage that reads
        // another's output runs only when that one found nothing.
        let mut found: Vec<crate::diagnostic::Diagnostic> = Vec::new();
        if let Some(aggregates) = intermediate.aggregate_queries.as_ref().filter(|a| !a.is_empty())
        {
            let names: Vec<&str> = aggregates.iter().map(|a| a.name.as_str()).collect();
            found.push(crate::diagnostic::Diagnostic::error(
                DiagnosticCode::SchemaRetired,
                "aggregate_queries",
                format!(
                    "This schema declares {} aggregate_queries entry/entries ({}), which no \
                     compile path lowers into the compiled schema — `CompiledSchema` has no \
                     field for them, so they would vanish silently.\n\nDeclare them as \
                     `[[analytics.queries]]` in fraiseql.toml instead (#624): each entry \
                     becomes a real list-returning, view-backed query. Then remove the \
                     `aggregate_queries` block from the authored schema.",
                    aggregates.len(),
                    names.join(", ")
                ),
            ));
        }

        // #923: collect the declared enum / interface / union names BEFORE the arrays are
        // consumed below, so a field or argument naming one resolves to that kind instead of
        // to a phantom `FieldType::Object`.
        let declared = DeclaredTypeNames::collect(&intermediate);

        // Split the authored `types` array on `is_input` before converting anything (#848).
        //
        // A type marked `is_input` is an input object that four SDKs happen to declare in
        // the `types` array — Elixir's exporter emits no `input_types` key at all, so this
        // is its only route. Routing it here rather than converting it as an object type is
        // what keeps the compiled schema GraphQL-legal: an argument may only be typed with
        // an input type (§3.10).
        //
        // Each keeps its place in the document's `types`, which a refusal's path names.
        let (input_marked_types, object_types): (Vec<_>, Vec<_>) =
            intermediate.types.into_iter().enumerate().partition(|(_, t)| t.is_input);
        let (object_places, mut object_types): (Vec<usize>, Vec<_>) =
            object_types.into_iter().unzip();
        let inaccessible_fields = Self::take_inaccessible_fields(&mut object_types);

        // A period's flags are read in the project's default zone where a row has none:
        // checked once, as written into every flag. A zone refused here is refused once: a
        // type's periods are then not converted, and its other checks still run.
        let default_zone = match intermediate.periods.as_ref().map(|p| p.default_zone.as_str()) {
            None => DefaultZone::Unset,
            Some(zone) if fraiseql_core::schema::period::is_known_zone(zone) => {
                DefaultZone::Known(zone)
            },
            Some(zone) => {
                found.push(crate::diagnostic::Diagnostic::error(
                    DiagnosticCode::InvalidValue,
                    "periods.default_zone",
                    format!(
                        "`[periods] default_zone` {zone:?} is not a time zone the time-zone \
                         database knows: name one as it does, such as \"Europe/Paris\" or \
                         \"UTC\""
                    ),
                ));
                DefaultZone::Refused
            },
        };
        for (place, input) in input_marked_types.iter().filter(|(_, t)| !t.periods.is_empty()) {
            found.push(crate::diagnostic::Diagnostic::error(
                DiagnosticCode::SchemaMisplaced,
                format!("types[{place}].periods"),
                format!(
                    "Input object '{}' declares `periods`. A period's flags are computed when a \
                     row is read; an input object is a value the client sends. Remove \
                     `periods`.",
                    input.name
                ),
            ));
        }

        let types = found::each(
            &mut found,
            "types",
            object_places.iter().copied().zip(object_types),
            |t| Self::convert_type(t, &declared, default_zone),
        )?;
        let types_converted = found.is_empty();

        // Extract query_defaults before consuming intermediate.queries.
        // unwrap_or_default() → all-true, matching historical behaviour when no
        // [query_defaults] section is present in fraiseql.toml.
        let defaults = intermediate.query_defaults.unwrap_or_default();

        // Apply `[inject_defaults]` (#847) to any operation that has not named the
        // parameter itself.
        //
        // This runs here, in the converter, rather than in `commands::compile` — the
        // converter is the single path every caller of the public API goes through, so a
        // default cannot be lost by reaching the compiled schema some other way.
        //
        // It is also deliberately *after* `[tenancy]` validation (which
        // `commands::compile` performs on the intermediate schema before calling this).
        // Tenancy auto-injects when `inject_params` is empty and errors when it is
        // non-empty but lacks the annotated field, so applying defaults first would make a
        // single unrelated default break every tenancy-annotated operation.
        let inject_defaults = intermediate.inject_defaults.unwrap_or_default();
        let query_defaults_inject = inject_defaults.for_queries();
        let mutation_defaults_inject = inject_defaults.for_mutations();

        // Convert queries. A query that opted into `count` emits a second,
        // derived `<name>Count` definition (#938) — built by `count_sibling` so
        // its tenancy, role and filter inheritance has exactly one definition.
        // Each converted query keeps its place in the document's `queries`; a count
        // sibling takes its query's.
        let queries_found = found.len();
        let mut queries: Vec<fraiseql_core::schema::QueryDefinition> =
            Vec::with_capacity(intermediate.queries.len());
        let mut query_places: Vec<usize> = Vec::with_capacity(intermediate.queries.len());
        for (place, mut q) in intermediate.queries.into_iter().enumerate() {
            IntermediateInjectDefaults::apply_to(
                &query_defaults_inject,
                &mut q.inject,
                &q.exclude_inject_defaults,
                &q.name,
            )?;
            let wants_count = q.count;
            let Some(converted) = found::keep(
                &mut found,
                &format!("queries[{place}]"),
                Self::convert_query(q, &defaults, &declared),
            )?
            else {
                continue;
            };
            let sibling = wants_count.then(|| converted.count_sibling());
            queries.push(converted);
            query_places.push(place);
            if let Some(sibling) = sibling {
                queries.push(sibling);
                query_places.push(place);
            }
        }

        // A generated sibling must not silently displace an author's own query of
        // the same name — whichever won, the other would vanish from the schema
        // with no diagnostic.
        let mut seen: HashSet<&str> = HashSet::new();
        for (q, place) in queries.iter().zip(&query_places) {
            if !seen.insert(q.name.as_str()) {
                found.push(crate::diagnostic::Diagnostic::error(
                    DiagnosticCode::DuplicateName,
                    format!("queries[{place}].name"),
                    format!(
                        "Query name '{}' is declared twice. A `count = true` query generates \
                         '<name>Count'; rename the conflicting query or drop count=true.",
                        q.name
                    ),
                ));
            }
        }

        // The `from_where` bound reads every query's arguments against the types they
        // return: it runs once both converted.
        if types_converted && found.len() == queries_found {
            found::keep(&mut found, "", Self::check_where_bound(&queries, &query_places, &types))?;
        }

        // Convert mutations
        let mutations = found::each(
            &mut found,
            "mutations",
            intermediate.mutations.into_iter().enumerate(),
            |mut m| {
                IntermediateInjectDefaults::apply_to(
                    &mutation_defaults_inject,
                    &mut m.inject,
                    &m.exclude_inject_defaults,
                    &m.name,
                )?;
                Self::convert_mutation(m, &declared)
            },
        )?;

        // Convert enums
        let enums = intermediate.enums.into_iter().map(Self::convert_enum).collect::<Vec<_>>();

        // Convert input types — the `input_types` array plus the `is_input`-marked entries
        // lifted out of `types` above. Both routes land in one registry, so a duplicate
        // between them is an authoring conflict and is refused rather than shadowed.
        let mut input_objects = intermediate.input_types;
        for (place, marked) in input_marked_types {
            let at = format!("types[{place}]");
            let Some(lifted) =
                found::keep(&mut found, &at, Self::input_object_from_marked_type(marked))?
            else {
                continue;
            };
            if input_objects.iter().any(|existing| existing.name == lifted.name) {
                found.push(crate::diagnostic::Diagnostic::error(
                    DiagnosticCode::DuplicateName,
                    at,
                    format!(
                        "'{}' is declared both in `input_types` and as a type marked \
                         `is_input: true`. Keep exactly one declaration — two definitions of \
                         one input object cannot be reconciled, and whichever won would depend \
                         on compile order.",
                        lifted.name
                    ),
                ));
                continue;
            }
            input_objects.push(lifted);
        }
        let input_types =
            input_objects.into_iter().map(Self::convert_input_object).collect::<Vec<_>>();

        // Convert interfaces
        let interfaces = found::each(
            &mut found,
            "interfaces",
            intermediate.interfaces.into_iter().enumerate(),
            |i| Self::convert_interface(i, &declared),
        )?;

        // Convert unions
        let unions = intermediate.unions.into_iter().map(Self::convert_union).collect::<Vec<_>>();

        // Convert subscriptions
        let subscriptions = found::each(
            &mut found,
            "subscriptions",
            intermediate.subscriptions.into_iter().enumerate(),
            |s| Self::convert_subscription(s, &declared),
        )?;

        // Convert custom directives
        let directives = found::each(
            &mut found,
            "directives",
            intermediate.directives.unwrap_or_default().into_iter().enumerate(),
            |d| Self::convert_directive(d, &declared),
        )?;

        // Convert fact tables from Vec<IntermediateFactTable> to BTreeMap<String,
        // FactTableMetadata>
        let fact_tables = found::each(
            &mut found,
            "fact_tables",
            intermediate.fact_tables.unwrap_or_default().into_iter().enumerate(),
            |ft| {
                let metadata = Self::convert_fact_table(ft)?;
                for message in Self::fact_table_warnings(&metadata) {
                    warn!(fact_table = metadata.table_name.as_str(), "{message}");
                }
                Ok((metadata.table_name.clone(), metadata))
            },
        )?
        .into_iter()
        .collect();

        // H: the sections the compiled schema carries.
        let federation = found::keep(
            &mut found,
            "",
            intermediate
                .federation_config
                .map(serde_json::from_value)
                .transpose()
                .context("federation_config: invalid JSON structure")
                .and_then(|federation| {
                    Self::with_inaccessible_fields(federation, inaccessible_fields)
                }),
        )?
        .flatten();
        let observers_config = match intermediate.observers_config {
            None => None,
            Some(observers_config) => found::keep(
                &mut found,
                "observers_config",
                Self::observers_config(observers_config),
            )?,
        };
        let custom_scalars = found::each(
            &mut found,
            "custom_scalars",
            intermediate.custom_scalars.unwrap_or_default().into_iter().enumerate(),
            Self::convert_custom_scalar,
        )?;

        // I, on the assembled schema, reads what A–H converted: it runs once they found
        // nothing. A warning is never found here: the validator reported it already.
        found::unless_found(found)?;
        let places = Places {
            types:     types.iter().map(|t| t.name.to_string()).zip(object_places).collect(),
            queries:   query_places,
            mutations: mutations.len(),
        };

        let mut compiled = CompiledSchema {
            types,
            enums,
            input_types,
            interfaces,
            unions,
            queries,
            mutations,
            subscriptions,
            directives,
            fact_tables, // Analytics metadata
            // Compiled below, against the finished schema.
            observers: Vec::new(),
            sources: intermediate.sources.clone().unwrap_or_default(), /* #573 scheduled ingress
                                                                        * sources */
            subscribable, // @subscribable capture-trigger declarations (#366)
            federation,
            security: intermediate
                .security
                .map(serde_json::from_value)
                .transpose()
                .context("security: invalid JSON structure")?,
            auth: intermediate
                .auth
                .map(serde_json::from_value)
                .transpose()
                .context("auth: invalid PKCE OAuth-client structure (#621)")?,
            observers_config,
            subscriptions_config: intermediate.subscriptions_config, /* Subscriptions config from
                                                                      * TOML */
            validation_config: intermediate.validation_config, // Validation limits from TOML
            debug_config: intermediate.debug_config,           // Debug config from TOML
            mcp_config: intermediate.mcp_config,               // MCP config from TOML
            rest_config: intermediate.rest_config,             // REST config from TOML
            grpc_config: intermediate.grpc_config,             // gRPC config from TOML (#780)
            naming_convention: intermediate.naming_convention, // Naming convention from TOML
            session_variables: intermediate.session_variables.unwrap_or_default(),
            locale: intermediate.locale,
            accent_insensitive: intermediate.accent_insensitive,
            hierarchies_config: intermediate.hierarchies_config,
            changelog: intermediate.changelog_config, // Changelog exposure config from TOML
            schema_sdl: None,                         // Raw GraphQL SDL
            ..Default::default()
        };

        // Populate custom scalars from intermediate schema
        for custom_type in custom_scalars {
            compiled
                .derived
                .custom_scalars
                .register(custom_type.name.clone(), custom_type)
                .context("Failed to register custom scalar")?;
        }

        // Each check below refuses into `found`; one whose output a later one reads stops
        // that one only.
        let mut found: Vec<crate::diagnostic::Diagnostic> = Vec::new();
        compiled.observers = observers::compile(&declared_observers, &compiled, &mut found)?;
        for (index, subscription) in compiled.subscriptions.iter().enumerate() {
            match compiled.subscription_fields(subscription) {
                Ok(messages) => {
                    for message in messages {
                        warn!("{message}");
                    }
                },
                Err(message) => found.push(crate::diagnostic::Diagnostic::error(
                    DiagnosticCode::InvalidValue,
                    format!("subscriptions[{index}].fields"),
                    message,
                )),
            }
        }

        // Changelog exposure requires the observer system: the views it exposes read
        // from tables (`tb_entity_change_log`, `tb_transport_checkpoint`) that the
        // observer install convention supplies. Emitting GraphQL types over absent
        // tables would only fail later, at runtime — reject it here instead.
        if let Some(ref cl) = compiled.changelog {
            if cl.expose && !compiled.observers_config.as_ref().is_some_and(|o| o.enabled) {
                found.push(crate::diagnostic::Diagnostic::error(
                    DiagnosticCode::SchemaConflict,
                    "changelog_config.expose",
                    "[changelog] expose = true requires [observers] to be enabled: the tables \
                     it exposes (tb_entity_change_log, tb_transport_checkpoint) are installed \
                     by the observer system.",
                ));
            }
            // #497: the change-log surface is a per-database stream, not a federated
            // value type — the injected `EntityChangeLog` type and `entity_change_logs`
            // root query are not `@shareable`. Two subgraphs in one supergraph that both
            // `expose` it inject the identical type/root field, which `rover supergraph
            // compose` rejects with INVALID_FIELD_SHARING. We can't detect the collision
            // here (each subgraph compiles alone), so warn on the federated+exposed combo
            // and point at the single-owner pattern. This is a reminder, not an error —
            // the owning subgraph legitimately sets both.
            if cl.expose && compiled.federation.as_ref().is_some_and(|f| f.enabled) {
                warn!(
                    "[changelog] expose = true on a federation subgraph: EntityChangeLog / \
                     entity_change_logs are not @shareable, so expose the change-log in exactly \
                     one subgraph per supergraph (others keep capturing via [changelog] \
                     write_enabled). Two exposing subgraphs fail `rover supergraph compose` with \
                     INVALID_FIELD_SHARING. See the changelog-graphql guide for the single-owner \
                     pattern."
                );
            }
        }

        // Canonicalize the Trinity external identity (`id: UUID` → `id: ID`, ADR-0017)
        // before the interface-forcing passes, so Relay `Node` / `CascadeNode` see a
        // conformant `id: ID` on every entity. Wire-transparent (a UUID is an `ID`).
        identity::normalize_entity_identity(&mut compiled);

        // Inject synthetic Relay types (PageInfo, Node interface, XxxConnection, XxxEdge).
        // A type refused by a synthesis pass is refused once, and that pass adds nothing.
        let mut synthesis_refused = relay::inject_relay_types(&mut compiled, &places);

        // Inject the changelog GraphQL surface (EntityChangeLog / TransportCheckpoint
        // types + cursor query + point lookup + upsert mutation) when opted in.
        fraiseql_core::schema::inject_changelog(&mut compiled);

        // Synthesize the typed cascade surface (CascadeNode interface + envelope
        // types + per-mutation `<Name>Payload` wrappers) for mutations that opt in
        // via `cascade = true`. Runs BEFORE error-union synthesis so a cascade
        // payload becomes the success member of the result union
        // (`<Name>Result = <Name>Payload | MutationError`). Inert with no cascade
        // mutations.
        synthesis_refused.extend(cascade_types::synthesize_cascade_types(&mut compiled, &places));

        // Auto-synthesize a shared MutationError type + per-mutation result unions
        // when opted in (`[mutation_defaults] auto_error_union`), so the runtime's
        // success/error discrimination has a union to resolve against.
        if options.auto_error_union {
            mutation_error_union::synthesize_mutation_error_unions(&mut compiled);
        }

        // IR honesty (#456): `parse_field_type` has no `Input` variant, so an
        // argument referencing a declared input type was resolved to
        // `FieldType::Object`. Rewrite those argument types to `FieldType::Input`
        // now that every input type is registered (after relay / rich-filter /
        // changelog / error-union injection) so the IR honestly represents the
        // GraphQL input position — which also makes introspection report the correct
        // `INPUT_OBJECT` kind for those args. The runtime already accepts both
        // shapes, so this is purely representational.
        Self::promote_input_type_args(&mut compiled);

        // Validate the compiled schema. It reads what the synthesis passes add, so it runs
        // once they refused nothing.
        if synthesis_refused.is_empty() {
            found.extend(Self::validate(&compiled, &places));
        }
        found.extend(synthesis_refused);

        Ok((compiled, places, found))
    }

    /// The compiled `observers_config` section.
    ///
    /// # Errors
    ///
    /// Refuses non-empty `handlers` and a `redis_url`, each where it is written.
    fn observers_config(
        mut oc: serde_json::Value,
    ) -> Result<fraiseql_core::schema::ObserversConfig> {
        let mut found = Vec::new();
        // #631: `handlers` reaching this seam (SDK-authored `observers_config.handlers`, which
        // the TOML validator's #612 refusal never saw) must fail the compile, not land in the
        // compiled schema as decoration the runtime never reads. An observer is a
        // `tb_observer` row, declared in `observers` or added through the admin API. An
        // EMPTY array is inert boilerplate some exporters emit — strip it so
        // `deny_unknown_fields` on the compiled type does not reject it.
        match oc.get("handlers").and_then(serde_json::Value::as_array) {
            Some(handlers) if !handlers.is_empty() => {
                found.push(crate::diagnostic::Diagnostic::error(
                    DiagnosticCode::SchemaMisplaced,
                    "handlers",
                    format!(
                        "observers_config declares {} handler(s), but compiled handlers are \
                         not a runtime concept (#631): the runtime loads observers from the \
                         `tb_observer` table, which holds the observers the schema declares and \
                         those the admin API adds. Declare them in the schema's `observers`, or \
                         add them with `POST /api/observers`, and remove `handlers`.",
                        handlers.len()
                    ),
                ));
            },
            Some(_) => {
                if let Some(map) = oc.as_object_mut() {
                    map.remove("handlers");
                }
            },
            None => {},
        }
        if oc.get("redis_url").is_some() {
            found.push(crate::diagnostic::Diagnostic::error(
                DiagnosticCode::SchemaMisplaced,
                "redis_url",
                crate::config::toml_schema::observers::REDIS_URL_REFUSED,
            ));
        }
        found::unless_found(found)?;
        serde_json::from_value(oc).context("observers_config: invalid JSON structure")
    }

    /// Merge the `@inaccessible` fields lifted off the authored types into the
    /// compiled `federation` block.
    ///
    /// # Errors
    ///
    /// Refuses `@inaccessible` in a schema with no enabled `federation` section: the
    /// directive hides a field from a supergraph, and without one it would hide nothing
    /// while reading as if it did.
    fn with_inaccessible_fields(
        federation: Option<fraiseql_core::schema::FederationConfig>,
        hidden: std::collections::BTreeMap<String, Vec<String>>,
    ) -> Result<Option<fraiseql_core::schema::FederationConfig>> {
        if hidden.is_empty() {
            return Ok(federation);
        }
        let Some(mut federation) = federation.filter(|f| f.enabled) else {
            let named: Vec<String> = hidden
                .iter()
                .flat_map(|(ty, fields)| fields.iter().map(move |f| format!("{ty}.{f}")))
                .collect();
            return Err(found::refusal(
                DiagnosticCode::SchemaConflict,
                "federation_config",
                format!(
                    "`@inaccessible` on {} needs federation: it hides a field from the \
                     supergraph, and this schema has no enabled `federation` section, so the \
                     field would stay visible. Enable federation, or remove the directive and \
                     the field.",
                    named.join(", ")
                ),
            ));
        };
        for (ty, fields) in hidden {
            federation.inaccessible_fields.entry(ty).or_default().extend(fields);
        }
        Ok(Some(federation))
    }

    /// Rewrite mutation/query argument types of the form `Object(name)` (and lists
    /// thereof) to `Input(name)` when `name` is a registered input type, so the IR
    /// honestly represents input-position references (#456). Input type names are
    /// disjoint from output type names per the GraphQL spec, so the lookup is exact
    /// — an output-object argument is never misclassified.
    fn promote_input_type_args(schema: &mut CompiledSchema) {
        fn promote(ft: &mut FieldType, input_names: &HashSet<String>) {
            match ft {
                FieldType::Object(name) if input_names.contains(name) => {
                    *ft = FieldType::Input(name.clone());
                },
                FieldType::List { item: inner, .. } => promote(inner, input_names),
                _ => {},
            }
        }

        let input_names: HashSet<String> =
            schema.input_types.iter().map(|i| i.name.clone()).collect();
        if input_names.is_empty() {
            return;
        }

        for mutation in &mut schema.mutations {
            for arg in &mut mutation.arguments {
                promote(&mut arg.arg_type, &input_names);
            }
        }
        for query in &mut schema.queries {
            for arg in &mut query.arguments {
                promote(&mut arg.arg_type, &input_names);
            }
        }
    }

    #[allow(clippy::cognitive_complexity)] // Reason: comprehensive schema validation with many field-level checks
    fn validate(schema: &CompiledSchema, places: &Places) -> Vec<crate::diagnostic::Diagnostic> {
        info!("Validating compiled schema");

        // Build type registry
        let mut type_names: HashSet<String> = HashSet::new();
        for type_def in &schema.types {
            type_names.insert(type_def.name.to_string());
        }

        // Build interface registry. Interfaces are *also* valid query/mutation
        // return types (a field may return an interface, narrowed via inline
        // fragments), so register them in `type_names` too — previously omitted,
        // which made a query/mutation returning an interface silently fail the
        // reference check below.
        let mut interface_names = HashSet::new();
        for interface_def in &schema.interfaces {
            interface_names.insert(interface_def.name.clone());
            type_names.insert(interface_def.name.clone());
        }

        // Add input types — valid as mutation argument types (fraiseql/fraiseql#190)
        for input_type in &schema.input_types {
            type_names.insert(input_type.name.clone());
        }

        // Add union type names — valid as mutation/query return types
        for union_def in &schema.unions {
            type_names.insert(union_def.name.clone());
        }

        // Add enum type names — valid as field and argument types
        for enum_def in &schema.enums {
            type_names.insert(enum_def.name.clone());
        }

        // Add built-in and rich scalars
        for scalar in crate::schema::known_scalar_names() {
            type_names.insert(scalar.to_string());
        }

        // Add **declared** custom scalars, from the registry the compiler actually carries.
        //
        // This used to register every type name appearing in any object field, which made a
        // field-type typo legalize itself as a return type too (#724 item 2) — the same
        // blindness as `SchemaValidator`, duplicated here.
        for (name, _) in schema.derived.custom_scalars.list_all() {
            type_names.insert(name);
        }

        // Collect every problem, then report them together.
        //
        // This tier used to `bail!` on the first error, with no suggestion, after redundantly
        // `warn!`ing the same text (#724 item 4). Errors that only surface after synthesis —
        // relay, cascade, changelog-injected types — are validated *here*, so the same class
        // of mistake got a materially worse experience depending on which tier caught it, and
        // a user with three typos needed three compile cycles for information the compiler
        // had in hand on the first.
        let mut problems: Vec<crate::diagnostic::Diagnostic> = Vec::new();
        let mut problem = |path: String, message: String| {
            problems.push(crate::diagnostic::Diagnostic::error(
                DiagnosticCode::InvalidValue,
                path,
                message,
            ));
        };
        let mut known: Vec<&str> = type_names.iter().map(String::as_str).collect();
        known.sort_unstable();

        let describe = |name: &str| -> String {
            let similar = fraiseql_core::runtime::suggest_similar(name, &known);
            if similar.is_empty() {
                String::new()
            } else {
                format!(" (did you mean: {}?)", similar.join(", "))
            }
        };

        // Validate queries
        for (index, query) in schema.queries.iter().enumerate() {
            let at = places.of_query(index);
            if !type_names.contains(&query.return_type) {
                problem(
                    format!("{at}.return_type"),
                    format!(
                        "Query '{}' references unknown type '{}'{}",
                        query.name,
                        query.return_type,
                        describe(&query.return_type)
                    ),
                );
            } else if let Some(message) = schema.relay_query_type_violation(query) {
                // The relay surface is generated for Relay types only, so a relay query
                // over any other known type would publish a connection nothing defines.
                problem(format!("{at}.relay"), message);
            }

            for arg in &query.arguments {
                let type_name = Self::extract_type_name(&arg.arg_type);
                if !type_names.contains(&type_name) {
                    problem(
                        format!("{at}.arguments"),
                        format!(
                            "Query '{}' argument '{}' references unknown type '{}'{}",
                            query.name,
                            arg.name,
                            type_name,
                            describe(&type_name)
                        ),
                    );
                }
            }
        }

        // Validate mutations
        for (index, mutation) in schema.mutations.iter().enumerate() {
            let at = places.of_mutation(index);
            if !type_names.contains(&mutation.return_type) {
                problem(
                    format!("{at}.return_type"),
                    format!(
                        "Mutation '{}' references unknown type '{}'{}",
                        mutation.name,
                        mutation.return_type,
                        describe(&mutation.return_type)
                    ),
                );
            }

            for arg in &mutation.arguments {
                let type_name = Self::extract_type_name(&arg.arg_type);
                if !type_names.contains(&type_name) {
                    problem(
                        format!("{at}.arguments"),
                        format!(
                            "Mutation '{}' argument '{}' references unknown type '{}'{}",
                            mutation.name,
                            arg.name,
                            type_name,
                            describe(&type_name)
                        ),
                    );
                }
            }
        }

        // Validate interface implementations
        for type_def in &schema.types {
            for interface_name in &type_def.implements {
                if !interface_names.contains(interface_name) {
                    let mut candidates: Vec<&str> =
                        interface_names.iter().map(String::as_str).collect();
                    candidates.sort_unstable();
                    let similar =
                        fraiseql_core::runtime::suggest_similar(interface_name, &candidates);
                    let hint = if similar.is_empty() {
                        String::new()
                    } else {
                        format!(" (did you mean: {}?)", similar.join(", "))
                    };
                    problem(
                        format!("{}.implements", places.of_type(type_def.name.as_str())),
                        format!(
                            "Type '{}' implements unknown interface '{interface_name}'{hint}",
                            type_def.name
                        ),
                    );
                    continue;
                }

                // Validate that the type has all fields required by the interface
                if let Some(interface) = schema.find_interface(interface_name) {
                    for interface_field in &interface.fields {
                        let type_has_field = type_def.fields.iter().any(|f| {
                            f.name == interface_field.name
                                && f.field_type == interface_field.field_type
                        });
                        if !type_has_field {
                            problem(
                                format!("{}.fields", places.of_type(type_def.name.as_str())),
                                format!(
                                    "Type '{}' implements interface '{interface_name}' but is \
                                 missing field '{}'",
                                    type_def.name, interface_field.name
                                ),
                            );
                        }
                    }
                }
            }
        }

        // Relationships the REST embed executor could not follow (#1266) — an undeclared
        // target, a join column no field publishes, a target no list query returns.
        //
        // Borrowed wholesale from the load-time check rather than restated here: the two
        // must agree, and the way they stop agreeing is one of them being taught a rule
        // the other is not. `CompiledSchema::finish_load` runs the same function, which
        // is what covers the hand-edited artifact this compile-time refusal cannot reach.
        for violation in schema.relationship_violations() {
            problem("types".to_owned(), violation);
        }

        // Federation `@key`s the router would refuse (#1395) — the same function the load
        // path runs, for the same reason as the relationship check above.
        for violation in schema.federation_key_violations() {
            problem("federation_config".to_owned(), violation);
        }

        problems
    }

    /// Extract type name from `FieldType` for validation
    ///
    /// Built-in types return their scalar name, Object types return the object name
    fn extract_type_name(field_type: &FieldType) -> String {
        // A built-in scalar's name is the one the author wrote, from the same
        // table `parse_field_type` reads — this is that function's inverse.
        if let Some(name) = field_type.authoring_name() {
            return name.to_string();
        }
        match field_type {
            FieldType::Scalar(name) => name.clone(),
            FieldType::Object(name) => name.clone(),
            FieldType::Enum(name) => name.clone(),
            FieldType::Input(name) => name.clone(),
            FieldType::Interface(name) => name.clone(),
            FieldType::Union(name) => name.clone(),
            FieldType::List { item: inner, .. } => Self::extract_type_name(inner),
            // Reason: non_exhaustive requires catch-all for cross-crate matches
            _ => "Unknown".to_string(),
        }
    }

    /// Convert `IntermediateFactTable` to `FactTableMetadata`.
    ///
    /// # Errors
    ///
    /// Returns an error for an inject source that is not `jwt:<claim>` (#1800): the table's
    /// `inject_params` filter rows, which an absent claim cannot; and for a `native_measures`
    /// section, which was removed: its measures are declared in `measures`.
    pub(crate) fn convert_fact_table(ft: IntermediateFactTable) -> Result<FactTableMetadata> {
        let owner = format!("Fact table '{}'", ft.table_name);
        let mut found = Vec::new();
        if ft.native_measures.is_some() {
            found.push(crate::diagnostic::Diagnostic::error(
                DiagnosticCode::SchemaRetired,
                "native_measures",
                format!(
                    "{owner}: `native_measures` was removed. Declare each one as a measure, \
                     with its `sql_type`, and its column as `measures[].column`: \
                     {{\"name\": \"volume\", \"sql_type\": \"bigint\", \"nullable\": false, \
                     \"column\": \"volume_total\"}}"
                ),
            ));
        }
        let mut inject_params = indexmap::IndexMap::new();
        for (column, source) in ft.inject_params {
            let parsed = Self::parse_inject_source(&source)
                .with_context(|| format!("{owner}: inject param '{column}'"))
                .and_then(|parsed| {
                    Self::refuse_optional_row_filter(&owner, &column, &parsed)?;
                    Ok(parsed)
                });
            if let Some(parsed) =
                found::keep(&mut found, &format!("inject_params.{column}"), parsed)?
            {
                inject_params.insert(column, parsed);
            }
        }
        found::unless_found(found)?;
        Ok(FactTableMetadata {
            table_name: ft.table_name,
            type_name: ft.type_name,
            row_scope: ft.row_scope,
            inject_params,
            measures: ft
                .measures
                .into_iter()
                .map(|m| MeasureColumn {
                    name:       m.name,
                    sql_type:   Self::parse_sql_type(&m.sql_type),
                    nullable:   m.nullable,
                    additivity: m.additivity,
                    column:     m.column,
                })
                .collect(),
            dimensions: DimensionColumn {
                name:  ft.dimensions.name,
                paths: ft
                    .dimensions
                    .paths
                    .into_iter()
                    .map(|p| DimensionPath {
                        name:      p.name,
                        json_path: p.json_path,
                        data_type: p.data_type,
                    })
                    .collect(),
            },
            denormalized_filters: ft
                .denormalized_filters
                .into_iter()
                .map(|f| FilterColumn {
                    name:      f.name,
                    sql_type:  Self::parse_sql_type(&f.sql_type),
                    indexed:   f.indexed,
                    hierarchy: f.hierarchy,
                })
                .collect(),
            calendar_dimensions: vec![],
            grain: ft.grain,
            native_dimension_mapping: ft.native_dimension_mapping,
        })
    }

    /// What compiling `metadata` has to say about it, as values (asserted in tests; emitted
    /// with `warn!`).
    ///
    /// A fact table that declares no dimension path compiles: it serves its measures and flat
    /// columns. But its JSONB dimensions column is then readable by no query, which an author
    /// who expected to group by its keys learns here rather than from a refused request.
    pub(crate) fn fact_table_warnings(metadata: &FactTableMetadata) -> Vec<String> {
        let mut warnings = Vec::new();
        if metadata.dimensions.paths.is_empty() {
            warnings.push(format!(
                "Fact table '{}' declares no dimension path, so it serves its measures and \
                 flat columns only: no query can read a key of its JSONB column '{}'. Declare \
                 each key a query may group, filter or select by under dimensions.paths.",
                metadata.table_name, metadata.dimensions.name
            ));
        }
        warnings
    }

    /// Parse a SQL type string into a `SqlType` enum variant.
    fn parse_sql_type(s: &str) -> SqlType {
        match s.to_uppercase().as_str() {
            "INT" | "INTEGER" | "SMALLINT" | "INT4" | "INT2" => SqlType::Int,
            "BIGINT" | "INT8" => SqlType::BigInt,
            "DECIMAL" | "NUMERIC" | "MONEY" => SqlType::Decimal,
            "REAL" | "FLOAT" | "DOUBLE" | "FLOAT8" | "FLOAT4" | "DOUBLE PRECISION" => {
                SqlType::Float
            },
            "JSONB" => SqlType::Jsonb,
            "JSON" => SqlType::Json,
            "TEXT" | "VARCHAR" | "STRING" | "CHAR" | "CHARACTER VARYING" => SqlType::Text,
            "UUID" => SqlType::Uuid,
            "TIMESTAMPTZ" | "TIMESTAMP WITH TIME ZONE" => SqlType::TimestampTz,
            "TIMESTAMP" | "TIMESTAMP WITHOUT TIME ZONE" | "DATETIME" => SqlType::LocalTimestamp,
            "DATE" => SqlType::Date,
            "BOOLEAN" | "BOOL" => SqlType::Boolean,
            "LTREE" => SqlType::Ltree,
            _ => SqlType::Other(s.to_string()),
        }
    }
}

/// Parse an authored `requires_actor` list into [`ActorType`]s (#966).
///
/// One parser for queries and mutations, so the two cannot disagree about which
/// tokens exist.
///
/// # Why an unknown token is an error
///
/// `requires_actor` is an allow-list, so a dropped entry does not open the
/// operation — it *closes* it further, and a typo'd `"human"` would refuse every
/// human user while the schema reads as though it admits them. And a whole list
/// that failed to parse would leave the field empty, which means *unrestricted*:
/// the failure mode of silence is a security gate that is not there. Naming the
/// bad token at compile time is the only reading where the author finds out.
///
/// # Errors
///
/// Returns an error naming the offending token and listing the valid ones.
pub(crate) fn parse_requires_actor(
    operation_kind: &str,
    operation_name: &str,
    tokens: &[String],
) -> Result<Vec<fraiseql_core::security::ActorType>> {
    use fraiseql_core::security::ActorType;

    tokens
        .iter()
        .enumerate()
        .map(|(index, token)| {
            ActorType::from_token(token).ok_or_else(|| {
                found::refusal(
                    DiagnosticCode::InvalidValue,
                    format!("requires_actor[{index}]"),
                    format!(
                        "{operation_kind} '{operation_name}': requires_actor entry '{token}' is \
                         not a known actor type. Valid values: {}",
                        ActorType::ALL.map(ActorType::as_str).join(", ")
                    ),
                )
            })
        })
        .collect()
}
