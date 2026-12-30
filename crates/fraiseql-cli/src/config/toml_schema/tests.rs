#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable
#![allow(clippy::wildcard_imports)] // Reason: test modules use wildcard imports for conciseness

mod toml_schema_tests {
    use super::super::*;

    #[test]
    fn test_parse_toml_schema() {
        let toml = r#"
[project]
name = "myapp"
version = "1.0.0"
database_target = "postgresql"

[types.User]
sql_source = "v_user"

[types.User.fields.id]
type = "ID"
nullable = false

[types.User.fields.name]
type = "String"
nullable = false

[queries.users]
return_type = "User"
return_array = true
sql_source = "v_user"
"#;
        let schema = TomlSchema::parse_toml(toml).expect("Failed to parse");
        assert_eq!(schema.project.name, "myapp");
        assert!(schema.types.contains_key("User"));
    }

    #[test]
    fn test_validate_schema() {
        let schema = TomlSchema::default();
        schema.validate().unwrap_or_else(|e| panic!("expected Ok from validate: {e:?}"));
    }

    // --- Issue #38: nats_url ---

    #[test]
    fn test_observers_config_nats_url_round_trip() {
        let toml = r#"
[project]
name = "myapp"
version = "1.0.0"
database_target = "postgresql"

[observers]
enabled = true
backend = "nats"
nats_url = "nats://localhost:4222"
"#;
        let schema = TomlSchema::parse_toml(toml).expect("Failed to parse");
        assert_eq!(schema.observers.backend, fraiseql_core::schema::ObserversBackend::Nats);
        assert_eq!(schema.observers.nats_url.as_deref(), Some("nats://localhost:4222"));
    }

    /// The runtime has no Redis transport: the compiler refuses `redis_url` with a
    /// pointer instead of compiling a setting nothing reads.
    #[test]
    fn test_observers_config_redis_url_is_refused() {
        let toml = r#"
[project]
name = "myapp"
version = "1.0.0"
database_target = "postgresql"

[observers]
enabled = true
redis_url = "redis://localhost:6379"
"#;
        let schema = TomlSchema::parse_toml(toml).expect("parses: the trap captures the key");
        let err = schema.validate().expect_err("redis_url configures nothing");
        assert!(format!("{err:#}").contains("no Redis transport"), "{err:#}");
    }

    #[test]
    fn test_observers_config_nats_url_default_is_none() {
        let config = ObserversConfig::default();
        assert!(config.nats_url.is_none());
    }

    // --- Issue #342: tolerate the server's `[observers.runtime]` sub-table ---

    #[test]
    fn test_observers_runtime_subtable_is_tolerated() {
        // The same fraiseql.toml feeds both `fraiseql compile` and the server.
        // The compiler must not reject the server's `[observers.runtime]` tuning.
        let toml = r#"
[project]
name = "myapp"
version = "1.0.0"
database_target = "postgresql"

[observers]
enabled = true
backend = "postgres"

[observers.runtime]
poll_interval_ms = 500
batch_size = 250

[observers.runtime.pool]
max_connections = 9
"#;
        let schema =
            TomlSchema::parse_toml(toml).expect("compile must tolerate [observers.runtime]");
        assert!(schema.observers.enabled);
        assert_eq!(schema.observers.backend, fraiseql_core::schema::ObserversBackend::Postgres);
        // The compiler captures but does not validate the runtime sub-table.
        assert!(schema.observers.runtime.is_some());
    }

    #[test]
    fn test_observers_unknown_toplevel_key_still_rejected() {
        // deny_unknown_fields stays the strict gate for genuine `[observers]` typos.
        let toml = r#"
[project]
name = "myapp"
version = "1.0.0"
database_target = "postgresql"

[observers]
enabled = true
backend = "postgres"
poll_interval_ms = 500
"#;
        assert!(
            TomlSchema::parse_toml(toml).is_err(),
            "a server-tuning key at the [observers] top level must be rejected by the compiler",
        );
    }

    // --- Issue #39: federation circuit breaker ---

    #[test]
    fn test_federation_circuit_breaker_round_trip() {
        let toml = r#"
[project]
name = "myapp"
version = "1.0.0"
database_target = "postgresql"

[types.Product]
sql_source = "v_product"

[federation]
enabled = true
apollo_version = 2

[[federation.entities]]
name = "Product"
key_fields = ["id"]

[federation.circuit_breaker]
enabled = true
failure_threshold = 3
recovery_timeout_secs = 60
success_threshold = 1
"#;
        let schema = TomlSchema::parse_toml(toml).expect("Failed to parse");
        let cb = schema.federation.circuit_breaker.as_ref().expect("Expected circuit_breaker");
        assert!(cb.enabled);
        assert_eq!(cb.failure_threshold, 3);
        assert_eq!(cb.recovery_timeout_secs, 60);
        assert_eq!(cb.success_threshold, 1);
        assert!(cb.per_database.is_empty());
    }

