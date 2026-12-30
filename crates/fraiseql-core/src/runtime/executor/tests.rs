#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable
use std::collections::HashMap;

use indexmap::IndexMap;

use super::{test_support::*, *};
use crate::{
    backend::types::JsonbValue,
    runtime::{
        JsonbOptimizationOptions, JsonbStrategy, RuntimeConfig,
        executor::mutation::any_write_selections,
    },
    schema::{
        AutoParams, CompiledSchema, CursorType, FieldDefinition, FieldDenyPolicy, FieldType,
        InjectedParamSource, QueryDefinition, RoleDefinition, SecurityConfig, TenancyConfig,
        TypeDefinition,
    },
    security::SecurityContext,
};

// ── mod query: basic query execution ─────────────────────────────────────

mod query {
    use super::*;

    #[tokio::test]
    async fn test_executor_new() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);
        assert_eq!(executor.public_schema().queries.len(), 1);
    }

    #[tokio::test]
    async fn test_execute_query() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(mock_user_results()));
        let executor = Executor::new(schema, adapter);

        let query = "{ users { id name } }";
        let result = executor.execute(query, None).await.unwrap();

        assert!(result.get("data").is_some());
        assert!(result["data"].get("users").is_some());
        assert!(result["data"]["users"][0].get("id").is_some());
        assert!(result["data"]["users"][0].get("name").is_some());
    }

    #[tokio::test]
    async fn test_execute_json() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(mock_user_results()));
        let executor = Executor::new(schema, adapter);

        let query = "{ users { id name } }";
        let result = executor.execute(query, None).await.unwrap();

        assert!(result.get("data").is_some());
        assert!(result["data"].get("users").is_some());
    }

    #[tokio::test]
    async fn test_executor_with_config() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let config = RuntimeConfig {
            query_function_resolver: None,
            after_mutation_observer: None,
            write_gate:              None,
            root_error_renderer:     None,
            suggestions:             true,

            cache_query_plans:           false,
            max_page_size:               Some(1000),
            max_offset:                  None,
            max_semi_additive_cells:     crate::runtime::DEFAULT_MAX_SEMI_ADDITIVE_CELLS,
            nearest_short_result:        crate::runtime::notices::ShortResultPolicy::Signal,
            enable_tracing:              true,
            rls_policy:                  None,
            field_authorizer:            None,
            authorizer:                  None,
            query_timeout_ms:            30_000,
            jsonb_optimization:          JsonbOptimizationOptions::default(),
            query_validation:            None,
            max_operation_cost:          None,
            max_response_bytes:          None,
            operator_max_response_bytes: None,
            audit_mutations:             false,
            changelog_enabled:           true,
            dry_run_mutations:           false,
            mutation_error_shape_check:  crate::runtime::MutationErrorShapeCheck::Off,
            constraint_metadata:         crate::runtime::ConstraintMetadata::Identifier,
            cascade_limits:              crate::runtime::CascadeLimits::default(),
            before_mutation_gate:        None,
        };
        let executor = Executor::with_config(schema, adapter, config);

        assert!(!executor.config().cache_query_plans);
        assert!(executor.config().enable_tracing);
    }
}

// ── mod introspection: __schema and __type queries ────────────────────────

mod introspection {
    use super::*;

    #[tokio::test]
    async fn test_introspection_schema_query() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        let query = r"{ __schema { queryType { name } } }";
        let result = executor.execute(query, None).await.unwrap();

        assert!(result["data"].get("__schema").is_some());
    }

    #[tokio::test]
    async fn test_introspection_type_query() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        let query = r#"{ __type(name: "Int") { kind name } }"#;
        let result = executor.execute(query, None).await.unwrap();

        assert!(result["data"].get("__type").is_some());
        assert_eq!(result["data"]["__type"]["name"], "Int");
    }

    #[tokio::test]
    async fn test_introspection_unknown_type() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        let query = r#"{ __type(name: "UnknownType") { kind name } }"#;
        let result = executor.execute(query, None).await.unwrap();

        // Unknown type returns null
        assert!(result["data"]["__type"].is_null());
    }

    /// An introspection root `@skip`/`@include` leaves out is omitted from `data`, and the
    /// others are answered: a literal and a variable condition, through each directive.
    #[tokio::test]
    async fn an_introspection_root_left_out_by_a_directive_is_omitted() {
        let executor = Executor::new(test_schema(), Arc::new(MockAdapter::new(vec![])));
        for (condition, variables) in [
            ("@skip(if: true)", serde_json::json!({})),
            ("@include(if: false)", serde_json::json!({})),
            ("@skip(if: $c)", serde_json::json!({ "c": true })),
            ("@include(if: $c)", serde_json::json!({ "c": false })),
        ] {
            let declares = if condition.contains("$c") {
                "query ($c: Boolean!)"
            } else {
                ""
            };
            let query = format!(
                r#"{declares} {{ __schema {{ queryType {{ name }} }} t: __type(name: "Int") {condition} {{ name }} }}"#
            );
            let result = executor.execute(&query, Some(&variables)).await.unwrap();
            assert!(result["data"].get("t").is_none(), "{condition}: {result}");
            assert!(result["data"].get("__schema").is_some(), "{condition}: {result}");
        }
    }
}

// ── mod typename: root __typename meta-field (#450) ───────────────────────

mod typename {
    use super::*;

    #[tokio::test]
    async fn test_root_typename_resolves_to_query() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        // The canonical zero-cost health probe: `{ __typename }` → "Query".
        let result = executor.execute("{ __typename }", None).await.unwrap();
        assert_eq!(result, serde_json::json!({ "data": { "__typename": "Query" } }));
    }

    #[tokio::test]
    async fn test_root_typename_aliased() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        let result = executor.execute("{ ping: __typename }", None).await.unwrap();
        assert_eq!(result, serde_json::json!({ "data": { "ping": "Query" } }));
    }

    #[tokio::test]
    async fn test_root_typename_mixed_with_regular_field() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(mock_user_results()));
        let executor = Executor::new(schema, adapter);

        // Mixed root: `__typename` resolves locally while `users` is dispatched.
        let result = executor.execute("{ __typename users { id } }", None).await.unwrap();
        assert_eq!(result["data"]["__typename"], "Query");
        assert!(result["data"]["users"].is_array());
        assert!(result["data"]["users"][0].get("id").is_some());
    }

    #[tokio::test]
    async fn test_root_typename_mixed_trailing() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(mock_user_results()));
        let executor = Executor::new(schema, adapter);

        // Order-independent: `__typename` after the real field must still resolve.
        let result = executor.execute("{ users { id } __typename }", None).await.unwrap();
        assert_eq!(result["data"]["__typename"], "Query");
        assert!(result["data"]["users"].is_array());
    }

    #[tokio::test]
    async fn test_root_typename_multiple_aliased() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        // Several aliased `__typename` roots, no DB round-trip at all.
        let result = executor.execute("{ a: __typename b: __typename }", None).await.unwrap();
        assert_eq!(result, serde_json::json!({ "data": { "a": "Query", "b": "Query" } }));
    }

    #[tokio::test]
    async fn test_root_typename_skipped_directive() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        // `@skip(if: true)` omits the meta-field, exactly like any other field.
        let result = executor.execute("{ __typename @skip(if: true) }", None).await.unwrap();
        assert_eq!(result, serde_json::json!({ "data": {} }));
    }

    #[tokio::test]
    async fn test_root_typename_excluded_directive() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        let result = executor.execute("{ __typename @include(if: false) }", None).await.unwrap();
        assert_eq!(result, serde_json::json!({ "data": {} }));
    }

    #[tokio::test]
    async fn test_root_typename_kept_directive() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        // `@skip(if: false)` keeps the field — resolves to "Query".
        let result = executor.execute("{ __typename @skip(if: false) }", None).await.unwrap();
        assert_eq!(result, serde_json::json!({ "data": { "__typename": "Query" } }));
    }

    #[tokio::test]
    async fn test_root_typename_skip_via_variable() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        // Directive condition driven by a request variable.
        let vars = serde_json::json!({ "drop": true });
        let result = executor
            .execute("query($drop: Boolean!) { __typename @skip(if: $drop) }", Some(&vars))
            .await
            .unwrap();
        assert_eq!(result, serde_json::json!({ "data": {} }));
    }
}

// ── mod classify: query type detection ───────────────────────────────────

mod classify {
    use super::*;

    #[test]
    fn test_detect_introspection_schema() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        let query = r"{ __schema { types { name } } }";
        assert_eq!(executor.classify_query(query, None).unwrap(), QueryType::Introspection);
    }

    #[test]
    fn test_detect_introspection_type() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        let query = r#"{ __type(name: "User") { fields { name } } }"#;
        assert_eq!(executor.classify_query(query, None).unwrap(), QueryType::Introspection);
    }

    #[test]
    fn test_detect_root_typename() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        let query = r"{ __typename }";
        match executor.classify_query(query, None).unwrap() {
            QueryType::TypeName {
                selection,
                operation_type,
            } => {
                assert_eq!(selection.response_key(), "__typename");
                assert_eq!(operation_type, "query");
            },
            other => panic!("expected TypeName, got {other:?}"),
        }
    }

    #[test]
    fn test_detect_root_typename_aliased() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        // The response key is the alias when one is provided.
        let query = r"{ ping: __typename }";
        match executor.classify_query(query, None).unwrap() {
            QueryType::TypeName {
                selection,
                operation_type,
            } => {
                assert_eq!(selection.response_key(), "ping");
                assert_eq!(operation_type, "query");
            },
            other => panic!("expected TypeName, got {other:?}"),
        }
    }

    #[test]
    fn test_detect_root_typename_on_mutation() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        // `mutation { __typename }` resolves to the Mutation root type — the
        // classifier branch must precede the mutation branch.
        let query = r"mutation { __typename }";
        match executor.classify_query(query, None).unwrap() {
            QueryType::TypeName {
                selection,
                operation_type,
            } => {
                assert_eq!(selection.response_key(), "__typename");
                assert_eq!(operation_type, "mutation");
            },
            other => panic!("expected TypeName, got {other:?}"),
        }
    }

    #[test]
    fn test_classify_typename_prefix_is_regular() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        // A field whose name merely begins with "__typename" must NOT be treated
        // as the meta-field — exact match only (mirrors the node substring guard).
        let query = r"{ __typenameExtra }";
        assert_eq!(executor.classify_query(query, None).unwrap(), QueryType::Regular);
    }

    #[test]
    fn test_classify_node_query_inline_id() {
        let mut schema = test_schema();
        schema.types.push(crate::schema::TypeDefinition::new("User", "v_user"));
        declare_node_types(&mut schema, &["User"]);
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        let query = r#"{ node(id: "VXNlcjoxMjM=") { ... on User { name } } }"#;
        assert!(matches!(
            executor.classify_query(query, None).unwrap(),
            QueryType::NodeQuery { .. }
        ));
    }

    #[test]
    fn test_classify_node_query_with_variable() {
        let mut schema = test_schema();
        declare_node_types(&mut schema, &[]);
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        let query = r"query GetNode($id: ID!) { node(id: $id) { id } }";
        assert!(matches!(
            executor.classify_query(query, None).unwrap(),
            QueryType::NodeQuery { .. }
        ));
    }

    /// A fragment under `node` keeps its type condition, named spreads too: which apply is
    /// decided once the id names the node's type.
    #[test]
    fn test_classify_node_query_keeps_fragments_typed() {
        let mut schema = test_schema();
        schema.types.push(crate::schema::TypeDefinition::new("User", "v_user"));
        declare_node_types(&mut schema, &["User"]);
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        let query = r#"{ node(id: "VXNlcjoxMjM=") { ... on User { name } ...E } }
                       fragment E on User { email }"#;
        let qt = executor.classify_query(query, None).unwrap();
        match qt {
            QueryType::NodeQuery { selections, .. } => {
                let names: Vec<&str> = selections.iter().map(|s| s.name.as_str()).collect();
                assert_eq!(names, vec!["...on User", "...on User"]);
                assert_eq!(selections[0].nested_fields[0].name, "name");
                assert_eq!(selections[1].nested_fields[0].name, "email");
            },
            other => panic!("expected NodeQuery, got {other:?}"),
        }
    }

    #[test]
    fn test_classify_node_query_refuses_a_field_node_does_not_declare() {
        let mut schema = test_schema();
        declare_node_types(&mut schema, &[]);
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        let query = r"query GetNode($id: ID!) { node(id: $id) { id name } }";
        let error = executor.classify_query(query, None).unwrap_err();
        assert!(
            matches!(&error, FraiseQLError::Validation { path: Some(path), .. } if path == "node.name"),
            "{error:?}"
        );
        assert!(error.to_string().contains("`name` on `node`"), "{error}");
    }

    #[test]
    fn test_classify_node_query_rejects_substring_match() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        // "nodeCounts" contains "node(" as a substring — must NOT match
        let query = r#"{ nodeCounts(id: "x") { total } }"#;
        assert_eq!(executor.classify_query(query, None).unwrap(), QueryType::Regular);
    }

    #[tokio::test]
    async fn test_introspection_type_reads_the_name_argument() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        // Standard double-quoted argument, and no space after the colon.
        for (q, name) in [
            (r#"{ __type(name: "User") { name } }"#, "User"),
            (r#"{ __type(name:"Query") { name } }"#, "Query"),
        ] {
            let response = executor.execute(q, None).await.unwrap();
            assert_eq!(response["data"]["__type"]["name"], name, "{q}: {response}");
        }
    }

    #[test]
    fn test_classify_no_false_positive_schema_in_comment() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        // __schema appears in a comment — should classify as Regular, not introspection.
        let q = "{ users { id } } # compare against __schema response";
        assert_eq!(executor.classify_query(q, None).unwrap(), QueryType::Regular);
    }

    #[test]
    fn test_classify_no_false_positive_service_in_argument() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        // "_service" appears as a string argument — must NOT route to federation.
        let q = r#"{ search(query: "_service_name") { id } }"#;
        assert_eq!(executor.classify_query(q, None).unwrap(), QueryType::Regular);
    }

    #[test]
    fn test_classify_no_false_positive_entities_alias() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        // "_entities" used as an alias — the actual field is "users", not _entities.
        // Must NOT route to federation.
        let q = r"{ _entities: users { id } }";
        assert_eq!(executor.classify_query(q, None).unwrap(), QueryType::Regular);
    }

    #[test]
    fn test_classify_federation_service() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        let q = r"{ _service { sdl } }";
        assert_eq!(
            executor.classify_query(q, None).unwrap(),
            QueryType::Federation("_service".to_string()),
        );
    }

    #[test]
    fn test_classify_federation_entities() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        let q = r#"{ _entities(representations: [{ __typename: "User", id: "1" }]) { ... on User { name } } }"#;
        assert_eq!(
            executor.classify_query(q, None).unwrap(),
            QueryType::Federation("_entities".to_string()),
        );
    }
}

// ── mod entities_authz: federation `_entities` authorization (Phase 03 C1b) ─
//
// The federation `_entities` resolver builds its own SQL in `fraiseql-federation`
// with no slot for a per-row RLS / `inject_params` predicate. Before C1b it applied
// none of the backing query's `requires_role` / RLS / `inject_params` gates, so any
// caller — including an anonymous one under an RLS-configured deployment — could
// resolve gated entities by id. It now fails closed; an authenticated request resolves
// RLS-/inject-backed types under the documented trusted-gateway assumption.
#[cfg(feature = "federation")]
mod entities_authz {
    use std::collections::BTreeMap;

    use super::*;
    #[allow(clippy::disallowed_types)]
    // Reason: the test builds the policy it passes in, which is the assertion, not a
    // production construction
    use crate::{
        schema::{FederationConfig, FederationEntity},
        security::DefaultRLSPolicy,
    };

    /// Federation-enabled schema exposing `User` (view `v_user`) via one query,
    /// configurable for the gates the `_entities` path enforces.
    fn entities_user_schema(
        requires_role: Option<&str>,
        inject_params: IndexMap<String, InjectedParamSource>,
    ) -> CompiledSchema {
        let mut schema = CompiledSchema::new();
        schema.federation = Some(FederationConfig {
            enabled: true,
            version: Some("v2".to_string()),
            entities: vec![FederationEntity {
                name: "User".to_string(),
                key_fields: vec!["id".to_string()],
                ..Default::default()
            }],
            ..Default::default()
        });
        schema.queries.push(QueryDefinition {
            function: None,

            requires_actor: Vec::new(),
            returns_count: false,
            name: "users".to_string(),
            return_type: "User".to_string(),
            returns_list: true,
            nullable: false,
            arguments: Vec::new(),
            sql_source: Some("v_user".to_string()),
            sql_source_kind: crate::schema::SourceKind::Relation,
            description: None,
            auto_params: AutoParams::default(),
            deprecation: None,
            jsonb_column: "data".to_string(),
            relay: false,
            relay_cursor_column: None,
            relay_cursor_type: CursorType::default(),
            inject_params,
            read_routing: crate::backend::types::ReadRouting::default(),
            cache_ttl_seconds: None,
            additional_views: vec![],
            requires_role: requires_role.map(str::to_string),
            expose: crate::schema::OperationAudience::Public,
            rest_path: None,
            rest_method: None,
            rest_stream: false,
            native_columns: BTreeMap::new(),
            pagination_order: None,
            where_bound: Vec::new(),
        });
        schema.types.push({
            let mut t = TypeDefinition::new("User", "v_user");
            t.fields = vec![
                FieldDefinition::new("id", FieldType::String),
                FieldDefinition::new("name", FieldType::String),
            ];
            t
        });
        schema
    }

    /// #1142: the same `User` entity with **no backing query** — reachable only through
    /// `_entities`, its relation riding on the type-level `sql_source` (#507). Scoping is
    /// declared on the type, the only place it can live for this shape.
    fn entities_queryless_user_schema(
        inject_params: IndexMap<String, InjectedParamSource>,
    ) -> CompiledSchema {
        let mut schema = CompiledSchema::new();
        schema.federation = Some(FederationConfig {
            enabled: true,
            version: Some("v2".to_string()),
            entities: vec![FederationEntity {
                name: "User".to_string(),
                key_fields: vec!["id".to_string()],
                ..Default::default()
            }],
            ..Default::default()
        });
        schema.types.push({
            let mut t = TypeDefinition::new("User", "v_user");
            t.fields = vec![
                FieldDefinition::new("id", FieldType::String),
                FieldDefinition::new("name", FieldType::String),
            ];
            t.inject_params = inject_params;
            t
        });
        schema
    }

