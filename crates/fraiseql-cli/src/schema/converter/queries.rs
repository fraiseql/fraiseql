use std::collections::HashSet;

use anyhow::{Context, Result};
use fraiseql_core::{
    schema::{
        AUTO_PARAM_NAMES, ArgumentDefinition, AutoParams, BoundOperator, CursorType,
        InjectedParamSource, PaginationOrder, QueryDefinition, SourceKind, WhereBoundParameter,
    },
    utils::config_diagnostic::DiagnosticCode,
};
use tracing::warn;

use super::{DeclaredTypeNames, SchemaConverter, found};
use crate::{
    config::toml_schema::PaginationPosture,
    diagnostic::Diagnostic,
    schema::intermediate::{
        IntermediateArgument, IntermediateAutoParams, IntermediateQuery, IntermediateQueryDefaults,
    },
};

impl SchemaConverter {
    /// Parse a raw inject-source string (e.g. `"jwt:org_id"`) into an
    /// [`InjectedParamSource`].
    ///
    /// # Errors
    ///
    /// Returns an error if the string uses an unsupported prefix, or if the
    /// `jwt:` prefix is present but the claim name is empty.
    pub(super) fn parse_inject_source(raw: &str) -> Result<InjectedParamSource> {
        if let Some(claim) = raw.strip_prefix("jwt_optional:") {
            if claim.is_empty() {
                return Err(found::refusal(
                    DiagnosticCode::InvalidValue,
                    "",
                    "inject source 'jwt_optional:' requires a claim name (e.g. 'jwt_optional:act')",
                ));
            }
            return Ok(InjectedParamSource::JwtOptional(claim.to_owned()));
        }
        if let Some(claim) = raw.strip_prefix("jwt:") {
            if claim.is_empty() {
                return Err(found::refusal(
                    DiagnosticCode::InvalidValue,
                    "",
                    "inject source 'jwt:' requires a claim name (e.g. 'jwt:org_id')",
                ));
            }
            return Ok(InjectedParamSource::Jwt(claim.to_owned()));
        }
        Err(found::refusal(
            DiagnosticCode::InvalidValue,
            "",
            format!(
                "Unknown inject source prefix in {raw:?}. \
             Supported: 'jwt:<claim_name>' (e.g. 'jwt:org_id', 'jwt:sub'), and on a \
             mutation 'jwt_optional:<claim_name>' (e.g. 'jwt_optional:act')"
            ),
        ))
    }

    /// Refuse a `jwt_optional` source where an inject param filters rows (#1418): a
    /// query's or a type's `inject_params`. An absent claim must not become a filter.
    pub(super) fn refuse_optional_row_filter(
        owner: &str,
        param: &str,
        source: &InjectedParamSource,
    ) -> Result<()> {
        if let InjectedParamSource::JwtOptional(claim) = source {
            return Err(found::refusal(
                DiagnosticCode::InvalidValue,
                "",
                format!(
                    "{owner}: inject param '{param}' is 'jwt_optional:{claim}', but here it filters \
                 rows, and an absent claim cannot. 'jwt_optional' is for mutation arguments; \
                 use 'jwt:{claim}'."
                ),
            ));
        }
        Ok(())
    }

    /// Convert inject map from intermediate format (raw strings) to compiled format.
    ///
    /// `row_filter` is true for a query, whose inject params become WHERE predicates,
    /// and false for a mutation, whose inject params are function arguments.
    pub(super) fn convert_inject_params(
        op_name: &str,
        arg_names: &HashSet<&str>,
        inject: indexmap::IndexMap<String, String>,
        row_filter: bool,
    ) -> Result<indexmap::IndexMap<String, InjectedParamSource>> {
        let mut found = Vec::new();
        let mut converted = indexmap::IndexMap::new();
        for (name, source) in inject {
            let at = format!("inject_params.{name}");
            if arg_names.contains(name.as_str()) {
                found.push(Diagnostic::error(
                    DiagnosticCode::DuplicateName,
                    &at,
                    format!(
                        "Operation '{op_name}': inject param '{name}' conflicts with an \
                         explicit argument name. Rename either the inject param or the argument."
                    ),
                ));
            }
            let parsed = Self::parse_inject_source(&source).and_then(|parsed| {
                if row_filter {
                    Self::refuse_optional_row_filter(
                        &format!("Query '{op_name}'"),
                        &name,
                        &parsed,
                    )?;
                }
                Ok(parsed)
            });
            if let Some(parsed) = found::keep(&mut found, &at, parsed)? {
                converted.insert(name, parsed);
            }
        }
        found::unless_found(found)?;
        Ok(converted)
    }

