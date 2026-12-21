#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable
#![allow(clippy::wildcard_imports)] // Reason: test modules use wildcard imports for conciseness

mod analyze_tests {
    use super::super::analyze::*;

    #[test]
    fn test_analyze_nonexistent_file() {
        let result = run("/nonexistent/schema.json");
        assert!(result.is_err(), "expected Err for nonexistent schema file, got: {result:?}");
    }
}

mod cost_tests {
    use super::super::cost::*;

    #[test]
    fn test_cost_simple_query() {
        let query = "query { users { id } }";
        let result = run(query);

        let cmd_result = result.unwrap_or_else(|e| panic!("expected Ok for simple query: {e}"));
        assert_eq!(cmd_result.status, "success");
    }

    #[test]
    fn test_cost_invalid_query_fails() {
        let query = "query { invalid {";
        let result = run(query);

        assert!(result.is_err(), "expected Err for invalid query, got: {result:?}");
    }

    #[test]
    fn test_cost_provides_score() {
        let query = "query { users { id name } }";
        let result = run(query);

        let cmd_result = result.unwrap_or_else(|e| panic!("expected Ok for score query: {e}"));

        // Asserted unconditionally. This used to sit inside `if let Some(data)`, so the
        // test passed when the command returned no data at all — the one outcome that
        // would mean the scorer had stopped working.
        let data = cmd_result.data.expect("`cost` must return a payload, not None");
        assert!(
            data["complexity_score"].is_number(),
            "complexity_score must be a number, got: {data}"
        );
    }

    #[test]
    fn test_cost_more_fields_higher_score() {
        let few_fields = run("query { users { id } }").unwrap();
        let many_fields = run("query { users { id name email phone address } }").unwrap();

        let few_score = few_fields
            .data
            .as_ref()
            .and_then(|d| d["complexity_score"].as_u64())
            .unwrap_or(0);
        let many_score = many_fields
            .data
            .as_ref()
            .and_then(|d| d["complexity_score"].as_u64())
            .unwrap_or(0);

        assert!(many_score >= few_score);
    }

    #[test]
    fn test_cost_nested_has_higher_score() {
        let shallow = run("query { users { id } }").unwrap();
        let deep = run("query { users { posts { comments { author } } } }").unwrap();

        let shallow_score =
            shallow.data.as_ref().and_then(|d| d["complexity_score"].as_u64()).unwrap_or(0);
        let deep_score =
            deep.data.as_ref().and_then(|d| d["complexity_score"].as_u64()).unwrap_or(0);

        assert!(deep_score > shallow_score);
    }
}

mod compile_tests {
    use std::collections::HashMap;

    use fraiseql_core::schema::{
        ArgumentDefinition, AutoParams, CompiledSchema, FieldDefinition, FieldDenyPolicy,
        FieldType, InputFieldDefinition, InputObjectDefinition, InputStyle, MutationDefinition,
        MutationOperation, NamingConvention, QueryDefinition, TypeDefinition,
    };

    use super::super::compile::{
        WIDE_FANOUT_THRESHOLD, apply_database_report, emit_ddl_to_dir, field_type_to_pg,
        infer_native_columns_from_arg_types, jsonb_preserve_mismatches, to_snake_case,
        wide_cascade_mutations,
    };
    use crate::schema::{
        SchemaValidator,
        intermediate::{
            IntermediateField, IntermediateQuery, IntermediateSchema, IntermediateType,
        },
    };

    fn mutation_with_fanout(
        name: &str,
        views: &[&str],
        fact_tables: &[&str],
    ) -> MutationDefinition {
        let mut m = MutationDefinition::new(name, "SomeResult");
        m.invalidates_views = views.iter().map(|s| (*s).to_string()).collect();
        m.invalidates_fact_tables = fact_tables.iter().map(|s| (*s).to_string()).collect();
        m
    }

    #[test]
    fn test_wide_cascade_below_threshold_not_flagged() {
        let schema = CompiledSchema {
            mutations: vec![mutation_with_fanout("update", &["tv_user", "tv_post"], &[])],
            ..Default::default()
        };
        assert!(
            wide_cascade_mutations(&schema, WIDE_FANOUT_THRESHOLD).is_empty(),
            "2 targets is below threshold of 3"
        );
    }

    #[test]
    fn test_wide_cascade_at_threshold_flagged() {
        let schema = CompiledSchema {
            mutations: vec![mutation_with_fanout(
                "updateUserWithPosts",
                &["tv_user", "tv_post", "tv_comment"],
                &[],
            )],
            ..Default::default()
        };
        let flagged = wide_cascade_mutations(&schema, WIDE_FANOUT_THRESHOLD);
        assert_eq!(flagged.len(), 1);
        assert_eq!(flagged[0].name, "updateUserWithPosts");
    }

    #[test]
    fn test_wide_cascade_views_plus_fact_tables_counted_together() {
        let schema = CompiledSchema {
            mutations: vec![mutation_with_fanout(
                "createOrder",
                &["tv_order", "tv_order_item"],
                &["tf_sales"],
            )],
            ..Default::default()
        };
        let flagged = wide_cascade_mutations(&schema, WIDE_FANOUT_THRESHOLD);
        assert_eq!(flagged.len(), 1, "2 views + 1 fact table = 3 total, meets threshold");
    }

    #[test]
    fn test_wide_cascade_only_wide_mutations_flagged() {
        let schema = CompiledSchema {
            mutations: vec![
                mutation_with_fanout("narrow", &["tv_user"], &[]),
                mutation_with_fanout("wide", &["tv_user", "tv_post", "tv_comment"], &[]),
            ],
            ..Default::default()
        };
        let flagged = wide_cascade_mutations(&schema, WIDE_FANOUT_THRESHOLD);
        assert_eq!(flagged.len(), 1);
        assert_eq!(flagged[0].name, "wide");
    }

    #[test]
    fn test_wide_cascade_no_mutations_no_warnings() {
        let schema = CompiledSchema::default();
        let wide = wide_cascade_mutations(&schema, WIDE_FANOUT_THRESHOLD);
        assert!(wide.is_empty(), "{wide:?}");
    }

    // ── jsonb_preserve_mismatches (#456 compile-time warning) ────────────

    /// Build a schema with one single-`input` mutation over a declared Input type.
    fn schema_with_input_mutation(
        naming: NamingConvention,
        input_style: InputStyle,
        operation: MutationOperation,
        input_field_names: &[&str],
    ) -> CompiledSchema {
        let mut schema = CompiledSchema {
            naming_convention: naming,
            ..Default::default()
        };
        schema.input_types.push(InputObjectDefinition {
            name:        "CreateOrderInput".to_string(),
            fields:      input_field_names
                .iter()
                .map(|n| InputFieldDefinition::new(*n, "String"))
                .collect(),
            description: None,
            metadata:    None,
        });
        let mut m = MutationDefinition::new("createOrder", "Order");
        m.input_style = input_style;
        m.operation = operation;
        m.arguments = vec![ArgumentDefinition {
            name:          "input".to_string(),
            arg_type:      FieldType::Input("CreateOrderInput".to_string()),
            nullable:      false,
            default_value: None,
            description:   None,
            deprecation:   None,
            localized:     false,
        }];
        schema.mutations.push(m);
        schema
    }

    /// Same as [`schema_with_input_mutation`] but the input arg uses the real
    /// compiled shape — `FieldType::Object(name)` naming a registered input type,
    /// which is what the converter actually emits (never `FieldType::Input`).
    fn schema_with_object_input_mutation(
        naming: NamingConvention,
        input_style: InputStyle,
        operation: MutationOperation,
        input_field_names: &[&str],
    ) -> CompiledSchema {
        let mut schema =
            schema_with_input_mutation(naming, input_style, operation, input_field_names);
        schema.mutations[0].arguments[0].arg_type =
            FieldType::Object("CreateOrderInput".to_string());
        schema
    }

    #[test]
    fn jsonb_preserve_flags_object_typed_input_arg() {
        // The real compiled shape (Object naming an input type) must be detected —
        // not just the synthetic FieldType::Input form (#456).
        let schema = schema_with_object_input_mutation(
            NamingConvention::Preserve,
            InputStyle::Jsonb,
            MutationOperation::Insert { table: "t".into() },
            &["shippingAddress"],
        );
        let hits = jsonb_preserve_mismatches(&schema);
        assert_eq!(hits.len(), 1, "Object-typed input arg must be detected");
        assert_eq!(hits[0].1, vec!["shippingAddress"]);
    }

    #[test]
    fn jsonb_preserve_flags_camelcase_fields_under_preserve() {
        let schema = schema_with_input_mutation(
            NamingConvention::Preserve,
            InputStyle::Jsonb,
            MutationOperation::Insert { table: "t".into() },
            &["shippingAddress", "customerNote"],
        );
        let hits = jsonb_preserve_mismatches(&schema);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, "createOrder");
        assert_eq!(hits[0].1, vec!["shippingAddress", "customerNote"]);
    }

    #[test]
    fn jsonb_preserve_flags_update_operation_too() {
        // An Update always uses the single-JSONB path even without input_style=jsonb.
        let schema = schema_with_input_mutation(
            NamingConvention::Preserve,
            InputStyle::Flatten,
            MutationOperation::Update { table: "t".into() },
            &["fullName"],
        );
        let hits = jsonb_preserve_mismatches(&schema);
        assert_eq!(hits.len(), 1, "Update is single-JSONB and must be flagged");
        assert_eq!(hits[0].1, vec!["fullName"]);
    }

    #[test]
    fn jsonb_preserve_silent_when_naming_is_camel_case() {
        // Under camelCase the runtime recases input keys, so no mismatch.
        let schema = schema_with_input_mutation(
            NamingConvention::CamelCase,
            InputStyle::Jsonb,
            MutationOperation::Insert { table: "t".into() },
            &["shippingAddress"],
        );
        let mismatches = jsonb_preserve_mismatches(&schema);
        assert!(mismatches.is_empty(), "{mismatches:?}");
    }

    #[test]
    fn jsonb_preserve_silent_for_snake_case_fields() {
        // Snake_case fields under preserve reach the function correctly — no warning.
        let schema = schema_with_input_mutation(
            NamingConvention::Preserve,
            InputStyle::Jsonb,
            MutationOperation::Insert { table: "t".into() },
            &["shipping_address", "customer_note"],
        );
        let mismatches = jsonb_preserve_mismatches(&schema);
        assert!(mismatches.is_empty(), "{mismatches:?}");
    }

    #[test]
    fn jsonb_preserve_silent_for_flatten_insert() {
        // A flatten Insert maps fields to positional args (casing implicit), so the
        // single-JSONB hazard does not apply.
        let schema = schema_with_input_mutation(
            NamingConvention::Preserve,
            InputStyle::Flatten,
            MutationOperation::Insert { table: "t".into() },
            &["shippingAddress"],
        );
        let mismatches = jsonb_preserve_mismatches(&schema);
        assert!(mismatches.is_empty(), "{mismatches:?}");
    }

    /// A query whose return type is a declared type validates clean.
    ///
    /// This and its sibling below replaced two tests that built ~100-line `CompiledSchema`
    /// literals and then asserted only that the literal contained what had just been put
    /// in it — `schema.types.len() == 1`, `schema.queries[0].return_type == "UnknownType"`
    /// — with comments admitting the validation they were named after was never reached.
    /// They ran `SchemaValidator` not at all, so they passed for any behaviour it could
    /// have had, including none.
    #[test]
    fn validate_accepts_a_query_returning_a_declared_type() {
        let schema = IntermediateSchema {
            types: vec![IntermediateType {
                name: "User".into(),
                fields: vec![IntermediateField {
                    function: None,

                    deprecated:         None,
                    vector_config:      None,
                    vector_distance:    None,
                    name:               "id".into(),
                    field_type:         "ID".into(),
                    nullable:           false,
                    description:        None,
                    directives:         None,
                    requires_scope:     None,
                    on_deny:            None,
                    authorize:          None,
                    hierarchy:          None,
                    unique:             None,
                    localized:          false,
                    scoped_like_parent: false,
                }],
                sql_source: Some("v_user".into()),
                ..Default::default()
            }],
            queries: vec![IntermediateQuery {
                name: "users".into(),
                return_type: "User".into(),
                returns_list: true,
                sql_source: Some("v_user".into()),
                ..Default::default()
            }],
            ..Default::default()
        };

        let report = SchemaValidator::validate(&schema)
            .unwrap_or_else(|e| panic!("validation should not have errored: {e}"));

        assert!(
            report.errors.is_empty(),
            "a query returning a declared type must validate clean, got: {:?}",
            report.errors
        );
    }

    /// A query returning a type nothing declares is an error, and the error names it.
    #[test]
    fn validate_rejects_a_query_returning_an_undeclared_type() {
        let schema = IntermediateSchema {
            types: vec![],
            queries: vec![IntermediateQuery {
                name: "users".into(),
                return_type: "UnknownType".into(),
                returns_list: true,
                sql_source: Some("v_user".into()),
                ..Default::default()
            }],
            ..Default::default()
        };

        let report = SchemaValidator::validate(&schema)
            .unwrap_or_else(|e| panic!("validation should report, not error: {e}"));

        assert!(
            !report.errors.is_empty(),
            "a query returning an undeclared type must be reported"
        );
        assert!(
            report.errors.iter().any(|e| format!("{e:?}").contains("UnknownType")),
            "the diagnostic must name the undeclared type, got: {:?}",
            report.errors
        );
    }

    fn make_query(
        name: &str,
        sql_source: Option<&str>,
        jsonb_column: &str,
        args: Vec<(&str, FieldType)>,
        native_columns: std::collections::HashMap<String, fraiseql_core::schema::NativeColumn>,
    ) -> QueryDefinition {
        QueryDefinition {
            name: name.to_string(),
            return_type: "T".to_string(),
            returns_list: false,
            nullable: true,
            arguments: args.into_iter().map(|(n, t)| ArgumentDefinition::new(n, t)).collect(),
            sql_source: sql_source.map(str::to_string),
            jsonb_column: jsonb_column.to_string(),
            native_columns,
            auto_params: AutoParams::default(),
            ..Default::default()
        }
    }

    // ── #1303 the --database fold ───────────────────────────────────────────

    /// A sharpened page ordering reaches the compiled query.
    ///
    /// The patch site used to be a loop inside the pipeline, reachable only from a
    /// live connection — so a discovery that stopped being applied would look
    /// exactly like a database with nothing to discover.
    #[test]
    fn a_sharpened_pagination_order_is_folded_into_the_query() {
        use fraiseql_core::schema::PaginationOrder;

        let mut schema = CompiledSchema {
            queries: vec![QueryDefinition {
                pagination_order: Some(PaginationOrder::Identity),
                ..make_query("users", Some("v_user"), "data", vec![], HashMap::new())
            }],
            ..Default::default()
        };
        let report = crate::schema::database_validator::DatabaseValidationReport {
            warnings:          Vec::new(),
            native_columns:    HashMap::new(),
            pagination_orders: std::iter::once((
                "users".to_string(),
                PaginationOrder::Column("pk_user".into()),
            ))
            .collect(),
        };

        apply_database_report(&mut schema, &report);
        assert_eq!(
            schema.queries[0].pagination_order,
            Some(PaginationOrder::Column("pk_user".into()))
        );
    }

    /// A query the report says nothing about keeps the compiler's offline answer.
    #[test]
    fn a_query_absent_from_the_report_keeps_its_offline_order() {
        use fraiseql_core::schema::PaginationOrder;

        let mut schema = CompiledSchema {
            queries: vec![QueryDefinition {
                pagination_order: Some(PaginationOrder::Identity),
                ..make_query("users", Some("v_user"), "data", vec![], HashMap::new())
            }],
            ..Default::default()
        };
        let report = crate::schema::database_validator::DatabaseValidationReport {
            warnings:          Vec::new(),
            native_columns:    HashMap::new(),
            pagination_orders: HashMap::new(),
        };

        apply_database_report(&mut schema, &report);
        assert_eq!(
            schema.queries[0].pagination_order,
            Some(PaginationOrder::Identity),
            "the offline answer is correct; an empty report is not a reason to drop it"
        );
    }

    #[test]
    fn test_infer_id_arg_becomes_uuid_native_column() {
        let mut schema = CompiledSchema {
            queries: vec![make_query(
                "user",
                Some("tv_user"),
                "data",
                vec![("id", FieldType::Id)],
                std::collections::HashMap::new(),
            )],
            ..Default::default()
        };
        infer_native_columns_from_arg_types(&mut schema);
        assert_eq!(
            schema.queries[0].native_columns.get("id").map(|c| c.pg_type.as_str()),
            Some("uuid"),
            "ID-typed arg should be inferred as uuid native column"
        );
    }

    /// A function root binds its arguments to the call, never to a column.
    #[test]
    fn a_function_roots_id_argument_infers_no_native_column() {
        let mut root = make_query(
            "lineItems",
            Some("fn_line_items"),
            "data",
            vec![("assetId", FieldType::Id)],
            std::collections::HashMap::new(),
        );
        root.sql_source_kind = fraiseql_core::schema::SourceKind::Function;
        let mut schema = CompiledSchema {
            queries: vec![root],
            ..Default::default()
        };
        infer_native_columns_from_arg_types(&mut schema);
        assert!(schema.queries[0].native_columns.is_empty());
    }

    #[test]
    fn test_infer_uuid_arg_becomes_uuid_native_column() {
        let mut schema = CompiledSchema {
            queries: vec![make_query(
                "user",
                Some("tv_user"),
                "data",
                vec![("userId", FieldType::Uuid)],
                std::collections::HashMap::new(),
            )],
            ..Default::default()
        };
        infer_native_columns_from_arg_types(&mut schema);
        assert_eq!(
            schema.queries[0].native_columns.get("userId").map(|c| c.pg_type.as_str()),
            Some("uuid")
        );
    }

    #[test]
    fn test_infer_does_not_override_explicit_declaration() {
        let mut explicit = std::collections::HashMap::new();
        explicit.insert("id".to_string(), fraiseql_core::schema::NativeColumn::nullable("text"));
        let mut schema = CompiledSchema {
            queries: vec![make_query(
                "user",
                Some("tv_user"),
                "data",
                vec![("id", FieldType::Id)],
                explicit,
            )],
            ..Default::default()
        };
        infer_native_columns_from_arg_types(&mut schema);
        assert_eq!(
            schema.queries[0].native_columns.get("id").map(|c| c.pg_type.as_str()),
            Some("text"),
            "explicit native_columns declaration must win over inference"
        );
    }

    #[test]
    fn test_infer_skips_queries_without_sql_source() {
        let mut schema = CompiledSchema {
            queries: vec![make_query(
                "user",
                None,
                "data",
                vec![("id", FieldType::Id)],
                std::collections::HashMap::new(),
            )],
            ..Default::default()
        };
        infer_native_columns_from_arg_types(&mut schema);
        assert!(
            schema.queries[0].native_columns.is_empty(),
            "queries without sql_source must not get inferred native_columns"
        );
    }

    #[test]
    fn test_infer_skips_queries_without_jsonb_column() {
        let mut schema = CompiledSchema {
            queries: vec![make_query(
                "user",
                Some("v_user"),
                "",
                vec![("id", FieldType::Id)],
                std::collections::HashMap::new(),
            )],
            ..Default::default()
        };
        infer_native_columns_from_arg_types(&mut schema);
        assert!(
            schema.queries[0].native_columns.is_empty(),
            "queries without jsonb_column must not get inferred native_columns"
        );
    }

    #[test]
    fn test_infer_skips_non_id_types() {
        let mut schema = CompiledSchema {
            queries: vec![make_query(
                "user",
                Some("tv_user"),
                "data",
                vec![("username", FieldType::String), ("age", FieldType::Int)],
                std::collections::HashMap::new(),
            )],
            ..Default::default()
        };
        infer_native_columns_from_arg_types(&mut schema);
        assert!(
            schema.queries[0].native_columns.is_empty(),
            "String/Int args must not be inferred as native columns"
        );
    }

    #[test]
    fn test_infer_skips_auto_param_names() {
        let mut schema = CompiledSchema {
            queries: vec![make_query(
                "users",
                Some("tv_user"),
                "data",
                vec![
                    ("where", FieldType::Id),
                    ("limit", FieldType::Id),
                    ("orderBy", FieldType::Id),
                ],
                std::collections::HashMap::new(),
            )],
            ..Default::default()
        };
        infer_native_columns_from_arg_types(&mut schema);
        assert!(
            schema.queries[0].native_columns.is_empty(),
            "auto-param names must never be inferred as native columns even if typed ID"
        );
    }

    #[test]
    fn test_to_snake_case_pascal() {
        assert_eq!(to_snake_case("UserProfile"), "user_profile");
    }

    #[test]
    fn test_to_snake_case_single_word() {
        assert_eq!(to_snake_case("User"), "user");
    }

    #[test]
    fn test_to_snake_case_already_lower() {
        assert_eq!(to_snake_case("user"), "user");
    }

    #[test]
    fn test_field_type_to_pg_scalar_types() {
        assert_eq!(field_type_to_pg(&FieldType::String), "TEXT");
        assert_eq!(field_type_to_pg(&FieldType::Int), "INTEGER");
        assert_eq!(field_type_to_pg(&FieldType::Float), "DOUBLE PRECISION");
        assert_eq!(field_type_to_pg(&FieldType::Boolean), "BOOLEAN");
        assert_eq!(field_type_to_pg(&FieldType::Id), "UUID");
        assert_eq!(field_type_to_pg(&FieldType::Uuid), "UUID");
        assert_eq!(field_type_to_pg(&FieldType::DateTime), "TIMESTAMPTZ");
        assert_eq!(field_type_to_pg(&FieldType::Date), "DATE");
        assert_eq!(field_type_to_pg(&FieldType::Time), "TIME");
        assert_eq!(field_type_to_pg(&FieldType::Json), "JSONB");
        assert_eq!(field_type_to_pg(&FieldType::Decimal), "NUMERIC");
        assert_eq!(field_type_to_pg(&FieldType::Vector), "VECTOR");
    }

    #[test]
    fn test_field_type_to_pg_enum_uses_type_name() {
        assert_eq!(field_type_to_pg(&FieldType::Enum("StatusEnum".to_string())), "StatusEnum");
    }

    #[test]
    fn test_field_type_to_pg_complex_types_are_jsonb() {
        assert_eq!(field_type_to_pg(&FieldType::Json), "JSONB");
        assert_eq!(field_type_to_pg(&FieldType::Object("Address".to_string())), "JSONB");
        assert_eq!(field_type_to_pg(&FieldType::list(FieldType::String)), "JSONB");
    }

    #[test]
    fn test_emit_ddl_to_dir_creates_files() {
        let tmp = tempfile::tempdir().unwrap();
        let schema = CompiledSchema {
            types: vec![TypeDefinition {
                name:                "UserProfile".into(),
                fields:              vec![
                    FieldDefinition {
                        name:               "id".into(),
                        field_type:         FieldType::Id,
                        nullable:           false,
                        default_value:      None,
                        description:        None,
                        vector_config:      None,
                        vector_distance:    None,
                        alias:              None,
                        deprecation:        None,
                        requires_scope:     None,
                        on_deny:            FieldDenyPolicy::default(),
                        authorize:          false,
                        encryption:         None,
                        hierarchy:          None,
                        unique:             false,
                        localized:          false,
                        scoped_like_parent: false,
                        period:             None,
                    },
                    FieldDefinition {
                        name:               "email".into(),
                        field_type:         FieldType::String,
                        nullable:           true,
                        default_value:      None,
                        description:        None,
                        vector_config:      None,
                        vector_distance:    None,
                        alias:              None,
                        deprecation:        None,
                        requires_scope:     None,
                        on_deny:            FieldDenyPolicy::default(),
                        authorize:          false,
                        encryption:         None,
                        hierarchy:          None,
                        unique:             false,
                        localized:          false,
                        scoped_like_parent: false,
                        period:             None,
                    },
                ],
                description:         Some("Test type".to_string()),
                sql_source:          "tv_user_profile".into(),
                jsonb_column:        "data".to_string(),
                sql_projection_hint: None,
                implements:          vec![],
                requires_role:       None,
                is_error:            false,
                relay:               false,
                internal:            false,
                embedded:            false,
                relationships:       vec![],
                inject_params:       indexmap::IndexMap::new(),
                subscription_policy: None,
            }],
            ..Default::default()
        };

        let dir = tmp.path().to_str().unwrap();
        emit_ddl_to_dir(&schema, dir).unwrap();

        let ddl_file = tmp.path().join("user_profile.sql");
        assert!(ddl_file.exists(), "user_profile.sql must be created");
        let content = std::fs::read_to_string(ddl_file).unwrap();
        assert!(
            content.contains("CREATE TABLE IF NOT EXISTS tb_user_profile"),
            "DDL must contain CREATE TABLE"
        );
        assert!(content.contains("id UUID NOT NULL"), "id field must be UUID NOT NULL");
        assert!(content.contains("email TEXT"), "email field must be TEXT");
        assert!(
            !content.contains("email TEXT NOT NULL"),
            "nullable field must not have NOT NULL"
        );
    }

    #[test]
    fn test_emit_ddl_to_dir_empty_schema_no_files() {
        let tmp = tempfile::tempdir().unwrap();
        let schema = CompiledSchema::default();
        let dir = tmp.path().to_str().unwrap();
        emit_ddl_to_dir(&schema, dir).unwrap();
        let entries: Vec<_> = std::fs::read_dir(tmp.path()).unwrap().collect();
        assert!(entries.is_empty(), "no DDL files must be written for empty schema");
    }

    /// Three types, one with a vector field (its index is emitted too).
    fn artifact_types() -> Vec<TypeDefinition> {
        let mut user = TypeDefinition::new("User", "tv_user");
        user.fields = vec![
            FieldDefinition::new("id", FieldType::Id),
            FieldDefinition::nullable("email", FieldType::String),
        ];
        let mut post = TypeDefinition::new("Post", "tv_post");
        post.fields = vec![
            FieldDefinition::new("id", FieldType::Id),
            FieldDefinition::new("title", FieldType::String),
        ];
        let mut doc = TypeDefinition::new("Doc", "tv_doc");
        doc.fields = vec![
            FieldDefinition::new("id", FieldType::Id),
            FieldDefinition::new("embedding", FieldType::Vector)
                .with_vector_config(fraiseql_core::schema::VectorConfig::new(3)),
        ];
        vec![user, post, doc]
    }

    /// Every file of an emitted directory, by name.
    fn emitted(types: Vec<TypeDefinition>) -> std::collections::BTreeMap<String, Vec<u8>> {
        emitted_from(&CompiledSchema {
            types,
            ..Default::default()
        })
    }

    /// The files `--emit-ddl` writes for `schema`, by name.
    fn emitted_from(schema: &CompiledSchema) -> std::collections::BTreeMap<String, Vec<u8>> {
        let tmp = tempfile::tempdir().unwrap();
        emit_ddl_to_dir(schema, tmp.path().to_str().unwrap()).unwrap();
        std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                (name, std::fs::read(&path).unwrap())
            })
            .collect()
    }

    /// #965: the artifact is a function of the schema, not of the order its types arrived in.
    #[test]
    fn the_artifact_is_byte_identical_whatever_the_type_order() {
        let forward = emitted(artifact_types());
        let mut reversed_types = artifact_types();
        reversed_types.reverse();
        assert_eq!(forward, emitted(reversed_types));
        assert_eq!(forward, emitted(artifact_types()), "and from run to run");
        assert_eq!(forward.keys().collect::<Vec<_>>(), ["doc.sql", "post.sql", "user.sql"]);
    }

    /// Every index the directory carries is in the file of the table it indexes, after that
    /// table's `CREATE TABLE` (#1850). A reader that applies the directory in path order
    /// (Confiture's `build`) then never meets an index on a table it has not created yet; an
    /// index in a file of its own would sort before or after its table by name alone.
    #[test]
    fn every_index_is_in_its_tables_file_after_its_create_table() {
        let mut types = artifact_types();
        let mut note = TypeDefinition::new("Note", "tv_note");
        note.fields = vec![
            FieldDefinition::new("id", FieldType::Id),
            FieldDefinition::new("embedding", FieldType::Vector).with_vector_config(
                fraiseql_core::schema::VectorConfig::new(3)
                    .with_index(fraiseql_core::schema::VectorIndexType::IvfFlat),
            ),
        ];
        types.push(note);

        let mut indexes = 0;
        for (name, bytes) in emitted(types) {
            let text = String::from_utf8(bytes).unwrap();
            let lines: Vec<&str> = text.lines().collect();
            let created: Vec<(usize, &str)> = lines
                .iter()
                .enumerate()
                .filter_map(|(i, l)| {
                    l.strip_prefix("CREATE TABLE IF NOT EXISTS ")
                        .and_then(|rest| rest.split_whitespace().next())
                        .map(|table| (i, table))
                })
                .collect();
            assert_eq!(created.len(), 1, "{name} creates exactly one table:\n{text}");
            let (created_at, table) = created[0];
            assert_eq!(table, format!("tb_{}", name.trim_end_matches(".sql")), "{name}");
            // A file applies on its own to a database that has not created the extension: a
            // `vector(N)` column is the extension's type, so the table needs it first.
            for (i, _) in
                lines.iter().enumerate().filter(|(_, l)| l.starts_with("CREATE EXTENSION"))
            {
                assert!(i < created_at, "{name}: an extension after the table using it:\n{text}");
            }
            for (i, line) in lines.iter().enumerate().filter(|(_, l)| l.starts_with("CREATE INDEX"))
            {
                indexes += 1;
                assert!(
                    line.contains(&format!(" ON {table} ")),
                    "{name}: an index on another table than the file's own:\n{text}"
                );
                assert!(i > created_at, "{name}: an index before its CREATE TABLE:\n{text}");
            }
        }
        assert_eq!(indexes, 2, "the HNSW index on Doc and the IVFFlat index on Note");
    }

    /// #965: every file says which format it is and which compiler wrote it, first.
    #[test]
    fn every_file_names_its_format_and_its_compiler() {
        let schema = CompiledSchema {
            types: artifact_types(),
            accent_insensitive: Some(fraiseql_core::schema::AccentInsensitiveConfig::default()),
            ..Default::default()
        };
        let files = emitted_from(&schema);
        assert!(files.contains_key("accent-insensitive.sql"), "{:?}", files.keys());
        for (name, bytes) in files {
            let text = String::from_utf8(bytes).unwrap();
            let mut lines = text.lines();
            // The literal, not the constant read back: a format change is a `### Breaking`
            // entry and a consumer fixture change, made here on purpose.
            assert_eq!(lines.next(), Some("-- fraiseql emit-ddl format 2"), "{name}");
            assert_eq!(
                lines.next(),
                Some(
                    format!("-- Generated by fraiseql-cli {}", env!("CARGO_PKG_VERSION")).as_str()
                ),
                "{name}"
            );
        }
    }

    /// `[accent_insensitive]` adds one file of its own, and only when declared: the schema,
    /// the extension and the wrapper, in that order, with no `-- Type:` line.
    #[test]
    fn a_declared_accent_insensitive_section_writes_its_file() {
        let undeclared = emitted(artifact_types());
        assert!(!undeclared.contains_key("accent-insensitive.sql"), "{:?}", undeclared.keys());

        let schema = CompiledSchema {
            types: artifact_types(),
            accent_insensitive: Some(fraiseql_core::schema::AccentInsensitiveConfig::default()),
            ..Default::default()
        };
        let files = emitted_from(&schema);
        assert_eq!(files.len(), undeclared.len() + 1, "{:?}", files.keys());
        let text = String::from_utf8(files["accent-insensitive.sql"].clone()).unwrap();
        assert!(!text.contains("-- Type:"), "{text}");
        let at = |needle: &str| text.find(needle).unwrap_or_else(|| panic!("{needle}:\n{text}"));
        let schema_at = at("CREATE SCHEMA IF NOT EXISTS \"fraiseql\";");
        let extension_at = at("CREATE EXTENSION IF NOT EXISTS unaccent");
        let function_at = at("CREATE OR REPLACE FUNCTION \"fraiseql\".\"unaccent\"(text)");
        assert!(schema_at < extension_at && extension_at < function_at, "{text}");
        assert!(text.contains("IMMUTABLE"), "{text}");
    }

    /// #965: two types whose table names coincide would write one file, the last one winning
    /// (so the artifact would depend on input order). Refused, naming both.
    #[test]
    fn two_types_with_one_table_name_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let schema = CompiledSchema {
            types: vec![
                TypeDefinition::new("HTTPServer", "tv_http_server"),
                TypeDefinition::new("HttpServer", "tv_http_server_2"),
            ],
            ..Default::default()
        };
        let refusal = emit_ddl_to_dir(&schema, tmp.path().to_str().unwrap())
            .expect_err("one file for two types is refused")
            .to_string();
        assert!(refusal.contains("HTTPServer") && refusal.contains("HttpServer"), "{refusal}");
        assert!(refusal.contains("http_server"), "{refusal}");
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0, "nothing is written");
    }
}