    #[test]
    fn test_federation_service_name_and_version_parse_and_compile() {
        // The TOML `[federation]` section must accept (and carry through) the
        // subgraph identity fields the compiled schema needs — previously absent,
        // so `deny_unknown_fields` rejected them and the subgraph had no name.
        let toml = r#"
[project]
name = "orders"

[types.Order]
sql_source = "v_orders"

[federation]
enabled = true
service_name = "orders"
version = "v2"
schema_url = "https://orders.example.com/graphql"

[[federation.entities]]
name = "Order"
key_fields = ["id"]
"#;
        let schema = TomlSchema::parse_toml(toml).expect("Failed to parse");
        schema.validate().expect("Failed to validate");
        assert_eq!(schema.federation.service_name.as_deref(), Some("orders"));
        assert_eq!(schema.federation.version.as_deref(), Some("v2"));

        let compiled = schema.federation.to_compiled();
        assert!(compiled.enabled);
        assert_eq!(compiled.service_name.as_deref(), Some("orders"));
        assert_eq!(compiled.version.as_deref(), Some("v2"));
        assert_eq!(compiled.schema_url.as_deref(), Some("https://orders.example.com/graphql"));
        assert_eq!(compiled.entities.len(), 1);
        assert_eq!(compiled.entities[0].name, "Order");
        assert_eq!(compiled.entities[0].key_fields, vec!["id".to_string()]);
    }

    #[test]
    fn test_federation_apollo_version_back_compat_maps_to_version() {
        // The legacy integer `apollo_version` keeps working: `2` ⇒ "v2".
        let toml = r#"
[project]
name = "orders"

[federation]
enabled = true
apollo_version = 2
"#;
        let schema = TomlSchema::parse_toml(toml).expect("Failed to parse");
        assert_eq!(schema.federation.to_compiled().version.as_deref(), Some("v2"));
    }

    #[test]
    fn test_federation_explicit_version_wins_over_apollo_version() {
        let toml = r#"
[project]
name = "orders"

[federation]
enabled = true
apollo_version = 1
version = "v2"
"#;
        let schema = TomlSchema::parse_toml(toml).expect("Failed to parse");
        assert_eq!(schema.federation.to_compiled().version.as_deref(), Some("v2"));
    }

    #[test]
    fn test_federation_per_database_override_maps_to_per_entity() {
        // Per-entity circuit-breaker overrides authored as `per_database` must reach
        // the runtime (`circuit_breaker.per_entity`); the raw serde passthrough used
        // to drop them on the `per_database` ⇒ `per_entity` key rename.
        let toml = r#"
[project]
name = "orders"

[types.Order]
sql_source = "v_orders"

[federation]
enabled = true

[[federation.entities]]
name = "Order"
key_fields = ["id"]

[federation.circuit_breaker]
enabled = true
failure_threshold = 5
recovery_timeout_secs = 30
success_threshold = 2

[[federation.circuit_breaker.per_database]]
database = "Order"
failure_threshold = 10
recovery_timeout_secs = 60
"#;
        let schema = TomlSchema::parse_toml(toml).expect("Failed to parse");
        schema.validate().expect("Failed to validate");
        let cb = schema.federation.to_compiled().circuit_breaker.expect("circuit_breaker");
        assert_eq!(cb.per_entity.len(), 1);
        assert_eq!(cb.per_entity[0].entity, "Order");
        assert_eq!(cb.per_entity[0].failure_threshold, Some(10));
        assert_eq!(cb.per_entity[0].recovery_timeout, Some(60));
        assert_eq!(cb.per_entity[0].success_threshold, None);
    }

    #[test]
    fn test_federation_circuit_breaker_zero_failure_threshold_rejected() {
        let toml = r#"
[project]
name = "myapp"
version = "1.0.0"
database_target = "postgresql"

[federation]
enabled = true

[federation.circuit_breaker]
enabled = true
failure_threshold = 0
recovery_timeout_secs = 30
success_threshold = 2
"#;
        let schema = TomlSchema::parse_toml(toml).expect("Failed to parse");
        let err = schema.validate().unwrap_err();
        assert!(err.to_string().contains("failure_threshold"), "{err}");
    }

    #[test]
    fn test_federation_circuit_breaker_zero_recovery_timeout_rejected() {
        let toml = r#"
[project]
name = "myapp"
version = "1.0.0"
database_target = "postgresql"

[federation]
enabled = true

[federation.circuit_breaker]
enabled = true
failure_threshold = 5
recovery_timeout_secs = 0
success_threshold = 2
"#;
        let schema = TomlSchema::parse_toml(toml).expect("Failed to parse");
        let err = schema.validate().unwrap_err();
        assert!(err.to_string().contains("recovery_timeout_secs"), "{err}");
    }