    /// Convert `IntermediateQuery` to `QueryDefinition`
    pub(super) fn convert_query(
        intermediate: IntermediateQuery,
        defaults: &IntermediateQueryDefaults,
        declared: &DeclaredTypeNames,
    ) -> Result<QueryDefinition> {
        // A function-backed root field resolves nothing through SQL (#1329), so
        // every setting that lowers into a statement is refused beside it rather
        // than compiled into an artifact where nothing reads it. Before the relay
        // and count checks, which would otherwise answer "requires sql_source" to a
        // query that deliberately has none — a true statement about the wrong
        // mistake: those run only for a query no function backs.
        //
        // Every independent refusal is collected; a check that reads what another
        // produced (the arguments, the page order) runs only once that one converted.
        let mut found = Vec::new();
        found::keep(
            &mut found,
            "",
            Self::refuse_sql_settings_on_a_function_backed_query(&intermediate),
        )?;
        found::keep(
            &mut found,
            "",
            Self::refuse_reads_a_function_root_cannot_serve(&intermediate),
        )?;
        let backed_by_a_function = intermediate.function.is_some();
        if !backed_by_a_function {
            found::keep(
                &mut found,
                "",
                Self::refuse_a_document_column_the_runtime_does_not_read(&intermediate),
            )?;
        }

        // Validate relay constraints before conversion.
        if intermediate.relay && !backed_by_a_function {
            if !intermediate.returns_list {
                found.push(Diagnostic::error(
                    DiagnosticCode::SchemaConflict,
                    "relay",
                    format!(
                        "Query '{}': relay=true requires returns_list=true; \
                     Relay connections only apply to list queries",
                        intermediate.name
                    ),
                ));
            }
            if intermediate.sql_source.is_none() {
                found.push(Diagnostic::error(
                    DiagnosticCode::Missing,
                    "sql_source",
                    format!(
                        "Query '{}': relay=true requires sql_source to be set; \
                     the compiler needs the view name to derive the cursor column \
                     (pk_{{snake_case(return_type)}})",
                        intermediate.name
                    ),
                ));
            }
        }

        // Validate count-sibling constraints (#938). Refusing at compile time keeps
        // the failure where the author can see it: a `count = true` that produced
        // nothing would look exactly like a working schema until a client asked
        // for the field and got "not found in schema".
        if intermediate.count && !backed_by_a_function {
            if !intermediate.returns_list {
                found.push(Diagnostic::error(
                    DiagnosticCode::SchemaConflict,
                    "count",
                    format!(
                        "Query '{}': count=true requires returns_list=true; a single-item \
                     query has nothing to count",
                        intermediate.name
                    ),
                ));
            }
            if intermediate.sql_source.is_none() {
                found.push(Diagnostic::error(
                    DiagnosticCode::Missing,
                    "sql_source",
                    format!(
                        "Query '{}': count=true requires sql_source to be set; the count \
                     is issued as SELECT COUNT(*) against that view",
                        intermediate.name
                    ),
                ));
            }
            if intermediate.relay {
                found.push(Diagnostic::error(
                    DiagnosticCode::SchemaConflict,
                    "count",
                    format!(
                        "Query '{}': count=true is redundant with relay=true — a Relay \
                     connection already exposes `totalCount`, over the same rows. \
                     Drop count=true, or drop relay=true if you need offset paging \
                     with a total",
                        intermediate.name
                    ),
                ));
            }
        }

        let (arguments, where_bound) = found::keep(
            &mut found,
            "",
            Self::convert_query_arguments(&intermediate.name, intermediate.arguments, declared),
        )?
        .unwrap_or_default();
        if !where_bound.is_empty() && intermediate.sql_source_kind.is_relation() {
            found.push(Diagnostic::error(
                DiagnosticCode::SchemaMisplaced,
                "arguments",
                format!(
                    "Query '{}': `from_where` fills a parameter of the function a query reads \
                 (sql_source_kind = \"function\"); this query reads a relation, whose \
                 `where` already reaches its columns.",
                    intermediate.name
                ),
            ));
        }

        let arg_names: HashSet<&str> = arguments.iter().map(|a| a.name.as_str()).collect();
        let inject_params = found::keep(
            &mut found,
            "",
            Self::convert_inject_params(&intermediate.name, &arg_names, intermediate.inject, true),
        )?
        .unwrap_or_default();

        // Determine auto_params using the priority chain:
        //   1. Relay:       always {where:T, order_by:T, limit:F, offset:F} (spec-mandated)
        //   2. Single-item: always all-false (no auto-params)
        //   3. List:        resolve per-query override on top of TOML defaults
        let auto_params = if intermediate.function.is_some() {
            // Not `resolve_auto_params`: the project-wide `[query_defaults]` are a
            // statement about SQL-backed list queries, and inheriting them here
            // would put `limit`/`offset`/`where` arguments on a field whose
            // resolution ignores them. A per-query flag is a different matter and is
            // refused above.
            AutoParams::default()
        } else if intermediate.relay {
            AutoParams::relay()
        } else if intermediate.returns_list {
            Self::resolve_auto_params(intermediate.auto_params.as_ref(), defaults)
        } else {
            AutoParams::default()
        };

        // The order this query's offset pages are cut in (#1303), resolved here
        // for the same reason `relay_cursor_column` is: the other pagination
        // family already declares its ordering key in the compiled schema. Before
        // the auto-param warnings, which are about what this answers.
        let pagination_order = Self::resolve_pagination_order(
            &intermediate.name,
            intermediate.pagination_order.as_deref(),
            &auto_params,
            intermediate.returns_list,
            intermediate.relay,
            defaults.pagination_order,
        )
        .and_then(|resolved| {
            Self::function_root_pagination_order(
                &intermediate.name,
                intermediate.sql_source_kind,
                resolved,
                defaults.pagination_order,
            )
        });
        let pagination_order = found::keep(&mut found, "", pagination_order)?.flatten();

        if intermediate.returns_list && !intermediate.relay {
            Self::warn_auto_params(&intermediate.name, &auto_params, pagination_order.as_ref());
        }

        let deprecation = intermediate
            .deprecated
            .map(|d| fraiseql_core::schema::DeprecationInfo { reason: d.reason });

        // Derive the keyset pagination column from the return type name.
        // Convention: User → pk_user, BlogPost → pk_blog_post (snake_case).
        let relay_cursor_column = if intermediate.relay {
            Some(format!("pk_{}", fraiseql_core::utils::to_snake_case(&intermediate.return_type)))
        } else {
            None
        };

        // Validate additional_views entries as safe SQL identifiers.
        for (index, view) in intermediate.additional_views.iter().enumerate() {
            if !Self::is_safe_sql_identifier(view) {
                found.push(Diagnostic::error(
                    DiagnosticCode::InvalidIdentifier,
                    format!("additional_views[{index}]"),
                    format!(
                        "Query '{}': additional_views entry {:?} is not a valid SQL identifier. \
                     Use only letters, digits, and underscores (must start with a letter or \
                     underscore).",
                        intermediate.name, view
                    ),
                ));
            }
        }

        // #846: the authored `rest` block reaches the compiled artifact here. Both this
        // site and its mutation counterpart used to write `None` unconditionally.
        let (rest_path, rest_method) = found::keep(
            &mut found,
            "",
            Self::convert_rest_annotation("Query", &intermediate.name, intermediate.rest),
        )?
        .unwrap_or_default();

        // A streaming export delivers a sequence of rows; a single-item query has no
        // sequence to deliver. Refused at compile time rather than at the first
        // request, which is the last point the authored intent is still visible —
        // the same rule `convert_rest_annotation` applies to an unknown HTTP verb.
        if intermediate.rest_stream && !intermediate.returns_list {
            found.push(Diagnostic::error(
                DiagnosticCode::SchemaConflict,
                "rest_stream",
                format!(
                    "Query '{}': rest_stream = true requires a list-returning query. The \
                 streaming representations (NDJSON, CSV, XLSX) deliver a sequence of \
                 rows, and this query returns one.",
                    intermediate.name
                ),
            ));
        }

        let requires_actor = found::keep(
            &mut found,
            "",
            super::parse_requires_actor("Query", &intermediate.name, &intermediate.requires_actor),
        )?
        .unwrap_or_default();
        found::unless_found(found)?;

        Ok(QueryDefinition {
            name: intermediate.name,
            return_type: intermediate.return_type,
            returns_list: intermediate.returns_list,
            // The count sibling is derived from this definition by
            // `count_sibling()`, never authored directly.
            returns_count: false,
            nullable: intermediate.nullable,
            arguments,
            sql_source: intermediate.sql_source,
            sql_source_kind: intermediate.sql_source_kind,
            function: intermediate.function,
            description: intermediate.description,
            auto_params,
            deprecation,
            jsonb_column: intermediate.jsonb_column.unwrap_or_else(|| "data".to_string()),
            relay: intermediate.relay,
            relay_cursor_column,
            relay_cursor_type: match intermediate.relay_cursor_type.as_deref() {
                Some("uuid") => CursorType::Uuid,
                _ => CursorType::Int64,
            },
            pagination_order,
            inject_params,
            read_routing: intermediate.read_routing,
            cache_ttl_seconds: intermediate.cache_ttl_seconds,
            additional_views: intermediate.additional_views,
            requires_role: intermediate.requires_role,
            expose: intermediate.expose,
            requires_actor,
            rest_path,
            rest_method,
            rest_stream: intermediate.rest_stream,
            native_columns: std::collections::BTreeMap::new(),
            where_bound,
        })
    }