mod dependency_graph_tests {
    use super::super::dependency_graph::*;

    #[test]
    fn test_graph_format_from_str() {
        assert_eq!("json".parse::<GraphFormat>().unwrap(), GraphFormat::Json);
        assert_eq!("dot".parse::<GraphFormat>().unwrap(), GraphFormat::Dot);
        assert_eq!("graphviz".parse::<GraphFormat>().unwrap(), GraphFormat::Dot);
        assert_eq!("mermaid".parse::<GraphFormat>().unwrap(), GraphFormat::Mermaid);
        assert_eq!("md".parse::<GraphFormat>().unwrap(), GraphFormat::Mermaid);
        assert_eq!("d2".parse::<GraphFormat>().unwrap(), GraphFormat::D2);
        assert_eq!("console".parse::<GraphFormat>().unwrap(), GraphFormat::Console);
        assert_eq!("text".parse::<GraphFormat>().unwrap(), GraphFormat::Console);
    }

    #[test]
    fn test_graph_format_case_insensitive() {
        assert_eq!("JSON".parse::<GraphFormat>().unwrap(), GraphFormat::Json);
        assert_eq!("DOT".parse::<GraphFormat>().unwrap(), GraphFormat::Dot);
        assert_eq!("MERMAID".parse::<GraphFormat>().unwrap(), GraphFormat::Mermaid);
        assert_eq!("D2".parse::<GraphFormat>().unwrap(), GraphFormat::D2);
    }

    #[test]
    fn test_graph_format_invalid() {
        let result = "invalid".parse::<GraphFormat>();
        let err = result.expect_err("expected Err for unknown graph format");
        assert!(err.contains("Unknown format"), "expected 'Unknown format' in: {err}");
    }

    #[test]
    fn test_graph_format_display() {
        assert_eq!(GraphFormat::Json.to_string(), "json");
        assert_eq!(GraphFormat::Dot.to_string(), "dot");
        assert_eq!(GraphFormat::Mermaid.to_string(), "mermaid");
        assert_eq!(GraphFormat::D2.to_string(), "d2");
        assert_eq!(GraphFormat::Console.to_string(), "console");
    }

    fn make_two_node_output() -> DependencyGraphOutput {
        DependencyGraphOutput {
            type_count:   2,
            nodes:        vec![
                GraphNode {
                    name:             "Query".to_string(),
                    dependency_count: 1,
                    dependent_count:  0,
                    is_root:          true,
                },
                GraphNode {
                    name:             "User".to_string(),
                    dependency_count: 0,
                    dependent_count:  1,
                    is_root:          false,
                },
            ],
            edges:        vec![GraphEdge {
                from: "Query".to_string(),
                to:   "User".to_string(),
            }],
            cycles:       vec![],
            unused_types: vec![],
            stats:        GraphStats {
                total_types:      2,
                total_edges:      1,
                cycle_count:      0,
                unused_count:     0,
                avg_dependencies: 0.5,
                max_depth:        1,
                most_depended_on: vec!["User".to_string()],
            },
        }
    }

    #[test]
    fn test_to_dot_contains_expected_elements() {
        let dot = to_dot(&make_two_node_output());
        assert!(dot.contains("digraph schema_dependencies"));
        assert!(dot.contains("Query"));
        assert!(dot.contains("User"));
        assert!(dot.contains("\"Query\" -> \"User\""));
    }

    #[test]
    fn test_to_mermaid_contains_expected_elements() {
        let mermaid = to_mermaid(&make_two_node_output());
        assert!(mermaid.contains("```mermaid"));
        assert!(mermaid.contains("graph LR"));
        assert!(mermaid.contains("Query"));
        assert!(mermaid.contains("User"));
        assert!(mermaid.contains("Query --> User"));
    }

    #[test]
    fn test_to_d2_contains_expected_elements() {
        let d2 = to_d2(&make_two_node_output());
        assert!(d2.contains("# Schema Dependency Graph"));
        assert!(d2.contains("direction: right"));
        assert!(d2.contains("roots:"));
        assert!(d2.contains("Query"));
        assert!(d2.contains("User"));
        assert!(d2.contains("roots.Query -> User"));
    }

    #[test]
    fn test_to_d2_shows_unused() {
        let output = DependencyGraphOutput {
            type_count:   1,
            nodes:        vec![GraphNode {
                name:             "Orphan".to_string(),
                dependency_count: 0,
                dependent_count:  0,
                is_root:          false,
            }],
            edges:        vec![],
            cycles:       vec![],
            unused_types: vec!["Orphan".to_string()],
            stats:        GraphStats {
                total_types:      1,
                total_edges:      0,
                cycle_count:      0,
                unused_count:     1,
                avg_dependencies: 0.0,
                max_depth:        0,
                most_depended_on: vec![],
            },
        };

        let d2 = to_d2(&output);
        assert!(d2.contains("unused:"));
        assert!(d2.contains("Unused Types"));
        assert!(d2.contains("Orphan"));
        assert!(d2.contains("stroke-dash"));
    }

    #[test]
    fn test_to_d2_shows_cycles() {
        let output = DependencyGraphOutput {
            type_count:   2,
            nodes:        vec![
                GraphNode {
                    name:             "A".to_string(),
                    dependency_count: 1,
                    dependent_count:  1,
                    is_root:          false,
                },
                GraphNode {
                    name:             "B".to_string(),
                    dependency_count: 1,
                    dependent_count:  1,
                    is_root:          false,
                },
            ],
            edges:        vec![
                GraphEdge {
                    from: "A".to_string(),
                    to:   "B".to_string(),
                },
                GraphEdge {
                    from: "B".to_string(),
                    to:   "A".to_string(),
                },
            ],
            cycles:       vec![CycleInfo {
                types:             vec!["A".to_string(), "B".to_string()],
                path:              "A -> B -> A".to_string(),
                is_self_reference: false,
            }],
            unused_types: vec![],
            stats:        GraphStats {
                total_types:      2,
                total_edges:      2,
                cycle_count:      1,
                unused_count:     0,
                avg_dependencies: 1.0,
                max_depth:        0,
                most_depended_on: vec![],
            },
        };

        let d2 = to_d2(&output);
        assert!(d2.contains("CYCLE"));
        assert!(d2.contains("stroke: \"#d32f2f\""));
        assert!(d2.contains("# WARNING: Circular dependencies detected!"));
    }

    #[test]
    fn test_to_console_contains_expected_elements() {
        let console = to_console(&make_two_node_output());
        assert!(console.contains("Schema Dependency Graph Analysis"));
        assert!(console.contains("Total types: 2"));
        assert!(console.contains("[ROOT] Query"));
        assert!(console.contains("User"));
    }

    #[test]
    fn test_to_console_shows_cycles() {
        let output = DependencyGraphOutput {
            type_count:   2,
            nodes:        vec![
                GraphNode {
                    name:             "A".to_string(),
                    dependency_count: 1,
                    dependent_count:  1,
                    is_root:          false,
                },
                GraphNode {
                    name:             "B".to_string(),
                    dependency_count: 1,
                    dependent_count:  1,
                    is_root:          false,
                },
            ],
            edges:        vec![
                GraphEdge {
                    from: "A".to_string(),
                    to:   "B".to_string(),
                },
                GraphEdge {
                    from: "B".to_string(),
                    to:   "A".to_string(),
                },
            ],
            cycles:       vec![CycleInfo {
                types:             vec!["A".to_string(), "B".to_string()],
                path:              "A -> B -> A".to_string(),
                is_self_reference: false,
            }],
            unused_types: vec![],
            stats:        GraphStats {
                total_types:      2,
                total_edges:      2,
                cycle_count:      1,
                unused_count:     0,
                avg_dependencies: 1.0,
                max_depth:        0,
                most_depended_on: vec![],
            },
        };

        let console = to_console(&output);
        assert!(console.contains("CIRCULAR DEPENDENCIES"));
        assert!(console.contains("A -> B -> A"));
    }

    #[test]
    fn test_to_console_shows_unused() {
        let output = DependencyGraphOutput {
            type_count:   1,
            nodes:        vec![GraphNode {
                name:             "Orphan".to_string(),
                dependency_count: 0,
                dependent_count:  0,
                is_root:          false,
            }],
            edges:        vec![],
            cycles:       vec![],
            unused_types: vec!["Orphan".to_string()],
            stats:        GraphStats {
                total_types:      1,
                total_edges:      0,
                cycle_count:      0,
                unused_count:     1,
                avg_dependencies: 0.0,
                max_depth:        0,
                most_depended_on: vec![],
            },
        };

        let console = to_console(&output);
        assert!(console.contains("UNUSED TYPES"));
        assert!(console.contains("Orphan"));
        assert!(console.contains("[UNUSED]"));
    }

    #[test]
    fn test_cycle_info_from_cycle_path() {
        use fraiseql_core::schema::CyclePath;

        let cycle = CyclePath::new(vec!["A".to_string(), "B".to_string(), "C".to_string()]);
        let info = CycleInfo::from(&cycle);

        assert_eq!(info.types, vec!["A", "B", "C"]);
        assert_eq!(info.path, "A → B → C → A");
        assert!(!info.is_self_reference);
    }

    #[test]
    fn test_cycle_info_self_reference() {
        use fraiseql_core::schema::CyclePath;

        let cycle = CyclePath::new(vec!["Node".to_string()]);
        let info = CycleInfo::from(&cycle);

        assert!(info.is_self_reference);
        assert_eq!(info.path, "Node → Node");
    }
}

mod doctor_tests {
    use std::io::Write;

    use tempfile::NamedTempFile;

    use super::super::doctor::*;

    /// The config check's hint, for every code and every shape of misplaced setting.
    #[test]
    fn a_refusal_hint_names_what_to_do_for_each_code() {
        use fraiseql_core::utils::config_diagnostic::{ConfigDiagnostic, DiagnosticCode};

        let refused =
            |code, table: &str, key: &str| ConfigDiagnostic::new(code, table, key, String::new());
        let cases = [
            (
                refused(DiagnosticCode::Retired, "schema", "").with_replacement("`[project]`"),
                "write `[project]` instead of `[schema]`",
            ),
            (
                refused(DiagnosticCode::Unread, "project", "description"),
                "nothing reads `[project] description`; remove it",
            ),
            (
                refused(DiagnosticCode::Unapplied, "server", "keep_alive_secs"),
                "`fraiseql run` never applied `[server] keep_alive_secs`; remove it from \
                 fraiseql.toml",
            ),
            (
                refused(DiagnosticCode::Misplaced, "types", "")
                    .with_belongs_in("the schema document"),
                "`[types]` belongs in the schema document",
            ),
            (
                refused(DiagnosticCode::Misplaced, "", "bind_addr")
                    .with_replacement("`[server] host` and `port`")
                    .with_belongs_in("the server's configuration file"),
                "`bind_addr` belongs in the server's configuration file; here, write `[server] \
                 host` and `port`",
            ),
            (
                refused(DiagnosticCode::Misplaced, "tls", "cert_file")
                    .with_replacement("`cert_path`"),
                "write `cert_path` instead of `[tls] cert_file`",
            ),
            (
                refused(DiagnosticCode::Disagrees, "mcp", "enabled"),
                "`[mcp] enabled` is declared in both fraiseql.toml and the schema document, \
                 differently; declare it once, in fraiseql.toml",
            ),
            (
                refused(DiagnosticCode::Disagrees, "locale", ""),
                "`[locale]` is declared in both fraiseql.toml and the schema document, \
                 differently; declare it once, in fraiseql.toml",
            ),
            (
                refused(DiagnosticCode::SetTwice, "server", "port")
                    .with_also_in("server.toml", "bind_addr"),
                "`[server] port` is set in a second file too; keep one of the two",
            ),
        ];
        for (diagnostic, hint) in cases {
            assert_eq!(refusal_hint(&diagnostic), hint, "{diagnostic:?}");
        }
    }

    fn temp_file_with(content: &str) -> NamedTempFile {
        let mut f = NamedTempFile::new().unwrap();
        f.write_all(content.as_bytes()).unwrap();
        f
    }

    // ── change-log RLS check (#437 F6 / #443) ────────────────────────────────
    use crate::schema::pg_catalog::ChangeLogRlsStatus;

    fn rls_status(rls_enabled: bool, can_bypass: bool, is_owner: bool) -> ChangeLogRlsStatus {
        ChangeLogRlsStatus {
            rls_enabled,
            can_bypass,
            is_owner,
            role_name: "app_role".to_string(),
        }
    }

    #[test]
    fn changelog_rls_absent_table_is_pass() {
        assert_eq!(changelog_rls_check(None).status, CheckStatus::Pass);
    }

    #[test]
    fn changelog_rls_disabled_is_informational_pass() {
        let s = rls_status(false, false, false);
        let c = changelog_rls_check(Some(&s));
        assert_eq!(c.status, CheckStatus::Pass);
        assert!(c.detail.contains("not enabled"), "{}", c.detail);
        assert!(
            c.detail.contains("fraiseql setup --change-log-rls"),
            "names the command that turns it on: {}",
            c.detail
        );
    }

    #[test]
    fn changelog_rls_enabled_with_bypass_is_pass() {
        let s = rls_status(true, true, false);
        let c = changelog_rls_check(Some(&s));
        assert_eq!(c.status, CheckStatus::Pass);
        assert!(c.detail.contains("BYPASSRLS"));
    }

    #[test]
    fn changelog_rls_enabled_with_owner_is_pass() {
        let s = rls_status(true, false, true);
        assert_eq!(changelog_rls_check(Some(&s)).status, CheckStatus::Pass);
    }