    #[test]
    fn test_federation_circuit_breaker_per_database_unknown_entity_rejected() {
        let toml = r#"
[project]
name = "myapp"
version = "1.0.0"
database_target = "postgresql"

[types.Product]
sql_source = "v_product"

[federation]
enabled = true

[[federation.entities]]
name = "Product"
key_fields = ["id"]

[federation.circuit_breaker]
enabled = true
failure_threshold = 5
recovery_timeout_secs = 30
success_threshold = 2

[[federation.circuit_breaker.per_database]]
database = "NonExistentEntity"
failure_threshold = 3
"#;
        let schema = TomlSchema::parse_toml(toml).expect("Failed to parse");
        let err = schema.validate().unwrap_err();
        assert!(err.to_string().contains("NonExistentEntity"), "{err}");
    }

    #[test]
    fn test_federation_circuit_breaker_per_database_valid() {
        let toml = r#"
[project]
name = "myapp"
version = "1.0.0"
database_target = "postgresql"

[types.Product]
sql_source = "v_product"

[federation]
enabled = true

[[federation.entities]]
name = "Product"
key_fields = ["id"]

[federation.circuit_breaker]
enabled = true
failure_threshold = 5
recovery_timeout_secs = 30
success_threshold = 2

[[federation.circuit_breaker.per_database]]
database = "Product"
failure_threshold = 3
recovery_timeout_secs = 15
"#;
        let schema = TomlSchema::parse_toml(toml).expect("Failed to parse");
        schema.validate().unwrap_or_else(|e| panic!("expected Ok from validate: {e:?}"));
        let cb = schema.federation.circuit_breaker.as_ref().unwrap();
        assert_eq!(cb.per_database.len(), 1);
        assert_eq!(cb.per_database[0].database, "Product");
        assert_eq!(cb.per_database[0].failure_threshold, Some(3));
        assert_eq!(cb.per_database[0].recovery_timeout_secs, Some(15));
    }

    #[test]
    fn test_toml_schema_parses_server_section() {
        let toml = r#"
[project]
name = "myapp"
version = "1.0.0"
database_target = "postgresql"

[server]
host = "127.0.0.1"
port = 9999

[server.cors]
origins = ["https://example.com"]
"#;
        let schema = TomlSchema::parse_toml(toml).expect("Failed to parse");
        assert_eq!(schema.server.host, "127.0.0.1");
        assert_eq!(schema.server.port, 9999);
        assert_eq!(schema.server.cors.origins, ["https://example.com"]);
    }

    #[test]
    fn test_toml_schema_database_uses_runtime_config() {
        let toml = r#"
[project]
name = "myapp"
version = "1.0.0"
database_target = "postgresql"

[database]
url      = "postgresql://localhost/mydb"
pool_min = 5
pool_max = 30
ssl_mode = "require"
"#;
        let schema = TomlSchema::parse_toml(toml).expect("Failed to parse");
        assert_eq!(schema.database.url, Some("postgresql://localhost/mydb".to_string()));
        assert_eq!(schema.database.pool_min, 5);
        assert_eq!(schema.database.pool_max, 30);
        assert_eq!(schema.database.ssl_mode.as_deref(), Some("require"));
    }

    #[test]
    fn test_env_var_expansion_in_toml_schema() {
        temp_env::with_var("SCHEMA_TEST_DB_URL", Some("postgres://test/fraiseql"), || {
            let toml = r#"
[project]
name = "myapp"
version = "1.0.0"
database_target = "postgresql"

[database]
url = "${SCHEMA_TEST_DB_URL}"
"#;
            let schema = TomlSchema::parse_toml(toml).expect("Failed to parse");
            assert_eq!(schema.database.url, Some("postgres://test/fraiseql".to_string()));
        });
    }

    #[test]
    fn test_toml_schema_defaults_without_server_section() {
        let toml = r#"
[project]
name = "myapp"
version = "1.0.0"
database_target = "postgresql"
"#;
        let schema = TomlSchema::parse_toml(toml).expect("Failed to parse");
        // Defaults should apply
        assert_eq!(schema.server.host, "0.0.0.0");
        assert_eq!(schema.server.port, 8080);
        assert_eq!(schema.database.pool_min, 5);
        assert_eq!(schema.database.pool_max, 20);
        assert!(schema.database.url.is_none());
    }

    #[test]
    fn test_rate_limiting_config_parses_per_user_rps() {
        let toml = r"
[security.rate_limiting]
enabled = true
requests_per_second = 100
requests_per_second_per_user = 250
";
        let schema: TomlSchema = toml::from_str(toml).unwrap();
        let rl = schema.security.rate_limiting.unwrap();
        assert_eq!(rl.requests_per_second_per_user, Some(250));
    }

