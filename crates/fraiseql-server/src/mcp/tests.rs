mod executor_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

    use fraiseql_core::schema::{
        ArgumentDefinition, CompiledSchema, FieldDefinition, FieldType, McpConfig, QueryDefinition,
        TypeDefinition,
    };

    use super::super::executor::{build_operation, is_scalar_field_type, is_valid_graphql_name};

    #[test]
    fn test_is_valid_graphql_name() {
        assert!(is_valid_graphql_name("limit"));
        assert!(is_valid_graphql_name("_private"));
        assert!(is_valid_graphql_name("field1"));
        assert!(!is_valid_graphql_name(""));
        assert!(!is_valid_graphql_name("1abc"));
        assert!(!is_valid_graphql_name("has space"));
        assert!(!is_valid_graphql_name("inject: bad"));
    }

    #[test]
    fn test_is_scalar_field_type() {
        assert!(is_scalar_field_type(&FieldType::String));
        assert!(is_scalar_field_type(&FieldType::Int));
        assert!(is_scalar_field_type(&FieldType::list(FieldType::Int)));
        assert!(!is_scalar_field_type(&FieldType::Object("User".to_string())));
    }

    /// #1546: a half-precision and a sparse vector are scalars (`JSON` and `String`), and
    /// a field is selected by the name the schema publishes, its alias.
    #[test]
    fn every_leaf_type_is_selected_by_its_published_name() {
        assert!(is_scalar_field_type(&FieldType::HalfVector));
        assert!(is_scalar_field_type(&FieldType::SparseVector));
        let mut doc = TypeDefinition::new("Doc", "v_doc");
        doc.fields = vec![
            FieldDefinition::new("embedding", FieldType::HalfVector),
            FieldDefinition::new("author", FieldType::String).with_alias("writer"),
        ];
        let schema = CompiledSchema {
            types: vec![doc],
            ..CompiledSchema::default()
        };
        assert_eq!(
            super::super::executor::scalar_fields_for_type("Doc", &schema, &|_| true),
            ["embedding", "writer"]
        );
    }

    /// #1546: a union is selected as `__typename` and each member's leaf fields under a
    /// fragment; an interface as its own leaf fields.
    #[test]
    fn an_abstract_return_type_gets_a_selection() {
        use fraiseql_core::schema::{InterfaceDefinition, UnionDefinition};

        use super::super::executor::selection_for_type;

        let mut user = TypeDefinition::new("User", "v_user");
        user.implements = vec!["Account".to_string()];
        user.fields = vec![
            FieldDefinition::new("id", FieldType::Id),
            FieldDefinition::new("email", FieldType::String),
        ];
        let mut error = TypeDefinition::new("MutationError", "");
        error.fields = vec![FieldDefinition::new("message", FieldType::String)];
        let schema = CompiledSchema {
            types: vec![user, error],
            unions: vec![UnionDefinition {
                name:         "WriteResult".to_string(),
                member_types: vec!["User".to_string(), "MutationError".to_string()],
                description:  None,
            }],
            interfaces: vec![
                InterfaceDefinition::new("Account")
                    .with_field(FieldDefinition::new("email", FieldType::String)),
            ],
            ..CompiledSchema::default()
        };

        assert_eq!(
            selection_for_type("WriteResult", &schema, &|_| true),
            " { __typename ... on User { id email } ... on MutationError { message } }"
        );
        // #1612: an interface says which implementor a result is, and carries its fields, each
        // gated by its implementor's definition (#1615).
        assert_eq!(
            selection_for_type("Account", &schema, &|_| true),
            " { __typename ... on User { id email } }"
        );
        assert_eq!(selection_for_type("User", &schema, &|_| true), " { id email }");
        assert_eq!(selection_for_type("String", &schema, &|_| true), "");
    }

    /// A `BigInt` is a scalar: selected as a leaf, and declared as itself where it is an
    /// argument, so the server reads the digits the caller sends.
    #[test]
    fn a_big_int_is_selected_as_a_leaf_and_declared_as_itself() {
        let mut ledger = QueryDefinition::new("ledger", "Ledger");
        ledger
            .arguments
            .push(ArgumentDefinition::optional("atLeast", FieldType::parse("BigInt")));
        let mut ledger_type = TypeDefinition::new("Ledger", "v_ledger");
        ledger_type.fields.push(FieldDefinition::new("id", FieldType::Id));
        ledger_type
            .fields
            .push(FieldDefinition::new("balance", FieldType::parse("BigInt")));
        let mut schema = CompiledSchema {
            queries: vec![ledger],
            types: vec![ledger_type],
            ..CompiledSchema::default()
        };
        schema.build_indexes();

        assert!(is_scalar_field_type(&FieldType::parse("BigInt")));
        let args = serde_json::json!({ "atLeast": "9007199254740993" });
        let op = build_operation(
            "ledger",
            Some(args.as_object().unwrap()),
            &schema,
            &open_config(),
            &|_| true,
        )
        .unwrap();
        assert!(op.document.contains("$atLeast: BigInt"), "{}", op.document);
        assert!(op.document.contains("{ id balance }"), "{}", op.document);
        assert_eq!(op.variables.get("atLeast"), args.get("atLeast"));
    }

    /// One query `users(filter: JSON, limit: Int)` returning `User { id name }`.
    fn schema() -> CompiledSchema {
        let mut users = QueryDefinition::new("users", "User");
        users.returns_list = true;
        users.arguments.push(ArgumentDefinition::optional("filter", FieldType::Json));
        users.arguments.push(ArgumentDefinition::optional("limit", FieldType::Int));

        let mut user_type = TypeDefinition::new("User", "v_user");
        user_type.fields.push(FieldDefinition::new("id", FieldType::Id));
        user_type.fields.push(FieldDefinition::new("name", FieldType::String));

        let mut schema = CompiledSchema {
            queries: vec![users],
            types: vec![user_type],
            ..CompiledSchema::default()
        };
        schema.build_indexes();
        schema
    }

    fn open_config() -> McpConfig {
        McpConfig {
            enabled: true,
            require_auth: false,
            ..McpConfig::default()
        }
    }

    /// Parse a document and return its root field names, so an assertion can be made
    /// about the shape of the operation rather than about the text of it.
    #[allow(clippy::disallowed_methods)] // Reason: the test drives the converter beneath the guarded seam
    fn root_fields(document: &str) -> Vec<String> {
        let doc = fraiseql_core::graphql::document::parse(document)
            .map_err(|e| format!("built document must parse: {e}\n{document}"))
            .expect("valid GraphQL document");
        doc.operations
            .iter()
            .flat_map(|op| &op.selections)
            .filter(|selection| !selection.name.starts_with("..."))
            .map(|field| field.name.clone())
            .collect()
    }

    /// **The class gate for #808.** No caller-supplied value — however nested,
    /// however crafted — may change the *shape* of the built document.
    ///
    /// Each payload below closes the argument list and appends a second root field
    /// when values are spliced into the document as literals; every one of them
    /// produced a valid multi-root document under the previous implementation, and
    /// the runtime fans multi-root queries out in parallel, so the injected root
    /// executed. Values are now passed as GraphQL variables, so the document
    /// contains exactly one root field whatever the payload is.
    #[test]
    fn no_argument_value_can_change_the_shape_of_the_document() {
        let schema = schema();
        let config = open_config();

        let payloads = [
            // Flat object key — the reported repro.
            serde_json::json!({ "filter": { "a: 1}) { id } secrets { token } q2: users(filter: {b": 1 } }),
            // One level deeper: the same key interpolation, recursed into.
            serde_json::json!({ "filter": { "outer": { "a: 1}}) { id } secrets { token } x: users(filter: {y: {b": 1 } } }),
            // Inside an array, which reaches the very same object rendering.
            serde_json::json!({ "filter": [{ "a: 1}]) { id } secrets { token } x: users(filter: [{b": 1 }] }),
            // A string value carrying quote/brace/newline escapes.
            serde_json::json!({ "filter": "\"} ) { id } secrets { token } x: users(filter: \"" }),
            // A key that is not a GraphQL identifier at all.
            serde_json::json!({ "filter": { "$@#": 1 } }),
            // Deep nesting, to make sure nothing bails out and falls back to text.
            serde_json::json!({ "filter": { "a": { "b": { "c": { "d": { "e}}}}}) { id } secrets { token } x: users(filter: {f": 1 } } } } } }),
        ];

        for payload in payloads {
            let args = payload.as_object().unwrap();
            let built = build_operation("users", Some(args), &schema, &config, &|_| true);
            assert!(built.is_ok(), "payload must build, not be rejected: {:?}", built.err());
            let op = built.expect("checked above");

            assert_eq!(
                root_fields(&op.document),
                vec!["users".to_string()],
                "a caller-supplied value changed the document shape: {}",
                op.document,
            );
            assert_eq!(
                op.variables.get("filter"),
                args.get("filter"),
                "the value must reach the executor as a variable, unchanged",
            );
        }
    }

    /// An argument the resolved operation does not declare is refused, and the error
    /// says which arguments are accepted. The advertised input schema is built from
    /// the same list, so "advertised" and "accepted" cannot drift.
    #[test]
    fn an_undeclared_argument_is_refused() {
        let schema = schema();
        let args = serde_json::json!({ "notAnArgument": 1 });

        let err = build_operation(
            "users",
            Some(args.as_object().unwrap()),
            &schema,
            &open_config(),
            &|_| true,
        )
        .err()
        .expect("an undeclared argument must be refused");

        assert!(err.contains("notAnArgument"), "{err}");
        assert!(err.contains("filter"), "the error should list the accepted arguments: {err}");
    }

    /// A call with no arguments emits no variable definitions and no argument list.
    #[test]
    fn a_call_with_no_arguments_declares_no_variables() {
        let schema = schema();
        let op = build_operation("users", None, &schema, &open_config(), &|_| true).unwrap();

        assert_eq!(root_fields(&op.document), vec!["users".to_string()]);
        assert!(op.variables.is_empty(), "{:?}", op.variables);
        assert!(!op.document.contains('$'), "no variable definitions expected: {}", op.document);
    }

    /// **The generative form of the #808 gate.** The test above pins five payloads
    /// someone thought of; this one searches the space.
    ///
    /// The original defect was that `graphql_value` rendered a JSON object by
    /// interpolating `{k}: {v}` with no validation of `k`, so a nested key could
    /// close the argument list and append a root field of the caller's choosing —
    /// reaching operations the `[mcp] include`/`exclude` allowlist excluded. Only
    /// *top-level* argument names were validated, and the comment there said
    /// explicitly that it was "to prevent injection via malformed argument names".
    ///
    /// The invariant, for any argument value whatsoever: the built document has
    /// exactly one root field, it is the resolved tool, and the value reaches the
    /// executor through `variables` unchanged rather than through the document.
    mod issue_808_no_value_reaches_the_document {
        use proptest::prelude::*;

        use super::*;

        /// Fragments chosen to terminate a GraphQL argument list and open a new
        /// selection — the shape the injection needed.
        fn hostile_fragment() -> impl Strategy<Value = String> {
            prop::sample::select(vec![
                "a".to_string(),
                "}) { id } secrets { token } x: users(filter: {a".to_string(),
                "\"} ) { id } evil { token } y: users(filter: \"".to_string(),
                "$@#".to_string(),
                "__typename".to_string(),
                "a b".to_string(),
                "}".to_string(),
                "{".to_string(),
                ")".to_string(),
                "\n".to_string(),
            ])
        }

        /// Arbitrary JSON, with hostile text reachable at every key and leaf.
        fn hostile_json() -> impl Strategy<Value = serde_json::Value> {
            let leaf = prop_oneof![
                hostile_fragment().prop_map(serde_json::Value::String),
                any::<i32>().prop_map(|n| serde_json::json!(n)),
                any::<bool>().prop_map(|b| serde_json::json!(b)),
                Just(serde_json::Value::Null),
            ];
            leaf.prop_recursive(4, 32, 4, |inner| {
                prop_oneof![
                    prop::collection::vec(inner.clone(), 0..4).prop_map(serde_json::Value::Array),
                    prop::collection::vec((hostile_fragment(), inner), 0..4).prop_map(|pairs| {
                        serde_json::Value::Object(pairs.into_iter().collect())
                    }),
                ]
            })
        }

        proptest! {
            #[test]
            fn no_argument_value_can_add_a_root_field(value in hostile_json()) {
                let schema = schema();
                let config = open_config();
                let args = serde_json::json!({ "filter": value });
                let args = args.as_object().unwrap();

                let Ok(op) = build_operation("users", Some(args), &schema, &config, &|_| true) else {
                    // Refusing is an acceptable outcome; executing the wrong thing is not.
                    return Ok(());
                };

                prop_assert_eq!(
                    root_fields(&op.document),
                    vec!["users".to_string()],
                    "a caller-supplied value changed the document shape: {}",
                    op.document
                );
                prop_assert_eq!(
                    op.variables.get("filter"),
                    args.get("filter"),
                    "the value must reach the executor as a variable, unchanged"
                );
            }
        }
    }

    /// Only the arguments actually supplied are declared as variables — an
    /// unsupplied optional must not become an explicit `null`.
    #[test]
    fn only_supplied_arguments_become_variables() {
        let schema = schema();
        let args = serde_json::json!({ "limit": 10 });

        let op = build_operation(
            "users",
            Some(args.as_object().unwrap()),
            &schema,
            &open_config(),
            &|_| true,
        )
        .unwrap();

        assert!(op.document.contains("$limit: Int"), "{}", op.document);
        assert!(!op.document.contains("filter"), "{}", op.document);
        assert_eq!(op.variables.len(), 1);
        assert_eq!(op.variables.get("limit"), Some(&serde_json::json!(10)));
    }
}

