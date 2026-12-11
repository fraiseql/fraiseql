//! Query classification — determines operation type for routing.

use super::super::{Executor, MutationRoot, QueryType};
use crate::{
    error::Result,
    graphql::{
        FieldSelection, operation_selection_error, parse_query_with_operation_name, value_json,
    },
    runtime::{collect_variable_references, validate_variable_uses, validate_variables_used},
    schema::is_fact_table_root,
    security::SecurityContext,
};

/// A classified document: its type, its AST where the dispatch needs it, its
/// variables' declared defaults, and its variables as the per-request rules read them.
pub(in crate::runtime::executor) type Classification = (
    QueryType,
    Option<std::sync::Arc<crate::graphql::ParsedQuery>>,
    Vec<(String, serde_json::Value)>,
    Option<std::sync::Arc<CompletionTarget>>,
    DocumentVariables,
    std::sync::Arc<super::root_fields::RootFields>,
);

/// The executed operation's variable definitions, the variables it references and the
/// positions it uses them at: what GraphQL § 5.8.2, § 5.8.4, § 5.8.5 and § 6.1.2 are checked
/// from on every request.
///
/// § 5.8.2 resolves a declared type against the schema the *caller* may see, and
/// a classification is shared by every caller of the document, so the rule cannot be part
/// of it. § 5.8.4 runs after it, here too, so a document with both problems is answered as
/// it was when all three rules ran together: an undefined reference, then an unknown
/// type, then an unused variable.
#[derive(Debug, Default)]
pub(in crate::runtime::executor) struct DocumentVariables {
    operation_name: Option<String>,
    definitions:    Vec<crate::graphql::types::VariableDefinition>,
    defined:        Vec<String>,
    referenced:     Vec<String>,
    /// Every position the operation uses a variable at (§ 5.8.5).
    usages:         Vec<crate::runtime::VariableUsage>,
}

impl DocumentVariables {
    /// The executed operation's variable definitions.
    pub(in crate::runtime::executor) fn definitions(
        &self,
    ) -> &[crate::graphql::types::VariableDefinition] {
        &self.definitions
    }
}

/// A [`Classification`] as the parse cache holds it: with the document and the
/// operation name it was computed from.
///
/// The cache is keyed by a 64-bit hash, so a hit is a claim that the document is
/// the same, not a proof. The entry carries what it answers for, and a hit whose
/// source or operation name differs is treated as a miss: a key collision costs a
/// re-classification, never another document's verdict.
#[derive(Debug)]
pub(in crate::runtime::executor) struct CachedClassification {
    source: Box<str>,
    operation_name: Option<Box<str>>,
    /// The key of the caller view it was computed for, `None` for the full schema.
    view: Option<Box<str>>,
    /// The verdict, shared by every request for this document (#1562).
    pub(in crate::runtime::executor) classification: Classification,
}

impl CachedClassification {
    /// `classification`, as computed for `source` with `operation_name` selected, by a
    /// caller seeing the view `view` (`None`: the full schema).
    pub(in crate::runtime::executor) fn new(
        source: &str,
        operation_name: Option<&str>,
        view: Option<&str>,
        classification: Classification,
    ) -> Self {
        Self {
            source: source.into(),
            operation_name: operation_name.map(Into::into),
            view: view.map(Into::into),
            classification,
        }
    }

    /// Whether this entry was computed for `source` with `operation_name` selected, in the
    /// view `view`.
    pub(in crate::runtime::executor) fn answers(
        &self,
        source: &str,
        operation_name: Option<&str>,
        view: Option<&str>,
    ) -> bool {
        *self.source == *source
            && self.operation_name.as_deref() == operation_name
            && self.view.as_deref() == view
    }
}

/// What a response is completed against (§ 6.4.4, #1522): the operation's root type and
/// its root selection set, fragment spreads expanded. Computed once per document, with its
/// classification, for every operation type; `None` when the spreads cannot be expanded
/// (the document is refused elsewhere).
#[derive(Debug)]
pub(in crate::runtime::executor) struct CompletionTarget {
    /// `Query`, `Mutation` or `Subscription`.
    pub(in crate::runtime::executor) root_type:  &'static str,
    /// The root selection set, spreads expanded, and the fields it collects per set of
    /// directive outcomes.
    pub(in crate::runtime::executor) selections: crate::graphql::selection_set::CollectedFields,
}