    /// `{ _entities(representations: ...) { ... on User { id name } } }`
    fn entities_query() -> &'static str {
        r#"{ _entities(representations: [{ __typename: "User", id: "1" }]) { ... on User { id name } } }"#
    }

    fn representations() -> serde_json::Value {
        serde_json::json!({
            "representations": [
                { "__typename": "User", "id": "11111111-1111-1111-1111-111111111111" }
            ]
        })
    }

    fn ctx_with_roles(roles: &[&str]) -> SecurityContext {
        SecurityContext {
            user_id:          "user-1".into(),
            roles:            roles.iter().map(|r| (*r).to_string()).collect(),
            tenant_id:        Some("tenant-abc".into()),
            scopes:           vec![],
            attributes:       HashMap::from([(
                "tenant_id".to_string(),
                serde_json::json!("tenant-abc"),
            )]),
            request_id:       "req-1".to_string(),
            ip_address:       None,
            expires_at:       fraiseql_time::Timestamp::now()
                + fraiseql_time::jiff::SignedDuration::from_hours(1),
            authenticated_at: fraiseql_time::Timestamp::now(),
            issuer:           None,
            audience:         None,
            email:            None,
            display_name:     None,
        }
    }

    fn is_authz(err: &FraiseQLError) -> bool {
        matches!(err, FraiseQLError::Authorization { .. })
    }

    #[tokio::test]
    #[allow(clippy::disallowed_types)] // Reason: the test builds the policy it passes in, which is the assertion, not a production construction
    async fn entities_rls_anonymous_fails_closed() {
        let schema = entities_user_schema(None, IndexMap::new());
        let adapter = Arc::new(CapturingMockAdapter::new(mock_user_results()));
        let config = RuntimeConfig::default().with_rls_policy(Arc::new(DefaultRLSPolicy::new()));
        let executor = Executor::with_config(schema, adapter.clone(), config);

        let vars = representations();
        let err = executor.execute(entities_query(), Some(&vars)).await.unwrap_err();
        assert!(is_authz(&err), "anonymous _entities under RLS must be denied, got: {err}");
        assert!(
            adapter.captured_aggregate_sql().is_none(),
            "resolver must run no SQL when denied (fail closed)"
        );
    }

    /// An `_entities` root `@skip`/`@include` leaves out is not resolved: `data` omits it,
    /// and the gate that would refuse it, the role it requires, is never reached.
    #[tokio::test]
    async fn an_entities_root_left_out_by_a_directive_is_not_resolved() {
        let executor = Executor::new(
            entities_user_schema(Some("admin"), IndexMap::new()),
            Arc::new(CapturingMockAdapter::new(mock_user_results())),
        );
        let entities = entities_query().trim_end_matches('}').trim_end();
        for condition in ["@skip(if: true)", "@include(if: false)"] {
            let (head, selection) = entities.split_once(") {").unwrap();
            let query = format!("{head}) {condition} {{{selection} }}");
            let response = executor.execute(&query, None).await.unwrap_or_else(|e| {
                panic!("{query}: {e}");
            });
            assert_eq!(response, serde_json::json!({ "data": {} }), "{query}");
        }
        assert!(
            executor.execute(entities_query(), None).await.is_err(),
            "control: the root, kept, reaches its role gate"
        );
    }

    #[tokio::test]
    async fn entities_requires_role_authenticated_without_role_denied() {
        let schema = entities_user_schema(Some("admin"), IndexMap::new());
        let adapter = Arc::new(CapturingMockAdapter::new(mock_user_results()));
        let executor = Executor::new(schema, adapter.clone());

        let ctx = ctx_with_roles(&["viewer"]);
        let vars = representations();
        let err = executor
            .execute_with_security(
                entities_query(),
                Some(&vars),
                &crate::security::AdmittedCaller::for_test(ctx.clone()),
            )
            .await
            .unwrap_err();
        assert!(is_authz(&err));
        assert!(adapter.captured_aggregate_sql().is_none());
    }

    #[tokio::test]
    async fn entities_requires_role_anonymous_denied() {
        let schema = entities_user_schema(Some("admin"), IndexMap::new());
        let adapter = Arc::new(CapturingMockAdapter::new(mock_user_results()));
        let executor = Executor::new(schema, adapter.clone());

        let vars = representations();
        let err = executor.execute(entities_query(), Some(&vars)).await.unwrap_err();
        assert!(is_authz(&err));
        assert!(adapter.captured_aggregate_sql().is_none());
    }

    /// `_entities` enforces the backing query's actor allow-list: a caller of another actor
    /// class is refused before any SQL runs, and one of the listed class gets through.
    #[tokio::test]
    async fn entities_requires_actor_refuses_another_actor_class() {
        let mut schema = entities_user_schema(None, IndexMap::new());
        schema.queries[0].requires_actor = vec![crate::security::ActorType::ServiceAccount];
        let adapter = Arc::new(CapturingMockAdapter::new(mock_user_results()));
        let executor = Executor::new(schema, adapter.clone());
        let vars = representations();

        let human = ctx_with_roles(&["viewer"]);
        let err = executor
            .execute_with_security(
                entities_query(),
                Some(&vars),
                &crate::security::AdmittedCaller::for_test(human.clone()),
            )
            .await
            .unwrap_err();
        assert!(is_authz(&err), "a human caller is refused, got: {err}");
        assert!(adapter.captured_aggregate_sql().is_none(), "no SQL runs when refused");

        let service =
            ctx_with_roles(&["viewer"]).with_actor_type(crate::security::ActorType::ServiceAccount);
        let served = executor
            .execute_with_security(
                entities_query(),
                Some(&vars),
                &crate::security::AdmittedCaller::for_test(service.clone()),
            )
            .await;
        assert!(
            !served.as_ref().is_err_and(is_authz),
            "the listed actor class passes the gate, got: {served:?}"
        );
    }

    #[tokio::test]
    async fn entities_inject_anonymous_fails_closed() {
        let mut inject = IndexMap::new();
        inject.insert("tenant_id".to_string(), InjectedParamSource::Jwt("tenant_id".to_string()));
        let schema = entities_user_schema(None, inject);
        let adapter = Arc::new(CapturingMockAdapter::new(mock_user_results()));
        let executor = Executor::new(schema, adapter.clone());

        let vars = representations();
        let err = executor.execute(entities_query(), Some(&vars)).await.unwrap_err();
        assert!(is_authz(&err));
        assert!(adapter.captured_aggregate_sql().is_none());
    }

    #[tokio::test]
    async fn entities_ungated_anonymous_resolves() {
        // No RLS, no inject, no role → the gate must not block; the resolver runs.
        let schema = entities_user_schema(None, IndexMap::new());
        let adapter = Arc::new(CapturingMockAdapter::new(mock_user_results()));
        let executor = Executor::new(schema, adapter.clone());

        let vars = representations();
        let result = executor.execute(entities_query(), Some(&vars)).await.unwrap();
        assert!(result["data"].get("_entities").is_some());
        assert!(
            adapter.captured_aggregate_sql().is_some(),
            "ungated entity resolution must reach the resolver"
        );
    }

    #[tokio::test]
    #[allow(clippy::disallowed_types)] // Reason: the test builds the policy it passes in, which is the assertion, not a production construction
    async fn entities_rls_authenticated_resolves_trusted_gateway() {
        // Authenticated request: an app-level `rls_policy` (JSONB-shaped, targeting the
        // `data->>` view) cannot be composed onto the columnar federation entity table, so
        // it resolves under the documented trusted-gateway assumption. DB-native RLS keyed
        // on session variables is enforced separately (see entities_inject_* below).
        let schema = entities_user_schema(None, IndexMap::new());
        let adapter = Arc::new(CapturingMockAdapter::new(mock_user_results()));
        let config = RuntimeConfig::default().with_rls_policy(Arc::new(DefaultRLSPolicy::new()));
        let executor = Executor::with_config(schema, adapter.clone(), config);

        let ctx = ctx_with_roles(&["viewer"]);
        let vars = representations();
        let result = executor
            .execute_with_security(
                entities_query(),
                Some(&vars),
                &crate::security::AdmittedCaller::for_test(ctx.clone()),
            )
            .await
            .unwrap();
        assert!(result["data"].get("_entities").is_some());
        assert!(adapter.captured_aggregate_sql().is_some());
    }

    #[tokio::test]
    async fn entities_inject_authenticated_composes_tenant_filter() {
        // C1b/R1 follow-up: an authenticated request for a tenant-scoped (`inject_params`)
        // type must have the per-row tenant predicate composed into the resolver SQL and the
        // caller's tenant bound as a parameter — not resolve every row under the
        // trusted-gateway assumption. The predicate is a columnar `NativeField`
        // (`"tenant_id" = $N`), ANDed onto the key `IN` clause.
        let mut inject = IndexMap::new();
        inject.insert("tenant_id".to_string(), InjectedParamSource::Jwt("tenant_id".to_string()));
        let schema = entities_user_schema(None, inject);
        let adapter = Arc::new(CapturingMockAdapter::new(mock_user_results()));
        let executor = Executor::new(schema, adapter.clone());

        let ctx = ctx_with_roles(&["viewer"]); // tenant_id = "tenant-abc"
        let vars = representations();
        let result = executor
            .execute_with_security(
                entities_query(),
                Some(&vars),
                &crate::security::AdmittedCaller::for_test(ctx.clone()),
            )
            .await
            .unwrap();
        assert!(result["data"].get("_entities").is_some());

        let sql = adapter.captured_aggregate_sql().expect("resolver must run");
        assert!(
            sql.contains("tenant_id"),
            "resolver SQL must compose the per-row tenant inject predicate, got: {sql}"
        );
        // The predicate is ANDed onto the key IN-clause with its placeholder numbered
        // after the IN params (one key → IN uses $1, the tenant predicate uses $2).
        assert!(
            sql.contains(" AND ") && sql.contains("$2"),
            "tenant predicate must be ANDed with a post-IN-clause placeholder, got: {sql}"
        );
        let params = adapter.captured_aggregate_params().unwrap_or_default();
        // Param order must match placeholder order: the key value first, the tenant second.
        assert_eq!(
            params.get(1),
            Some(&serde_json::json!("tenant-abc")),
            "the caller's tenant id must bind to $2 (offset past the IN clause), got: {params:?}"
        );
    }

    // ── a function root is no backing query of its entity ───────────────────────

    /// `entities_user_schema` with a function root returning `User` listed first, so a
    /// lookup that took the first query returning the type would take it.
    fn with_a_function_root_first(
        mut schema: CompiledSchema,
        edit: impl FnOnce(&mut QueryDefinition),
    ) -> CompiledSchema {
        let mut root =
            QueryDefinition::new("userScore", "User").with_sql_source_function("app.fn_user_score");
        edit(&mut root);
        schema.queries.insert(0, root);
        schema
    }

    #[tokio::test]
    async fn entities_are_gated_by_the_backing_query_not_a_function_root() {
        let schema = with_a_function_root_first(entities_user_schema(None, IndexMap::new()), |q| {
            q.requires_role = Some("auditor".to_string());
        });
        let adapter = Arc::new(CapturingMockAdapter::new(mock_user_results()));
        let executor = Executor::new(schema, adapter.clone());
        let result = executor
            .execute_with_security(
                entities_query(),
                Some(&representations()),
                &crate::security::AdmittedCaller::for_test((ctx_with_roles(&["viewer"])).clone()),
            )
            .await
            .expect("the backing query admits a viewer");
        assert!(result["data"].get("_entities").is_some(), "{result}");
    }

    #[tokio::test]
    async fn entities_are_scoped_by_the_backing_querys_inject_params_not_a_function_roots() {
        let mut tenant = IndexMap::new();
        tenant.insert("tenant_id".to_string(), InjectedParamSource::Jwt("tenant_id".to_string()));
        let schema = with_a_function_root_first(entities_user_schema(None, tenant), |q| {
            q.inject_params
                .insert("owner_id".to_string(), InjectedParamSource::Jwt("sub".to_string()));
        });
        let adapter = Arc::new(CapturingMockAdapter::new(mock_user_results()));
        let executor = Executor::new(schema, adapter.clone());
        executor
            .execute_with_security(
                entities_query(),
                Some(&representations()),
                &crate::security::AdmittedCaller::for_test((ctx_with_roles(&["viewer"])).clone()),
            )
            .await
            .expect("a tenant-scoped entity read");
        let sql = adapter.captured_aggregate_sql().expect("resolver must run");
        assert!(sql.contains("tenant_id") && !sql.contains("owner_id"), "{sql}");
    }

    #[tokio::test]
    async fn an_entitys_scoping_column_is_typed_by_the_backing_query_not_a_function_root() {
        let mut tenant = IndexMap::new();
        tenant.insert("tenant_id".to_string(), InjectedParamSource::Jwt("tenant_id".to_string()));
        let schema = with_a_function_root_first(entities_user_schema(None, tenant.clone()), |q| {
            q.inject_params = tenant;
            q.native_columns.insert(
                "tenant_id".to_string(),
                crate::schema::NativeColumn {
                    pg_type:  "uuid".to_string(),
                    not_null: true,
                },
            );
        });
        let adapter = Arc::new(CapturingMockAdapter::new(mock_user_results()));
        let executor = Executor::new(schema, adapter.clone());
        executor
            .execute_with_security(
                entities_query(),
                Some(&representations()),
                &crate::security::AdmittedCaller::for_test((ctx_with_roles(&["viewer"])).clone()),
            )
            .await
            .expect("a tenant-scoped entity read");
        let sql = adapter.captured_aggregate_sql().expect("resolver must run");
        assert!(!sql.contains("::uuid"), "the backing query declares no native column: {sql}");
    }

    // ── #1142: a queryless federation entity can declare its own scoping ────
    //
    // `inject_params` lived only on an operation, so an entity no query returns — relation
    // supplied by the type-level `sql_source` (#507) — had nowhere to declare tenant
    // scoping. `requires_role` was already honoured from the type (#1030); scoping was
    // not, and the author got no signal that the annotation covered nothing on this path.
    // Both `_entities` consumers now read the type's declaration behind the backing query.

    #[tokio::test]
    async fn entities_type_level_inject_anonymous_fails_closed_for_a_queryless_entity() {
        let mut inject = IndexMap::new();
        inject.insert("tenant_id".to_string(), InjectedParamSource::Jwt("tenant_id".to_string()));
        let schema = entities_queryless_user_schema(inject);
        let adapter = Arc::new(CapturingMockAdapter::new(mock_user_results()));
        let executor = Executor::new(schema, adapter.clone());

        let vars = representations();
        let err = executor.execute(entities_query(), Some(&vars)).await.unwrap_err();
        assert!(
            is_authz(&err),
            "a tenant-scoped queryless entity must refuse an anonymous _entities read, got: {err}"
        );
        assert!(adapter.captured_aggregate_sql().is_none());
    }

    /// Positive control: the refusal above must come from the *declaration*, not from
    /// queryless entities being refused wholesale.
    #[tokio::test]
    async fn entities_queryless_without_inject_still_resolves_anonymously() {
        let schema = entities_queryless_user_schema(IndexMap::new());
        let adapter = Arc::new(CapturingMockAdapter::new(mock_user_results()));
        let executor = Executor::new(schema, adapter.clone());

        let vars = representations();
        let result = executor.execute(entities_query(), Some(&vars)).await.unwrap();
        assert!(result["data"].get("_entities").is_some());
        assert!(
            adapter.captured_aggregate_sql().is_some(),
            "an unscoped queryless entity must still reach the resolver"
        );
    }

    #[tokio::test]
    async fn entities_type_level_inject_authenticated_composes_tenant_filter() {
        // The declaration must reach the *second* consumer too: giving it a home and a deny
        // gate, but no per-row predicate, would refuse anonymous callers and then serve every
        // tenant's rows to an authenticated one.
        let mut inject = IndexMap::new();
        inject.insert("tenant_id".to_string(), InjectedParamSource::Jwt("tenant_id".to_string()));
        let schema = entities_queryless_user_schema(inject);
        let adapter = Arc::new(CapturingMockAdapter::new(mock_user_results()));
        let executor = Executor::new(schema, adapter.clone());

        let ctx = ctx_with_roles(&["viewer"]); // tenant_id = "tenant-abc"
        let vars = representations();
        let result = executor
            .execute_with_security(
                entities_query(),
                Some(&vars),
                &crate::security::AdmittedCaller::for_test(ctx.clone()),
            )
            .await
            .unwrap();
        assert!(result["data"].get("_entities").is_some());

        let sql = adapter.captured_aggregate_sql().expect("resolver must run");
        assert!(
            sql.contains("tenant_id"),
            "a queryless entity's type-level scoping must compose the per-row predicate, got: \
             {sql}"
        );
        let params = adapter.captured_aggregate_params().unwrap_or_default();
        assert_eq!(
            params.get(1),
            Some(&serde_json::json!("tenant-abc")),
            "the caller's tenant id must bind past the IN clause, got: {params:?}"
        );
    }

    // ── #1030: `_entities` was a second door around field RBAC ──────────────
    //
    // `execute_entities_query` re-implemented its authorization instead of sharing the
    // query path's, and two checks did not make the copy. These pin both limbs, and the
    // positive controls pin that the fix does not over-block.

    /// The #1030 schema: `Employee` federated by `id`, with `salary` gated
    /// `on_deny = Reject` and `email` gated `on_deny = Mask`. `viewer` holds neither
    /// scope; `auditor` holds both.
    ///
    /// `with_query` chooses the limb: `true` gives `Employee` a backing query (limb a,
    /// field RBAC), `false` leaves it reachable only through `_entities` via its
    /// type-level `sql_source` — the owner-split shape of limb (b).
    fn entities_employee_schema(with_query: bool, type_role: Option<&str>) -> CompiledSchema {
        let mut schema = CompiledSchema::new();
        schema.federation = Some(FederationConfig {
            enabled: true,
            version: Some("v2".to_string()),
            entities: vec![FederationEntity {
                name: "Employee".to_string(),
                key_fields: vec!["id".to_string()],
                ..Default::default()
            }],
            ..Default::default()
        });
        if with_query {
            schema.queries.push(QueryDefinition {
                function: None,

                requires_actor:      Vec::new(),
                returns_count:       false,
                name:                "employees".to_string(),
                return_type:         "Employee".to_string(),
                returns_list:        true,
                nullable:            false,
                arguments:           Vec::new(),
                sql_source:          Some("v_employee".to_string()),
                sql_source_kind:     crate::schema::SourceKind::Relation,
                description:         None,
                auto_params:         AutoParams::default(),
                deprecation:         None,
                jsonb_column:        "data".to_string(),
                relay:               false,
                relay_cursor_column: None,
                relay_cursor_type:   CursorType::default(),
                inject_params:       IndexMap::new(),
                read_routing:        crate::backend::types::ReadRouting::default(),
                cache_ttl_seconds:   None,
                additional_views:    vec![],
                requires_role:       None,
                expose:              crate::schema::OperationAudience::Public,
                rest_path:           None,
                rest_method:         None,
                rest_stream:         false,
                native_columns:      BTreeMap::new(),
                pagination_order:    None,
                where_bound:         Vec::new(),
            });
        }
        schema.types.push({
            let mut t = TypeDefinition::new("Employee", "v_employee");
            t.requires_role = type_role.map(str::to_string);
            t.fields = vec![
                FieldDefinition::new("id", FieldType::String),
                FieldDefinition::new("name", FieldType::String),
                FieldDefinition::new("salary", FieldType::Int)
                    .with_requires_scope("read:Employee.salary")
                    .with_on_deny(FieldDenyPolicy::Reject),
                FieldDefinition::new("email", FieldType::String)
                    .with_requires_scope("read:Employee.email")
                    .with_on_deny(FieldDenyPolicy::Mask),
            ];
            t
        });
        schema.security = Some(SecurityConfig {
            role_definitions: vec![
                RoleDefinition {
                    name:        "viewer".into(),
                    description: None,
                    scopes:      vec!["read:Employee".into()],
                },
                RoleDefinition {
                    name:        "auditor".into(),
                    description: None,
                    scopes:      vec!["read:Employee.salary".into(), "read:Employee.email".into()],
                },
            ],
            default_role: None,
            multi_tenant: false,
            rls: crate::schema::RlsConfig::default(),
            tenancy: TenancyConfig::default(),
            cost_budget: None,
            ..Default::default()
        });
        schema
    }

    fn employee_representations() -> serde_json::Value {
        serde_json::json!({
            "representations": [{ "__typename": "Employee", "id": "e-1" }]
        })
    }

    /// One `Employee` row on the parameterized-aggregate path the `_entities` resolver
    /// reads — flat columns, not a jsonb blob.
    fn employee_adapter() -> Arc<CapturingMockAdapter> {
        let row: HashMap<String, serde_json::Value> = [
            ("id".to_string(), serde_json::json!("e-1")),
            ("name".to_string(), serde_json::json!("Ada")),
            ("salary".to_string(), serde_json::json!(120_000)),
            ("email".to_string(), serde_json::json!("ada@example.com")),
        ]
        .into_iter()
        .collect();
        Arc::new(CapturingMockAdapter::new(Vec::new()).with_aggregate_rows(vec![row]))
    }

    /// Limb (a), the loud half: a `Reject` field the caller cannot read must refuse —
    /// and refuse *before* the read, not after.
    #[tokio::test]
    async fn entities_reject_scoped_field_is_refused_without_touching_the_database() {
        let schema = entities_employee_schema(true, None);
        let adapter = employee_adapter();
        let executor = Executor::new(schema, adapter.clone());

        let ctx = ctx_with_roles(&["viewer"]);
        let err = executor
            .execute_with_security(
                r#"{ _entities(representations: [{ __typename: "Employee", id: "e-1" }]) { ... on Employee { id salary } } }"#,
                Some(&employee_representations()),
                &crate::security::AdmittedCaller::for_test(ctx.clone()),
            )
            .await
            .unwrap_err();
        assert!(
            is_authz(&err),
            "a requires_scope Reject field must refuse through _entities exactly as it does \
             through the query path, got: {err}"
        );
        assert!(
            adapter.captured_aggregate_sql().is_none(),
            "the refusal must land before any SQL runs (fail closed)"
        );
    }

    /// Limb (a), the quiet half — the one the issue calls "arguably the worse": with
    /// `on_deny = Mask` the value came back **unmasked**, so nothing looked wrong.
    #[tokio::test]
    async fn entities_masked_scoped_field_comes_back_null() {
        let schema = entities_employee_schema(true, None);
        let adapter = employee_adapter();
        let executor = Executor::new(schema, adapter.clone());

        let ctx = ctx_with_roles(&["viewer"]);
        let result = executor
            .execute_with_security(
                r#"{ _entities(representations: [{ __typename: "Employee", id: "e-1" }]) { ... on Employee { id name email } } }"#,
                Some(&employee_representations()),
                &crate::security::AdmittedCaller::for_test(ctx.clone()),
            )
            .await
            .unwrap();

        let entity = &result["data"]["_entities"][0];
        assert_eq!(entity["id"], serde_json::json!("e-1"), "the ungated key must survive");
        assert_eq!(entity["name"], serde_json::json!("Ada"), "an ungated field must survive");
        assert_eq!(
            entity["email"],
            serde_json::Value::Null,
            "a Mask field must be nulled, not served in full; got: {entity}"
        );
    }

    /// The anonymous limb. #743 closed this on the query path — a `requires_scope`
    /// field served to a caller with no credential at all — and `_entities` kept it.
    #[tokio::test]
    async fn entities_anonymous_caller_is_refused_a_scoped_field() {
        let schema = entities_employee_schema(true, None);
        let adapter = employee_adapter();
        let executor = Executor::new(schema, adapter.clone());

        let err = executor
            .execute(
                r#"{ _entities(representations: [{ __typename: "Employee", id: "e-1" }]) { ... on Employee { id salary } } }"#,
                Some(&employee_representations()),
            )
            .await
            .unwrap_err();
        assert!(is_authz(&err), "anonymous must not read a requires_scope field, got: {err}");
        assert!(adapter.captured_aggregate_sql().is_none());
    }

    /// Positive control for limb (a): the fix must not deny a caller who *does* hold
    /// the scope, or the tests above would pass on a resolver that refuses everything.
    #[tokio::test]
    async fn entities_scoped_caller_reads_both_gated_fields() {
        let schema = entities_employee_schema(true, None);
        let adapter = employee_adapter();
        let executor = Executor::new(schema, adapter.clone());

        let ctx = ctx_with_roles(&["auditor"]);
        let result = executor
            .execute_with_security(
                r#"{ _entities(representations: [{ __typename: "Employee", id: "e-1" }]) { ... on Employee { id salary email } } }"#,
                Some(&employee_representations()),
                &crate::security::AdmittedCaller::for_test(ctx.clone()),
            )
            .await
            .unwrap();

        let entity = &result["data"]["_entities"][0];
        assert_eq!(entity["salary"], serde_json::json!(120_000));
        assert_eq!(entity["email"], serde_json::json!("ada@example.com"));
    }

    /// Limb (b): a type-level `requires_role` on an entity **no query returns**. #677
    /// lowers a type's role onto the operations that return it; with no such operation
    /// there was nothing to lower onto, so `enforce_entities_authz` found no query and
    /// `continue`d — while `entity_sources()` still supplied a relation from the
    /// type-level `sql_source`, and the read proceeded ungated.
    #[tokio::test]
    async fn entities_type_level_role_is_enforced_for_a_queryless_entity() {
        let schema = entities_employee_schema(false, Some("hr"));
        let adapter = employee_adapter();
        let executor = Executor::new(schema, adapter.clone());

        let ctx = ctx_with_roles(&["viewer"]);
        let err = executor
            .execute_with_security(
                r#"{ _entities(representations: [{ __typename: "Employee", id: "e-1" }]) { ... on Employee { id name } } }"#,
                Some(&employee_representations()),
                &crate::security::AdmittedCaller::for_test(ctx.clone()),
            )
            .await
            .unwrap_err();
        assert!(
            is_authz(&err),
            "an entity reachable only through _entities must still honour its type-level \
             requires_role, got: {err}"
        );
        assert!(adapter.captured_aggregate_sql().is_none());
    }

    /// Positive control for limb (b): the role-holder still resolves, so the test above
    /// cannot be passing because queryless entities were refused wholesale.
    #[tokio::test]
    async fn entities_type_level_role_holder_resolves_a_queryless_entity() {
        let schema = entities_employee_schema(false, Some("hr"));
        let adapter = employee_adapter();
        let executor = Executor::new(schema, adapter.clone());

        let ctx = ctx_with_roles(&["hr"]);
        let result = executor
            .execute_with_security(
                r#"{ _entities(representations: [{ __typename: "Employee", id: "e-1" }]) { ... on Employee { id name } } }"#,
                Some(&employee_representations()),
                &crate::security::AdmittedCaller::for_test(ctx.clone()),
            )
            .await
            .unwrap();
        assert_eq!(result["data"]["_entities"][0]["name"], serde_json::json!("Ada"));
        assert!(
            adapter.captured_aggregate_sql().is_some(),
            "the role-holder's read must reach the resolver"
        );
    }
}

