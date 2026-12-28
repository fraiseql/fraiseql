//! Relay connection and node query execution methods for [`QueryRunner`].

use std::sync::Arc;

use super::{
    query::QueryRunner,
    query_params::{
        client_where_argument, coerce_pagination_arg, compute_projection_reduction,
        enforce_max_page_size,
    },
    query_projection::{build_typed_projection_fields, enrich_order_by_clauses},
};
use crate::{
    backend::{CursorValue, WhereClause, projection_generator::PostgresProjectionGenerator},
    error::{FraiseQLError, Result},
    graphql::{
        FieldSelection,
        page_argument::page_argument,
        selection_tree::{self, Children, NormaliseError, SelectionNode},
    },
    runtime::{ResultProjector, executor::selection_types::RuntimeTypes},
    schema::{
        QUERY_TYPE_NAME, SqlProjectionHint,
        relay_surface::{
            CURSOR, EDGES, END_CURSOR, HAS_NEXT_PAGE, HAS_PREVIOUS_PAGE, NODE, PAGE_INFO,
            START_CURSOR, TOTAL_COUNT,
        },
    },
    security::SecurityContext,
};

impl QueryRunner {
    /// Execute a Relay connection query with cursor-based (keyset) pagination.
    ///
    /// Reads `first`, `after`, `last`, `before` from the match's merged arguments
    /// (inline arguments under request variables, variables winning), fetches a page
    /// of rows using `pk_{type}` keyset ordering, and wraps the result in the
    /// Relay `XxxConnection` format:
    /// ```json
    /// {
    ///   "data": {
    ///     "users": {
    ///       "edges": [{ "cursor": "NDI=", "node": { "id": "...", ... } }],
    ///       "pageInfo": {
    ///         "hasNextPage": true, "hasPreviousPage": false,
    ///         "startCursor": "NDI=", "endCursor": "Mw=="
    ///       }
    ///     }
    ///   }
    /// }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`FraiseQLError::Validation`] if required pagination variables are
    /// missing or contain invalid cursor values.
    /// Returns [`FraiseQLError::Database`] if the SQL execution or result projection fails.
    ///
    /// `embeds` are the relationships a REST relay route embeds into each node, resolved
    /// through every gate an embedded level passes (`plan_embeds`): each is read as a level
    /// of the composed statement rooted at the page, so the page is cut before any of them
    /// is joined, and attached to its node after the node is projected. A GraphQL document
    /// passes none.
    pub(super) async fn execute_relay_query(
        &self,
        query_match: &crate::runtime::matcher::QueryMatch,
        variables: Option<&serde_json::Value>,
        security_context: Option<&SecurityContext>,
        session_vars: &[(&str, &str)],
        embeds: &[super::query_composed::PlannedEmbed],
    ) -> Result<serde_json::Value> {
        use crate::{
            compiler::aggregation::OrderByClause,
            runtime::relay::{
                KEYSET_CURSOR_VERSION, KeysetCursor, encode_edge_cursor, encode_keyset_cursor,
                ordering_fingerprint,
            },
            schema::CursorType,
        };

        // #423: the Relay path emits the entity `node` blob directly and does not yet
        // run per-row field authorization. Fail closed if the entity type has any
        // policy-gated field (tracked follow-up: enforce per-edge).
        if self.ctx.schema.type_has_gated_field(&query_match.query_def.return_type) {
            return Err(FraiseQLError::Authorization {
                message:  format!(
                    "Field-level authorization is not enforced on the Relay path, but type \
                     '{}' declares a policy-gated field",
                    query_match.query_def.return_type
                ),
                action:   Some("read".to_string()),
                resource: Some(query_match.query_def.return_type.clone()),
            });
        }

        let query_def = &query_match.query_def;

        // What the connection selects, collected through the types the runtime answers: a
        // field its surface or the node type does not declare is refused here, before any
        // statement, and the answer below is exactly what it selects.
        let connection_selection = connection_selection(query_match, variables, &self.ctx.schema)?;

        let sql_source =
            query_def.sql_source.as_deref().ok_or_else(|| FraiseQLError::Validation {
                message: format!("Relay query '{}' has no sql_source configured", query_def.name),
                path:    None,
            })?;

        let cursor_column =
            query_def
                .relay_cursor_column
                .as_deref()
                .ok_or_else(|| FraiseQLError::Validation {
                    message: format!(
                        "Relay query '{}' has no relay_cursor_column derived",
                        query_def.name
                    ),
                    path:    None,
                })?;

        // Guard: relay pagination requires the executor to have been constructed
        // via `Executor::new_with_relay` with a `RelayDatabaseAdapter`.
        let relay = self.ctx.relay.as_ref().ok_or_else(|| FraiseQLError::Validation {
            message: format!(
                "Relay pagination is not supported by the {} adapter. \
                 Use a relay-capable adapter (e.g. PostgreSQL) and construct \
                 the executor with `Executor::new_with_relay`.",
                self.ctx.adapter.database_type()
            ),
            path:    None,
        })?;

        // The page's row scope: the policy's predicate AND-ed with `inject_params`, and an
        // anonymous caller refused under either (#784) — the same composition every root read
        // carries (`root_read::row_predicate`).
        let security_where = super::root_read::row_predicate(
            &self.ctx.schema,
            self.ctx.config.rls_policy.as_deref(),
            query_def,
            &query_def.return_type,
            super::query_nested::Over::Rows,
            security_context,
        )?
        .or_refuse(&query_def.name, &query_def.return_type)?;

        // Field-level RBAC over what each edge's `node` selects, at every level, each
        // against its own type — and each nested level's `requires_role` /
        // `requires_actor` (`query_nested`). Before the read, so a `Reject` anywhere never
        // reaches the database. A connection used to serve each row's stored `data` as its
        // `node`: every stored key, selected or not, the gated ones included.
        let node_fields = connection_node_fields(query_match);
        let selection_access = super::query_nested::SelectionAccess::classify(
            &self.ctx.schema,
            &query_def.return_type,
            &node_fields,
            Vec::new(),
            security_context,
            super::query_nested::LevelAuthz::from_config(&self.ctx.config, variables),
        )?;

        // The nested levels whose type scopes its rows (`query_nested`), each read with that
        // type's predicate as a level of a composed statement whose root is the keyset page
        // below — the page is cut before any level is joined to it. None: the page is read
        // by the relay adapter, as it always was.
        let nested_reads = self.plan_nested_reads(
            &query_def.return_type,
            sql_source,
            &node_fields,
            security_context,
            &selection_access,
            None,
        )?;
        // A gated nested level and an embedded relationship would share the statement's
        // embedded values; refused as the offset route's composed read refuses them.
        if !embeds.is_empty() && !nested_reads.is_empty() {
            return Err(super::query_composed::nested_object_beside_embed(&query_def.return_type));
        }

        // Extract relay pagination arguments from the matcher's merged argument map
        // (#904). Reading the raw request `variables` instead dropped every argument
        // written inline in the document — silently, because the query still returned
        // a page. `where:` is the sharp case: a dropped filter widens the result set.
        // The matcher's map holds the arguments the document writes, each `$var`
        // resolved, the same source every other query path reads.
        let args = &query_match.arguments;
        // `nearest` (#386) has no relay lowering; ignoring it here would return
        // an unordered page that reads as a successful similarity search.
        if args.contains_key("nearest") {
            return Err(FraiseQLError::validation(
                "`nearest` is not supported on relay (connection) queries; use a plain \
                 list query for similarity search",
            ));
        }
        // A mistyped cursor window is refused, not dropped (#1197). `first: "2"`
        // used to answer `None` here and fall through to the default page size
        // of 20 below — ten times what the client asked for, under a 200 and
        // with `pageInfo` describing the page it did not request.
        let first = coerce_pagination_arg("first", args.get("first"))?;
        let last = coerce_pagination_arg("last", args.get("last"))?;
        // Cap the requested page size before it reaches SQL (#421: unbounded-pagination DoS guard).
        let first = enforce_max_page_size(first, self.ctx.config.max_page_size, "first")?;
        let last = enforce_max_page_size(last, self.ctx.config.max_page_size, "last")?;
        let after_cursor: Option<&str> = args.get("after").and_then(serde_json::Value::as_str);
        let before_cursor: Option<&str> = args.get("before").and_then(serde_json::Value::as_str);

        // Direction and page size: the page argument the root applies (`first`, else
        // `last`); forward by 20 when neither is given.
        let (forward, page_size) = match page_argument(|name| match name {
            "first" => first,
            "last" => last,
            _ => None,
        }) {
            Some(("last", size)) => (false, size),
            Some((_, size)) => (true, size),
            None => (true, 20),
        };

        // Fetch page_size + 1 rows to detect hasNextPage/hasPreviousPage. Saturating so an
        // unbounded `first` (when max_page_size is disabled) cannot overflow to LIMIT 0.
        let fetch_limit = page_size.saturating_add(1);

        // The client's `where`, refused rather than dropped when this query does not
        // accept one (#1283). A relay query always declares `has_where`, so the refusal
        // is unreachable from here — the call is what keeps this path from being a
        // sixth private copy of the rule when that stops being true.
        let user_where_clause = client_where_argument(
            &self.ctx.schema,
            query_def,
            args,
            self.ctx.config.rls_policy.as_deref(),
            security_context,
            self.ctx.config.suggestions,
        )?;

        // Compose final WHERE: security (RLS + inject) AND user-supplied WHERE.
        // Security conditions always come first so they cannot be bypassed.
        let combined_where = match (security_where, user_where_clause) {
            (None, None) => None,
            (Some(sec), None) => Some(sec),
            (None, Some(user)) => Some(user),
            (Some(sec), Some(user)) => Some(WhereClause::And(vec![sec, user])),
        };

        // Parse optional `orderBy`, enriched with schema type info.
        let order_by = if query_def.auto_params.has_order_by {
            // An explicit `orderBy: null` is the argument's absence (GraphQL §2.9.5).
            args.get("orderBy")
                .filter(|value| !value.is_null())
                .map(OrderByClause::from_graphql_json)
                .transpose()?
                .map(|clauses| {
                    enrich_order_by_clauses(
                        clauses,
                        &self.ctx.schema,
                        &query_def.return_type,
                        &query_def.native_columns,
                        security_context,
                        self.ctx.config.suggestions,
                    )
                })
                .transpose()?
        } else {
            None
        };
        // #1521: under an `orderBy` the page resumes past the cursor row's sort-key values,
        // which its cursor carries along with the fingerprint of the ordering they belong to.
        let ordering = {
            let keys = crate::backend::keyset::keyset_keys(order_by.as_deref())?;
            (!keys.is_empty())
                .then(|| ordering_fingerprint(&crate::backend::keyset::keyset_signature(&keys)))
        };
        let decode = |argument: &str, cursor: Option<&str>| {
            cursor
                .map(|s| {
                    decode_cursor(s, &query_def.relay_cursor_type, ordering.as_deref()).map_err(
                        |reason| FraiseQLError::Validation {
                            message: format!("invalid relay cursor for `{argument}`: {reason}"),
                            path:    Some(argument.to_string()),
                        },
                    )
                })
                .transpose()
        };
        let after_pk = decode("after", after_cursor)?;
        let before_pk = decode("before", before_cursor)?;

        // Whether the connection selects `totalCount`, through any fragment.
        let include_total_count = matches!(
            &connection_selection.children,
            Children::Object { fields, .. } if fields.iter().any(|f| f.field == TOTAL_COUNT)
        );

        // Capture before the move into execute_relay_page.
        let had_after = after_pk.is_some();
        let had_before = before_pk.is_some();

        // Pin session variables to the page/count queries' connection so
        // RLS-protected relay pagination returns the correct tenant's rows (#329).
        let (page, result_total_count) = if nested_reads.is_empty() && embeds.is_empty() {
            let result = relay
                .execute_relay_page_with_session(
                    sql_source,
                    cursor_column,
                    after_pk,
                    before_pk,
                    fetch_limit,
                    forward,
                    combined_where.as_ref(),
                    order_by.as_deref(),
                    include_total_count,
                    session_vars,
                    query_def.read_routing,
                    self.ctx.decimals.read_by(&query_def.name).map(|shape| &**shape),
                )
                .await?;
            let total = result.total_count();
            (result.into_rows().into_iter().map(|row| (row, None)).collect(), total)
        } else {
            // The same page — cursor, ordering, direction, `fetch_limit` — as the root of a
            // composed read, so each row-gated level carries its type's predicate. An
            // adapter that cannot compose refuses (501) rather than serving them ungated.
            let root = crate::backend::ComposedLevel {
                view:         sql_source.to_string(),
                projection:   None,
                where_clause: combined_where.clone(),
                order_by:     order_by.clone(),
                limit:        Some(fetch_limit),
                offset:       None,
                keyset:       Some(crate::backend::ComposedKeyset {
                    cursor_column: cursor_column.to_string(),
                    cursor: if forward { after_pk } else { before_pk },
                    forward,
                }),
                keys:         super::query_nested::root_keys(&nested_reads),
                embeds:       nested_reads,
                decimals:     self.ctx.decimals.read_by(&query_def.name).cloned(),
            };
            let documents = self
                .execute_relay_composed_page(
                    root,
                    embeds,
                    &query_def.return_type,
                    session_vars,
                    query_def.read_routing,
                )
                .await?;
            // `totalCount` ignores the cursor (Relay): the relay adapter's own count, asked
            // for with an empty page, so it is the count the flat path returns.
            let total = if include_total_count {
                relay
                    .execute_relay_page_with_session(
                        sql_source,
                        cursor_column,
                        None,
                        None,
                        0,
                        forward,
                        combined_where.as_ref(),
                        order_by.as_deref(),
                        true,
                        session_vars,
                        query_def.read_routing,
                        None,
                    )
                    .await?
                    .total_count()
            } else {
                None
            };
            (documents, total)
        };

        // Detect whether there are more pages.
        let has_extra = page.len() > page_size as usize;
        // The adapter returns a page in connection order, so a backward page's extra row,
        // the one past the page, is its first: dropping the last instead lost the row next
        // to the `before` cursor on every backward page that had a previous one.
        let extra = if forward {
            0
        } else {
            page.len().saturating_sub(page_size as usize)
        };
        let rows: Vec<_> = page.into_iter().skip(extra).take(page_size as usize).collect();

        let (has_next_page, has_previous_page) = if forward {
            (has_extra, had_after)
        } else {
            (had_before, has_extra)
        };

        // Each node is read whole: its period flags are computed here, against the database's
        // clock, read once for the page.
        let clock = if !rows.is_empty()
            && (crate::runtime::period::reaches_period(&self.ctx.schema, &query_def.return_type)
                || super::query_composed::embeds_reach_period(&self.ctx.schema, embeds))
        {
            Some(crate::runtime::period::database_now(&*self.ctx.adapter).await?)
        } else {
            None
        };

        // Build edges: each edge has { cursor, node }.
        let mut edges = Vec::with_capacity(rows.len());
        let mut start_cursor_str: Option<String> = None;
        let mut end_cursor_str: Option<String> = None;

        for (i, (mut row, embedded)) in rows.into_iter().enumerate() {
            // The row's sort-key values, which the adapter adds to the document of a page
            // with an ordering; never part of the node.
            let sort_keys = row
                .data
                .as_object_mut()
                .and_then(|obj| obj.remove(crate::backend::keyset::SORT_KEYS_KEY));
            if let Some(now) = clock {
                crate::runtime::period::stamp(
                    &mut row.data,
                    &query_def.return_type,
                    &self.ctx.schema,
                    now,
                )?;
            }
            let data = &row.data;

            let col_val = data.as_object().and_then(|obj| obj.get(cursor_column));

            let position = match query_def.relay_cursor_type {
                CursorType::Int64 => col_val
                    .and_then(|v| v.as_i64())
                    .map(encode_edge_cursor)
                    .ok_or_else(|| FraiseQLError::Validation {
                        message: format!(
                            "Relay query '{}': cursor column '{}' not found or not an integer in \
                             result JSONB. Ensure the view exposes this column inside the `data` object.",
                            query_def.name, cursor_column
                        ),
                        path: None,
                    })?,
                CursorType::Uuid => col_val
                    .and_then(|v| v.as_str())
                    .map(crate::runtime::relay::encode_uuid_cursor)
                    .ok_or_else(|| FraiseQLError::Validation {
                        message: format!(
                            "Relay query '{}': cursor column '{}' not found or not a string in \
                             result JSONB. Ensure the view exposes this column inside the `data` object.",
                            query_def.name, cursor_column
                        ),
                        path: None,
                    })?,
            };

            let cursor_str = match &ordering {
                None => position,
                Some(ordering) => encode_keyset_cursor(&KeysetCursor {
                    version:   KEYSET_CURSOR_VERSION,
                    ordering:  ordering.clone(),
                    sort_keys: sort_key_values(sort_keys, &query_def.name)?,
                    position:  col_val.cloned().unwrap_or_default(),
                }),
            };

            if i == 0 {
                start_cursor_str = Some(cursor_str.clone());
            }
            end_cursor_str = Some(cursor_str.clone());

            let mut node = crate::runtime::project_entity(
                data,
                &query_def.return_type,
                &node_fields,
                &self.ctx.schema,
            );
            selection_access.null_masked(
                &mut node,
                &query_def.return_type,
                &node_fields,
                &self.ctx.schema,
            );
            if !embeds.is_empty() {
                self.attach_embeds(embeds, &mut node, embedded.as_ref(), clock)?;
            }
            edges.push((cursor_str, node));
        }

        let read = ReadConnection {
            edges,
            has_next_page,
            has_previous_page,
            start_cursor: start_cursor_str,
            end_cursor: end_cursor_str,
            total_count: result_total_count.map(serde_json::Value::from),
        };
        let connection = read.answer(&connection_selection);

        let response =
            ResultProjector::wrap_in_data_envelope(connection, query_match.response_key());
        Ok(response)
    }