    #[test]
    fn changelog_rls_enabled_without_bypass_warns_the_footgun() {
        // The high-value case: RLS on, the role can neither bypass nor own the
        // table → the CDC pipeline + admin query silently read zero rows.
        let s = rls_status(true, false, false);
        let c = changelog_rls_check(Some(&s));
        assert_eq!(c.status, CheckStatus::Warn);
        assert!(c.detail.contains("ZERO rows"));
        assert!(c.hint.is_some());
    }

    // ── change-log PUBLIC grants check (#443) ────────────────────────────────
    use crate::schema::pg_catalog::{CaptureFnSecurity, PublicGrant};

    fn grant(relname: &str, privileges: &[&str]) -> PublicGrant {
        PublicGrant {
            relname:    relname.to_string(),
            privileges: privileges.iter().map(|s| (*s).to_string()).collect(),
        }
    }

    #[test]
    fn changelog_public_grants_absent_is_pass() {
        // None of the three relations present → informational skip.
        assert_eq!(changelog_public_grants_check(&[]).status, CheckStatus::Pass);
    }

    #[test]
    fn changelog_public_grants_clean_is_pass() {
        // REVOKE ALL FROM PUBLIC held on all three → least-privilege baseline intact.
        let g = [
            grant("tb_entity_change_log", &[]),
            grant("v_entity_change_log", &[]),
            grant("v_entity_change_log_debezium", &[]),
        ];
        let c = changelog_public_grants_check(&g);
        assert_eq!(c.status, CheckStatus::Pass);
        assert!(c.detail.contains("least-privilege"));
    }

    #[test]
    fn changelog_public_grants_world_readable_warns() {
        // A stray PUBLIC grant on a view → the world-readable footgun.
        let g = [
            grant("tb_entity_change_log", &[]),
            grant("v_entity_change_log", &["SELECT"]),
        ];
        let c = changelog_public_grants_check(&g);
        assert_eq!(c.status, CheckStatus::Warn);
        assert!(c.detail.contains("v_entity_change_log"));
        assert!(c.detail.contains("SELECT"));
        assert!(c.hint.is_some());
    }

    // ── change-log actor-attribution check (#390) ────────────────────────────
    use crate::schema::pg_catalog::ChangeLogActorStats;

    fn actor_stats(
        null_rows: i64,
        unknown: &[&str],
        constraint_installed: bool,
    ) -> ChangeLogActorStats {
        ChangeLogActorStats {
            null_rows,
            unknown_values: unknown.iter().map(ToString::to_string).collect(),
            constraint_installed,
        }
    }

    #[test]
    fn changelog_actor_absent_table_is_pass() {
        let checks = changelog_actor_check(None);
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].status, CheckStatus::Pass);
    }

    #[test]
    fn changelog_actor_clean_is_pass() {
        let s = actor_stats(0, &[], true);
        let checks = changelog_actor_check(Some(&s));
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].status, CheckStatus::Pass);
    }

    #[test]
    fn changelog_actor_unknown_values_fail() {
        // A rogue writer's token mis-buckets every per-actor forensic query.
        let s = actor_stats(0, &["superhuman"], true);
        let checks = changelog_actor_check(Some(&s));
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].status, CheckStatus::Fail);
        assert!(checks[0].detail.contains("superhuman"));
        assert!(checks[0].detail.contains("blocks new ones"));
    }

    #[test]
    fn changelog_actor_unknown_values_without_constraint_fail_mentions_missing_guard() {
        let s = actor_stats(0, &["superhuman"], false);
        let checks = changelog_actor_check(Some(&s));
        assert_eq!(checks[0].status, CheckStatus::Fail);
        assert!(checks[0].detail.contains("NOT"), "must flag the missing constraint too");
    }

    #[test]
    fn changelog_actor_missing_constraint_warns() {
        let s = actor_stats(0, &[], false);
        let checks = changelog_actor_check(Some(&s));
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].status, CheckStatus::Warn);
        assert!(checks[0].detail.contains("chk_entity_change_log_actor_type"));
    }

    #[test]
    fn changelog_actor_null_rows_warn() {
        let s = actor_stats(7, &[], true);
        let checks = changelog_actor_check(Some(&s));
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].status, CheckStatus::Warn);
        assert!(checks[0].detail.contains('7'));
    }

    #[test]
    fn changelog_actor_rogue_and_null_produce_both_checks() {
        let s = actor_stats(3, &["rogue"], true);
        let checks = changelog_actor_check(Some(&s));
        assert_eq!(checks.len(), 2);
        assert_eq!(checks[0].status, CheckStatus::Fail);
        assert_eq!(checks[1].status, CheckStatus::Warn);
    }

    // ── RLS view security_invoker check ──────────────────────────────────────
    use crate::schema::pg_catalog::SecurityInvokerAudit;

    #[test]
    fn security_invoker_no_rls_is_pass() {
        // No RLS anywhere → security_invoker isn't required for isolation.
        let audit = SecurityInvokerAudit {
            rls_in_use:            false,
            views_without_invoker: vec!["v_bad".into()],
        };
        assert_eq!(security_invoker_check(&audit).status, CheckStatus::Pass);
    }

    #[test]
    fn security_invoker_all_invoker_is_pass() {
        let audit = SecurityInvokerAudit {
            rls_in_use:            true,
            views_without_invoker: vec![],
        };
        let c = security_invoker_check(&audit);
        assert_eq!(c.status, CheckStatus::Pass);
        assert!(c.detail.contains("honoured"));
    }

    #[test]
    fn security_invoker_missing_under_rls_warns() {
        // RLS in use + a non-security_invoker view (including a tv_* view) → warn.
        let audit = SecurityInvokerAudit {
            rls_in_use:            true,
            views_without_invoker: vec!["v_post".into(), "tv_user".into()],
        };
        let c = security_invoker_check(&audit);
        assert_eq!(c.status, CheckStatus::Warn);
        assert!(c.detail.contains("v_post") && c.detail.contains("tv_user"));
        assert!(c.detail.contains("BYPASS"));
        assert!(c.hint.is_some());
    }

    // ── capture function security check (#443 / #437 F6) ─────────────────────

    #[test]
    fn capture_fn_absent_is_pass() {
        assert_eq!(capture_fn_security_check(None).status, CheckStatus::Pass);
    }

    #[test]
    fn capture_fn_definer_with_pinned_search_path_is_pass() {
        let s = CaptureFnSecurity {
            security_definer: true,
            search_path:      Some("pg_catalog, core".to_string()),
        };
        let c = capture_fn_security_check(Some(&s));
        assert_eq!(c.status, CheckStatus::Pass);
        assert!(c.detail.contains("pg_catalog, core"));
    }

    #[test]
    fn capture_fn_invoker_warns() {
        let s = CaptureFnSecurity {
            security_definer: false,
            search_path:      None,
        };
        let c = capture_fn_security_check(Some(&s));
        assert_eq!(c.status, CheckStatus::Warn);
        assert!(c.detail.contains("SECURITY INVOKER"));
        assert!(c.hint.is_some());
    }

    #[test]
    fn capture_fn_definer_without_search_path_warns_the_injection_vector() {
        // The high-value case: DEFINER but mutable search_path → escalation vector.
        let s = CaptureFnSecurity {
            security_definer: true,
            search_path:      None,
        };
        let c = capture_fn_security_check(Some(&s));
        assert_eq!(c.status, CheckStatus::Warn);
        assert!(c.detail.contains("search_path"));
        assert!(c.hint.is_some());
    }

    #[test]
    fn test_schema_exists_pass() {
        let f = temp_file_with("{}");
        let result = check_schema_exists(f.path());
        assert_eq!(result.status, CheckStatus::Pass);
    }

    #[test]
    fn test_schema_exists_fail() {
        let result = check_schema_exists(std::path::Path::new("/nonexistent/schema.compiled.json"));
        assert_eq!(result.status, CheckStatus::Fail);
    }

    #[test]
    fn test_schema_parses_valid_json() {
        let f = temp_file_with(r#"{"types":[],"queries":[],"mutations":[]}"#);
        let result = check_schema_parses(f.path());
        assert_eq!(result.status, CheckStatus::Pass);
        assert!(result.detail.contains("types=0"));
    }

    #[test]
    fn test_schema_parses_invalid_json() {
        let f = temp_file_with("not json {{{");
        let result = check_schema_parses(f.path());
        assert_eq!(result.status, CheckStatus::Fail);
        assert!(result.hint.is_some());
    }

    /// The artifact the compiler actually writes, serialized from the type the
    /// compiler serializes — not a hand-written shape.
    ///
    /// #1320: the three arms below were pinned against `{"version":1}`, a key no
    /// compiler has ever emitted, so they agreed with each other while the check
    /// reported "older schema" on every real artifact this project produces.
    fn compiled_artifact_json() -> String {
        serde_json::to_string(&fraiseql_core::schema::CompiledSchema::default())
            .expect("a compiled schema serializes")
    }

    #[test]
    fn test_schema_version_this_build_passes() {
        let f = temp_file_with(&compiled_artifact_json());
        let result = check_schema_version(f.path());
        assert_eq!(
            result.status,
            CheckStatus::Pass,
            "a schema this build compiled must not be reported as a problem: {result:?}"
        );
        assert!(
            result.detail.contains(fraiseql_core::schema::CURRENT_FRAISEQL_VERSION),
            "the detail names the build: {}",
            result.detail
        );
    }

    /// No stamp: the pre-2.15.0 shape. The server refuses it, so this is an error
    /// rather than a warning — `doctor` exits 1 on Fail and 0 on Warn, and a schema
    /// that cannot boot is not advice.
    #[test]
    fn test_schema_version_unstamped_fails() {
        let f = temp_file_with(r#"{"types":[]}"#);
        let result = check_schema_version(f.path());
        assert_eq!(result.status, CheckStatus::Fail);
        assert!(result.hint.is_some());
    }

    #[test]
    fn test_schema_version_other_build_fails() {
        let f = temp_file_with(r#"{"fraiseql_version":"2.14.0","types":[]}"#);
        let result = check_schema_version(f.path());
        assert_eq!(result.status, CheckStatus::Fail);
        assert!(
            result.detail.contains("2.14.0"),
            "the detail names the producing build: {}",
            result.detail
        );
        assert!(
            result.detail.contains(fraiseql_core::schema::CURRENT_FRAISEQL_VERSION),
            "and this one: {}",
            result.detail
        );
    }

    #[test]
    fn test_toml_exists_pass() {
        let f = temp_file_with(
            "[project]\nname = \"test\"\nversion = \"1.0\"\ndatabase_target = \"postgresql\"\n",
        );
        let result = check_toml_exists(f.path());
        assert_eq!(result.status, CheckStatus::Pass);
    }

    #[test]
    fn test_toml_exists_warn() {
        let result = check_toml_exists(std::path::Path::new("/nonexistent/fraiseql.toml"));
        assert_eq!(result.status, CheckStatus::Warn);
    }

    #[test]
    fn test_toml_parses_valid() {
        let toml =
            "[project]\nname = \"myapp\"\nversion = \"1.0\"\ndatabase_target = \"postgresql\"\n";
        let f = temp_file_with(toml);
        let result = check_toml_parses(f.path());
        assert_eq!(result.status, CheckStatus::Pass);
    }

    /// A mail template path is relative to `fraiseql.toml`, wherever `doctor` runs from.
    #[test]
    fn test_toml_parses_reads_mail_templates_beside_the_toml() {
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir(project.path().join("templates")).unwrap();
        std::fs::write(project.path().join("templates/otp.txt"), "Votre code : {code}\n").unwrap();
        let toml = project.path().join("fraiseql.toml");
        std::fs::write(
            &toml,
            "[project]\nname = \"app\"\n\n[auth.local]\notp = true\nemail_from = \"support\"\n\n\
             [auth.local.email.otp]\ntext_template = \"templates/otp.txt\"\n",
        )
        .unwrap();
        // The test runs from the crate directory, not from the project.
        let result = check_toml_parses(&toml);
        assert_eq!(result.status, CheckStatus::Pass, "{}", result.detail);
    }

    #[test]
    fn test_toml_parses_invalid_syntax() {
        let f = temp_file_with("this is not [[[ valid toml");
        let result = check_toml_parses(f.path());
        assert_eq!(result.status, CheckStatus::Fail);
        assert!(result.hint.is_some());
    }

    #[test]
    fn test_db_url_set_via_override() {
        let result = check_database_url_set(Some("postgres://localhost/test"));
        assert_eq!(result.status, CheckStatus::Pass);
    }

    // The environment's `DATABASE_URL` is passed in, not set: a sibling that sets it for
    // the process hands its URL to every test that reads the variable to find a database.
    #[test]
    fn test_db_url_not_set() {
        let result = database_url_set(None, None);
        assert_eq!(result.status, CheckStatus::Fail);
    }

    #[test]
    fn test_db_url_from_env() {
        let result = database_url_set(None, Some("postgres://localhost/test".to_string()));
        assert_eq!(result.status, CheckStatus::Pass);
    }

    #[test]
    fn test_db_reachable_unreachable_port() {
        temp_env::with_var_unset("DATABASE_URL", || {
            let result = check_db_reachable(Some("postgres://localhost:1/db"));
            assert_eq!(result.status, CheckStatus::Fail);
            let hint = result.hint.unwrap();
            assert!(hint.contains("pg_isready"), "hint should mention pg_isready: {hint}");
        });
    }

    #[test]
    fn test_db_reachable_no_url() {
        temp_env::with_var_unset("DATABASE_URL", || {
            let result = check_db_reachable(None);
            assert_eq!(result.status, CheckStatus::Fail);
        });
    }

    /// #819 — a healthy listener reachable by HOSTNAME must be a Pass. The old
    /// probe parsed `host:port` with `str::parse::<SocketAddr>` (which performs
    /// no name resolution), silently fell back to the always-refused sentinel
    /// `0.0.0.0:0`, and reported every hostname-based URL as "connection
    /// refused" — a permanent false FAIL and exit 1 on a healthy setup.
    #[test]
    fn test_db_reachable_hostname_resolves_and_passes() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind test listener");
        let port = listener.local_addr().expect("local addr").port();
        let url = format!("postgres://user:pass@localhost:{port}/db");
        let result = check_db_reachable(Some(&url));
        assert_eq!(
            result.status,
            CheckStatus::Pass,
            "a live listener reached via hostname must pass, got: {}",
            result.detail
        );
    }

    /// #819 — a host that does not resolve is its own failure mode and must be
    /// reported as such, never as "connection refused" against a sentinel
    /// address the probe invented.
    #[test]
    fn test_db_reachable_unresolvable_host_reports_resolution_failure() {
        // `.invalid` is reserved (RFC 2606) and never resolves.
        let result = check_db_reachable(Some("postgres://u:p@db.invalid:5432/db"));
        assert_eq!(result.status, CheckStatus::Fail);
        assert!(
            result.detail.contains("resolve"),
            "an unresolvable host must be reported as a resolution failure, got: {}",
            result.detail
        );
        assert!(
            !result.detail.contains("0.0.0.0"),
            "the probe must never dial a sentinel address, got: {}",
            result.detail
        );
    }

    /// #819 — the Redis probe had the identical sentinel fallback.
    #[test]
    fn test_redis_reachable_hostname_resolves_and_passes() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind test listener");
        let port = listener.local_addr().expect("local addr").port();
        temp_env::with_var("REDIS_URL", Some(format!("redis://localhost:{port}")), || {
            let result = check_redis_reachable();
            assert_eq!(
                result.status,
                CheckStatus::Pass,
                "a live Redis listener reached via hostname must pass, got: {}",
                result.detail
            );
        });
    }

    #[test]
    fn test_redis_not_set_is_pass() {
        temp_env::with_var_unset("REDIS_URL", || {
            let result = check_redis_reachable();
            assert_eq!(result.status, CheckStatus::Pass);
        });
    }

    #[test]
    fn test_redis_set_but_unreachable() {
        temp_env::with_var("REDIS_URL", Some("redis://localhost:1"), || {
            let result = check_redis_reachable();
            assert_eq!(result.status, CheckStatus::Fail);
        });
    }

    #[test]
    /// An unreadable config makes the TLS check a **warning**, not a pass (#868 item 1).
    ///
    /// `print_text_report` renders `Pass` as `[✓]` and `run_with_db_checks` counts it toward
    /// "All checks passed", so returning Pass here reported a check that never ran as a green
    /// tick — on the one check whose whole job is catching a missing certificate that will
    /// abort server boot.
    fn test_tls_unreadable_config_is_warn_not_pass() {
        let result = check_tls(std::path::Path::new("/nonexistent/fraiseql.toml"));
        assert_eq!(
            result.status,
            CheckStatus::Warn,
            "a check that could not run must never render as a pass"
        );
    }

    #[test]
    fn test_tls_disabled_in_config_is_pass() {
        let toml = "[project]\nname = \"a\"\nversion = \"1\"\ndatabase_target = \"postgresql\"\n";
        let f = temp_file_with(toml);
        let result = check_tls(f.path());
        assert_eq!(result.status, CheckStatus::Pass);
    }

    #[test]
    fn test_cache_auth_coherence_cache_disabled_is_pass() {
        let toml = "[project]\nname = \"a\"\nversion = \"1\"\ndatabase_target = \"postgresql\"\n";
        let f = temp_file_with(toml);
        let result = check_rls_cache_coherence(f.path());
        assert_eq!(result.status, CheckStatus::Pass);
    }

    #[test]
    fn test_cache_auth_coherence_cache_enabled_no_policy_is_warn() {
        let toml = "[project]\nname = \"a\"\nversion = \"1\"\ndatabase_target = \"postgresql\"\n\n[caching]\nenabled = true\n\n[security]\nmulti_tenant = false\n";
        let f = temp_file_with(toml);
        let result = check_rls_cache_coherence(f.path());
        assert!(matches!(result.status, CheckStatus::Pass | CheckStatus::Warn));
    }

    /// #983 — the check now keys on RLS (or role definitions), the mechanisms that
    /// actually gate a cached read. It used to pass on the presence of
    /// `[security] default_policy`, a key no enforcer read, so a schema with no
    /// access control at all cleared the coherence check by declaring one word.
    #[test]
    fn test_cache_auth_coherence_cache_enabled_with_policy_is_pass() {
        let toml = "[project]\nname = \"a\"\nversion = \"1\"\ndatabase_target = \"postgresql\"\n\n[caching]\nenabled = true\n\n[security.rls]\nenabled = true\n";
        let f = temp_file_with(toml);
        let result = check_rls_cache_coherence(f.path());
        assert_eq!(result.status, CheckStatus::Pass);
    }

    #[test]
    fn test_parse_host_port_postgres() {
        let (host, port) =
            parse_host_port("postgres://user:pass@db.example.com:5432/mydb").unwrap();
        assert_eq!(host, "db.example.com");
        assert_eq!(port, 5432);
    }

    #[test]
    fn test_parse_host_port_localhost() {
        let (host, port) = parse_host_port("postgres://localhost:5432/db").unwrap();
        assert_eq!(host, "localhost");
        assert_eq!(port, 5432);
    }

    #[test]
    fn test_parse_host_port_ipv6() {
        let result = parse_host_port("postgres://[::1]:5432/db");
        assert!(result.is_some());
        let (host, port) = result.unwrap();
        assert_eq!(host, "::1");
        assert_eq!(port, 5432);
    }

    #[test]
    fn test_parse_host_port_invalid() {
        assert!(parse_host_port("not-a-url").is_none());
    }

    #[test]
    fn test_json_serialization() {
        let checks = vec![
            DoctorCheck::pass("Test pass", "detail"),
            DoctorCheck::warn("Test warn", "detail", "hint text"),
            DoctorCheck::fail("Test fail", "detail", "hint text"),
        ];
        let json = serde_json::to_string(&checks).unwrap();
        let parsed: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed[0]["status"], "pass");
        assert_eq!(parsed[1]["status"], "warn");
        assert_eq!(parsed[2]["status"], "fail");
    }

    // ── Change-log contract drift check (#380) ──────────────────────────────
    use fraiseql_observers::migrations::ENTITY_CHANGE_LOG_CONTRACT;

    use crate::schema::pg_catalog::LiveColumn;

    /// A live table that exactly matches the shipped contract (name + udt).
    fn clean_live() -> Vec<LiveColumn> {
        ENTITY_CHANGE_LOG_CONTRACT
            .iter()
            .map(|c| LiveColumn {
                name:     c.name.to_string(),
                udt_name: c.udt.to_string(),
            })
            .collect()
    }

    #[test]
    fn changelog_contract_clean_passes() {
        let checks = changelog_contract_drift(&clean_live());
        assert_eq!(checks.len(), 1, "a clean contract yields exactly one check");
        assert_eq!(checks[0].status, CheckStatus::Pass);
        assert!(checks[0].detail.contains("contract columns present"));
    }

    #[test]
    fn changelog_contract_absent_table_warns() {
        let checks = changelog_contract_drift(&[]);
        assert_eq!(checks.len(), 1, "an absent table yields a single warning");
        assert_eq!(checks[0].status, CheckStatus::Warn);
        assert!(checks[0].detail.contains("not found"));
        // #569: the remedy points at both install paths — `fraiseql setup` (now installs the
        // contract) and `fraiseql migrate up` — and explains why the table is required.
        let hint = checks[0].hint.as_deref().unwrap();
        assert!(hint.contains("fraiseql setup"), "names the setup install path: {hint}");
        assert!(hint.contains("migrate up"), "keeps the migrate path: {hint}");
    }

    #[test]
    fn changelog_contract_missing_tenant_id_warns() {
        let live: Vec<LiveColumn> =
            clean_live().into_iter().filter(|c| c.name != "tenant_id").collect();
        let checks = changelog_contract_drift(&live);
        // No type mismatch, so no Fail — only the additive-reconcile Warn.
        assert!(checks.iter().all(|c| c.status != CheckStatus::Fail), "missing != fatal");
        let warn = checks
            .iter()
            .find(|c| c.status == CheckStatus::Warn)
            .expect("missing column produces a warning");
        assert!(warn.detail.contains("tenant_id"));
        assert!(warn.detail.contains("missing"));
    }

    #[test]
    fn changelog_contract_object_id_text_fails() {
        // The #149 hazard: a legacy `object_id text` the additive migration
        // cannot retype to the contract's `uuid`.
        let mut live = clean_live();
        for col in &mut live {
            if col.name == "object_id" {
                col.udt_name = "text".to_string();
            }
        }
        let checks = changelog_contract_drift(&live);
        let fail = checks
            .iter()
            .find(|c| c.status == CheckStatus::Fail)
            .expect("a type mismatch is fatal");
        assert!(fail.detail.contains("object_id"));
        assert!(fail.detail.contains("text"));
        assert!(fail.detail.contains("uuid"));
        assert!(fail.hint.as_deref().unwrap().contains("cannot retype"));
    }

    #[test]
    fn changelog_contract_extra_column_warns() {
        let mut live = clean_live();
        live.push(LiveColumn {
            name:     "app_custom_col".to_string(),
            udt_name: "text".to_string(),
        });
        let checks = changelog_contract_drift(&live);
        assert!(checks.iter().all(|c| c.status != CheckStatus::Fail), "extra column != fatal");
        let warn = checks
            .iter()
            .find(|c| c.detail.contains("app_custom_col"))
            .expect("extra column is reported");
        assert_eq!(warn.status, CheckStatus::Warn);
        assert!(warn.detail.contains("non-contract"));
    }

    // ── mutation→function contract drift check (#384) ────────────────────────
    use crate::schema::mutation_contract::{ContractReport, ContractViolation, MutationReport};

    #[test]
    fn mutation_contract_clean_report_is_single_pass() {
        let report = ContractReport {
            checked:   3,
            skipped:   1,
            mutations: vec![],
        };
        let checks = mutation_contract_drift(&report);
        assert_eq!(checks.len(), 1, "a clean report yields exactly one check");
        assert_eq!(checks[0].status, CheckStatus::Pass);
        assert!(checks[0].detail.contains("DB-backed mutation"));
    }

    #[test]
    fn mutation_contract_missing_function_is_fatal() {
        // The "literal root cause" of the migration in #384/#471: a declared
        // mutation with no backing function. The drift check must flag it fatal.
        let report = ContractReport {
            checked:   1,
            skipped:   0,
            mutations: vec![MutationReport {
                mutation:   "createWidget".to_string(),
                sql_source: "fn_create_widget".to_string(),
                violations: vec![ContractViolation::MissingFunction],
            }],
        };
        let checks = mutation_contract_drift(&report);
        let fail = checks
            .iter()
            .find(|c| c.status == CheckStatus::Fail)
            .expect("a missing backing function is fatal");
        assert!(fail.detail.contains("createWidget"));
        assert!(fail.detail.contains("fn_create_widget"));
        assert!(fail.hint.is_some());
    }

    // ── #488: connectivity prefers the explicit URL; TOML role detection ──────

    /// Write `content` to a temp file with a specific extension (the TOML/JSON
    /// role detection in #488 is path-based).
    fn temp_file_ext(content: &str, ext: &str) -> NamedTempFile {
        let mut f = tempfile::Builder::new()
            .suffix(&format!(".{ext}"))
            .tempfile()
            .expect("temp file");
        f.write_all(content.as_bytes()).unwrap();
        f.flush().unwrap();
        f
    }

    #[test]
    fn effective_db_url_prefers_db_url_then_against_db() {
        assert_eq!(effective_db_url(Some("a"), Some("b")), Some("a"), "--db-url wins");
        assert_eq!(
            effective_db_url(None, Some("b")),
            Some("b"),
            "--against-db used absent --db-url"
        );
        assert_eq!(effective_db_url(Some("a"), None), Some("a"));
        assert_eq!(effective_db_url(None, None), None, "neither → env fallback in the checks");
    }

    #[test]
    fn against_db_only_run_reports_database_url_set() {
        // The bug: an --against-db-only run reported "DATABASE_URL not set".
        let url = "postgres://u:p@localhost:5432/db";
        let check = check_database_url_set(effective_db_url(None, Some(url)));
        assert_eq!(check.status, CheckStatus::Pass, "got {check:?}");
    }

    /// The file read beside an SDK's schema document, as the `--against-db` flow passes it,
    /// loads: settings only, no authoring tables.
    #[test]
    fn a_settings_file_passes_the_config_check() {
        let config =
            temp_file_ext("[server]\nport = 8000\n\n[security.pkce]\nenabled = true\n", "toml");
        let check = check_toml_parses(config.path());
        assert_eq!(check.status, CheckStatus::Pass, "{check:?}");
    }

    #[test]
    fn malformed_config_toml_still_fails() {
        // Don't mask real problems: malformed TOML is still a failure.
        let config = temp_file_ext("this is = = not valid toml\n", "toml");
        let check = check_toml_parses(config.path());
        assert_eq!(check.status, CheckStatus::Fail, "malformed TOML must fail: {check:?}");
    }

    /// A key no `fraiseql.toml` grammar reads fails, as `fraiseql run` and `compile` refuse
    /// it.
    #[test]
    fn a_key_the_grammar_does_not_read_fails_the_config_check() {
        let config = temp_file_ext("[server]\nbind = \"0.0.0.0:8000\"\n", "toml");
        let check = check_toml_parses(config.path());
        assert_eq!(check.status, CheckStatus::Fail, "{check:?}");
    }

    /// A config file that does not load skips the database checks with a failed check, so
    /// they never run without its `[database] ssl_mode`. The hint names the load failure,
    /// not `ssl_mode`, which the file may not even set.
    #[test]
    fn a_config_that_does_not_load_skips_the_database_checks_naming_the_load() {
        let config = temp_file_ext("[server]\nbind = \"0.0.0.0:8000\"\n", "toml");
        let check = crate::commands::doctor::database_tls_check(config.path()).unwrap_err();
        assert_eq!(check.status, CheckStatus::Fail, "{check:?}");
        let hint = check.hint.as_deref().unwrap_or_default();
        assert!(hint.contains("does not load"), "{check:?}");
        assert!(hint.contains("skipped"), "{check:?}");
    }

    /// A file that loads but names a mode the connector cannot honour keeps the `ssl_mode`
    /// hint.
    #[test]
    fn an_unusable_ssl_mode_skips_the_database_checks_naming_ssl_mode() {
        let config = temp_file_ext("[database]\nssl_mode = \"sometimes\"\n", "toml");
        assert!(check_toml_parses(config.path()).status == CheckStatus::Pass, "the file loads");
        let check = crate::commands::doctor::database_tls_check(config.path()).unwrap_err();
        let hint = check.hint.as_deref().unwrap_or_default();
        assert!(hint.contains("ssl_mode") && hint.contains("skipped"), "{check:?}");
    }

    /// `doctor --server`: the tenants a running server holds, read through its admin API.
    mod held_tenants {
        use std::{
            io::{Read, Write},
            sync::mpsc,
            time::Duration,
        };

        use serde_json::{Value, json};

        use super::*;

        /// Answer one request at a local address with `status` and `body`; the request's
        /// text arrives on the receiver.
        fn serve_once(status: &'static str, body: String) -> (String, mpsc::Receiver<String>) {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let (sent, received) = mpsc::channel();
            std::thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0_u8; 8192];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let _ = sent.send(String::from_utf8_lossy(&buf[..n]).into_owned());
                    let response = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                }
            });
            (url, received)
        }

        fn list(held: Value) -> TenantList {
            serde_json::from_value(json!({ "tenants": [], "count": 0, "held": held })).unwrap()
        }

        fn refused() -> Value {
            json!([{ "key": "acme", "reason": "its stored quota does not verify",
                     "retried": false, "since_unix_secs": 1_700_000_000_u64 }])
        }

        #[test]
        fn a_server_holding_no_tenant_is_one_pass() {
            let checks = held_tenant_report(&list(json!([])));
            assert_eq!(checks.len(), 1, "{checks:?}");
            assert_eq!(checks[0].name, HELD_TENANTS_NAME);
            assert_eq!(checks[0].status, CheckStatus::Pass, "{checks:?}");
        }

        #[test]
        fn a_tenant_a_check_refused_fails_naming_it_and_the_check() {
            let checks = held_tenant_report(&list(refused()));
            assert_eq!(checks.len(), 1, "{checks:?}");
            assert_eq!(checks[0].status, CheckStatus::Fail, "{checks:?}");
            assert!(checks[0].detail.contains("acme"), "{checks:?}");
            assert!(checks[0].detail.contains("its stored quota does not verify"), "{checks:?}");
            let hint = checks[0].hint.as_deref().unwrap_or_default();
            assert!(hint.contains("PUT /api/v1/admin/tenants/acme"), "{checks:?}");
        }

        #[test]
        fn a_tenant_held_for_retry_warns_naming_it_and_the_reason() {
            let checks = held_tenant_report(&list(json!([
                { "key": "globex", "reason": "no connection could be made",
                  "retried": true, "since_unix_secs": 1_700_000_000_u64 }
            ])));
            assert_eq!(checks.len(), 1, "{checks:?}");
            assert_eq!(checks[0].status, CheckStatus::Warn, "{checks:?}");
            assert!(checks[0].detail.contains("globex"), "{checks:?}");
            assert!(checks[0].detail.contains("no connection could be made"), "{checks:?}");
        }

        /// The list `doctor` reads is the list the server writes: its own response type,
        /// serialized, reads back as the hold it carries.
        #[cfg(feature = "run-server")]
        #[test]
        fn the_servers_own_list_reads_as_the_holds_it_carries() {
            use fraiseql_server::routes::api::tenant_admin::{
                HeldMetadata, HeldTenantEntry, TenantListResponse,
            };

            let written = TenantListResponse {
                tenants: vec!["acme".to_string()],
                count:   1,
                held:    vec![HeldTenantEntry {
                    key:  "acme".to_string(),
                    hold: HeldMetadata {
                        reason:          "its stored quota does not verify".to_string(),
                        retried:         false,
                        since_unix_secs: 1_700_000_000,
                    },
                }],
            };
            let read =
                serde_json::from_value::<TenantList>(serde_json::to_value(&written).unwrap());
            assert!(read.is_ok(), "{read:?}");
            let checks = held_tenant_report(&read.unwrap());
            assert_eq!(checks.len(), 1, "{checks:?}");
            assert_eq!(checks[0].status, CheckStatus::Fail, "{checks:?}");
            assert!(checks[0].detail.contains("acme"), "{checks:?}");
            assert!(checks[0].detail.contains("its stored quota does not verify"), "{checks:?}");
        }

        #[tokio::test]
        async fn the_list_is_read_from_the_admin_api_with_the_token() {
            let body = json!({ "tenants": ["acme"], "count": 1, "held": refused() });
            let (url, request) = serve_once("200 OK", body.to_string());
            let checks = held_tenant_checks(&url, Some("ro-token")).await;
            let request = request.recv_timeout(Duration::from_secs(5)).unwrap_or_default();
            assert!(request.starts_with("GET /api/v1/admin/tenants "), "{request}");
            assert!(
                request.to_ascii_lowercase().contains("authorization: bearer ro-token"),
                "{request}"
            );
            assert_eq!(checks.len(), 1, "{checks:?}");
            assert_eq!(checks[0].status, CheckStatus::Fail, "{checks:?}");
            assert!(checks[0].detail.contains("acme"), "{checks:?}");
        }

        #[tokio::test]
        async fn a_token_the_admin_api_refuses_fails_naming_the_status() {
            let (url, _request) = serve_once("401 Unauthorized", "{}".to_string());
            let checks = held_tenant_checks(&url, Some("wrong")).await;
            assert_eq!(checks.len(), 1, "{checks:?}");
            assert_eq!(checks[0].status, CheckStatus::Fail, "{checks:?}");
            assert!(checks[0].detail.contains("401"), "{checks:?}");
        }

        /// An answer with no list of held tenants is not read as holding none.
        #[tokio::test]
        async fn an_answer_without_the_held_list_fails() {
            let body = json!({ "tenants": ["acme"], "count": 1 });
            let (url, _request) = serve_once("200 OK", body.to_string());
            let checks = held_tenant_checks(&url, None).await;
            assert_eq!(checks.len(), 1, "{checks:?}");
            assert_eq!(checks[0].status, CheckStatus::Fail, "{checks:?}");
        }

        #[tokio::test]
        async fn a_server_that_does_not_answer_fails_naming_it() {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            drop(listener);
            let checks = held_tenant_checks(&url, None).await;
            assert_eq!(checks.len(), 1, "{checks:?}");
            assert_eq!(checks[0].status, CheckStatus::Fail, "{checks:?}");
            assert!(checks[0].detail.contains(&url), "{checks:?}");
        }
    }
}