impl Executor {
    /// Check `variables` for this request: every declared type is one `caller` may see
    /// (GraphQL § 5.8.2), every defined variable is used (§ 5.8.4), and every position a
    /// variable is used at can take its declared type (§ 5.8.5), in the schema `caller`
    /// may see: a usage under a root or a type it is not shown is left to that root's own
    /// refusal.
    ///
    /// # Errors
    ///
    /// [`FraiseQLError::Validation`](crate::error::FraiseQLError::Validation) naming the
    /// first variable that breaks either rule.
    pub(in crate::runtime::executor) fn check_variables(
        &self,
        variables: &DocumentVariables,
        caller: Option<&SecurityContext>,
    ) -> Result<()> {
        let operation_name = variables.operation_name.as_deref();
        self.validate_variable_types_for(
            caller,
            operation_name,
            &variables.definitions,
            self.ctx.config.suggestions,
        )?;
        validate_variables_used(operation_name, &variables.defined, &variables.referenced)?;
        if variables.usages.is_empty() {
            return Ok(());
        }
        let full = &self.ctx.schema;
        let view = self.ctx.introspection.caller_schema(full, caller);
        crate::runtime::validate_variable_usages(
            view.as_deref().unwrap_or(full),
            &variables.usages,
            &variables.definitions,
        )
    }

    /// Check each value `variables` supplies against the type the operation declares for it,
    /// and that a non-null variable without a default is supplied (GraphQL § 6.1.2), enums
    /// included. Run on the request's own variables, before the declared defaults are merged.
    ///
    /// Once per operation, whatever it is: a query of one root or several, an aggregate or
    /// window root, the relay `node`, a mutation.
    ///
    /// # Errors
    ///
    /// [`FraiseQLError::Validation`](crate::error::FraiseQLError::Validation) naming the
    /// first variable whose value is not of its declared type.
    pub(in crate::runtime::executor) fn check_variable_values(
        &self,
        document: &DocumentVariables,
        variables: Option<&serde_json::Value>,
    ) -> Result<()> {
        let operation_name = document.operation_name.as_deref();
        crate::runtime::validate_variable_values(operation_name, &document.definitions, variables)?;
        crate::runtime::validate_enum_variable_values(
            &self.ctx.schema,
            operation_name,
            &document.definitions,
            variables,
        )
    }

    /// [`check_variables`](Self::check_variables) for a surface that runs as no caller and
    /// so resolves § 5.8.2 against the whole schema: `plan_query`, which the server mounts
    /// only behind the admin token.
    ///
    /// # Errors
    ///
    /// As [`check_variables`](Self::check_variables).
    pub(in crate::runtime::executor) fn check_variables_against_the_whole_schema(
        &self,
        variables: &DocumentVariables,
    ) -> Result<()> {
        let operation_name = variables.operation_name.as_deref();
        crate::runtime::validate_variable_types(
            &self.ctx.schema,
            &self.ctx.schema,
            operation_name,
            &variables.definitions,
            self.ctx.config.suggestions,
        )?;
        validate_variables_used(operation_name, &variables.defined, &variables.referenced)?;
        crate::runtime::validate_variable_usages(
            &self.ctx.schema,
            &variables.usages,
            &variables.definitions,
        )
    }