    #[test]
    fn test_rate_limiting_config_per_user_rps_defaults_to_none() {
        let toml = r"
[security.rate_limiting]
enabled = true
requests_per_second = 50
";
        let schema: TomlSchema = toml::from_str(toml).unwrap();
        let rl = schema.security.rate_limiting.unwrap();
        assert_eq!(rl.requests_per_second_per_user, None);
    }

    #[test]
    fn test_validation_config_parses_limits() {
        let toml = r"
[validation]
max_query_depth = 5
max_query_complexity = 50
";
        let schema: TomlSchema = toml::from_str(toml).unwrap();
        assert_eq!(schema.validation.max_query_depth, Some(5));
        assert_eq!(schema.validation.max_query_complexity, Some(50));
    }

    #[test]
    fn test_validation_config_defaults_to_none() {
        let toml = "";
        let schema: TomlSchema = toml::from_str(toml).unwrap();
        assert_eq!(schema.validation.max_query_depth, None);
        assert_eq!(schema.validation.max_query_complexity, None);
    }

    #[test]
    fn test_validation_config_partial() {
        let toml = r"
[validation]
max_query_depth = 3
";
        let schema: TomlSchema = toml::from_str(toml).unwrap();
        assert_eq!(schema.validation.max_query_depth, Some(3));
        assert_eq!(schema.validation.max_query_complexity, None);
    }

    // --- Issue #250: hierarchy config ---

    #[test]
    fn test_hierarchy_config_deserializes_from_toml() {
        let toml = r#"
[hierarchies.category]
table = "tb_category"
path_column = "category_path"

[hierarchies.location]
table = "tb_location"
path_column = "location_path"
"#;
        let schema: TomlSchema = toml::from_str(toml).unwrap();
        let hierarchies = schema.hierarchies.as_ref().expect("hierarchies should be Some");
        assert_eq!(hierarchies.len(), 2);

        let cat = &hierarchies["category"];
        assert_eq!(cat.table, "tb_category");
        assert_eq!(cat.path_column, "category_path");

        let loc = &hierarchies["location"];
        assert_eq!(loc.table, "tb_location");
        assert_eq!(loc.path_column, "location_path");
    }

    #[test]
    fn test_hierarchy_config_absent_defaults_to_none() {
        let toml = "";
        let schema: TomlSchema = toml::from_str(toml).unwrap();
        assert!(schema.hierarchies.is_none());
    }

    #[test]
    fn test_hierarchy_config_rejects_empty_table() {
        let toml = r#"
[hierarchies.bad]
table = ""
path_column = "some_path"
"#;
        let schema: TomlSchema = toml::from_str(toml).unwrap();
        let hierarchies = schema.hierarchies.as_ref().unwrap();
        let bad = &hierarchies["bad"];
        assert!(bad.validate().is_err());
    }

    #[test]
    fn test_hierarchy_field_reference_validated() {
        let toml = r#"
[project]
name = "myapp"
version = "1.0.0"
database_target = "postgresql"

[hierarchies.category]
table = "tb_category"
path_column = "category_path"

[types.Category]
sql_source = "v_category"

[types.Category.fields.id]
type = "ID"

[types.Category.fields.category_path]
type = "String"
hierarchy = "category"

[queries.categories]
return_type = "Category"
return_array = true
sql_source = "v_category"
"#;
        let schema = TomlSchema::parse_toml(toml).unwrap();
        schema.validate().unwrap();
    }

    #[test]
    fn test_hierarchy_field_reference_rejects_invalid_name() {
        let toml = r#"
[project]
name = "myapp"
version = "1.0.0"
database_target = "postgresql"

[types.Category]
sql_source = "v_category"

[types.Category.fields.id]
type = "ID"

[types.Category.fields.category_path]
type = "String"
hierarchy = "nonexistent"

[queries.categories]
return_type = "Category"
return_array = true
sql_source = "v_category"
"#;
        let schema = TomlSchema::parse_toml(toml).unwrap();
        let err = schema.validate().unwrap_err();
        assert!(
            err.to_string().contains("nonexistent"),
            "Error should mention the invalid hierarchy name: {err}"
        );
    }

    /// #627: `storage = "postgres"` is now a real backend and must compile;
    /// an unknown storage value still bails (it would authenticate nothing).
    #[test]
    fn api_keys_storage_postgres_is_accepted_and_unknown_is_refused() {
        let postgres = r#"
[security.api_keys]
enabled = true
storage = "postgres"
"#;
        let schema: TomlSchema = toml::from_str(postgres).unwrap();
        assert!(
            schema.reject_accepted_but_unconsumed_config().is_ok(),
            "storage = \"postgres\" is implemented (#627) and must be accepted"
        );

        let unknown = r#"
[security.api_keys]
enabled = true
storage = "redis"
"#;
        let schema: TomlSchema = toml::from_str(unknown).unwrap();
        let err = schema
            .reject_accepted_but_unconsumed_config()
            .expect_err("an unimplemented storage backend must be refused");
        assert!(err.to_string().contains("redis"), "the error must name the value: {err}");
    }