mod tools_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

    use fraiseql_core::schema::{ArgumentDefinition, FieldType};

    use super::super::{
        McpConfig,
        tools::{arguments_to_json_schema, field_type_to_json_schema, should_include},
    };

    fn make_config(include: Vec<String>, exclude: Vec<String>) -> McpConfig {
        McpConfig {
            session_state: false,
            enabled: true,
            transport: fraiseql_core::schema::McpTransport::Http,
            path: "/mcp".to_string(),
            require_auth: true,
            include,
            exclude,
            read_only: false,
        }
    }

    /// #1615: a tool whose result has fields only some callers may read says so, without
    /// naming them or their scopes: neither is published anywhere else (introspection and the
    /// SDL carry no scope, and introspection may be disabled).
    #[test]
    fn a_tool_with_gated_result_fields_says_so_without_naming_them() {
        use fraiseql_core::schema::{
            CompiledSchema, FieldDefinition, MutationDefinition, QueryDefinition, TypeDefinition,
            UnionDefinition,
        };

        use super::super::tools::schema_to_tools;

        const SENTENCE: &str =
            "Some fields of the result are returned only to callers allowed to read them.";

        let mut user = TypeDefinition::new("User", "v_user");
        let mut secret = FieldDefinition::nullable("secret", FieldType::String);
        secret.requires_scope = Some("read:secret".to_string());
        user.fields = vec![FieldDefinition::new("id", FieldType::Id), secret];
        let mut note = TypeDefinition::new("Note", "v_note");
        note.fields = vec![FieldDefinition::new("id", FieldType::Id)];
        let mut schema = CompiledSchema {
            types: vec![user, note],
            unions: vec![UnionDefinition {
                name:         "WriteResult".to_string(),
                member_types: vec!["User".to_string()],
                description:  None,
            }],
            ..CompiledSchema::default()
        };
        schema.queries.push(QueryDefinition::new("users", "User"));
        schema.queries.push(QueryDefinition::new("notes", "Note"));
        schema.mutations.push(MutationDefinition::new("createUser", "WriteResult"));
        schema.build_indexes();

        let tools = schema_to_tools(&schema, &make_config(vec![], vec![]));
        let description = |name: &str| {
            tools
                .iter()
                .find(|t| t.name == name)
                .unwrap()
                .description
                .clone()
                .unwrap_or_default()
        };

        assert!(description("users").contains(SENTENCE), "{}", description("users"));
        assert!(description("createUser").contains(SENTENCE), "{}", description("createUser"));
        assert!(!description("notes").contains(SENTENCE), "{}", description("notes"));
        for name in ["users", "createUser"] {
            let text = description(name);
            assert!(!text.contains("secret"), "a gated field is not named: {text}");
        }
    }

    /// #376: every advertised tool carries MCP behaviour hints — a query is
    /// `readOnlyHint: true`, a mutation is explicitly non-read-only,
    /// destructive and non-idempotent, so an agent client prompts before
    /// invoking a write (the issue's `confirmation_required` acceptance).
    #[test]
    fn tools_carry_behaviour_annotations() {
        use fraiseql_core::schema::{CompiledSchema, MutationDefinition, QueryDefinition};

        use super::super::tools::schema_to_tools;

        let mut schema = CompiledSchema::default();
        schema.queries.push(QueryDefinition::new("users", "User"));
        schema.mutations.push(MutationDefinition::new("createUser", "User"));
        schema.build_indexes();

        let tools = schema_to_tools(&schema, &make_config(vec![], vec![]));

        let query = tools.iter().find(|t| t.name == "users").expect("query tool advertised");
        let ann = query.annotations.as_ref().expect("query tool carries annotations");
        assert_eq!(ann.read_only_hint, Some(true), "a query never writes");
        assert_eq!(ann.open_world_hint, Some(false), "our world is the schema's database");

        let mutation =
            tools.iter().find(|t| t.name == "createUser").expect("mutation tool advertised");
        let ann = mutation.annotations.as_ref().expect("mutation tool carries annotations");
        assert_eq!(ann.read_only_hint, Some(false), "a mutation writes");
        assert_eq!(
            ann.destructive_hint,
            Some(true),
            "explicitly destructive — the schema cannot prove a function additive-only, and \
             this is what makes an agent client confirm before invoking"
        );
        assert_eq!(ann.idempotent_hint, Some(false), "a repeated INSERT is a second row");
    }

    /// `[mcp] read_only`: with `read_only`, no mutation is ever a tool, regardless of
    /// `include`/`exclude`, and adding a mutation to the schema changes nothing — the
    /// regression the flag exists to prevent.
    #[test]
    fn read_only_exposes_no_mutations_regardless_of_include() {
        use fraiseql_core::schema::{CompiledSchema, MutationDefinition, QueryDefinition};

        use super::super::tools::schema_to_tools;

        let mut schema = CompiledSchema::default();
        schema.queries.push(QueryDefinition::new("users", "User"));
        schema.mutations.push(MutationDefinition::new("createUser", "User"));
        schema.mutations.push(MutationDefinition::new("deleteUser", "User"));

        // Baseline (not read_only): the query + both mutations are exposed.
        let open = make_config(vec![], vec![]);
        assert_eq!(schema_to_tools(&schema, &open).len(), 3, "1 query + 2 mutations exposed");

        // read_only with no include → only the query survives (no mutation is a tool).
        let mut read_only = make_config(vec![], vec![]);
        read_only.read_only = true;
        assert_eq!(
            schema_to_tools(&schema, &read_only).len(),
            1,
            "read_only exposes only the query"
        );

        // read_only WINS over `include`: an include naming a mutation would expose it,
        // but read_only excludes every mutation → the mutation is not a tool. (The
        // query is also gated out by the non-empty include, so zero tools remain,
        // proving the mutation named in `include` was excluded by read_only.)
        let mut with_include = make_config(vec!["createUser".to_string()], vec![]);
        with_include.read_only = true;
        assert_eq!(
            schema_to_tools(&schema, &with_include).len(),
            0,
            "read_only wins over include listing a mutation"
        );

        // Adding another mutation to the schema changes nothing under read_only.
        schema.mutations.push(MutationDefinition::new("wipeAll", "User"));
        assert_eq!(
            schema_to_tools(&schema, &read_only).len(),
            1,
            "new mutation not silently exposed"
        );
    }

    #[test]
    fn test_should_include_all_when_empty() {
        let config = make_config(vec![], vec![]);
        assert!(should_include("users", &config));
        assert!(should_include("createUser", &config));
    }

    #[test]
    fn test_should_include_whitelist() {
        let config = make_config(vec!["users".to_string()], vec![]);
        assert!(should_include("users", &config));
        assert!(!should_include("createUser", &config));
    }

    #[test]
    fn test_should_include_blacklist() {
        let config = make_config(vec![], vec!["createUser".to_string()]);
        assert!(should_include("users", &config));
        assert!(!should_include("createUser", &config));
    }

    #[test]
    fn test_field_type_to_json_schema() {
        let schema = field_type_to_json_schema(&FieldType::String);
        assert_eq!(schema, serde_json::json!({ "type": "string" }));

        let schema = field_type_to_json_schema(&FieldType::Int);
        assert_eq!(schema, serde_json::json!({ "type": "integer" }));

        let schema = field_type_to_json_schema(&FieldType::Boolean);
        assert_eq!(schema, serde_json::json!({ "type": "boolean" }));

        // The digits of a signed 64-bit integer, as the server serves and reads them.
        let schema = field_type_to_json_schema(&FieldType::parse("BigInt"));
        assert_eq!(schema, serde_json::json!({ "type": "string", "format": "int64" }));

        let schema = field_type_to_json_schema(&FieldType::list(FieldType::Int));
        assert_eq!(schema, serde_json::json!({ "type": "array", "items": { "type": "integer" } }));
    }

    #[test]
    fn test_arguments_to_json_schema() {
        let args = vec![
            ArgumentDefinition::new("id", FieldType::Id),
            ArgumentDefinition::optional("name", FieldType::String),
        ];

        let schema = arguments_to_json_schema(&args);
        let props = schema.get("properties").unwrap().as_object().unwrap();
        assert!(props.contains_key("id"));
        assert!(props.contains_key("name"));

        let required = schema.get("required").unwrap().as_array().unwrap();
        assert_eq!(required.len(), 1);
        assert_eq!(required[0], "id");
    }

    /// A parameter filled from the request's `where` is not a GraphQL argument, so
    /// a query's tool does not take it: the agent sets it through `where`.
    #[test]
    fn a_tool_does_not_take_a_parameter_filled_from_where() {
        use fraiseql_core::schema::{
            ArgumentDefinition, BoundOperator, CompiledSchema, FieldDefinition, QueryDefinition,
            TypeDefinition, WhereBoundParameter,
        };

        use super::super::tools::schema_to_tools;

        let mut event = TypeDefinition::new("Event", "v_event");
        event.fields = vec![
            FieldDefinition::new("id", FieldType::Id),
            FieldDefinition::new("date", FieldType::Date),
        ];
        let mut schema = CompiledSchema {
            types: vec![event],
            ..CompiledSchema::default()
        };
        let mut events = QueryDefinition::new("events", "Event")
            .returning_list()
            .with_sql_source_function("fn_events");
        events.arguments.push(ArgumentDefinition::optional("grain", FieldType::String));
        events.where_bound.push(WhereBoundParameter {
            argument: ArgumentDefinition::optional("dateFrom", FieldType::Date),
            field:    "date".to_string(),
            operator: BoundOperator::Gte,
            position: 1,
        });
        schema.queries.push(events);
        schema.build_indexes();

        let tools = schema_to_tools(&schema, &make_config(vec![], vec![]));
        let tool = tools.iter().find(|t| t.name == "events").unwrap();
        let input = serde_json::to_string(&tool.input_schema).unwrap();
        assert!(input.contains("grain"), "the fixture's argument is taken: {input}");
        assert!(!input.contains("dateFrom"), "{input}");
    }
}