    /// Whether a query may name `column` as the one its row's document is read from: only
    /// `data`, the column the runtime reads. A flat-column federation entity is sourced from
    /// its type, not from a query (ADR 0014), so the empty name is refused here too.
    fn is_a_document_column_the_runtime_reads(column: &str) -> bool {
        matches!(column, "data")
    }

    /// Refuse a `jsonb_column` the runtime does not read.
    ///
    /// Every read of a query's relation takes the row's document from `data`, so any other
    /// name compiles into an artifact whose first read fails with `column "data" does not
    /// exist`. The remedy is in the view, which can expose its document under that name.
    fn refuse_a_document_column_the_runtime_does_not_read(query: &IntermediateQuery) -> Result<()> {
        let Some(column) = query.jsonb_column.as_deref() else {
            return Ok(());
        };
        if Self::is_a_document_column_the_runtime_reads(column) {
            return Ok(());
        }
        let remedy = if column.is_empty() {
            "A flat-column federation entity declares its empty jsonb_column on its type, not on \
             a query; remove it here."
                .to_string()
        } else {
            format!(
                "Expose the document under that name in the view (`SELECT ..., {column} AS data \
                 FROM ...`) and remove jsonb_column."
            )
        };
        Err(found::refusal(
            DiagnosticCode::InvalidValue,
            "jsonb_column",
            format!(
                "Query '{}': jsonb_column = '{column}' is not a column the runtime reads. A query's \
             rows are read from a document column named `data`, so this query would fail on its \
             first read. {remedy}",
                query.name
            ),
        ))
    }