// ── mod context: ExecutionContext lifecycle ───────────────────────────────

mod context {
    use super::*;

    #[test]
    fn test_execution_context_creation() {
        let ctx = ExecutionContext::new("query-123".to_string());
        assert_eq!(ctx.query_id(), "query-123");
        assert!(!ctx.is_cancelled());
    }

    #[test]
    fn test_execution_context_cancellation_token() {
        let ctx = ExecutionContext::new("query-456".to_string());
        let token = ctx.cancellation_token();
        assert!(!token.is_cancelled());

        // Cancel the token
        token.cancel();
        assert!(token.is_cancelled());
        assert!(ctx.is_cancelled());
    }

    #[tokio::test]
    async fn test_execute_with_context_success() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        let ctx = ExecutionContext::new("test-query-1".to_string());
        let query = r"{ __schema { queryType { name } } }";

        let result = executor.execute_with_context(query, None, &ctx).await;
        let output = result.unwrap_or_else(|e| panic!("expected Ok for execute_with_context: {e}"));
        assert!(output["data"].get("__schema").is_some());
    }

    #[tokio::test]
    async fn test_execute_with_context_already_cancelled() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        let ctx = ExecutionContext::new("test-query-2".to_string());
        let token = ctx.cancellation_token().clone();

        // Cancel before execution
        token.cancel();

        let query = r"{ __schema { queryType { name } } }";
        let result = executor.execute_with_context(query, None, &ctx).await;

        let err = result.expect_err("expected Err for already-cancelled context");
        match err {
            FraiseQLError::Cancelled { query_id, reason } => {
                assert_eq!(query_id, "test-query-2");
                assert!(reason.contains("before execution"));
            },
            e => panic!("Expected Cancelled error, got: {}", e),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_execute_with_context_cancelled_during_execution() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        let ctx = ExecutionContext::new("test-query-3".to_string());
        let token = ctx.cancellation_token().clone();

        // Spawn a task to cancel after a short delay (instant with paused time)
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            token.cancel();
        });

        let query = r"{ __schema { queryType { name } } }";
        let result = executor.execute_with_context(query, None, &ctx).await;

        // Depending on timing, may succeed or be cancelled (both are acceptable)
        // But if cancelled, it should be our error
        if let Err(FraiseQLError::Cancelled { query_id, .. }) = result {
            assert_eq!(query_id, "test-query-3");
        }
    }

    #[test]
    fn test_execution_context_clone() {
        let ctx = ExecutionContext::new("query-clone".to_string());
        let ctx_clone = ctx.clone();

        assert_eq!(ctx.query_id(), ctx_clone.query_id());
        assert!(!ctx_clone.is_cancelled());

        // Cancel original
        ctx.cancellation_token().cancel();

        // Clone should also see cancellation (same token)
        assert!(ctx_clone.is_cancelled());
    }

    #[test]
    fn test_error_cancelled_constructor() {
        let err = FraiseQLError::cancelled("query-001", "user requested cancellation");

        assert!(err.to_string().contains("Query cancelled"));
        assert_eq!(err.status_code(), 408);
        assert_eq!(err.error_code(), "CANCELLED");
        assert!(err.is_retryable());
        // 408 is a 4xx (client-error) status; is_server_error() derives from
        // status_code() so it returns false. Retry semantics are the
        // load-bearing assertion for cancellation classification.
        assert!(err.is_client_error());
    }
}

// ── mod config: RuntimeConfig and JSONB optimization ─────────────────────

mod config {
    use super::*;

    #[test]
    fn test_jsonb_strategy_in_runtime_config() {
        let config = RuntimeConfig {
            query_function_resolver: None,
            after_mutation_observer: None,
            write_gate:              None,
            root_error_renderer:     None,
            suggestions:             true,

            cache_query_plans:           false,
            max_page_size:               Some(1000),
            max_offset:                  None,
            max_semi_additive_cells:     crate::runtime::DEFAULT_MAX_SEMI_ADDITIVE_CELLS,
            nearest_short_result:        crate::runtime::notices::ShortResultPolicy::Signal,
            enable_tracing:              true,
            rls_policy:                  None,
            field_authorizer:            None,
            authorizer:                  None,
            query_timeout_ms:            30_000,
            jsonb_optimization:          JsonbOptimizationOptions::default(),
            query_validation:            None,
            max_operation_cost:          None,
            max_response_bytes:          None,
            operator_max_response_bytes: None,
            audit_mutations:             false,
            changelog_enabled:           true,
            dry_run_mutations:           false,
            mutation_error_shape_check:  crate::runtime::MutationErrorShapeCheck::Off,
            constraint_metadata:         crate::runtime::ConstraintMetadata::Identifier,
            cascade_limits:              crate::runtime::CascadeLimits::default(),
            before_mutation_gate:        None,
        };

        assert_eq!(config.jsonb_optimization.default_strategy, JsonbStrategy::Project);
        assert_eq!(config.jsonb_optimization.auto_threshold_percent, 80);
    }

    #[test]
    fn test_jsonb_strategy_custom_config() {
        let custom_options = JsonbOptimizationOptions {
            default_strategy:       JsonbStrategy::Stream,
            auto_threshold_percent: 50,
        };

        let config = RuntimeConfig {
            query_function_resolver: None,
            after_mutation_observer: None,
            write_gate:              None,
            root_error_renderer:     None,
            suggestions:             true,

            cache_query_plans:           false,
            max_page_size:               Some(1000),
            max_offset:                  None,
            max_semi_additive_cells:     crate::runtime::DEFAULT_MAX_SEMI_ADDITIVE_CELLS,
            nearest_short_result:        crate::runtime::notices::ShortResultPolicy::Signal,
            enable_tracing:              true,
            rls_policy:                  None,
            field_authorizer:            None,
            authorizer:                  None,
            query_timeout_ms:            30_000,
            jsonb_optimization:          custom_options,
            query_validation:            None,
            max_operation_cost:          None,
            max_response_bytes:          None,
            operator_max_response_bytes: None,
            audit_mutations:             false,
            changelog_enabled:           true,
            dry_run_mutations:           false,
            mutation_error_shape_check:  crate::runtime::MutationErrorShapeCheck::Off,
            constraint_metadata:         crate::runtime::ConstraintMetadata::Identifier,
            cascade_limits:              crate::runtime::CascadeLimits::default(),
            before_mutation_gate:        None,
        };

        assert_eq!(config.jsonb_optimization.default_strategy, JsonbStrategy::Stream);
        assert_eq!(config.jsonb_optimization.auto_threshold_percent, 50);
    }
}

// ── mod inject: @inject parameter resolution (JWT claims → query params) ──

mod inject {
    use super::*;
    use crate::schema::security_config::DEFAULT_TENANT_CLAIM;

    fn make_security_ctx(
        user_id: &str,
        tenant_id: Option<&str>,
        extra: &[(&str, serde_json::Value)],
    ) -> SecurityContext {
        let now = fraiseql_time::Timestamp::now();
        SecurityContext {
            user_id:          crate::types::UserId::new(user_id),
            roles:            vec![],
            tenant_id:        tenant_id.map(crate::types::TenantId::new),
            scopes:           vec![],
            attributes:       extra.iter().map(|(k, v)| ((*k).to_string(), v.clone())).collect(),
            request_id:       "test-req".to_string(),
            ip_address:       None,
            authenticated_at: now,
            expires_at:       now + fraiseql_time::jiff::SignedDuration::from_hours(1),
            issuer:           None,
            audience:         None,
            email:            None,
            display_name:     None,
        }
    }

    #[test]
    fn test_resolve_inject_sub_maps_to_user_id() {
        let ctx = make_security_ctx("user-42", None, &[]);
        let source = InjectedParamSource::Jwt("sub".to_string());
        let result = resolve_inject_value("user_id", &source, &ctx, DEFAULT_TENANT_CLAIM).unwrap();
        assert_eq!(result, serde_json::Value::String("user-42".to_string()));
    }

    /// #1417: the `scope` claim is parsed into `SecurityContext::scopes`, not kept in
    /// `attributes`, so `jwt:scope` found nothing and failed the call. It injects the
    /// granted scopes the way the token carries them: one space-separated string.
    #[test]
    fn jwt_scope_injects_the_granted_scopes() {
        let mut ctx = make_security_ctx("user-1", None, &[]);
        ctx.scopes = vec!["read".to_string(), "write".to_string()];
        assert_eq!(inject("scope", &ctx).unwrap(), serde_json::json!("read write"));
        let value = resolve_mutation_inject_value(
            "p_scope",
            &InjectedParamSource::Jwt("scope".into()),
            &ctx,
            DEFAULT_TENANT_CLAIM,
        )
        .unwrap();
        assert_eq!(value, serde_json::json!("read write"));
    }

    /// A token granting no scope carries no `scope` claim: absent, not an empty string.
    #[test]
    fn jwt_scope_is_absent_when_no_scope_is_granted() {
        let ctx = make_security_ctx("user-1", None, &[]);
        assert!(inject("scope", &ctx).is_err());
    }

    /// `jwt_optional:<claim>` (#1418): one mutation serves a direct token and a
    /// delegated one. An absent claim reaches the function as SQL `NULL`.
    #[test]
    fn an_optional_claim_the_token_lacks_reaches_a_mutation_as_null() {
        let ctx = make_security_ctx("user-1", None, &[]);
        let source = InjectedParamSource::JwtOptional("act".to_string());
        let value =
            resolve_mutation_inject_value("p_actor", &source, &ctx, DEFAULT_TENANT_CLAIM).unwrap();
        assert_eq!(value, serde_json::Value::Null);
    }

    #[test]
    fn an_optional_claim_the_token_carries_reaches_a_mutation_as_the_claim() {
        let act = serde_json::json!({"sub": "agent-7"});
        let ctx = make_security_ctx("user-1", None, &[("act", act.clone())]);
        let source = InjectedParamSource::JwtOptional("act".to_string());
        let value =
            resolve_mutation_inject_value("p_actor", &source, &ctx, DEFAULT_TENANT_CLAIM).unwrap();
        assert_eq!(value, act);
    }

    /// A required claim stays fail-closed on the mutation path.
    #[test]
    fn a_required_claim_the_token_lacks_still_fails_a_mutation() {
        let ctx = make_security_ctx("user-1", None, &[]);
        let source = InjectedParamSource::Jwt("act".to_string());
        assert!(
            resolve_mutation_inject_value("p_actor", &source, &ctx, DEFAULT_TENANT_CLAIM).is_err()
        );
    }

    /// A function must never receive a NULL tenant, whatever the compiler checked.
    #[test]
    fn the_tenant_claim_is_refused_as_an_optional_mutation_argument() {
        let ctx = make_security_ctx("user-1", None, &[]);
        let source = InjectedParamSource::JwtOptional(DEFAULT_TENANT_CLAIM.to_string());
        let err = resolve_mutation_inject_value("p_tenant", &source, &ctx, DEFAULT_TENANT_CLAIM)
            .unwrap_err();
        assert!(err.to_string().contains("cannot be optional"), "{err}");
    }

    /// On a query an inject param is a row filter, and an absent claim must not
    /// become one. The compiler refuses `jwt_optional` there; the runtime does too.
    #[test]
    fn an_optional_claim_is_refused_as_a_row_filter() {
        let ctx = make_security_ctx("user-1", None, &[("act", serde_json::json!("x"))]);
        let source = InjectedParamSource::JwtOptional("act".to_string());
        let err = resolve_inject_value("act", &source, &ctx, DEFAULT_TENANT_CLAIM).unwrap_err();
        assert!(err.to_string().contains("jwt_optional"), "{err}");
    }

    /// `jwt:<claim>` reads the claim the token carries (#1388). The contexts below are
    /// shaped as `build_security_context` produces them: every non-reserved claim is in
    /// `attributes`, and `tenant_id` is derived from the token separately — here from a
    /// different claim, which is how the two could disagree.
    fn inject(claim: &str, ctx: &SecurityContext) -> Result<serde_json::Value> {
        resolve_inject_value(
            claim,
            &InjectedParamSource::Jwt(claim.to_string()),
            ctx,
            DEFAULT_TENANT_CLAIM,
        )
    }

    #[test]
    fn jwt_tenant_id_reads_the_tenant_id_claim_when_it_is_the_only_one() {
        let ctx = make_security_ctx("user-1", None, &[("tenant_id", serde_json::json!("a"))]);
        assert_eq!(inject("tenant_id", &ctx).unwrap(), serde_json::json!("a"));
    }

    /// Under the default tenant claim a token carrying only `org_id` has no tenant (the
    /// server derives it from `tenant_id`), and `jwt:tenant_id` is absent.
    #[test]
    fn jwt_tenant_id_is_absent_when_the_token_carries_only_org_id() {
        let ctx = make_security_ctx("user-1", None, &[("org_id", serde_json::json!("b"))]);
        let err = inject("tenant_id", &ctx).unwrap_err();
        assert!(err.to_string().contains("'tenant_id' not present"), "{err}");
    }

    /// A principal the server mints itself (a service account, a system job) carries an
    /// assigned tenant and no token: it answers the schema's tenant claim — and only that
    /// name — with that tenant, so row-mode `jwt:<tenant_claim>` scopes it.
    #[test]
    fn a_server_minted_principal_answers_only_the_configured_tenant_claim() {
        let svc = SecurityContext::service_account(
            "reconciler",
            "req-1",
            vec![],
            vec![],
            Some(crate::types::TenantId::new("acme")),
        );
        let resolve = |claim: &str, tenant_claim: &str| {
            resolve_inject_value(
                claim,
                &InjectedParamSource::Jwt(claim.to_string()),
                &svc,
                tenant_claim,
            )
        };
        assert_eq!(resolve("tenant_id", "tenant_id").unwrap(), serde_json::json!("acme"));
        assert!(resolve("org_id", "tenant_id").is_err(), "org_id is not the tenant claim");
        assert_eq!(resolve("org_id", "org_id").unwrap(), serde_json::json!("acme"));
        assert!(resolve("tenant_id", "org_id").is_err(), "tenant_id is not the tenant claim");
    }

    #[test]
    fn jwt_tenant_id_reads_tenant_id_not_org_id_when_the_token_carries_both() {
        let ctx = make_security_ctx(
            "user-1",
            Some("b"),
            &[
                ("tenant_id", serde_json::json!("a")),
                ("org_id", serde_json::json!("b")),
            ],
        );
        assert_eq!(inject("tenant_id", &ctx).unwrap(), serde_json::json!("a"));
    }

    #[test]
    fn jwt_org_id_reads_the_org_id_claim_not_the_derived_tenant() {
        let ctx = make_security_ctx(
            "user-1",
            Some("a"),
            &[
                ("tenant_id", serde_json::json!("a")),
                ("org_id", serde_json::json!("b")),
            ],
        );
        assert_eq!(inject("org_id", &ctx).unwrap(), serde_json::json!("b"));
    }

    /// Registered claims never reach `attributes` (`JwtClaims` names them), so the
    /// resolver reads the fields the validator normalised them into.
    #[test]
    fn jwt_email_reads_the_registered_email_claim() {
        let mut ctx = make_security_ctx("user-1", None, &[]);
        ctx.email = Some("ada@example.com".to_string());
        assert_eq!(inject("email", &ctx).unwrap(), serde_json::json!("ada@example.com"));
    }

    #[test]
    fn test_resolve_inject_custom_attribute() {
        let ctx =
            make_security_ctx("user-1", None, &[("department", serde_json::json!("engineering"))]);
        let source = InjectedParamSource::Jwt("department".to_string());
        let result = resolve_inject_value("dept", &source, &ctx, DEFAULT_TENANT_CLAIM).unwrap();
        assert_eq!(result, serde_json::Value::String("engineering".to_string()));
    }

    #[test]
    fn test_resolve_inject_missing_claim_returns_error() {
        let ctx = make_security_ctx("user-1", None, &[]);
        let source = InjectedParamSource::Jwt("org_id".to_string());
        let err = resolve_inject_value("org_id", &source, &ctx, DEFAULT_TENANT_CLAIM).unwrap_err();
        assert!(matches!(err, FraiseQLError::Validation { .. }));
        let msg = err.to_string();
        assert!(msg.contains("org_id"), "Error should mention claim name");
    }

    #[test]
    fn test_resolve_inject_enrichment_reads_namespace() {
        let ctx = make_security_ctx(
            "user-1",
            None,
            &[("fraiseql.enriched.actor_id", serde_json::json!("a-1"))],
        );
        let source = InjectedParamSource::Enrichment("actor_id".to_string());
        let result = resolve_inject_value("actor_id", &source, &ctx, DEFAULT_TENANT_CLAIM).unwrap();
        assert_eq!(result, serde_json::Value::String("a-1".to_string()));
    }

    #[test]
    fn test_resolve_inject_enrichment_missing_field_errors() {
        let ctx = make_security_ctx("user-1", None, &[]);
        let source = InjectedParamSource::Enrichment("actor_id".to_string());
        assert!(resolve_inject_value("actor_id", &source, &ctx, DEFAULT_TENANT_CLAIM).is_err());
    }

    #[test]
    fn test_resolve_inject_enrichment_does_not_fall_back_to_raw_claim() {
        // A raw claim of the same name must NOT satisfy an enriched param — the
        // source reads only the forge-proof `fraiseql.enriched.*` namespace.
        let ctx = make_security_ctx("user-1", None, &[("actor_id", serde_json::json!("forged"))]);
        let source = InjectedParamSource::Enrichment("actor_id".to_string());
        assert!(
            resolve_inject_value("actor_id", &source, &ctx, DEFAULT_TENANT_CLAIM).is_err(),
            "Enrichment inject param must not fall back to a raw claim"
        );
    }

    #[test]
    fn test_resolve_inject_missing_tenant_id_returns_error() {
        let ctx = make_security_ctx("user-1", None, &[]);
        let source = InjectedParamSource::Jwt("tenant_id".to_string());
        let err =
            resolve_inject_value("tenant_id", &source, &ctx, DEFAULT_TENANT_CLAIM).unwrap_err();
        assert!(matches!(err, FraiseQLError::Validation { .. }));
    }

    #[tokio::test]
    async fn test_query_with_inject_rejects_unauthenticated() {
        let mut schema = test_schema();
        let mut inject_params = IndexMap::new();
        inject_params.insert("org_id".to_string(), InjectedParamSource::Jwt("org_id".to_string()));
        schema.queries.push(QueryDefinition {
            function: None,

            requires_actor: Vec::new(),
            returns_count: false,
            name: "org_items".to_string(),
            return_type: "User".to_string(),
            returns_list: true,
            nullable: false,
            arguments: Vec::new(),
            sql_source: Some("v_org_items".to_string()),
            sql_source_kind: crate::schema::SourceKind::Relation,
            description: None,
            auto_params: AutoParams::default(),
            deprecation: None,
            jsonb_column: "data".to_string(),
            relay: false,
            relay_cursor_column: None,
            relay_cursor_type: CursorType::default(),
            inject_params,
            read_routing: crate::backend::types::ReadRouting::default(),
            cache_ttl_seconds: None,
            additional_views: vec![],
            requires_role: None,
            expose: crate::schema::OperationAudience::Public,
            rest_path: None,
            rest_method: None,
            rest_stream: false,
            native_columns: std::collections::BTreeMap::new(),
            pagination_order: None,
            where_bound: Vec::new(),
        });
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        // Execute without security context — should fail with Validation error
        let result = executor.execute("{ org_items { id } }", None).await;
        let err = result.expect_err("Expected Err for unauthenticated inject query");
        assert!(
            matches!(err, FraiseQLError::Validation { .. }),
            "Expected Validation error, got: {err:?}"
        );
    }
}