mod handler_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

    use super::super::handler::extract_bearer;

    #[test]
    fn extract_bearer_returns_token_for_well_formed_header() {
        let mut headers = http::HeaderMap::new();
        headers.insert(http::header::AUTHORIZATION, "Bearer abc.def.ghi".parse().unwrap());
        assert_eq!(extract_bearer(&headers), Some("abc.def.ghi".to_string()));
    }

    #[test]
    fn extract_bearer_none_when_header_missing() {
        assert_eq!(extract_bearer(&http::HeaderMap::new()), None);
    }

    #[test]
    fn extract_bearer_none_for_non_bearer_scheme() {
        let mut headers = http::HeaderMap::new();
        headers.insert(http::header::AUTHORIZATION, "Basic dXNlcjpwYXNz".parse().unwrap());
        assert_eq!(extract_bearer(&headers), None);
    }

    /// A value that is not visible ASCII is no credential, as another scheme is: the
    /// credential gate refuses it with the words it gives a request carrying none.
    #[test]
    fn extract_bearer_none_for_a_value_that_is_not_visible_ascii() {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::AUTHORIZATION,
            http::HeaderValue::from_bytes(b"Bearer t\xf6ken").unwrap(),
        );
        assert_eq!(extract_bearer(&headers), None);
    }

    #[test]
    fn extract_bearer_none_for_empty_token() {
        let mut headers = http::HeaderMap::new();
        headers.insert(http::header::AUTHORIZATION, "Bearer    ".parse().unwrap());
        assert_eq!(extract_bearer(&headers), None);
    }
}