    /// Refuse the SQL-lowering settings beside a `function` declaration (#1329).
    ///
    /// A function-backed root field is answered by a declared function, not by
    /// reading a relation, so none of these has anything to act on. Carrying them
    /// silently is the failure mode this compiler keeps removing: the artifact
    /// would declare a setting the server reads and cannot apply, and the author
    /// would learn it from production rather than from the compile.
    ///
    /// `inject_params` is the one that matters most. It is how a query is scoped to
    /// the caller's tenant, and dropping it does not break a query — it widens one.
    ///
    /// Each refusal names the setting and says what to do instead, because "not
    /// supported" is the message that sends an author looking for a flag.
    fn refuse_sql_settings_on_a_function_backed_query(query: &IntermediateQuery) -> Result<()> {
        let Some(function) = query.function.as_deref() else {
            return Ok(());
        };
        let name = &query.name;
        let mut found = Vec::new();

        if query.sql_source.is_some() {
            found.push(Diagnostic::error(
                DiagnosticCode::SchemaConflict,
                "sql_source",
                format!(
                    "Query '{name}': declares both sql_source and function = '{function}'. A root \
                 field resolves one way — from a relation or from a function — and there is no \
                 precedence rule between them. Drop whichever one this field does not use."
                ),
            ));
        }
        if query.relay {
            found.push(Diagnostic::error(DiagnosticCode::SchemaConflict, "relay", format!("Query '{name}': relay = true cannot be combined with function = '{function}'. A \
                 Relay connection pages by keyset over a view's cursor column, which a \
                 function-backed field has not got. Return the page from the function itself, as \
                 a list.")));
        }
        if query.count {
            found.push(Diagnostic::error(
                DiagnosticCode::SchemaConflict,
                "count",
                format!(
                    "Query '{name}': count = true cannot be combined with function = '{function}'. \
                 The sibling is issued as SELECT COUNT(*) over the query's view, and this field \
                 has none. Return the total from the function, in its own field."
                ),
            ));
        }
        if !query.inject.is_empty() {
            found.push(Diagnostic::error(DiagnosticCode::SchemaConflict, "inject_params", format!("Query '{name}': inject_params cannot be combined with function = '{function}'. \
                 An injected param becomes a WHERE condition on the query's view, so on a \
                 function-backed field it would be accepted and never applied — and it is a \
                 scoping control, so dropping it widens the field rather than breaking it. The \
                 function runs as the caller and reads through the read bridge, where RLS and the \
                 caller's own claims already apply.")));
        }
        if let Some(order) = query.pagination_order.as_deref() {
            found.push(Diagnostic::error(DiagnosticCode::SchemaConflict, "pagination_order", format!("Query '{name}': pagination_order = '{order}' cannot be combined with function = \
                 '{function}'. It names the total order a LIMIT/OFFSET page over a relation falls \
                 back to, and this field reads none. The function decides the order of what it \
                 returns.")));
        }
        if let Some(rest) = query.rest.as_ref() {
            found.push(Diagnostic::error(
                DiagnosticCode::SchemaConflict,
                "rest",
                format!(
                    "Query '{name}': a rest block (path '{}') cannot be combined with function = \
                 '{function}'. A function-backed field is a GraphQL root field and is not \
                 exposed over REST at all: that surface is derived — it invents list/detail \
                 routes, filters and pagination from the type — and this field accepts none of \
                 them. Overriding a route it does not have would be accepted and never applied.",
                    rest.path
                ),
            ));
        }
        if query.rest_stream {
            found.push(Diagnostic::error(
                DiagnosticCode::SchemaConflict,
                "rest_stream",
                format!(
                    "Query '{name}': rest_stream = true cannot be combined with function = \
                 '{function}'. A streamed export reads the whole filtered relation and hands the \
                 rows over as they arrive; a function returns one value, whole."
                ),
            ));
        }
        if let Some(column) = query.jsonb_column.as_deref() {
            found.push(Diagnostic::error(
                DiagnosticCode::SchemaConflict,
                "jsonb_column",
                format!(
                    "Query '{name}': jsonb_column = '{column}' cannot be combined with function = \
                 '{function}'. It names the column a row's document is extracted from, and this \
                 field reads no row — the function returns the document itself."
                ),
            ));
        }
        if let Some(ttl) = query.cache_ttl_seconds {
            found.push(Diagnostic::error(
                DiagnosticCode::SchemaConflict,
                "cache_ttl_seconds",
                format!(
                    "Query '{name}': cache_ttl_seconds = {ttl} cannot be combined with function = \
                 '{function}'. A per-query TTL is applied to the row cache, keyed by the query's \
                 view, and this field reads none — so the number would be accepted and never \
                 applied. A function-backed field is not cached: every request runs the \
                 function."
                ),
            ));
        }
        if !query.additional_views.is_empty() {
            found.push(Diagnostic::error(
                DiagnosticCode::SchemaConflict,
                "additional_views",
                format!(
                    "Query '{name}': additional_views = {:?} cannot be combined with function = \
                 '{function}'. It names the views whose writes evict this query's cached rows, \
                 and a function-backed field caches none — every request runs the function — so \
                 the list would be accepted and never applied.",
                    query.additional_views
                ),
            ));
        }
        if !query.read_routing.is_default() {
            found.push(Diagnostic::error(DiagnosticCode::SchemaConflict, "read_routing", format!("Query '{name}': read_routing cannot be combined with function = '{function}'. It \
                 places this query's own reads on a primary or a replica, and a function-backed \
                 field issues none: the reads are the ones the function makes through the read \
                 bridge, which are routed by their own queries.")));
        }
        if let Some(declared) = query.auto_params.as_ref() {
            let flags = [
                ("where", declared.where_clause),
                ("order_by", declared.order_by),
                ("limit", declared.limit),
                ("offset", declared.offset),
            ];
            for (flag, _) in flags.into_iter().filter(|(_, v)| *v == Some(true)) {
                found.push(Diagnostic::error(DiagnosticCode::SchemaConflict, format!("auto_params.{flag}"), format!("Query '{name}': auto_params.{flag} = true cannot be combined with function = \
                     '{function}'. Auto-params are lowered into the statement this field would \
                     have run. Declare the argument explicitly instead, and let the function act \
                     on it.")));
            }
        }
        found::unless_found(found)
    }