// ── mod masking: null_masked_fields ──────────────────────────────────────

mod masking {
    use super::*;

    #[test]
    fn test_null_masked_fields_object() {
        let mut value = serde_json::json!({"id": 1, "email": "alice@example.com", "name": "Alice"});
        null_masked_fields(&mut value, &["email".to_string()], None);
        assert_eq!(value, serde_json::json!({"id": 1, "email": null, "name": "Alice"}));
    }

    #[test]
    fn test_null_masked_fields_array() {
        let mut value = serde_json::json!([
            {"id": 1, "email": "a@b.com", "salary": 100_000},
            {"id": 2, "email": "c@d.com", "salary": 120_000},
        ]);
        null_masked_fields(&mut value, &["email".to_string(), "salary".to_string()], None);
        assert_eq!(
            value,
            serde_json::json!([
                {"id": 1, "email": null, "salary": null},
                {"id": 2, "email": null, "salary": null},
            ])
        );
    }

    #[test]
    fn test_null_masked_fields_no_masked() {
        let mut value = serde_json::json!({"id": 1, "name": "Alice"});
        let original = value.clone();
        null_masked_fields(&mut value, &[], None);
        assert_eq!(value, original);
    }
}

// ── mod planning: query plan generation ──────────────────────────────────

mod planning {
    use super::*;

    #[test]
    fn test_plan_query_regular() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        let plan = executor.plan_query("{ users { id name } }", None).unwrap();
        assert_eq!(plan.query_type, "regular");
        assert!(plan.sql.contains("v_user"));
        assert_eq!(plan.views_accessed, vec!["v_user"]);
        assert!(plan.estimated_cost > 0);
    }

    #[test]
    fn test_plan_query_introspection() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        let plan = executor.plan_query("{ __schema { types { name } } }", None).unwrap();
        assert_eq!(plan.query_type, "introspection");
        assert!(plan.sql.is_empty(), "{:?}", plan.sql);
        assert!(plan.views_accessed.is_empty(), "{:?}", plan.views_accessed);
    }

    #[test]
    fn test_plan_query_empty_rejected() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor = Executor::new(schema, adapter);

        let result = executor.plan_query("", None);
        assert!(result.is_err(), "expected Err for empty query, got: {result:?}");
    }
}

// ── mod security: DoS protection (alias / depth / complexity limits) ──────

mod security {
    // R10: Alias limit enforced independently of depth/complexity flags ─────

    /// When both depth and complexity validation are disabled, the alias limit
    /// must still be enforced. This tests that the alias check is NOT inside
    /// a depth/complexity gate and will catch alias amplification attacks even
    /// when other limits are turned off.
    #[test]
    fn test_alias_limit_enforced_when_depth_and_complexity_disabled() {
        use crate::graphql::complexity::{ComplexityValidationError, RequestValidator};

        let validator = RequestValidator::without_schema()
            .with_depth_validation(false)
            .with_complexity_validation(false)
            .with_max_aliases(2);

        // 3 aliases — exceeds limit of 2.
        let query = "query { a: users { id } b: users { id } c: users { id } }";
        let result = validator.validate_query(query);

        let err = result
            .expect_err("alias limit must be enforced even when depth and complexity are disabled");
        assert!(
            matches!(
                err,
                ComplexityValidationError::TooManyAliases {
                    actual_aliases: 3,
                    ..
                }
            ),
            "error must be TooManyAliases with actual_aliases = 3, got: {err:?}"
        );
    }

    /// When aliases are within the limit, the query must pass even with other
    /// limits disabled — verifying that alias-disable=false doesn't block valid queries.
    #[test]
    fn test_alias_within_limit_passes_when_depth_and_complexity_disabled() {
        use crate::graphql::complexity::RequestValidator;

        let validator = RequestValidator::without_schema()
            .with_depth_validation(false)
            .with_complexity_validation(false)
            .with_max_aliases(5);

        // 2 aliases — within limit of 5.
        let query = "query { a: users { id } b: users { id } }";
        validator.validate_query(query).unwrap_or_else(|e| {
            panic!(
                "query within alias limit must pass when depth and complexity are disabled: {e:?}"
            )
        });
    }
}

// ── mod gate1_schema_derived: declared [validation] limits bind at the
//    executor, not only at the /graphql stage (#379) ──────────────────────

mod gate1_schema_derived {
    use super::*;
    use crate::schema::ValidationConfig;

    fn schema_with_limits(depth: Option<u32>, complexity: Option<u32>) -> CompiledSchema {
        let mut schema = test_schema();
        schema.validation_config = Some(ValidationConfig {
            max_query_depth:         depth,
            max_query_complexity:    complexity,
            max_page_size:           None,
            max_offset:              None,
            max_semi_additive_cells: None,
            max_response_bytes:      None,
        });
        schema
    }

    fn executor_from_schema(schema: CompiledSchema) -> Executor {
        let config = RuntimeConfig::from_compiled_schema(&schema)
            .expect("test schema must produce a valid runtime config");
        Executor::with_config(schema, Arc::new(MockAdapter::new(mock_user_results())), config)
    }

    /// A compiled `[validation] max_query_depth` must bind on `execute()`
    /// itself — not only on the `/graphql` HTTP stage — so every transport
    /// that reaches the executor (MCP, the functions bridge, a future Flight
    /// wiring) is bounded by the operator's declared limit.
    #[tokio::test]
    async fn declared_depth_limit_binds_on_direct_execute() {
        let executor = executor_from_schema(schema_with_limits(Some(3), None));

        // Depth 5: users → a → b → c → d.
        let query = "{ users { a { b { c { d } } } } }";
        let err = executor
            .execute(query, None)
            .await
            .expect_err("a depth-5 query must be refused by the declared max_query_depth=3");
        let msg = err.to_string().to_lowercase();
        assert!(msg.contains("deep"), "rejection must name the depth limit, got: {err:?}");
    }

    /// The executor gate must resolve pagination variables the way the
    /// `/graphql` stage does (#869): `limit: $n` with `n = 5` scores ×5, not
    /// at the fail-closed ×100 ceiling — otherwise enabling the gate rejects
    /// legitimate variable-paginated queries the stage accepts.
    #[tokio::test]
    async fn declared_complexity_limit_resolves_pagination_variables() {
        let executor = executor_from_schema(schema_with_limits(None, Some(150)));
        let query = "query Q($n: Int) { users(limit: $n) { id name } }";

        // 1 + 2×5 = 11 ≤ 150: must pass.
        let small = serde_json::json!({ "n": 5 });
        executor
            .execute(query, Some(&small))
            .await
            .unwrap_or_else(|e| panic!("cost 11 must pass a complexity limit of 150: {e:?}"));

        // 1 + 2×100 = 201 > 150: must be refused.
        let large = serde_json::json!({ "n": 100 });
        let err = executor
            .execute(query, Some(&large))
            .await
            .expect_err("cost 201 must be refused by the declared max_query_complexity=150");
        let msg = err.to_string().to_lowercase();
        assert!(
            msg.contains("complex"),
            "rejection must name the complexity limit, got: {err:?}"
        );
    }

    /// The depth an embedder installs is the selection resolver's too: one bound. The
    /// resolver used to hold every document to a fixed 10 levels whatever the gate said,
    /// so an installed depth of 30 still refused at 12.
    #[tokio::test]
    async fn an_installed_depth_is_the_resolvers_depth_too() {
        let mut schema = test_schema();
        schema.validation_config = None;
        let config = RuntimeConfig {
            query_validation: Some(crate::security::QueryValidatorConfig {
                max_depth: 30,
                // Depth is under test: each `f` level scores as a list of the ceiling's
                // page, which no complexity bound but none admits at 30 levels.
                max_complexity: usize::MAX,
                ..crate::security::QueryValidatorConfig::permissive()
            }),
            ..RuntimeConfig::default()
        };
        let executor =
            Executor::with_config(schema, Arc::new(MockAdapter::new(mock_user_results())), config);
        let nested = |depth: usize| {
            format!("{{ users {}{{ f }}{} }}", "{ f ".repeat(depth - 2), " }".repeat(depth - 2))
        };

        executor
            .execute(&nested(30), None)
            .await
            .unwrap_or_else(|e| panic!("depth 30 is within the installed 30: {e:?}"));
        let err = executor.execute(&nested(31), None).await.expect_err("past the installed 30");
        assert!(err.to_string().to_lowercase().contains("deep"), "{err:?}");
    }

    /// A validator the embedder installed programmatically wins over the
    /// compiled schema's declared limits (the hot-reload preservation rule of
    /// `with_compiled_schema`).
    #[tokio::test]
    async fn caller_installed_gate_wins_over_compiled_limits() {
        let schema = schema_with_limits(Some(100), Some(1_000_000));
        let config = RuntimeConfig {
            query_validation: Some(crate::security::QueryValidatorConfig {
                max_depth: 2,
                ..strict_base()
            }),
            ..RuntimeConfig::default()
        };
        let config = config
            .with_compiled_schema(&schema)
            .expect("test schema must produce a valid runtime config");
        let executor =
            Executor::with_config(schema, Arc::new(MockAdapter::new(mock_user_results())), config);

        let err = executor
            .execute("{ users { a { b } } }", None)
            .await
            .expect_err("the caller's max_depth=2 must win over the compiled max_query_depth=100");
        assert!(
            err.to_string().to_lowercase().contains("deep"),
            "rejection must name the depth limit, got: {err:?}"
        );
    }

    /// A root-error renderer the embedder installed survives a rebuild from a
    /// compiled schema (a hot reload, a tenant executor): it is caller-installed
    /// policy, like the validator above, and dropping it would put raw error text
    /// back into multi-root mutation responses.
    #[test]
    fn caller_installed_root_error_renderer_survives_a_rebuild() {
        let renderer: crate::runtime::RootErrorRenderer =
            Arc::new(|_| serde_json::json!({ "message": "rendered" }));
        let config = RuntimeConfig::default()
            .with_root_error_renderer(renderer)
            .with_compiled_schema(&test_schema())
            .expect("test schema must produce a valid runtime config");
        let render = config.root_error_renderer.expect("the renderer is kept");
        let error = FraiseQLError::Validation {
            message: "x".to_string(),
            path:    None,
        };
        assert_eq!(render(&error)["message"], "rendered");
    }

    /// A schema that declares no `max_query_depth` is bounded by
    /// [`DEFAULT_MAX_QUERY_DEPTH`](crate::schema::DEFAULT_MAX_QUERY_DEPTH). The
    /// projectors follow a selection to any depth, so with no bound a client's document
    /// would nest until the parser or PostgreSQL gave out. An undeclared complexity
    /// stays unbounded.
    #[tokio::test]
    async fn an_undeclared_depth_is_the_default_and_an_undeclared_complexity_is_unbounded() {
        let mut schema = test_schema();
        schema.validation_config = None;
        let executor = executor_from_schema(schema);
        let nested = |depth: usize| {
            // `users`, then `depth - 1` nested fields.
            format!("{{ users {}{{ f }}{} }}", "{ f ".repeat(depth - 2), " }".repeat(depth - 2))
        };
        let default = crate::schema::DEFAULT_MAX_QUERY_DEPTH as usize;

        executor
            .execute(&nested(default), None)
            .await
            .unwrap_or_else(|e| panic!("depth {default} is within the default: {e:?}"));
        let err = executor
            .execute(&nested(default + 1), None)
            .await
            .expect_err("one level past the default must be refused");
        assert!(err.to_string().to_lowercase().contains("deep"), "{err:?}");

        assert_eq!(
            executor.ctx.gate1.config().max_complexity,
            usize::MAX,
            "no declared complexity must mean none"
        );
    }

    fn strict_base() -> crate::security::QueryValidatorConfig {
        crate::security::QueryValidatorConfig::strict()
    }
}

// ── mod schema_cost_cap: [security.cost_budget] per_request_max binds at
//    the executor for every transport (#379) ────────────────────────────────

mod schema_cost_cap {
    use super::*;
    use crate::schema::CostBudgetConfig;

    fn schema_with_cap(per_request_max: u64) -> CompiledSchema {
        let mut schema = test_schema();
        let mut security = SecurityConfig::new();
        security.cost_budget = Some(CostBudgetConfig {
            per_request_max:               Some(per_request_max),
            per_tenant_per_minute_default: None,
        });
        schema.security = Some(security);
        schema
    }

    fn executor_from_schema(schema: CompiledSchema) -> Executor {
        let config = RuntimeConfig::from_compiled_schema(&schema)
            .expect("test schema must produce a valid runtime config");
        Executor::with_config(schema, Arc::new(MockAdapter::new(mock_user_results())), config)
    }

    /// A compiled `[security.cost_budget] per_request_max` must bind on
    /// `execute()` itself — the phase criterion is "a budget one transport
    /// ignores is not a budget", and the executor is the one chokepoint every
    /// document-executing transport shares.
    #[tokio::test]
    async fn per_request_cost_cap_binds_on_direct_execute() {
        let executor = executor_from_schema(schema_with_cap(50));

        // Cost 1 + 2×100 = 201 > 50 → refused, and refused as a cost error
        // (not a validation or rate-limit error).
        let err = executor
            .execute("{ users(limit: 100) { id name } }", None)
            .await
            .expect_err("cost 201 must be refused by per_request_max=50");
        assert!(
            matches!(
                err,
                crate::error::FraiseQLError::CostExceeded {
                    retry_after_secs: None,
                    ..
                }
            ),
            "got {err:?}"
        );

        // A cheap query executes normally: 1 + 2×1 = 3.
        executor
            .execute("{ users(limit: 1) { id name } }", None)
            .await
            .unwrap_or_else(|e| panic!("cost 3 must pass per_request_max=50: {e:?}"));
    }

    /// The cap resolves pagination variables like the rest of the cost stack:
    /// `limit: $n` with a small `n` is not scored at the fail-closed ceiling.
    #[tokio::test]
    async fn cost_cap_resolves_pagination_variables() {
        let executor = executor_from_schema(schema_with_cap(50));
        let query = "query Q($n: Int) { users(limit: $n) { id name } }";
        let vars = serde_json::json!({ "n": 5 });
        executor
            .execute(query, Some(&vars))
            .await
            .unwrap_or_else(|e| panic!("cost 11 must pass per_request_max=50: {e:?}"));
    }

    /// No declared cap → no executor-level cost ceiling.
    #[tokio::test]
    async fn no_declared_cap_imposes_no_ceiling() {
        let executor = executor_from_schema(test_schema());
        executor
            .execute("{ users(limit: 100) { id name } }", None)
            .await
            .unwrap_or_else(|e| panic!("no cap declared must mean no cost ceiling: {e:?}"));
    }
}

// ── mod field_rbac: C16+C17 — RBAC reject/mask through executor ──────────

mod field_rbac {
    use super::*;

    fn schema_with_rbac_fields() -> CompiledSchema {
        let mut schema = CompiledSchema::new();
        schema.queries.push(QueryDefinition {
            function: None,

            requires_actor:      Vec::new(),
            returns_count:       false,
            name:                "users".to_string(),
            return_type:         "User".to_string(),
            returns_list:        true,
            nullable:            false,
            arguments:           Vec::new(),
            sql_source:          Some("v_user".to_string()),
            sql_source_kind:     crate::schema::SourceKind::Relation,
            description:         None,
            auto_params:         AutoParams::default(),
            deprecation:         None,
            jsonb_column:        "data".to_string(),
            relay:               false,
            relay_cursor_column: None,
            relay_cursor_type:   CursorType::default(),
            inject_params:       IndexMap::default(),
            read_routing:        crate::backend::types::ReadRouting::default(),
            cache_ttl_seconds:   None,
            additional_views:    vec![],
            requires_role:       None,
            expose:              crate::schema::OperationAudience::Public,
            rest_path:           None,
            rest_method:         None,
            rest_stream:         false,
            native_columns:      std::collections::BTreeMap::new(),
            pagination_order:    None,
            where_bound:         Vec::new(),
        });
        let mut user_type = TypeDefinition::new("User", "v_user");
        user_type.fields = vec![
            FieldDefinition {
                name:               "id".into(),
                field_type:         FieldType::Int,
                nullable:           false,
                description:        None,
                default_value:      None,
                vector_config:      None,
                vector_distance:    None,
                alias:              None,
                deprecation:        None,
                requires_scope:     None,
                on_deny:            FieldDenyPolicy::Reject,
                authorize:          false,
                encryption:         None,
                hierarchy:          None,
                unique:             false,
                localized:          false,
                scoped_like_parent: false,
                period:             None,
            },
            FieldDefinition {
                name:               "name".into(),
                field_type:         FieldType::String,
                nullable:           false,
                description:        None,
                default_value:      None,
                vector_config:      None,
                vector_distance:    None,
                alias:              None,
                deprecation:        None,
                requires_scope:     None,
                on_deny:            FieldDenyPolicy::Reject,
                authorize:          false,
                encryption:         None,
                hierarchy:          None,
                unique:             false,
                localized:          false,
                scoped_like_parent: false,
                period:             None,
            },
            // Protected field: reject when unauthorized
            FieldDefinition {
                name:               "salary".into(),
                field_type:         FieldType::Int,
                nullable:           true,
                description:        None,
                default_value:      None,
                vector_config:      None,
                vector_distance:    None,
                alias:              None,
                deprecation:        None,
                requires_scope:     Some("admin:*".to_string()),
                on_deny:            FieldDenyPolicy::Reject,
                authorize:          false,
                encryption:         None,
                hierarchy:          None,
                unique:             false,
                localized:          false,
                scoped_like_parent: false,
                period:             None,
            },
            // Protected field: mask when unauthorized
            FieldDefinition {
                name:               "email".into(),
                field_type:         FieldType::String,
                nullable:           true,
                description:        None,
                default_value:      None,
                vector_config:      None,
                vector_distance:    None,
                alias:              None,
                deprecation:        None,
                requires_scope:     Some("read:User.email".to_string()),
                on_deny:            FieldDenyPolicy::Mask,
                authorize:          false,
                encryption:         None,
                hierarchy:          None,
                unique:             false,
                localized:          false,
                scoped_like_parent: false,
                period:             None,
            },
        ];

        // Set up security config with role definitions for scope-based RBAC
        schema.security = Some(SecurityConfig {
            role_definitions: vec![
                RoleDefinition {
                    name:        "viewer".into(),
                    description: None,
                    scopes:      vec!["read:User".into()],
                },
                RoleDefinition {
                    name:        "admin".into(),
                    description: None,
                    scopes:      vec!["admin:*".into(), "read:User.email".into()],
                },
            ],
            default_role: None,
            multi_tenant: false,
            rls: crate::schema::RlsConfig::default(),
            tenancy: TenancyConfig::default(),
            cost_budget: None,
            ..Default::default()
        });

        schema.types.push(user_type);
        schema
    }

    fn viewer_context() -> SecurityContext {
        SecurityContext {
            user_id:          "user-42".into(),
            roles:            vec!["viewer".to_string()],
            tenant_id:        None,
            scopes:           vec!["read:User".to_string()],
            attributes:       HashMap::default(),
            request_id:       "req-001".to_string(),
            ip_address:       None,
            expires_at:       fraiseql_time::Timestamp::now()
                + fraiseql_time::jiff::SignedDuration::from_hours(1),
            authenticated_at: fraiseql_time::Timestamp::now(),
            issuer:           None,
            audience:         None,
            email:            None,
            display_name:     None,
        }
    }

    fn admin_context() -> SecurityContext {
        SecurityContext {
            user_id:          "admin-1".into(),
            roles:            vec!["admin".to_string()],
            tenant_id:        None,
            scopes:           vec!["admin:*".to_string(), "read:User.email".to_string()],
            attributes:       HashMap::default(),
            request_id:       "req-002".to_string(),
            ip_address:       None,
            expires_at:       fraiseql_time::Timestamp::now()
                + fraiseql_time::jiff::SignedDuration::from_hours(1),
            authenticated_at: fraiseql_time::Timestamp::now(),
            issuer:           None,
            audience:         None,
            email:            None,
            display_name:     None,
        }
    }

    /// C16: Querying a rejected field as unauthorized user returns Authorization error
    #[tokio::test]
    async fn test_reject_field_returns_authorization_error() {
        let schema = schema_with_rbac_fields();
        let adapter = Arc::new(MockAdapter::new(mock_user_results()));
        let config = RuntimeConfig::default();
        let executor = Executor::with_config(schema, adapter, config);

        let ctx = viewer_context();
        let result = executor
            .execute_with_security(
                "{ users { id salary } }",
                None,
                &crate::security::AdmittedCaller::for_test(ctx.clone()),
            )
            .await;

        assert!(result.is_err(), "querying rejected field should fail");
        let err = result.unwrap_err();
        let err_msg = format!("{err}");
        assert!(
            err_msg.contains("salary")
                || err_msg.contains("authorization")
                || err_msg.contains("Authorization")
                || err_msg.contains("forbidden")
                || err_msg.contains("Forbidden"),
            "error should mention the forbidden field or authorization, got: {err_msg}"
        );
    }

    /// C16b: Querying a rejected field as admin succeeds
    #[tokio::test]
    async fn test_reject_field_allowed_for_admin() {
        let schema = schema_with_rbac_fields();
        let adapter = Arc::new(MockAdapter::new(mock_user_results()));
        let config = RuntimeConfig::default();
        let executor = Executor::with_config(schema, adapter, config);

        let ctx = admin_context();
        let result = executor
            .execute_with_security(
                "{ users { id salary } }",
                None,
                &crate::security::AdmittedCaller::for_test(ctx.clone()),
            )
            .await;

        assert!(
            result.is_ok(),
            "admin should be able to query rejected field: {:?}",
            result.err()
        );
    }

