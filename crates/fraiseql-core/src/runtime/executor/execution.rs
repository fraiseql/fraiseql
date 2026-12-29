//! Core query execution — `execute()` and the shared `execute_dispatch()`.

use std::{sync::Arc, time::Duration};

use super::{Executor, QueryType, pipeline, root_type_name, support};
use crate::{
    error::{FraiseQLError, Result},
    security::SecurityContext,
};

impl Executor {
    /// Execute a GraphQL query string and return a serialized JSON response.
    ///
    /// Applies the configured query timeout if one is set. Handles queries,
    /// mutations, introspection, federation, and node lookups.
    ///
    /// If `RuntimeConfig::query_validation` is set, `QueryValidator::validate()`
    /// runs first (before parsing or SQL dispatch) to enforce size, depth, and
    /// complexity limits. This protects direct `fraiseql-core` embedders that do
    /// not route through `fraiseql-server`.
    ///
    /// # Errors
    ///
    /// - `FraiseQLError::Validation` — query violates configured depth/complexity/alias limits
    ///   (only when `RuntimeConfig::query_validation` is `Some`).
    /// - `FraiseQLError::Timeout` — query exceeded `RuntimeConfig::query_timeout_ms`.
    /// - Any error returned by `execute_dispatch`.
    pub async fn execute(
        &self,
        query: &str,
        variables: Option<&serde_json::Value>,
    ) -> Result<serde_json::Value> {
        // Anonymous entry: no principal. GATE-1, the parse cache, multi-root
        // fan-out, and dispatch all live in the shared `execute_dispatch`.
        //
        // No operation name: the document must define exactly one operation
        // (GraphQL § 6.1). Callers that carry an `operationName` — every HTTP
        // request does — must use [`execute_operation`](Self::execute_operation)
        // instead, or a two-operation document silently runs the first one.
        self.execute_with_timeout(query, variables, None, None).await
    }

    /// Execute a document, selecting the operation named by `operation_name`
    /// (GraphQL § 6.1 *`GetOperation`*).
    ///
    /// [`execute`](Self::execute) is this with `None`, which requires the
    /// document to define exactly one operation.
    ///
    /// # Errors
    ///
    /// - [`FraiseQLError::Parse`] — the document does not parse, names an operation that does not
    ///   exist, or defines several operations while `operation_name` is `None`.
    /// - Any error returned by [`execute`](Self::execute).
    pub async fn execute_operation(
        &self,
        query: &str,
        variables: Option<&serde_json::Value>,
        operation_name: Option<&str>,
    ) -> Result<serde_json::Value> {
        self.execute_with_timeout(query, variables, None, normalize_operation_name(operation_name))
            .await
    }

    /// [`execute_operation`](Self::execute_operation), answered as the body a transport sends.
    ///
    /// The same response, byte for byte, as serializing `execute_operation`'s `Value`.
    ///
    /// # Errors
    ///
    /// Any error returned by [`execute_operation`](Self::execute_operation).
    pub async fn execute_operation_body(
        &self,
        query: &str,
        variables: Option<&serde_json::Value>,
        operation_name: Option<&str>,
    ) -> Result<super::ResponseBody> {
        self.execute_with_timeout_body(
            query,
            variables,
            None,
            normalize_operation_name(operation_name),
            true,
        )
        .await
    }

    /// Whether `security_context` would be refused the operation `query` defines before
    /// any of it reads or writes, decided without running it: for a caller that runs the
    /// operation later, such as an async submission.
    ///
    /// The document meets what execution meets before it is routed (its classification,
    /// its variables, GATE-1 and the operation authorizer), then its root's own gates as
    /// the runner applies them: a query root's operation gate, row scope and field-level
    /// RBAC at every level of its selection; a mutation root's gates before its
    /// transaction and its payload's read gates. Nothing reads the database. The configured
    /// operation `Authorizer` is asked here and again when the operation runs, so one that
    /// counts or logs its decisions sees both. A mutation's `before:mutation` chain, a
    /// field authorizer's decision over a served document and row security over the rows
    /// are decided only when the operation runs; so are a document of several roots and
    /// an aggregate, window, node, federation or introspection root.
    ///
    /// # Errors
    ///
    /// The error execution would refuse the operation with, before reading:
    /// [`FraiseQLError::Authorization`] for a principal its gates deny.
    pub fn authorize_operation(
        &self,
        query: &str,
        variables: Option<&serde_json::Value>,
        security_context: Option<&SecurityContext>,
    ) -> Result<()> {
        crate::runtime::executor::support::security::enforce_enrichment_resolved(
            &self.ctx.schema,
            security_context,
        )?;
        let (entry, defaulted) = self.admit_document(query, variables, security_context, None)?;
        let (query_type, maybe_parsed, _, completion, document_variables, roots) =
            &entry.classification;
        let variables = defaulted.as_ref().or(variables);
        match query_type {
            QueryType::Regular => {
                let (Some(parsed), Some(completion)) = (maybe_parsed, completion) else {
                    return Ok(());
                };
                if pipeline::is_multi_root(parsed) {
                    return Ok(());
                }
                let query_match = self.ctx.matcher.match_resolved_for(
                    Arc::clone(parsed),
                    &completion.selections,
                    variables,
                    security_context,
                )?;
                self.query_runner()
                    .plan_regular_match(query_match, variables, security_context)
                    .map(|_| ())
            },
            QueryType::Mutation {
                roots: mutation_roots,
            } => {
                self.check_mutation_variable_positions(
                    mutation_roots,
                    document_variables,
                    security_context,
                )?;
                let kept = roots.kept(variables)?;
                for root in mutation_roots.iter().filter(|root| kept.contains(&root.response_key)) {
                    super::runners::mutation::authorize_write(
                        &self.ctx,
                        &root.name,
                        variables,
                        security_context,
                        self.document_write_selections(&root.name, &root.selections)?,
                        super::runners::mutation::WriteArguments::Document(&root.arguments),
                    )?;
                }
                Ok(())
            },
            _ => Ok(()),
        }
    }