    #[test]
    fn test_hierarchy_config_rejects_empty_path_column() {
        let toml = r#"
[hierarchies.bad]
table = "tb_something"
path_column = ""
"#;
        let schema: TomlSchema = toml::from_str(toml).unwrap();
        let hierarchies = schema.hierarchies.as_ref().unwrap();
        let bad = &hierarchies["bad"];
        assert!(bad.validate().is_err());
    }
}

/// #967: `[mcp] session_state` reaches the compiled schema.
///
/// The key is compiled from `fraiseql.toml` and read by the MCP transport at
/// runtime. Both ends are one `McpConfig`, and it crosses `merger.rs` as JSON, so this
/// pins the hop: a key that parsed and then vanished there would be accepted and never
/// consumed, the shape rule 2 forbids.
mod mcp_session_state {
    use super::super::*;

    #[test]
    fn the_key_parses_and_defaults_off() {
        let cfg: TomlSchema = toml::from_str(
            r"
            [mcp]
            enabled = true
            ",
        )
        .expect("[mcp] must parse");
        assert!(
            !cfg.mcp.session_state,
            "continuity is opt-in: a deployment must not acquire it by upgrading"
        );

        let on: TomlSchema = toml::from_str(
            r"
            [mcp]
            enabled = true
            session_state = true
            ",
        )
        .expect("session_state must parse");
        assert!(on.mcp.session_state);
    }

    /// The value survives the JSON hop into the compiled schema, where the
    /// server's own `McpConfig` reads it back.
    #[test]
    fn the_value_survives_the_hop_into_the_compiled_schema() {
        let cfg: TomlSchema = toml::from_str(
            r"
            [mcp]
            enabled = true
            session_state = true
            ",
        )
        .expect("parse");
        let json = serde_json::to_value(&cfg.mcp).expect("serialize as merger.rs does");
        let round_tripped: fraiseql_core::schema::McpConfig =
            serde_json::from_value(json).expect("the runtime type must read it back");
        assert!(
            round_tripped.session_state,
            "the key set in fraiseql.toml must be the one the MCP transport consults"
        );
    }
}

/// `[mcp] transport` names one of three transports. A free string let `transport = "htpp"`
/// compile, and the server mounted nothing for it.
mod mcp_transport {
    use super::super::*;

    #[test]
    fn a_misspelt_transport_is_refused_naming_the_three() {
        let error = toml::from_str::<TomlSchema>(
            r#"
            [mcp]
            enabled = true
            transport = "htpp"
            "#,
        )
        .expect_err("a transport that is not one of the three must not compile")
        .to_string();
        for name in ["http", "stdio", "both"] {
            assert!(error.contains(name), "{error}");
        }
    }

    /// The compiler's `[mcp]` table and the server's are one type, so a key cannot be
    /// read at one end and dropped at the other.
    #[test]
    fn the_compiler_reads_the_servers_mcp_config() {
        let cfg: TomlSchema = toml::from_str("[mcp]\nenabled = true\ntransport = \"both\"\n")
            .expect("[mcp] must parse");
        let runtime: &fraiseql_core::schema::McpConfig = &cfg.mcp;
        assert_eq!(runtime.transport, fraiseql_core::schema::McpTransport::Both);
    }
}

/// The `[types.X.relationships.<name>]` block, and the single type emitter it rides on
/// (#1266, widening #959 from fields to the whole type).
///
/// The emitter matters as much as the block: the TOML type shape was hand-built in three
/// places, and a key reaching the compiler on one path and vanishing on another is
/// indistinguishable, from the author's side, from a key that does nothing.
mod relationships {
    use super::super::*;

    fn schema_with(relationship_block: &str) -> TomlSchema {
        toml::from_str(&format!(
            r#"
[project]
name = "app"
version = "1.0.0"
database_target = "postgresql"

[types.User]
sql_source = "v_user"
fields.id = {{ type = "ID" }}

{relationship_block}
"#
        ))
        .expect("the relationship block must parse")
    }

    const ORDERS: &str = r#"
[types.User.relationships.orders]
target_type = "Order"
cardinality = "OneToMany"
foreign_key = "fk_user"
referenced_key = "id"
"#;

    #[test]
    fn a_relationship_block_parses_into_the_type() {
        let schema = schema_with(ORDERS);
        let rel = schema.types["User"].relationships["orders"].clone();
        assert_eq!(rel.target_type, "Order");
        assert_eq!(rel.cardinality, fraiseql_core::schema::Cardinality::OneToMany);
        assert_eq!(rel.foreign_key, "fk_user");
        assert_eq!(rel.referenced_key, "id");
    }