mod explain_tests {
    use super::super::explain::*;

    #[test]
    fn test_explain_simple_query() {
        let query = "query { users { id } }";
        let result = run(query);

        let cmd_result = result.unwrap_or_else(|e| panic!("expected Ok for simple query: {e}"));
        assert_eq!(cmd_result.status, "success");
    }

    #[test]
    fn test_explain_invalid_query_fails() {
        let query = "query { invalid {";
        let result = run(query);

        assert!(result.is_err(), "expected Err for invalid query, got: {result:?}");
    }

    #[test]
    fn test_explain_detects_deep_nesting() {
        let query = "query { a { b { c { d { e { f { g { h { i { j { k { l } } } } } } } } } } } }";
        let result = run(query);

        let cmd_result =
            result.unwrap_or_else(|e| panic!("expected Ok for deep nesting query: {e}"));
        if let Some(warnings) = cmd_result.data {
            assert!(!warnings.to_string().is_empty(), "expected the warnings to render as text");
        }
    }
}

mod generate_views_tests {
    use super::super::generate_views::*;

    #[test]
    fn test_refresh_strategy_from_str() {
        assert_eq!(RefreshStrategy::parse("trigger-based").unwrap(), RefreshStrategy::TriggerBased);
        assert_eq!(RefreshStrategy::parse("trigger").unwrap(), RefreshStrategy::TriggerBased);
        assert_eq!(RefreshStrategy::parse("scheduled").unwrap(), RefreshStrategy::Scheduled);
        assert!(
            RefreshStrategy::parse("invalid").is_err(),
            "expected Err for unknown refresh strategy"
        );
    }

    #[test]
    fn test_refresh_strategy_display() {
        assert_eq!(RefreshStrategy::TriggerBased.to_string(), "trigger-based");
        assert_eq!(RefreshStrategy::Scheduled.to_string(), "scheduled");
    }

    #[test]
    fn test_validate_view_name_vector_arrow() {
        assert_eq!(validate_view_name("va_user_embeddings").unwrap(), "Vector Arrow (va_)");
    }

    #[test]
    fn test_validate_view_name_table_vector() {
        assert_eq!(validate_view_name("tv_user_profile").unwrap(), "Table Vector (tv_)");
    }

    #[test]
    fn test_validate_view_name_table_arrow() {
        assert_eq!(validate_view_name("ta_orders").unwrap(), "Table Arrow (ta_)");
    }

    #[test]
    fn test_validate_view_name_invalid() {
        assert!(
            validate_view_name("invalid_view").is_err(),
            "expected Err for invalid_view prefix"
        );
        assert!(
            validate_view_name("v_user").is_err(),
            "expected Err for v_ prefix (not va_/tv_/ta_)"
        );
    }

    #[test]
    fn test_generate_view_sql_vector_arrow() {
        let sql = generate_view_sql(
            "User",
            "v_user",
            "va_user_embeddings",
            "Vector Arrow (va_)",
            RefreshStrategy::TriggerBased,
            false,
            false,
        );

        assert!(sql.contains("CREATE VIEW va_user_embeddings"));
        assert!(sql.contains("Entity: User"));
        assert!(sql.contains("Vector Arrow (va_)"));
        assert!(sql.contains("trigger-based"));
        assert!(
            sql.contains("FROM v_user"),
            "must use entity sql_source, not schema_placeholder"
        );
        assert!(!sql.contains("schema_placeholder"));
    }

    #[test]
    fn test_generate_view_sql_table_vector() {
        let sql = generate_view_sql(
            "Order",
            "v_order",
            "tv_order_summary",
            "Table Vector (tv_)",
            RefreshStrategy::Scheduled,
            false,
            false,
        );

        assert!(sql.contains("CREATE MATERIALIZED VIEW tv_order_summary"));
        assert!(sql.contains("Entity: Order"));
        assert!(sql.contains("scheduled"));
        assert!(
            sql.contains("FROM v_order"),
            "must use entity sql_source, not schema_placeholder"
        );
        assert!(!sql.contains("schema_placeholder"));
    }

    #[test]
    fn test_generate_view_sql_with_composition_views() {
        let sql = generate_view_sql(
            "User",
            "v_user",
            "tv_user_profile",
            "Table Vector (tv_)",
            RefreshStrategy::TriggerBased,
            true,
            false,
        );

        assert!(sql.contains("Composition views"));
        assert!(sql.contains("_recent"));
        assert!(sql.contains("_count"));
        // #821 — an unconverted `format!` emitted the literal placeholder `{}`
        // into the SQL; both composition views were PostgreSQL syntax errors on
        // every invocation (the flag defaults on and has no off switch).
        assert!(!sql.contains("{}"), "no unfilled placeholder may reach the DDL:\n{sql}");
        assert!(
            sql.contains("FROM tv_user_profile"),
            "composition views must read the generated view:\n{sql}"
        );
    }

    /// #821 adjunct — a `tv_` target is a MATERIALIZED view: the drop must
    /// match the object class (a plain `DROP VIEW` errors on re-run), and the
    /// `_recent` helper must filter on the column the tv_ view actually
    /// exposes (`materialized_at`, not `updated_at`).
    #[test]
    fn test_generate_view_sql_tv_is_rerunnable_and_self_consistent() {
        let sql = generate_view_sql(
            "User",
            "v_user",
            "tv_user_profile",
            "Table Vector (tv_)",
            RefreshStrategy::TriggerBased,
            true,
            false,
        );

        assert!(
            sql.contains("DROP MATERIALIZED VIEW IF EXISTS tv_user_profile"),
            "tv_ drop must match the materialized object class:\n{sql}"
        );
        assert!(
            !sql.contains("DROP VIEW IF EXISTS tv_user_profile"),
            "a plain DROP VIEW on a materialized view fails on re-run:\n{sql}"
        );
        assert!(
            sql.contains("materialized_at > NOW()"),
            "_recent on a tv_ view must filter on materialized_at:\n{sql}"
        );
    }

    /// #821 adjunct — the monitoring function reads a relation, so its
    /// volatility is STABLE; IMMUTABLE licenses the planner to constant-fold
    /// the row count inside a cached plan.
    #[test]
    fn test_generate_view_sql_monitoring_is_stable_not_immutable() {
        let sql = generate_view_sql(
            "User",
            "v_user",
            "ta_users",
            "Table Arrow (ta_)",
            RefreshStrategy::TriggerBased,
            false,
            true,
        );

        assert!(sql.contains("STABLE"), "monitoring function must be STABLE:\n{sql}");
        assert!(!sql.contains("IMMUTABLE"), "IMMUTABLE mislabels a relation-reading fn:\n{sql}");
    }

    #[test]
    fn test_generate_view_sql_with_monitoring() {
        let sql = generate_view_sql(
            "User",
            "v_user",
            "tv_user_profile",
            "Table Vector (tv_)",
            RefreshStrategy::TriggerBased,
            false,
            true,
        );

        assert!(sql.contains("Monitoring functions"));
        assert!(sql.contains("monitor_tv_user_profile"));
        assert!(sql.contains("metric_name"));
    }

    #[test]
    fn test_generate_view_sql_full_options() {
        let sql = generate_view_sql(
            "User",
            "v_user",
            "ta_users",
            "Table Arrow (ta_)",
            RefreshStrategy::TriggerBased,
            true,
            true,
        );

        assert!(sql.contains("Entity: User"));
        assert!(sql.contains("View: ta_users"));
        assert!(sql.contains("Composition views"));
        assert!(sql.contains("Monitoring functions"));
        assert!(!sql.contains("schema_placeholder"));
    }

    #[test]
    fn test_generate_view_sql_uses_real_sql_source() {
        let sql = generate_view_sql(
            "Product",
            "v_product_catalog",
            "ta_products",
            "Table Arrow (ta_)",
            RefreshStrategy::TriggerBased,
            false,
            false,
        );

        assert!(
            sql.contains("FROM v_product_catalog"),
            "generated SQL must use the entity's sql_source"
        );
        assert!(!sql.contains("schema_placeholder"), "placeholder must not appear in output");
    }
}

mod introspect_facts_tests {
    use super::super::introspect_facts::*;

    #[test]
    fn test_output_format_from_str() {
        assert!(matches!(OutputFormat::parse("python"), Ok(OutputFormat::Python)));
        assert!(matches!(OutputFormat::parse("json"), Ok(OutputFormat::Json)));
        assert!(
            OutputFormat::parse("invalid").is_err(),
            "expected Err for unknown output format 'invalid'"
        );
    }

    /// A table holding every shape `introspect facts` reports: each `SqlType`, a measure
    /// stored under another column, a semi-additive measure, a dimension path, an `ltree`
    /// filter in a hierarchy, and a calendar dimension.
    fn suggestion_fixture() -> fraiseql_core::compiler::fact_table::FactTableMetadata {
        use fraiseql_core::compiler::{
            aggregate_types::TemporalBucket,
            fact_table::{
                Additivity, CalendarBucket, CalendarDimension, CalendarGranularity,
                DimensionColumn, DimensionPath, FactRowScope, FactTableMetadata, FilterColumn,
                MeasureColumn, SemiAdditiveReduction, SqlType,
            },
        };

        let measure = |name: &str, sql_type: SqlType| MeasureColumn {
            name: name.to_string(),
            sql_type,
            nullable: false,
            additivity: Additivity::Additive,
            column: None,
        };
        let filter = |name: &str, sql_type: SqlType| FilterColumn {
            name: name.to_string(),
            sql_type,
            indexed: true,
            hierarchy: None,
        };
        let mut measures = vec![
            measure("quantity", SqlType::Int),
            measure("hits", SqlType::BigInt),
            MeasureColumn {
                column: Some("revenue_total".to_string()),
                nullable: true,
                ..measure("revenue", SqlType::Decimal)
            },
            measure("ratio", SqlType::Float),
        ];
        measures.push(MeasureColumn {
            additivity: Additivity::SemiAdditive {
                over:   "day".to_string(),
                using:  SemiAdditiveReduction::Last,
                entity: vec!["account_id".to_string()],
            },
            ..measure("balance", SqlType::Decimal)
        });
        FactTableMetadata {
            table_name: "tf_sales".to_string(),
            type_name: None,
            row_scope: FactRowScope::Server,
            inject_params: indexmap::IndexMap::default(),
            measures,
            dimensions: DimensionColumn {
                name:  "data".to_string(),
                paths: vec![DimensionPath {
                    name:      "status".to_string(),
                    json_path: "data->>'status'".to_string(),
                    data_type: "text".to_string(),
                }],
            },
            denormalized_filters: vec![
                filter("account_id", SqlType::BigInt),
                filter("customer_id", SqlType::Uuid),
                filter("occurred_at", SqlType::TimestampTz),
                filter("logged_at", SqlType::LocalTimestamp),
                filter("day", SqlType::Date),
                filter("active", SqlType::Boolean),
                filter("region", SqlType::Text),
                filter("payload", SqlType::Jsonb),
                filter("legacy", SqlType::Json),
                filter("client_ip", SqlType::Other("inet".to_string())),
                FilterColumn {
                    hierarchy: Some("org".to_string()),
                    ..filter("org_path", SqlType::Ltree)
                },
            ],
            calendar_dimensions: vec![CalendarDimension {
                source_column: "day".to_string(),
                granularities: vec![CalendarGranularity {
                    column_name: "month_info".to_string(),
                    buckets:     vec![CalendarBucket {
                        json_key:    "month".to_string(),
                        bucket_type: TemporalBucket::Month,
                        data_type:   "integer".to_string(),
                    }],
                }],
            }],
            grain: None,
            native_dimension_mapping: std::collections::HashMap::new(),
        }
    }