    /// Refuse the reads a function root cannot serve, naming the query and the
    /// setting.
    ///
    /// A function root's rows exist only as the result of one call bound to the request's
    /// arguments; its count sibling counts the rows of that same call. Every read below
    /// issues a statement of its own over the query's relation — a keyset page, a streamed
    /// export — so each would have nothing to read. The server refuses those two too;
    /// refusing here says so before the first request does.
    /// A REST block is refused here only: the surface derives a detail route by id over the
    /// relation, which the server refuses as a row-shaped read.
    fn refuse_reads_a_function_root_cannot_serve(query: &IntermediateQuery) -> Result<()> {
        if query.sql_source_kind.is_relation() {
            return Ok(());
        }
        let name = &query.name;
        let Some(source) = query.sql_source.as_deref() else {
            return Err(found::refusal(
                DiagnosticCode::Missing,
                "sql_source",
                format!(
                    "Query '{name}': sql_source_kind = \"function\" names no function. Set \
                 sql_source to the set-returning function this query reads from."
                ),
            ));
        };
        let refused = [
            (
                query.relay,
                "relay",
                "relay = true",
                "a Relay connection pages by keyset over a cursor column of the relation",
            ),
            (
                query.rest_stream,
                "rest_stream",
                "rest_stream = true",
                "a streamed export reads the relation by a cursor",
            ),
            (
                query.rest.is_some(),
                "rest",
                "a rest block",
                "the REST surface derives list and detail routes over the relation",
            ),
        ];
        let found: Vec<Diagnostic> = refused
            .into_iter()
            .filter(|(set, ..)| *set)
            .map(|(_, setting_key, setting, why)| {
                Diagnostic::error(
                    DiagnosticCode::SchemaConflict,
                    setting_key,
                    format!(
                        "Query '{name}': {setting} cannot be combined with sql_source_kind = \
                         \"function\" (sql_source '{source}'): {why}, and this query reads the \
                         rows of one call. Return what it needs from the function, or read a \
                         view instead."
                    ),
                )
            })
            .collect();
        found::unless_found(found)
    }

    /// The page order of a function root: only one its author declared.
    ///
    /// The order a relation's pages fall back to is derived from the entity identity
    /// (`pk_<type>`, else `id`), a column a function returning `data` has not got. So a function
    /// root derives none, and pages in the order its function returns rows unless the client
    /// orders them; under `[query_defaults] pagination_order = "refuse"` its author declares
    /// the column instead.
    fn function_root_pagination_order(
        name: &str,
        kind: SourceKind,
        resolved: Option<PaginationOrder>,
        posture: PaginationPosture,
    ) -> Result<Option<PaginationOrder>> {
        if kind.is_relation() || resolved != Some(PaginationOrder::Identity) {
            return Ok(resolved);
        }
        if posture == PaginationPosture::Refuse {
            return Err(found::refusal(
                DiagnosticCode::Missing,
                "pagination_order",
                format!(
                    "Query '{name}': sql_source_kind = \"function\" has no entity identity to \
                 derive a page order from, and [query_defaults] pagination_order = \"refuse\" \
                 needs a total order for every paginated read. Declare pagination_order = \
                 \"<column>\", a unique column the function returns."
                ),
            ));
        }
        Ok(None)
    }