    /// The block is keyed by relationship name, like `fields`, so the name is the table
    /// header rather than a key inside it.
    #[test]
    fn the_table_header_supplies_the_relationship_name() {
        let json = schema_with(ORDERS).types["User"].to_intermediate_json("User");
        assert_eq!(json["relationships"][0]["name"], "orders");
    }

    /// `deny_unknown_fields` on both sides, so a mis-spelled key is refused rather than
    /// silently ignored — the failure mode the whole issue is about.
    #[test]
    fn a_misspelled_relationship_key_is_refused() {
        let err = toml::from_str::<TomlSchema>(
            r#"
[project]
name = "app"
version = "1.0.0"
database_target = "postgresql"

[types.User]
sql_source = "v_user"

[types.User.relationships.orders]
target_type = "Order"
cardinality = "OneToMany"
foreign_key = "fk_user"
referenced_key = "id"
forgein_key = "typo"
"#,
        )
        .expect_err("an unknown key must not be accepted");
        assert!(err.to_string().contains("forgein_key"), "{err}");
    }

    #[test]
    fn an_unknown_cardinality_is_refused() {
        let err = toml::from_str::<TomlSchema>(
            r#"
[project]
name = "app"
version = "1.0.0"
database_target = "postgresql"

[types.User]
sql_source = "v_user"

[types.User.relationships.orders]
target_type = "Order"
cardinality = "SomeToSome"
foreign_key = "fk_user"
referenced_key = "id"
"#,
        )
        .expect_err("an unknown cardinality must not be accepted");
        assert!(err.to_string().contains("SomeToSome"), "{err}");
    }

    /// The emitter writes the types and nothing else. A TOML query reaches the compiler
    /// through `merge_values`' own loop over `[queries]`, so a second copy here would be
    /// read by nothing.
    #[test]
    fn the_intermediate_schema_holds_only_the_types() {
        let schema: TomlSchema = toml::from_str(
            r#"
[project]
name = "app"
version = "1.0.0"
database_target = "postgresql"

[types.User]
sql_source = "v_user"
fields.id = { type = "ID" }

[queries.users]
return_type = "User"
return_array = true
sql_source = "v_user"
args = [{ name = "limit", type = "Int", required = false }]
"#,
        )
        .unwrap();
        let emitted = schema.to_intermediate_schema();
        let keys: Vec<&String> = emitted.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["types"], "{emitted}");
    }

    /// Both TOML paths run the same emitter, so the relationship cannot reach the
    /// compiler on one and vanish on the other (#959's lesson, one level up).
    #[test]
    fn both_toml_paths_emit_the_same_relationships() {
        let schema = schema_with(ORDERS);

        // `merge_toml_only`'s path.
        let whole = schema.to_intermediate_schema();
        let from_schema = whole["types"]["User"]["relationships"].clone();

        // `merge_values`' TOML-only branch, and `enrich_type_from_toml`'s overlay.
        let from_type = schema.types["User"].to_intermediate_json("User")["relationships"].clone();
        let from_overlay = schema.types["User"]
            .intermediate_overlay()
            .into_iter()
            .find(|(key, _)| *key == "relationships")
            .map(|(_, value)| value)
            .expect("the overlay carries relationships");

        assert_eq!(from_schema, from_type, "to_intermediate_schema vs to_intermediate_json");
        assert_eq!(from_type, from_overlay, "to_intermediate_json vs intermediate_overlay");
        assert_eq!(from_schema[0]["foreign_key"], "fk_user");
    }

    /// `unique = true` reaches the IR, which is where the compiler reads it from. The
    /// key is what a to-one relationship joining on a non-identity column needs in order
    /// to load at all, and an emitter that dropped it would refuse the author's schema
    /// while their `fraiseql.toml` plainly declares the fact.
    #[test]
    fn a_unique_field_emits_the_key() {
        let schema: TomlSchema = toml::from_str(
            r#"
[project]
name = "app"
version = "1.0.0"
database_target = "postgresql"

[types.User]
sql_source = "v_user"
fields.id = { type = "ID" }
fields.identifier = { type = "String", unique = true }
fields.name = { type = "String" }
"#,
        )
        .expect("`unique` must be an accepted field key");

        let json = schema.types["User"].to_intermediate_json("User");
        let fields = json["fields"].as_array().expect("fields is an array");
        let find = |name: &str| {
            fields
                .iter()
                .find(|f| f["name"] == name)
                .unwrap_or_else(|| panic!("{name} is emitted"))
                .clone()
        };

        assert_eq!(find("identifier")["unique"], serde_json::json!(true), "{json}");
        // Absent rather than `false`, so a document round-tripped through this emitter
        // does not grow a `unique` key on every field in the schema.
        assert!(find("name").get("unique").is_none(), "an ordinary field emits no key: {json}");
        assert!(find("id").get("unique").is_none(), "nor does the identity: {json}");
    }

    /// `scoped_like_parent` (#1737) reaches the compiler from a TOML field, and an
    /// undeclared field emits no key.
    #[test]
    fn a_field_declared_scoped_like_its_parent_is_emitted() {
        let schema: TomlSchema = toml::from_str(
            r#"
[project]
name = "app"
version = "1.0.0"
database_target = "postgresql"

[types.Order]
sql_source = "v_order"
fields.id = { type = "ID" }
fields.lines = { type = "[OrderLine]", scoped_like_parent = true }
"#,
        )
        .expect("`scoped_like_parent` must be an accepted field key");

        let json = schema.types["Order"].to_intermediate_json("Order");
        let fields = json["fields"].as_array().expect("fields is an array");
        let find = |name: &str| fields.iter().find(|f| f["name"] == name).expect("emitted");

        assert_eq!(find("lines")["scoped_like_parent"], serde_json::json!(true), "{json}");
        assert!(find("id").get("scoped_like_parent").is_none(), "{json}");
    }

    /// A type declaring none emits no key at all, so its document is byte-identical to
    /// what this emitter produced before the block existed.
    #[test]
    fn a_type_with_no_relationships_emits_no_key() {
        let schema = schema_with("");
        let json = schema.types["User"].to_intermediate_json("User");
        assert!(json.get("relationships").is_none(), "{json}");
        assert!(
            !schema.types["User"]
                .intermediate_overlay()
                .iter()
                .any(|(key, _)| *key == "relationships")
        );
    }
}