    /// Apply the configured query timeout (if any) around `execute_dispatch`.
    ///
    /// Shared by the anonymous [`execute`](Self::execute) and the authenticated
    /// `execute_with_security` entry points so both honor `query_timeout_ms`
    /// identically.
    ///
    /// # Errors
    ///
    /// - [`FraiseQLError::Timeout`] — execution exceeded `query_timeout_ms`.
    /// - Any error returned by [`execute_dispatch`](Self::execute_dispatch).
    pub(super) async fn execute_with_timeout(
        &self,
        query: &str,
        variables: Option<&serde_json::Value>,
        security_context: Option<&SecurityContext>,
        operation_name: Option<&str>,
    ) -> Result<serde_json::Value> {
        self.execute_with_timeout_body(query, variables, security_context, operation_name, false)
            .await
            .and_then(super::ResponseBody::into_value)
    }

    /// [`execute_with_timeout`](Self::execute_with_timeout), answered as the body a
    /// transport sends: with `raw`, a read whose rows need no shaping in Rust is answered
    /// as the bytes the database serialized.
    ///
    /// # Errors
    ///
    /// As [`execute_with_timeout`](Self::execute_with_timeout).
    pub(super) async fn execute_with_timeout_body(
        &self,
        query: &str,
        variables: Option<&serde_json::Value>,
        security_context: Option<&SecurityContext>,
        operation_name: Option<&str>,
        raw: bool,
    ) -> Result<super::ResponseBody> {
        // #1336 backstop: a principal that never passed a transport's enrichment seam
        // does not execute. Placed here rather than at the four public entry points
        // above it, because every GraphQL-document path funnels through this one.
        crate::runtime::executor::support::security::enforce_enrichment_resolved(
            &self.ctx.schema,
            security_context,
        )?;

        // #1314: what the served response says about itself (a similarity search that may
        // have stopped short) rides in `extensions.notices`, collected while it executes.
        // #1562: GATE-1, the cost cap, classification and matching read one parse of the
        // document, inside the transport's scope when it opened one, and a document this
        // executor parsed before is not parsed again.
        // Boxed: the scope holds the whole dispatch, and every caller awaits this future.
        let run =
            self.ctx
                .documents
                .scope(crate::runtime::notices::collect_notices(Box::pin(async {
                    if self.ctx.config.query_timeout_ms > 0 {
                        let timeout_duration =
                            Duration::from_millis(self.ctx.config.query_timeout_ms);
                        tokio::time::timeout(
                            timeout_duration,
                            self.execute_dispatch(
                                query,
                                variables,
                                security_context,
                                operation_name,
                                raw,
                            ),
                        )
                        .await
                        .map_err(|_| {
                            // Truncate query (char-boundary-safe) for error reporting.
                            let query_snippet =
                                crate::utils::text::truncate_for_display(query, 100);
                            FraiseQLError::Timeout {
                                timeout_ms: self.ctx.config.query_timeout_ms,
                                query:      Some(query_snippet),
                            }
                        })?
                    } else {
                        self.execute_dispatch(
                            query,
                            variables,
                            security_context,
                            operation_name,
                            raw,
                        )
                        .await
                    }
                })));
        // With read replicas, this principal's writes pin only its own reads to the
        // primary. A request with no principal keeps the pin every write sets.
        let (response, notices) = match security_context {
            Some(context) => {
                fraiseql_db::with_write_pin_principal(&write_pin_principal(context), run).await
            },
            None => run.await,
        };
        // Notices ride in the body, so a response that carries any is built as a tree.
        let response = response?;
        if notices.is_empty() {
            return Ok(response);
        }
        Ok(super::ResponseBody::Value(crate::runtime::notices::with_notices(
            response.into_value()?,
            &notices,
        )))
    }

    /// What a document meets before it is routed to a runner, on every path that executes
    /// one and on [`authorize_operation`](Self::authorize_operation): its classification
    /// (cached), its variables checked and defaulted, GATE-1 and the operation authorizer.
    /// The classification, and the variables with their declared defaults when the request
    /// omitted any.
    ///
    /// # Errors
    ///
    /// The classification's, the variables' checks', GATE-1's and the authorizer's.
    fn admit_document(
        &self,
        query: &str,
        variables: Option<&serde_json::Value>,
        security_context: Option<&SecurityContext>,
        operation_name: Option<&str>,
    ) -> Result<(Arc<support::classify::CachedClassification>, Option<serde_json::Value>)> {
        let entry = self.classify_cached(query, operation_name, security_context)?;
        let (query_type, maybe_parsed, variable_defaults, _, document_variables, _) =
            &entry.classification;

        // GraphQL § 5.8.2 and § 5.8.4, per request: a declared type resolves against the
        // schema this caller may see, which the shared classification cannot know.
        self.check_variables(document_variables, security_context)?;
        // § 6.1.2: each supplied value is of its declared type, once per operation and for
        // every operation type, on the variables as the request sent them.
        self.check_variable_values(document_variables, variables)?;

        // GraphQL § 6.4.1 (#1504): a variable the request omits takes its declared
        // default, before anything reads the variables — GATE-1, the authorizer and
        // every runner — so `$l: Int = 1` limits the read and a defaulted `where`
        // filters it. The defaults belong to the document, so they are cached with
        // its classification and merged here, per request.
        let defaulted =
            crate::graphql::value_json::with_variable_defaults(variable_defaults, variables);
        let variables = defaulted.as_ref().or(variables);

        // GATE 1: query-structure validation (DoS protection for direct embedders).
        // Runs on BOTH the anonymous and authenticated paths (L-gate1-skip).
        self.run_gate1(query, variables)?;

        // 1b. Operation-level authorization (#422). Runs before single- AND
        //     multi-root dispatch so a deny short-circuits the parallel pipeline.
        //     Mutations are gated downstream at `execute_mutation_impl`.
        //     Fail-closed: a `Deny` or any policy error → 403.
        if let Some(authorizer) = self.ctx.config.authorizer.as_ref() {
            let ops = support::authz::collect_authz_ops(
                query_type,
                maybe_parsed.as_deref(),
                &self.ctx.schema,
            );
            crate::security::authorizer::enforce_authz(
                authorizer.as_ref(),
                security_context,
                &ops,
                variables,
            )?;
        }
        Ok((entry, defaulted))
    }