/// **Reproduction (GHSA-7482-9g53-rj7f).** MCP validated a Bearer token's signature and
/// expiry, and never asked the revocation store: a token revoked by `/auth/revoke` kept
/// working here until it expired.
mod revocation_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

    use std::sync::Arc;

    use fraiseql_core::{
        runtime::Executor,
        schema::{CompiledSchema, McpConfig},
    };
    use fraiseql_test_utils::failing_adapter::FailingAdapter;

    use crate::{
        mcp::handler::{FraiseQLMcpService, McpTokenValidator},
        routes::graphql::AppState,
        testing::idp::TestIdp,
        token_revocation::{InMemoryRevocationStore, RevocationStore, TokenRevocationManager},
    };

    const REFUSAL: &str = crate::admission::TOKEN_REVOKED;

    /// The text of a tool call made with `jti`'s token, against a store that revoked
    /// `revoked`.
    async fn call(jti: &str, revoked: &str) -> String {
        let idp = TestIdp::start().await;
        let store = Arc::new(InMemoryRevocationStore::new());
        store.revoke(revoked, 3600).await.unwrap();
        let manager = Arc::new(TokenRevocationManager::new(store, false, false, 3600));
        let executor =
            Arc::new(Executor::new(CompiledSchema::default(), Arc::new(FailingAdapter::new())));
        let state = AppState::new(executor).with_revocation_manager(manager);
        let service = FraiseQLMcpService::new(state, McpConfig::default())
            .with_token_validator(Some(McpTokenValidator::Oidc(idp.validator(true))));
        let result = service
            .call_tool_authenticated(
                "no_such_tool",
                None,
                Some(idp.token("alice", jti)),
                "req-1".to_string(),
                &http::HeaderMap::new(),
            )
            .await;
        result
            .content
            .iter()
            .filter_map(|c| c.as_text().map(|t| t.text.clone()))
            .collect()
    }

    #[tokio::test]
    async fn a_revoked_token_is_refused() {
        assert_eq!(call("j-revoked", "j-revoked").await, REFUSAL);
    }

    /// The control: the same token, not revoked, is authenticated, and the call goes
    /// on to fail for its own reason (the tool does not exist).
    #[tokio::test]
    async fn a_live_token_is_admitted() {
        let text = call("j-live", "j-revoked").await;
        assert_ne!(text, REFUSAL, "{text}");
    }
}