    /// A query's arguments, and the parameters among them filled from the request's
    /// `where`, each at its position among the function's parameters: the
    /// arguments with auto-param names are not parameters, so they are not counted.
    fn convert_query_arguments(
        query: &str,
        authored: Vec<IntermediateArgument>,
        declared: &DeclaredTypeNames,
    ) -> Result<(Vec<ArgumentDefinition>, Vec<WhereBoundParameter>)> {
        let mut found = Vec::new();
        let mut arguments = Vec::with_capacity(authored.len());
        let mut where_bound = Vec::new();
        let mut position = 0;
        for (index, mut argument) in authored.into_iter().enumerate() {
            let at = format!("arguments[{index}]");
            let is_parameter = !AUTO_PARAM_NAMES.contains(&argument.name.as_str());
            match argument.from_where.take() {
                Some(operand) => {
                    let parsed = found::keep(
                        &mut found,
                        &at,
                        Self::parse_where_operand(query, &argument.name, &operand),
                    )?;
                    if !is_parameter {
                        found.push(Diagnostic::error(
                            DiagnosticCode::DuplicateName,
                            format!("{at}.from_where"),
                            format!(
                                "Query '{query}': argument `{}` is an auto-param and cannot be \
                                 filled `from_where`",
                                argument.name
                            ),
                        ));
                    }
                    let converted =
                        found::keep(&mut found, &at, Self::convert_argument(argument, declared))?;
                    if let (Some((field, operator)), Some(argument), true) =
                        (parsed, converted, is_parameter)
                    {
                        where_bound.push(WhereBoundParameter {
                            argument,
                            field,
                            operator,
                            position,
                        });
                    }
                },
                None => {
                    if let Some(argument) =
                        found::keep(&mut found, &at, Self::convert_argument(argument, declared))?
                    {
                        arguments.push(argument);
                    }
                },
            }
            if is_parameter {
                position += 1;
            }
        }
        found::unless_found(found)?;
        Ok((arguments, where_bound))
    }

    /// The parameters `queries` fill from the request's `where`, checked against
    /// the types they read: each names a top-level scalar or enum field of the query's return
    /// type, of the parameter's own type, on a query that takes `where`, and no two read
    /// the same operand.
    ///
    /// `places` holds each query's place in the document's `queries`.
    ///
    /// # Errors
    ///
    /// Refuses each parameter that fails one of those, under its query's place.
    pub(super) fn check_where_bound(
        queries: &[QueryDefinition],
        places: &[usize],
        types: &[fraiseql_core::schema::TypeDefinition],
    ) -> Result<()> {
        let mut found = Vec::new();
        for (query, place) in queries
            .iter()
            .zip(places)
            .filter(|(q, _)| !q.where_bound.is_empty() && !q.returns_count)
        {
            let name = &query.name;
            let at = format!("queries[{place}]");
            if !query.auto_params.has_where {
                found.push(Diagnostic::error(
                    DiagnosticCode::SchemaConflict,
                    format!("{at}.auto_params"),
                    format!(
                        "Query '{name}': `from_where` reads the request's `where`, and this query \
                     takes none. Enable auto_params.where on it."
                    ),
                ));
            }
            let Some(returned) = types.iter().find(|t| t.name == query.return_type.as_str()) else {
                found.push(Diagnostic::error(
                    DiagnosticCode::UnknownType,
                    format!("{at}.return_type"),
                    format!(
                        "Query '{name}': `from_where` reads a field of its return type '{}', \
                     which is not a declared type",
                        query.return_type
                    ),
                ));
                continue;
            };
            let mut seen = HashSet::new();
            for bound in &query.where_bound {
                let parameter = &bound.argument.name;
                let operand = bound.operand();
                if !seen.insert(operand.clone()) {
                    found.push(Diagnostic::error(
                        DiagnosticCode::DuplicateName,
                        format!("{at}.arguments"),
                        format!(
                            "Query '{name}': two parameters read `where.{operand}`; each operand \
                         fills one parameter"
                        ),
                    ));
                }
                if query.arguments.iter().any(|a| a.name == *parameter)
                    || query.where_bound.iter().filter(|b| b.argument.name == *parameter).count()
                        > 1
                {
                    found.push(Diagnostic::error(
                        DiagnosticCode::DuplicateName,
                        format!("{at}.arguments"),
                        format!("Query '{name}': parameter `{parameter}` is declared twice"),
                    ));
                }
                let Some(field) = returned.find_field(&bound.field) else {
                    found.push(Diagnostic::error(
                        DiagnosticCode::UnknownField,
                        format!("{at}.arguments"),
                        format!(
                            "Query '{name}': parameter `{parameter}` reads `where.{operand}`, and \
                         '{}' has no field `{}`",
                            query.return_type, bound.field
                        ),
                    ));
                    continue;
                };
                let single_value = field.field_type.is_scalar()
                    || matches!(field.field_type, fraiseql_core::schema::FieldType::Enum(_));
                if !single_value || field.field_type != bound.argument.arg_type {
                    found.push(Diagnostic::error(
                        DiagnosticCode::InvalidValue,
                        format!("{at}.arguments"),
                        format!(
                            "Query '{name}': parameter `{parameter}` is {:?}, and the field it \
                         reads, `{}.{}`, is {:?}: a parameter filled from `where` has the \
                         field's own scalar or enum type",
                            bound.argument.arg_type,
                            query.return_type,
                            bound.field,
                            field.field_type
                        ),
                    ));
                }
            }
        }
        found::unless_found(found)
    }