    /// GATE 1: query-structure validation (depth/complexity/size `DoS` limits).
    ///
    /// The single implementation behind every entry point: `execute_dispatch` calls
    /// this, so the gate cannot drift between them (#736).
    ///
    /// The validator is resolved once at construction: the embedder-installed
    /// `RuntimeConfig::query_validation` when set, otherwise derived from the
    /// compiled schema's declared `[validation]` limits (#379). Variables are
    /// threaded through so a variable-valued pagination argument is scored at
    /// its resolved value, not the fail-closed ceiling (#869).
    fn run_gate1(&self, query: &str, variables: Option<&serde_json::Value>) -> Result<()> {
        self.ctx.gate1.validate_with_variables(query, variables).map_err(|e| {
            FraiseQLError::Validation {
                message: e.to_string(),
                path:    Some("query".to_string()),
            }
        })?;

        // #379: the compiled [security.cost_budget] per_request_max is enforced
        // here, at the one chokepoint every document-executing transport
        // shares, so no transport can serve an operation the operator declared
        // too expensive. An unparseable document is left for the dispatch's own
        // parse-error path.
        if let Some(cap) = self.ctx.config.max_operation_cost {
            if let Ok(doc) = crate::graphql::parse_graphql_document(query) {
                let cost = crate::graphql::estimate_query_cost(
                    &doc,
                    &self.ctx.schema.operation_cost_weights,
                    variables,
                    &self.ctx.list_shapes,
                ) as u64;
                if cost > cap {
                    return Err(FraiseQLError::CostExceeded {
                        message: format!(
                            "operation cost {cost} exceeds the schema-wide per-request maximum of \
                             {cap} ([security.cost_budget] per_request_max)"
                        ),
                        cost,
                        limit: cap,
                        retry_after_secs: None,
                    });
                }
            }
        }
        Ok(())
    }

    /// Answer an introspection document: every root, under its response key
    /// (GraphQL § 2.7), with `__type`'s name read from this request (#1445).
    ///
    /// The answer is the schema as `security_context` may see it: an operation its
    /// `requires_role` refuses to this caller is not listed.
    ///
    /// A data root cannot be answered here, and is refused rather than dropped.
    fn execute_introspection(
        &self,
        parsed: &crate::graphql::ParsedQuery,
        kept: &std::collections::HashSet<String>,
        variables: Option<&serde_json::Value>,
        security_context: Option<&SecurityContext>,
    ) -> Result<serde_json::Value> {
        let (view_key, view) =
            self.ctx.introspection.for_caller(&self.ctx.schema, security_context);
        let vars: std::collections::HashMap<String, serde_json::Value> = match variables {
            Some(serde_json::Value::Object(map)) => {
                map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
            },
            _ => std::collections::HashMap::new(),
        };

        let mut data = serde_json::Map::new();
        for root in parsed.selections.iter().filter(|root| kept.contains(root.response_key())) {
            let value = match root.name.as_str() {
                "__schema" => self.project_introspection(
                    &format!("__schema\u{1}{view_key}"),
                    &view.schema_response,
                    root,
                    parsed,
                ),
                "__type" => {
                    crate::runtime::validate_variable_positions(
                        &self.ctx.schema,
                        "Query.__type",
                        &[crate::runtime::type_name_argument()],
                        &root.arguments,
                        &parsed.variables,
                    )?;
                    let type_name = introspection_type_name(root, &vars)?;
                    let built = Arc::new(view.get_type_response(&type_name));
                    // The type name and the caller's view are part of the memo key:
                    // two `__type` roots with the same selection set but a different
                    // name, or asked by callers who see different schemas, project
                    // different values.
                    self.project_introspection(
                        &format!("__type\u{1}{type_name}\u{1}{view_key}"),
                        &built,
                        root,
                        parsed,
                    )
                },
                "__typename" => {
                    serde_json::Value::String(root_type_name(&parsed.operation_type).to_string())
                },
                other => {
                    return Err(FraiseQLError::Validation {
                        message: format!(
                            "`{other}` cannot be selected in the same operation as `__schema` or \
                             `__type`: send it as a separate request"
                        ),
                        path:    Some(root.response_key().to_string()),
                    });
                },
            };
            data.insert(root.response_key().to_string(), value);
        }
        Ok(serde_json::json!({ "data": data }))
    }