    /// The Python SDK's suite runs these two files: the suggestion, executed against the
    /// SDK, must register exactly the entry (`test_introspect_facts_suggestion.py`).
    fn sdk_fixture(name: &str) -> String {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../sdks/official/fraiseql-python/tests/fixtures")
            .join(name);
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    /// The printed suggestion is the one the Python SDK's suite executes. It passes only
    /// arguments `fraiseql.fact_table` takes: no `calendar_columns`, no `filters`.
    #[test]
    fn the_python_suggestion_is_the_one_the_sdk_suite_runs() {
        let output = format_as_python(&suggestion_fixture());
        assert_eq!(
            format!("{output}\n"),
            sdk_fixture("introspect_facts_suggestion.txt"),
            "regenerate the fixture from this output:\n{output}"
        );
        assert!(!output.contains("calendar"), "the SDK declares no calendar dimension");
    }

    /// The entry the SDK registers for the suggestion compiles back to the table that was
    /// introspected, every `sql_type` included. Its calendar dimensions are the one part
    /// not carried: the SDK declares none.
    #[test]
    fn the_registered_entry_compiles_back_to_the_introspected_table() {
        let metadata = suggestion_fixture();
        let mut entry = serde_json::Map::new();
        entry.insert("table_name".to_string(), metadata.table_name.clone().into());
        entry.extend(python_arguments(&metadata).into_iter().map(|(k, v)| (k.to_string(), v)));
        let registered: serde_json::Value =
            serde_json::from_str(&sdk_fixture("introspect_facts_registered.json")).unwrap();
        assert_eq!(serde_json::Value::Object(entry), registered, "the fixture is this entry");

        let compiled = crate::schema::SchemaConverter::convert_fact_table(
            serde_json::from_value(registered).unwrap(),
        )
        .unwrap();
        let mut expected = metadata;
        expected.calendar_dimensions.clear();
        assert_eq!(compiled, expected);
    }

    /// A name is written as a Python string literal, its quotes and backslashes escaped.
    #[test]
    fn a_python_suggestion_escapes_the_names_it_quotes() {
        let mut metadata = suggestion_fixture();
        metadata.dimensions.paths[0].json_path = r#"data->>'a"b\c'"#.to_string();
        let output = format_as_python(&metadata);
        assert!(output.contains(r#""json_path": "data->>'a\"b\\c'""#), "{output}");
    }
}

mod lint_tests {
    use std::io::Write;

    use tempfile::NamedTempFile;

    use super::super::lint::*;

    fn default_opts() -> LintOptions {
        LintOptions {
            fail_on_critical: false,
            fail_on_warning:  false,
            filter:           LintCategoryFilter::default(),
        }
    }

    #[test]
    fn test_lint_valid_schema() {
        let schema_json = r#"{
            "types": [
                {
                    "name": "Query",
                    "fields": [
                        {"name": "users", "type": "[User!]"}
                    ]
                },
                {
                    "name": "User",
                    "fields": [
                        {"name": "id", "type": "ID", "isPrimaryKey": true},
                        {"name": "name", "type": "String"}
                    ]
                }
            ]
        }"#;

        let mut file = NamedTempFile::new().unwrap();
        file.write_all(schema_json.as_bytes()).unwrap();
        let path = file.path().to_str().unwrap();

        let result = run(path, default_opts());
        let cmd_result = result.unwrap_or_else(|e| panic!("expected Ok from lint run: {e:?}"));
        assert_eq!(cmd_result.status, "success");
        assert_eq!(cmd_result.command, "lint");
        assert!(cmd_result.data.is_some());
    }

    #[test]
    fn test_lint_file_not_found() {
        let result = run("nonexistent_schema.json", default_opts());
        assert!(result.is_err(), "file-not-found must return Err");
    }

    #[test]
    fn test_lint_returns_score() {
        let schema_json = r#"{"types": []}"#;

        let mut file = NamedTempFile::new().unwrap();
        file.write_all(schema_json.as_bytes()).unwrap();
        let path = file.path().to_str().unwrap();

        let result = run(path, default_opts());
        let cmd_result = result.unwrap_or_else(|e| panic!("expected Ok from lint run: {e:?}"));
        if let Some(data) = &cmd_result.data {
            assert!(data.get("overall_score").is_some());
            assert!(data.get("severity_counts").is_some());
            assert!(data.get("categories").is_some());
        }
    }
}

mod migrate_tests {
    use super::super::migrate::*;

    static GLOBAL_STATE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    use crate::output::OutputFormatter;

    const ALL_VERBS: [ConfitureVerb; 6] = [
        ConfitureVerb::Up,
        ConfitureVerb::Down,
        ConfitureVerb::Status,
        ConfitureVerb::Generate,
        ConfitureVerb::Validate,
        ConfitureVerb::Preflight,
    ];

    fn text() -> OutputFormatter {
        OutputFormatter::new(false, false)
    }

    /// Every verb is a `confiture migrate` subcommand carrying `--migrations-dir`, and none
    /// carries the `--source` option (or the top-level verb) the wrapper shipped with.
    #[test]
    fn every_verb_is_a_migrate_subcommand_with_migrations_dir() {
        for verb in ALL_VERBS {
            let argv = ConfitureCommand::new(verb, "db/migrations", &text()).argv();
            assert_eq!(&argv[..2], ["migrate", verb.as_str()], "{verb:?}: {argv:?}");
            assert!(
                argv.windows(2).any(|w| w == ["--migrations-dir", "db/migrations"]),
                "{verb:?} must pass --migrations-dir: {argv:?}"
            );
            assert!(!argv.iter().any(|a| a == "--source"), "{verb:?} passes --source: {argv:?}");
        }
    }

    #[test]
    fn generate_takes_the_name_positionally_before_the_options() {
        let argv = ConfitureCommand::new(ConfitureVerb::Generate, "d", &text())
            .name("add_posts")
            .argv();
        assert_eq!(argv, ["migrate", "generate", "add_posts", "--migrations-dir", "d"]);
    }

    #[test]
    fn down_carries_steps() {
        let argv = ConfitureCommand::new(ConfitureVerb::Down, "d", &text()).steps(3).argv();
        assert_eq!(argv, ["migrate", "down", "--migrations-dir", "d", "--steps", "3"]);
    }

    #[test]
    fn json_mode_adds_format_json_and_text_mode_does_not() {
        let json = OutputFormatter::new(true, false);
        for verb in ALL_VERBS {
            let with = ConfitureCommand::new(verb, "d", &json).argv();
            assert!(
                with.ends_with(&["--format".to_string(), "json".to_string()]),
                "{verb:?}: {with:?}"
            );
            let without = ConfitureCommand::new(verb, "d", &text()).argv();
            assert!(!without.iter().any(|a| a == "--format"), "{verb:?}: {without:?}");
        }
    }

    /// The DSN is exported as an environment variable, never placed on argv or in Debug.
    #[test]
    fn database_url_is_kept_off_argv_and_out_of_debug() {
        let command = ConfitureCommand::new(ConfitureVerb::Up, "d", &text())
            .database_url("postgres://user:secret@db/app");
        assert!(!command.argv().iter().any(|a| a.contains("secret")), "{:?}", command.argv());
        let debug = format!("{command:?}");
        assert!(!debug.contains("secret"), "Debug must redact the DSN: {debug}");
        assert!(debug.contains("<redacted>"), "Debug must say a DSN is present: {debug}");
    }

    /// The variables a command sets on the confiture process, as `(name, value)` pairs.
    fn exported(command: &ConfitureCommand) -> Vec<(String, Option<String>)> {
        command
            .command()
            .get_envs()
            .map(|(name, value)| {
                (
                    name.to_string_lossy().into_owned(),
                    value.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect()
    }

    /// The DSN reaches confiture as `CONFITURE_DATABASE_URL`, its canonical variable, with
    /// `--no-config` on argv — confiture's "environment is the sole DSN source" mode. Never
    /// as the ambient `DATABASE_URL`, which confiture ignores for `status` and refuses for
    /// `up`/`down` (`CONFIG_010`).
    #[test]
    fn a_dsn_is_exported_as_confiture_database_url_and_argv_carries_no_config() {
        for verb in [
            ConfitureVerb::Up,
            ConfitureVerb::Down,
            ConfitureVerb::Status,
        ] {
            let command =
                ConfitureCommand::new(verb, "d", &text()).database_url("postgres://db/app");
            assert_eq!(
                exported(&command),
                [("CONFITURE_DATABASE_URL".to_string(), Some("postgres://db/app".to_string()))],
                "{verb:?} must export the DSN as CONFITURE_DATABASE_URL and nothing else"
            );
            assert!(
                command.argv().iter().any(|a| a == "--no-config"),
                "{verb:?} must pass --no-config with the DSN: {:?}",
                command.argv()
            );
        }
    }

    /// With no DSN to hand over, nothing is exported and `--no-config` stays off argv:
    /// confiture's own config discovery remains in force for those calls.
    #[test]
    fn without_a_dsn_nothing_is_exported_and_no_config_is_not_passed() {
        for verb in ALL_VERBS {
            let command = ConfitureCommand::new(verb, "d", &text());
            assert!(exported(&command).is_empty(), "{verb:?}: {:?}", exported(&command));
            assert!(
                !command.argv().iter().any(|a| a == "--no-config"),
                "{verb:?} must not pass --no-config without a DSN: {:?}",
                command.argv()
            );
        }
    }

    /// `--no-config` is an option of exactly the verbs confiture 1.37.0's
    /// `confiture migrate <verb> --help` lists it for.
    #[test]
    fn no_config_is_an_option_of_up_down_status_and_preflight_only() {
        let accepting: Vec<ConfitureVerb> =
            ALL_VERBS.into_iter().filter(|verb| verb.accepts_no_config()).collect();
        assert_eq!(
            accepting,
            [
                ConfitureVerb::Up,
                ConfitureVerb::Down,
                ConfitureVerb::Status,
                ConfitureVerb::Preflight
            ],
            "measured against confiture 1.37.0"
        );
    }

    #[test]
    fn test_resolve_migration_dir_explicit() {
        assert_eq!(resolve_migration_dir(Some("custom/dir")), "custom/dir");
    }

    #[test]
    fn test_resolve_migration_dir_default() {
        let dir = resolve_migration_dir(None);
        assert!(!dir.is_empty(), "expected a default migration directory");
    }

    #[test]
    fn test_resolve_database_url_explicit() {
        let url = resolve_database_url(Some("postgres://localhost/test")).unwrap();
        assert_eq!(url, "postgres://localhost/test");
    }

    #[test]
    fn test_resolve_database_url_no_source() {
        let _guard = GLOBAL_STATE_LOCK
            .lock()
            .expect("GLOBAL_STATE_LOCK poisoned; a previous test panicked mid-migration");

        let tmp = tempfile::tempdir().unwrap();
        let original = std::env::current_dir().unwrap();
        std::env::set_current_dir(tmp.path()).unwrap();

        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            let result = resolve_database_url(None);
            assert!(result.is_err(), "expected Err when no database URL is available");
        });

        std::env::set_current_dir(original).unwrap();
    }

    #[test]
    fn test_resolve_database_url_from_env() {
        let _guard = GLOBAL_STATE_LOCK
            .lock()
            .expect("GLOBAL_STATE_LOCK poisoned; a previous test panicked mid-migration");

        let tmp = tempfile::tempdir().unwrap();
        let original = std::env::current_dir().unwrap();
        std::env::set_current_dir(tmp.path()).unwrap();

        // The environment's `DATABASE_URL` is passed in, not set for the process.
        let resolved =
            resolve_configured_database_from(None, Some("postgres://env/test".to_string()));
        assert_eq!(resolved.unwrap().unwrap().url, "postgres://env/test");

        std::env::set_current_dir(original).unwrap();
    }

    /// The ladder `resolve_database_url` walks: the explicit flag, then `[database].url` in
    /// `fraiseql.toml`, then the `DATABASE_URL` environment variable. `--help` must state
    /// this order, so this pin and the help test below name the same one.
    #[test]
    fn resolve_database_url_prefers_the_flag_then_fraiseql_toml_then_the_environment() {
        let _guard = GLOBAL_STATE_LOCK
            .lock()
            .expect("GLOBAL_STATE_LOCK poisoned; a previous test panicked mid-migration");

        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("fraiseql.toml"),
            "[database]\nurl = \"postgres://toml/app\"\n",
        )
        .unwrap();
        let original = std::env::current_dir().unwrap();
        std::env::set_current_dir(tmp.path()).unwrap();

        // The environment's `DATABASE_URL` is passed in, not set for the process.
        let from_env = || Some("postgres://env/app".to_string());
        assert_eq!(
            resolve_configured_database_from(None, from_env()).unwrap().unwrap().url,
            "postgres://toml/app",
            "fraiseql.toml must beat the DATABASE_URL environment variable"
        );
        assert_eq!(
            resolve_configured_database_from(Some("postgres://flag/app"), from_env())
                .unwrap()
                .unwrap()
                .url,
            "postgres://flag/app",
            "the --database flag must beat both"
        );

        std::env::set_current_dir(original).unwrap();
    }

    /// The DSN sources as `--help` names them, in the order `resolve_database_url` walks
    /// them (the pin above proves that is the code's order).
    const DATABASE_URL_SOURCES: [&str; 3] = ["--database", "fraiseql.toml", "DATABASE_URL"];

    /// Asserts that `text` names every token in `tokens` and names them in that order.
    fn assert_names_in_resolver_order(what: &str, text: &str, tokens: &[&str]) {
        let positions: Vec<usize> = tokens
            .iter()
            .map(|token| {
                text.find(token)
                    .unwrap_or_else(|| panic!("{what} must name {token:?}; it says: {text}"))
            })
            .collect();
        assert!(
            positions.windows(2).all(|pair| pair[0] < pair[1]),
            "{what} must name the DSN sources in the order the resolver walks them, \
             {tokens:?}; it says: {text}"
        );
    }

    /// `fraiseql migrate --help` is `MIGRATE_LONG_ABOUT`, which states the DSN sources as an
    /// order, and in the order `resolve_database_url` walks them (`DATABASE_URL_SOURCES`;
    /// the pin above proves that is the code's order). `fraiseql setup --help` resolves
    /// through the same function and must agree.
    #[test]
    fn help_states_the_database_url_order_the_resolver_implements() {
        use clap::CommandFactory;

        let cli = crate::cli::Cli::command();

        let migrate = cli.find_subcommand("migrate").expect("`migrate` is a subcommand");
        assert_eq!(
            migrate.get_about().map(ToString::to_string).as_deref(),
            Some("Run database migrations"),
            "the one-line about shown in `fraiseql --help` must survive the explicit long_about"
        );
        let about = migrate.get_long_about().expect("`migrate` has a long about").to_string();
        assert_eq!(
            about, MIGRATE_LONG_ABOUT,
            "migrate --help must be the text kept beside the resolver"
        );
        assert!(
            about.contains("in this order"),
            "migrate --help must state that the DSN sources are a precedence, not \
             alternatives; it says: {about}"
        );
        assert_names_in_resolver_order("migrate --help", &about, &DATABASE_URL_SOURCES);

        let setup = cli.find_subcommand("setup").expect("`setup` is a subcommand");
        let database = setup
            .get_arguments()
            .find(|arg| arg.get_id().as_str() == "database")
            .expect("`setup` has a --database flag");
        let flag_help = database.get_help().expect("setup --database has help text").to_string();
        assert_names_in_resolver_order(
            "setup --database help",
            &flag_help,
            &DATABASE_URL_SOURCES[1..],
        );
        let examples = setup.get_after_help().expect("`setup` has EXAMPLES").to_string();
        assert_names_in_resolver_order("setup EXAMPLES", &examples, &DATABASE_URL_SOURCES[1..]);
    }
}

#[cfg(feature = "run-server")]
mod run_tests {
    use std::net::SocketAddr;

    use fraiseql_server::ServerConfig;
    use tempfile::TempDir;

    use super::super::run::{
        SETTINGS_IN_BOTH, ServerFile, auto_detect_input, build_config_from, compile_schema,
        resolve_input, resolve_runtime_config, resolve_runtime_config_from,
    };
    use crate::config::runtime::{DatabaseRuntimeConfig, ServerRuntimeConfig};

    /// #1339, at the call site: `fraiseql run`'s own compile step refuses declared functions
    /// when, and only when, its build has no function runtime. With one, it carries them to
    /// the server, which runs them.
    #[tokio::test]
    async fn runs_compile_step_refuses_functions_its_build_cannot_run() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let schema = dir.path().join("schema.json");
        std::fs::write(
            &schema,
            serde_json::json!({
                "types": [{"name": "Order", "sql_source": "v_order", "is_input": false,
                           "fields": [{"name": "id", "type": "ID", "nullable": false}]}],
                "queries": [{"name": "orders", "return_type": "Order", "returns_list": true,
                             "sql_source": "v_order"}],
                "mutations": [{"name": "updateOrder", "return_type": "Order",
                               "sql_source": "fn_update_order", "operation": "update",
                               "invalidates_views": ["v_order"], "arguments": []}],
                "functions": [{"name": "notify", "trigger": "after:mutation:Order:update",
                               "runtime": "Deno"}]
            })
            .to_string(),
        )
        .unwrap();

        let functions_compiled_in = fraiseql_server::capability::REGISTRY
            .iter()
            .any(|r| r.meta.name == "functions" && r.compiled_in);
        let result = compile_schema(&schema).await;
        if functions_compiled_in {
            let compiled = result.expect("a build with a function runtime serves functions");
            let names: Vec<_> = compiled
                .functions
                .iter()
                .flat_map(|f| &f.definitions)
                .map(|d| d.name.as_str())
                .collect();
            assert_eq!(names, ["notify"], "the functions reach the server, not dropped");
        } else {
            let message = format!("{:#}", result.unwrap_err());
            assert!(
                message.contains("notify") && message.contains("`functions-runtime` feature"),
                "the refusal names the function and the feature: {message}"
            );
        }
    }

    /// `fraiseql capabilities --json` is a command, available wherever the CLI
    /// links the server (it reports that server's build).
    #[test]
    fn capabilities_json_is_a_command() {
        use clap::Parser as _;
        let parsed = crate::cli::Cli::try_parse_from(["fraiseql", "capabilities", "--json"]);
        assert!(parsed.is_ok(), "{}", parsed.err().map_or_default(|e| e.to_string()));
    }

    /// The capabilities report carries every registration, in registry order, with the fields an
    /// operator or an agent needs to decide what a build can serve.
    #[test]
    fn capabilities_report_lists_every_registration() {
        let report = super::super::capabilities::report();
        let entries = report["capabilities"].as_array().expect("a `capabilities` array");
        let registry = fraiseql_server::capability::REGISTRY;
        assert_eq!(entries.len(), registry.len());
        for (entry, r) in entries.iter().zip(registry) {
            assert_eq!(entry["name"], r.meta.name);
            assert_eq!(entry["feature"], serde_json::json!(r.meta.feature));
            assert_eq!(entry["compiled_in"], r.compiled_in);
            assert_eq!(entry["docs"], serde_json::json!(r.meta.docs));
            for field in ["maturity", "release"] {
                assert!(entry[field].is_string(), "`{field}` of {}: {entry}", r.meta.name);
            }
            for field in ["runtime_keys", "compiled_sections"] {
                assert!(entry[field].is_array(), "`{field}` of {}: {entry}", r.meta.name);
            }
        }
    }

    /// Each entry carries the JSON Schema of every section it is configured by: the
    /// compiled-schema sections always, and its server-config keys when this build compiled
    /// the capability in (the types exist only then). An agent reads what it may write here.
    #[test]
    fn capabilities_report_carries_a_json_schema_for_every_section() {
        let report = super::super::capabilities::report();
        let entries = report["capabilities"].as_array().expect("a `capabilities` array");
        for (entry, r) in entries.iter().zip(fraiseql_server::capability::REGISTRY) {
            let name = r.meta.name;
            for section in r.meta.compiled_sections {
                let schema = &entry["schema"]["compiled"][section.key];
                assert!(
                    schema.is_object(),
                    "{name}: no schema for compiled `{}`: {entry}",
                    section.key
                );
            }
            for key in r.meta.runtime_keys {
                let schema = &entry["schema"]["runtime"][key];
                if r.compiled_in {
                    assert!(schema.is_object(), "{name}: no schema for runtime `{key}`: {entry}");
                } else {
                    assert!(
                        schema.is_null(),
                        "{name} is not compiled in, yet `{key}` has a schema"
                    );
                }
            }
        }

        // Not merely present: the schema is the section's type. `[mcp] transport` is one of three.
        let mcp = entries.iter().find(|e| e["name"] == "mcp").expect("mcp is registered");
        let transport = serde_json::to_string(&mcp["schema"]["compiled"]["mcp_config"]).unwrap();
        for value in ["\"http\"", "\"stdio\"", "\"both\""] {
            assert!(transport.contains(value), "mcp_config's schema lacks {value}: {transport}");
        }
    }

    /// `fraiseql run` hands its in-memory schema straight to the server, past the
    /// loader's boot refusal, so a section the linked server was built without used to be
    /// served with its capability silently missing. It is refused when, and only when,
    /// the registry says this build lacks the capability, and every such section is named.
    #[tokio::test]
    async fn runs_compile_step_refuses_every_section_this_build_cannot_serve() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let schema = dir.path().join("schema.json");
        std::fs::write(
            &schema,
            serde_json::json!({
                "types": [{"name": "Order", "sql_source": "v_order", "is_input": false,
                           "fields": [{"name": "id", "type": "ID", "nullable": false}]}],
                "queries": [{"name": "orders", "return_type": "Order", "returns_list": true,
                             "sql_source": "v_order"}],
                "mcp_config": {"enabled": true},
                "rest_config": {"enabled": true}
            })
            .to_string(),
        )
        .unwrap();
        let compiled_in = |name: &str| {
            fraiseql_server::capability::REGISTRY
                .iter()
                .find(|r| r.meta.name == name)
                .unwrap_or_else(|| panic!("`{name}` is registered"))
                .compiled_in
        };

        let result = compile_schema(&schema).await;
        let unservable: Vec<_> = [("mcp", "mcp_config"), ("rest", "rest_config")]
            .into_iter()
            .filter(|(name, _)| !compiled_in(name))
            .collect();
        if unservable.is_empty() {
            result.expect("this build serves both sections");
        } else {
            let message = format!("{:#}", result.unwrap_err());
            for (feature, section) in unservable {
                assert!(
                    message.contains(&format!("`{section}`"))
                        && message.contains(&format!("`{feature}` feature")),
                    "the refusal must name `{section}` and its feature: {message}"
                );
            }
        }
    }

    #[test]
    fn test_resolve_input_explicit_existing_file() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("fraiseql.toml");
        std::fs::write(&file, "").unwrap();