mod retired_rest_keys {
    use super::super::*;

    /// The document fails to compile on a retired `[rest]` key, through the validation both
    /// compile paths run — not only when the section is deserialized on its own.
    #[test]
    fn a_document_setting_the_retired_embed_read_tally_is_refused() {
        let schema = TomlSchema::parse_toml(
            r#"
    [project]
    name = "app"
    version = "1.0.0"
    database_target = "postgresql"

    [rest]
    enabled = true
    max_embedded_reads = 10000
    "#,
        )
        .expect("the key parses so that it can be refused with a sentence");
        let err = schema.reject_accepted_but_unconsumed_config().unwrap_err().to_string();
        assert!(err.contains("[security.cost_budget] per_request_max"), "{err}");
    }
}

/// #1341: `[project] database_target` names a backend the engine removed in v2.15.0
/// (#374). It used to compile clean and emit PostgreSQL SQL under any target.
mod database_target_tests {
    use super::super::*;

    fn schema_targeting(target: Option<&str>) -> TomlSchema {
        let key = target.map_or_else(String::new, |t| format!("database_target = \"{t}\"\n"));
        let toml = format!("[project]\nname = \"myapp\"\nversion = \"1.0.0\"\n{key}");
        TomlSchema::parse_toml(&toml)
            .expect("the key parses so that it can be refused with a sentence")
    }

    #[test]
    fn a_removed_backend_is_refused_naming_the_removed_backends_and_the_doc() {
        for target in [
            "mysql",
            "sqlite",
            "sqlserver",
            "MySQL",
            "SQLite",
            " sqlserver ",
        ] {
            let err = schema_targeting(Some(target))
                .validate_self_contained()
                .expect_err(target)
                .to_string();
            assert!(err.contains("database_target"), "{target}: {err}");
            assert!(err.contains(&format!("{:?}", target.trim_matches(' '))), "{target}: {err}");
            for removed in ["mysql", "sqlite", "sqlserver"] {
                assert!(err.to_ascii_lowercase().contains(removed), "{target}: {err}");
            }
            assert!(err.contains("docs/database-compatibility.md"), "{target}: {err}");
        }
    }

    #[test]
    fn an_unknown_target_is_refused_too() {
        let err = schema_targeting(Some("oracle")).validate_self_contained().unwrap_err();
        assert!(err.to_string().contains("oracle"), "{err}");
    }

    #[test]
    fn postgresql_is_accepted() {
        for target in ["postgresql", "PostgreSQL"] {
            schema_targeting(Some(target)).validate_self_contained().expect(target);
        }
    }

    #[test]
    fn an_absent_key_is_accepted() {
        schema_targeting(None).validate_self_contained().unwrap();
    }
}

/// `[types.X.subscription_policy]` reaches the intermediate type (#1657), through the one
/// emitter every TOML path uses.
mod subscription_policy {
    use super::super::*;

    #[test]
    fn a_toml_subscription_policy_reaches_the_intermediate_type() {
        let schema: TomlSchema = toml::from_str(
            r#"
[project]
name = "app"
version = "1.0.0"
database_target = "postgresql"

[types.Order]
sql_source = "v_order"
fields.id = { type = "ID" }
fields.owner_id = { type = "String" }

[types.Order.subscription_policy]
owner_path = "$.owner_id"
identity_field = "user_id"
"#,
        )
        .expect("a subscription_policy table must parse");
        let json = schema.types["Order"].to_intermediate_json("Order");
        assert_eq!(
            json["subscription_policy"],
            serde_json::json!({"owner_path": "$.owner_id", "identity_field": "user_id"})
        );
    }
}