    /// Project the value a pre-built introspection response holds for `root`
    /// onto that root's selection set (GraphQL § 6.3), memoised by the shape of
    /// the selection set.
    ///
    /// `memo_root` keys the cache and must distinguish values that differ for
    /// reasons other than the selection set — hence the type name is folded into
    /// it for `__type`.
    ///
    /// Falls back to the unprojected value when there is no selection to project
    /// against: over-delivering is strictly better than answering with nothing.
    fn project_introspection(
        &self,
        memo_root: &str,
        built: &Arc<serde_json::Value>,
        root: &crate::graphql::FieldSelection,
        parsed: &crate::graphql::ParsedQuery,
    ) -> serde_json::Value {
        use support::introspection_projection as projection;

        let inner = built
            .get("data")
            .and_then(|d| d.get(&root.name))
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        // Fragments and directives are resolved first so a spread projects like
        // an inline selection.
        let Ok(selections) = crate::graphql::selection_set::resolve(
            &root.nested_fields,
            &parsed.fragments,
            self.max_query_depth(),
        ) else {
            return inner;
        };
        if selections.is_empty() {
            return inner;
        }

        let key = projection::selection_shape_hash(memo_root, &selections);
        if let Some(hit) = self.ctx.introspection_projections.get(&key) {
            return hit.as_ref().clone();
        }
        let projected = Arc::new(projection::project(&inner, &selections));
        self.ctx.introspection_projections.insert(key, Arc::clone(&projected));
        projected.as_ref().clone()
    }

    /// Hold the values `variables` supplies to the declarations of `query`'s operation
    /// (GraphQL § 6.1.2), exactly as the dispatch does before it runs anything.
    ///
    /// For a transport that reads a request's values itself before handing the request to
    /// the executor, such as a streamed read's plan, so it never reads a value the dispatch
    /// would refuse. `caller` is the view the document is classified in, as the dispatch
    /// classifies it.
    ///
    /// # Errors
    ///
    /// The document's own refusal (a parse error, an undefined variable, an unknown
    /// operation), or [`FraiseQLError::Validation`] naming the first variable whose value is
    /// not of its declared type.
    pub fn check_document_variables(
        &self,
        query: &str,
        operation_name: Option<&str>,
        variables: Option<&serde_json::Value>,
        caller: Option<&SecurityContext>,
    ) -> Result<()> {
        let entry = self.classify_cached(query, operation_name, caller)?;
        self.check_variable_values(&entry.classification.4, variables)
    }

    /// Classify a document, memoising the verdict in the parse cache.
    ///
    /// The one place a document is turned into a [`QueryType`]. Both
    /// [`execute_dispatch`](Self::execute_dispatch) — which routes on the verdict —
    /// and [`execute_for_guest`](Self::execute_for_guest) — which refuses a write
    /// on it — go through here, so the refusal cannot answer a different question
    /// than the dispatch it is guarding.
    ///
    /// Only the `Ok` pair is cached, so a document rejected by GraphQL § 5.8.3 is
    /// re-checked rather than serving a cached verdict; and because validity of a
    /// *definition* is a property of the document alone — never of this request's
    /// variable *values* — caching the accepted verdict is sound.
    ///
    /// The verdict is shared by `Arc`, not copied out per request (#1562), and a hit
    /// is used only when the entry was computed for this very document and operation
    /// (see [`CachedClassification`](support::classify::CachedClassification)).
    ///
    /// A verdict is per view: the document's fragments are judged against the types
    /// `caller` may see, so two callers seeing different schemas get their own entry.
    fn classify_cached(
        &self,
        query: &str,
        operation_name: Option<&str>,
        caller: Option<&SecurityContext>,
    ) -> Result<Arc<support::classify::CachedClassification>> {
        let view = self.ctx.introspection.keyed_caller_schema(&self.ctx.schema, caller);
        self.classify_cached_in(query, operation_name, view.as_ref())
    }

    /// [`classify_cached`](Self::classify_cached) in `view`, a caller view and its key;
    /// `None` for the full schema.
    fn classify_cached_in(
        &self,
        query: &str,
        operation_name: Option<&str>,
        view: Option<&(String, Arc<crate::schema::CompiledSchema>)>,
    ) -> Result<Arc<support::classify::CachedClassification>> {
        let key = view.map(|(key, _)| key.as_str());
        let cache_key = parse_cache_key(query, operation_name, key);
        if let Some(entry) = self.ctx.parse_cache.get(&cache_key) {
            if entry.answers(query, operation_name, key) {
                return Ok(entry);
            }
        }
        let visible = view.map_or(&self.ctx.schema, |(_, visible)| &**visible);
        let entry = Arc::new(support::classify::CachedClassification::new(
            query,
            operation_name,
            key,
            self.classify_query_in_view(query, operation_name, visible)?,
        ));
        self.ctx.parse_cache.insert(cache_key, Arc::clone(&entry));
        Ok(entry)
    }

    /// How long a client or a shared cache may reuse this document's response, in
    /// seconds (#1564): the smallest `cache_ttl_seconds` among its root fields.
    ///
    /// `None` — reuse nothing — unless the document parses, selects a plain query
    /// operation, and **every** root is a query that declares a positive TTL: one root
    /// without one makes the whole response as fresh as that root, which is not at all.
    /// Introspection, mutations, aggregates and the rest answer `None`, and so does a
    /// document holding an aggregate or window root beside others: no query declares one. Whether a
    /// response may be shared at all is the transport's decision (it knows who asked);
    /// this says only how long the data may be reused.
    ///
    /// A function-backed root is never reusable, whatever TTL its definition carries: the
    /// function runs per request, as its caller, and may answer with something minted for
    /// that caller alone, such as a download link. Nor is a root whose documents carry a
    /// period flag, computed against the read's own `now()`.
    #[must_use]
    pub fn response_cache_ttl(&self, query: &str, operation_name: Option<&str>) -> Option<u64> {
        // Asked of a document already answered: its routing is the same in every view, and a
        // TTL reads nothing else, so the full schema's verdict is the one read.
        let entry = self
            .classify_cached_in(query, normalize_operation_name(operation_name), None)
            .ok()?;
        let (QueryType::Regular, Some(parsed), ..) = &entry.classification else {
            return None;
        };
        parsed
            .selections
            .iter()
            .map(|root| {
                let query = self.ctx.schema.find_query(&root.name)?;
                // A read carrying period flags is as fresh as the day it was read on.
                if query.function.is_some()
                    || crate::runtime::period::reaches_period(&self.ctx.schema, &query.return_type)
                {
                    return None;
                }
                query.cache_ttl_seconds.filter(|ttl| *ttl > 0)
            })
            .collect::<Option<Vec<u64>>>()?
            .into_iter()
            .min()
    }