    /// C17: Querying a masked field as unauthorized user returns null
    #[tokio::test]
    async fn test_mask_field_returns_null_for_unauthorized() {
        let schema = schema_with_rbac_fields();
        let results = vec![JsonbValue::new(
            serde_json::json!({"id": 1, "name": "Alice", "email": "alice@example.com"}),
        )];
        let adapter = Arc::new(MockAdapter::new(results));
        let config = RuntimeConfig::default();
        let executor = Executor::with_config(schema, adapter, config);

        let ctx = viewer_context();
        let result = executor
            .execute_with_security(
                "{ users { id email } }",
                None,
                &crate::security::AdmittedCaller::for_test(ctx.clone()),
            )
            .await
            .unwrap();

        // Verify masking using Value directly
        let users = &result["data"]["users"];
        assert!(users.is_array(), "expected users array in response: {result}");
        for user in users.as_array().unwrap() {
            assert!(
                user["email"].is_null(),
                "masked field 'email' should be null for unauthorized user, got: {}",
                user["email"]
            );
            // id should still have real value
            assert!(!user["id"].is_null(), "unmasked field 'id' should have real value");
        }
    }

    /// C17b: Querying a masked field as authorized user returns real value
    #[tokio::test]
    async fn test_mask_field_returns_real_value_for_authorized() {
        let schema = schema_with_rbac_fields();
        let results = vec![JsonbValue::new(
            serde_json::json!({"id": 1, "name": "Alice", "email": "alice@example.com"}),
        )];
        let adapter = Arc::new(MockAdapter::new(results));
        let config = RuntimeConfig::default();
        let executor = Executor::with_config(schema, adapter, config);

        let ctx = admin_context();
        let result = executor
            .execute_with_security(
                "{ users { id email } }",
                None,
                &crate::security::AdmittedCaller::for_test(ctx.clone()),
            )
            .await
            .unwrap();

        let users = &result["data"]["users"];
        for user in users.as_array().unwrap() {
            assert_eq!(
                user["email"], "alice@example.com",
                "authorized user should see real email value"
            );
        }
    }

    /// #743: an anonymous caller must not out-rank an authenticated-but-unscoped one.
    /// `salary` carries `requires_scope` + `on_deny = Reject`; the viewer is rejected
    /// (C16), so a request with no security context at all must be too.
    ///
    /// The backing rows deliberately *contain* `salary`: before the fix this query
    /// returned `200 OK` with the salary projected into the response, so the fixture
    /// has to carry the secret for the test to witness the leak rather than merely
    /// the absence of an error.
    #[tokio::test]
    async fn test_reject_field_denied_for_anonymous_request() {
        let schema = schema_with_rbac_fields();
        let results = vec![
            JsonbValue::new(serde_json::json!({"id": "1", "name": "Alice", "salary": 120_000})),
            JsonbValue::new(serde_json::json!({"id": "2", "name": "Bob", "salary": 95_000})),
        ];
        let adapter = Arc::new(MockAdapter::new(results));
        let config = RuntimeConfig::default();
        let executor = Executor::with_config(schema, adapter, config);

        let result = executor.execute("{ users { id salary } }", None).await;

        assert!(
            result.is_err(),
            "a scope-protected field must not be served to an unauthenticated caller, got: {:?}",
            result.ok()
        );
        let err_msg = format!("{}", result.unwrap_err());
        assert!(
            err_msg.contains("salary") || err_msg.to_lowercase().contains("authoriz"),
            "error should name the field or the authorization failure, got: {err_msg}"
        );
    }

    /// #894 × #743: `default_role` must not reach an anonymous caller.
    ///
    /// The fallback exists for a principal who authenticated and carries no role
    /// claim. Applying it to a request with no principal would hand every
    /// `requires_scope` field to callers who presented no credential — #743's
    /// privilege inversion, re-opened from the other side. Same schema as the test
    /// above, plus a `default_role` that grants `read:User.salary`.
    #[tokio::test]
    async fn test_default_role_does_not_reach_an_anonymous_request() {
        let mut schema = schema_with_rbac_fields();
        {
            let security = schema.security.as_mut().expect("fixture has a security config");
            security.role_definitions.push(RoleDefinition {
                name:        "public".into(),
                description: None,
                scopes:      vec!["read:User.salary".into()],
            });
            security.default_role = Some("public".to_string());
        }
        let results = vec![JsonbValue::new(
            serde_json::json!({"id": "1", "name": "Alice", "salary": 120_000}),
        )];
        let adapter = Arc::new(MockAdapter::new(results));
        let executor = Executor::with_config(schema, adapter, RuntimeConfig::default());

        let result = executor.execute("{ users { id salary } }", None).await;

        assert!(
            result.is_err(),
            "an anonymous caller must stay deny-all even when the schema declares a \
             default_role granting the scope, got: {:?}",
            result.ok()
        );
    }

    /// #743: the `on_deny = Mask` half — an anonymous caller gets null, not the value.
    #[tokio::test]
    async fn test_mask_field_returns_null_for_anonymous_request() {
        let schema = schema_with_rbac_fields();
        let results = vec![JsonbValue::new(
            serde_json::json!({"id": 1, "name": "Alice", "email": "alice@example.com"}),
        )];
        let adapter = Arc::new(MockAdapter::new(results));
        let config = RuntimeConfig::default();
        let executor = Executor::with_config(schema, adapter, config);

        let result = executor.execute("{ users { id email } }", None).await.unwrap();

        let users = &result["data"]["users"];
        assert!(users.is_array(), "expected users array in response: {result}");
        for user in users.as_array().unwrap() {
            assert!(
                user["email"].is_null(),
                "masked field 'email' must be null for an anonymous caller, got: {}",
                user["email"]
            );
            assert!(!user["id"].is_null(), "unmasked field 'id' should still have a real value");
        }
    }

    /// #743 must not over-reach: fields with no `requires_scope` stay readable
    /// anonymously.
    #[tokio::test]
    async fn test_public_fields_still_served_to_anonymous_request() {
        let schema = schema_with_rbac_fields();
        let adapter = Arc::new(MockAdapter::new(mock_user_results()));
        let config = RuntimeConfig::default();
        let executor = Executor::with_config(schema, adapter, config);

        let result = executor.execute("{ users { id name } }", None).await;

        assert!(
            result.is_ok(),
            "unprotected fields must remain publicly readable: {:?}",
            result.err()
        );
    }

    /// C16+C17: Public fields always accessible
    #[tokio::test]
    async fn test_public_fields_always_accessible() {
        let schema = schema_with_rbac_fields();
        let adapter = Arc::new(MockAdapter::new(mock_user_results()));
        let config = RuntimeConfig::default();
        let executor = Executor::with_config(schema, adapter, config);

        let ctx = viewer_context();
        let result = executor
            .execute_with_security(
                "{ users { id name } }",
                None,
                &crate::security::AdmittedCaller::for_test(ctx.clone()),
            )
            .await;

        assert!(result.is_ok(), "public fields should always be accessible: {:?}", result.err());
    }
}

// ── mod executor_paths: H4 — requires_role anti-enumeration tests ─────────

mod executor_paths {
    use super::*;

    /// H4: `requires_role` returns "not found" (anti-enumeration), not "forbidden"
    #[tokio::test]
    async fn test_requires_role_returns_not_found_not_forbidden() {
        let mut schema = test_schema();
        schema.queries[0].requires_role = Some("admin".to_string());
        let adapter = Arc::new(MockAdapter::new(mock_user_results()));
        let executor = Executor::new(schema, adapter);

        // No security context at all → should say "not found"
        let result = executor.execute("{ users { id } }", None).await;
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("not found in schema"),
            "requires_role should produce 'not found', not 'forbidden', got: {err}"
        );
        assert!(
            !err.contains("forbidden") && !err.contains("Forbidden"),
            "must not reveal the query exists behind a role gate, got: {err}"
        );
    }

    /// H4: `requires_role` with wrong role still returns "not found"
    #[tokio::test]
    async fn test_requires_role_wrong_role_returns_not_found() {
        let mut schema = test_schema();
        schema.queries[0].requires_role = Some("admin".to_string());
        let adapter = Arc::new(MockAdapter::new(mock_user_results()));
        let executor = Executor::new(schema, adapter);

        let ctx = SecurityContext {
            user_id:          "user-42".into(),
            roles:            vec!["viewer".to_string()],
            tenant_id:        None,
            scopes:           vec![],
            attributes:       HashMap::default(),
            request_id:       "req-001".to_string(),
            ip_address:       None,
            expires_at:       fraiseql_time::Timestamp::now()
                + fraiseql_time::jiff::SignedDuration::from_hours(1),
            authenticated_at: fraiseql_time::Timestamp::now(),
            issuer:           None,
            audience:         None,
            email:            None,
            display_name:     None,
        };
        let result = executor
            .execute_with_security(
                "{ users { id } }",
                None,
                &crate::security::AdmittedCaller::for_test(ctx.clone()),
            )
            .await;
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("not found in schema"),
            "wrong role should produce 'not found', got: {err}"
        );
    }

    /// H4: `requires_role` with correct role succeeds
    #[tokio::test]
    async fn test_requires_role_correct_role_succeeds() {
        let mut schema = test_schema();
        schema.queries[0].requires_role = Some("admin".to_string());
        let adapter = Arc::new(MockAdapter::new(mock_user_results()));
        let executor = Executor::new(schema, adapter);

        let ctx = SecurityContext {
            user_id:          "admin-1".into(),
            roles:            vec!["admin".to_string()],
            tenant_id:        None,
            scopes:           vec![],
            attributes:       HashMap::default(),
            request_id:       "req-002".to_string(),
            ip_address:       None,
            expires_at:       fraiseql_time::Timestamp::now()
                + fraiseql_time::jiff::SignedDuration::from_hours(1),
            authenticated_at: fraiseql_time::Timestamp::now(),
            issuer:           None,
            audience:         None,
            email:            None,
            display_name:     None,
        };
        let result = executor
            .execute_with_security(
                "{ users { id } }",
                None,
                &crate::security::AdmittedCaller::for_test(ctx.clone()),
            )
            .await;
        assert!(result.is_ok(), "correct role should succeed: {:?}", result.err());
    }
}

// ── mod parse_cache: AST cache behaviour ─────────────────────────────────

mod parse_cache {
    use super::*;

    #[tokio::test]
    async fn test_cache_empty_before_first_execute() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(mock_user_results()));
        let executor = Executor::new(schema, adapter);

        assert_eq!(executor.parse_cache_entry_count(), 0, "cache must be empty before any call");
    }

    #[tokio::test]
    async fn test_cache_populated_after_first_execute() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(mock_user_results()));
        let executor = Executor::new(schema, adapter);

        executor.execute("{ users { id name } }", None).await.unwrap();

        // moka may apply a brief maintenance delay; run_pending_tasks() drains it.
        executor.ctx.parse_cache.run_pending_tasks();
        assert_eq!(
            executor.parse_cache_entry_count(),
            1,
            "one distinct query must produce exactly one cache entry"
        );
    }

    #[tokio::test]
    async fn test_cache_no_double_insert_for_repeated_query() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(mock_user_results()));
        let executor = Executor::new(schema, adapter);

        let query = "{ users { id name } }";
        executor.execute(query, None).await.unwrap();
        executor.execute(query, None).await.unwrap();
        executor.execute(query, None).await.unwrap();

        executor.ctx.parse_cache.run_pending_tasks();
        assert_eq!(
            executor.parse_cache_entry_count(),
            1,
            "repeating the same query must not grow the cache beyond 1 entry"
        );
    }

    #[tokio::test]
    async fn test_cache_separate_entries_for_distinct_queries() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(mock_user_results()));
        let executor = Executor::new(schema, adapter);

        executor.execute("{ users { id name } }", None).await.unwrap();
        executor.execute("{ users { id } }", None).await.unwrap();

        executor.ctx.parse_cache.run_pending_tasks();
        assert_eq!(
            executor.parse_cache_entry_count(),
            2,
            "two distinct query strings must produce two cache entries"
        );
    }

    /// GATE-1, classification and matching each read the document; on any
    /// transport, executing it parses it once (#1562).
    #[tokio::test]
    async fn executing_a_document_parses_it_once() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(mock_user_results()));
        let executor = Executor::new(schema, adapter);

        let before = crate::graphql::document_parses_on_this_thread();
        let response = executor.execute("{ users { id name } }", None).await.unwrap();
        let parses = crate::graphql::document_parses_on_this_thread() - before;
        assert!(response["data"]["users"].is_array(), "the query executes: {response}");
        assert_eq!(parses, 1, "one execution, one parse");
    }

    /// A read-heavy API sends the same few documents: the executor keeps each one it
    /// parsed, so a later request for the same source is not parsed again, nor are the
    /// single-root documents a multi-root one is split into.
    #[tokio::test]
    async fn a_repeated_document_is_parsed_once_per_executor() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(mock_user_results()));
        let executor = Executor::new(schema, adapter);

        let before = crate::graphql::document_parses_on_this_thread();
        for _ in 0..3 {
            let response = executor.execute("{ users { id name } }", None).await.unwrap();
            assert!(response["data"]["users"].is_array(), "the query executes: {response}");
        }
        let multi = "{ a: users { id } b: users { name } }";
        let first = executor.execute(multi, None).await.unwrap();
        let after_first = crate::graphql::document_parses_on_this_thread() - before;
        let again = executor.execute(multi, None).await.unwrap();
        let parses = crate::graphql::document_parses_on_this_thread() - before;
        assert_eq!(first, again, "a kept document answers as a fresh parse does");
        assert_eq!(
            after_first, 4,
            "one parse of the repeated document, one of the multi-root one and of each root"
        );
        assert_eq!(parses, after_first, "three requests and a repeat: no parse after the first");
    }

    /// The checks a document passes or fails on its own (§ 5.3.1, § 5.3.3, § 5.4.1 and the
    /// argument literals) answer the same for every request that sends it, so a repeated
    /// document runs them once (#1779).
    #[tokio::test]
    async fn a_repeated_document_runs_its_document_checks_once() {
        let adapter = Arc::new(MockAdapter::new(mock_user_results()));
        let executor = Executor::new(test_schema(), adapter);

        let before = crate::runtime::document_checks_on_this_thread();
        for _ in 0..3 {
            let response = executor.execute("{ users { id name } }", None).await.unwrap();
            assert!(response["data"]["users"].is_array(), "the query executes: {response}");
        }
        let checks = crate::runtime::document_checks_on_this_thread() - before;
        assert_eq!(checks, 1, "three requests for one document: checked on the first only");
    }

    /// A reload builds the executor afresh, so a document a warm executor passed under
    /// one schema is checked again under the next: an argument the new schema no longer
    /// accepts is refused, not answered from the old schema's verdict (#1779).
    #[tokio::test]
    async fn a_reload_checks_a_warm_document_against_the_new_schema() {
        let adapter = Arc::new(MockAdapter::new(mock_user_results()));
        let executor = Executor::new(test_schema(), adapter);
        let document = "{ users(limit: 2) { id } }";
        executor.execute(document, None).await.unwrap();

        let mut without_limit = test_schema();
        without_limit.queries[0].auto_params = AutoParams::none();
        let reloaded = executor.rebuild_with(without_limit, RuntimeConfig::default());
        let refused = reloaded.execute(document, None).await;
        assert!(
            matches!(&refused, Err(FraiseQLError::Validation { message, .. }) if message.contains("limit")),
            "the old schema's verdict answered for the new one: {refused:?}"
        );
    }

    /// A refusal is not kept: a document that fails a document check is refused on
    /// every request, not answered from a verdict the first one left behind.
    #[tokio::test]
    async fn a_repeated_document_that_fails_its_document_checks_is_refused_each_time() {
        let adapter = Arc::new(MockAdapter::new(mock_user_results()));
        let executor = Executor::new(test_schema(), adapter);

        for attempt in 0..2 {
            let refused = executor.execute("{ users(bogus: 1) { id } }", None).await;
            assert!(
                matches!(&refused, Err(FraiseQLError::Validation { message, .. }) if message.contains("bogus")),
                "attempt {attempt}: {refused:?}"
            );
        }
    }

    /// The cache key is a 64-bit hash, so two documents can share one. An entry
    /// planted under a document's key, but computed for a different document, must
    /// not answer for it: the request is classified afresh (#1562).
    #[tokio::test]
    async fn an_entry_answers_only_for_the_document_it_was_computed_from() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(mock_user_results()));
        let executor = Executor::new(schema, adapter);

        let query = "{ users { id name } }";
        let other = "{ __typename }";
        let planted = super::super::support::classify::CachedClassification::new(
            other,
            None,
            None,
            executor.classify_query_with_parse(other, None).unwrap(),
        );
        executor
            .ctx
            .parse_cache
            .insert(super::super::execution::parse_cache_key(query, None, None), Arc::new(planted));

        let response = executor.execute(query, None).await.unwrap();
        assert!(
            response["data"]["users"].is_array(),
            "the request is answered for its own document, not the colliding entry's: {response}"
        );
    }

    /// The same, for one document and two of its operations: the entry for one
    /// operation does not answer for the other.
    #[tokio::test]
    async fn an_entry_answers_only_for_the_operation_it_was_computed_for() {
        let schema = test_schema();
        let adapter = Arc::new(MockAdapter::new(mock_user_results()));
        let executor = Executor::new(schema, adapter);

        let document = "query A { users { id name } } query B { __typename }";
        let planted = super::super::support::classify::CachedClassification::new(
            document,
            Some("B"),
            None,
            executor.classify_query_with_parse(document, Some("B")).unwrap(),
        );
        executor.ctx.parse_cache.insert(
            super::super::execution::parse_cache_key(document, Some("A"), None),
            Arc::new(planted),
        );

        let response = executor.execute_operation(document, None, Some("A")).await.unwrap();
        assert!(
            response["data"]["users"].is_array(),
            "operation A is answered, not the entry computed for B: {response}"
        );
    }

    /// The same, for one document and two caller views: the entry computed for the whole
    /// schema does not answer for a caller who sees less of it.
    #[tokio::test]
    async fn an_entry_answers_only_for_the_view_it_was_computed_in() {
        let mut schema = test_schema();
        schema.types.push(crate::schema::TypeDefinition::new("User", "v_user"));
        let mut secret = crate::schema::TypeDefinition::new("Secret", "v_secret");
        secret.requires_role = Some("auditor".to_string());
        schema.types.push(secret);
        declare_node_types(&mut schema, &["User", "Secret"]);
        let executor = Executor::new(schema, Arc::new(MockAdapter::new(vec![])));

        let document = r#"{ node(id: "VXNlcjoxMjM=") { id ... on Secret { id } } }"#;
        let (view, _) = executor
            .ctx
            .introspection
            .keyed_caller_schema(&executor.ctx.schema, None)
            .expect("an anonymous caller does not see `Secret`");
        let planted = super::super::support::classify::CachedClassification::new(
            document,
            None,
            None,
            executor.classify_query_with_parse(document, None).unwrap(),
        );
        executor.ctx.parse_cache.insert(
            super::super::execution::parse_cache_key(document, None, Some(&view)),
            Arc::new(planted),
        );

        let refused = executor.execute(document, None).await.map_err(|e| e.to_string());
        assert!(
            refused.as_ref().is_err_and(|e| e.contains("Unknown type `Secret`")),
            "the anonymous caller is answered in its own view: {refused:?}"
        );
    }
}

// ── mod field_authz: #423 dynamic field-level authorization ──────────────

mod field_authz {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use super::*;
    use crate::{
        cache::{CacheConfig, CachedDatabaseAdapter, QueryResultCache},
        error::{FraiseQLError, Result as FqlResult},
        security::{FieldAuthorizer, FieldAuthzDecision, FieldAuthzRequest},
    };

    // ---- reference authorizers --------------------------------------------

    struct AllowAll;
    impl FieldAuthorizer for AllowAll {
        fn authorize_field(&self, _req: &FieldAuthzRequest<'_>) -> FqlResult<FieldAuthzDecision> {
            Ok(FieldAuthzDecision::Allow)
        }
    }

    struct DenyReject;
    impl FieldAuthorizer for DenyReject {
        fn authorize_field(&self, _req: &FieldAuthzRequest<'_>) -> FqlResult<FieldAuthzDecision> {
            Ok(FieldAuthzDecision::Deny {
                code:    "nope".into(),
                on_deny: FieldDenyPolicy::Reject,
            })
        }
    }

    struct Raising;
    impl FieldAuthorizer for Raising {
        fn authorize_field(&self, _req: &FieldAuthzRequest<'_>) -> FqlResult<FieldAuthzDecision> {
            Err(FraiseQLError::Validation {
                message: "policy backend down".into(),
                path:    None,
            })
        }
    }

    struct OwnerOnly;
    impl FieldAuthorizer for OwnerOnly {
        fn authorize_field(&self, req: &FieldAuthzRequest<'_>) -> FqlResult<FieldAuthzDecision> {
            let owner = req.parent.and_then(|p| p.get("owner_id")).and_then(|v| v.as_str());
            if owner == Some(req.principal.user_id.as_str()) {
                Ok(FieldAuthzDecision::Allow)
            } else {
                Ok(FieldAuthzDecision::Deny {
                    code:    "not_owner".into(),
                    on_deny: FieldDenyPolicy::Mask,
                })
            }
        }
    }

    /// Panics if consulted — proves the authorizer is NOT called when nothing is gated.
    struct PanicIfCalled;
    impl FieldAuthorizer for PanicIfCalled {
        fn authorize_field(&self, _req: &FieldAuthzRequest<'_>) -> FqlResult<FieldAuthzDecision> {
            panic!("field authorizer must not be consulted here");
        }
    }