mod settings_tests {
    use crate::{
        config::toml_schema::QueryDefaults, schema::intermediate::IntermediateQueryDefaults,
    };

    /// An undeclared `[query_defaults]` reaches the converter as `None`, which it reads as
    /// `IntermediateQueryDefaults::default()`: that is the table's own default only while
    /// the two agree.
    #[test]
    fn an_undeclared_query_defaults_table_converts_to_its_own_defaults() {
        let table = QueryDefaults::default();
        let converted = IntermediateQueryDefaults::default();
        assert_eq!(
            (
                table.where_clause,
                table.order_by,
                table.limit,
                table.offset,
                table.pagination_order
            ),
            (
                converted.where_clause,
                converted.order_by,
                converted.limit,
                converted.offset,
                converted.pagination_order
            )
        );
    }
}

mod subscription_connection_bounds {
    use super::super::*;

    /// The `[subscriptions]` section `toml` compiles to, as the server reads it.
    fn compiled(toml: &str) -> anyhow::Result<fraiseql_core::schema::SubscriptionsConfig> {
        let schema = TomlSchema::parse_toml(toml)?;
        let section = schema
            .lower_runtime_sections(&|_| true)?
            .into_iter()
            .find(|s| s.key == "subscriptions_config")
            .expect("[subscriptions] is lowered");
        Ok(serde_json::from_value(section.value)?)
    }

    #[test]
    fn each_bound_reaches_the_compiled_schema() {
        let config = compiled(
            "[subscriptions]\nmax_connections_per_principal = 4\n\
             max_connections_per_tenant = \"unlimited\"\nmax_anonymous_connections = 9\n\
             max_anonymous_connections_per_ip = 2\n",
        )
        .unwrap();
        let cap = |n| {
            Some(fraiseql_core::schema::ConnectionCap::Limit(
                std::num::NonZeroU32::new(n).unwrap(),
            ))
        };
        assert_eq!(config.max_connections_per_principal, cap(4));
        assert_eq!(
            config.max_connections_per_tenant,
            Some(fraiseql_core::schema::ConnectionCap::Unlimited)
        );
        assert_eq!(config.max_anonymous_connections, cap(9));
        assert_eq!(config.max_anonymous_connections_per_ip, cap(2));
    }

    #[test]
    fn a_bound_of_zero_is_refused() {
        let error =
            compiled("[subscriptions]\nmax_anonymous_connections_per_ip = 0\n").unwrap_err();
        assert!(
            format!("{error:#}").contains("0 connections would refuse every one"),
            "{error:#}"
        );
    }
}

/// The hierarchy refusals name the same hierarchy, and list suggestions in the same order,
/// whatever order the table's entries are held in.
///
/// `hierarchies` is a `HashMap`, and each parse builds a new one with its own hash seed,
/// so each test parses its input many times: an order taken from the map would differ
/// between parses.
mod hierarchy_refusal_order {
    use super::super::*;

    /// Parses of one input. Two entries held in hash order come out in one order for
    /// every parse with a chance of one in 2^15.
    const PARSES: usize = 16;

    const PROJECT: &str = r#"
[project]
name = "myapp"
version = "1.0.0"
database_target = "postgresql"
"#;

    fn refusal(toml: &str) -> String {
        let schema = TomlSchema::parse_toml(&format!("{PROJECT}{toml}")).unwrap();
        schema.validate().unwrap_err().to_string()
    }

    #[test]
    fn of_two_invalid_hierarchies_the_first_by_name_is_refused() {
        let toml = r#"
[hierarchies.beta]
table = ""
path_column = "beta_path"

[hierarchies.alpha]
table = "tb_alpha"
path_column = ""
"#;
        for _ in 0..PARSES {
            let refusal = refusal(toml);
            assert!(
                refusal.contains("Invalid hierarchy config 'alpha'"),
                "the refusal names `alpha`, the first by name: {refusal}"
            );
        }
    }

    #[test]
    fn suggestions_at_an_equal_distance_are_listed_by_name() {
        let toml = r#"
[hierarchies.cat_b]
table = "tb_cat_b"
path_column = "cat_b_path"

[hierarchies.cat_a]
table = "tb_cat_a"
path_column = "cat_a_path"

[types.Category]
sql_source = "v_category"

[types.Category.fields.id]
type = "ID"

[types.Category.fields.category_path]
type = "String"
hierarchy = "cat_"

[queries.categories]
return_type = "Category"
return_array = true
sql_source = "v_category"
"#;
        for _ in 0..PARSES {
            let refusal = refusal(toml);
            assert!(
                refusal.ends_with("Did you mean: cat_a, cat_b?"),
                "both hierarchies are one edit from `cat_`, listed by name: {refusal}"
            );
        }
    }
}