    /// Execute a guest's document as `security_context`: one the engine would **not**
    /// execute as a write (#1328), or, with `writes`, a write too.
    ///
    /// The engine half of the `before:mutation` read bridge. It is
    /// [`execute_with_timeout`](Self::execute_with_timeout) with one thing in
    /// front: a document the classifier calls a mutation is refused by name,
    /// before dispatch, so the bridge cannot become a second write path.
    ///
    /// The refusal is decided on
    /// [`classify_cached`](Self::classify_cached) — the same verdict, from the same
    /// memoised classification, that `execute_dispatch` would have routed on. A
    /// second, independent parse here could disagree with the dispatch it is meant
    /// to guard; this cannot.
    ///
    /// No operation name: the guest bridge (`fraiseql_query`) has no field to carry
    /// one, so a multi-operation document is already refused as ambiguous by
    /// GraphQL § 6.1.
    ///
    /// The refusal is also what terminates the recursion. A hook reaches this
    /// through `execute_mutation_impl`, so a bridge that executed a mutation would
    /// run that mutation's own `before:mutation` chain, which would issue the same
    /// document again: with the check removed, the pin in
    /// `runners::mutation::tests::before_mutation_read_bridge` does not fail an
    /// assertion, it overflows the stack.
    ///
    /// # A `request:mutation` function writes
    ///
    /// With `writes`, the bridge a function answering a mutation writes through, a mutation
    /// is executed rather than refused: through the same dispatch, chokepoint and gates as
    /// the caller's own would be, as the caller. No hook reaches this with `writes`, so the
    /// recursion above cannot form; the function-backed roots below are refused either way.
    ///
    /// # A guest's read is charged to its request
    ///
    /// With `meter`, the request's, the read is charged the cost a transport's admission
    /// scores a document at, after the refusals above and before it runs: a hook or a
    /// function-backed query's function reads on the request's behalf, so its reads spend
    /// the request's cost budgets. A refused charge is the read's error, unchanged.
    ///
    /// # Re-entry into a function is refused (#1329)
    ///
    /// A document whose root field is **function-backed** is refused here too, and
    /// for a reason of the same kind: the bridge is what a guest reads through, so a
    /// guest reading a function-backed field spins a second isolate inside the first,
    /// and a field that reads itself recurses until the query timeout, one isolate
    /// per level. Root fields are the only place a function can be bound, so
    /// checking the roots checks the document.
    ///
    /// This is the guest-side half of the "one invocation per query" property the
    /// root-only rule gives the client-side half of. Composition belongs inside the
    /// function, where it costs no isolate.
    ///
    /// # Errors
    ///
    /// - [`FraiseQLError::Authorization`] — the document's operation is a mutation, and `writes` is
    ///   off.
    /// - [`FraiseQLError::Validation`] — a root field is function-backed (#1329).
    /// - [`FraiseQLError::CostExceeded`] — `meter` refused the read's cost.
    /// - Any error returned by [`execute_with_timeout`](Self::execute_with_timeout).
    pub(super) async fn execute_for_guest(
        &self,
        query: &str,
        variables: Option<&serde_json::Value>,
        security_context: Option<&SecurityContext>,
        meter: Option<&dyn crate::security::CostMeter>,
        writes: bool,
    ) -> Result<serde_json::Value> {
        let entry = self.classify_cached(query, None, security_context)?;
        let (query_type, parsed, ..) = &entry.classification;
        let mutation = matches!(query_type, QueryType::Mutation { .. });
        if mutation && !writes {
            return Err(FraiseQLError::Authorization {
                message:  "the before:mutation read bridge is read-only: this document is a \
                           mutation, and a before-hook may not write"
                    .to_string(),
                action:   Some("before_mutation_read".to_string()),
                resource: None,
            });
        }
        // A mutation's roots are classified into its `MutationRoot`s, not the parse.
        let roots: Vec<&str> = match query_type {
            QueryType::Mutation { roots } => roots.iter().map(|root| root.name.as_str()).collect(),
            _ => parsed
                .as_ref()
                .map_or_default(|p| p.selections.iter().map(|root| root.name.as_str()).collect()),
        };
        self.refuse_function_backed_roots(&roots, mutation)?;
        // A guest's read is the request's: charged to its meter, before it runs, the cost
        // a transport's admission scores a document at. An unparseable document is left
        // for the dispatch's own parse-error path.
        if let Some(meter) = meter {
            if let Ok(document) = crate::graphql::parse_graphql_document(query) {
                meter.charge(crate::graphql::estimate_query_cost(
                    &document,
                    &self.ctx.schema.operation_cost_weights,
                    variables,
                    &self.ctx.list_shapes,
                ) as u64)?;
            }
        }
        self.execute_with_timeout(query, variables, security_context, None).await
    }

    /// Refuse a guest read whose root field is answered by a function (#1329).
    ///
    /// Keyed on the field **name**, never the alias, for the same reason the
    /// `before:mutation` chain is: an alias changes only the response key, and
    /// keying on it would let `alias: quotePreview` through the check that
    /// `quotePreview` fails.
    fn refuse_function_backed_roots(&self, roots: &[&str], mutation: bool) -> Result<()> {
        for &root in roots {
            let function = if mutation {
                self.ctx.schema.find_mutation(root).and_then(|m| m.function.as_deref())
            } else {
                self.ctx.schema.find_query(root).and_then(|q| q.function.as_deref())
            };
            if let Some(function) = function {
                return Err(FraiseQLError::Validation {
                    message: format!(
                        "`{root}` is backed by the function `{function}`, and a function may not be \
                         invoked from inside another one: the bridge would spin a second \
                         isolate inside the first, and a field reading itself would recurse \
                         until the query timed out. Call what that function calls, or move the \
                         shared work into a module both import.",
                    ),
                    path:    Some(root.to_string()),
                });
            }
        }
        Ok(())
    }