/// #967: Resources and Prompts.
///
/// The load-bearing property is not the shape of the advertisement — it is that
/// all three surfaces are derived from **one** allowlist, so a Resource can never
/// name an operation `tools/call` would refuse to run, and `read_resource`'s
/// execution goes through the tool seam rather than beside it.
mod resource_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

    use fraiseql_core::schema::{
        ArgumentDefinition, CompiledSchema, FieldDefinition, FieldType, McpConfig,
        MutationDefinition, QueryDefinition, TypeDefinition, VectorConfig,
    };

    use super::super::resources::{
        query_name_from_uri, render_prompt, schema_to_prompts, schema_to_resource_templates,
        schema_to_resources,
    };

    /// Two queries (one vector-backed, one not) and one mutation.
    fn schema() -> CompiledSchema {
        let mut s = CompiledSchema::new();

        let mut user = TypeDefinition::new("User", "v_user");
        user.fields.push(FieldDefinition::new("id", FieldType::Id));
        user.fields.push(FieldDefinition::new("name", FieldType::String));
        s.types.push(user);

        let mut doc = TypeDefinition::new("Doc", "v_doc");
        doc.fields.push(FieldDefinition::new("id", FieldType::Id));
        let mut embedding = FieldDefinition::new("embedding", FieldType::Vector);
        embedding.vector_config = Some(VectorConfig {
            dimensions: 3,
            ..VectorConfig::default()
        });
        doc.fields.push(embedding);
        s.types.push(doc);

        let mut users = QueryDefinition::new("users", "User").returning_list();
        users.description = Some("Every registered user".to_string());
        users.sql_source = Some("v_user".to_string());
        s.queries.push(users);

        let mut docs = QueryDefinition::new("docs", "Doc").returning_list();
        docs.sql_source = Some("v_doc".to_string());
        s.queries.push(docs);

        let mut create = MutationDefinition::new("createUser", "User");
        create.description = Some("Register a user".to_string());
        create.arguments = vec![ArgumentDefinition::new("name", FieldType::String)];
        s.mutations.push(create);

        s.build_indexes();
        s
    }

    fn config() -> McpConfig {
        McpConfig {
            enabled: true,
            ..McpConfig::default()
        }
    }

    /// Queries are Resources; mutations are not.
    ///
    /// `resources/read` is a read verb in every client that speaks MCP. A mutation
    /// advertised as a Resource would be a write behind a verb that promises
    /// otherwise, whatever `read_only` is set to.
    #[test]
    fn resources_are_the_queries_and_never_the_mutations() {
        let resources = schema_to_resources(&schema(), &config());
        let names: Vec<&str> = resources.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["users", "docs"], "queries only: {names:?}");
        assert_eq!(resources[0].uri, "fraiseql://query/users");
        assert_eq!(
            resources[0].description.as_deref(),
            Some("Every registered user"),
            "the authored description is used when there is one"
        );
        assert!(
            resources[1].description.as_deref().is_some_and(|d| d.contains("docs")),
            "and a query with none still gets one: {:?}",
            resources[1].description
        );
    }

    /// The allowlist governs the Resource list, not just the tool list.
    ///
    /// A Resource naming an operation `exclude` withholds would be an existence
    /// oracle for exactly the names an operator chose to hide, and reading it
    /// would be a second door around `resolve_tool` (#808).
    #[test]
    fn the_allowlist_governs_resources_and_prompts_too() {
        let hidden = McpConfig {
            exclude: vec!["users".to_string()],
            ..config()
        };
        let resources = schema_to_resources(&schema(), &hidden);
        assert!(
            resources.iter().all(|r| r.name != "users"),
            "an excluded query is not advertised as a Resource"
        );
        let prompts = schema_to_prompts(&schema(), &hidden);
        assert!(prompts.iter().all(|p| p.name != "users"), "nor described as a Prompt");
        // …and `render_prompt` refuses it, indistinguishably from a name that
        // does not exist.
        assert!(render_prompt("users", None, &schema(), &hidden).is_none());
        assert!(render_prompt("nosuchthing", None, &schema(), &hidden).is_none());
    }

    /// `read_only` removes mutations from every surface at once, because all three
    /// read the same exposed set.
    #[test]
    fn read_only_removes_the_mutation_from_the_prompt_list() {
        let ro = McpConfig {
            read_only: true,
            ..config()
        };
        let prompts = schema_to_prompts(&schema(), &ro);
        assert!(
            prompts.iter().all(|p| p.name != "createUser"),
            "read_only withholds the mutation from Prompts as it does from tools"
        );
        assert!(render_prompt("createUser", None, &schema(), &ro).is_none());
    }

    /// Only the vector-backed query gets a similarity-search template.
    #[test]
    fn only_a_vector_backed_query_gets_a_similarity_template() {
        let templates = schema_to_resource_templates(&schema(), &config());
        assert_eq!(templates.len(), 1, "one template: {templates:?}");
        assert!(templates[0].name.starts_with("docs"), "{:?}", templates[0].name);
        assert!(
            templates[0].uri_template.contains("nearest"),
            "the template names the argument that makes it a search: {:?}",
            templates[0].uri_template
        );
    }

    /// The URI parser accepts exactly one shape.
    ///
    /// Anything else is refused rather than normalised: the returned name is
    /// looked up by exact match in the exposed set, so a parser that trimmed a
    /// path or dropped a query string would be inventing a name the caller did
    /// not send.
    #[test]
    fn the_uri_parser_accepts_one_path_segment_and_nothing_else() {
        assert_eq!(query_name_from_uri("fraiseql://query/users"), Some("users"));
        for bad in [
            "fraiseql://query/",
            "fraiseql://query/users/extra",
            "fraiseql://query/users?limit=1",
            "fraiseql://query/users#frag",
            "fraiseql://mutation/createUser",
            "file:///etc/passwd",
            "users",
        ] {
            assert!(query_name_from_uri(bad).is_none(), "must refuse {bad:?}");
        }
    }

    /// A Prompt carries the operation's arguments, with required-ness taken from
    /// nullability.
    #[test]
    fn a_prompt_describes_the_operations_arguments() {
        let prompts = schema_to_prompts(&schema(), &config());
        let create = prompts.iter().find(|p| p.name == "createUser").expect("mutation prompt");
        assert_eq!(create.description.as_deref(), Some("Register a user"));
        let args = create.arguments.as_ref().expect("createUser takes an argument");
        assert_eq!(args[0].name, "name");
        assert_eq!(args[0].required, Some(true), "a non-nullable argument is required");
    }

    /// The rendered message names the tool and its arguments, in a stable order.
    ///
    /// Stable because an agent's behaviour has to be reproducible: iterating a
    /// map would render the same request differently between runs.
    #[test]
    fn a_rendered_prompt_is_stable_and_names_the_tool() {
        let mut args = serde_json::Map::new();
        args.insert("zeta".to_string(), serde_json::json!(1));
        args.insert("alpha".to_string(), serde_json::json!("x"));

        let (_, messages) =
            render_prompt("createUser", Some(&args), &schema(), &config()).expect("renders");
        let text = format!("{:?}", messages[0]);
        assert!(text.contains("createUser"), "{text}");
        let alpha = text.find("alpha").expect("alpha present");
        let zeta = text.find("zeta").expect("zeta present");
        assert!(alpha < zeta, "arguments render in sorted order, not map order: {text}");
    }
}