    /// First call → Allow, every later call → Deny(Mask). Proves a cached row set is
    /// re-authorized on every read (D5b): a stale `Allow` is never replayed.
    struct FlipAuthorizer {
        calls: AtomicUsize,
    }
    impl FieldAuthorizer for FlipAuthorizer {
        fn authorize_field(&self, _req: &FieldAuthzRequest<'_>) -> FqlResult<FieldAuthzDecision> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(FieldAuthzDecision::Allow)
            } else {
                Ok(FieldAuthzDecision::Deny {
                    code:    "later".into(),
                    on_deny: FieldDenyPolicy::Mask,
                })
            }
        }
    }

    // ---- schema / fixtures ------------------------------------------------

    fn users_query() -> QueryDefinition {
        QueryDefinition {
            function: None,

            requires_actor:      Vec::new(),
            returns_count:       false,
            name:                "users".to_string(),
            return_type:         "User".to_string(),
            returns_list:        true,
            nullable:            false,
            arguments:           Vec::new(),
            sql_source:          Some("v_user".to_string()),
            sql_source_kind:     crate::schema::SourceKind::Relation,
            description:         None,
            auto_params:         AutoParams::default(),
            deprecation:         None,
            jsonb_column:        "data".to_string(),
            relay:               false,
            relay_cursor_column: None,
            relay_cursor_type:   CursorType::default(),
            inject_params:       IndexMap::default(),
            read_routing:        crate::backend::types::ReadRouting::default(),
            cache_ttl_seconds:   None,
            additional_views:    vec![],
            requires_role:       None,
            expose:              crate::schema::OperationAudience::Public,
            rest_path:           None,
            rest_method:         None,
            rest_stream:         false,
            native_columns:      std::collections::BTreeMap::new(),
            pagination_order:    None,
            where_bound:         Vec::new(),
        }
    }

    /// `User` type with a policy-gated `email` field. `email_scope` layers a static
    /// `requires_scope` (with the given deny policy) on top for AND-composition tests.
    fn gated_schema(email_scope: Option<(&str, FieldDenyPolicy)>) -> CompiledSchema {
        let mut schema = CompiledSchema::new();
        schema.queries.push(users_query());

        let mut email = FieldDefinition::nullable("email", FieldType::String).with_authorize(true);
        if let Some((scope, on_deny)) = email_scope {
            email = email.with_requires_scope(scope).with_on_deny(on_deny);
        }

        let mut user_type = TypeDefinition::new("User", "v_user");
        user_type.fields = vec![
            FieldDefinition::new("id", FieldType::Int),
            FieldDefinition::nullable("name", FieldType::String),
            email,
            FieldDefinition::nullable("owner_id", FieldType::String),
        ];

        schema.security = Some(SecurityConfig {
            role_definitions: vec![RoleDefinition {
                name:        "viewer".into(),
                description: None,
                scopes:      vec!["read:User".into()],
            }],
            default_role: None,
            multi_tenant: false,
            rls: crate::schema::RlsConfig::default(),
            tenancy: TenancyConfig::default(),
            cost_budget: None,
            ..Default::default()
        });

        schema.types.push(user_type);
        schema
    }

    fn ctx(user_id: &str) -> SecurityContext {
        SecurityContext {
            user_id:          user_id.into(),
            roles:            vec!["viewer".to_string()],
            tenant_id:        None,
            scopes:           vec!["read:User".to_string()],
            attributes:       HashMap::default(),
            request_id:       "req-authz".to_string(),
            ip_address:       None,
            expires_at:       fraiseql_time::Timestamp::now()
                + fraiseql_time::jiff::SignedDuration::from_hours(1),
            authenticated_at: fraiseql_time::Timestamp::now(),
            issuer:           None,
            audience:         None,
            email:            None,
            display_name:     None,
        }
    }

    fn rows() -> Vec<JsonbValue> {
        vec![
            JsonbValue::new(serde_json::json!({
                "id": 1, "name": "Alice", "email": "alice@x.com", "owner_id": "user-1"
            })),
            JsonbValue::new(serde_json::json!({
                "id": 2, "name": "Bob", "email": "bob@x.com", "owner_id": "user-2"
            })),
        ]
    }

    // ---- tests ------------------------------------------------------------

    // HONESTY-1: a raising policy fails the whole query closed (503, #1374); the value is
    // never served.
    #[tokio::test]
    async fn raising_policy_denies_query() {
        let executor = Executor::with_config(
            gated_schema(None),
            Arc::new(MockAdapter::new(rows())),
            RuntimeConfig::default().with_field_authorizer(Arc::new(Raising)),
        );
        let result = executor
            .execute_with_security(
                "{ users { id email } }",
                None,
                &crate::security::AdmittedCaller::for_test((ctx("user-1")).clone()),
            )
            .await;
        let err = result.expect_err("raising policy must fail closed");
        assert!(
            matches!(err, FraiseQLError::ServiceUnavailable { .. }),
            "a policy outage is 503, not a refusal (#1374): {err:?}"
        );
        let msg = format!("{err}");
        assert!(!msg.contains("alice@x.com"), "must never leak the field value: {msg}");
    }

    /// Records the arguments each consultation is handed.
    #[derive(Default)]
    struct RecordsArguments {
        seen: std::sync::Mutex<Vec<Option<serde_json::Value>>>,
    }
    impl FieldAuthorizer for RecordsArguments {
        fn authorize_field(&self, req: &FieldAuthzRequest<'_>) -> FqlResult<FieldAuthzDecision> {
            self.seen.lock().unwrap().push(req.arguments.cloned());
            Ok(FieldAuthzDecision::Allow)
        }
    }

    // A gated field's own argument, written `$level`, reaches the policy as the request's
    // variable: it is read through the request's variables, not the root field's arguments.
    #[tokio::test]
    async fn a_gated_fields_variable_argument_reaches_the_policy_as_its_value() {
        let authorizer = Arc::new(RecordsArguments::default());
        let executor = Executor::with_config(
            gated_schema(None),
            Arc::new(MockAdapter::new(rows())),
            RuntimeConfig::default().with_field_authorizer(Arc::clone(&authorizer) as _),
        );
        executor
            .execute_with_security(
                "query($level: String) { users { id email(mask: $level) } }",
                Some(&serde_json::json!({"level": "full"})),
                &crate::security::AdmittedCaller::for_test((ctx("user-1")).clone()),
            )
            .await
            .expect("an allowed read is served");
        let seen = authorizer.seen.lock().unwrap().clone();
        assert!(!seen.is_empty(), "the gated field was adjudicated");
        for arguments in seen {
            assert_eq!(arguments, Some(serde_json::json!({"mask": "full"})));
        }
    }

    // HONESTY-2: an explicit Deny{Reject} is a 403 and names the field.
    #[tokio::test]
    async fn deny_reject_returns_authorization() {
        let executor = Executor::with_config(
            gated_schema(None),
            Arc::new(MockAdapter::new(rows())),
            RuntimeConfig::default().with_field_authorizer(Arc::new(DenyReject)),
        );
        let result = executor
            .execute_with_security(
                "{ users { id email } }",
                None,
                &crate::security::AdmittedCaller::for_test((ctx("user-1")).clone()),
            )
            .await;
        assert!(result.is_err());
        let msg = format!("{}", result.unwrap_err());
        assert!(msg.contains("email"), "error should name the denied field: {msg}");
    }

    // NO-AUTHZ-CONFIGURED: a gated field selected with no authorizer configured → fail closed.
    #[tokio::test]
    async fn gated_field_without_authorizer_fails_closed() {
        let executor = Executor::with_config(
            gated_schema(None),
            Arc::new(MockAdapter::new(rows())),
            RuntimeConfig::default(), // no field_authorizer
        );
        let result = executor
            .execute_with_security(
                "{ users { id email } }",
                None,
                &crate::security::AdmittedCaller::for_test((ctx("user-1")).clone()),
            )
            .await;
        assert!(result.is_err(), "gated field with no authorizer must fail closed");
    }

    // OWNER: Deny{Mask} unless parent.owner_id == principal → per-row masking; proves the
    // `parent` carries the *unselected* owner_id (full-row fetch, D3).
    #[tokio::test]
    async fn owner_only_masks_non_owner_rows() {
        let executor = Executor::with_config(
            gated_schema(None),
            Arc::new(MockAdapter::new(rows())),
            RuntimeConfig::default().with_field_authorizer(Arc::new(OwnerOnly)),
        );
        let result = executor
            .execute_with_security(
                "{ users { id email } }",
                None,
                &crate::security::AdmittedCaller::for_test((ctx("user-1")).clone()),
            )
            .await
            .unwrap();
        let users = result["data"]["users"].as_array().unwrap();
        assert_eq!(users[0]["email"], "alice@x.com", "owner row keeps the field");
        assert!(users[1]["email"].is_null(), "non-owner row is masked: {}", users[1]);
    }

    // PASSTHROUGH: no gated field selected → authorizer never consulted, normal response.
    #[tokio::test]
    async fn no_gated_field_selected_skips_authorizer() {
        let executor = Executor::with_config(
            gated_schema(None),
            Arc::new(MockAdapter::new(rows())),
            RuntimeConfig::default().with_field_authorizer(Arc::new(PanicIfCalled)),
        );
        let result = executor
            .execute_with_security(
                "{ users { id name } }",
                None,
                &crate::security::AdmittedCaller::for_test((ctx("user-1")).clone()),
            )
            .await
            .unwrap();
        let users = result["data"]["users"].as_array().unwrap();
        assert_eq!(users[0]["name"], "Alice");
        assert!(users[0].get("email").is_none(), "email not selected → absent");
    }

    // AND-1: static requires_scope Reject fires before the dynamic authorizer.
    #[tokio::test]
    async fn static_reject_precedes_dynamic_allow() {
        let executor = Executor::with_config(
            gated_schema(Some(("admin:*", FieldDenyPolicy::Reject))),
            Arc::new(MockAdapter::new(rows())),
            RuntimeConfig::default().with_field_authorizer(Arc::new(AllowAll)),
        );
        // viewer lacks admin:* → static Reject → 403, even though the dynamic policy allows.
        let result = executor
            .execute_with_security(
                "{ users { id email } }",
                None,
                &crate::security::AdmittedCaller::for_test((ctx("user-1")).clone()),
            )
            .await;
        assert!(result.is_err(), "static reject must win over a dynamic Allow");
    }

    // AND-2: static Mask already nulled the field → dynamic authorizer is not consulted.
    #[tokio::test]
    async fn static_mask_skips_dynamic_authorizer() {
        let executor = Executor::with_config(
            gated_schema(Some(("read:User.email", FieldDenyPolicy::Mask))),
            Arc::new(MockAdapter::new(rows())),
            // PanicIfCalled would blow up if the dynamic pass ran on the masked field.
            RuntimeConfig::default().with_field_authorizer(Arc::new(PanicIfCalled)),
        );
        let result = executor
            .execute_with_security(
                "{ users { id email } }",
                None,
                &crate::security::AdmittedCaller::for_test((ctx("user-1")).clone()),
            )
            .await
            .unwrap();
        let users = result["data"]["users"].as_array().unwrap();
        assert!(users[0]["email"].is_null(), "statically-masked field stays null");
    }

    // CACHE (D5b): the cache holds rows, never authorized responses. A field policy that
    // flips Allow→Deny between calls is honoured on the second call even though its rows
    // are served from a warm cache.
    #[tokio::test]
    async fn a_warm_row_cache_does_not_replay_a_field_allow() {
        let adapter = Arc::new(CachedDatabaseAdapter::new(
            MockAdapter::new(rows()),
            QueryResultCache::new(CacheConfig::enabled()),
            "1".into(),
        ));
        let executor = Executor::with_config(
            gated_schema(None),
            Arc::clone(&adapter),
            RuntimeConfig::default().with_field_authorizer(Arc::new(FlipAuthorizer {
                calls: AtomicUsize::new(0),
            })),
        );

        let q = "{ users { id email } }";
        let first = executor
            .execute_with_security(
                q,
                None,
                &crate::security::AdmittedCaller::for_test((ctx("user-1")).clone()),
            )
            .await
            .unwrap();
        let second = executor
            .execute_with_security(
                q,
                None,
                &crate::security::AdmittedCaller::for_test((ctx("user-1")).clone()),
            )
            .await
            .unwrap();

        assert_eq!(
            adapter.cache().metrics().unwrap().hits,
            1,
            "precondition: the second read must be served from the warm cache"
        );
        // First call → Allow (email present); second → Deny(Mask) (email null), on
        // the same cached rows.
        assert_eq!(first["data"]["users"][0]["email"], "alice@x.com");
        assert!(
            second["data"]["users"][0]["email"].is_null(),
            "a stale cached Allow must not be replayed for a gated query"
        );
    }

    // PATH COVERAGE (#423): the unauthenticated query path has no principal, so a
    // gated field cannot be authorized — it fails closed even with a permissive
    // authorizer configured.
    #[tokio::test]
    async fn anonymous_query_with_gated_field_fails_closed() {
        let executor = Executor::with_config(
            gated_schema(None),
            Arc::new(MockAdapter::new(rows())),
            RuntimeConfig::default().with_field_authorizer(Arc::new(AllowAll)),
        );
        let res = executor.execute("{ users { id email } }", None).await;
        assert!(res.is_err(), "unauthenticated query selecting a gated field must fail closed");
    }

    // PATH COVERAGE (#423): the Relay `node` lookup has no SecurityContext and emits
    // the entity blob directly — a gated resolved type fails closed.
    #[tokio::test]
    async fn node_query_with_gated_type_fails_closed() {
        let mut schema = gated_schema(None);
        declare_node_types(&mut schema, &["User"]);
        let executor = Executor::with_config(
            schema,
            Arc::new(MockAdapter::new(rows())),
            RuntimeConfig::default().with_field_authorizer(Arc::new(AllowAll)),
        );
        // node(id: base64("User:123")) → resolved type "User" has a gated field.
        let res = executor
            .execute(r#"{ node(id: "VXNlcjoxMjM=") { ... on User { email } } }"#, None)
            .await;
        assert!(
            matches!(&res, Err(FraiseQLError::Authorization { message, .. }) if message.contains("policy-gated")),
            "node lookup of a gated type must fail closed: {res:?}"
        );
    }

    // The schema-level gated-field helpers used by the default-deny guards.
    #[test]
    fn schema_gated_field_helpers() {
        let gated = gated_schema(None);
        assert!(gated.type_has_gated_field("User"));
        assert!(!gated.type_has_gated_field("Unknown"));
        assert!(gated.has_any_authorize_field());

        // A schema with no policy-gated fields.
        assert!(!test_schema().has_any_authorize_field());
    }
}

// ── mod operation_authz: #422 operation-level authorization ──────────────

mod operation_authz {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::{
        cache::{CacheConfig, CachedDatabaseAdapter, QueryResultCache},
        error::{FraiseQLError, Result as FqlResult},
        schema::{MutationDefinition, MutationOperation},
        security::{Authorizer, AuthzDecision, AuthzRequest},
    };

    // ---- reference authorizers --------------------------------------------

    struct AllowAll;
    impl Authorizer for AllowAll {
        fn authorize(&self, _req: &AuthzRequest<'_>) -> FqlResult<AuthzDecision> {
            Ok(AuthzDecision::Allow)
        }
    }

    struct DenyAll;
    impl Authorizer for DenyAll {
        fn authorize(&self, _req: &AuthzRequest<'_>) -> FqlResult<AuthzDecision> {
            Ok(AuthzDecision::Deny {
                reason: "nope".into(),
            })
        }
    }

    struct Raising;
    impl Authorizer for Raising {
        fn authorize(&self, _req: &AuthzRequest<'_>) -> FqlResult<AuthzDecision> {
            Err(FraiseQLError::Validation {
                message: "policy backend down".into(),
                path:    None,
            })
        }
    }

    /// Denies one named operation, allows all others.
    struct DenyNamed(&'static str);
    impl Authorizer for DenyNamed {
        fn authorize(&self, req: &AuthzRequest<'_>) -> FqlResult<AuthzDecision> {
            if req.name == self.0 {
                Ok(AuthzDecision::Deny {
                    reason: "named-deny".into(),
                })
            } else {
                Ok(AuthzDecision::Allow)
            }
        }
    }

    /// Allows only authenticated requests; denies anonymous (`principal == None`).
    struct RequireAuthenticated;
    impl Authorizer for RequireAuthenticated {
        fn authorize(&self, req: &AuthzRequest<'_>) -> FqlResult<AuthzDecision> {
            if req.principal.is_some() {
                Ok(AuthzDecision::Allow)
            } else {
                Ok(AuthzDecision::Deny {
                    reason: "auth required".into(),
                })
            }
        }
    }

    /// First call → Allow, every later call → Deny. Proves the gate runs BEFORE the
    /// result cache: a stale `Allow` is never replayed for a now-denied operation.
    struct Flip {
        calls: AtomicUsize,
    }
    impl Authorizer for Flip {
        fn authorize(&self, _req: &AuthzRequest<'_>) -> FqlResult<AuthzDecision> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(AuthzDecision::Allow)
            } else {
                Ok(AuthzDecision::Deny {
                    reason: "later".into(),
                })
            }
        }
    }

    /// Panics if consulted — proves the gate is a no-op when no authorizer is set.
    struct PanicIfCalled;
    impl Authorizer for PanicIfCalled {
        fn authorize(&self, _req: &AuthzRequest<'_>) -> FqlResult<AuthzDecision> {
            panic!("authorizer must not be consulted");
        }
    }

    // ---- fixtures ---------------------------------------------------------

    fn ctx(user_id: &str) -> SecurityContext {
        SecurityContext {
            user_id:          user_id.into(),
            roles:            vec![],
            tenant_id:        None,
            scopes:           vec![],
            attributes:       HashMap::default(),
            request_id:       "req-op-authz".to_string(),
            ip_address:       None,
            expires_at:       fraiseql_time::Timestamp::now()
                + fraiseql_time::jiff::SignedDuration::from_hours(1),
            authenticated_at: fraiseql_time::Timestamp::now(),
            issuer:           None,
            audience:         None,
            email:            None,
            display_name:     None,
        }
    }

    fn admin_ctx(user_id: &str) -> SecurityContext {
        let mut c = ctx(user_id);
        c.roles = vec!["admin".to_string()];
        c
    }

    /// A `users` query gated by `requires_role = "admin"`.
    fn schema_requires_admin() -> CompiledSchema {
        let mut schema = test_schema();
        schema.queries[0].requires_role = Some("admin".to_string());
        schema
    }

    /// A schema with a `createUser` insert mutation.
    fn schema_with_mutation() -> CompiledSchema {
        let mut schema = CompiledSchema::new();
        let mut def = MutationDefinition::new("createUser", "User");
        def.sql_source = Some("fn_create_user".to_string());
        def.operation = MutationOperation::Insert {
            table: "users".to_string(),
        };
        schema.mutations.push(def);
        schema
    }

    fn is_authz(err: &FraiseQLError) -> bool {
        matches!(err, FraiseQLError::Authorization { .. })
    }

    // ---- authenticated query path -----------------------------------------

    // HONESTY: a Deny on the authenticated path → 403; the data is never served.
    #[tokio::test]
    async fn authenticated_deny_returns_403() {
        let executor = Executor::with_config(
            test_schema(),
            Arc::new(MockAdapter::new(mock_user_results())),
            RuntimeConfig::default().with_authorizer(Arc::new(DenyAll)),
        );
        let err = executor
            .execute_with_security(
                "{ users { id name } }",
                None,
                &crate::security::AdmittedCaller::for_test((ctx("u1")).clone()),
            )
            .await
            .unwrap_err();
        assert!(is_authz(&err), "deny must map to Authorization/403: {err:?}");
        assert!(!format!("{err}").contains("Alice"), "must not leak data");
    }