    /// Unified query dispatch for both the anonymous and authenticated entry
    /// points (H19). `security_context` is `None` for anonymous requests and
    /// `Some` for authenticated ones; it threads through GATE-1, the parse
    /// cache, the multi-root fan-out, and every per-operation runner so the two
    /// paths cannot diverge in which roots they return, whether GATE-1 runs, or
    /// whether the parse cache is consulted.
    ///
    /// Answered as the body a transport sends: with `raw`, a single-root read whose rows
    /// need no shaping in Rust is answered as the bytes the database serialized.
    ///
    /// # Errors
    ///
    /// - [`FraiseQLError::Validation`] — GATE-1 limits exceeded, or a runner rejects.
    /// - [`FraiseQLError::Parse`] — GraphQL query string is not valid GraphQL syntax.
    /// - [`FraiseQLError::NotFound`] — the query name does not match any compiled query template.
    /// - [`FraiseQLError::Database`] — the underlying database returned an error.
    /// - [`FraiseQLError::Internal`] — response serialisation failed.
    /// - [`FraiseQLError::Authorization`] — field-level access control denied a field.
    pub(super) async fn execute_dispatch(
        &self,
        query: &str,
        variables: Option<&serde_json::Value>,
        security_context: Option<&SecurityContext>,
        operation_name: Option<&str>,
        raw: bool,
    ) -> Result<super::ResponseBody> {
        // 1. Classify query type — also returns the ParsedQuery for Regular
        // queries so we do not parse the same string twice. Classification also
        // enforces GraphQL § 5.8.3 (every variable used must be defined).
        //
        // The parse result is memoised in `parse_cache` (keyed by xxHash64 of
        // the query string) so repeated identical queries skip re-parsing — on
        // both the anonymous and authenticated paths (L-parse-cache). Only the
        // `Ok` pair is cached, so a document rejected by § 5.8.3 is re-checked
        // rather than serving a cached verdict; and because validity of a
        // *definition* is a property of the document alone — never of this
        // request's variable *values* — caching the accepted verdict is sound.
        //
        // This runs BEFORE GATE-1, deliberately. GATE-1 scores cost, and a
        // document whose `limit: $undeclared` was silently dropped becomes
        // unbounded and trips the complexity ceiling — so with GATE-1 first the
        // client receives an error about *cost* that never mentions the
        // variable, which is harder to debug than no error at all. Reordering a
        // DoS gate exposes no new surface here: `parse_query` goes through
        // `complexity::parse_graphql_document`, the same panic-guarded seam
        // GATE-1 itself parses with (`validate_with_variables`, and
        // `parse_graphql_document` again for `max_operation_cost`), so the
        // parser sees nothing it was not already going to see.
        let (entry, defaulted) =
            self.admit_document(query, variables, security_context, operation_name)?;
        let (query_type, maybe_parsed, _, completion, document_variables, roots) =
            &entry.classification;
        let variables = defaulted.as_ref().or(variables);

        // 2. Route to appropriate handler, threading the (optional) principal. The meta-field
        //    answers (`__schema`, `__type`, a root `__typename`) are the schema's own description
        //    and are not completed against it.
        let completes =
            !matches!(query_type, QueryType::Introspection | QueryType::TypeName { .. });
        // The concrete types a runner resolved for the abstract root values it answered.
        let mut resolved = crate::runtime::completion::ResolvedTypes::default();
        let mut response = match query_type {
            QueryType::Regular => {
                // Detect multi-root queries and dispatch them in parallel.
                // `maybe_parsed` is always Some for Regular queries (see
                // classify_query_with_parse).
                let parsed = maybe_parsed.as_ref().ok_or_else(|| FraiseQLError::Internal {
                    message: "classifier returned Regular without a parsed query — this is a bug"
                        .to_string(),
                    source:  None,
                })?;
                if pipeline::is_multi_root(parsed) {
                    let mut pr = self.execute_parallel(parsed, variables, security_context).await?;
                    resolved = std::mem::take(&mut pr.resolved);
                    Ok(pr.into_response())
                } else if let Some(completion) = completion {
                    // The document was parsed and its spreads expanded when it was
                    // classified, with this operation selected and to this executor's
                    // depth: the same two steps the matcher would repeat.
                    let query_match = self.ctx.matcher.match_resolved_for(
                        std::sync::Arc::clone(parsed),
                        &completion.selections,
                        variables,
                        security_context,
                    )?;
                    match self
                        .query_runner()
                        .execute_regular_match_body(query_match, variables, security_context, raw)
                        .await?
                    {
                        // Answered raw only where completion would leave it unchanged.
                        body @ super::ResponseBody::Raw(_) => return Ok(body),
                        super::ResponseBody::Value(value) => Ok(value),
                    }
                } else {
                    // Expansion failed at classification: the matcher's own pass reports why.
                    self.query_runner()
                        .execute_regular_query(query, variables, security_context, operation_name)
                        .await
                }
            },
            // A fact-table or federation root is the operation's one root: when
            // `@skip`/`@include` leave it out, nothing is planned or read.
            QueryType::Aggregate(_) | QueryType::Window(_) | QueryType::Federation(_)
                if roots.kept(variables)?.is_empty() =>
            {
                Ok(serde_json::json!({ "data": {} }))
            },
            QueryType::Aggregate(query_name) => {
                self.aggregate_runner()
                    .execute_aggregate_dispatch(
                        query_name,
                        maybe_parsed.as_deref(),
                        completion
                            .as_deref()
                            .and_then(|target| target.selections.written().first()),
                        variables,
                        security_context,
                    )
                    .await
            },
            QueryType::Window(query_name) => {
                self.aggregate_runner()
                    .execute_window_dispatch(
                        query_name,
                        maybe_parsed.as_deref(),
                        variables,
                        security_context,
                    )
                    .await
            },
            #[cfg(feature = "federation")]
            QueryType::Federation(query_name) => {
                // The `_entities` path fails closed for RLS-/inject-/role-gated
                // types when `security_context` is `None` (C1b).
                self.execute_federation_query(
                    query_name,
                    query,
                    operation_name,
                    variables,
                    security_context,
                )
                .await
            },
            #[cfg(not(feature = "federation"))]
            QueryType::Federation(_) => {
                let _ = (query, variables);
                Err(FraiseQLError::Validation {
                    message: "Federation is not enabled in this build".to_string(),
                    path:    None,
                })
            },
            QueryType::Introspection => {
                let parsed = maybe_parsed.as_ref().ok_or_else(|| FraiseQLError::Internal {
                    message: "classifier returned Introspection without a parsed query — this \
                              is a bug"
                        .to_string(),
                    source:  None,
                })?;
                self.execute_introspection(
                    parsed,
                    &roots.kept(variables)?,
                    variables,
                    security_context,
                )
            },
            QueryType::Mutation {
                roots: mutation_roots,
            } => {
                self.check_mutation_variable_positions(
                    mutation_roots,
                    document_variables,
                    security_context,
                )?;
                // A root `@skip`/`@include` leaves out is not executed, so it writes nothing.
                let kept = roots.kept(variables)?;
                let executed: Vec<super::MutationRoot> = mutation_roots
                    .iter()
                    .filter(|root| kept.contains(&root.response_key))
                    .cloned()
                    .collect();
                if executed.is_empty() {
                    Ok(serde_json::json!({ "data": {} }))
                } else {
                    let (response, answered) =
                        self.execute_mutation_roots(&executed, variables, security_context).await?;
                    resolved = answered;
                    Ok(response)
                }
            },
            QueryType::NodeQuery { root, selections } => {
                if roots.kept(variables)?.contains(root.response_key()) {
                    // The node runner fails closed for any RLS/inject/role-gated type
                    // when `security_context` is `None` (H2 IDOR fix).
                    let (response, type_name) = self
                        .query_runner()
                        .execute_node_query(root, selections, variables, security_context)
                        .await?;
                    if let Some(type_name) = type_name {
                        resolved = crate::runtime::completion::ResolvedTypes::root(
                            root.response_key(),
                            &type_name,
                        );
                    }
                    Ok(response)
                } else {
                    // A root `@skip`/`@include` leaves out reads nothing.
                    Ok(serde_json::json!({ "data": {} }))
                }
            },
            QueryType::TypeName {
                selection,
                operation_type,
            } => {
                // Root `__typename` meta-field: resolve to the operation's root
                // type name with no DB round-trip (spec §"Type Name Introspection").
                // A root `@skip`/`@include` leaves out is omitted from `data`, as every
                // root is.
                let mut data = serde_json::Map::new();
                if roots.kept(variables)?.contains(selection.response_key()) {
                    data.insert(
                        selection.response_key().to_string(),
                        serde_json::Value::String(root_type_name(operation_type).to_string()),
                    );
                }
                Ok(serde_json::json!({ "data": data }))
            },
        }?;

        // 3. § 6.4.4 (#1522): a `null` in a non-null position is a field error that nulls the
        //    nearest nullable ancestor, on every operation that reaches this dispatch.
        if let (true, Some(target)) = (completes, completion.as_deref()) {
            self.ctx.output_types.complete(
                &mut response,
                target.root_type,
                target.selections.written(),
                variables,
                &resolved,
            );
        }
        Ok(super::ResponseBody::Value(response))
    }