        let result = resolve_input(Some(file.to_str().unwrap()));
        assert!(result.is_ok(), "expected Ok, got {result:?}");
        assert_eq!(result.unwrap(), file);
    }

    #[test]
    fn test_resolve_input_explicit_missing_returns_helpful_error() {
        let result = resolve_input(Some("/nonexistent/path/schema.json"));
        let msg = result.expect_err("expected Err for missing path").to_string();
        assert!(msg.contains("not found"), "expected 'not found' in: {msg}");
        assert!(msg.contains("/nonexistent/path/schema.json"), "expected path in: {msg}");
    }

    #[test]
    fn test_auto_detect_prefers_toml_over_json() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("fraiseql.toml"), "").unwrap();
        std::fs::write(dir.path().join("schema.json"), "{}").unwrap();

        let result = auto_detect_input(dir.path()).unwrap();
        assert_eq!(result, dir.path().join("fraiseql.toml"));
    }

    #[test]
    fn test_auto_detect_falls_back_to_schema_json() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("schema.json"), "{}").unwrap();

        let result = auto_detect_input(dir.path()).unwrap();
        assert_eq!(result, dir.path().join("schema.json"));
    }

    #[test]
    fn test_auto_detect_no_files_returns_helpful_error() {
        let dir = TempDir::new().unwrap();

        let result = auto_detect_input(dir.path());
        let msg = result.expect_err("expected Err when no files present").to_string();
        assert!(msg.contains("No input file found"), "expected hint in: {msg}");
        assert!(msg.contains("fraiseql run <INPUT>"), "expected usage in: {msg}");
    }

    /// A project directory: `fraiseql.toml` with `project_toml`, and a `schema.json` beside it,
    /// as `fraiseql run schema.json` reads them.
    fn project(project_toml: &str) -> (TempDir, std::path::PathBuf) {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join("fraiseql.toml"), project_toml).unwrap();
        let schema = dir.path().join("schema.json");
        std::fs::write(&schema, "{}").unwrap();
        (dir, schema)
    }

    /// A server configuration file with `contents`, loaded as `FRAISEQL_CONFIG` names it.
    fn server_file(dir: &TempDir, contents: &str) -> ServerFile {
        let path = dir.path().join("server.toml");
        std::fs::write(&path, contents).unwrap();
        ServerFile::load(path.to_str().unwrap()).unwrap()
    }

    /// #1803: what the server configuration file sets reaches `fraiseql run`, where it used to
    /// be read into `ServerArgs.config` and dropped.
    #[test]
    fn the_server_file_reaches_fraiseql_run() {
        let (dir, schema) = project("[database]\nurl = \"postgresql://project-host/db\"\n");
        let file = server_file(&dir, "cors_enabled = false\ngraphql_path = \"/gql\"\n");
        temp_env::with_vars_unset(["DATABASE_URL", "FRAISEQL_HOST", "FRAISEQL_PORT"], || {
            let (db_url, addr, srv, db) =
                resolve_runtime_config(&schema, None, None, None, Some(&file)).unwrap();
            let config = build_config_from(&db_url, addr, &srv, &db, false, Some(&file)).unwrap();
            assert!(!config.cors_enabled, "cors_enabled = false must reach run");
            assert_eq!(config.graphql_path, "/gql");
            assert_eq!(config.database_url, "postgresql://project-host/db");
        });
    }

    /// The server file's `bind_addr` and `database_url` apply when no flag, environment
    /// variable or project setting names them.
    #[test]
    fn the_server_files_address_and_database_apply_when_nothing_else_names_them() {
        let (dir, schema) = project("[project]\nname = \"p\"\n");
        let file = server_file(
            &dir,
            "bind_addr = \"127.0.0.1:9911\"\ndatabase_url = \"postgresql://file-host/db\"\n",
        );
        temp_env::with_vars_unset(["DATABASE_URL", "FRAISEQL_HOST", "FRAISEQL_PORT"], || {
            let (db_url, addr, _, _) =
                resolve_runtime_config(&schema, None, None, None, Some(&file)).unwrap();
            assert_eq!(addr, "127.0.0.1:9911".parse::<SocketAddr>().unwrap());
            assert_eq!(db_url, "postgresql://file-host/db");
            // A flag still outranks the file.
            let (_, addr, _, _) =
                resolve_runtime_config(&schema, None, Some(7000), None, Some(&file)).unwrap();
            assert_eq!(addr.port(), 7000);
        });
    }

    /// A setting made in both `fraiseql.toml` and the server file is refused, naming both,
    /// for every pair `fraiseql run` maps: neither may win silently. The refusal is an
    /// `E-CONFIG-SET-TWICE` diagnostic naming the project file, its table and key, and the
    /// server file and its key.
    #[test]
    fn a_setting_made_in_both_files_is_refused() {
        // (the SETTINGS_IN_BOTH row, fraiseql.toml, the server file, the setting as the
        // message spells it, the diagnostic's table and key)
        let cases = [
            (
                ("server.host", "bind_addr"),
                "[server]\nhost = \"127.0.0.1\"\n",
                "bind_addr = \"127.0.0.1:9001\"\n",
                "[server] host",
                ("server", "host"),
            ),
            (
                ("server.port", "bind_addr"),
                "[server]\nport = 9000\n",
                "bind_addr = \"127.0.0.1:9001\"\n",
                "[server] port",
                ("server", "port"),
            ),
            (
                ("server.cors.origins", "cors_origins"),
                "[server.cors]\norigins = [\"https://a.example\"]\n",
                "cors_origins = [\"https://b.example\"]\n",
                "[server] cors.origins",
                ("server.cors", "origins"),
            ),
            (
                ("server.tls", "tls"),
                "[server.tls]\nenabled = false\n",
                "[tls]\nenabled = false\ncert_path = \"c\"\nkey_path = \"k\"\n",
                "[server] tls",
                ("server", "tls"),
            ),
            (
                ("database.url", "database_url"),
                "[database]\nurl = \"postgresql://a/db\"\n",
                "database_url = \"postgresql://b/db\"\n",
                "[database] url",
                ("database", "url"),
            ),
            (
                ("database.pool_min", "pool_min_size"),
                "[database]\npool_min = 1\n",
                "pool_min_size = 3\n",
                "[database] pool_min",
                ("database", "pool_min"),
            ),
            (
                ("database.pool_max", "pool_max_size"),
                "[database]\npool_max = 5\n",
                "pool_max_size = 7\n",
                "[database] pool_max",
                ("database", "pool_max"),
            ),
            (
                ("database.connect_timeout_ms", "pool_timeout_secs"),
                "[database]\nconnect_timeout_ms = 1000\n",
                "pool_timeout_secs = 3\n",
                "[database] connect_timeout_ms",
                ("database", "connect_timeout_ms"),
            ),
            (
                ("database.ssl_mode", "database_tls"),
                "[database]\nssl_mode = \"disable\"\n",
                "[database_tls]\npostgres_ssl_mode = \"require\"\n",
                "[database] ssl_mode",
                ("database", "ssl_mode"),
            ),
            (
                ("database.transaction_retry", "transaction_retry"),
                "[database.transaction_retry]\nmax_attempts = 2\n",
                "[transaction_retry]\nmax_attempts = 3\n",
                "[database] transaction_retry",
                ("database", "transaction_retry"),
            ),
        ];
        let rows: Vec<(&str, &str)> = cases.iter().map(|case| case.0).collect();
        assert_eq!(rows, SETTINGS_IN_BOTH, "one case per SETTINGS_IN_BOTH row, in its order");

        for ((_, server_key), project_toml, file_toml, setting, (table, key)) in cases {
            let (dir, schema) = project(project_toml);
            let file = server_file(&dir, file_toml);
            let err = temp_env::with_vars_unset(["DATABASE_URL"], || {
                resolve_runtime_config(
                    &schema,
                    Some("postgresql://cli/db".into()),
                    None,
                    None,
                    Some(&file),
                )
                .expect_err(setting)
            });
            let text = err.to_string();
            assert!(
                text.contains(setting) && text.contains("FRAISEQL_CONFIG"),
                "{setting}: {text}"
            );
            let diagnostic = err
                .downcast_ref::<fraiseql_core::utils::config_diagnostic::ConfigDiagnostic>()
                .unwrap_or_else(|| panic!("{setting}: the refusal carries no diagnostic: {text}"));
            assert_eq!(diagnostic.code.as_str(), "E-CONFIG-SET-TWICE", "{setting}");
            assert_eq!(
                diagnostic.file.as_deref(),
                Some(dir.path().join("fraiseql.toml").to_str().unwrap()),
                "{setting}: the project file"
            );
            assert_eq!(
                (diagnostic.table.as_str(), diagnostic.key.as_deref()),
                (table, Some(key)),
                "{setting}"
            );
            let also_in = diagnostic.also_in.as_ref().expect(setting);
            assert_eq!(
                (also_in.file.as_str(), also_in.key.as_str()),
                (dir.path().join("server.toml").to_str().unwrap(), server_key),
                "{setting}: the server file and its key"
            );
        }
    }

    /// A setting made in one of the two files is not a setting made twice.
    #[test]
    fn a_setting_made_in_one_file_only_is_not_refused_as_made_twice() {
        for (project_toml, file_toml) in [
            ("[server]\nport = 9000\n", "pool_max_size = 7\n"),
            ("[project]\nname = \"p\"\n", "bind_addr = \"127.0.0.1:9001\"\n"),
            ("[database]\npool_max = 5\n", "bind_addr = \"127.0.0.1:9001\"\n"),
        ] {
            let (dir, schema) = project(project_toml);
            let file = server_file(&dir, file_toml);
            temp_env::with_vars_unset(["DATABASE_URL", "FRAISEQL_HOST", "FRAISEQL_PORT"], || {
                resolve_runtime_config(
                    &schema,
                    Some("postgresql://cli/db".into()),
                    None,
                    None,
                    Some(&file),
                )
                .unwrap_or_else(|e| panic!("{project_toml:?} / {file_toml:?}: {e:#}"));
            });
        }
    }

    /// The server configuration `fraiseql run` builds from `project_toml` and, when given,
    /// a server file with `file_toml`.
    fn run_config(project_toml: &str, file_toml: Option<&str>) -> anyhow::Result<ServerConfig> {
        let (dir, schema) = project(project_toml);
        let file = file_toml.map(|contents| server_file(&dir, contents));
        temp_env::with_vars_unset(["DATABASE_URL", "FRAISEQL_HOST", "FRAISEQL_PORT"], || {
            let (db_url, addr, srv, db) = resolve_runtime_config(
                &schema,
                Some("postgresql://cli/db".into()),
                None,
                None,
                file.as_ref(),
            )?;
            build_config_from(&db_url, addr, &srv, &db, false, file.as_ref())
        })
    }

    /// #1879: `[database.transaction_retry]` in `fraiseql.toml` and `[transaction_retry]` in
    /// the server file give the pool the same policy, defaults included.
    #[test]
    fn transaction_retry_gives_the_same_policy_from_either_file() {
        for section in ["max_attempts = 4\nbase_ms = 5\nmax_ms = 50\n", ""] {
            let from_project =
                run_config(&format!("[database.transaction_retry]\n{section}"), None).unwrap();
            let from_file = run_config(
                "[project]\nname = \"p\"\n",
                Some(&format!("[transaction_retry]\n{section}")),
            )
            .unwrap();
            let (project, file) = (
                from_project.transaction_retry().unwrap(),
                from_file.transaction_retry().unwrap(),
            );
            assert!(project.max_attempts() > 1, "{section:?}: {project:?}");
            assert_eq!(format!("{project:?}"), format!("{file:?}"), "{section:?}");
        }
    }

    #[test]
    fn transaction_retry_in_fraiseql_toml_refuses_a_misspelt_key_and_each_bound_by_name() {
        for (section, named) in [
            ("max_attempt = 4", "max_attempt"),
            ("max_attempts = 0", "max_attempts"),
            ("base_ms = 300\nmax_ms = 200", "base_ms"),
            ("max_ms = 60000", "max_ms"),
        ] {
            // The whole chain: the loader wraps the refusal in its own context.
            let err = format!(
                "{:#}",
                run_config(&format!("[database.transaction_retry]\n{section}\n"), None)
                    .expect_err(named)
            );
            assert!(err.contains(named), "{named}: {err}");
        }
    }

    /// Every `[server]`/`[database]` key `fraiseql.toml` accepts is either paired in
    /// `SETTINGS_IN_BOTH` with the server key it sets, or listed here as applied to nothing
    /// (#1808). A new key cannot then be accepted and silently dropped, or be made in both
    /// files with one of them silently winning. The keys are read off the types, not listed.
    ///
    /// The list is empty: the four keys it held are refused at load. A key added to it is
    /// a deliberate exception, not a default.
    #[test]
    fn every_run_setting_is_paired_with_a_server_key_or_listed_as_unapplied() {
        const UNAPPLIED: &[&str] = &[];
        let mut keys = std::collections::BTreeSet::new();
        for (section, value) in [
            ("server", serde_json::to_value(ServerRuntimeConfig::default()).unwrap()),
            ("database", serde_json::to_value(DatabaseRuntimeConfig::default()).unwrap()),
        ] {
            for (key, inner) in value.as_object().unwrap() {
                match inner.as_object() {
                    Some(nested) => {
                        keys.extend(nested.keys().map(|leaf| format!("{section}.{key}.{leaf}")));
                    },
                    None => {
                        keys.insert(format!("{section}.{key}"));
                    },
                }
            }
        }
        assert!(keys.len() > 5, "the keys were not read off the types: {keys:?}");
        let paired = |key: &str| {
            SETTINGS_IN_BOTH
                .iter()
                .any(|(setting, _)| key == *setting || key.starts_with(&format!("{setting}.")))
        };
        let unclassified: Vec<&String> = keys
            .iter()
            .filter(|key| !paired(key) && !UNAPPLIED.contains(&key.as_str()))
            .collect();
        assert!(
            unclassified.is_empty(),
            "fraiseql.toml accepts these and `fraiseql run` neither maps them to a server key \
             (SETTINGS_IN_BOTH) nor lists them as unapplied: {unclassified:?}"
        );
        let stale: Vec<&&str> =
            UNAPPLIED.iter().filter(|key| !keys.contains(**key) || paired(key)).collect();
        assert!(stale.is_empty(), "UNAPPLIED names keys that are gone or now paired: {stale:?}");
    }

    /// The server file is read by the server's own loader, so what that loader refuses,
    /// `fraiseql run` refuses too.
    #[test]
    fn the_server_file_is_read_by_the_servers_loader() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("server.toml");
        std::fs::write(&path, "not_a_server_key = 1\n").unwrap();
        // The loader's message is the cause of "failed to parse config file": read the chain.
        let err = format!(
            "{:#}",
            ServerFile::load(path.to_str().unwrap()).err().expect("an unknown key")
        );
        assert!(err.contains("not_a_server_key"), "{err}");
    }

    #[test]
    fn test_build_config_sets_db_url() {
        // `build_config_from` -> `ServerArgs::from_env()` reads `DATABASE_URL` directly. Wrap the
        // assertion in `temp_env` so it holds temp_env's global lock and observes a clean (unset)
        // env, instead of racing with the parallel `resolve_database_url` tests that set
        // `DATABASE_URL` inside their own temp_env closures (those serialize against each other but
        // not against a bare direct reader — the env-race class fixed the same way for the
        // observers SSRF guard).
        temp_env::with_var_unset("DATABASE_URL", || {
            let addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
            let config = build_config_from(
                "postgres://localhost/test",
                addr,
                &ServerRuntimeConfig::default(),
                &DatabaseRuntimeConfig::default(),
                false,
                None,
            )
            .expect("build_config_from");
            assert_eq!(config.database_url, "postgres://localhost/test");
        });
    }

    /// An empty `[database]` boots `fraiseql run` with the pool `fraiseql-server` boots with:
    /// `pool_min`/`pool_min_size` and `connect_timeout_ms`/`pool_timeout_secs` are the same
    /// settings, so their defaults are one number.
    #[test]
    fn run_boots_the_server_pool_defaults() {
        temp_env::with_var_unset("DATABASE_URL", || {
            let addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
            let config = build_config_from(
                "postgres://localhost/test",
                addr,
                &ServerRuntimeConfig::default(),
                &DatabaseRuntimeConfig::default(),
                false,
                None,
            )
            .expect("build_config_from");
            let server = fraiseql_server::ServerConfig::default();
            assert_eq!(config.pool_min_size, server.pool_min_size);
            assert_eq!(config.pool_max_size, server.pool_max_size);
            assert_eq!(config.pool_timeout_secs, server.pool_timeout_secs);
        });
    }

    #[test]
    fn test_build_config_sets_bind_addr() {
        let addr: SocketAddr = "127.0.0.1:3000".parse().unwrap();
        let config = build_config_from(
            "postgres://localhost/test",
            addr,
            &ServerRuntimeConfig::default(),
            &DatabaseRuntimeConfig::default(),
            false,
            None,
        )
        .expect("build_config_from");
        assert_eq!(config.bind_addr, addr);
    }

    #[test]
    fn test_build_config_introspection_enabled() {
        let addr: SocketAddr = "0.0.0.0:8080".parse().unwrap();
        let config = build_config_from(
            "postgres://localhost/test",
            addr,
            &ServerRuntimeConfig::default(),
            &DatabaseRuntimeConfig::default(),
            true,
            None,
        )
        .expect("build_config_from");
        assert!(config.introspection_enabled);
        assert!(!config.introspection_require_auth);
    }

    #[test]
    fn test_build_config_introspection_disabled() {
        let addr: SocketAddr = "0.0.0.0:8080".parse().unwrap();
        let config = build_config_from(
            "postgres://localhost/test",
            addr,
            &ServerRuntimeConfig::default(),
            &DatabaseRuntimeConfig::default(),
            false,
            None,
        )
        .expect("build_config_from");
        assert!(!config.introspection_enabled);
    }

    /// The env keys `ServerArgs::from_env` reads for the auth switches, unset so a case
    /// observes only what `fraiseql run` writes.
    const AUTH_SWITCH_ENV: [&str; 8] = [
        "DATABASE_URL",
        "FRAISEQL_INTROSPECTION_ENABLED",
        "FRAISEQL_INTROSPECTION_REQUIRE_AUTH",
        "FRAISEQL_METADATA_REQUIRE_AUTH",
        "FRAISEQL_SCHEMA_EXPORT_REQUIRE_AUTH",
        "FRAISEQL_SERVICE_SDL_REQUIRE_AUTH",
        "FRAISEQL_PLAYGROUND_REQUIRE_AUTH",
        "FRAISEQL_SUBSCRIPTION_REQUIRE_AUTH",
    ];

    /// An `[auth]` validator whose JWKS URI is pinned, as a server file declares it.
    const AUTH: &str = "[auth]\naudience = \"https://api.example.test\"\n\
                        jwks_uri = \"https://idp.example.test/.well-known/jwks.json\"\n";

    /// What `fraiseql run` hands its server, with or without `--introspection`, from a
    /// server file holding `server_toml` when there is one.
    fn handed_to_the_server(introspection: bool, server_toml: Option<&str>) -> ServerConfig {
        let dir = TempDir::new().unwrap();
        let file = server_toml.map(|toml| server_file(&dir, toml));
        temp_env::with_vars_unset(AUTH_SWITCH_ENV, || {
            build_config_from(
                "postgres://localhost/test",
                "127.0.0.1:8080".parse().unwrap(),
                &ServerRuntimeConfig::default(),
                &DatabaseRuntimeConfig::default(),
                introspection,
                file.as_ref(),
            )
            .expect("build_config_from")
        })
    }

    /// Every switch but introspection's still requires a credential, wherever `/graphql`
    /// requires one.
    fn assert_no_other_endpoint_is_opened(config: &ServerConfig) {
        assert!(config.schema_export_requires_auth(), "schema export");
        assert!(config.metadata_requires_auth(), "metadata");
        assert!(config.service_sdl_requires_auth(), "service SDL");
        assert!(config.subscription_requires_auth(true), "subscriptions");
        assert!(config.playground_requires_auth(true), "playground");
    }

    #[test]
    fn a_server_file_that_enables_introspection_keeps_it_behind_auth_under_run() {
        let config = handed_to_the_server(false, Some("introspection_enabled = true\n"));
        assert!(config.introspection_enabled);
        assert!(
            config.introspection_require_auth,
            "run must not lower an auth switch the server file left at its default"
        );
        assert_no_other_endpoint_is_opened(&config);
    }

    #[test]
    fn run_without_the_introspection_flag_lowers_no_auth_switch() {
        let config = handed_to_the_server(false, None);
        assert!(!config.introspection_enabled);
        assert!(config.introspection_require_auth);
        assert_no_other_endpoint_is_opened(&config);
    }

    #[test]
    fn a_server_file_that_opens_introspection_is_honoured_under_run() {
        let config = handed_to_the_server(
            false,
            Some("introspection_enabled = true\nintrospection_require_auth = false\n"),
        );
        assert!(config.introspection_enabled && !config.introspection_require_auth);
        assert_no_other_endpoint_is_opened(&config);
    }

    #[test]
    fn the_introspection_flag_opens_introspection_and_nothing_else() {
        let config = handed_to_the_server(true, None);
        assert!(config.introspection_enabled && !config.introspection_require_auth);
        assert_no_other_endpoint_is_opened(&config);
    }

    /// What `f` logs at warn level and above, as plain text.
    fn warnings_of(f: impl FnOnce()) -> String {
        #[derive(Clone, Default)]
        struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Captured {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(move || writer.clone())
            .finish();
        fraiseql_test_support::tracing_capture::with_default(subscriber, f);
        let log = captured.0.lock().unwrap().clone();
        String::from_utf8(log).unwrap()
    }

    #[test]
    fn the_introspection_flag_warns_where_callers_are_authenticated() {
        let log = warnings_of(|| {
            handed_to_the_server(true, Some(AUTH));
        });
        assert!(log.contains("--introspection"), "no warning names the flag: {log:?}");
    }

    #[test]
    fn the_introspection_flag_does_not_warn_where_no_caller_is_authenticated() {
        let log = warnings_of(|| {
            handed_to_the_server(true, None);
        });
        assert!(!log.contains("--introspection"), "{log}");
    }

    #[test]
    fn test_build_config_pool_sizes_from_db_cfg() {
        let addr: SocketAddr = "0.0.0.0:8080".parse().unwrap();
        let db_cfg = DatabaseRuntimeConfig {
            pool_min: 5,
            pool_max: 50,
            ..Default::default()
        };
        let config = build_config_from(
            "postgres://localhost/test",
            addr,
            &ServerRuntimeConfig::default(),
            &db_cfg,
            false,
            None,
        )
        .expect("build_config_from");
        assert_eq!(config.pool_min_size, 5);
        assert_eq!(config.pool_max_size, 50);
    }

    #[test]
    fn test_build_config_cors_origins_from_server_cfg() {
        let addr: SocketAddr = "0.0.0.0:8080".parse().unwrap();
        let server_cfg = ServerRuntimeConfig {
            cors: crate::config::runtime::CorsRuntimeConfig {
                origins: vec!["https://example.com".to_string()],
            },
            ..Default::default()
        };
        let config = build_config_from(
            "postgres://localhost/test",
            addr,
            &server_cfg,
            &DatabaseRuntimeConfig::default(),
            false,
            None,
        )
        .expect("build_config_from");
        assert_eq!(config.cors_origins, ["https://example.com"]);
    }

    /// A `"*"` in fraiseql.toml's `[server.cors] origins` reaches the server and is refused
    /// when `fraiseql run` boots it, rather than panicking while the CORS layer is built.
    #[tokio::test]
    async fn a_wildcard_cors_origin_in_fraiseql_toml_is_refused_at_boot() {
        let dir = TempDir::new().unwrap();
        let toml_path = dir.path().join("fraiseql.toml");
        std::fs::write(
            &toml_path,
            "[database]\nurl = \"postgresql://toml-host/testdb\"\n\n\
             [server.cors]\norigins = [\"*\"]\n",
        )
        .unwrap();
        let (db_url, addr, server_cfg, db_cfg) =
            temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
                resolve_runtime_config(&toml_path, None, None, None, None).unwrap()
            });
        let config = build_config_from(&db_url, addr, &server_cfg, &db_cfg, false, None).unwrap();

        // No database answers at `toml-host`: the refusal comes before any connection.
        let err = Box::pin(fraiseql_server::build_server(
            config,
            fraiseql_core::schema::CompiledSchema::new().into(),
        ))
        .await
        .err()
        .expect("a wildcard origin must be refused");
        assert!(err.to_string().contains("cors_origins"), "{err}");
    }

    #[test]
    fn test_resolve_runtime_config_database_url_from_toml() {
        let dir = TempDir::new().unwrap();
        let toml_path = dir.path().join("fraiseql.toml");
        std::fs::write(
            &toml_path,
            r#"
[project]
name = "test"
database_target = "postgresql"

[database]
url = "postgresql://toml-host/testdb"
"#,
        )
        .unwrap();

        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            let (db_url, _addr, _srv, _db) =
                resolve_runtime_config(&toml_path, None, None, None, None).unwrap();
            assert_eq!(db_url, "postgresql://toml-host/testdb");
        });
    }

    /// #1387: a `schema.json` takes its `[database]` from the project config the
    /// compile step reads — the nearest `fraiseql.toml` above it — not only a sibling.
    #[test]
    fn a_json_schema_reads_runtime_config_from_its_projects_config() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::create_dir(dir.path().join("schema")).unwrap();
        std::fs::write(
            dir.path().join("fraiseql.toml"),
            "[database]\nurl = \"postgresql://project-host/db\"\n",
        )
        .unwrap();
        let schema = dir.path().join("schema/schema.json");
        std::fs::write(&schema, "{}").unwrap();

        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            let (db_url, _addr, _srv, _db) =
                resolve_runtime_config(&schema, None, None, None, None).unwrap();
            assert_eq!(db_url, "postgresql://project-host/db");
        });
    }

    /// A project config that does not parse is an error, not a silent fallback to
    /// default `[server]`/`[database]` settings — the compile step refuses it too.
    #[test]
    fn an_unparseable_project_config_is_refused() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join("fraiseql.toml"), "[database\n").unwrap();
        let schema = dir.path().join("schema.json");
        std::fs::write(&schema, "{}").unwrap();

        let err =
            resolve_runtime_config(&schema, Some("postgresql://h/db".into()), None, None, None)
                .unwrap_err();
        assert!(format!("{err:#}").contains("fraiseql.toml"), "{err:#}");
    }

    #[test]
    fn test_resolve_runtime_config_cli_db_overrides_toml() {
        let dir = TempDir::new().unwrap();
        let toml_path = dir.path().join("fraiseql.toml");
        std::fs::write(
            &toml_path,
            r#"
[project]
name = "test"
database_target = "postgresql"

[database]
url = "postgresql://toml-host/testdb"
"#,
        )
        .unwrap();

        let (db_url, _addr, _srv, _db) = resolve_runtime_config(
            &toml_path,
            Some("postgresql://cli-host/clidb".to_string()),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(db_url, "postgresql://cli-host/clidb");
    }

    #[test]
    fn test_resolve_runtime_config_env_var_overrides_toml() {
        let dir = TempDir::new().unwrap();
        let toml_path = dir.path().join("fraiseql.toml");
        std::fs::write(
            &toml_path,
            r#"
[project]
name = "test"
database_target = "postgresql"

[database]
url = "postgresql://toml-host/testdb"
"#,
        )
        .unwrap();

        // The environment's `DATABASE_URL` is passed in, not set for the process.
        let (db_url, _addr, _srv, _db) = resolve_runtime_config_from(
            &toml_path,
            None,
            None,
            None,
            None,
            Some("postgresql://env-host/envdb".to_string()),
        )
        .unwrap();
        assert_eq!(db_url, "postgresql://env-host/envdb");
    }

    #[test]
    fn test_resolve_runtime_config_toml_port_used_when_cli_absent() {
        let dir = TempDir::new().unwrap();
        let toml_path = dir.path().join("fraiseql.toml");
        std::fs::write(
            &toml_path,
            r#"
[project]
name = "test"
database_target = "postgresql"

[database]
url = "postgresql://localhost/db"

[server]
host = "127.0.0.1"
port = 9999
"#,
        )
        .unwrap();

        temp_env::with_vars(
            [
                ("DATABASE_URL", None::<&str>),
                ("FRAISEQL_HOST", None::<&str>),
                ("FRAISEQL_PORT", None::<&str>),
            ],
            || {
                let (_db_url, addr, _srv, _db) =
                    resolve_runtime_config(&toml_path, None, None, None, None).unwrap();
                assert_eq!(addr.port(), 9999);
                assert_eq!(addr.ip().to_string(), "127.0.0.1");
            },
        );
    }

    #[test]
    fn test_resolve_runtime_config_cli_port_overrides_toml() {
        let dir = TempDir::new().unwrap();
        let toml_path = dir.path().join("fraiseql.toml");
        std::fs::write(
            &toml_path,
            r#"
[project]
name = "test"
database_target = "postgresql"

[database]
url = "postgresql://localhost/db"

[server]
port = 9999
"#,
        )
        .unwrap();

        temp_env::with_vars(
            [
                ("DATABASE_URL", None::<&str>),
                ("FRAISEQL_PORT", None::<&str>),
            ],
            || {
                let (_db_url, addr, _srv, _db) =
                    resolve_runtime_config(&toml_path, None, Some(7777), None, None).unwrap();
                assert_eq!(addr.port(), 7777);
            },
        );
    }

    #[test]
    fn test_resolve_runtime_config_invalid_primary_toml_is_fatal() {
        let dir = TempDir::new().unwrap();
        let toml_path = dir.path().join("fraiseql.toml");
        std::fs::write(&toml_path, "this is [not valid toml !!!").unwrap();

        let result = resolve_runtime_config(&toml_path, None, None, None, None);
        assert!(result.is_err(), "invalid primary TOML must be fatal");
    }

    #[test]
    fn test_resolve_runtime_config_port_zero_rejected() {
        let dir = TempDir::new().unwrap();
        let toml_path = dir.path().join("fraiseql.toml");
        std::fs::write(
            &toml_path,
            r#"
[project]
name = "test"
database_target = "postgresql"

[database]
url = "postgresql://localhost/db"

[server]
port = 0
"#,
        )
        .unwrap();

        temp_env::with_vars(
            [
                ("DATABASE_URL", None::<&str>),
                ("FRAISEQL_PORT", None::<&str>),
            ],
            || {
                let result = resolve_runtime_config(&toml_path, None, None, None, None);
                let msg = result.expect_err("expected Err for port=0").to_string();
                assert!(msg.contains("port"), "got: {msg}");
            },
        );
    }

    #[test]
    fn test_resolve_runtime_config_pool_range_rejected() {
        let dir = TempDir::new().unwrap();
        let toml_path = dir.path().join("fraiseql.toml");
        std::fs::write(
            &toml_path,
            r#"
[project]
name = "test"
database_target = "postgresql"

[database]
url = "postgresql://localhost/db"
pool_min = 50
pool_max = 10
"#,
        )
        .unwrap();

        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            let result = resolve_runtime_config(&toml_path, None, None, None, None);
            let msg = result.expect_err("expected Err for pool_min > pool_max").to_string();
            assert!(msg.contains("pool_min"), "got: {msg}");
        });
    }

    #[test]
    fn test_resolve_runtime_config_no_db_url_returns_error() {
        let dir = TempDir::new().unwrap();
        let toml_path = dir.path().join("fraiseql.toml");
        std::fs::write(
            &toml_path,
            r#"
[project]
name = "test"
database_target = "postgresql"
"#,
        )
        .unwrap();

        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            let result = resolve_runtime_config(&toml_path, None, None, None, None);
            let msg = result.expect_err("expected Err for missing database URL").to_string();
            assert!(msg.contains("database URL"), "got: {msg}");
        });
    }
}