    /// `<field>.<op>`, as a `from_where` names it.
    fn parse_where_operand(
        query: &str,
        argument: &str,
        operand: &str,
    ) -> Result<(String, BoundOperator)> {
        let parsed = operand.split_once('.').and_then(|(field, op)| {
            let operator = BoundOperator::from_key(op)?;
            (!field.is_empty()).then(|| (field.to_string(), operator))
        });
        parsed.ok_or_else(|| {
            found::refusal(
                DiagnosticCode::InvalidValue,
                "from_where",
                format!(
                    "Query '{query}': argument `{argument}` has from_where = \"{operand}\"; \
                 write `<field>.<op>`, a top-level field of the return type and one of \
                 eq, gt, gte, lt, lte"
                ),
            )
        })
    }

    /// Convert `IntermediateArgument` to `ArgumentDefinition`
    pub(super) fn convert_argument(
        intermediate: IntermediateArgument,
        declared: &DeclaredTypeNames,
    ) -> Result<ArgumentDefinition> {
        if let Some(operand) = &intermediate.from_where {
            return Err(found::refusal(
                DiagnosticCode::InvalidValue,
                "from_where",
                format!(
                    "argument `{}` has from_where = \"{operand}\", which fills a parameter of the \
                 function a query reads; only a query's arguments take it",
                    intermediate.name
                ),
            ));
        }
        let arg_type = Self::parse_field_type(&intermediate.arg_type, declared)?;

        let deprecation = intermediate
            .deprecated
            .map(|d| fraiseql_core::schema::DeprecationInfo { reason: d.reason });

        let default_value = intermediate
            .default
            .map(|v| fraiseql_core::schema::GraphQLValue::from_json(&v))
            .transpose()
            .with_context(|| {
                format!("invalid default value for argument `{}`", intermediate.name)
            })?;

        Ok(ArgumentDefinition {
            name: intermediate.name,
            arg_type,
            nullable: intermediate.nullable,
            default_value,
            description: intermediate.description,
            deprecation,
            localized: intermediate.localized,
        })
    }

    /// Resolve the final `AutoParams` for a list query using the priority chain:
    ///
    /// - `per_query`: flags explicitly set by the authoring-language decorator (`Some(v)`) or
    ///   absent (`None` → inherit from defaults)
    /// - `defaults`:  project-wide values from `[query_defaults]` in `fraiseql.toml`
    ///
    /// Relay queries and single-item queries are handled separately in `convert_query`
    /// and never reach this function.
    pub(super) fn resolve_auto_params(
        per_query: Option<&IntermediateAutoParams>,
        defaults: &IntermediateQueryDefaults,
    ) -> AutoParams {
        match per_query {
            None => AutoParams {
                has_where:    defaults.where_clause,
                has_order_by: defaults.order_by,
                has_limit:    defaults.limit,
                has_offset:   defaults.offset,
            },
            Some(p) => AutoParams {
                has_where:    p.where_clause.unwrap_or(defaults.where_clause),
                has_order_by: p.order_by.unwrap_or(defaults.order_by),
                has_limit:    p.limit.unwrap_or(defaults.limit),
                has_offset:   p.offset.unwrap_or(defaults.offset),
            },
        }
    }

    /// Resolve the order this query's `LIMIT`/`OFFSET` pages are cut in (#1303).
    ///
    /// Offline — no database is required and none is consulted. The derived answer
    /// is the relation's native `id` column ([`PaginationOrder::Identity`]), which
    /// ADR-0017 makes a base column of every read table and view (#1569); a compile
    /// with `--database` sharpens it afterwards to `pk_<type>` where the relation
    /// has that cheaper column, and refuses a relation with neither.
    ///
    /// | authored | paginates | posture | result |
    /// |---|---|---|---|
    /// | `"none"` | yes | `identity`/`allow` | `None` — the author owns the order |
    /// | `"none"` | yes | `refuse` | a compile error |
    /// | a column | yes | any | [`PaginationOrder::Column`] |
    /// | absent | yes | `identity`/`refuse` | [`PaginationOrder::Identity`] |
    /// | absent | yes | `allow` | `None` — the pre-#1303 behaviour |
    /// | anything | no | any | `None`, or an error if the author declared one |
    ///
    /// # Errors
    ///
    /// Returns an error when the declared column is not a safe SQL identifier —
    /// it is interpolated into `ORDER BY` — when a query that cannot paginate
    /// declares one at all, or when a `"none"` opt-out meets the `refuse` posture.
    /// The second is refused rather than ignored because an ordering that silently
    /// applies to nothing looks exactly like one that works, and the author is the
    /// only one who can see the difference.
    pub(super) fn resolve_pagination_order(
        name: &str,
        authored: Option<&str>,
        auto_params: &AutoParams,
        returns_list: bool,
        relay: bool,
        posture: PaginationPosture,
    ) -> Result<Option<PaginationOrder>> {
        // Relay is keyset-paginated on `relay_cursor_column` and never reads
        // `limit`/`offset` (`AutoParams::relay` turns both off), so it is
        // excluded by the flags below as well — naming it here makes the
        // exclusion a statement rather than a consequence.
        let paginates = returns_list && !relay && (auto_params.has_limit || auto_params.has_offset);

        let Some(authored) = authored else {
            // `allow` derives nothing — a query is ordered only where its author
            // said so. `refuse` derives exactly what `identity` does; the two
            // differ only on whether the opt-out below is permitted.
            return Ok(match posture {
                PaginationPosture::Identity | PaginationPosture::Refuse => {
                    paginates.then_some(PaginationOrder::Identity)
                },
                PaginationPosture::Allow => None,
            });
        };

        if !paginates {
            return Err(found::refusal(
                DiagnosticCode::SchemaMisplaced,
                "pagination_order",
                format!(
                    "Query '{name}': pagination_order = {authored:?} is set on a query that does \
                 not paginate. It orders `LIMIT`/`OFFSET` pages, and this query has none — \
                 {}. Drop the setting, or enable limit/offset.",
                    if relay {
                        "relay=true paginates by cursor, ordered by relay_cursor_column"
                    } else if returns_list {
                        "auto_params disables both limit and offset"
                    } else {
                        "it returns a single item"
                    }
                ),
            ));
        }

        if authored.eq_ignore_ascii_case("none") {
            if posture == PaginationPosture::Refuse {
                return Err(found::refusal(
                    DiagnosticCode::InvalidValue,
                    "pagination_order",
                    format!(
                        "Query '{name}': pagination_order = \"none\" is refused — \
                     [query_defaults] pagination_order = \"refuse\" says every paginated read \
                     in this deployment has a total order, with no exceptions. Declare a \
                     unique column instead, or change the posture."
                    ),
                ));
            }
            return Ok(None);
        }

        if !fraiseql_core::schema::is_safe_sql_identifier(authored) {
            return Err(found::refusal(
                DiagnosticCode::InvalidIdentifier,
                "pagination_order",
                format!(
                    "Query '{name}': pagination_order {authored:?} is not a valid SQL identifier. \
                 Use only letters, digits and underscores — the value is interpolated into \
                 ORDER BY, not bound as a parameter."
                ),
            ));
        }

        Ok(Some(PaginationOrder::Column(authored.to_owned())))
    }