    // HONESTY: a raising authorizer fails closed → 503 (#1374): an outage is not a
    // refusal. The policy error is not leaked.
    #[tokio::test]
    async fn authenticated_raise_fails_closed() {
        let executor = Executor::with_config(
            test_schema(),
            Arc::new(MockAdapter::new(mock_user_results())),
            RuntimeConfig::default().with_authorizer(Arc::new(Raising)),
        );
        let err = executor
            .execute_with_security(
                "{ users { id name } }",
                None,
                &crate::security::AdmittedCaller::for_test((ctx("u1")).clone()),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, FraiseQLError::ServiceUnavailable { .. }),
            "raise must fail closed as ServiceUnavailable/503: {err:?}"
        );
        assert!(!format!("{err}").contains("backend down"), "policy error must not leak");
    }

    // ALLOW passes through to a normal response.
    #[tokio::test]
    async fn authenticated_allow_passes() {
        let executor = Executor::with_config(
            test_schema(),
            Arc::new(MockAdapter::new(mock_user_results())),
            RuntimeConfig::default().with_authorizer(Arc::new(AllowAll)),
        );
        let result = executor
            .execute_with_security(
                "{ users { id name } }",
                None,
                &crate::security::AdmittedCaller::for_test((ctx("u1")).clone()),
            )
            .await
            .unwrap();
        assert_eq!(result["data"]["users"][0]["name"], "Alice");
    }

    // ---- anonymous query path ---------------------------------------------

    #[tokio::test]
    async fn anonymous_deny_returns_403() {
        let executor = Executor::with_config(
            test_schema(),
            Arc::new(MockAdapter::new(mock_user_results())),
            RuntimeConfig::default().with_authorizer(Arc::new(DenyAll)),
        );
        let err = executor.execute("{ users { id name } }", None).await.unwrap_err();
        assert!(is_authz(&err), "anon deny must map to Authorization/403: {err:?}");
    }

    // The anon path passes `principal = None`; the authenticated path passes `Some`.
    #[tokio::test]
    async fn anonymous_principal_is_none_authenticated_is_some() {
        let executor = Executor::with_config(
            test_schema(),
            Arc::new(MockAdapter::new(mock_user_results())),
            RuntimeConfig::default().with_authorizer(Arc::new(RequireAuthenticated)),
        );
        // Anonymous → principal None → denied.
        assert!(executor.execute("{ users { id name } }", None).await.is_err());
        // Authenticated → principal Some → allowed.
        assert!(
            executor
                .execute_with_security(
                    "{ users { id name } }",
                    None,
                    &crate::security::AdmittedCaller::for_test((ctx("u1")).clone())
                )
                .await
                .is_ok()
        );
    }

    // ---- multi-root --------------------------------------------------------

    // Deny on ANY root denies the whole request, before any root is dispatched.
    #[tokio::test]
    async fn multi_root_denies_on_any_root() {
        let executor = Executor::with_config(
            test_schema(),
            Arc::new(MockAdapter::new(mock_user_results())),
            RuntimeConfig::default().with_authorizer(Arc::new(DenyNamed("secret"))),
        );
        let err = executor.execute("{ users { id name } secret { id } }", None).await.unwrap_err();
        match err {
            FraiseQLError::Authorization { resource, .. } => {
                assert_eq!(resource.as_deref(), Some("secret"), "denied root is the secret one");
            },
            other => panic!("expected Authorization, got {other:?}"),
        }
    }

    // ---- other operation kinds are gated (no bypass) -----------------------

    #[tokio::test]
    async fn introspection_is_gated() {
        let executor = Executor::with_config(
            test_schema(),
            Arc::new(MockAdapter::new(vec![])),
            RuntimeConfig::default().with_authorizer(Arc::new(DenyAll)),
        );
        assert!(executor.execute("{ __schema { queryType { name } } }", None).await.is_err());
    }

    #[tokio::test]
    async fn aggregate_is_gated() {
        let executor = Executor::with_config(
            test_schema(),
            Arc::new(MockAdapter::new(vec![])),
            RuntimeConfig::default().with_authorizer(Arc::new(DenyAll)),
        );
        // Classified as Aggregate by the `_aggregate` suffix; the gate runs before dispatch.
        assert!(executor.execute("{ users_aggregate { count } }", None).await.is_err());
    }

    #[tokio::test]
    async fn node_is_gated() {
        let mut schema = test_schema();
        schema.types.push(crate::schema::TypeDefinition::new("User", "v_user"));
        declare_node_types(&mut schema, &["User"]);
        let executor = Executor::with_config(
            schema,
            Arc::new(MockAdapter::new(vec![])),
            RuntimeConfig::default().with_authorizer(Arc::new(DenyAll)),
        );
        let res = executor
            .execute(r#"{ node(id: "VXNlcjoxMjM=") { ... on User { id } } }"#, None)
            .await;
        assert!(
            matches!(res, Err(FraiseQLError::Authorization { .. })),
            "node lookup must route through the op authorizer: {res:?}"
        );
    }

    // ---- requires_role AND-composition (enumeration-hiding preserved) ------

    // An allowing authorizer does NOT bypass `requires_role`: a principal lacking the
    // role still gets the enumeration-hiding "not found" Validation error, NOT 403.
    #[tokio::test]
    async fn allow_does_not_bypass_requires_role() {
        let executor = Executor::with_config(
            schema_requires_admin(),
            Arc::new(MockAdapter::new(mock_user_results())),
            RuntimeConfig::default().with_authorizer(Arc::new(AllowAll)),
        );
        let err = executor
            .execute_with_security(
                "{ users { id name } }",
                None,
                &crate::security::AdmittedCaller::for_test((ctx("u1")).clone()),
            ) // no admin role
            .await
            .unwrap_err();
        assert!(
            matches!(err, FraiseQLError::Validation { .. }),
            "requires_role must stay enumeration-hiding (Validation 'not found'), got {err:?}"
        );
        assert!(!is_authz(&err), "must NOT regress to Authorization (would leak existence)");
    }

    // The authorizer runs FIRST: a Deny wins even for a principal that holds the role.
    #[tokio::test]
    async fn deny_wins_over_satisfied_requires_role() {
        let executor = Executor::with_config(
            schema_requires_admin(),
            Arc::new(MockAdapter::new(mock_user_results())),
            RuntimeConfig::default().with_authorizer(Arc::new(DenyAll)),
        );
        let err = executor
            .execute_with_security(
                "{ users { id name } }",
                None,
                &crate::security::AdmittedCaller::for_test((admin_ctx("admin-1")).clone()),
            )
            .await
            .unwrap_err();
        assert!(is_authz(&err), "authorizer deny must win (403), got {err:?}");
    }

    // ---- result cache safety ----------------------------------------------

    // The gate runs before the result cache: a warm cache from an earlier Allow does
    // NOT let a later Deny through.
    #[tokio::test]
    async fn deny_not_bypassed_by_warm_result_cache() {
        let adapter = Arc::new(CachedDatabaseAdapter::new(
            MockAdapter::new(mock_user_results()),
            QueryResultCache::new(CacheConfig::enabled()),
            "1".into(),
        ));
        let executor = Executor::with_config(
            test_schema(),
            Arc::clone(&adapter),
            RuntimeConfig::default().with_authorizer(Arc::new(Flip {
                calls: AtomicUsize::new(0),
            })),
        );

        let q = "{ users { id name } }";
        // First call → Allow → executes and warms the cache.
        assert!(
            executor
                .execute_with_security(
                    q,
                    None,
                    &crate::security::AdmittedCaller::for_test((ctx("u1")).clone())
                )
                .await
                .is_ok()
        );
        adapter.cache().run_pending_tasks();
        assert_eq!(
            adapter.cache().metrics().unwrap().size,
            1,
            "precondition: the first read must warm the cache"
        );
        // Second call → Deny → 403, even though the cache holds the first read's rows.
        let err = executor
            .execute_with_security(
                q,
                None,
                &crate::security::AdmittedCaller::for_test((ctx("u1")).clone()),
            )
            .await
            .unwrap_err();
        assert!(is_authz(&err), "a warm cache must not replay an Allow past a later Deny");
        assert_eq!(
            adapter.cache().metrics().unwrap().hits,
            0,
            "the gate runs before the cache is consulted"
        );
    }

    // ---- no authorizer configured → zero-cost no-op ------------------------

    // With no authorizer configured the gate is a no-op: a `PanicIfCalled` authorizer
    // would fire if the gate ran, so its ABSENCE from the config means the query runs
    // normally. (That a configured authorizer IS consulted is proven by every deny test
    // above.)
    #[tokio::test]
    async fn no_authorizer_is_never_consulted() {
        let executor = Executor::with_config(
            test_schema(),
            Arc::new(MockAdapter::new(mock_user_results())),
            RuntimeConfig::default(),
        );
        assert!(executor.execute("{ users { id name } }", None).await.is_ok());
    }

    // A configured authorizer that panics is reached on execution (proves the gate
    // actually consults the configured authorizer rather than skipping it).
    #[tokio::test]
    #[should_panic(expected = "authorizer must not be consulted")]
    async fn configured_authorizer_is_consulted() {
        let executor = Executor::with_config(
            test_schema(),
            Arc::new(MockAdapter::new(mock_user_results())),
            RuntimeConfig::default().with_authorizer(Arc::new(PanicIfCalled)),
        );
        let _ = executor.execute("{ users { id name } }", None).await;
    }

    // ---- mutation path: gated at the universal chokepoint ------------------

    // Authenticated GraphQL mutation → execute_mutation_impl gate.
    #[tokio::test]
    async fn mutation_via_execute_with_security_deny() {
        let executor = Executor::with_config(
            schema_with_mutation(),
            Arc::new(MockAdapter::new(vec![])),
            RuntimeConfig::default().with_authorizer(Arc::new(DenyAll)),
        );
        let err = executor
            .execute_with_security(
                "mutation { createUser { id } }",
                None,
                &crate::security::AdmittedCaller::for_test((ctx("u1")).clone()),
            )
            .await
            .unwrap_err();
        assert!(is_authz(&err), "authenticated mutation deny → 403: {err:?}");
    }

    // Anonymous GraphQL mutation → execute_mutation_query → execute_mutation_impl gate.
    #[tokio::test]
    async fn mutation_via_anonymous_graphql_deny() {
        let executor = Executor::with_config(
            schema_with_mutation(),
            Arc::new(MockAdapter::new(vec![])),
            RuntimeConfig::default().with_authorizer(Arc::new(DenyAll)),
        );
        let err = executor.execute("mutation { createUser { id } }", None).await.unwrap_err();
        assert!(is_authz(&err), "anonymous GraphQL mutation deny → 403: {err:?}");
    }

    // LOAD-BEARING (delta 1): the direct `execute_mutation` API — used by the anonymous
    // REST write path — bypasses both `*_internal` chokepoints, so it MUST be gated at
    // `execute_mutation_impl`. A deny here proves the anon-REST-write bypass is closed.
    #[tokio::test]
    async fn mutation_via_direct_api_deny_closes_anon_rest_bypass() {
        let executor = Executor::with_config(
            schema_with_mutation(),
            Arc::new(MockAdapter::new(vec![])),
            RuntimeConfig::default().with_authorizer(Arc::new(DenyAll)),
        );
        let err = executor
            .execute_mutation("createUser", None, any_write_selections())
            .await
            .unwrap_err();
        assert!(
            is_authz(&err),
            "direct execute_mutation deny → 403 (anon-REST bypass closed): {err:?}"
        );
    }

    // A raising authorizer fails the mutation closed.
    #[tokio::test]
    async fn mutation_raise_fails_closed() {
        let executor = Executor::with_config(
            schema_with_mutation(),
            Arc::new(MockAdapter::new(vec![])),
            RuntimeConfig::default().with_authorizer(Arc::new(Raising)),
        );
        let err = executor
            .execute_mutation("createUser", None, any_write_selections())
            .await
            .unwrap_err();
        assert!(
            matches!(err, FraiseQLError::ServiceUnavailable { .. }),
            "raising authorizer must fail the mutation closed as unavailable: {err:?}"
        );
    }

    // ALLOW lets the mutation past the gate (it then proceeds to execution — the empty
    // mock response fails downstream, but NOT with an Authorization error).
    #[tokio::test]
    async fn mutation_allow_passes_the_gate() {
        let executor = Executor::with_config(
            schema_with_mutation(),
            Arc::new(MockAdapter::new(vec![])),
            RuntimeConfig::default().with_authorizer(Arc::new(AllowAll)),
        );
        let result = executor.execute_mutation("createUser", None, any_write_selections()).await;
        // The gate allowed it; any resulting error is downstream, not Authorization.
        if let Err(err) = result {
            assert!(!is_authz(&err), "AllowAll must not block at the authz gate: {err:?}");
        }
    }

    // An unknown mutation name keeps its "not found" Validation (enumeration-hiding):
    // the gate runs AFTER find_mutation.
    #[tokio::test]
    async fn unknown_mutation_keeps_not_found_with_authorizer() {
        let executor = Executor::with_config(
            schema_with_mutation(),
            Arc::new(MockAdapter::new(vec![])),
            RuntimeConfig::default().with_authorizer(Arc::new(DenyAll)),
        );
        let err = executor
            .execute_mutation("doesNotExist", None, any_write_selections())
            .await
            .unwrap_err();
        assert!(
            matches!(err, FraiseQLError::Validation { .. }),
            "unknown mutation must stay 'not found' (Validation), got {err:?}"
        );
    }

    // ---- REST direct-read path (execute_query_direct / count_rows) --------
    // These runner methods bypass both `*_internal` chokepoints; they carry the gate
    // themselves (delta 2) so REST GET / count / streaming / embedding are covered.

    fn users_match() -> crate::runtime::matcher::QueryMatch {
        crate::runtime::QueryMatcher::new(test_schema())
            .match_query("{ users { id name } }", None)
            .unwrap()
    }

    #[tokio::test]
    async fn rest_direct_read_deny_returns_403() {
        let executor = Executor::with_config(
            test_schema(),
            Arc::new(MockAdapter::new(mock_user_results())),
            RuntimeConfig::default().with_authorizer(Arc::new(DenyAll)),
        );
        let qm = users_match();
        // Authenticated REST read.
        let err = executor
            .execute_query_direct(
                &qm,
                None,
                Some(&crate::security::AdmittedCaller::for_test((ctx("u1")).clone())),
                None,
            )
            .await
            .unwrap_err();
        assert!(is_authz(&err), "REST direct read deny → 403: {err:?}");
        // Anonymous REST read (principal None) is gated too.
        let err = executor.execute_query_direct(&qm, None, None, None).await.unwrap_err();
        assert!(is_authz(&err), "anonymous REST direct read deny → 403: {err:?}");
    }

    #[tokio::test]
    async fn rest_count_rows_deny_returns_403() {
        let executor = Executor::with_config(
            test_schema(),
            Arc::new(MockAdapter::new(mock_user_results())),
            RuntimeConfig::default().with_authorizer(Arc::new(DenyAll)),
        );
        let qm = users_match();
        let err = executor
            .count_rows(
                &qm,
                None,
                Some(&crate::security::AdmittedCaller::for_test((ctx("u1")).clone())),
            )
            .await
            .unwrap_err();
        assert!(is_authz(&err), "REST count_rows deny → 403: {err:?}");
    }

    #[tokio::test]
    async fn rest_direct_read_allow_passes() {
        let executor = Executor::with_config(
            test_schema(),
            Arc::new(MockAdapter::new(mock_user_results())),
            RuntimeConfig::default().with_authorizer(Arc::new(AllowAll)),
        );
        let qm = users_match();
        let result = executor
            .execute_query_direct(
                &qm,
                None,
                Some(&crate::security::AdmittedCaller::for_test((ctx("u1")).clone())),
                None,
            )
            .await
            .unwrap();
        assert!(result["users"].is_array() || result.get("data").is_some(), "allowed: {result}");
    }

    // NOTE: the aggregate/window *embedder* entries (`Executor::execute_aggregate_query`
    // / `execute_window_query` in core.rs) carry an identical gate. They have no server
    // route and require a full `FactTableMetadata` fixture to invoke; the GraphQL
    // aggregate path (which routes through the chokepoint) is covered by
    // `aggregate_is_gated` above, and the embedder gate is structurally identical.
}

// ── mod rls_fail_closed: #784 uniform RLS trust boundary ─────────────────
//
// When a `RuntimeConfig::rls_policy` is configured, a path that cannot
// evaluate it (no security context) must fail closed — the posture the relay
// and node runners already take. Before #784 the anonymous regular path never
// consulted the policy and the REST direct/count paths fell through to
// *unfiltered* rows.
mod rls_fail_closed {
    use super::*;
    #[allow(clippy::disallowed_types)]
    // Reason: the test builds the policy it passes in, which is the assertion, not a
    // production construction
    use crate::security::DefaultRLSPolicy;

    #[allow(clippy::disallowed_types)] // Reason: the test builds the policy it passes in, which is the assertion, not a production construction
    fn rls_executor() -> Executor {
        Executor::with_config(
            test_schema(),
            Arc::new(MockAdapter::new(mock_user_results())),
            RuntimeConfig::default().with_rls_policy(Arc::new(DefaultRLSPolicy::new())),
        )
    }

    fn users_match() -> crate::runtime::matcher::QueryMatch {
        crate::runtime::QueryMatcher::new(test_schema())
            .match_query("{ users { id name } }", None)
            .unwrap()
    }

    #[tokio::test]
    async fn anonymous_regular_query_fails_closed_under_rls() {
        let err = rls_executor().execute("{ users { id name } }", None).await.unwrap_err();
        assert!(
            matches!(err, FraiseQLError::Validation { .. }),
            "anonymous regular query under an RLS policy must fail closed, got {err:?}"
        );
    }

    #[tokio::test]
    async fn rest_direct_read_without_context_fails_closed_under_rls() {
        let qm = users_match();
        let err = rls_executor().execute_query_direct(&qm, None, None, None).await.unwrap_err();
        assert!(
            matches!(err, FraiseQLError::Validation { .. }),
            "REST direct read without a context under an RLS policy must fail closed, got {err:?}"
        );
    }

    #[tokio::test]
    async fn rest_count_without_context_fails_closed_under_rls() {
        let qm = users_match();
        let err = rls_executor().count_rows(&qm, None, None).await.unwrap_err();
        assert!(
            matches!(err, FraiseQLError::Validation { .. }),
            "REST count without a context under an RLS policy must fail closed, got {err:?}"
        );
    }

    // Counterweight: the same paths succeed when a context is present, so the
    // gate cannot pass by refusing everything.
    #[tokio::test]
    async fn rest_direct_read_with_context_still_serves() {
        let ctx = SecurityContext {
            user_id:          "u1".into(),
            roles:            vec!["viewer".to_string()],
            tenant_id:        None,
            scopes:           vec![],
            attributes:       HashMap::default(),
            request_id:       "req-rls".to_string(),
            ip_address:       None,
            expires_at:       fraiseql_time::Timestamp::now()
                + fraiseql_time::jiff::SignedDuration::from_hours(1),
            authenticated_at: fraiseql_time::Timestamp::now(),
            issuer:           None,
            audience:         None,
            email:            None,
            display_name:     None,
        };
        let qm = users_match();
        let result = rls_executor()
            .execute_query_direct(
                &qm,
                None,
                Some(&crate::security::AdmittedCaller::for_test(ctx.clone())),
                None,
            )
            .await;
        assert!(result.is_ok(), "authenticated REST read must still serve: {result:?}");
    }
}

// ── mod where_types_reach_the_generator ──────────────────────────────────
//
// The operator × declared-type matrix (`fraiseql-db`) proves the *generator*
// casts correctly once it has the types. It says nothing about whether the
// runners give them to it — and five call sites must: `execute_from_match`, the
// projection path, the explain path, the cached path and the relay path. A
// runner that forgot falls back to value-shape inference, which is right for
// numbers and wrong for exactly the types #798 is about: a `DateTime` bound is
// a string, and a string compares as text.

mod where_types_reach_the_generator {
    use super::*;
    use crate::backend::{
        PostgresDialect, ScalarFieldType, WhereClause, where_generator::GenericWhereGenerator,
    };

    /// A `User` with one field of every type whose cast differs from text.
    fn schema_with_typed_user(relay: bool) -> CompiledSchema {
        let mut schema = CompiledSchema::new();
        schema.types.push(
            TypeDefinition::new("User", "v_user")
                .with_field(FieldDefinition::new("id", FieldType::Uuid))
                .with_field(FieldDefinition::new("name", FieldType::String))
                .with_field(FieldDefinition::new("age", FieldType::Int))
                .with_field(FieldDefinition::new("createdAt", FieldType::DateTime)),
        );
        schema.queries.push(QueryDefinition {
            name: "users".to_string(),
            return_type: "User".to_string(),
            returns_list: true,
            auto_params: AutoParams::all(),
            sql_source: Some("v_user".to_string()),
            relay,
            relay_cursor_column: relay.then(|| "pk_user".to_string()),
            relay_cursor_type: CursorType::default(),
            ..QueryDefinition::new("users", "User")
        });
        schema
    }

    fn mock_rows() -> Vec<JsonbValue> {
        vec![JsonbValue::new(serde_json::json!({
            "id": "1", "name": "Alice", "age": 30, "createdAt": "2024-01-01T00:00:00Z"
        }))]
    }

    /// Render the captured clause the way the PostgreSQL adapter would.
    fn rendered(clause: &WhereClause) -> String {
        GenericWhereGenerator::new(PostgresDialect)
            .generate(clause)
            .expect("the captured clause generates")
            .0
    }