    /// Classify a GraphQL query into its operation type for routing.
    ///
    /// This is the first phase of query execution. It determines which handler
    /// to invoke based on the query structure and conventions:
    ///
    /// - **Introspection** (`__schema`, `__type`) → Uses pre-built responses (zero-cost)
    /// - **Federation** (`_service`, `_entities`) → Fed-specific logic
    /// - **Relay node** (`node(id: "...")`) → Global ID lookup
    /// - **Mutations** (`mutation { ... }`) → Write operations
    /// - **Aggregates** (root field ends with `_aggregate`) → Analytics queries
    /// - **Windows** (root field ends with `_window`) → Time-series queries
    /// - **Regular** (default) → Standard field selections
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::Parse` if the query string is malformed GraphQL.
    ///
    /// # Example
    ///
    /// ```text
    /// // Illustrative — classify_query() is internal.
    /// // Use executor.execute(query, None).await? for the public API.
    ///
    /// // Regular query → Regular
    /// // Mutation       → Mutation  → execute_mutation_query()
    /// // __schema       → Introspection
    /// // _entities      → Federation
    /// ```
    #[cfg(test)]
    pub(in crate::runtime::executor) fn classify_query(
        &self,
        query: &str,
        operation_name: Option<&str>,
    ) -> Result<QueryType> {
        self.classify_query_with_parse(query, operation_name).map(|(qt, ..)| qt)
    }

    /// Classify a query and simultaneously return the parsed AST for `Regular`
    /// queries, avoiding a redundant parse in the multi-root pipeline path.
    ///
    /// Returns `(QueryType, Some(ParsedQuery), defaults)` for `Regular` queries and
    /// `(QueryType, None, defaults)` for all other types (introspection, federation,
    /// etc.). `defaults` are the operation's declared variable defaults, decoded: a
    /// property of the document, applied to each request's variables at dispatch
    /// (§ 6.4.1, #1504).
    ///
    /// # Errors
    ///
    /// Returns [`FraiseQLError::Parse`] if the query string is malformed GraphQL.
    pub(in crate::runtime::executor) fn classify_query_with_parse(
        &self,
        query: &str,
        operation_name: Option<&str>,
    ) -> Result<Classification> {
        self.classify_query_in_view(query, operation_name, &self.ctx.schema)
    }

    /// [`classify_query_with_parse`](Self::classify_query_with_parse) for a caller who sees
    /// `visible`, the types of the schema it may see: a fragment's type condition resolves
    /// against them, the same as a variable's type (§ 5.8.2).
    ///
    /// # Errors
    ///
    /// As [`classify_query_with_parse`](Self::classify_query_with_parse).
    pub(in crate::runtime::executor) fn classify_query_in_view(
        &self,
        query: &str,
        operation_name: Option<&str>,
        visible: &crate::schema::CompiledSchema,
    ) -> Result<Classification> {
        // Parse the query once; the AST is the canonical source of truth.
        // Substring scans on the raw string produce false-positives on aliases,
        // comments, and string argument values (e.g. `{ search(q: "_service") }`
        // would be mis-routed as a federation query by a text scan).
        //
        // GraphQL § 6.1 — the request selects which operation runs. Passing the
        // name here rather than taking the document's first operation is what
        // keeps a two-operation document from answering with the wrong one.
        let parsed = parse_query_with_operation_name(query, operation_name)
            .map_err(|e| operation_selection_error(&e))?;
        crate::graphql::fragment_conditions::check(
            &parsed.selections,
            &parsed.fragments,
            &parsed.operation_type,
            &self.ctx.schema,
            visible,
        )?;
        crate::graphql::field_merging::check(
            &parsed.selections,
            &parsed.fragments,
            &parsed.operation_type,
            &self.ctx.schema,
        )?;
        let defaults = value_json::variable_defaults(&parsed.variables)?;
        let root_type = match parsed.operation_type.as_str() {
            "mutation" => "Mutation",
            "subscription" => "Subscription",
            _ => "Query",
        };
        let completion = crate::graphql::selection_set::resolve(
            &parsed.selections,
            &parsed.fragments,
            self.max_query_depth(),
        )
        .ok()
        .map(|selections| match root_type {
            "Query" => {
                crate::graphql::concrete_fragments::splice_query_roots(selections, &self.ctx.schema)
            },
            _ => selections,
        })
        .map(|selections| {
            std::sync::Arc::new(CompletionTarget {
                root_type,
                selections: crate::graphql::selection_set::CollectedFields::new(selections),
            })
        });
        let variables =
            Self::document_variables(&parsed, self.max_query_depth(), self.ctx.config.suggestions)?;
        let root_fields =
            std::sync::Arc::new(super::root_fields::RootFields::of(&parsed.selections));
        let (query_type, parsed) = self.classify_parsed(parsed)?;
        Ok((
            query_type,
            parsed.map(std::sync::Arc::new),
            defaults,
            completion,
            variables,
            root_fields,
        ))
    }