/// GHSA-9pj6-vhgr-3mwh: rmcp's Streamable HTTP transport allocated a session for a POST
/// before validating it, and never released it when the body was not an `initialize`. Every
/// such request — no credentials needed, since FraiseQL authenticates inside the session — left
/// one entry in the session table for the life of the process.
mod http_transport_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

    use std::sync::Arc;

    use axum::body::Body;
    use fraiseql_core::{runtime::Executor, schema::CompiledSchema};
    use fraiseql_test_utils::failing_adapter::FailingAdapter;
    use http::{Request, StatusCode};
    use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
    use tower::ServiceExt;

    use super::super::{
        McpConfig,
        handler::{FraiseQLMcpService, McpTokenValidator},
        http::{CREDENTIAL_REQUIRED, McpAuth, McpCredentialGate, mcp_router},
    };
    use crate::{
        admission::{INVALID_API_KEY, TOKEN_EXPIRED, TOKEN_INVALID, TOKEN_REVOKED},
        routes::graphql::AppState,
        testing::idp::TestIdp,
        token_revocation::{InMemoryRevocationStore, RevocationStore, TokenRevocationManager},
    };

    const PATH: &str = "/mcp";
    const STATIC_KEY: &str = "mcp-endpoint-static-key";
    const ACCOUNT_SECRET: &str = "mcp-endpoint-account-secret";
    const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#;

    /// What a deployment's endpoint resolves credentials against: an API key, a service
    /// account, and a store of ended sessions the test can end one in.
    struct Endpoint {
        state:      AppState,
        revocation: Arc<TokenRevocationManager>,
    }

    fn endpoint() -> Endpoint {
        let executor = Arc::new(Executor::read_only(
            CompiledSchema::default(),
            Arc::new(FailingAdapter::new()),
        ));
        let store: Arc<dyn RevocationStore> = Arc::new(InMemoryRevocationStore::new());
        let revocation = Arc::new(TokenRevocationManager::new(store, false, false, 86_400));
        let mut state = AppState::new(executor).with_api_key_authenticator(Arc::new(
            crate::api_key::static_key_authenticator(STATIC_KEY),
        ));
        state.service_account_authenticator =
            Some(crate::service_account::one_account_authenticator(ACCOUNT_SECRET));
        state.revocation_manager = Some(Arc::clone(&revocation));
        Endpoint { state, revocation }
    }

    /// The router `mount_mcp` mounts, under `auth`.
    fn router(
        endpoint: &Endpoint,
        sessions: &Arc<LocalSessionManager>,
        auth: McpAuth,
    ) -> axum::Router {
        let state = endpoint.state.clone();
        mcp_router(
            PATH,
            move || FraiseQLMcpService::new(state.clone(), McpConfig::default()),
            Arc::clone(sessions),
            auth,
        )
    }

    /// The router of a deployment with `require_auth`, its bearer tokens issued by `idp`.
    fn required(
        endpoint: &Endpoint,
        idp: &TestIdp,
        sessions: &Arc<LocalSessionManager>,
    ) -> axum::Router {
        router(
            endpoint,
            sessions,
            McpAuth::Required(Arc::new(McpCredentialGate::new(
                endpoint.state.clone(),
                McpTokenValidator::Oidc(idp.validator(true)),
            ))),
        )
    }

    fn post(host: &str, body: &str, credential: Option<(&str, String)>) -> Request<Body> {
        let mut request = Request::post(PATH)
            .header("host", host)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        if let Some((name, value)) = credential {
            request = request.header(name, value);
        }
        request.body(Body::from(body.to_owned())).unwrap()
    }

    fn bearer(token: &str) -> Option<(&'static str, String)> {
        Some(("authorization", format!("Bearer {token}")))
    }

    async fn session_count(sessions: &LocalSessionManager) -> usize {
        sessions.sessions.read().await.len()
    }

    /// Status, `WWW-Authenticate` and body of `request` sent to `router`.
    async fn send(
        router: axum::Router,
        request: Request<Body>,
    ) -> (StatusCode, Option<String>, String) {
        let response = router.oneshot(request).await.unwrap();
        let status = response.status();
        let challenge = response
            .headers()
            .get(http::header::WWW_AUTHENTICATE)
            .map(|v| v.to_str().unwrap().to_owned());
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, challenge, String::from_utf8_lossy(&body).into_owned())
    }

    /// Every method a client can send, and the transport's two other requests (the event
    /// stream and the end of a session). Each is refused without a credential, before
    /// the transport reads it: an `initialize` opened a session, and a `tools/list`
    /// named every tool, to a caller with no credential at all.
    #[tokio::test]
    async fn every_request_without_a_credential_is_refused_and_opens_nothing() {
        let idp = TestIdp::start().await;
        let endpoint = endpoint();
        let sessions = Arc::new(LocalSessionManager::default());
        let methods = [
            "initialize",
            "notifications/initialized",
            "ping",
            "tools/list",
            "tools/call",
            "resources/list",
            "resources/templates/list",
            "resources/read",
            "prompts/list",
            "prompts/get",
            "completion/complete",
            "logging/setLevel",
        ];
        for method in methods {
            let body = if method == "initialize" {
                INITIALIZE.to_owned()
            } else {
                format!(r#"{{"jsonrpc":"2.0","id":1,"method":"{method}","params":{{}}}}"#)
            };
            let (status, challenge, text) =
                send(required(&endpoint, &idp, &sessions), post("localhost", &body, None)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method}: {text}");
            assert_eq!(challenge.as_deref(), Some("Bearer"), "{method}");
            assert_eq!(text, CREDENTIAL_REQUIRED, "{method}");
        }
        for request in [
            Request::get(PATH)
                .header("accept", "text/event-stream")
                .body(Body::empty())
                .unwrap(),
            Request::delete(PATH)
                .header("mcp-session-id", "any")
                .body(Body::empty())
                .unwrap(),
        ] {
            let method = request.method().clone();
            let (status, _, text) = send(required(&endpoint, &idp, &sessions), request).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method}: {text}");
        }
        assert_eq!(session_count(&sessions).await, 0, "a refused request opened a session");
    }

    /// A credential that does not resolve is refused with the words every transport uses.
    #[tokio::test]
    async fn a_credential_that_does_not_resolve_is_refused_by_its_class() {
        let idp = TestIdp::start().await;
        let endpoint = endpoint();
        let sessions = Arc::new(LocalSessionManager::default());
        let now = fraiseql_time::Timestamp::now().as_second();
        let expired = idp.mint(&idp.claims("alice").set("iat", now - 7200).set("exp", now - 3600));
        let ended = idp.mint(&idp.claims("bob"));
        endpoint.revocation.revoke_all_for_user("bob").await.unwrap();
        let cases = [
            ("garbage bearer", bearer("not-a-token"), TOKEN_INVALID),
            ("expired bearer", bearer(&expired), TOKEN_EXPIRED),
            ("ended session", bearer(&ended), TOKEN_REVOKED),
            ("unknown API key", Some(("x-api-key", "wrong-key".to_owned())), INVALID_API_KEY),
        ];
        for (what, credential, words) in cases {
            let (status, challenge, text) = send(
                required(&endpoint, &idp, &sessions),
                post("localhost", INITIALIZE, credential),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{what}: {text}");
            assert_eq!(challenge.as_deref(), Some("Bearer"), "{what}");
            assert_eq!(text, words, "{what}");
        }
        assert_eq!(session_count(&sessions).await, 0);
    }

    /// An `Authorization` header that is not a bearer credential is refused as malformed, as
    /// on every other door, and recorded once, naming no principal; an API key beside it
    /// does not open the endpoint, and no session is opened.
    #[tokio::test]
    async fn a_header_that_is_not_a_bearer_credential_is_refused_as_malformed() {
        use crate::admission::audit::captured;

        let idp = TestIdp::start().await;
        let endpoint = endpoint();
        let sessions = Arc::new(LocalSessionManager::default());
        for value in ["Basic dXNlcjpwYXNz", "Bearer ", "bearer x"] {
            for key in [None, Some(STATIC_KEY)] {
                let mut request =
                    post("localhost", INITIALIZE, Some(("authorization", value.to_owned())));
                if let Some(key) = key {
                    request.headers_mut().insert("x-api-key", key.parse().unwrap());
                }
                captured::take_entries();
                let (status, challenge, text) =
                    send(required(&endpoint, &idp, &sessions), request).await;
                let entries = captured::take_entries();
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{value} {key:?}: {text}");
                assert_eq!(challenge.as_deref(), Some("Bearer error=\"invalid_request\""));
                assert_eq!(text, super::super::http::MALFORMED, "{value} {key:?}");
                assert_eq!(entries.len(), 1, "{value} {key:?}: {entries:?}");
                assert_eq!(entries[0].operation, "authenticate", "{entries:?}");
                assert_eq!(
                    entries[0].error_message.as_deref(),
                    Some(super::super::http::MALFORMED),
                    "{entries:?}"
                );
                assert_eq!(entries[0].subject, None, "{entries:?}");
            }
        }
        assert_eq!(session_count(&sessions).await, 0, "a refused request opened a session");
    }

    /// The refusal does not touch a caller that has a credential: a bearer token, a static
    /// API key and a service-account secret each open exactly one session.
    #[tokio::test]
    async fn a_credential_that_resolves_reaches_the_transport() {
        let idp = TestIdp::start().await;
        let endpoint = endpoint();
        let token = idp.mint(&idp.claims("alice"));
        for (what, credential) in [
            ("bearer token", bearer(&token)),
            ("static API key", Some(("x-api-key", STATIC_KEY.to_owned()))),
            ("service account", Some(("x-api-key", ACCOUNT_SECRET.to_owned()))),
        ] {
            let sessions = Arc::new(LocalSessionManager::default());
            let (status, _, text) = send(
                required(&endpoint, &idp, &sessions),
                post("localhost", INITIALIZE, credential),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{what}: {text}");
            assert_eq!(session_count(&sessions).await, 1, "{what}");
        }
    }

    /// Without `require_auth` (development only) the endpoint asks for no credential.
    #[tokio::test]
    async fn without_require_auth_no_credential_is_asked_for() {
        let endpoint = endpoint();
        let sessions = Arc::new(LocalSessionManager::default());
        let (status, _, text) =
            send(router(&endpoint, &sessions, McpAuth::Open), post("localhost", INITIALIZE, None))
                .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(session_count(&sessions).await, 1);
    }

    /// Without `require_auth` but with a token validator, a bearer token sent is validated:
    /// an absent header is served, but an `Authorization` header that is not a bearer
    /// credential is refused as malformed, as on every door that validates one, and recorded
    /// once, naming no principal. The caller is never served as anonymous. The refusal is at
    /// the mount, so it holds whatever the method, and for the transport's event stream and
    /// end of a session too.
    #[tokio::test]
    async fn a_validating_plane_without_require_auth_refuses_a_header_that_is_not_a_bearer() {
        use crate::admission::audit::captured;

        let endpoint = endpoint();
        let sessions = Arc::new(LocalSessionManager::default());
        let values: [&[u8]; 3] = [b"Basic x", b"Bearer", b"Bearer t\x80ken"];
        let tools_list = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#;
        let mut requests: Vec<(&[u8], String, Request<Body>)> = values
            .into_iter()
            .flat_map(|value| [INITIALIZE, tools_list].map(|body| (value, body)))
            .map(|(value, body)| (value, body.to_owned(), post("localhost", body, None)))
            .collect();
        requests.push((
            b"Basic x",
            "GET".to_owned(),
            Request::get(PATH)
                .header("host", "localhost")
                .header("accept", "text/event-stream")
                .body(Body::empty())
                .unwrap(),
        ));
        requests.push((
            b"Basic x",
            "DELETE".to_owned(),
            Request::delete(PATH)
                .header("host", "localhost")
                .header("mcp-session-id", "any")
                .body(Body::empty())
                .unwrap(),
        ));
        for (value, what, mut request) in requests {
            let shown = format!("{} {what}", String::from_utf8_lossy(value));
            request
                .headers_mut()
                .insert(http::header::AUTHORIZATION, http::HeaderValue::from_bytes(value).unwrap());
            captured::take_entries();
            let (status, challenge, text) = send(
                router(&endpoint, &sessions, McpAuth::Optional(Arc::new(endpoint.state.clone()))),
                request,
            )
            .await;
            let records: Vec<_> = captured::take_entries()
                .iter()
                .map(|e| {
                    (
                        format!("{}@{}", e.event_type.as_str(), e.operation),
                        e.error_message.clone(),
                        e.subject.clone(),
                    )
                })
                .collect();
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{shown}: {text}");
            assert_eq!(challenge.as_deref(), Some("Bearer error=\"invalid_request\""), "{shown}");
            assert_eq!(text, super::super::http::MALFORMED, "{shown}");
            assert_eq!(
                records,
                [(
                    "auth_failure@authenticate".to_owned(),
                    Some(super::super::http::MALFORMED.to_owned()),
                    None
                )],
                "{shown}"
            );
        }
        assert_eq!(session_count(&sessions).await, 0, "a refused request opened a session");
        let (status, _, text) = send(
            router(&endpoint, &sessions, McpAuth::Optional(Arc::new(endpoint.state.clone()))),
            post("localhost", INITIALIZE, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "no header: {text}");
        assert_eq!(session_count(&sessions).await, 1);
    }

    /// With no token validator the plane reads no credential, as `/graphql` without `[auth]`
    /// does: whatever `Authorization` header is sent, the request is served, and nothing is
    /// recorded.
    #[tokio::test]
    async fn a_plane_without_a_validator_reads_no_authorization_header() {
        use crate::admission::audit::captured;

        let endpoint = endpoint();
        let sessions = Arc::new(LocalSessionManager::default());
        captured::take_entries();
        let (status, _, text) = send(
            router(&endpoint, &sessions, McpAuth::Open),
            post("localhost", INITIALIZE, Some(("authorization", "Basic x".to_owned()))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(session_count(&sessions).await, 1);
        assert!(captured::take_entries().is_empty());
    }

    /// A deployment is reached by its own hostname, and a tenant by its domain (the `Host`
    /// tenant resolution in docs/mcp.md). rmcp's default `allowed_hosts` is loopback only,
    /// so every such request was refused with 403 before reaching FraiseQL.
    #[tokio::test]
    async fn a_request_addressed_to_the_deployments_hostname_is_served() {
        let idp = TestIdp::start().await;
        let endpoint = endpoint();
        let sessions = Arc::new(LocalSessionManager::default());
        let token = idp.mint(&idp.claims("alice"));
        for host in [
            "api.example.com",
            "tenant-a.example.com:8443",
            "10.0.0.5:8000",
        ] {
            let (status, _, text) =
                send(required(&endpoint, &idp, &sessions), post(host, INITIALIZE, bearer(&token)))
                    .await;
            assert_eq!(status, StatusCode::OK, "Host: {host}: {text}");
        }
    }

    /// Without `require_auth` (development only) nothing but the `Host` check stands between
    /// a DNS-rebinding page and the endpoint, so it keeps rmcp's loopback allowlist.
    #[tokio::test]
    async fn without_require_auth_only_a_loopback_host_is_served() {
        let endpoint = endpoint();
        let sessions = Arc::new(LocalSessionManager::default());
        let open = router(&endpoint, &sessions, McpAuth::Open);
        let (local, _, _) = send(open.clone(), post("localhost", INITIALIZE, None)).await;
        assert_eq!(local, StatusCode::OK);
        let (rebound, _, _) = send(open, post("attacker.example", INITIALIZE, None)).await;
        assert_eq!(rebound, StatusCode::FORBIDDEN);
    }

    /// A request that passes the credential check and is then refused by the transport's
    /// body validation allocates nothing. Authenticated, so that it reaches that validation.
    #[tokio::test]
    async fn a_non_initialize_request_without_a_session_leaves_no_session_behind() {
        let idp = TestIdp::start().await;
        let endpoint = endpoint();
        let sessions = Arc::new(LocalSessionManager::default());
        let token = idp.mint(&idp.claims("alice"));
        for id in 0..50 {
            let (status, _, _) = send(
                required(&endpoint, &idp, &sessions),
                post(
                    "localhost",
                    &format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/list"}}"#),
                    bearer(&token),
                ),
            )
            .await;
            assert!(
                status.is_client_error() && status != StatusCode::UNAUTHORIZED,
                "expected the transport's own 4xx refusal, got {status}"
            );
        }
        assert_eq!(
            session_count(&sessions).await,
            0,
            "each refused request left a session in the table (GHSA-9pj6-vhgr-3mwh)"
        );
    }
}

/// A tool call is identified by the same credentials as `/graphql`: a service-account
/// secret, a static API key or a bearer token. Each refusal is worded as every transport
/// words it.
mod credential_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

    use std::sync::Arc;

    use fraiseql_core::{
        db::types::JsonbValue,
        runtime::Executor,
        schema::{FieldType, McpConfig},
    };
    use fraiseql_test_utils::{
        failing_adapter::FailingAdapter,
        schema_builder::{TestFieldBuilder, TestQueryBuilder, TestSchemaBuilder, TestTypeBuilder},
    };
    use rmcp::model::CallToolResult;

    use crate::{
        admission::{INVALID_API_KEY, TOKEN_EXPIRED, TOKEN_INVALID},
        mcp::handler::{FraiseQLMcpService, McpTokenValidator},
        routes::graphql::AppState,
        service_account::AMBIGUOUS_CREDENTIALS,
        testing::idp::TestIdp,
    };

    const STATIC_KEY: &str = "mcp-static-key";
    const ACCOUNT_SECRET: &str = "mcp-account-secret";

    /// An MCP service whose `users` tool requires an authenticated caller, its bearer
    /// tokens checked by `validator`.
    fn service_with(validator: McpTokenValidator) -> FraiseQLMcpService {
        let schema = TestSchemaBuilder::new()
            .with_type(
                TestTypeBuilder::new("User", "v_users")
                    .with_field(TestFieldBuilder::new("id", FieldType::Int).build())
                    .build(),
            )
            .with_query(
                TestQueryBuilder::new("users", "User")
                    .returns_list(true)
                    .with_sql_source("v_users")
                    .build(),
            )
            .build();
        let adapter = FailingAdapter::new()
            .with_response("v_users", vec![JsonbValue::new(serde_json::json!({ "id": 1 }))]);
        let executor = Arc::new(Executor::new(schema, Arc::new(adapter)));
        let api_keys = crate::api_key::static_key_authenticator(STATIC_KEY);
        let accounts = Some(crate::service_account::one_account_authenticator(ACCOUNT_SECRET));
        let mut state = AppState::new(executor).with_api_key_authenticator(Arc::new(api_keys));
        state.service_account_authenticator = accounts;
        FraiseQLMcpService::new(
            state,
            McpConfig {
                enabled: true,
                require_auth: true,
                ..McpConfig::default()
            },
        )
        .with_token_validator(Some(validator))
    }

    /// The service with bearer tokens issued by `idp`.
    fn service(idp: &TestIdp) -> FraiseQLMcpService {
        service_with(McpTokenValidator::Oidc(idp.validator(true)))
    }

    /// A token from `idp` that expired an hour ago.
    fn expired_token(idp: &TestIdp) -> String {
        let now = fraiseql_time::Timestamp::now().as_second();
        idp.mint(&idp.claims("alice").set("iat", now - 7200).set("exp", now - 3600))
    }

    /// A `users` call to `service` with `token` as the bearer and `api_key` as `x-api-key`.
    async fn call_on(
        service: FraiseQLMcpService,
        token: Option<String>,
        api_key: Option<&str>,
    ) -> CallToolResult {
        let mut headers = http::HeaderMap::new();
        if let Some(key) = api_key {
            headers.insert("x-api-key", key.parse().unwrap());
        }
        service
            .call_tool_authenticated("users", None, token, "req-1".to_string(), &headers)
            .await
    }

    /// A `users` call to the service `idp` issues tokens for.
    async fn call_as(
        idp: &TestIdp,
        token: Option<String>,
        api_key: Option<&str>,
    ) -> CallToolResult {
        call_on(service(idp), token, api_key).await
    }

    fn text(result: &CallToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(|c| c.as_text().map(|t| t.text.clone()))
            .collect()
    }

    #[tokio::test]
    async fn a_service_account_secret_is_admitted_as_its_account() {
        let idp = TestIdp::start().await;
        let result = call_as(&idp, None, Some(ACCOUNT_SECRET)).await;
        assert_ne!(result.is_error, Some(true), "{}", text(&result));
    }

    #[tokio::test]
    async fn a_static_api_key_is_admitted_as_its_principal() {
        let idp = TestIdp::start().await;
        let result = call_as(&idp, None, Some(STATIC_KEY)).await;
        assert_ne!(result.is_error, Some(true), "{}", text(&result));
    }

    #[tokio::test]
    async fn an_api_key_that_matches_none_is_refused() {
        let idp = TestIdp::start().await;
        assert_eq!(text(&call_as(&idp, None, Some("not-a-key")).await), INVALID_API_KEY);
    }

    #[tokio::test]
    async fn a_bearer_beside_a_service_account_secret_is_refused_as_ambiguous() {
        let idp = TestIdp::start().await;
        let bearer = idp.token("alice", "jti-ambiguous");
        crate::admission::audit::captured::take_entries();
        assert_eq!(
            text(&call_as(&idp, Some(bearer), Some(ACCOUNT_SECRET)).await),
            AMBIGUOUS_CREDENTIALS
        );
        // Recorded at the step every transport records a credential refusal at.
        let records: Vec<_> = crate::admission::audit::captured::take_entries()
            .iter()
            .map(|e| {
                format!("{}@{}/{}", e.event_type.as_str(), e.operation, e.secret_type.as_str())
            })
            .collect();
        assert_eq!(records, ["auth_failure@authenticate/service_account"]);
    }

    #[tokio::test]
    async fn an_expired_or_invalid_token_is_refused_in_the_shared_words() {
        let idp = TestIdp::start().await;
        assert_eq!(text(&call_as(&idp, Some(expired_token(&idp)), None).await), TOKEN_EXPIRED);
        assert_eq!(
            text(&call_as(&idp, Some("not.a.token".to_string()), None).await),
            TOKEN_INVALID
        );
    }

    /// Every principal an MCP call admits carries the transport it arrived on, which the
    /// change log records (#376): one from a bearer token and one from a service account.
    #[tokio::test]
    async fn every_admitted_principal_records_the_mcp_transport() {
        let idp = TestIdp::start().await;
        let mut secret = http::HeaderMap::new();
        secret.insert("x-api-key", ACCOUNT_SECRET.parse().unwrap());
        let bearer = idp.token("alice", "jti-transport");
        for (token, headers) in [(Some(bearer), http::HeaderMap::new()), (None, secret)] {
            let admitted = service(&idp)
                .admit(token, "req-1".to_string(), &headers, None)
                .await
                .map_err(|refused| text(&refused))
                .unwrap();
            let transport = admitted.security_context().and_then(|ctx| ctx.transport());
            assert_eq!(transport, Some("mcp"));
        }
    }

    /// The control: a valid bearer token is admitted, so the refusals above are the
    /// credentials', not the fixture's.
    #[tokio::test]
    async fn a_valid_bearer_token_is_admitted() {
        let idp = TestIdp::start().await;
        let result = call_as(&idp, Some(idp.token("alice", "jti-valid")), None).await;
        assert_ne!(result.is_error, Some(true), "{}", text(&result));
    }
}

/// An engine error reaches an agent as `/graphql` renders it, an `errors` array, so a
/// refusal by rule names its identifier, and a server fault still carries none of the
/// database's text under an enabled sanitizer.
mod engine_error_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

    use fraiseql_error::FraiseQLError;
    use serde_json::{Value, json};

    use crate::config::error_sanitization::{ErrorSanitizationConfig, ErrorSanitizer};

    fn rendered(error: &FraiseQLError) -> Value {
        let sanitizer = ErrorSanitizer::new(ErrorSanitizationConfig {
            enabled: true,
            ..ErrorSanitizationConfig::default()
        });
        serde_json::from_str(&super::super::handler::sanitize(&sanitizer, error)).unwrap()
    }

    #[test]
    fn a_refusal_by_rule_names_its_identifier() {
        let body = rendered(&FraiseQLError::Refused {
            identifier: "region".into(),
        });
        assert_eq!(body.pointer("/errors/0/code"), Some(&json!("FORBIDDEN")), "{body}");
        assert_eq!(body.pointer("/errors/0/message"), Some(&json!("Access denied")), "{body}");
        assert_eq!(body.pointer("/errors/0/extensions/identifier"), Some(&json!("region")));
    }

    #[test]
    fn a_server_fault_keeps_the_database_text_on_the_server() {
        let body = rendered(&FraiseQLError::Database {
            message:    "relation app.tb_secret does not exist".into(),
            sql_state:  Some("42P01".into()),
            constraint: None,
        });
        assert_eq!(body.pointer("/errors/0/code"), Some(&json!("DATABASE_ERROR")), "{body}");
        assert!(!body.to_string().contains("tb_secret"), "{body}");
        assert!(!body.to_string().contains("42P01"), "{body}");
    }
}