    /// Execute a mutation operation's root fields serially, in document order.
    ///
    /// GraphQL requires this: mutation roots may depend on each other's side
    /// effects, so they are never run concurrently and never reordered. Each
    /// root's result appears under its response key (its alias when it has one),
    /// so two calls to the same mutation stay distinct.
    ///
    /// A root that fails contributes `null` at its key plus an entry in `errors`,
    /// and the remaining roots still execute — a client that issued three writes
    /// needs to know which of them landed, and a single error envelope naming
    /// none of them does not say. The one-root case keeps propagating `Err`
    /// unchanged: there is no partial state to report, and every mutation error
    /// test in the workspace pins that shape.
    ///
    /// # Errors
    ///
    /// Returns the root's error when the operation has exactly one root, or
    /// [`FraiseQLError::Validation`] when the operation has none.
    async fn execute_mutation_roots(
        &self,
        roots: &[super::MutationRoot],
        variables: Option<&serde_json::Value>,
        security_context: Option<&SecurityContext>,
    ) -> Result<(serde_json::Value, crate::runtime::completion::ResolvedTypes)> {
        let [single] = roots else {
            return self.execute_mutation_roots_serially(roots, variables, security_context).await;
        };
        let execution = self
            .execute_mutation_query(
                &single.name,
                &single.response_key,
                variables,
                security_context,
                &single.selections,
                &single.arguments,
            )
            .await?;
        let mut resolved = crate::runtime::completion::ResolvedTypes::default();
        self.record_answered(&mut resolved, single, execution.answered.as_deref());
        Ok((execution.data, resolved))
    }