    /// The declared types are attached to the user filter, not merely available.
    fn assert_declares(clause: &WhereClause, field: &str, expected: ScalarFieldType) {
        let mut node = clause;
        loop {
            match node {
                WhereClause::Typed { types, .. } => {
                    assert_eq!(
                        types.get(&[field.to_string()]),
                        Some(expected),
                        "the annotation must declare {field} as {expected:?}"
                    );
                    return;
                },
                WhereClause::And(parts) | WhereClause::Or(parts) => {
                    let annotated = parts.iter().find(|p| matches!(p, WhereClause::Typed { .. }));
                    assert!(annotated.is_some(), "no annotated subtree in {clause:?}");
                    node = annotated.expect("checked above");
                },
                other => panic!("the user filter reached the adapter unannotated: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn a_datetime_filter_is_typed_on_the_regular_path() {
        let adapter = Arc::new(CapturingMockAdapter::new(mock_rows()));
        let executor = Executor::new(schema_with_typed_user(false), Arc::clone(&adapter));

        executor
            .execute(
                r#"{ users(where: { createdAt: { gte: "2024-01-01T00:00:00Z" } }) { id } }"#,
                None,
            )
            .await
            .expect("query executes");

        let clause = adapter.captured_where().expect("the adapter received a WHERE clause");
        assert_declares(&clause, "created_at", ScalarFieldType::DateTime);
        let sql = rendered(&clause);
        assert!(
            sql.contains("::timestamptz"),
            "a DateTime range filter must compare instants, not text: {sql}"
        );
        assert!(!sql.contains("::numeric"), "the operator must not decide the cast: {sql}");
    }

    /// Value-shape inference — the cheap alternative to consulting the schema —
    /// would compare a string bound as text and order `"9"` after `"10"`. A string at an
    /// `Int` operand never reaches the generator: it is refused as no `Int`. An integer is
    /// compared as one.
    #[tokio::test]
    async fn an_int_field_is_typed_and_a_string_bound_never_reaches_the_generator() {
        let adapter = Arc::new(CapturingMockAdapter::new(mock_rows()));
        let executor = Executor::new(schema_with_typed_user(false), Arc::clone(&adapter));

        let refused = executor
            .execute(r#"{ users(where: { age: { gte: "10" } }) { id } }"#, None)
            .await
            .expect_err("a String is no Int");
        assert!(refused.to_string().contains("`where.age.gte` has type `Int`"), "{refused}");
        assert!(adapter.captured_where().is_none(), "the refusal came after the read");

        executor
            .execute("{ users(where: { age: { gte: 10 } }) { id } }", None)
            .await
            .expect("query executes");
        let clause = adapter.captured_where().expect("the adapter received a WHERE clause");
        assert_declares(&clause, "age", ScalarFieldType::Integer);
        let sql = rendered(&clause);
        assert!(sql.contains("::bigint"), "an Int field compares as an integer: {sql}");
    }
}

// ── mod boundary: what the executor mediates, and what it refuses ────────────

/// The engine no longer hands out its adapter (`Executor::adapter` is gone), so the
/// operations a transport legitimately needs are named methods here. These pin the
/// two that are not simple forwarding: the rebuild that has to carry a capability
/// across, and the one door that composes SQL.
mod boundary {
    use super::*;

    /// `test_schema`'s `users` read over a `User` type, and a `touchUser` write returning
    /// one. `email` is an `authorize` field when `gated`: the #1353 field authorizer decides
    /// over the written row. Whether it is makes no difference to the capability any more —
    /// every write's commit waits for its response (ruling Z 1) — and the tests below say so
    /// over both.
    fn write_schema(gated: bool) -> CompiledSchema {
        let mut schema = test_schema();
        let mut user = TypeDefinition::new("User", "v_user");
        user.fields = vec![
            FieldDefinition::new("id", FieldType::Int),
            FieldDefinition::nullable("email", FieldType::String).with_authorize(gated),
        ];
        schema.types.push(user);
        let mut touch = crate::schema::MutationDefinition::new("touchUser", "User");
        touch.sql_source = Some("fn_touch_user".to_string());
        schema.mutations.push(touch);
        schema.build_indexes();
        schema
    }

    /// What a mutation over `executor` answers.
    async fn touch(executor: &Executor) -> crate::error::FraiseQLError {
        executor
            .execute("mutation { touchUser { id } }", None)
            .await
            .expect_err("MockAdapter returns no rows, so no write can succeed here")
    }

    /// A `Writer` mounts mutations over any schema; the write runs, and fails only
    /// downstream, on the rows it did not return. An adapter that cannot hold a write open
    /// for its gate cannot be a `Writer` (ruling AA 6), so the converse is a compile error
    /// — pinned by the constructor's `compile_fail` doctest — not a run-time state.
    #[tokio::test]
    async fn a_writer_mounts_mutations_on_any_schema() {
        for gated in [false, true] {
            let executor = Executor::with_config(
                write_schema(gated),
                Arc::new(MockAdapter::new(vec![])),
                RuntimeConfig::default(),
            );
            let err = touch(&executor).await;
            assert!(err.to_string().contains("returned no rows"), "reached the adapter: {err:?}");
        }
    }

    /// Hot-reload: a rebuild carries the write handle, so a writing executor keeps its
    /// mutations.
    #[tokio::test]
    async fn a_rebuild_keeps_the_write_handle() {
        let mounted = Executor::with_config(
            write_schema(false),
            Arc::new(MockAdapter::new(vec![])),
            RuntimeConfig::default(),
        )
        .rebuild_with(write_schema(true), RuntimeConfig::default());
        let err = touch(&mounted).await;
        assert!(err.to_string().contains("returned no rows"), "reached the adapter: {err:?}");
    }

    /// A read-only executor holds no write handle: it refuses every mutation as read-only,
    /// whatever its adapter could do.
    #[tokio::test]
    async fn a_read_only_executor_refuses_mutations() {
        let executor = Executor::read_only(write_schema(true), Arc::new(MockAdapter::new(vec![])));
        let err = touch(&executor).await;
        assert!(err.to_string().contains("read-only"), "{err:?}");
    }

    /// #750's property, now structural.
    ///
    /// A hot-reload used to rebuild through a closure the booting constructor had
    /// recorded, because `RelayDispatchImpl` needs a `RelayDatabaseAdapter` bound
    /// that only the relay constructor carries. Recording it was a step that could
    /// be skipped or get the wrong value. `rebuild_with` carries the *existing*
    /// dispatch object over instead, so there is no step left to get wrong.
    ///
    /// Mutating `rebuild_with` to pass `None` for the relay argument fails this.
    #[tokio::test]
    async fn rebuild_with_keeps_relay_dispatch() {
        let executor = Executor::with_config_and_relay(
            test_schema(),
            Arc::new(MockAdapter::new(vec![])),
            RuntimeConfig::default(),
        );
        assert!(executor.relay_enabled(), "precondition: built relay-capable");

        let rebuilt = executor.rebuild_with(CompiledSchema::default(), RuntimeConfig::default());

        assert!(rebuilt.relay_enabled(), "a rebuild must not downgrade relay dispatch");
    }

    /// The converse, so the assertion above is discriminating rather than a
    /// tautology about `relay_enabled` always being true.
    #[tokio::test]
    async fn rebuild_with_does_not_invent_relay_dispatch() {
        let executor = Executor::with_config(
            test_schema(),
            Arc::new(MockAdapter::new(vec![])),
            RuntimeConfig::default(),
        );
        assert!(!executor.relay_enabled(), "precondition: built without relay");

        let rebuilt = executor.rebuild_with(CompiledSchema::default(), RuntimeConfig::default());

        assert!(!rebuilt.relay_enabled(), "a rebuild must not add a capability boot withheld");
    }

    /// A rebuild is for a *new* schema; carrying the capability must not also carry
    /// the old schema.
    #[tokio::test]
    async fn rebuild_with_takes_the_new_schema() {
        let executor = Executor::with_config(
            test_schema(),
            Arc::new(MockAdapter::new(vec![])),
            RuntimeConfig::default(),
        );
        let before = executor.public_schema().content_hash();

        let rebuilt = executor.rebuild_with(CompiledSchema::default(), RuntimeConfig::default());

        assert_ne!(rebuilt.public_schema().content_hash(), before);
    }

    #[tokio::test]
    async fn drop_tenant_schema_composes_the_cascade_ddl() {
        let adapter = Arc::new(MockAdapter::new(vec![]));
        let executor =
            Executor::with_config(test_schema(), Arc::clone(&adapter), RuntimeConfig::default());

        executor.drop_tenant_schema("tenant_acme").await.unwrap();

        assert_eq!(
            adapter.raw_sql(),
            vec!["DROP SCHEMA IF EXISTS tenant_acme CASCADE".to_string()]
        );
    }

    /// The engine re-validates the name it interpolates, independently of the
    /// caller that derived it.
    ///
    /// Asserted on the recorded SQL, not only on the returned error: an `Err` says
    /// the call failed, not that nothing ran. A guard that refused *after* issuing
    /// the statement would satisfy an error-only assertion.
    #[tokio::test]
    async fn drop_tenant_schema_refuses_a_non_identifier_and_runs_nothing() {
        for name in [
            "",
            "a; DROP SCHEMA public CASCADE",
            "public\"",
            &"x".repeat(64),
        ] {
            let adapter = Arc::new(MockAdapter::new(vec![]));
            let executor = Executor::with_config(
                test_schema(),
                Arc::clone(&adapter),
                RuntimeConfig::default(),
            );

            let err = executor
                .drop_tenant_schema(name)
                .await
                .expect_err("must refuse a name that is not a bare identifier");

            assert!(
                matches!(err, crate::error::FraiseQLError::Validation { .. }),
                "{name:?}: got {err:?}"
            );
            assert!(adapter.raw_sql().is_empty(), "{name:?}: a statement reached the backend");
        }
    }
}

// ── mod gated_filters: a read gate must also gate what a caller may filter and order by ──
//
// A field the caller may not read is masked (`requires_scope` + `Mask`) or refused
// (`Reject`) in the response. Filtering or ordering by it is a read of it by another route:
// which rows come back, and in what order, answers a question about the masked value. The
// query path passes the client's `where` and `orderBy` to the adapter unclassified.
mod gated_filters {
    use super::*;

    /// `test_schema`'s `users` over a `User` whose `salary` requires `read:salary` and masks,
    /// with a `security` section (so the gate is enforced) that defines no role granting it.
    fn schema() -> CompiledSchema {
        let mut schema = test_schema();
        let mut user = TypeDefinition::new("User", "v_user");
        user.fields = vec![
            FieldDefinition::new("id", FieldType::Int),
            FieldDefinition::nullable("salary", FieldType::Int)
                .with_requires_scope("read:salary")
                .with_on_deny(FieldDenyPolicy::Mask),
        ];
        schema.types.push(user);
        schema.security = Some(crate::schema::SecurityConfig::default());
        schema.build_indexes();
        schema
    }

    #[tokio::test]
    async fn a_filter_on_a_field_the_caller_may_not_read_is_refused() {
        let adapter = Arc::new(CapturingMockAdapter::new(vec![]));
        let res = Executor::new(schema(), Arc::clone(&adapter))
            .execute(r"{ users(where: { salary: { gt: 100000 } }) { id } }", None)
            .await;

        assert!(
            matches!(res, Err(crate::error::FraiseQLError::Authorization { .. })),
            "a filter on a masked field answers a question about its value: {res:?}"
        );
        assert!(adapter.captured_where().is_none(), "the filter must not reach the database");
    }

    #[tokio::test]
    async fn ordering_by_a_field_the_caller_may_not_read_is_refused() {
        let adapter = Arc::new(CapturingMockAdapter::new(vec![]));
        let res = Executor::new(schema(), Arc::clone(&adapter))
            .execute(r#"{ users(orderBy: [{field: "salary", direction: "DESC"}]) { id } }"#, None)
            .await;

        assert!(
            matches!(res, Err(crate::error::FraiseQLError::Authorization { .. })),
            "an order by a masked field ranks rows by its value: {res:?}"
        );
        assert!(adapter.captured_order_by().is_none(), "the order must not reach the database");
    }

    // Control: filtering by a field the caller may read still works.
    #[tokio::test]
    async fn a_filter_on_a_readable_field_reaches_the_adapter() {
        let adapter = Arc::new(CapturingMockAdapter::new(vec![]));
        Executor::new(schema(), Arc::clone(&adapter))
            .execute(r"{ users(where: { id: { eq: 1 } }) { id } }", None)
            .await
            .expect("an ungated filter is served");
        assert!(adapter.captured_where().is_some());
    }

    /// A principal with no role, so no scope (the `security` section defines none).
    /// `User.orders: [Order]`, whose `margin` masks for want of a scope, and an `Account` type
    /// gated on the role `finance`, reached as `User.account` — for the relation walk.
    fn relation_schema() -> CompiledSchema {
        let mut schema = schema();
        let user = schema.types.iter_mut().find(|t| t.name == "User").unwrap();
        user.fields.push(FieldDefinition::new(
            "orders",
            FieldType::list(FieldType::Object("Order".to_string())),
        ));
        user.fields
            .push(FieldDefinition::nullable("account", FieldType::Object("Account".to_string())));
        let mut order = TypeDefinition::new("Order", "v_order");
        order.fields = vec![
            FieldDefinition::new("id", FieldType::Int),
            FieldDefinition::nullable("margin", FieldType::Int)
                .with_requires_scope("read:margin")
                .with_on_deny(FieldDenyPolicy::Mask),
        ];
        schema.types.push(order);
        let mut account = TypeDefinition::new("Account", "v_account");
        account.fields = vec![FieldDefinition::nullable("balance", FieldType::Int)];
        account.requires_role = Some("finance".to_string());
        schema.types.push(account);
        schema.build_indexes();
        schema
    }

    fn condition(path: &[&str]) -> crate::db::WhereClause {
        crate::db::WhereClause::Field {
            path:     path.iter().map(|s| (*s).to_string()).collect(),
            operator: crate::db::WhereOperator::Gt,
            value:    serde_json::json!(1),
        }
    }

    // Filtering by `orders.margin` asks about each order's margin: every field on the path
    // is a reference, not only the first.
    #[test]
    fn a_filter_through_a_relation_to_a_field_the_caller_may_not_read_is_refused() {
        let err = super::super::support::security::refuse_unreadable_where(
            &relation_schema(),
            "User",
            &condition(&["orders", "margin"]),
            Some(&principal()),
        )
        .expect_err("`Order.margin` masks for this caller");
        assert!(format!("{err}").contains("Order.margin"), "{err}");
        super::super::support::security::refuse_unreadable_where(
            &relation_schema(),
            "User",
            &condition(&["orders", "id"]),
            Some(&principal()),
        )
        .expect("`Order.id` is readable");
    }

    // A filter through a relation reads the target type: one whose own role the caller
    // lacks may not be filtered into.
    #[test]
    fn a_filter_into_a_type_whose_role_the_caller_lacks_is_refused() {
        let err = super::super::support::security::refuse_unreadable_where(
            &relation_schema(),
            "User",
            &condition(&["account", "balance"]),
            Some(&principal()),
        )
        .expect_err("`Account` requires `finance`");
        assert!(format!("{err}").contains("Account"), "{err}");
        let mut finance = principal();
        finance.roles = vec!["finance".to_string()];
        super::super::support::security::refuse_unreadable_where(
            &relation_schema(),
            "User",
            &condition(&["account", "balance"]),
            Some(&finance),
        )
        .expect("the role holder may filter by it");
    }

    fn principal() -> SecurityContext {
        SecurityContext {
            user_id:          "user-aa3".into(),
            roles:            vec![],
            tenant_id:        None,
            scopes:           vec![],
            attributes:       HashMap::default(),
            request_id:       "req-aa3".to_string(),
            ip_address:       None,
            expires_at:       fraiseql_time::Timestamp::now()
                + fraiseql_time::jiff::SignedDuration::from_hours(1),
            authenticated_at: fraiseql_time::Timestamp::now(),
            issuer:           None,
            audience:         None,
            email:            None,
            display_name:     None,
        }
    }

    // The authenticated path classifies and filters separately (`execute_regular_query_
    // with_security`); the same rule holds there.
    #[tokio::test]
    async fn an_authenticated_filter_on_a_field_the_caller_may_not_read_is_refused() {
        let adapter = Arc::new(CapturingMockAdapter::new(vec![]));
        let res = Executor::new(schema(), Arc::clone(&adapter))
            .execute_with_security(
                r"{ users(where: { salary: { gt: 100000 } }) { id } }",
                None,
                &crate::security::AdmittedCaller::for_test(principal().clone()),
            )
            .await;

        assert!(matches!(res, Err(crate::error::FraiseQLError::Authorization { .. })), "{res:?}");
        assert!(adapter.captured_where().is_none(), "the filter must not reach the database");
    }

    // An `authorize` field is decided per row, after the read: no filter on it can be judged
    // safe before the read, so none is accepted, whoever asks.
    #[tokio::test]
    async fn a_filter_on_an_authorize_field_is_refused() {
        let mut schema = schema();
        let user = schema.types.iter_mut().find(|t| t.name == "User").unwrap();
        user.fields
            .push(FieldDefinition::nullable("note", FieldType::String).with_authorize(true));
        schema.build_indexes();
        let adapter = Arc::new(CapturingMockAdapter::new(vec![]));
        let res = Executor::new(schema, Arc::clone(&adapter))
            .execute_with_security(
                r#"{ users(where: { note: { eq: "x" } }) { id } }"#,
                None,
                &crate::security::AdmittedCaller::for_test(principal().clone()),
            )
            .await;

        assert!(matches!(res, Err(crate::error::FraiseQLError::Authorization { .. })), "{res:?}");
        assert!(adapter.captured_where().is_none(), "the filter must not reach the database");
    }
}

// ── mod projection_moves: a read's rows are moved into the response (#1556) ──────

mod projection_moves {
    use super::*;

    /// The response's `users[0].name` sits where the adapter's rows held it: moved, not cloned.
    fn assert_name_moved(adapter: &MockAdapter, response: &serde_json::Value) {
        let served = adapter.served_name_buffers.lock().unwrap()[0];
        let answered = response["data"]["users"][0]["name"].as_str().unwrap().as_ptr() as usize;
        assert_eq!(answered, served, "the row's value was cloned into the response: {response}");
    }

    #[tokio::test]
    async fn an_anonymous_read_moves_its_rows_into_the_response() {
        let adapter = Arc::new(MockAdapter::new(mock_user_results()));
        let executor = Executor::new(test_schema(), adapter.clone());
        let response = executor.execute("{ users { id name } }", None).await.unwrap();
        assert_name_moved(&adapter, &response);
    }

    #[tokio::test]
    async fn an_authenticated_read_moves_its_rows_into_the_response() {
        let adapter = Arc::new(MockAdapter::new(mock_user_results()));
        let executor = Executor::new(test_schema(), adapter.clone());
        let ctx = SecurityContext {
            user_id:          "user-1".into(),
            roles:            vec![],
            tenant_id:        None,
            scopes:           vec![],
            attributes:       HashMap::new(),
            request_id:       "req-1".to_string(),
            ip_address:       None,
            expires_at:       fraiseql_time::Timestamp::now()
                + fraiseql_time::jiff::SignedDuration::from_hours(1),
            authenticated_at: fraiseql_time::Timestamp::now(),
            issuer:           None,
            audience:         None,
            email:            None,
            display_name:     None,
        };
        let response = executor
            .execute_with_security(
                "{ users { id name } }",
                None,
                &crate::security::AdmittedCaller::for_test(ctx.clone()),
            )
            .await
            .unwrap();
        assert_name_moved(&adapter, &response);
    }
}

// ── mod response_cache_ttl: #1564, how long a response may be reused ──────

mod response_cache_ttl {
    use super::*;

    /// `users` (TTL 60), `posts` (TTL 30), `drafts` (TTL 0, i.e. never cached),
    /// `comments` (no TTL) and `reportLink`, answered by a function, with a TTL of 60.
    fn executor() -> Executor {
        let mut schema = test_schema();
        let users = schema.queries[0].clone();
        schema.queries[0].cache_ttl_seconds = Some(60);
        for (name, ttl) in [("posts", Some(30)), ("drafts", Some(0)), ("comments", None)] {
            let mut query = users.clone();
            query.name = name.to_string();
            query.cache_ttl_seconds = ttl;
            schema.queries.push(query);
        }
        let mut function_backed = users;
        function_backed.name = "reportLink".to_string();
        function_backed.cache_ttl_seconds = Some(60);
        function_backed.function = Some("reportDownload".to_string());
        schema.queries.push(function_backed);
        schema.build_indexes();
        Executor::new(schema, Arc::new(MockAdapter::new(mock_user_results())))
    }

    /// A root whose documents carry a period flag is never reusable, even when its query
    /// declares a TTL: its flags are computed against the read's own `now()`.
    #[test]
    fn a_root_with_period_flags_is_not_reusable() {
        for (with_period, ttl) in [(true, None), (false, Some(60))] {
            let mut schema = test_schema();
            schema.queries[0].cache_ttl_seconds = Some(60);
            let mut user = TypeDefinition::new("User", "v_user");
            user.fields.push(FieldDefinition::new("id", FieldType::Id));
            user.fields.push(FieldDefinition::new("startsOn", FieldType::Date));
            if with_period {
                let mut flag = FieldDefinition::new("isCurrent", FieldType::Boolean);
                flag.period = Some(crate::schema::PeriodFlag {
                    name:         "stay".to_string(),
                    flag:         crate::schema::PeriodFlagKind::Current,
                    start:        "startsOn".to_string(),
                    end:          None,
                    zone:         None,
                    default_zone: "UTC".to_string(),
                    exclude_when: None,
                });
                user.fields.push(flag);
            }
            schema.types.push(user);
            schema.build_indexes();
            let executor = Executor::new(schema, Arc::new(MockAdapter::new(mock_user_results())));
            assert_eq!(
                executor.response_cache_ttl("{ users { id } }", None),
                ttl,
                "with a period: {with_period}"
            );
        }
    }

    #[test]
    fn a_root_with_a_ttl_is_reusable_for_it() {
        assert_eq!(executor().response_cache_ttl("{ users { id } }", None), Some(60));
    }

    #[test]
    fn several_roots_are_reusable_for_the_shortest() {
        let ttl = executor().response_cache_ttl("{ users { id } posts { id } }", None);
        assert_eq!(ttl, Some(30));
    }

    #[test]
    fn one_root_without_a_ttl_makes_the_response_unreusable() {
        let ttl = executor().response_cache_ttl("{ users { id } comments { id } }", None);
        assert_eq!(ttl, None);
    }

    /// A function answers per request, as its caller, so its answer is never reused, even
    /// beside a root that may be, and even when its definition carries a TTL.
    #[test]
    fn a_function_backed_root_is_never_reusable() {
        let executor = executor();
        assert_eq!(executor.response_cache_ttl("{ reportLink { id } }", None), None);
        assert_eq!(executor.response_cache_ttl("{ users { id } reportLink { id } }", None), None);
    }

    #[test]
    fn a_zero_ttl_is_not_a_ttl() {
        assert_eq!(executor().response_cache_ttl("{ drafts { id } }", None), None);
    }

    #[test]
    fn the_named_operation_is_the_one_measured() {
        let document = "query A { users { id } } query B { comments { id } }";
        let executor = executor();
        assert_eq!(executor.response_cache_ttl(document, Some("A")), Some(60));
        assert_eq!(executor.response_cache_ttl(document, Some("B")), None);
    }

    #[test]
    fn introspection_and_malformed_documents_are_not_reusable() {
        let executor = executor();
        assert_eq!(executor.response_cache_ttl("{ __schema { types { name } } }", None), None);
        assert_eq!(executor.response_cache_ttl("{ users { id }", None), None);
    }
}