    /// Emit compile-time warnings for problematic auto-param combinations.
    ///
    /// Called for non-relay list queries after resolving their final `AutoParams`
    /// and the order their pages are cut in — the second decides whether the
    /// first has anything to say about page determinism (#1303).
    pub(super) fn warn_auto_params(
        name: &str,
        params: &AutoParams,
        pagination_order: Option<&PaginationOrder>,
    ) {
        for message in Self::auto_param_warnings(name, params, pagination_order) {
            warn!(query = name, "{message}");
        }
    }

    /// What [`warn_auto_params`](Self::warn_auto_params) has to say about a resolved
    /// `AutoParams`, as values.
    ///
    /// Split from the emission so the rules can be asserted. A `tracing::warn!` is a
    /// side effect no test in this crate observes, and all three of these warnings are
    /// about a configuration that compiles cleanly and misbehaves at request time —
    /// exactly the kind that must not be able to go missing unnoticed.
    pub(super) fn auto_param_warnings(
        name: &str,
        params: &AutoParams,
        pagination_order: Option<&PaginationOrder>,
    ) -> Vec<String> {
        let mut warnings = Vec::new();
        if !params.has_limit {
            warnings.push(format!(
                "List query '{name}' has limit disabled and is not a Relay query. \
                 This query is unbounded and may scan the full table. \
                 Consider a SQL-level LIMIT in the view, or use relay=true."
            ));
        }
        // #1303: this used to fire on `limit && !order_by`, which was both too
        // narrow and too wide. Too narrow because a query the client *can* sort is
        // just as non-deterministic when the client does not; too wide because a
        // query whose pages carry a total order is deterministic whatever
        // `order_by` says. The condition is now the thing itself: this query
        // paginates and nothing orders its pages. It is reachable in exactly two
        // ways — the author declared `pagination_order = "none"`, or the
        // deployment set `[query_defaults] pagination_order = "allow"` — and in
        // both the answer is a SQL-level `ORDER BY`, which is the only remedy left.
        if params.has_limit && pagination_order.is_none() {
            warnings.push(format!(
                "List query '{name}' paginates and nothing orders its pages, so two pages of \
                 the same relation can overlap and skip rows. The SQL view must carry its own \
                 ORDER BY, or declare pagination_order to have the compiler apply one."
            ));
        }
        // #1283: the configuration is legal, and the REST surface it produces is a list
        // route that accepts no filter at all. Worth saying at compile time because the
        // author is the only one who can see the setting: a client discovers it as a
        // `400` on every filter parameter, and before the refusal existed it discovered
        // nothing — the filter was validated, dropped, and the whole relation returned
        // under a `200`.
        if !params.has_where {
            warnings.push(format!(
                "List query '{name}' accepts no client filter (where_clause = false). \
                 Over REST every filter parameter — `?field=value`, `?field[op]=value`, \
                 `?filter=`, `?or=`/`?and=`/`?not=` and `?search=` — is refused with 400, \
                 and the generated OpenAPI document publishes none of them; over GraphQL \
                 the query exposes no `where` argument. Set where_clause = true to make \
                 this query filterable."
            ));
        }
        warnings
    }
}