    /// The executed operation's [`DocumentVariables`], refusing a reference to a variable it
    /// does not define (GraphQL § 5.8.3).
    ///
    /// Run immediately after the parse and *before* the routing branches, because this is
    /// the only point every operation type shares while the AST still exists:
    /// `classify_query_with_parse` returns the parsed query only for `Regular`, so a check in
    /// `execute_dispatch` would have nothing to read for a mutation, aggregate, window, node
    /// or federation document. What it reads is kept for the two rules that run per request
    /// ([`check_variables`](Self::check_variables)).
    ///
    /// Not in `QueryMatcher::match_query`: `field_selection_to_query` re-serialises each
    /// root of a multi-root query into a synthetic single-root string that carries no
    /// variable *definitions* while faithfully re-emitting `$name` references, so a check
    /// there would reject every multi-root query that uses a variable.
    ///
    /// The usages are collected from the root selections with their spreads expanded. A
    /// document whose spreads cannot be expanded is refused by the routing that expands
    /// them; its usages are then read from the selections as written.
    fn document_variables(
        parsed: &crate::graphql::ParsedQuery,
        max_depth: u32,
        suggestions: bool,
    ) -> Result<DocumentVariables> {
        let operation_name = parsed.operation_name.as_deref();
        let defined: Vec<String> = parsed.variables.iter().map(|v| v.name.clone()).collect();
        let referenced = collect_variable_references(parsed)?;
        validate_variable_uses(operation_name, &defined, &referenced, suggestions)?;
        let operation = crate::runtime::RootOperation::of(&parsed.operation_type);
        let usages = match crate::graphql::selection_set::resolve(
            &parsed.selections,
            &parsed.fragments,
            max_depth,
        ) {
            Ok(roots) => crate::runtime::collect_variable_usages(operation, &roots)?,
            Err(_) => crate::runtime::collect_variable_usages(operation, &parsed.selections)?,
        };
        Ok(DocumentVariables {
            operation_name: parsed.operation_name.clone(),
            definitions: parsed.variables.clone(),
            defined,
            referenced,
            usages,
        })
    }