mod sbom_tests {
    use std::str::FromStr;

    use super::super::sbom::*;

    #[test]
    fn test_sbom_format_from_str() {
        assert_eq!(SbomFormat::from_str("cyclonedx").unwrap(), SbomFormat::CycloneDx);
        assert_eq!(SbomFormat::from_str("cdx").unwrap(), SbomFormat::CycloneDx);
        assert_eq!(SbomFormat::from_str("spdx").unwrap(), SbomFormat::Spdx);
        assert!(SbomFormat::from_str("csv").is_err(), "expected Err for unknown format 'csv'");
    }

    #[test]
    fn test_generate_cyclonedx() {
        let packages = vec![
            CargoLockPackage {
                name:    "serde".to_string(),
                version: "1.0.200".to_string(),
                source:  Some("registry+https://github.com/rust-lang/crates.io-index".to_string()),
            },
            CargoLockPackage {
                name:    "tokio".to_string(),
                version: "1.42.0".to_string(),
                source:  Some("registry+https://github.com/rust-lang/crates.io-index".to_string()),
            },
        ];

        let result = generate_cyclonedx("test-app", "1.0.0", &packages).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&result).unwrap();

        assert_eq!(parsed["bomFormat"], "CycloneDX");
        assert_eq!(parsed["specVersion"], "1.5");
        assert_eq!(parsed["metadata"]["component"]["name"], "test-app");
        assert_eq!(parsed["components"].as_array().unwrap().len(), 2);
        assert_eq!(parsed["components"][0]["name"], "serde");
        assert!(
            parsed["components"][0]["purl"]
                .as_str()
                .unwrap()
                .contains("pkg:cargo/serde@1.0.200")
        );
    }

    #[test]
    fn test_generate_spdx() {
        let packages = vec![CargoLockPackage {
            name:    "anyhow".to_string(),
            version: "1.0.0".to_string(),
            source:  Some("registry+https://github.com/rust-lang/crates.io-index".to_string()),
        }];

        let result = generate_spdx("test-app", "0.1.0", &packages).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&result).unwrap();

        assert_eq!(parsed["spdxVersion"], "SPDX-2.3");
        assert_eq!(parsed["packages"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["packages"][0]["name"], "anyhow");
    }

    #[test]
    fn test_find_cargo_lock() {
        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let workspace_root = manifest_dir.parent().unwrap().parent().unwrap();
        let cargo_lock = workspace_root.join("Cargo.lock");
        assert!(cargo_lock.exists(), "Should find Cargo.lock in workspace root");
    }

    #[test]
    fn test_parse_cargo_lock() {
        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let workspace_root = manifest_dir.parent().unwrap().parent().unwrap();
        let cargo_lock = workspace_root.join("Cargo.lock");
        let content = std::fs::read_to_string(&cargo_lock).unwrap();
        let packages = parse_cargo_lock_content(&content).unwrap();
        assert!(!packages.is_empty(), "Cargo.lock should contain packages");

        let has_serde = packages.iter().any(|p| p.name == "serde");
        assert!(has_serde, "Should contain serde dependency");
    }

    #[test]
    fn test_days_to_date_epoch() {
        let (y, m, d) = days_to_date(0);
        assert_eq!((y, m, d), (1970, 1, 1));
    }

    #[test]
    fn test_days_to_date_known() {
        let (y, m, d) = days_to_date(19_723);
        assert_eq!((y, m, d), (2024, 1, 1));
    }

    #[test]
    fn test_chrono_now_utc_format() {
        let ts = chrono_now_utc();
        assert!(ts.ends_with('Z'));
        assert!(ts.contains('T'));
        assert_eq!(ts.len(), 20);
    }
}

mod validate_tests {
    use std::io::Write;

    use tempfile::NamedTempFile;

    use super::super::validate::*;

    fn create_valid_schema() -> String {
        serde_json::json!({
            "types": [
                {
                    "name": "User",
                    "sql_source": "v_user",
                    "jsonb_column": "data",
                    "fields": [
                        {"name": "id", "field_type": "ID"},
                        {"name": "profile", "field_type": {"Object": "Profile"}, "nullable": true}
                    ],
                    "implements": []
                },
                {
                    "name": "Profile",
                    "sql_source": "v_profile",
                    "jsonb_column": "data",
                    "fields": [
                        {"name": "bio", "field_type": "String", "nullable": true}
                    ],
                    "implements": []
                }
            ],
            "queries": [
                {
                    "name": "users",
                    "sql_source": "v_user",
                    "return_type": "[User]",
                    "arguments": [],
                    "max_results": 1000
                }
            ],
            "mutations": [],
            "subscriptions": [],
            "enums": [],
            "input_types": [],
            "interfaces": [],
            "unions": [],
            "directives": [],
            "observers": []
        })
        .to_string()
    }

    fn create_schema_with_cycle() -> String {
        serde_json::json!({
            "types": [
                {
                    "name": "A",
                    "sql_source": "v_a",
                    "jsonb_column": "data",
                    "fields": [
                        {"name": "id", "field_type": "ID"},
                        {"name": "b", "field_type": {"Object": "B"}}
                    ],
                    "implements": []
                },
                {
                    "name": "B",
                    "sql_source": "v_b",
                    "jsonb_column": "data",
                    "fields": [
                        {"name": "id", "field_type": "ID"},
                        {"name": "a", "field_type": {"Object": "A"}}
                    ],
                    "implements": []
                }
            ],
            "queries": [
                {
                    "name": "items",
                    "sql_source": "v_a",
                    "return_type": "[A]",
                    "arguments": [],
                    "max_results": 1000
                }
            ],
            "mutations": [],
            "subscriptions": [],
            "enums": [],
            "input_types": [],
            "interfaces": [],
            "unions": [],
            "directives": [],
            "observers": []
        })
        .to_string()
    }

    fn create_schema_with_unused() -> String {
        serde_json::json!({
            "types": [
                {
                    "name": "User",
                    "sql_source": "v_user",
                    "jsonb_column": "data",
                    "fields": [
                        {"name": "id", "field_type": "ID"}
                    ],
                    "implements": []
                },
                {
                    "name": "OrphanType",
                    "sql_source": "v_orphan",
                    "jsonb_column": "data",
                    "fields": [
                        {"name": "data", "field_type": "String"}
                    ],
                    "implements": []
                }
            ],
            "queries": [
                {
                    "name": "users",
                    "sql_source": "v_user",
                    "return_type": "[User]",
                    "arguments": [],
                    "max_results": 1000
                }
            ],
            "mutations": [],
            "subscriptions": [],
            "enums": [],
            "input_types": [],
            "interfaces": [],
            "unions": [],
            "directives": [],
            "observers": []
        })
        .to_string()
    }

    #[test]
    fn test_validate_valid_schema() {
        let schema = create_valid_schema();
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(schema.as_bytes()).unwrap();

        let opts = ValidateOptions {
            check_cycles: true,
            check_unused: true,
            strict:       false,
            filter_types: vec![],
        };

        let result = run_with_options(temp_file.path().to_str().unwrap(), opts).unwrap();
        assert_eq!(result.status, "success");
    }

    #[test]
    fn test_validate_detects_cycles() {
        let schema = create_schema_with_cycle();
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(schema.as_bytes()).unwrap();

        let opts = ValidateOptions {
            check_cycles: true,
            check_unused: false,
            strict:       false,
            filter_types: vec![],
        };

        let result = run_with_options(temp_file.path().to_str().unwrap(), opts).unwrap();
        assert_eq!(result.status, "validation-failed");
        assert!(result.errors.iter().any(|e| e.contains("Circular")));
    }

    #[test]
    fn test_validate_cycles_disabled() {
        let schema = create_schema_with_cycle();
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(schema.as_bytes()).unwrap();

        let opts = ValidateOptions {
            check_cycles: false,
            check_unused: false,
            strict:       false,
            filter_types: vec![],
        };

        let result = run_with_options(temp_file.path().to_str().unwrap(), opts).unwrap();
        assert_eq!(result.status, "success");
    }

    #[test]
    fn test_validate_unused_as_warning() {
        let schema = create_schema_with_unused();
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(schema.as_bytes()).unwrap();

        let opts = ValidateOptions {
            check_cycles: true,
            check_unused: true,
            strict:       false,
            filter_types: vec![],
        };

        let result = run_with_options(temp_file.path().to_str().unwrap(), opts).unwrap();
        assert_eq!(result.status, "success");
        assert!(!result.warnings.is_empty(), "expected warnings, found none");
        assert!(result.warnings.iter().any(|w| w.contains("OrphanType")));
    }

    #[test]
    fn test_validate_strict_mode() {
        let schema = create_schema_with_unused();
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(schema.as_bytes()).unwrap();

        let opts = ValidateOptions {
            check_cycles: true,
            check_unused: true,
            strict:       true,
            filter_types: vec![],
        };

        let result = run_with_options(temp_file.path().to_str().unwrap(), opts).unwrap();
        assert_eq!(result.status, "validation-failed");
        assert!(result.errors.iter().any(|e| e.contains("OrphanType")));
    }

    #[test]
    fn test_validate_type_filter() {
        let schema = create_valid_schema();
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(schema.as_bytes()).unwrap();

        let opts = ValidateOptions {
            check_cycles: true,
            check_unused: false,
            strict:       false,
            filter_types: vec!["User".to_string()],
        };

        let result = run_with_options(temp_file.path().to_str().unwrap(), opts).unwrap();
        assert_eq!(result.status, "success");
        let data = result.data.unwrap();
        let type_analysis = data.get("type_analysis").unwrap().as_array().unwrap();
        assert_eq!(type_analysis.len(), 1);
        assert_eq!(type_analysis[0]["name"], "User");
    }

    #[test]
    fn test_validate_type_filter_not_found() {
        let schema = create_valid_schema();
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(schema.as_bytes()).unwrap();

        let opts = ValidateOptions {
            check_cycles: true,
            check_unused: false,
            strict:       false,
            filter_types: vec!["NonExistent".to_string()],
        };

        let result = run_with_options(temp_file.path().to_str().unwrap(), opts).unwrap();
        assert_eq!(result.status, "success");
        assert!(result.warnings.iter().any(|w| w.contains("NonExistent")));
    }

    #[test]
    fn test_validate_result_structure() {
        let schema = create_valid_schema();
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(schema.as_bytes()).unwrap();

        let opts = ValidateOptions::default();
        let result = run_with_options(temp_file.path().to_str().unwrap(), opts).unwrap();

        let data = result.data.unwrap();
        assert!(data.get("schema_path").is_some());
        assert!(data.get("valid").is_some());
        assert!(data.get("type_count").is_some());
        assert!(data.get("query_count").is_some());
        assert!(data.get("mutation_count").is_some());
    }
}

mod validate_documents_tests {
    use sha2::{Digest, Sha256};

    use super::super::validate_documents::*;

    #[test]
    fn test_rejects_manifest_exceeding_size_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.json");

        let size = usize::try_from(MAX_MANIFEST_BYTES).unwrap() + 1;
        std::fs::write(&path, vec![b'x'; size]).unwrap();

        let formatter = crate::output::OutputFormatter::new(false, false);
        let result = run(path.to_str().unwrap(), None, None, &formatter);
        let msg = result.expect_err("expected Err for oversized manifest").to_string();
        assert!(msg.contains("too large"), "expected size error, got: {msg}");
    }

    #[test]
    fn test_rejects_unknown_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manifest.json");

        let manifest = serde_json::json!({
            "version": 99,
            "documents": {}
        });
        std::fs::write(&path, serde_json::to_string(&manifest).unwrap()).unwrap();

        let formatter = crate::output::OutputFormatter::new(false, false);
        let result = run(path.to_str().unwrap(), None, None, &formatter);
        let msg = result.expect_err("expected Err for unknown manifest version").to_string();
        assert!(
            msg.contains("Unsupported manifest version"),
            "expected version error, got: {msg}"
        );
    }

    #[test]
    fn valid_manifest_passes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manifest.json");

        let query = "{ users { id } }";
        let hash = hex::encode(Sha256::digest(query.as_bytes()));
        let manifest = serde_json::json!({
            "version": 1,
            "documents": {
                format!("sha256:{hash}"): query
            }
        });
        std::fs::write(&path, serde_json::to_string(&manifest).unwrap()).unwrap();

        let formatter = crate::output::OutputFormatter::new(false, false);
        let result = run(path.to_str().unwrap(), None, None, &formatter).unwrap();
        assert!(result);
    }

    #[test]
    fn mismatched_hash_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manifest.json");

        let manifest = serde_json::json!({
            "version": 1,
            "documents": {
                "sha256:0000000000000000000000000000000000000000000000000000000000000000": "{ users { id } }"
            }
        });
        std::fs::write(&path, serde_json::to_string(&manifest).unwrap()).unwrap();

        let formatter = crate::output::OutputFormatter::new(false, false);
        let result = run(path.to_str().unwrap(), None, None, &formatter).unwrap();
        assert!(!result);
    }

    #[test]
    fn invalid_hash_length_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manifest.json");

        let manifest = serde_json::json!({
            "version": 1,
            "documents": {
                "sha256:tooshort": "{ users { id } }"
            }
        });
        std::fs::write(&path, serde_json::to_string(&manifest).unwrap()).unwrap();

        let formatter = crate::output::OutputFormatter::new(false, false);
        let result = run(path.to_str().unwrap(), None, None, &formatter).unwrap();
        assert!(!result);
    }
}

mod validate_facts_tests {
    use fraiseql_core::compiler::fact_table::{
        DimensionColumn, FactTableMetadata, FilterColumn, MeasureColumn, SqlType,
    };

    use super::super::validate_facts::*;

    #[test]
    fn test_validation_issue_error() {
        let issue = ValidationIssue::error("tf_sales".to_string(), "Table not found".to_string());
        assert_eq!(issue.severity, IssueSeverity::Error);
        assert_eq!(issue.table_name, "tf_sales");
    }

    #[test]
    fn test_validation_issue_warning() {
        let issue = ValidationIssue::warning(
            "tf_orders".to_string(),
            "Table exists but not declared".to_string(),
        );
        assert_eq!(issue.severity, IssueSeverity::Warning);
    }

    fn make_metadata(
        measures: Vec<MeasureColumn>,
        dim_name: &str,
        filters: Vec<FilterColumn>,
    ) -> FactTableMetadata {
        FactTableMetadata {
            table_name: "tf_sales".to_string(),
            type_name: None,
            row_scope: fraiseql_core::compiler::fact_table::FactRowScope::Server,
            inject_params: indexmap::IndexMap::default(),
            measures,
            dimensions: DimensionColumn {
                name:  dim_name.to_string(),
                paths: vec![],
            },
            denormalized_filters: filters,
            calendar_dimensions: vec![],
            grain: None,
            native_dimension_mapping: std::collections::HashMap::new(),
        }
    }

    #[test]
    fn test_compare_metadata_matching() {
        let declared = make_metadata(
            vec![
                MeasureColumn {
                    name:       "revenue".to_string(),
                    sql_type:   SqlType::Decimal,
                    nullable:   false,
                    additivity: fraiseql_core::compiler::fact_table::Additivity::Additive,
                    column:     None,
                },
                MeasureColumn {
                    name:       "quantity".to_string(),
                    sql_type:   SqlType::Int,
                    nullable:   false,
                    additivity: fraiseql_core::compiler::fact_table::Additivity::Additive,
                    column:     None,
                },
            ],
            "data",
            vec![FilterColumn {
                name:      "customer_id".to_string(),
                sql_type:  SqlType::Uuid,
                indexed:   true,
                hierarchy: None,
            }],
        );
        let actual = declared.clone();

        let issues = compare_metadata("tf_sales", &declared, &actual);
        let errors: Vec<_> = issues.iter().filter(|i| i.severity == IssueSeverity::Error).collect();
        assert!(errors.is_empty(), "Unexpected errors: {errors:?}");
    }