    /// Record that `root`'s write answered as `answered`. Completion takes the result to be
    /// of that type when it is one of the declared return type's, or one of the error types
    /// the mutation's contract lets a failure be served as: an object return's failure is
    /// one of the latter, and of no type the return type names.
    pub(super) fn record_answered(
        &self,
        resolved: &mut crate::runtime::completion::ResolvedTypes,
        root: &super::MutationRoot,
        answered: Option<&str>,
    ) {
        let (Some(type_name), Some(mutation)) =
            (answered, self.ctx.schema.find_mutation(&root.name))
        else {
            return;
        };
        let errors = super::StampContract::of(&self.ctx.schema, mutation).error;
        resolved.answered(&root.response_key, type_name, &errors);
    }

    /// The multi-root arm of [`execute_mutation_roots`].
    async fn execute_mutation_roots_serially(
        &self,
        roots: &[super::MutationRoot],
        variables: Option<&serde_json::Value>,
        security_context: Option<&SecurityContext>,
    ) -> Result<(serde_json::Value, crate::runtime::completion::ResolvedTypes)> {
        if roots.is_empty() {
            return Err(FraiseQLError::Validation {
                message: "mutation operation has no root field".to_string(),
                path:    None,
            });
        }

        let mut data = serde_json::Map::with_capacity(roots.len());
        let mut errors: Vec<serde_json::Value> = Vec::new();
        let mut resolved = crate::runtime::completion::ResolvedTypes::default();

        for root in roots {
            let outcome = self
                .execute_mutation_query(
                    &root.name,
                    &root.response_key,
                    variables,
                    security_context,
                    &root.selections,
                    &root.arguments,
                )
                .await;
            match outcome {
                Ok(execution) => {
                    self.record_answered(&mut resolved, root, execution.answered.as_deref());
                    // The runner already wrapped its result under the response
                    // key; lift it back out so every root shares one envelope.
                    let value = execution
                        .data
                        .get("data")
                        .and_then(|d| d.get(root.response_key.as_str()))
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);
                    data.insert(root.response_key.clone(), value);
                },
                Err(e) => {
                    data.insert(root.response_key.clone(), serde_json::Value::Null);
                    errors.push(self.root_error_entry(&e, &root.response_key));
                },
            }
        }

        let mut response = serde_json::Map::with_capacity(2);
        response.insert("data".to_string(), serde_json::Value::Object(data));
        if !errors.is_empty() {
            response.insert("errors".to_string(), serde_json::Value::Array(errors));
        }
        Ok((serde_json::Value::Object(response), resolved))
    }
}

impl Executor {
    /// The `errors` entry of a root that failed inside a response that is still answered:
    /// rendered by [`RuntimeConfig::root_error_renderer`](crate::runtime::RuntimeConfig)
    /// (the embedder's sanitizer) when one is installed, with the root's `path`.
    pub(super) fn root_error_entry(
        &self,
        error: &FraiseQLError,
        response_key: &str,
    ) -> serde_json::Value {
        let mut entry = self.ctx.config.root_error_renderer.as_ref().map_or_else(
            || serde_json::json!({ "message": error.to_string() }),
            |render| render(error),
        );
        if let Some(entry) = entry.as_object_mut() {
            entry.insert("path".to_string(), serde_json::json!([response_key]));
        }
        entry
    }
}

/// Treat an empty `operationName` as absent.
///
/// Clients that always populate the field send `""` for an unnamed operation.
/// Left as `Some("")` it would match no operation and turn every such request
/// into an `UnknownOperation` error.
pub(super) fn normalize_operation_name(operation_name: Option<&str>) -> Option<&str> {
    operation_name.filter(|name| !name.is_empty())
}

/// Parse-cache key for a document **and the operation selected within it**.
///
/// The operation name is part of the key, not decoration. The cached value is a
/// `(QueryType, Option<ParsedQuery>)` pair describing *one selected operation*,
/// so keying on the document alone would serve the first request's operation to
/// every later request naming a different one — the § 6.1 defect, made
/// permanent by the cache and invisible to the request that triggers it.
pub(super) fn parse_cache_key(
    query: &str,
    operation_name: Option<&str>,
    view: Option<&str>,
) -> u64 {
    let document = xxhash_rust::xxh3::xxh3_64(query.as_bytes());
    // Each part seeded with the hash so far, so the parts are mixed, not concatenated.
    let named = match operation_name {
        None => document,
        Some(name) => xxhash_rust::xxh3::xxh3_64_with_seed(name.as_bytes(), document),
    };
    match view {
        None => named,
        Some(view) => xxhash_rust::xxh3::xxh3_64_with_seed(view.as_bytes(), named ^ 1),
    }
}

/// The type `__type(name:)` names in this request (#1445).
///
/// The argument is `String!`: a literal, or a variable read from the request (with
/// its declared default already applied by the dispatch, § 6.4.1). A missing,
/// null or non-string name is refused: answering `null` would read as "no such
/// type".
fn introspection_type_name(
    root: &crate::graphql::FieldSelection,
    variables: &std::collections::HashMap<String, serde_json::Value>,
) -> Result<String> {
    use crate::graphql::value_json;

    let refuse = |why: &str| FraiseQLError::Validation {
        message: format!("`__type` takes a `name: String!` argument, and {why}"),
        path:    Some(root.response_key().to_string()),
    };
    let arg = root.arguments.get("name").ok_or_else(|| refuse("none was given"))?;
    let literal = value_json::decode(&arg.value_json)?;
    // The dispatch has already given an omitted variable its default (§ 6.4.1).
    let value = match value_json::variable_name(&literal) {
        Some(var) => variables.get(var).cloned().unwrap_or(serde_json::Value::Null),
        None => literal,
    };
    value
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| refuse("it was null or not a string"))
}

/// Who a request's writes pin reads for: its tenant and its subject. Requests of one
/// subject in one tenant share a pin, so a client reads its own writes from any of them.
fn write_pin_principal(context: &SecurityContext) -> String {
    format!(
        "{}\u{0}{}",
        context.tenant_id.as_ref().map_or("", |tenant| tenant.as_str()),
        context.user_id.as_str()
    )
}