    /// The routing half of [`classify_query_with_parse`](Self::classify_query_with_parse).
    fn classify_parsed(
        &self,
        parsed: crate::graphql::ParsedQuery,
    ) -> Result<(QueryType, Option<crate::graphql::ParsedQuery>)> {
        let root_field = &parsed.root_field;

        // Introspection (highest priority): `__schema` or `__type`.
        // These are meta-fields defined by the GraphQL spec — always a root query.
        //
        // The AST travels with introspection so the dispatch can project the
        // pre-built response onto the client's selection set (§ 6.3). It is
        // memoised in the parse cache alongside the classification, so carrying
        // it costs one clone per distinct query string, not one per request.
        if root_field == "__schema" || root_field == "__type" {
            return Ok((QueryType::Introspection, Some(parsed)));
        }

        // Root `__typename` meta-field (GraphQL spec §"Type Name Introspection"):
        // a single-root selection consisting solely of `__typename` (optionally
        // aliased) resolves to the operation's root type name without a DB
        // round-trip. Placed before the mutation branch so `mutation { __typename }`
        // and `subscription { __typename }` resolve correctly instead of being
        // routed as a (missing) mutation field. The `len() == 1` guard is
        // load-bearing: mixed roots like `{ __typename users { id } }` fall through
        // to `Regular` and are resolved by the multi-root pipeline.
        if root_field == "__typename" && parsed.selections.len() == 1 {
            return Ok((
                QueryType::TypeName {
                    selection:      Box::new(parsed.selections[0].clone()),
                    operation_type: parsed.operation_type.clone(),
                },
                None,
            ));
        }

        // Federation (Apollo Federation v1/v2 entry-points).
        if root_field == "_service" || root_field == "_entities" {
            return Ok((QueryType::Federation(root_field.clone()), None));
        }

        // Relay global node lookup: root field is exactly "node" on a query.
        //
        // Named fragment spreads are expanded here, using the same routine as the
        // query matcher and the mutation branch below. This branch used to lift
        // `sel.nested_fields` out of every child whose name starts with `"..."`,
        // which is right for an inline fragment (whose nested fields hold the real
        // selections) and silently *dropped* a named spread, whose pseudo-field
        // always has an empty `nested_fields` (#827). Relay Modern issues
        // `node(id: $id) { id ...Container_data }` for every lookup, so that was
        // the canonical shape.
        //
        // Whether the root executes is decided per request, from its `@skip`/`@include`
        // and the request's variables, by the dispatch's `RootFields`, as for every root:
        // what keeps this classification cacheable by query string alone.
        // Only where the schema publishes `node`: elsewhere it is a field like any other the
        // schema does not declare, refused by the matcher. Only as the document's one root: a
        // `node` root beside others is planned and read among them, by the multi-root pipeline.
        if parsed.operation_type == "query"
            && root_field == "node"
            && parsed.selections.len() == 1
            && self.ctx.schema.publishes_node()
        {
            let root = &parsed.selections[0];
            super::node_selection::check_node_selection(&self.ctx.schema, root, &parsed.fragments)?;
            super::node_fragment_fields::check_node_fragment_fields(
                &self.ctx.schema,
                root,
                &parsed.fragments,
                self.max_query_depth(),
            )?;
            let resolved = crate::graphql::selection_set::resolve(
                &super::node_fragment_fields::typed_node_spreads(
                    &root.nested_fields,
                    &parsed.fragments,
                ),
                &parsed.fragments,
                self.max_query_depth(),
            )?;
            return Ok((
                QueryType::NodeQuery {
                    root:       Box::new(FieldSelection {
                        nested_fields: Vec::new(),
                        ..root.clone()
                    }),
                    selections: resolved,
                },
                None,
            ));
        }

        // Mutations are routed by operation type. Carry the full result selection
        // set (inline fragments intact) so the projector can subset and recurse
        // exactly like the query path. Named fragment spreads are resolved here —
        // the same as the query matcher — using the document's fragment
        // definitions. Which roots execute is decided per request by the dispatch's
        // `RootFields`; `@skip`/`@include` inside a root's selection set are evaluated
        // in `execute_mutation_impl`, where the request variables are available.
        //
        // *Every* root is carried, not just the first: the spec requires all of a
        // mutation's root fields to execute, serially, in document order (#759).
        if parsed.operation_type == "mutation" {
            let roots = parsed
                .selections
                .iter()
                .map(|root| {
                    Ok(MutationRoot {
                        response_key: root.response_key().to_string(),
                        name:         root.name.clone(),
                        selections:   crate::graphql::selection_set::resolve(
                            &root.nested_fields,
                            &parsed.fragments,
                            self.max_query_depth(),
                        )?,
                        arguments:    root.arguments.clone(),
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            return Ok((QueryType::Mutation { roots }, None));
        }

        // Aggregate and window queries (root field ends with `_aggregate` / `_window`). Their
        // planners read the request — `groupBy`, `limit`, `offset`, … — from the root field's
        // arguments, inline or as variables (#1609); the parsed document goes with them. A
        // fact-table root beside other roots is one root of a `Regular` document, planned and
        // read by the multi-root pipeline like the others.
        if is_fact_table_root(root_field) && parsed.selections.len() == 1 {
            let query_type = if root_field.ends_with("_aggregate") {
                QueryType::Aggregate(root_field.clone())
            } else {
                QueryType::Window(root_field.clone())
            };
            return Ok((query_type, Some(parsed)));
        }

        // Regular query — return the already-parsed AST to avoid re-parsing in
        // the multi-root pipeline path.
        Ok((QueryType::Regular, Some(parsed)))
    }
}