    #[test]
    fn test_compare_metadata_missing_measure() {
        let declared = make_metadata(
            vec![
                MeasureColumn {
                    name:       "revenue".to_string(),
                    sql_type:   SqlType::Decimal,
                    nullable:   false,
                    additivity: fraiseql_core::compiler::fact_table::Additivity::Additive,
                    column:     None,
                },
                MeasureColumn {
                    name:       "profit".to_string(),
                    sql_type:   SqlType::Decimal,
                    nullable:   false,
                    additivity: fraiseql_core::compiler::fact_table::Additivity::Additive,
                    column:     None,
                },
            ],
            "data",
            vec![],
        );
        let actual = make_metadata(
            vec![MeasureColumn {
                name:       "revenue".to_string(),
                sql_type:   SqlType::Decimal,
                nullable:   false,
                additivity: fraiseql_core::compiler::fact_table::Additivity::Additive,
                column:     None,
            }],
            "data",
            vec![],
        );

        let issues = compare_metadata("tf_sales", &declared, &actual);
        let errors: Vec<_> = issues.iter().filter(|i| i.severity == IssueSeverity::Error).collect();
        assert_eq!(errors.len(), 1);
        assert!(errors[0].message.contains("profit"));
    }

    /// A measure stored under another column is that column in the database: it is found
    /// there, and its declared type is checked against the column's.
    #[test]
    fn test_compare_metadata_matches_a_measure_on_its_column() {
        let measure = |name: &str, sql_type: SqlType, column: Option<&str>| MeasureColumn {
            name: name.to_string(),
            sql_type,
            nullable: false,
            additivity: fraiseql_core::compiler::fact_table::Additivity::Additive,
            column: column.map(str::to_string),
        };
        let declared = make_metadata(
            vec![measure("volume", SqlType::Float, Some("volume_total"))],
            "data",
            vec![],
        );
        let actual =
            make_metadata(vec![measure("volume_total", SqlType::Decimal, None)], "data", vec![]);

        let issues = compare_metadata("tf_sales", &declared, &actual);
        assert!(
            issues.iter().all(|i| i.severity != IssueSeverity::Error),
            "found on its column: {issues:?}"
        );
        assert!(
            issues.iter().any(|i| i.message.contains("'volume' type mismatch")),
            "a column stored as numeric and declared Float is reported: {issues:?}"
        );

        let missing = make_metadata(vec![measure("volume", SqlType::Float, None)], "data", vec![]);
        let issues = compare_metadata("tf_sales", &declared, &missing);
        assert!(
            issues.iter().any(|i| i.severity == IssueSeverity::Error
                && i.message.contains("'volume' (column 'volume_total') not found")),
            "a column the table lacks is missing, whatever the name: {issues:?}"
        );
    }
}

mod query_tests {
    use serde_json::json;

    use super::super::query::{has_errors, parse_variables};

    #[test]
    fn parse_variables_none_is_none() {
        assert!(parse_variables(None).unwrap().is_none());
    }

    #[test]
    fn parse_variables_valid_object() {
        let v = parse_variables(Some(r#"{"id": 42}"#)).unwrap().unwrap();
        assert_eq!(v, json!({"id": 42}));
    }

    #[test]
    fn parse_variables_rejects_non_object() {
        assert!(parse_variables(Some("42")).is_err());
        assert!(parse_variables(Some("[1, 2]")).is_err());
    }

    #[test]
    fn parse_variables_rejects_invalid_json() {
        assert!(parse_variables(Some("{not json")).is_err());
    }

    #[test]
    fn has_errors_detects_non_empty_errors_array() {
        assert!(has_errors(&json!({"data": null, "errors": [{"message": "boom"}]})));
    }

    #[test]
    fn has_errors_false_for_clean_response() {
        assert!(!has_errors(&json!({"data": {"users": []}})));
        assert!(!has_errors(&json!({"data": {}, "errors": []})));
    }
}

mod doctor_runtime_tests {
    use fraiseql_core::schema::{
        ArgumentDefinition, CompiledSchema, FieldDefinition, FieldType, MutationDefinition,
        QueryDefinition, TypeDefinition, UnionDefinition,
    };

    use super::super::doctor::{
        minimal_mutation_probe, minimal_query_probe, minimal_selection_for_type,
        probe_requires_arguments,
    };

    fn user_type() -> TypeDefinition {
        let mut t = TypeDefinition::new("User", "v_user");
        t.fields.push(FieldDefinition::new("id", FieldType::Id));
        t.fields.push(FieldDefinition::new("name", FieldType::String));
        t
    }

    #[test]
    fn requires_arguments_true_for_required_arg() {
        let args = vec![ArgumentDefinition::new("id", FieldType::Id)];
        assert!(probe_requires_arguments(&args));
    }

    #[test]
    fn requires_arguments_false_for_optional_or_empty() {
        assert!(!probe_requires_arguments(&[]));
        let args = vec![ArgumentDefinition::optional("limit", FieldType::Int)];
        assert!(!probe_requires_arguments(&args));
    }

    #[test]
    fn minimal_selection_picks_first_scalar_field() {
        let mut schema = CompiledSchema::new();
        schema.types.push(user_type());
        assert_eq!(minimal_selection_for_type("User", &schema).as_deref(), Some("id"));
    }

    #[test]
    fn minimal_selection_falls_back_to_typename() {
        let mut schema = CompiledSchema::new();
        schema.types.push(TypeDefinition::new("Empty", "v_empty"));
        assert_eq!(minimal_selection_for_type("Empty", &schema).as_deref(), Some("__typename"));
    }

    #[test]
    fn minimal_selection_none_for_leaf_type() {
        let schema = CompiledSchema::new(); // "Int" is not an object type
        assert!(minimal_selection_for_type("Int", &schema).is_none());
    }

    /// A union return type is composite, so its probe needs a selection set —
    /// but a union lives in `schema.unions`, not `schema.types`, so the object
    /// lookup misses it and it used to fall through to the leaf branch. The
    /// resulting bare `mutation { createUser }` is refused by § 5.3.3 (#1357),
    /// which would turn every doctor probe of a success-or-error mutation into a
    /// validation failure instead of the write check it is there to run.
    #[test]
    fn minimal_selection_uses_typename_for_a_union() {
        let mut schema = CompiledSchema::new();
        schema.unions.push(UnionDefinition {
            name:         "CreateUserResult".into(),
            member_types: vec!["User".into()],
            description:  None,
        });
        assert_eq!(
            minimal_selection_for_type("CreateUserResult", &schema).as_deref(),
            Some("__typename")
        );
    }

    #[test]
    fn mutation_probe_for_a_union_payload_carries_a_selection_set() {
        let mut schema = CompiledSchema::new();
        schema.unions.push(UnionDefinition {
            name:         "CreateUserResult".into(),
            member_types: vec!["User".into()],
            description:  None,
        });
        schema.mutations.push(MutationDefinition::new("createUser", "CreateUserResult"));
        let op = minimal_mutation_probe(&schema.mutations[0], &schema).unwrap();
        assert_eq!(op, "mutation { createUser { __typename } }");
    }

    #[test]
    fn query_probe_for_object_return() {
        let mut schema = CompiledSchema::new();
        schema.types.push(user_type());
        schema.queries.push(QueryDefinition::new("users", "User"));
        let op = minimal_query_probe(&schema.queries[0], &schema).unwrap();
        assert_eq!(op, "{ users { id } }");
    }

    #[test]
    fn query_probe_for_scalar_return_has_no_subselection() {
        let mut schema = CompiledSchema::new();
        schema.queries.push(QueryDefinition::new("count", "Int"));
        let op = minimal_query_probe(&schema.queries[0], &schema).unwrap();
        assert_eq!(op, "{ count }");
    }

    #[test]
    fn query_probe_skipped_when_required_arg() {
        let mut schema = CompiledSchema::new();
        schema.types.push(user_type());
        let mut q = QueryDefinition::new("user", "User");
        q.arguments.push(ArgumentDefinition::new("id", FieldType::Id));
        schema.queries.push(q);
        assert!(minimal_query_probe(&schema.queries[0], &schema).is_none());
    }

    #[test]
    fn mutation_probe_dry_run_shape() {
        let mut schema = CompiledSchema::new();
        schema.types.push(user_type());
        schema.mutations.push(MutationDefinition::new("ping", "User"));
        let op = minimal_mutation_probe(&schema.mutations[0], &schema).unwrap();
        assert_eq!(op, "mutation { ping { id } }");
    }

    #[test]
    fn mutation_probe_skipped_when_required_arg() {
        let mut schema = CompiledSchema::new();
        let mut m = MutationDefinition::new("createUser", "User");
        m.arguments.push(ArgumentDefinition::new("name", FieldType::String));
        schema.mutations.push(m);
        assert!(minimal_mutation_probe(&schema.mutations[0], &schema).is_none());
    }
}

/// The DDL table/column namer is the acronym-aware one, not a second local implementation.
///
/// `commands::compile` carried its own `to_snake_case` that inserted a separator before
/// every uppercase character, so `HTTPServer` became `h_t_t_p_server` in emitted DDL while
/// the rest of the pipeline — which installs `fraiseql_core::utils::casing` at
/// `compile.rs:255` and uses it for JSONB key derivation — produced `http_server`. Two
/// casing systems that disagree about the same name produce DDL for a table the runtime
/// never looks in.
#[test]
fn ddl_snake_case_is_acronym_aware() {
    for (input, expected) in [
        ("ID", "id"),
        ("HTTPServer", "http_server"),
        ("IOError", "io_error"),
        ("User", "user"),
        ("UserProfile", "user_profile"),
        ("userID", "user_id"),
        // A registered `<word><digit>` acronym stays whole.
        ("s3Bucket", "s3_bucket"),
        ("oauth2Token", "oauth2_token"),
    ] {
        assert_eq!(
            super::compile::to_snake_case(input),
            expected,
            "{input} must lower to {expected}"
        );
    }
}

/// The DDL namer and the rest of the pipeline must be the *same* function, not two that
/// happen to agree on the cases someone thought to test.
///
/// `OAuth2Token` is in this list deliberately. It lowers to `o_auth_2_token`, not
/// `oauth2_token`: the acronym registry matches a `<word><digit>` token, and PascalCase
/// splits `OAuth` into `O` + `Auth` before the digit is reached, so `oauth2` is never the
/// candidate. The camelCase spelling the SDKs actually emit — `oauth2Token` — does lower
/// correctly. Widening the rule would mean suppressing the boundary after a single leading
/// capital, which also turns `XRay` into `xray` and `AToken` into `atoken`; this function
/// is the engine's one JSONB-key rule, so that is not a trade to make for a type name.
/// What matters here, and what this test pins, is that both namers agree.
#[test]
fn ddl_snake_case_matches_the_pipeline_namer() {
    for name in [
        "ID",
        "HTTPServer",
        "OAuth2Token",
        "oauth2Token",
        "IOError",
        "User",
        "UserProfile",
        "userID",
        "phone1",
        "s3Bucket",
    ] {
        assert_eq!(
            super::compile::to_snake_case(name),
            fraiseql_core::utils::to_snake_case(name),
            "the DDL namer disagrees with the pipeline namer about {name:?}"
        );
    }
}

/// #1341: `compile --database` names the PostgreSQL-only rule for a URL of a removed
/// engine, instead of failing later inside the connection pool with "invalid connection
/// string" (which also made the SQLite-compatibility warnings unreachable).
mod compile_database_url_tests {
    use super::super::compile::{CompileOptions, compile_to_schema};

    #[tokio::test]
    async fn a_removed_engine_url_is_refused_naming_postgresql_only() {
        let tmp = tempfile::tempdir().unwrap();
        let input = tmp.path().join("schema.toml");
        std::fs::write(&input, "[project]\nname = \"a\"\nversion = \"1\"\n").unwrap();
        let input = input.to_str().unwrap();

        for url in ["sqlite://x.db", "mysql://localhost/db", "mssql://h/db"] {
            let err = compile_to_schema(CompileOptions::new(input).with_database(url))
                .await
                .map(|_| ())
                .expect_err(url);
            let err = format!("{err:#}");
            assert!(err.contains("PostgreSQL-only"), "{url}: {err}");
        }
    }
}

/// `fraiseql compile` refuses what a server would refuse at load: a session variable must
/// be a custom setting, so `role` is refused here rather than at boot, and `app.role` loads.
mod session_variable_name_tests {
    use super::super::compile::{CompileOptions, compile_to_schema};

    async fn compile_with_variable(name: &str) -> anyhow::Result<()> {
        let tmp = tempfile::tempdir().unwrap();
        let input = tmp.path().join("schema.toml");
        std::fs::write(
            &input,
            format!(
                "[project]\nname = \"a\"\nversion = \"1\"\n\n\
                 [types.User]\nsql_source = \"v_user\"\n\
                 [types.User.fields.id]\ntype = \"ID\"\nnullable = false\n\n\
                 [[session_variables.variables]]\nname = \"{name}\"\nsource = \"jwt\"\n\
                 claim = \"role\"\n"
            ),
        )
        .unwrap();
        compile_to_schema(CompileOptions::new(input.to_str().unwrap()))
            .await
            .map(|_| ())
    }

    #[tokio::test]
    async fn a_session_variable_that_is_not_a_custom_setting_is_refused_at_compile() {
        let err = format!("{:#}", compile_with_variable("role").await.expect_err("role"));
        assert!(err.contains("`role`, which is not a custom setting name"), "{err}");
        compile_with_variable("app.role").await.expect("a custom setting compiles");
    }

    async fn compile_from_header(header: &str, security: &str) -> anyhow::Result<()> {
        let tmp = tempfile::tempdir().unwrap();
        let input = tmp.path().join("schema.toml");
        std::fs::write(
            &input,
            format!(
                "[project]\nname = \"a\"\nversion = \"1\"\n\n{security}\n\
                 [types.User]\nsql_source = \"v_user\"\n\
                 [types.User.fields.id]\ntype = \"ID\"\nnullable = false\n\n\
                 [[session_variables.variables]]\nname = \"app.value\"\nsource = \"header\"\n\
                 header = \"{header}\"\n"
            ),
        )
        .unwrap();
        compile_to_schema(CompileOptions::new(input.to_str().unwrap()))
            .await
            .map(|_| ())
    }

    /// A header a credential is read from is refused as a session variable's source at
    /// compile, as the server refuses it at load: the fixed names in any case, and the
    /// header `[security.api_keys] header` names whether or not API keys are enabled.
    #[tokio::test]
    async fn a_session_variable_from_a_credential_header_is_refused_at_compile() {
        for header in [
            "authorization",
            "Authorization",
            "proxy-authorization",
            "Proxy-Authorization",
            "cookie",
            "Cookie",
            "x-api-key",
            "X-API-Key",
        ] {
            let err = format!("{:#}", compile_from_header(header, "").await.expect_err(header));
            assert!(err.contains("`app.value`"), "{header}: {err}");
            assert!(err.contains(&format!("`{header}`")), "{header}: {err}");
        }
        for enabled in [true, false] {
            let security =
                format!("[security.api_keys]\nenabled = {enabled}\nheader = \"X-Tenant-Key\"\n");
            for header in ["x-tenant-key", "X-TENANT-KEY"] {
                let err = format!(
                    "{:#}",
                    compile_from_header(header, &security).await.expect_err(header)
                );
                assert!(err.contains("[security.api_keys]"), "{enabled} {header}: {err}");
            }
            compile_from_header("x-tenant-id", &security)
                .await
                .expect("another header compiles beside API keys");
        }
        compile_from_header("x-tenant-id", "").await.expect("another header compiles");
    }
}

/// #1385: a contract error a project default caused names the default, once.
mod default_collision_tests {
    use super::super::compile::{default_caused, default_collision};
    use crate::schema::mutation_contract::ContractViolation;

    fn added(keys: &[&str]) -> Vec<String> {
        keys.iter().map(ToString::to_string).collect()
    }

    /// The function takes exactly what the call would send without the default.
    #[test]
    fn an_arity_short_by_the_default_supplied_parameters_is_the_defaults() {
        let v = ContractViolation::ArityMismatch {
            expected: 4,
            found:    vec![3],
        };
        assert_eq!(default_caused(&v, &added(&["org_id"])).as_deref(), Some("org_id"));
    }

    /// Any other arity is the function's own error: attributing it would hide it.
    #[test]
    fn an_arity_the_default_does_not_explain_is_not_attributed() {
        let v = ContractViolation::ArityMismatch {
            expected: 4,
            found:    vec![1],
        };
        assert_eq!(default_caused(&v, &added(&["org_id"])), None);
        let v = ContractViolation::ArityMismatch {
            expected: 4,
            found:    vec![3],
        };
        assert_eq!(default_caused(&v, &[]), None, "no default, no attribution");
    }

    #[test]
    fn a_name_mismatch_on_a_default_supplied_parameter_is_the_defaults() {
        let v = ContractViolation::InjectNameMismatch {
            position: 1,
            expected: "org_id".into(),
            actual:   "p_org".into(),
        };
        assert_eq!(default_caused(&v, &added(&["org_id"])).as_deref(), Some("org_id"));
        assert_eq!(default_caused(&v, &added(&["user_id"])), None);
    }

    #[test]
    fn the_collision_names_the_default_the_count_and_the_way_out() {
        let mutations: Vec<String> = (1..=7).map(|i| format!("m{i}")).collect();
        let message = default_collision("org_id", &mutations);
        assert!(message.contains("adds `org_id` to 7 mutation(s)"), "{message}");
        assert!(message.contains("`m5`, and 2 more"), "{message}");
        assert!(message.contains("exclude_inject_defaults"), "{message}");
    }
}

#[cfg(test)]
mod declared_fact_tables_tests {
    use super::super::validate_facts::declared_fact_tables;
    use crate::schema::{IntermediateSchema, SchemaConverter};

    /// The `fact_tables` an authoring `schema.json` carries: an array.
    const AUTHORING: &str = r#"{"fact_tables": [{"table_name": "tf_sales", "measures": [],
        "dimensions": {"name": "data", "paths": []}, "denormalized_filters": []}]}"#;

    fn names(schema_json: &str) -> Vec<String> {
        let mut names: Vec<String> =
            declared_fact_tables(schema_json).expect("a valid schema").into_keys().collect();
        names.sort();
        names
    }

    #[test]
    fn an_authoring_schema_declares_its_fact_tables() {
        assert_eq!(names(AUTHORING), ["tf_sales"]);
    }

    #[test]
    fn a_compiled_schema_declares_its_fact_tables() {
        let intermediate: IntermediateSchema =
            serde_json::from_str(AUTHORING).expect("the authoring fixture parses");
        let compiled = SchemaConverter::convert(intermediate).expect("the fixture compiles");
        let json = compiled.to_json().expect("the compiled schema serializes");
        assert_eq!(names(&json), ["tf_sales"]);
    }

    #[test]
    fn a_malformed_schema_is_an_error_not_zero_tables() {
        let result = declared_fact_tables(r#"{"fact_tables": 5}"#);
        assert!(result.is_err(), "a schema neither format accepts must fail, got {result:?}");
    }
}

/// `doctor`, `migrate` and `sbom` read `fraiseql.toml` as the compiler does: one grammar,
/// `${VAR}` expanded, a retired spelling refused by name.
mod one_grammar_reader_tests {
    use std::path::Path;

    use super::super::{
        doctor::{CheckStatus, check_rls_cache_coherence, check_tls, check_toml_parses},
        migrate::configured_database_in,
        sbom::project_metadata_in,
    };

    fn project_with(toml: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fraiseql.toml");
        std::fs::write(&path, toml).unwrap();
        (dir, path)
    }

    #[test]
    fn migrate_expands_the_database_url_it_reads() {
        let (_dir, path) = project_with("[database]\nurl = \"${FQ_READER_DB_URL}\"\n");
        temp_env::with_var("FQ_READER_DB_URL", Some("postgres://db.internal/app"), || {
            let database = configured_database_in(&path).unwrap().expect("a URL is written");
            assert_eq!(database.url, "postgres://db.internal/app");
        });
    }

    #[test]
    fn migrate_refuses_a_retired_spelling_by_name() {
        let (_dir, path) = project_with("[fraiseql.security]\nmulti_tenant = false\n");
        let refused = configured_database_in(&path).map(|_| ()).unwrap_err();
        assert!(format!("{refused:#}").contains("[security]"), "{refused:#}");
    }

    #[test]
    fn sbom_expands_the_project_version_it_reads() {
        let (_dir, path) =
            project_with("[project]\nname = \"app\"\nversion = \"${FQ_READER_VERSION}\"\n");
        temp_env::with_var("FQ_READER_VERSION", Some("4.2.0"), || {
            let metadata = project_metadata_in(&path).unwrap();
            assert_eq!(metadata, Some(("app".to_string(), "4.2.0".to_string())));
        });
    }

    /// A file that does not load is an error, not a silent fall back to `Cargo.toml`'s
    /// name.
    #[test]
    fn sbom_refuses_a_file_that_does_not_load() {
        let (_dir, path) = project_with("[project]\nname = \"app\"\nnmae = \"typo\"\n");
        assert!(project_metadata_in(&path).is_err());
    }

    #[test]
    fn sbom_names_nothing_from_a_file_that_writes_no_project_metadata() {
        let (_dir, path) = project_with("[server]\nport = 8000\n");
        assert_eq!(project_metadata_in(&path).unwrap(), None);
    }

    #[test]
    fn doctor_finds_a_certificate_named_through_an_env_var() {
        let cert = tempfile::NamedTempFile::new().unwrap();
        let (_dir, path) = project_with(
            "[server.tls]\nenabled = true\ncert_file = \"${FQ_READER_CERT}\"\nkey_file = \"k.pem\"\n",
        );
        temp_env::with_var("FQ_READER_CERT", Some(cert.path()), || {
            let check = check_tls(&path);
            assert_eq!(check.status, CheckStatus::Pass, "{check:?}");
        });
    }

    #[test]
    fn doctor_fails_a_missing_certificate() {
        let (_dir, path) = project_with(
            "[server.tls]\nenabled = true\ncert_file = \"/nonexistent/cert.pem\"\nkey_file = \"k.pem\"\n",
        );
        assert_eq!(check_tls(&path).status, CheckStatus::Fail);
    }

    /// A spelling the compiler refuses fails the config check, naming its replacement,
    /// whatever `--schema` is (it used to be checked for syntax only beside a compiled
    /// schema).
    #[test]
    fn doctor_fails_a_retired_spelling() {
        let (_dir, path) = project_with("[fraiseql.security]\nmulti_tenant = false\n");
        let check = check_toml_parses(&path);
        assert_eq!(check.status, CheckStatus::Fail, "{check:?}");
        assert!(check.detail.contains("[security]"), "{check:?}");
    }

    #[test]
    fn doctor_counts_role_definitions_as_an_authorization_policy() {
        let (_dir, path) = project_with(
            "[caching]\nenabled = true\n\n[[security.role_definitions]]\nname = \"viewer\"\n\
             scopes = [\"read:*\"]\n",
        );
        let check = check_rls_cache_coherence(&path);
        assert_eq!(check.status, CheckStatus::Pass, "{check:?}");
    }

    #[test]
    fn doctor_warns_on_caching_without_an_authorization_policy() {
        let (_dir, path) = project_with("[caching]\nenabled = true\n");
        assert_eq!(check_rls_cache_coherence(Path::new(&path)).status, CheckStatus::Warn);
    }
}