    /// Execute a document whose one root is a Relay `node(id: ID!)` lookup.
    ///
    /// `root` is the lookup's root field, `selections` its selection set with inline
    /// fragments flattened. Returns `{ "data": { <key>: <object> } }` under the root's
    /// response key (its alias, or `node`), `null` there when no node is found, and the type
    /// the id resolved to when an object was read: completion holds the object to that
    /// type. The dispatch answers a root `@skip`/`@include` leaves out without calling it.
    ///
    /// # Errors
    ///
    /// As [`Self::plan_node`], and a failed read.
    pub(in super::super) async fn execute_node_query(
        &self,
        root: &FieldSelection,
        selections: &[FieldSelection],
        variables: Option<&serde_json::Value>,
        security_context: Option<&SecurityContext>,
    ) -> Result<(serde_json::Value, Option<String>)> {
        let plan = self.plan_node(root, selections, variables, security_context).await?;
        let (value, type_name) = self.execute_planned_node(plan, security_context).await?;
        Ok((ResultProjector::wrap_in_data_envelope(value, root.response_key()), type_name))
    }

    /// Plan a `node(id:)` lookup: decode its id, check its selection against the type the
    /// id names, pass that type's read through its gates, and compose the read — or decide
    /// that there is no node, with nothing read.
    ///
    /// Nothing is read here but a bare UUID's probe: an object's `id` names no type, and
    /// the type is found by reading each readable Node type's view for it.
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::Validation` when the `id` argument is missing or malformed,
    /// or a field is selected that the type does not declare, and the refusal of the
    /// type's gates.
    pub(in super::super) async fn plan_node(
        &self,
        root: &FieldSelection,
        selections: &[FieldSelection],
        variables: Option<&serde_json::Value>,
        security_context: Option<&SecurityContext>,
    ) -> Result<PlannedNode> {
        use crate::{
            backend::{WhereClause, where_clause::WhereOperator},
            graphql::selection_set,
            runtime::relay::decode_node_id,
        };

        // 0. Evaluate `@skip`/`@include` against the request variables. Named fragment spreads were
        //    already expanded at classification time, where the document's fragment definitions are
        //    available — the same split as the mutation path. Before this the node runner evaluated
        //    no directives at all, so `node(id:) { secret @skip(if: true) }` projected and returned
        //    the field.
        let vars = selection_set::variables_map(variables);
        let selections = selection_set::filter(selections, &vars)?;

        // 1. The root's own `id` argument, a literal or a variable.
        let raw_id: String = root
            .arguments
            .iter()
            .find(|arg| arg.name == "id")
            .and_then(|arg| {
                crate::graphql::value_json::decode_resolved(&arg.value_json, &vars).ok()
            })
            .and_then(|id| id.as_str().map(str::to_string))
            .ok_or_else(|| FraiseQLError::Validation {
                message: "node query: missing or unresolvable 'id' argument".to_string(),
                path:    Some(format!("{}.id", root.response_key())),
            })?;

        // 2. Resolve the id to (type_name, uuid). An object's `id` is its bare UUID (the Relay
        //    global id, ADR-0017), so that is what `node(id: x.id)` receives; its type is resolved
        //    among the Node types (#1398). `base64("Type:uuid")` still names the type outright —
        //    the way to refetch an id two Node types share.
        let (type_name, uuid) = if let Some(typed) = decode_node_id(&raw_id) {
            typed
        } else if uuid::Uuid::parse_str(&raw_id).is_ok() {
            match self.resolve_bare_node_type(&raw_id, security_context, variables).await? {
                Some(type_name) => (type_name, raw_id.clone()),
                None => {
                    return Ok(PlannedNode::Null);
                },
            }
        } else {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "node query: invalid node ID '{raw_id}' — expected an object's id (a UUID) \
                     or base64(\"Type:uuid\")"
                ),
                path:    Some(format!("{}.id", root.response_key())),
            });
        };

        // 2a. An id naming no Node type names no node, as an id naming no row does.
        let Some(sql_source) = self.ctx.node_type_index.get(&type_name).cloned() else {
            return Ok(PlannedNode::Null);
        };

        // 2b. The id names the node's type: its fragments on that type, or on an interface
        //     it implements, select its fields, and those on another Node type select
        //     nothing (§ 6.3.2).
        let selections = crate::graphql::concrete_fragments::select_for_object(
            selections,
            &type_name,
            &self.ctx.schema,
        );

        // 2c. #939: the selection set is scoped to the type the opaque id resolved,
        //     so field-existence can only be checked here — the matcher never sees
        //     this path. An undeclared field would otherwise be projected as
        //     `data->>'name'`, i.e. a `null` under a 200.
        crate::graphql::validate_selection_set(&self.ctx.schema, &type_name, &selections)?;

        // #423: the Relay `node` lookup has no SecurityContext and emits the entity blob
        // directly; fail closed if the resolved type has any policy-gated field.
        if self.ctx.schema.type_has_gated_field(&type_name) {
            return Err(FraiseQLError::Authorization {
                message:  format!(
                    "Field-level authorization is not enforced on the Relay node path, but type \
                     '{type_name}' declares a policy-gated field"
                ),
                action:   Some("read".to_string()),
                resource: Some(type_name),
            });
        }

        // 3b. Authorization (H2). The Relay `node(id:)` lookup resolves an arbitrary type by
        //     opaque global id, so — like the regular query path — it must apply the backing
        //     query's `requires_role`, RLS, and `inject_params` gates. Without this it is an
        //     IDOR: a leaked node id returns the row with no access control.
        //
        //     The type is exposed by the query that registered its node view (same first-wins
        //     rule as `node_type_index`). A type with no backing read query is not resolvable.
        let node_qdef = self
            .ctx
            .schema
            .queries
            .iter()
            .find(|q| q.return_type == type_name && q.reads_relation().is_some())
            .ok_or_else(|| FraiseQLError::Validation {
                message: format!("node query: no registered SQL view for type '{type_name}'"),
                path:    Some(format!("{}.id", root.response_key())),
            })?;

        // The backing query's operation gate (`root_read::OperationGate`): `requires_role`
        // (an enumeration-hiding "not found"), `requires_actor` (#966) — the lookup is a
        // second door onto the rows that query guards — and, #422, the authorizer: `node`
        // was put to it at dispatch before the id was decoded; now the type is known, the
        // read is asked again as what it is.
        //
        //     A node the caller's roles may not read is `null`, as one its row policy hides is:
        //     the lookup names no query, so the query's "not found" would name one.
        if let Err(refused) = super::root_read::OperationGate::new(&self.ctx).check(
            super::root_read::Ask::Now(crate::security::AuthzOperation::root(
                crate::security::OperationKind::Query,
                "node",
                Some(type_name.as_str()),
            )),
            node_qdef,
            security_context,
            variables,
        ) {
            if Self::hidden_by_role(node_qdef, security_context, &refused) {
                return Ok(PlannedNode::Null);
            }
            return Err(refused);
        }

        // Build the security WHERE (RLS ∧ inject_params). Fail closed when a policy is
        // configured but no security context is present: such a type is never resolvable by
        // opaque id without a principal, so return "not found" (null) — never the raw row.
        let security_where = match self.node_scope(node_qdef, security_context)? {
            NodeScope::Readable(scope) => scope,
            NodeScope::Hidden => {
                return Ok(PlannedNode::Null);
            },
        };

        // 3c. Field-level RBAC at every level of the selection, each against its own type,
        //     and each nested level's `requires_role` / `requires_actor` — the classifier
        //     the GraphQL root runs (`query_nested`). Before the read, so a `Reject`
        //     anywhere never reaches the database.
        let selection_access = super::query_nested::SelectionAccess::classify(
            &self.ctx.schema,
            &type_name,
            &selections,
            Vec::new(),
            security_context,
            super::query_nested::LevelAuthz::from_config(&self.ctx.config, variables),
        )?;

        // 3d. The nested levels whose type scopes its rows, each read with that type's
        //     predicate. The node is one row by id: the same composed document read as the
        //     GraphQL root, rooted at that row.
        // Its nested lists' pages, refused here, before the read, as a root read's are.
        let pages = super::query_params::NestedPages::new(
            self.ctx.config.max_page_size,
            self.ctx.config.max_offset,
            variables,
        );
        pages.check(&selections)?;
        let nested_reads = self.plan_nested_reads(
            &type_name,
            &sql_source,
            &selections,
            security_context,
            &selection_access,
            Some(&pages),
        )?;

        // 4. Build WHERE clause: data->>'id' = uuid, AND'd under the security filter (which always
        //    comes first so it cannot be bypassed).
        let id_where = WhereClause::Field {
            path:     vec!["id".to_string()],
            operator: WhereOperator::Eq,
            value:    serde_json::Value::String(uuid),
        };
        let where_clause = match security_where {
            Some(sec) => WhereClause::And(vec![sec, id_where]),
            None => id_where,
        };

        Ok(PlannedNode::Read(Box::new(NodeRead {
            type_name,
            sql_source,
            read_routing: node_qdef.read_routing,
            where_clause,
            selections,
            selection_access,
            nested_reads,
            pages,
        })))
    }

    /// Read a planned `node(id:)` lookup: the node's value, unwrapped, and the type its id
    /// named when an object was read.
    ///
    /// # Errors
    ///
    /// A failed read, or a projection that cannot be built.
    pub(in super::super) async fn execute_planned_node(
        &self,
        plan: PlannedNode,
        security_context: Option<&SecurityContext>,
    ) -> Result<(serde_json::Value, Option<String>)> {
        let PlannedNode::Read(read) = plan else {
            return Ok((serde_json::Value::Null, None));
        };
        let NodeRead {
            type_name,
            sql_source,
            read_routing,
            where_clause,
            selections,
            selection_access,
            nested_reads,
            pages,
        } = *read;
        let selections: &[FieldSelection] = &selections;

        // 5. Read the row (limit 1), pinning session variables to the read's connection so a
        //    PostgreSQL `current_setting()`-backed RLS policy constrains the node lookup the same
        //    way it constrains regular queries and Relay pages (#610). The FraiseQL `rls_policy`
        //    and `inject_params` gates are enforced above as an explicit WHERE filter.
        //
        //    `selections` was reduced above to exactly what the client asked for, and every
        //    branch projects it; there is deliberately no path that returns the untouched row.
        //    The two that used to exist were the reason #827 was an over-disclosure bug rather
        //    than a plain wrong-field-set one: an empty selection left `projection_hint` as
        //    `None`, and a projection-generation failure fell back to the literal `"data"` —
        //    both of which serve every column in the view.
        let resolved_session_vars = self.resolve_session_vars(security_context)?;
        let session_pairs: Vec<(&str, &str)> =
            resolved_session_vars.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let node_value = if nested_reads.is_empty() {
            // Flat: projected in SQL (mirrors the regular query path), then the nested
            // lists the SQL projection left as their stored sub-blob — every stored key,
            // whatever the sub-selection named — re-projected at their own type.
            // Masked in Rust after the read, so the projection reads every selected field.
            let key = crate::graphql::selection_set::ProjectionKey::new(
                crate::runtime::localization_chain(&self.ctx.schema),
                [],
            );
            let typed_fields = build_typed_projection_fields(
                selections,
                &self.ctx.schema,
                &type_name,
                &key,
                &pages,
            )?;
            let projection_sql = PostgresProjectionGenerator::new()
                .generate_typed_projection_sql(&typed_fields)
                .map_err(|e| FraiseQLError::Internal {
                    message: format!(
                        "node query: could not build a projection for type '{type_name}': {e}"
                    ),
                    source:  None,
                })?;
            let projection_hint = SqlProjectionHint::new(
                self.ctx.adapter.database_type(),
                projection_sql,
                compute_projection_reduction(typed_fields.len()),
            );
            let rows = self
                .ctx
                .adapter
                .execute_with_projection_arc_with_session(
                    &crate::backend::ProjectionRequest {
                        view:          &sql_source,
                        source_args:   None,
                        projection:    Some(&projection_hint),
                        where_clause:  Some(&where_clause),
                        order_by:      None,
                        limit:         Some(1),
                        offset:        None,
                        matched_up_to: None,
                        decimals:      self.ctx.decimals.shape(&type_name).map(|shape| &**shape),
                        scalar_keys:   None,
                    },
                    &session_pairs,
                    read_routing,
                )
                .await
                .map_err(|e| {
                    crate::runtime::period::name_the_zone_key(e, &self.ctx.schema, &type_name)
                })?;
            self.charge_node_budget(&rows)?;
            // When the Arc is exclusively owned (uncached path, refcount = 1) the data is
            // moved out; when the cache also holds it, this one row is cloned.
            let mut value = Arc::try_unwrap(rows).map_or_else(
                |arc| arc.first().map_or(serde_json::Value::Null, |row| row.data.clone()),
                |v| v.into_iter().next().map_or(serde_json::Value::Null, |row| row.data),
            );
            // The row rebuilt from its selection at every depth, what RBAC masked null.
            crate::runtime::shape_unprojected_root(
                &mut value,
                &type_name,
                selections,
                &self.ctx.schema,
                Some(selection_access.masked_set()),
                Some(&pages),
                true,
            );
            value
        } else {
            // Composed: the same document read as the GraphQL root, rooted at this row,
            // its gated levels merged in and projected in Rust at every depth.
            let rows = self
                .execute_composed_document_read(
                    crate::backend::ComposedLevel {
                        view:         sql_source.to_string(),
                        projection:   None,
                        where_clause: Some(where_clause),
                        order_by:     None,
                        limit:        Some(1),
                        offset:       None,
                        keyset:       None,
                        keys:         super::query_nested::root_keys(&nested_reads),
                        embeds:       nested_reads,
                        decimals:     self.ctx.decimals.shape(&type_name).cloned(),
                    },
                    &session_pairs,
                    read_routing,
                )
                .await?;
            self.charge_node_budget(&rows)?;
            let mut rows = rows;
            crate::runtime::period::stamp_shared_rows(
                &*self.ctx.adapter,
                &self.ctx.schema,
                &type_name,
                &mut rows,
            )
            .await?;
            let mut value = super::query_nested::project_documents(
                &rows,
                &type_name,
                selections,
                &self.ctx.schema,
                false,
                Some(&pages),
            );
            // 6. Null what field-level RBAC masked, at every level.
            selection_access.null_masked(&mut value, &type_name, selections, &self.ctx.schema);
            value
        };

        Ok((node_value, Some(type_name)))
    }

    /// Whether `refused` is `query`'s role gate refusing `principal`: the one refusal of the
    /// operation gate a lookup answers as `null`. The authorizer and the actor type refuse
    /// with `Authorization`, an expired token with its own validation error, before or
    /// after the role, and each stays a refusal.
    fn hidden_by_role(
        query: &crate::schema::QueryDefinition,
        principal: Option<&SecurityContext>,
        refused: &FraiseQLError,
    ) -> bool {
        matches!(refused, FraiseQLError::Validation { .. })
            && !principal.is_some_and(SecurityContext::is_expired)
            && crate::security::role_gate::enforce_requires_role(
                "Query",
                &query.name,
                query.requires_role.as_deref(),
                principal,
            )
            .is_err()
    }

    /// The rows of a Node type's view this caller may read: its backing query's RLS and
    /// `inject_params`, or [`NodeScope::Hidden`] for an anonymous caller on a policy-gated
    /// type. One definition for the `node` lookup and the bare-id probe (#1398).
    fn node_scope(
        &self,
        node_qdef: &crate::schema::QueryDefinition,
        security_context: Option<&SecurityContext>,
    ) -> Result<NodeScope> {
        // Fail closed: an anonymous lookup of a policy-gated type yields nothing.
        Ok(
            match super::root_read::row_predicate(
                &self.ctx.schema,
                self.ctx.config.rls_policy.as_deref(),
                node_qdef,
                &node_qdef.return_type,
                super::query_nested::Over::Rows,
                security_context,
            )? {
                super::root_read::RowScope::Scoped(scope) => NodeScope::Readable(scope),
                super::root_read::RowScope::Hidden(_) => NodeScope::Hidden,
            },
        )
    }

    /// The Node type a bare UUID belongs to, among those this caller may read (#1398).
    ///
    /// An object's `id` is its UUID, so `node(id: x.id)` must find `x` without a type
    /// prefix. Every `relay = true` type with a node view is probed for the id under the
    /// gates the lookup itself applies — `requires_role`, `requires_actor`, the
    /// operation authorizer, RLS and `inject_params` — so a type the caller cannot read
    /// contributes nothing, and nothing below reveals that an id exists there.
    ///
    /// Several types can expose one entity (`User` and `UserSummary` over one table);
    /// an id two readable Node types share is refused rather than resolved by guess.
    ///
    /// # Errors
    ///
    /// `FraiseQLError::Validation` when the id is ambiguous; a database or authorizer
    /// outage propagates.
    async fn resolve_bare_node_type(
        &self,
        uuid: &str,
        security_context: Option<&SecurityContext>,
        variables: Option<&serde_json::Value>,
    ) -> Result<Option<String>> {
        use crate::backend::{WhereClause, where_clause::WhereOperator};

        let resolved_session_vars = self.resolve_session_vars(security_context)?;
        let session_pairs: Vec<(&str, &str)> =
            resolved_session_vars.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();

        let mut probes = Vec::new();
        for type_def in self.ctx.schema.types.iter().filter(|t| t.relay) {
            let type_name = type_def.name.to_string();
            let Some(view) = self.ctx.node_type_index.get(&type_name).cloned() else {
                continue;
            };
            let Some(node_qdef) = self
                .ctx
                .schema
                .queries
                .iter()
                .find(|q| q.return_type == type_name && q.reads_relation().is_some())
            else {
                continue;
            };
            // A gate that refuses the caller removes the type from the candidates.
            if crate::security::role_gate::enforce_requires_role(
                "Query",
                &node_qdef.name,
                node_qdef.requires_role.as_deref(),
                security_context,
            )
            .is_err()
                || crate::security::actor_type::enforce_requires_actor(
                    "Query",
                    &node_qdef.name,
                    &node_qdef.requires_actor,
                    security_context,
                )
                .is_err()
            {
                continue;
            }
            if let Some(authorizer) = self.ctx.config.authorizer.as_ref() {
                let op = crate::security::AuthzOperation::root(
                    crate::security::OperationKind::Query,
                    "node",
                    Some(type_name.as_str()),
                );
                match crate::security::authorizer::enforce_authz(
                    authorizer.as_ref(),
                    security_context,
                    &[op],
                    variables,
                ) {
                    Ok(()) => {},
                    Err(FraiseQLError::Authorization { .. }) => continue,
                    Err(other) => return Err(other),
                }
            }
            let scope = match self.node_scope(node_qdef, security_context)? {
                NodeScope::Readable(scope) => scope,
                NodeScope::Hidden => continue,
            };
            let id_where = WhereClause::Field {
                path:     vec!["id".to_string()],
                operator: WhereOperator::Eq,
                value:    serde_json::Value::String(uuid.to_string()),
            };
            let where_clause = match scope {
                Some(sec) => WhereClause::And(vec![sec, id_where]),
                None => id_where,
            };
            let routing = node_qdef.read_routing;
            let session_pairs = &session_pairs;
            probes.push(async move {
                let rows = self
                    .ctx
                    .adapter
                    .execute_where_query_arc_with_session(
                        &view,
                        Some(&where_clause),
                        Some(1),
                        None,
                        None,
                        session_pairs,
                        routing,
                    )
                    .await?;
                Ok::<_, FraiseQLError>((!rows.is_empty()).then_some(type_name))
            });
        }

        let mut found: Vec<String> =
            futures::future::try_join_all(probes).await?.into_iter().flatten().collect();
        match found.len() {
            0 => Ok(None),
            1 => Ok(found.pop()),
            _ => {
                found.sort();
                Err(FraiseQLError::Validation {
                    message: format!(
                        "node query: id '{uuid}' identifies objects of more than one type ({}). \
                         Pass base64(\"Type:{uuid}\") to choose the type.",
                        found.join(", ")
                    ),
                    path:    Some("node.id".to_string()),
                })
            },
        }
    }

    /// The response-bytes ceiling, on the `node(id:)` lookup. One row, but one row of a
    /// materialised document is exactly the shape whose size the request cannot predict.
    fn charge_node_budget(&self, rows: &[crate::backend::JsonbValue]) -> Result<()> {
        if let Some(budget) =
            crate::security::ResponseBudget::new(self.ctx.config.max_response_bytes)
        {
            budget.charge_jsonb_rows(rows)?;
        }
        Ok(())
    }
}

/// A client's `after`/`before` cursor as the page it resumes: the row's position, and its
/// sort-key values when the connection is read under an `ordering` (its fingerprint).
///
/// A cursor resumes only the ordering it was issued under (#1521). Under another one, its
/// values would be compared with other keys' and the page would skip and repeat rows, so a
/// mismatch is refused, saying how to recover: request the first page again.
fn decode_cursor(
    cursor: &str,
    cursor_type: &crate::schema::CursorType,
    ordering: Option<&str>,
) -> std::result::Result<crate::backend::RelayCursor, String> {
    use crate::{
        runtime::relay::{
            KEYSET_CURSOR_VERSION, decode_edge_cursor, decode_keyset_cursor, decode_uuid_cursor,
        },
        schema::CursorType,
    };

    const RESTART: &str = "request the first page again, without `after`/`before`";
    let keyset = decode_keyset_cursor(cursor);
    let (position, sort_keys) = match (ordering, keyset) {
        (None, None) => {
            let position = match cursor_type {
                CursorType::Int64 => decode_edge_cursor(cursor).map(CursorValue::Int64),
                CursorType::Uuid => decode_uuid_cursor(cursor).map(CursorValue::Uuid),
            };
            return position
                .map(crate::backend::RelayCursor::at)
                .ok_or_else(|| format!("{cursor:?} is not a cursor of this connection"));
        },
        (None, Some(_)) => {
            return Err(format!(
                "it was issued under an `orderBy`, and this page has none: repeat that \
                 `orderBy`, or {RESTART}"
            ));
        },
        (Some(_), None) => {
            return Err(format!(
                "it was issued without an `orderBy` (or before 2.17), and this page has one: \
                 {RESTART}"
            ));
        },
        (_, Some(keyset)) if keyset.version != KEYSET_CURSOR_VERSION => {
            return Err(format!(
                "its format (version {}) is not one this server reads: {RESTART}",
                keyset.version
            ));
        },
        (Some(ordering), Some(keyset)) if keyset.ordering != ordering => {
            return Err(format!(
                "it was issued under another `orderBy` or locale than this page's: {RESTART}"
            ));
        },
        (Some(_), Some(keyset)) => (keyset.position, keyset.sort_keys),
    };
    let position = match cursor_type {
        CursorType::Int64 => position.as_i64().map(CursorValue::Int64),
        CursorType::Uuid => position.as_str().map(|s| CursorValue::Uuid(s.to_string())),
    }
    .ok_or_else(|| format!("{cursor:?} is not a cursor of this connection"))?;
    Ok(crate::backend::RelayCursor {
        position,
        sort_keys,
    })
}

/// A page row's sort-key values, as the adapter added them to its document.
fn sort_key_values(values: Option<serde_json::Value>, query: &str) -> Result<Vec<Option<String>>> {
    let missing = || FraiseQLError::Database {
        message:    format!(
            "Relay query '{query}': the page row carries no sort-key values to build its cursor \
             from"
        ),
        sql_state:  None,
        constraint: None,
    };
    let serde_json::Value::Array(values) = values.ok_or_else(missing)? else {
        return Err(missing());
    };
    values
        .into_iter()
        .map(|value| match value {
            serde_json::Value::Null => Ok(None),
            serde_json::Value::String(s) => Ok(Some(s)),
            _ => Err(missing()),
        })
        .collect()
}

/// What a connection's `node` selects: the sub-selection of every `node` under every
/// `edges` the connection field selects, inline fragments included. The response always
/// writes `edges` and `node` under those names, so their selections are merged.
fn connection_node_fields(
    query_match: &crate::runtime::matcher::QueryMatch,
) -> Vec<FieldSelection> {
    let connection = query_match
        .selections
        .iter()
        .find(|sel| sel.name == query_match.query_def.name)
        .map_or(&[][..], |sel| sel.nested_fields.as_slice());
    let edges = sub_selections_named(connection, "edges");
    sub_selections_named(&edges, "node")
}

/// The sub-selections of every field named `name`, looking through inline fragments.
fn sub_selections_named(selections: &[FieldSelection], name: &str) -> Vec<FieldSelection> {
    let mut out = Vec::new();
    for sel in selections {
        if sel.name == name {
            out.extend(sel.nested_fields.iter().cloned());
        } else if sel.name.starts_with("...") {
            out.extend(sub_selections_named(&sel.nested_fields, name));
        }
    }
    out
}

/// A planned `node(id:)` lookup.
pub(in super::super) enum PlannedNode {
    /// No node: the id names no Node type, or one whose row the caller may not read.
    Null,
    /// The read of the one row the id names.
    Read(Box<NodeRead>),
}

/// The read a planned `node(id:)` lookup makes, every gate already passed.
pub(in super::super) struct NodeRead {
    /// The Node type the id names.
    type_name:        String,
    /// Its view.
    sql_source:       Arc<str>,
    /// Where its backing query reads.
    read_routing:     crate::backend::types::ReadRouting,
    /// The row by id, under the caller's row scope.
    where_clause:     WhereClause,
    /// The selection, its directives evaluated.
    selections:       Vec<FieldSelection>,
    /// What field-level RBAC masks.
    selection_access: super::query_nested::SelectionAccess,
    /// The nested levels whose type scopes its rows.
    nested_reads:     Vec<crate::backend::ComposedEmbed>,
    /// The pages of its nested lists.
    pages:            super::query_params::NestedPages,
}

/// What a `node` lookup may read of a Node type's view.
enum NodeScope {
    /// Readable, under this security predicate (`None`: unscoped).
    Readable(Option<crate::backend::WhereClause>),
    /// Never resolvable for this caller: an anonymous lookup of a policy-gated type.
    Hidden,
}

/// What the connection field of `query_match` selects, collected through the runtime's
/// types under the request's `variables`.
///
/// # Errors
///
/// A [`Validation`](FraiseQLError::Validation) refusal of a selection the types do not
/// answer: a field the connection, an edge, `PageInfo` or the node type does not declare.
fn connection_selection(
    query_match: &crate::runtime::matcher::QueryMatch,
    variables: Option<&serde_json::Value>,
    schema: &crate::schema::CompiledSchema,
) -> Result<SelectionNode> {
    let root = query_match.selections.first().ok_or_else(|| FraiseQLError::Validation {
        message: format!("Relay query '{}' selects no connection", query_match.query_def.name),
        path:    None,
    })?;
    let variables: std::collections::HashMap<String, serde_json::Value> = variables
        .and_then(serde_json::Value::as_object)
        .map_or_else(std::collections::HashMap::new, |vars| {
            vars.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
        });
    let tree = selection_tree::normalise(
        std::slice::from_ref(root),
        &query_match.parsed_query.fragments,
        QUERY_TYPE_NAME,
        &variables,
        &RuntimeTypes::new(schema),
    )
    .map_err(|refused| match refused {
        NormaliseError::UnknownField { object, field } => FraiseQLError::Validation {
            message: format!("Cannot query field '{field}' on type '{object}'."),
            path:    Some(format!("{object}.{field}")),
        },
        other => FraiseQLError::Validation {
            message: other.to_string(),
            path:    None,
        },
    })?;
    tree.fields.into_iter().next().ok_or_else(|| FraiseQLError::Validation {
        message: format!("Relay query '{}' selects no connection", query_match.query_def.name),
        path:    None,
    })
}

/// A page of a connection, as the runner read it: each edge's cursor and node, already
/// projected onto the node's selection.
struct ReadConnection {
    edges:             Vec<(String, serde_json::Value)>,
    has_next_page:     bool,
    has_previous_page: bool,
    start_cursor:      Option<String>,
    end_cursor:        Option<String>,
    /// The connection's `totalCount`: `None` when the read gave none.
    total_count:       Option<serde_json::Value>,
}

impl ReadConnection {
    /// The page answered through `connection`, the connection field's collected
    /// selection: each field it selects, under its response key, and nothing else.
    fn answer(&self, connection: &SelectionNode) -> serde_json::Value {
        answer_object(connection, |field| match field.field.as_str() {
            EDGES => serde_json::Value::Array(
                self.edges
                    .iter()
                    .map(|(cursor, node)| {
                        answer_object(field, |edge_field| match edge_field.field.as_str() {
                            CURSOR => serde_json::Value::from(cursor.as_str()),
                            NODE => node.clone(),
                            _ => serde_json::Value::Null,
                        })
                    })
                    .collect(),
            ),
            PAGE_INFO => answer_object(field, |info| match info.field.as_str() {
                HAS_NEXT_PAGE => serde_json::Value::Bool(self.has_next_page),
                HAS_PREVIOUS_PAGE => serde_json::Value::Bool(self.has_previous_page),
                START_CURSOR => self.start_cursor.clone().into(),
                END_CURSOR => self.end_cursor.clone().into(),
                _ => serde_json::Value::Null,
            }),
            TOTAL_COUNT => self.total_count.clone().unwrap_or(serde_json::Value::Null),
            _ => serde_json::Value::Null,
        })
    }
}

/// The object `node` selects, each field it selects answered by `value` under its response
/// key, and `__typename` by the object's type.
fn answer_object(
    node: &SelectionNode,
    mut value: impl FnMut(&SelectionNode) -> serde_json::Value,
) -> serde_json::Value {
    let Children::Object { type_name, fields } = &node.children else {
        return serde_json::Value::Null;
    };
    let mut out = serde_json::Map::with_capacity(fields.len());
    for field in fields {
        let answered = if field.field == "__typename" {
            serde_json::Value::String(type_name.clone())
        } else {
            value(field)
        };
        out.insert(field.response_key.clone(), answered);
    }
    serde_json::Value::Object(out)
}
