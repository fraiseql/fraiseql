//! Tests for `routes/api/` modules.
#![allow(unused_imports)] // Reason: shared test-prelude import used by only some cfg combinations

mod admin_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics acceptable
    #![allow(deprecated)] // Reason: testing deprecated items

    use std::collections::HashMap;

    use super::super::admin::*;

    // ── CacheStatus (Issue #183) ──────────────────────────────────────────────

    #[test]
    #[allow(deprecated)] // Reason: testing deprecated variant
    fn cache_status_serializes_to_snake_case() {
        let json = serde_json::to_string(&CacheStatus::RlsGuardOnly).unwrap();
        assert_eq!(json, "\"rls_guard_only\"");

        let json = serde_json::to_string(&CacheStatus::Disabled).unwrap();
        assert_eq!(json, "\"disabled\"");

        let json = serde_json::to_string(&CacheStatus::Active).unwrap();
        assert_eq!(json, "\"active\"");
    }

    #[test]
    #[allow(deprecated)] // Reason: testing deprecated function
    fn cache_status_from_config_enabled() {
        assert_eq!(CacheStatus::from_cache_enabled(true), CacheStatus::RlsGuardOnly);
    }

    #[test]
    #[allow(deprecated)] // Reason: testing deprecated function
    fn cache_status_from_config_disabled() {
        assert_eq!(CacheStatus::from_cache_enabled(false), CacheStatus::Disabled);
    }

    #[test]
    #[allow(deprecated)] // Reason: testing deprecated variant
    fn cache_status_deserializes_from_snake_case() {
        let status: CacheStatus = serde_json::from_str("\"rls_guard_only\"").unwrap();
        assert_eq!(status, CacheStatus::RlsGuardOnly);

        let status: CacheStatus = serde_json::from_str("\"active\"").unwrap();
        assert_eq!(status, CacheStatus::Active);
    }

    // ── Grafana & other tests ───────────────────────────────────────────────

    #[test]
    fn test_grafana_dashboard_is_valid_json() {
        let parsed: serde_json::Value =
            serde_json::from_str(include_str!("../../../resources/fraiseql-dashboard.json"))
                .expect("fraiseql-dashboard.json must be valid JSON");

        assert_eq!(parsed["title"], "FraiseQL Performance");
        assert_eq!(parsed["uid"], "fraiseql-perf-v1");
        assert!(
            parsed["panels"].as_array().map_or(0, |p| p.len()) >= 10,
            "dashboard should have at least 10 panels"
        );
    }

    #[test]
    fn test_reload_schema_request_empty_path() {
        let request = ReloadSchemaRequest {
            schema_path:   String::new(),
            validate_only: false,
        };

        assert!(request.schema_path.is_empty(), "{:?}", request.schema_path);
    }

    #[test]
    fn test_reload_schema_request_with_path() {
        let request = ReloadSchemaRequest {
            schema_path:   "/path/to/schema.json".to_string(),
            validate_only: false,
        };

        assert!(!request.schema_path.is_empty(), "expected a non-empty schema path");
    }

    #[test]
    fn test_cache_clear_scope_validation() {
        let valid_scopes = vec!["all", "entity", "pattern"];

        for scope in valid_scopes {
            let request = CacheClearRequest {
                scope:       scope.to_string(),
                entity_type: None,
                pattern:     None,
            };
            assert_eq!(request.scope, scope);
        }
    }

    #[test]
    fn test_admin_config_response_has_version() {
        let response = AdminConfigResponse {
            version: "2.0.0-a1".to_string(),
            config:  HashMap::new(),
        };

        assert!(!response.version.is_empty(), "expected a non-empty version");
    }

    #[test]
    fn test_reload_schema_response_success() {
        let response = ReloadSchemaResponse {
            success: true,
            message: "Reloaded".to_string(),
        };

        assert!(response.success);
    }

    #[test]
    fn test_reload_schema_response_failure() {
        let response = ReloadSchemaResponse {
            success: false,
            message: "Failed to load".to_string(),
        };

        assert!(!response.success);
    }

    #[test]
    fn test_cache_clear_response_counts_entries() {
        let response = CacheClearResponse {
            success:         true,
            entries_cleared: 42,
            caches:          vec![],
            message:         "Cleared".to_string(),
        };

        assert_eq!(response.entries_cleared, 42);
    }

    #[test]
    fn test_cache_clear_request_entity_required_for_entity_scope() {
        let request = CacheClearRequest {
            scope:       "entity".to_string(),
            entity_type: Some("User".to_string()),
            pattern:     None,
        };

        assert_eq!(request.scope, "entity");
        assert_eq!(request.entity_type.as_deref(), Some("User"));
    }

    #[test]
    fn test_cache_clear_request_pattern_required_for_pattern_scope() {
        let request = CacheClearRequest {
            scope:       "pattern".to_string(),
            entity_type: None,
            pattern:     Some("*_user".to_string()),
        };

        assert_eq!(request.scope, "pattern");
        assert_eq!(request.pattern.as_deref(), Some("*_user"));
    }

    #[test]
    fn test_admin_config_response_sanitization_excludes_paths() {
        let response = AdminConfigResponse {
            version: "2.0.0".to_string(),
            config:  {
                let mut m = HashMap::new();
                m.insert("port".to_string(), "8000".to_string());
                m.insert("host".to_string(), "0.0.0.0".to_string());
                m.insert("tls_enabled".to_string(), "true".to_string());
                m
            },
        };

        assert_eq!(response.config.get("port"), Some(&"8000".to_string()));
        assert_eq!(response.config.get("host"), Some(&"0.0.0.0".to_string()));
        assert_eq!(response.config.get("tls_enabled"), Some(&"true".to_string()));
        assert!(!response.config.contains_key("cert_file"));
        assert!(!response.config.contains_key("key_file"));
    }

    #[test]
    fn test_admin_config_response_includes_limits() {
        let response = AdminConfigResponse {
            version: "2.0.0".to_string(),
            config:  {
                let mut m = HashMap::new();
                m.insert("max_request_size".to_string(), "10MB".to_string());
                m.insert("request_timeout".to_string(), "30s".to_string());
                m.insert("max_concurrent_requests".to_string(), "1000".to_string());
                m
            },
        };

        assert!(response.config.contains_key("max_request_size"));
        assert!(response.config.contains_key("request_timeout"));
        assert!(response.config.contains_key("max_concurrent_requests"));
    }

    #[test]
    fn test_cache_stats_response_structure() {
        let response = CacheStatsResponse {
            caches:  vec![CacheStatsEntry {
                cache:         "query_result",
                configured:    true,
                entries_count: 100,
                hits:          Some(7),
                misses:        Some(3),
                ttl_secs:      60,
                max_entries:   Some(1000),
            }],
            message: "Cache statistics".to_string(),
        };

        // #941: the shape is per-cache. A flat `cache_enabled` could only ever describe
        // one of the two caches, and it described the wrong one.
        assert_eq!(response.caches.len(), 1);
        assert_eq!(response.caches[0].cache, "query_result");
        assert!(response.caches[0].configured);
        assert_eq!(response.caches[0].entries_count, 100);
        assert_eq!(response.caches[0].ttl_secs, 60);
        assert!(!response.message.is_empty(), "expected a non-empty message");
    }

    #[test]
    fn test_reload_schema_request_validates_path() {
        let request = ReloadSchemaRequest {
            schema_path:   "/path/to/schema.json".to_string(),
            validate_only: false,
        };

        assert!(!request.schema_path.is_empty(), "expected a non-empty schema path");
    }

    #[test]
    fn test_reload_schema_request_validate_only_flag() {
        let request = ReloadSchemaRequest {
            schema_path:   "/path/to/schema.json".to_string(),
            validate_only: true,
        };

        assert!(request.validate_only);
    }

    #[test]
    fn test_reload_schema_response_indicates_success() {
        let response = ReloadSchemaResponse {
            success: true,
            message: "Schema reloaded".to_string(),
        };

        assert!(response.success);
        assert!(!response.message.is_empty(), "expected a non-empty message");
    }

    // ── S33: reload_schema path traversal guards ───────────────────────────

    #[test]
    fn reload_schema_rejects_path_traversal() {
        assert!(
            validate_schema_path("../../etc/passwd", None).is_err(),
            "../../etc/passwd must be rejected"
        );
        assert!(
            validate_schema_path("schemas/../../../etc/shadow", None).is_err(),
            "embedded .. must be rejected"
        );
        assert!(validate_schema_path("..", None).is_err(), "bare .. must be rejected");
    }

    #[test]
    fn reload_schema_rejects_absolute_outside_base() {
        let base = std::path::Path::new("/var/fraiseql");
        assert!(
            validate_schema_path("/etc/passwd", Some(base)).is_err(),
            "/etc/passwd must be rejected when base is /var/fraiseql"
        );
        assert!(
            validate_schema_path("/var/fraiseql/../../etc/passwd", Some(base)).is_err(),
            "traversal through base must be rejected"
        );
    }

    #[test]
    fn reload_schema_accepts_safe_relative_path() {
        assert!(
            validate_schema_path("schema.compiled.json", None).is_ok(),
            "simple relative path must be accepted"
        );
        assert!(
            validate_schema_path("schemas/schema.compiled.json", None).is_ok(),
            "nested relative path must be accepted"
        );
    }

    #[test]
    fn reload_schema_accepts_path_within_base() {
        let base = std::path::Path::new("/var/fraiseql");
        assert!(
            validate_schema_path("schema.compiled.json", Some(base)).is_ok(),
            "relative path within base must be accepted"
        );
        assert!(
            validate_schema_path("/var/fraiseql/schema.compiled.json", Some(base)).is_ok(),
            "absolute path within base must be accepted"
        );
    }

    #[test]
    fn test_reload_schema_request_carries_audit_fields() {
        let req = ReloadSchemaRequest {
            schema_path:   "/var/run/fraiseql/schema.compiled.json".to_string(),
            validate_only: false,
        };
        assert!(!req.schema_path.is_empty(), "schema_path must be present for audit log");
        let _ = req.validate_only;
    }

    #[test]
    fn test_cache_clear_request_carries_audit_fields() {
        let all_req = CacheClearRequest {
            scope:       "all".to_string(),
            entity_type: None,
            pattern:     None,
        };
        assert_eq!(all_req.scope, "all");

        let entity_req = CacheClearRequest {
            scope:       "entity".to_string(),
            entity_type: Some("Order".to_string()),
            pattern:     None,
        };
        assert!(
            entity_req.entity_type.is_some(),
            "entity scope must carry entity_type for audit"
        );

        let pattern_req = CacheClearRequest {
            scope:       "pattern".to_string(),
            entity_type: None,
            pattern:     Some("v_order*".to_string()),
        };
        assert!(pattern_req.pattern.is_some(), "pattern scope must carry pattern for audit");
    }
}

mod design_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics acceptable
    use super::super::design::SeverityCountResponse;

    #[test]
    fn test_severity_count_response() {
        let resp = SeverityCountResponse {
            critical: 1,
            warning:  3,
            info:     5,
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("\"critical\":1"));
    }
}

#[cfg(feature = "federation")]
mod federation_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics acceptable

    use super::super::federation::*;

    #[test]
    fn test_default_format() {
        assert_eq!(default_format(), "json");
    }

    #[test]
    fn test_subgraph_info_creation() {
        let info = SubgraphInfo {
            name:     "test".to_string(),
            url:      "http://test.local".to_string(),
            entities: vec!["Entity1".to_string()],
            healthy:  true,
        };

        assert_eq!(info.name, "test");
        assert!(info.healthy);
    }

    #[test]
    fn test_subgraphs_response_creation() {
        let response = SubgraphsResponse { subgraphs: vec![] };

        assert!(response.subgraphs.is_empty());
    }

    #[test]
    fn test_graph_response_creation() {
        let response = GraphResponse {
            format:  "json".to_string(),
            content: "{}".to_string(),
        };

        assert_eq!(response.format, "json");
    }

    #[test]
    fn test_generate_json_graph_no_federation() {
        let json = generate_json_graph(None);
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        let subgraphs = parsed["subgraphs"].as_array().unwrap();
        assert!(subgraphs.is_empty(), "{subgraphs:?}");
        let edges = parsed["edges"].as_array().unwrap();
        assert!(edges.is_empty(), "{edges:?}");
    }

    #[test]
    fn test_generate_dot_graph_no_federation() {
        let dot = generate_dot_graph(None);
        assert!(dot.contains("digraph"));
        assert!(dot.contains("rankdir"));
    }

    #[test]
    fn test_generate_mermaid_graph_no_federation() {
        let mermaid = generate_mermaid_graph(None);
        assert!(mermaid.contains("graph LR"));
    }

    #[test]
    fn test_plan_response_not_cached() {
        let response = PlanResponse {
            cached: false,
            schema_fingerprint: "abc123".to_string(),
            #[cfg(feature = "federation")]
            fetches: None,
            #[cfg(not(feature = "federation"))]
            fetches: None,
        };

        let json = serde_json::to_value(&response).expect("serializes");
        assert_eq!(json["cached"], false);
        assert!(json["fetches"].is_null());
    }

    #[cfg(feature = "federation")]
    #[test]
    fn test_plan_response_with_fetches() {
        use fraiseql_core::federation::SubgraphFetch;

        let response = PlanResponse {
            cached:             true,
            schema_fingerprint: "fp123".to_string(),
            fetches:            Some(vec![SubgraphFetch {
                subgraph:     "users".to_string(),
                query:        "{ user(id: $id) { name } }".to_string(),
                entity_types: vec!["User".to_string()],
                depends_on:   None,
            }]),
        };

        let json = serde_json::to_value(&response).expect("serializes");
        assert_eq!(json["cached"], true);
        let fetches = json["fetches"].as_array().unwrap();
        assert_eq!(fetches.len(), 1);
        assert_eq!(fetches[0]["subgraph"], "users");
        assert_eq!(fetches[0]["query"], "{ user(id: $id) { name } }");
    }

    #[test]
    fn test_plan_query_deserialization() {
        let json = r#"{"query": "{ users { id name } }"}"#;
        let query: PlanQuery = serde_json::from_str(json).unwrap();
        assert_eq!(query.query, "{ users { id name } }");
    }
}

mod metadata_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable assertions

    use std::sync::Arc;

    use async_trait::async_trait;
    use axum::extract::State;
    use fraiseql_core::{
        db::{
            WhereClause,
            traits::DatabaseAdapter,
            types::{DatabaseType, JsonbValue, PoolMetrics},
        },
        error::Result as FraiseQLResult,
        runtime::Executor,
        schema::{
            CompiledSchema, FieldDefinition, FieldDenyPolicy, FieldEncryptionConfig, FieldType,
            TypeDefinition,
        },
    };

    use super::super::metadata::{FieldSecurityMetadata, flatten_field_metadata, metadata_handler};
    use crate::{extractors::OptionalSecurityContext, routes::graphql::AppState};

    #[derive(Debug, Clone)]
    struct StubAdapter;

    // Reason: async_trait is required by the DatabaseAdapter trait definition
    #[async_trait]
    impl DatabaseAdapter for StubAdapter {
        // A test double: the session variables a read carries are accepted (#1115).
        fn applies_session_variables(&self) -> bool {
            true
        }

        async fn execute_where_query(
            &self,
            _view: &str,
            _where_clause: Option<&WhereClause>,
            _limit: Option<u32>,
            _offset: Option<u32>,
            _order_by: Option<&[fraiseql_core::db::types::OrderByClause]>,
        ) -> FraiseQLResult<Vec<JsonbValue>> {
            Ok(vec![])
        }

        async fn execute_with_projection(
            &self,
            _view: &str,
            _projection: Option<&fraiseql_core::schema::SqlProjectionHint>,
            _where_clause: Option<&WhereClause>,
            _limit: Option<u32>,
            _offset: Option<u32>,
            _order_by: Option<&[fraiseql_core::db::types::OrderByClause]>,
        ) -> FraiseQLResult<Vec<JsonbValue>> {
            Ok(vec![])
        }

        fn database_type(&self) -> DatabaseType {
            DatabaseType::PostgreSQL
        }

        async fn health_check(&self) -> FraiseQLResult<()> {
            Ok(())
        }

        fn pool_metrics(&self) -> PoolMetrics {
            PoolMetrics::default()
        }

        async fn execute_raw_query(
            &self,
            _sql: &str,
        ) -> FraiseQLResult<Vec<std::collections::HashMap<String, serde_json::Value>>> {
            Ok(vec![])
        }

        async fn execute_parameterized_aggregate(
            &self,
            _sql: &str,
            _params: &[serde_json::Value],
        ) -> FraiseQLResult<Vec<std::collections::HashMap<String, serde_json::Value>>> {
            Ok(vec![])
        }
    }

    fn make_security_schema() -> CompiledSchema {
        let email_field = FieldDefinition::new("email", FieldType::String).with_encryption(
            FieldEncryptionConfig {
                key_reference: "keys/email".to_string(),
                algorithm:     "AES-256-GCM".to_string(),
            },
        );
        let ssn_field = FieldDefinition::new("ssn", FieldType::String)
            .with_requires_scope("read:pii")
            .with_on_deny(FieldDenyPolicy::Mask);
        let mut user_type = TypeDefinition::new("User", "v_user");
        user_type.fields = vec![email_field, ssn_field];
        CompiledSchema {
            types: vec![user_type],
            ..CompiledSchema::default()
        }
    }

    #[tokio::test]
    async fn metadata_handler_returns_200_with_correct_body() {
        let schema = make_security_schema();
        let executor = Arc::new(Executor::read_only(schema, Arc::new(StubAdapter)));
        let state = AppState::new(executor);

        let axum::Json(resp) = metadata_handler(
            State(state),
            axum::http::HeaderMap::new(),
            None,
            OptionalSecurityContext(None),
        )
        .await
        .unwrap();

        assert_eq!(resp.status, "success");

        let meta = &resp.data.metadata;
        assert_eq!(meta.len(), 2);

        let email = meta.get("User.email").unwrap();
        assert_eq!(email.encrypted, Some(true));
        assert!(email.requires_scope.is_none());
        assert!(email.on_deny.is_none());

        let ssn = meta.get("User.ssn").unwrap();
        assert_eq!(ssn.requires_scope.as_deref(), Some("read:pii"));
        assert_eq!(ssn.on_deny.as_deref(), Some("mask"));
        assert!(ssn.encrypted.is_none());
    }

    #[tokio::test]
    async fn metadata_handler_body_serialises_to_expected_json() {
        let schema = make_security_schema();
        let executor = Arc::new(Executor::read_only(schema, Arc::new(StubAdapter)));
        let state = AppState::new(executor);

        let axum::Json(resp) = metadata_handler(
            State(state),
            axum::http::HeaderMap::new(),
            None,
            OptionalSecurityContext(None),
        )
        .await
        .unwrap();
        let json = serde_json::to_value(&resp).unwrap();

        assert_eq!(
            json,
            serde_json::json!({
                "status": "success",
                "data": {
                    "metadata": {
                        "User.email": {"encrypted": true},
                        "User.ssn":   {"requires_scope": "read:pii", "on_deny": "mask"}
                    }
                }
            })
        );
    }

    fn make_schema() -> CompiledSchema {
        let email_field = FieldDefinition::new("email", FieldType::String).with_encryption(
            FieldEncryptionConfig {
                key_reference: "keys/email".to_string(),
                algorithm:     "AES-256-GCM".to_string(),
            },
        );

        let ssn_field = FieldDefinition::new("ssn", FieldType::String)
            .with_requires_scope("read:pii")
            .with_on_deny(FieldDenyPolicy::Mask);

        let id_field = FieldDefinition::new("id", FieldType::String);

        let mut user_type = TypeDefinition::new("User", "v_user");
        user_type.fields = vec![email_field, ssn_field, id_field];

        let mut admin_type = TypeDefinition::new("AdminDashboard", "v_admin_dashboard");
        admin_type.requires_role = Some("admin".to_string());

        let mut plain_type = TypeDefinition::new("PlainType", "v_plain");
        plain_type.fields = vec![FieldDefinition::new("name", FieldType::String)];

        CompiledSchema {
            types: vec![user_type, admin_type, plain_type],
            ..CompiledSchema::default()
        }
    }

    #[test]
    fn encrypted_field_is_present() {
        let map = flatten_field_metadata(&make_schema());
        let entry = map.get("User.email").unwrap();
        assert_eq!(entry.encrypted, Some(true));
        assert!(entry.requires_scope.is_none());
        assert!(entry.on_deny.is_none());
        assert!(entry.requires_role.is_none());
    }

    #[test]
    fn scoped_field_with_mask_is_present() {
        let map = flatten_field_metadata(&make_schema());
        let entry = map.get("User.ssn").unwrap();
        assert_eq!(entry.requires_scope.as_deref(), Some("read:pii"));
        assert_eq!(entry.on_deny.as_deref(), Some("mask"));
        assert!(entry.encrypted.is_none());
        assert!(entry.requires_role.is_none());
    }

    #[test]
    fn type_level_requires_role_is_present() {
        let map = flatten_field_metadata(&make_schema());
        let entry = map.get("AdminDashboard").unwrap();
        assert_eq!(entry.requires_role.as_deref(), Some("admin"));
        assert!(entry.encrypted.is_none());
        assert!(entry.requires_scope.is_none());
        assert!(entry.on_deny.is_none());
    }

    #[test]
    fn default_annotated_field_is_omitted() {
        let map = flatten_field_metadata(&make_schema());
        assert!(!map.contains_key("User.id"), "User.id has no annotations");
    }

    #[test]
    fn plain_type_fields_are_omitted() {
        let map = flatten_field_metadata(&make_schema());
        assert!(!map.contains_key("PlainType.name"));
        assert!(!map.contains_key("PlainType"));
    }

    #[test]
    fn exact_entry_count_is_three() {
        let map = flatten_field_metadata(&make_schema());
        assert_eq!(map.len(), 3, "unexpected keys: {map:?}");
    }

    #[test]
    fn empty_schema_produces_empty_map() {
        let map = flatten_field_metadata(&CompiledSchema::default());
        assert!(map.is_empty());
    }

    #[test]
    fn email_serialises_to_encrypted_only() {
        let map = flatten_field_metadata(&make_schema());
        let json = serde_json::to_value(map.get("User.email").unwrap()).unwrap();
        assert_eq!(json, serde_json::json!({"encrypted": true}));
    }

    #[test]
    fn ssn_serialises_to_scope_and_deny() {
        let map = flatten_field_metadata(&make_schema());
        let json = serde_json::to_value(map.get("User.ssn").unwrap()).unwrap();
        assert_eq!(json, serde_json::json!({"requires_scope": "read:pii", "on_deny": "mask"}));
    }

    #[test]
    fn admin_dashboard_serialises_to_role_only() {
        let map = flatten_field_metadata(&make_schema());
        let json = serde_json::to_value(map.get("AdminDashboard").unwrap()).unwrap();
        assert_eq!(json, serde_json::json!({"requires_role": "admin"}));
    }

    #[test]
    fn reject_on_deny_does_not_appear_in_output() {
        let mut field =
            FieldDefinition::new("salary", FieldType::String).with_requires_scope("read:payroll");
        field.on_deny = FieldDenyPolicy::Reject;

        let mut type_def = TypeDefinition::new("Employee", "v_employee");
        type_def.fields = vec![field];

        let schema = CompiledSchema {
            types: vec![type_def],
            ..CompiledSchema::default()
        };

        let map = flatten_field_metadata(&schema);
        let entry = map.get("Employee.salary").unwrap();
        assert!(entry.on_deny.is_none(), "Reject is the default — must not appear");
        let json = serde_json::to_value(entry).unwrap();
        assert!(!json.as_object().unwrap().contains_key("on_deny"));
    }

    #[test]
    fn is_empty_true_when_all_none() {
        let meta = FieldSecurityMetadata {
            encrypted:      None,
            requires_scope: None,
            on_deny:        None,
            requires_role:  None,
        };
        assert!(meta.is_empty());
    }

    #[test]
    fn is_empty_false_when_any_some() {
        let meta = FieldSecurityMetadata {
            encrypted:      Some(true),
            requires_scope: None,
            on_deny:        None,
            requires_role:  None,
        };
        assert!(!meta.is_empty());
    }
}

mod query_tests {
    use super::super::query::*;

    #[test]
    fn test_generate_warnings_deep() {
        let complexity = ComplexityInfo {
            depth:       15,
            complexity:  10,
            alias_count: 0,
        };
        let warnings = generate_warnings(&complexity);
        assert!(!warnings.is_empty(), "expected warnings, found none");
        assert!(warnings[0].contains("depth"));
    }

    #[test]
    fn test_generate_warnings_high_complexity() {
        let complexity = ComplexityInfo {
            depth:       3,
            complexity:  200,
            alias_count: 0,
        };
        let warnings = generate_warnings(&complexity);
        assert!(!warnings.is_empty(), "expected warnings, found none");
        assert!(warnings.iter().any(|w| w.contains("complexity")));
    }

    #[test]
    fn test_generate_warnings_high_alias_count() {
        let complexity = ComplexityInfo {
            depth:       2,
            complexity:  5,
            alias_count: 35,
        };
        let warnings = generate_warnings(&complexity);
        assert!(warnings.iter().any(|w| w.contains("alias")));
    }

    #[test]
    fn test_estimate_cost() {
        let complexity = ComplexityInfo {
            depth:       2,
            complexity:  3,
            alias_count: 0,
        };
        let cost = estimate_cost(&complexity);
        assert!(cost > 0);
    }

    /// A score saturated at `usize::MAX` estimates the most, not a wrapped or a panic.
    #[test]
    fn a_saturated_score_estimates_the_most() {
        let complexity = ComplexityInfo {
            depth:       12,
            complexity:  usize::MAX,
            alias_count: 0,
        };
        assert_eq!(estimate_cost(&complexity), usize::MAX);
    }

    #[test]
    fn test_stats_response_structure() {
        let response = StatsResponse {
            total_queries:      100,
            successful_queries: 95,
            failed_queries:     5,
            average_latency_ms: 42.5,
        };
        assert_eq!(response.total_queries, 100);
        assert_eq!(response.successful_queries, 95);
        assert_eq!(response.failed_queries, 5);
        assert!(response.average_latency_ms > 0.0);
    }

    #[test]
    fn test_explain_response_structure() {
        let response = ExplainResponse {
            query:          "query { users { id } }".to_string(),
            sql:            Some("SELECT id FROM users".to_string()),
            complexity:     ComplexityInfo {
                depth:       2,
                complexity:  2,
                alias_count: 0,
            },
            warnings:       vec![],
            estimated_cost: 50,
            views_accessed: vec!["v_user".to_string()],
            query_type:     "regular".to_string(),
            database_plan:  None,
        };

        assert!(!response.query.is_empty(), "expected a non-empty query");
        assert_eq!(response.sql.as_deref(), Some("SELECT id FROM users"));
        assert_eq!(response.complexity.depth, 2);
        assert_eq!(response.estimated_cost, 50);
    }

    #[test]
    fn test_explain_request_structure() {
        let request = ExplainRequest {
            query:     "query { users { id } }".to_string(),
            variables: None,
        };
        assert!(!request.query.is_empty(), "expected a non-empty query");
    }

    #[test]
    fn test_debug_disabled_no_db_explain() {
        use fraiseql_core::schema::DebugConfig;

        assert!(!is_db_explain_enabled(None));

        let config = DebugConfig {
            enabled: true,
            database_explain: false,
            ..Default::default()
        };
        assert!(!is_db_explain_enabled(Some(&config)));
    }

    #[test]
    fn test_debug_enabled_db_explain() {
        use fraiseql_core::schema::DebugConfig;

        let config = DebugConfig {
            enabled: true,
            database_explain: true,
            ..Default::default()
        };
        assert!(is_db_explain_enabled(Some(&config)));
    }

    #[test]
    fn test_debug_master_switch_required() {
        use fraiseql_core::schema::DebugConfig;

        let config = DebugConfig {
            enabled: false,
            database_explain: true,
            ..Default::default()
        };
        assert!(!is_db_explain_enabled(Some(&config)));
    }
}

mod schema_tests {
    use super::super::schema::{GraphQLSchemaResponse, JsonSchemaResponse, SchemaExport};

    #[test]
    fn test_graphql_response_creation() {
        let response = GraphQLSchemaResponse {
            schema: "type Query { hello: String }".to_string(),
        };

        assert_eq!(response.schema, "type Query { hello: String }");
    }

    #[test]
    fn test_json_response_creation() {
        let response = JsonSchemaResponse {
            schema: SchemaExport::from(fraiseql_core::schema::CompiledSchema::default()),
        };

        let json = serde_json::to_value(&response).expect("serializes");
        assert!(json["schema"]["types"].is_array(), "{json}");
    }
}

/// The exports answer a caller's roles, so they resolve its identity as every transport
/// does: enrichment can add roles, and a subject it denies is refused, not answered by its
/// token's roles.
#[cfg(feature = "auth")]
mod schema_identity_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable assertions

    use std::sync::Arc;

    use axum::{Extension, Router, body::Body, http::Request, routing::get};
    use fraiseql_core::{
        runtime::Executor, schema::CompiledSchema, security::AuthenticatedUser, types::UserId,
    };
    use fraiseql_test_utils::failing_adapter::FailingAdapter;
    use http::StatusCode;
    use tower::ServiceExt;

    use super::super::{
        metadata::metadata_handler,
        schema::{export_json_handler, export_sdl_handler},
    };
    use crate::{
        identity::{IdentityResolver, tests as identity_fixtures},
        middleware::oidc_auth::AuthUser,
        routes::graphql::AppState,
    };

    fn router(resolver: IdentityResolver) -> Router {
        router_reading(resolver, crate::middleware::ClientAddress::default())
    }

    /// [`router`], reading a client's address by `client_address`.
    fn router_reading(
        resolver: IdentityResolver,
        client_address: crate::middleware::ClientAddress,
    ) -> Router {
        let schema = CompiledSchema::from_json(
            &serde_json::json!({
                "types": [
                    {"name": "Order", "sql_source": "v_order",
                     "fields": [{"name": "id", "field_type": "ID", "nullable": false}]},
                    {"name": "Ledger", "sql_source": "v_ledger", "requires_role": "auditor",
                     "fields": [{"name": "note", "field_type": "String", "nullable": true,
                                 "requires_scope": "read:notes"}]}
                ],
                "queries": [
                    {"name": "orders", "return_type": "Order", "returns_list": true,
                     "nullable": false, "sql_source": "v_order", "arguments": []},
                    {"name": "ledgers", "return_type": "Ledger", "returns_list": true,
                     "nullable": false, "sql_source": "v_ledger", "arguments": [],
                     "requires_role": "auditor"}
                ],
                "security": {"role_definitions": [{"name": "auditor", "scopes": ["read:notes"]}]}
            })
            .to_string(),
            false,
        )
        .expect("fixture schema loads");
        let state = AppState::new(Arc::new(Executor::new(schema, Arc::new(FailingAdapter::new()))))
            .with_identity_resolver(Arc::new(resolver))
            .with_client_address(client_address);
        Router::new()
            .route("/api/v1/schema.graphql", get(export_sdl_handler))
            .route("/api/v1/schema.json", get(export_json_handler))
            .route("/api/v1/schema/metadata", get(metadata_handler))
            .route("/introspection", get(crate::routes::introspection::introspection_handler))
            .with_state(state)
            .layer(Extension(AuthUser(AuthenticatedUser {
                user_id:      UserId("u1".to_string()),
                email:        None,
                display_name: None,
                scopes:       Vec::new(),
                expires_at:   fraiseql_core::fraiseql_time::Timestamp::now()
                    + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
                extra_claims: std::collections::HashMap::new(),
                provenance:   fraiseql_core::security::Provenance::BearerToken,
            })))
    }

    async fn status(router: &Router, uri: &str) -> StatusCode {
        let request = Request::builder().uri(uri).body(Body::empty()).expect("request builds");
        router.clone().oneshot(request).await.expect("the router answers").status()
    }

    const EXPORTS: [&str; 3] = [
        "/api/v1/schema.graphql",
        "/api/v1/schema.json",
        "/api/v1/schema/metadata",
    ];

    #[tokio::test]
    async fn an_unknown_subject_is_refused_the_exports() {
        let router = router(identity_fixtures::resolver_returning(&[]));
        for uri in EXPORTS {
            assert_eq!(status(&router, uri).await, StatusCode::FORBIDDEN, "{uri}");
        }
    }

    #[tokio::test]
    async fn a_resolver_outage_is_unavailable_not_denied() {
        let router = router(identity_fixtures::resolver_unavailable());
        for uri in EXPORTS {
            assert_eq!(status(&router, uri).await, StatusCode::SERVICE_UNAVAILABLE, "{uri}");
        }
    }

    #[tokio::test]
    async fn a_resolved_subject_is_answered() {
        let router = router(identity_fixtures::resolver_returning(&[
            ("actor_id", serde_json::json!("a-1")),
            ("actor_role", serde_json::json!("manager")),
        ]));
        for uri in EXPORTS {
            assert_eq!(status(&router, uri).await, StatusCode::OK, "{uri}");
        }
    }

    /// The keys of the metadata `router` answers.
    async fn metadata_keys(router: &Router) -> Vec<String> {
        let request =
            Request::builder().uri("/api/v1/schema/metadata").body(Body::empty()).unwrap();
        let response = router.clone().oneshot(request).await.expect("the router answers");
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        body["data"]["metadata"]
            .as_object()
            .expect("metadata is an object")
            .keys()
            .cloned()
            .collect()
    }

    /// The metadata describes the schema the caller may see: a type whose role it lacks is
    /// absent with its fields, and a role enrichment adds brings them back.
    #[tokio::test]
    async fn the_metadata_answers_the_callers_view() {
        let without_role = router(identity_fixtures::resolver_returning(&[
            ("actor_id", serde_json::json!("a-1")),
            ("actor_role", serde_json::json!("manager")),
        ]));
        let keys = metadata_keys(&without_role).await;
        assert!(keys.is_empty(), "{keys:?}");

        let with_role =
            router(identity_fixtures::resolver_granting_roles(serde_json::json!("auditor")));
        assert_eq!(metadata_keys(&with_role).await, ["Ledger", "Ledger.note"]);
    }

    /// Every schema read, the three exports and `/introspection`.
    const READS: [&str; 4] = [
        "/api/v1/schema.graphql",
        "/api/v1/schema.json",
        "/api/v1/schema/metadata",
        "/introspection",
    ];

    /// The peer each request in [`records`] comes from.
    const PEER: &str = "203.0.113.7";

    /// The records a read of `uri` by `u1` from [`PEER`] writes, with `resolver`.
    async fn records(
        resolver: IdentityResolver,
        uri: &str,
    ) -> (StatusCode, Vec<fraiseql_auth::audit::logger::AuditEntry>) {
        records_through(router(resolver), Request::builder().uri(uri)).await
    }

    /// The records `request`, from [`PEER`], writes on `router`.
    async fn records_through(
        router: Router,
        request: http::request::Builder,
    ) -> (StatusCode, Vec<fraiseql_auth::audit::logger::AuditEntry>) {
        let mut request = request.body(Body::empty()).unwrap();
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::new(
                PEER.parse().unwrap(),
                40_000,
            )));
        crate::admission::audit::captured::take_entries();
        let status = router.oneshot(request).await.expect("the router answers").status();
        (status, crate::admission::audit::captured::take_entries())
    }

    /// A schema read the resolver refuses is recorded at `identify` as every transport
    /// records it: one record naming the subject, the refusal's reason and the client.
    #[tokio::test]
    async fn a_refused_schema_read_is_recorded_at_identify() {
        let refusals = [
            (crate::admission::Refusal::IdentityDenied, StatusCode::FORBIDDEN, "auth_failure"),
            (
                crate::admission::Refusal::IdentityUnavailable,
                StatusCode::SERVICE_UNAVAILABLE,
                "admission_refused",
            ),
        ];
        for (refusal, answer, event) in refusals {
            for uri in READS {
                let resolver = match refusal {
                    crate::admission::Refusal::IdentityDenied => {
                        identity_fixtures::resolver_returning(&[])
                    },
                    _ => identity_fixtures::resolver_unavailable(),
                };
                let (status, entries) = records(resolver, uri).await;
                assert_eq!(status, answer, "{uri}");
                assert_eq!(entries.len(), 1, "{uri}: one record for one refusal: {entries:?}");
                let entry = &entries[0];
                assert_eq!(entry.event_type.as_str(), event, "{uri}: {entry:?}");
                assert_eq!(entry.operation, crate::admission::audit::IDENTIFY, "{uri}: {entry:?}");
                assert_eq!(
                    entry.error_message.as_deref(),
                    Some(refusal.audit_reason()),
                    "{uri}: {entry:?}"
                );
                assert_eq!(entry.subject.as_deref(), Some("u1"), "{uri}: {entry:?}");
                let context = entry.context.as_deref().unwrap_or_default();
                assert!(context.contains(&format!("peer_ip=\"{PEER}\"")), "{uri}: {context}");
            }
        }
    }

    /// Behind a trusted proxy, a refused schema read's record names the client the proxy
    /// reports, by the server's proxy rule.
    #[tokio::test]
    async fn a_refused_schema_read_names_the_client_a_trusted_proxy_reports() {
        let rule =
            crate::middleware::ClientAddress::new(true, &[format!("{PEER}/32").parse().unwrap()]);
        for uri in READS {
            let router = router_reading(identity_fixtures::resolver_returning(&[]), rule.clone());
            let request = Request::builder().uri(uri).header("x-forwarded-for", "198.51.100.4");
            let (status, entries) = records_through(router, request).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
            assert_eq!(entries.len(), 1, "{uri}: {entries:?}");
            let context = entries[0].context.as_deref().unwrap_or_default();
            assert!(context.contains("peer_ip=\"198.51.100.4\""), "{uri}: {context}");
        }
    }

    /// A schema read the resolver admits writes no record.
    #[tokio::test]
    async fn an_admitted_schema_read_writes_no_record() {
        for uri in READS {
            let resolver = identity_fixtures::resolver_returning(&[
                ("actor_id", serde_json::json!("a-1")),
                ("actor_role", serde_json::json!("manager")),
            ]);
            let (status, entries) = records(resolver, uri).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert!(entries.is_empty(), "{uri}: {entries:?}");
        }
    }

    /// A schema with the type `name`, and the type `{name}Audit`, which needs the role
    /// `auditor`.
    fn schema_with_type(name: &str) -> CompiledSchema {
        CompiledSchema::from_json(
            &serde_json::json!({
                "types": [
                    {"name": name, "sql_source": "v_thing",
                     "fields": [{"name": "id", "field_type": "ID", "nullable": false}]},
                    {"name": format!("{name}Audit"), "sql_source": "v_audit",
                     "requires_role": "auditor",
                     "fields": [{"name": "id", "field_type": "ID", "nullable": false}]}
                ],
                "queries": [],
                "security": {"role_definitions": [{"name": "auditor", "scopes": []}]}
            })
            .to_string(),
            false,
        )
        .expect("fixture schema loads")
    }

    /// Every schema read over a tenancy runtime serving `acme`, suspended, and `globex`.
    /// The default schema has the types `Fallback` and `FallbackAudit`; each tenant's has
    /// `{Key}Only` and `{Key}OnlyAudit`.
    fn tenancy_router() -> Router {
        let default =
            Arc::new(Executor::new(schema_with_type("Fallback"), Arc::new(FailingAdapter::new())));
        let state = AppState::new(default);
        let registry = crate::tenancy::TenantExecutorRegistry::new(state.executor.clone());
        let state = state.with_tenant_registry(Arc::new(registry));
        let tenants = state.tenant_registry().unwrap();
        for (key, only) in [("acme", "AcmeOnly"), ("globex", "GlobexOnly")] {
            tenants.upsert(
                key,
                Arc::new(Executor::new(schema_with_type(only), Arc::new(FailingAdapter::new()))),
            );
        }
        tenants.suspend("acme").unwrap();
        Router::new()
            .route("/api/v1/schema.graphql", get(export_sdl_handler))
            .route("/api/v1/schema.json", get(export_json_handler))
            .route("/api/v1/schema/metadata", get(metadata_handler))
            .route("/introspection", get(crate::routes::introspection::introspection_handler))
            .with_state(state)
            .layer(Extension(crate::middleware::oidc_auth::TenantClaim(Arc::from("tenant_id"))))
    }

    /// A request for `uri` with a token bound to `tenant`, holding `roles`.
    fn as_tenant(uri: &str, tenant: &str, roles: &[&str]) -> Request<Body> {
        let mut request = Request::builder().uri(uri).body(Body::empty()).expect("request builds");
        let mut claims = std::collections::HashMap::new();
        claims.insert("tenant_id".to_string(), serde_json::json!(tenant));
        claims.insert("roles".to_string(), serde_json::json!(roles));
        request.extensions_mut().insert(AuthUser(AuthenticatedUser {
            user_id:      UserId(format!("{tenant}-user")),
            email:        None,
            display_name: None,
            scopes:       Vec::new(),
            expires_at:   fraiseql_core::fraiseql_time::Timestamp::now()
                + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
            extra_claims: claims,
            provenance:   fraiseql_core::security::Provenance::BearerToken,
        }));
        request
    }

    async fn answer_of(router: &Router, request: Request<Body>) -> (StatusCode, String) {
        let response = router.clone().oneshot(request).await.expect("the router answers");
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    /// A suspended tenant's token reads no schema, as every other transport refuses it: 503,
    /// the answer a suspended tenant gets everywhere.
    #[tokio::test]
    async fn a_suspended_tenants_token_is_refused_every_schema_read() {
        let router = tenancy_router();
        for uri in READS {
            let (status, body) = answer_of(&router, as_tenant(uri, "acme", &[])).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{uri}: {body}");
        }
    }

    /// An anonymous request that names no tenant, on a host the default tenant is not served
    /// on, reads no schema: `/graphql` answers it 421.
    #[tokio::test]
    async fn an_anonymous_read_on_a_host_no_tenant_is_served_on_is_refused() {
        let router = tenancy_router();
        for uri in READS {
            let request = Request::builder()
                .uri(uri)
                .header("host", "elsewhere.example")
                .body(Body::empty())
                .expect("request builds");
            let (status, body) = answer_of(&router, request).await;
            assert_eq!(status, StatusCode::MISDIRECTED_REQUEST, "{uri}: {body}");
        }
    }

    /// A tenant's token reads its own tenant's schema, never the default one.
    #[tokio::test]
    async fn a_tenants_token_reads_its_own_tenants_schema() {
        let router = tenancy_router();
        let (status, body) =
            answer_of(&router, as_tenant("/api/v1/schema.json", "globex", &[])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("GlobexOnly"), "{body}");
        assert!(!body.contains("Fallback"), "the default schema is not the tenant's: {body}");
    }

    /// A role a tenant's token holds is read against its own tenant's schema: one that the
    /// default schema also names opens none of the default's types.
    #[tokio::test]
    async fn a_tenants_role_opens_none_of_the_default_schemas_types() {
        let router = tenancy_router();
        for uri in READS {
            let (status, body) = answer_of(&router, as_tenant(uri, "globex", &["auditor"])).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {body}");
            assert!(!body.contains("FallbackAudit"), "{uri}: {body}");
        }
    }

    /// A tenant this server does not serve reads no schema either; an active one does.
    #[tokio::test]
    async fn an_unknown_tenant_is_refused_and_an_active_one_reads() {
        let router = tenancy_router();
        for uri in READS {
            let (status, body) = answer_of(&router, as_tenant(uri, "gone", &[])).await;
            assert_ne!(status, StatusCode::OK, "{uri}: {body}");
            let (status, body) = answer_of(&router, as_tenant(uri, "globex", &[])).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        }
    }
}

mod tenant_admin_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics acceptable
    #![allow(clippy::missing_panics_doc)] // Reason: test helpers
    #![allow(clippy::missing_errors_doc)] // Reason: test helpers
    #![allow(missing_docs)] // Reason: test code

    use std::sync::Arc;

    use async_trait::async_trait;
    use fraiseql_core::{
        db::{
            WhereClause,
            traits::DatabaseAdapter,
            types::{DatabaseType, JsonbValue, PoolMetrics},
        },
        error::Result as FraiseQLResult,
        runtime::Executor,
        schema::CompiledSchema,
    };

    use crate::{routes::graphql::AppState, tenancy::TenantExecutorRegistry};

    #[derive(Debug, Clone)]
    struct StubAdapter;

    #[async_trait]
    impl DatabaseAdapter for StubAdapter {
        // A test double: the session variables a read carries are accepted (#1115).
        fn applies_session_variables(&self) -> bool {
            true
        }

        async fn execute_where_query(
            &self,
            _view: &str,
            _where_clause: Option<&WhereClause>,
            _limit: Option<u32>,
            _offset: Option<u32>,
            _order_by: Option<&[fraiseql_core::db::types::OrderByClause]>,
        ) -> FraiseQLResult<Vec<JsonbValue>> {
            Ok(vec![])
        }

        async fn execute_with_projection(
            &self,
            _view: &str,
            _projection: Option<&fraiseql_core::schema::SqlProjectionHint>,
            _where_clause: Option<&WhereClause>,
            _limit: Option<u32>,
            _offset: Option<u32>,
            _order_by: Option<&[fraiseql_core::db::types::OrderByClause]>,
        ) -> FraiseQLResult<Vec<JsonbValue>> {
            Ok(vec![])
        }

        fn database_type(&self) -> DatabaseType {
            DatabaseType::PostgreSQL
        }

        async fn health_check(&self) -> FraiseQLResult<()> {
            Ok(())
        }

        fn pool_metrics(&self) -> PoolMetrics {
            PoolMetrics::default()
        }

        async fn execute_raw_query(
            &self,
            _sql: &str,
        ) -> FraiseQLResult<Vec<std::collections::HashMap<String, serde_json::Value>>> {
            Ok(vec![])
        }

        async fn execute_parameterized_aggregate(
            &self,
            _sql: &str,
            _params: &[serde_json::Value],
        ) -> FraiseQLResult<Vec<std::collections::HashMap<String, serde_json::Value>>> {
            Ok(vec![])
        }
    }

    fn make_multitenant_state() -> AppState {
        let schema = CompiledSchema::default();
        let executor = Arc::new(Executor::read_only(schema, Arc::new(StubAdapter)));
        let state = AppState::new(executor);
        let registry = TenantExecutorRegistry::new(state.executor.clone());
        state.with_tenant_registry(Arc::new(registry))
    }

    fn make_single_tenant_state() -> AppState {
        let schema = CompiledSchema::default();
        let executor = Arc::new(Executor::read_only(schema, Arc::new(StubAdapter)));
        AppState::new(executor)
    }

    #[test]
    fn test_single_tenant_mode_has_no_registry() {
        let state = make_single_tenant_state();
        assert!(state.tenant_registry().is_none());
    }

    #[test]
    fn test_multi_tenant_empty_registry() {
        let state = make_multitenant_state();
        let registry = state.tenant_registry().unwrap();
        assert!(registry.is_empty());
        assert_eq!(registry.tenant_keys().len(), 0);
    }

    #[test]
    fn test_register_and_list_tenants() {
        let state = make_multitenant_state();
        let registry = state.tenant_registry().unwrap();

        let executor =
            Arc::new(Executor::read_only(CompiledSchema::default(), Arc::new(StubAdapter)));
        registry.upsert("tenant-abc", executor);

        assert_eq!(registry.len(), 1);
        assert_eq!(registry.tenant_keys(), vec!["tenant-abc"]);
    }

    #[test]
    fn test_upsert_existing_returns_false() {
        let state = make_multitenant_state();
        let registry = state.tenant_registry().unwrap();

        let executor =
            Arc::new(Executor::read_only(CompiledSchema::default(), Arc::new(StubAdapter)));
        assert!(registry.upsert("tenant-abc", executor));

        let executor2 =
            Arc::new(Executor::read_only(CompiledSchema::default(), Arc::new(StubAdapter)));
        assert!(!registry.upsert("tenant-abc", executor2));
    }

    #[test]
    fn test_delete_unknown_returns_error() {
        let state = make_multitenant_state();
        let registry = state.tenant_registry().unwrap();
        assert!(registry.remove("unknown").is_err());
    }

    #[test]
    fn test_get_tenant_metadata_via_registry() {
        let state = make_multitenant_state();
        let registry = state.tenant_registry().unwrap();

        let mut schema = CompiledSchema::default();
        schema
            .queries
            .push(fraiseql_core::schema::QueryDefinition::new("users", "User"));
        let executor = Arc::new(Executor::read_only(schema, Arc::new(StubAdapter)));
        registry.upsert("tenant-abc", executor);

        let exec = registry.executor_for(Some("tenant-abc")).unwrap();
        assert_eq!(exec.public_schema().queries.len(), 1);
        assert_eq!(exec.public_schema().mutations.len(), 0);
    }

    #[tokio::test]
    async fn test_health_check_registered_tenant() {
        let state = make_multitenant_state();
        let registry = state.tenant_registry().unwrap();

        let executor =
            Arc::new(Executor::read_only(CompiledSchema::default(), Arc::new(StubAdapter)));
        registry.upsert("tenant-abc", executor);

        assert!(registry.health_check("tenant-abc").await.is_ok());
    }

    #[tokio::test]
    async fn test_health_check_unknown_tenant() {
        let state = make_multitenant_state();
        let registry = state.tenant_registry().unwrap();

        assert!(registry.health_check("unknown").await.is_err());
    }

    #[test]
    fn test_domain_registry_register_and_list() {
        let state = make_multitenant_state();
        let registry = state.tenant_registry().unwrap();

        let executor =
            Arc::new(Executor::read_only(CompiledSchema::default(), Arc::new(StubAdapter)));
        registry.upsert("tenant-abc", executor);

        state.domain_registry().register("api.acme.com", "tenant-abc");

        let mappings = state.domain_registry().domains();
        assert_eq!(mappings.len(), 1);
        assert_eq!(mappings[0].0, "api.acme.com");
        assert_eq!(mappings[0].1, "tenant-abc");
    }

    #[test]
    fn test_domain_registry_remove() {
        let state = make_multitenant_state();

        state.domain_registry().register("api.acme.com", "tenant-abc");
        assert!(state.domain_registry().remove("api.acme.com"));
        assert!(!state.domain_registry().remove("api.acme.com"));
    }

    #[test]
    fn test_domain_registry_lookup_with_port() {
        let state = make_multitenant_state();
        state.domain_registry().register("api.acme.com", "tenant-abc");

        assert_eq!(
            state.domain_registry().lookup("api.acme.com:8080"),
            Some("tenant-abc".to_string())
        );
    }

    #[test]
    fn test_domain_empty_in_single_tenant_mode() {
        let state = make_single_tenant_state();
        assert!(state.domain_registry().is_empty());
    }

    /// `PUT /api/v1/admin/domains/api.acme.com` as the handler answers it for `tenant_key`.
    async fn upsert_domain(
        state: &AppState,
        tenant_key: &str,
    ) -> Result<axum::Json<super::super::tenant_admin::DomainResponse>, super::super::types::ApiError>
    {
        upsert_domain_at(state, "api.acme.com", tenant_key).await
    }

    /// `PUT /api/v1/admin/domains/{domain}` as the handler answers it for `tenant_key`.
    async fn upsert_domain_at(
        state: &AppState,
        domain: &str,
        tenant_key: &str,
    ) -> Result<axum::Json<super::super::tenant_admin::DomainResponse>, super::super::types::ApiError>
    {
        let body = serde_json::from_value(serde_json::json!({ "tenant_key": tenant_key })).unwrap();
        super::super::tenant_admin::upsert_domain_handler(
            axum::extract::State(state.clone()),
            axum::extract::Path(domain.to_string()),
            crate::extractors::OptionalSecurityContext(None),
            axum::Json(body),
        )
        .await
    }

    /// A domain is mapped only to a registered tenant: an unregistered key is refused and
    /// maps nothing, so no host can be routed to a tenant that does not exist.
    #[tokio::test]
    async fn a_domain_for_an_unregistered_tenant_is_refused_and_maps_nothing() {
        let state = make_multitenant_state();
        let refused = upsert_domain(&state, "tenant-unknown").await.err().unwrap();
        assert_eq!(refused.code, "NOT_FOUND");
        assert!(state.domain_registry().is_empty());
    }

    #[tokio::test]
    async fn a_domain_for_a_registered_tenant_is_mapped() {
        let state = make_multitenant_state();
        let executor =
            Arc::new(Executor::read_only(CompiledSchema::default(), Arc::new(StubAdapter)));
        state.tenant_registry().unwrap().upsert("tenant-abc", executor);
        assert!(upsert_domain(&state, "tenant-abc").await.is_ok());
        assert_eq!(state.domain_registry().lookup("api.acme.com"), Some("tenant-abc".to_string()));
    }

    /// `DELETE /api/v1/admin/tenants/{key}` as the handler answers it.
    async fn delete_tenant(
        state: &AppState,
        key: &str,
        purge: bool,
    ) -> Result<axum::Json<super::super::tenant_admin::TenantResponse>, super::super::types::ApiError>
    {
        let query = serde_json::from_value(serde_json::json!({ "purge": purge })).unwrap();
        super::super::tenant_admin::delete_tenant_handler(
            axum::extract::State(state.clone()),
            axum::extract::Path(key.to_string()),
            axum::extract::Query(query),
            crate::extractors::OptionalSecurityContext(None),
        )
        .await
    }

    #[allow(clippy::panic)] // Reason: test helper; a refusal where an answer belongs fails the test
    fn answer<T>(result: Result<T, super::super::types::ApiError>) -> T {
        match result {
            Ok(answer) => answer,
            Err(refused) => panic!("expected an answer, got {refused}"),
        }
    }

    #[allow(clippy::panic)] // Reason: test helper; an answer where a refusal belongs fails the test
    fn refusal<T: std::fmt::Debug>(
        result: Result<T, super::super::types::ApiError>,
    ) -> super::super::types::ApiError {
        match result {
            Err(refused) => refused,
            Ok(answer) => panic!("expected a refusal, got {answer:?}"),
        }
    }

    /// A state with tenants `acme` and `globex`; `acme` has four domains, `globex` one.
    fn state_with_mapped_domains() -> AppState {
        let state = make_multitenant_state();
        let registry = state.tenant_registry().unwrap();
        for key in ["acme", "globex"] {
            let executor =
                Arc::new(Executor::read_only(CompiledSchema::default(), Arc::new(StubAdapter)));
            registry.upsert(key, executor);
        }
        for domain in ["d.acme.com", "a.acme.com", "c.acme.com", "b.acme.com"] {
            state.domain_registry().register(domain, "acme");
        }
        state.domain_registry().register("globex.com", "globex");
        state
    }

    /// Deleting a tenant that domains still map to is refused, naming every one of them, and
    /// changes nothing: a deleted tenant's domain would otherwise route to a key that is
    /// gone. Removing a domain is an act of its own.
    #[tokio::test]
    async fn deleting_a_tenant_with_mapped_domains_is_a_conflict_naming_them() {
        let state = state_with_mapped_domains();
        let refused = refusal(delete_tenant(&state, "acme", false).await);
        assert_eq!(refused.code, "CONFLICT", "{refused}");
        assert!(
            refused.error.contains("a.acme.com, b.acme.com, c.acme.com, d.acme.com"),
            "every domain, sorted: {refused}"
        );
        assert!(!refused.error.contains("globex.com"), "{refused}");
        assert!(state.tenant_registry().unwrap().executor_for_admin("acme").is_ok());
        assert_eq!(state.domain_registry().lookup("a.acme.com"), Some("acme".to_string()));
    }

    /// The refusal comes before `?purge=true` is considered, so a conflict never follows a
    /// dropped schema.
    #[tokio::test]
    async fn a_purge_of_a_tenant_with_mapped_domains_is_the_same_conflict() {
        let state = state_with_mapped_domains();
        let refused = refusal(delete_tenant(&state, "acme", true).await);
        assert_eq!(refused.code, "CONFLICT", "{refused}");
        assert!(state.tenant_registry().unwrap().executor_for_admin("acme").is_ok());
    }

    #[tokio::test]
    async fn once_its_domains_are_removed_the_tenant_deletes() {
        let state = state_with_mapped_domains();
        for domain in ["a.acme.com", "b.acme.com", "c.acme.com", "d.acme.com"] {
            assert!(state.domain_registry().remove(domain));
        }
        assert!(delete_tenant(&state, "acme", false).await.is_ok());
        assert!(state.tenant_registry().unwrap().executor_for_admin("acme").is_err());
        assert_eq!(state.domain_registry().lookup("globex.com"), Some("globex".to_string()));
    }

    /// A key that is not registered stays a 404, domains or not.
    #[tokio::test]
    async fn deleting_an_unregistered_tenant_is_still_not_found() {
        let state = state_with_mapped_domains();
        state.domain_registry().register("orphan.com", "gone");
        let refused = refusal(delete_tenant(&state, "gone", false).await);
        assert_eq!(refused.code, "NOT_FOUND", "{refused}");
    }

    mod held {
        use axum::extract::{Path, Query, State};

        use super::{super::super::tenant_admin as admin, *};
        use crate::{extractors::OptionalSecurityContext, tenancy::registry::HoldReason};

        /// `acme` held with its schema named, `globex` served.
        fn state() -> AppState {
            let state = make_multitenant_state();
            let registry = state.tenant_registry().unwrap();
            let executor =
                Arc::new(Executor::read_only(CompiledSchema::default(), Arc::new(StubAdapter)));
            registry.upsert("globex", executor);
            assert!(registry.hold(
                "acme",
                HoldReason::Unreachable("connection refused".to_string()),
                Some("tenant_acme".to_string()),
                false,
            ));
            state
        }

        fn held(state: &AppState) -> bool {
            state.tenant_registry().unwrap().held("acme").is_some()
        }

        #[tokio::test]
        async fn deleting_a_held_tenant_removes_it_and_reports_its_schema() {
            let state = state();
            let answer = answer(delete_tenant(&state, "acme", false).await);
            assert_eq!(answer.status, "removed_schema_retained");
            assert_eq!(answer.schema_retained.as_deref(), Some("tenant_acme"));
            assert!(!held(&state));
        }

        #[tokio::test]
        async fn deleting_a_held_tenant_without_a_schema_answers_removed() {
            let state = make_multitenant_state();
            let registry = state.tenant_registry().unwrap();
            assert!(registry.hold("acme", HoldReason::Refused("x".to_string()), None, false));
            let answer = answer(delete_tenant(&state, "acme", false).await);
            assert_eq!(answer.status, "removed");
            assert_eq!(answer.schema_retained, None);
        }

        /// Its database cannot be reached, so its schema cannot be dropped: refused, and the
        /// hold is kept.
        #[tokio::test]
        async fn purging_a_held_tenant_is_a_conflict() {
            let state = state();
            let refused = refusal(delete_tenant(&state, "acme", true).await);
            assert_eq!(refused.code, "CONFLICT", "{refused}");
            assert!(held(&state));
        }

        #[tokio::test]
        async fn deleting_a_held_tenant_that_domains_map_to_is_a_conflict() {
            let state = state();
            state.domain_registry().register("acme.com", "acme");
            let refused = refusal(delete_tenant(&state, "acme", false).await);
            assert_eq!(refused.code, "CONFLICT", "{refused}");
            assert!(refused.error.contains("acme.com"), "{refused}");
            assert!(held(&state));
        }

        #[tokio::test]
        async fn suspending_or_resuming_a_held_tenant_is_a_conflict() {
            let state = state();
            let suspend = admin::suspend_tenant_handler(
                State(state.clone()),
                Path("acme".to_string()),
                OptionalSecurityContext(None),
            )
            .await;
            assert_eq!(refusal(suspend).code, "CONFLICT");
            let resume = admin::resume_tenant_handler(
                State(state.clone()),
                Path("acme".to_string()),
                OptionalSecurityContext(None),
            )
            .await;
            assert_eq!(refusal(resume).code, "CONFLICT");
            assert!(held(&state));
        }

        #[tokio::test]
        async fn a_held_tenant_reads_as_held_with_its_reason() {
            let state = state();
            let answer = answer(
                admin::get_tenant_handler(State(state.clone()), Path("acme".to_string())).await,
            );
            assert_eq!(answer.status, "held");
            let hold = answer.held.as_ref().unwrap();
            assert_eq!(hold.reason, "connection refused");
            assert!(hold.retried);
            assert!(hold.since_unix_secs > 0);
        }

        #[tokio::test]
        async fn a_served_tenant_reads_with_no_hold() {
            let state = state();
            let answer = answer(
                admin::get_tenant_handler(State(state.clone()), Path("globex".to_string())).await,
            );
            assert_eq!(answer.status, "active");
            assert!(answer.held.is_none());
        }

        #[tokio::test]
        async fn the_list_names_held_tenants_too() {
            let state = state();
            let answer = answer(admin::list_tenants_handler(State(state.clone())).await);
            let mut tenants = answer.tenants.clone();
            tenants.sort();
            assert_eq!(tenants, ["acme", "globex"]);
            assert_eq!(answer.count, 2);
            // Each held tenant comes with its hold, as its own route reports it.
            let list = serde_json::to_value(&answer.0).unwrap();
            assert_eq!(list["held"][0]["key"], "acme", "{list}");
            assert_eq!(list["held"][0]["reason"], "connection refused", "{list}");
            assert_eq!(list["held"][0]["retried"], true, "{list}");
            assert!(list["held"][0]["since_unix_secs"].as_u64().is_some_and(|s| s > 0), "{list}");
            assert_eq!(list["held"].as_array().map(Vec::len), Some(1), "{list}");
        }

        #[tokio::test]
        async fn a_held_tenant_is_unhealthy_naming_the_hold() {
            let state = state();
            let refused = refusal(
                admin::tenant_health_handler(State(state.clone()), Path("acme".to_string())).await,
            );
            assert_eq!(refused.code, "SERVICE_UNAVAILABLE", "{refused}");
            assert!(refused.error.contains("held"), "{refused}");
        }

        /// The body `GET /health` answers for `state`, with its status code.
        async fn health(state: AppState) -> (axum::http::StatusCode, serde_json::Value) {
            use axum::response::IntoResponse;
            let response =
                crate::routes::health::health_handler(State(state)).await.into_response();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
            (status, serde_json::from_slice(&body).unwrap())
        }

        /// `/health` answers without a token, so it counts held tenants and names none.
        #[tokio::test]
        async fn a_held_tenant_degrades_health_which_only_counts_it() {
            let (code, body) = health(state()).await;
            assert_eq!(code, axum::http::StatusCode::OK, "{body}");
            assert_eq!(body["status"], "degraded", "{body}");
            assert_eq!(body["tenants"]["held"], 1, "{body}");
            let text = body.to_string();
            assert!(!text.contains("acme") && !text.contains("connection refused"), "{text}");
        }

        #[tokio::test]
        async fn with_nothing_held_health_counts_none() {
            let (_, body) = health(make_multitenant_state()).await;
            assert_eq!(body["status"], "healthy", "{body}");
            assert_eq!(body["tenants"]["held"], 0, "{body}");
        }

        #[tokio::test]
        async fn without_the_tenancy_runtime_health_has_no_tenants() {
            let (_, body) = health(make_single_tenant_state()).await;
            assert!(body.get("tenants").is_none(), "{body}");
        }

        #[tokio::test]
        async fn a_held_tenants_events_can_be_read() {
            let state = state()
                .with_tenant_audit_log(Arc::new(crate::tenancy::audit::InMemoryAuditLog::new()));
            let query = serde_json::from_value(serde_json::json!({})).unwrap();
            let answer = answer(
                admin::tenant_events_handler(
                    State(state.clone()),
                    Path("acme".to_string()),
                    Query(query),
                )
                .await,
            );
            assert_eq!(answer.key, "acme");
        }
    }

    /// With a tenant store, a lifecycle change is written with its event before it is served,
    /// and a write that fails changes nothing.
    mod store {
        use std::sync::Mutex;

        use axum::extract::{Path, State};

        use super::{super::super::tenant_admin as admin, *};
        use crate::{
            extractors::OptionalSecurityContext,
            tenancy::{
                audit::{AuditActor, InMemoryAuditLog, TenantAuditLog},
                registry::{HoldReason, TenantStatus},
                store::{
                    ApplyError, StoredKey, StoredTenant, TenantChange, TenantRecord, TenantStore,
                },
            },
        };

        type Write = (String, TenantChange, Option<String>, Option<serde_json::Value>);

        /// What a test store holds, as the registry's tables would: each committed change
        /// folds into it.
        #[derive(Default)]
        struct Model {
            /// Each stored tenant: suspended, purging, its registration when it was written.
            tenants:   std::collections::BTreeMap<String, (bool, bool, Option<TenantRecord>)>,
            /// Each stored domain and its tenant.
            domains:   std::collections::BTreeMap<String, String>,
            /// The ids of the changes that committed.
            committed: Vec<uuid::Uuid>,
        }

        impl Model {
            /// `active` and `suspended` stored, with no registration of theirs written.
            fn seeded(active: &[&str], suspended: &[&str]) -> Self {
                let mut model = Self::default();
                for key in active {
                    model.tenants.insert((*key).to_string(), (false, false, None));
                }
                for key in suspended {
                    model.tenants.insert((*key).to_string(), (true, false, None));
                }
                model
            }

            fn commit(&mut self, key: &str, change: &TenantChange, change_id: uuid::Uuid) {
                let key = key.to_string();
                match change {
                    TenantChange::Created(record) | TenantChange::ConfigChanged(record) => {
                        let entry = self.tenants.entry(key).or_insert((false, false, None));
                        entry.2 = Some((**record).clone());
                    },
                    TenantChange::Suspended | TenantChange::Resumed => {
                        if let Some(entry) = self.tenants.get_mut(&key) {
                            entry.0 = matches!(change, TenantChange::Suspended);
                        }
                    },
                    TenantChange::PurgeStarted => {
                        if let Some(entry) = self.tenants.get_mut(&key) {
                            entry.1 = true;
                        }
                    },
                    TenantChange::Removed => {
                        self.tenants.remove(&key);
                    },
                    TenantChange::DomainMapped(domain) => {
                        self.domains.insert(domain.clone(), key);
                    },
                    TenantChange::DomainUnmapped(domain) => {
                        self.domains.remove(domain);
                    },
                }
                self.committed.push(change_id);
            }

            fn stored(&self, key: &str) -> StoredKey {
                StoredKey {
                    tenant:  self.tenants.get(key).map(|(suspended, purging, record)| {
                        StoredTenant {
                            key:       key.to_string(),
                            record:    record
                                .clone()
                                .ok_or_else(|| "seeded with no registration".to_string()),
                            suspended: *suspended,
                            purging:   *purging,
                        }
                    }),
                    domains: self
                        .domains
                        .iter()
                        .filter(|(_, k)| *k == key)
                        .map(|(d, _)| d.clone())
                        .collect(),
                }
            }
        }

        /// Records every write over a [`Model`], or refuses every one. `lose_next` commits
        /// the next write and answers it as unanswered; `committed_fails` and `stored_fails`
        /// make those reads fail.
        #[derive(Default)]
        struct Store {
            refuse:          bool,
            lose_next:       std::sync::atomic::AtomicBool,
            committed_fails: std::sync::atomic::AtomicBool,
            stored_fails:    std::sync::atomic::AtomicBool,
            writes:          Mutex<Vec<Write>>,
            model:           Mutex<Model>,
        }

        /// A read the test made fail.
        fn unreadable() -> fraiseql_error::FraiseQLError {
            fraiseql_error::FraiseQLError::database("connection reset while reading")
        }

        #[async_trait]
        impl TenantStore for Store {
            async fn apply(
                &self,
                key: &str,
                change: TenantChange,
                change_id: uuid::Uuid,
                actor: &AuditActor,
                payload: Option<serde_json::Value>,
            ) -> Result<(), ApplyError> {
                if self.refuse {
                    return Err(ApplyError::NotCommitted(fraiseql_error::FraiseQLError::database(
                        "could not connect: password=hunter2",
                    )));
                }
                self.model.lock().unwrap().commit(key, &change, change_id);
                self.writes.lock().unwrap().push((
                    key.to_string(),
                    change,
                    actor.id.clone(),
                    payload,
                ));
                if self.lose_next.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    return Err(ApplyError::Unknown(fraiseql_error::FraiseQLError::database(
                        "connection reset while committing",
                    )));
                }
                Ok(())
            }

            async fn committed(&self, _key: &str, change_id: uuid::Uuid) -> FraiseQLResult<bool> {
                if self.committed_fails.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(unreadable());
                }
                Ok(self.model.lock().unwrap().committed.contains(&change_id))
            }

            async fn stored(&self, key: &str) -> FraiseQLResult<StoredKey> {
                if self.stored_fails.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(unreadable());
                }
                Ok(self.model.lock().unwrap().stored(key))
            }
        }

        struct Rig {
            state:  AppState,
            store:  Arc<Store>,
            events: Arc<InMemoryAuditLog>,
        }

        impl Rig {
            /// `acme` served, `globex` held, `initech` served and suspended.
            fn new(refuse: bool) -> Self {
                let store = Arc::new(Store {
                    refuse,
                    model: Mutex::new(Model::seeded(&["acme", "globex"], &["initech"])),
                    ..Store::default()
                });
                let events = Arc::new(InMemoryAuditLog::new());
                let state = make_multitenant_state()
                    .with_tenant_store(store.clone())
                    .with_tenant_audit_log(events.clone());
                let registry = state.tenant_registry().unwrap();
                for key in ["acme", "initech"] {
                    let executor = Arc::new(Executor::read_only(
                        CompiledSchema::default(),
                        Arc::new(StubAdapter),
                    ));
                    registry.upsert(key, executor);
                }
                registry.suspend("initech").unwrap();
                assert!(registry.hold(
                    "globex",
                    HoldReason::Unreachable("connection refused".to_string()),
                    None,
                    false
                ));
                Self {
                    state,
                    store,
                    events,
                }
            }

            fn writes(&self) -> Vec<Write> {
                self.store.writes.lock().unwrap().clone()
            }

            fn status(&self, key: &str) -> Option<TenantStatus> {
                self.state.tenant_registry().unwrap().tenant_status(key).ok()
            }

            async fn suspend(&self, key: &str) -> Result<(), super::super::super::types::ApiError> {
                admin::suspend_tenant_handler(
                    State(self.state.clone()),
                    Path(key.to_string()),
                    OptionalSecurityContext(None),
                )
                .await
                .map(drop)
            }

            async fn resume(&self, key: &str) -> Result<(), super::super::super::types::ApiError> {
                admin::resume_tenant_handler(
                    State(self.state.clone()),
                    Path(key.to_string()),
                    OptionalSecurityContext(None),
                )
                .await
                .map(drop)
            }

            async fn map(
                &self,
                domain: &str,
                key: &str,
            ) -> Result<(), super::super::super::types::ApiError> {
                Self::map_on(&self.state, domain, key).await
            }

            /// Map `domain` to `key` on `state`, as `PUT /domains/{domain}` does.
            async fn map_on(
                state: &AppState,
                domain: &str,
                key: &str,
            ) -> Result<(), super::super::super::types::ApiError> {
                let body =
                    serde_json::from_value(serde_json::json!({ "tenant_key": key })).unwrap();
                admin::upsert_domain_handler(
                    State(state.clone()),
                    Path(domain.to_string()),
                    OptionalSecurityContext(None),
                    axum::Json(body),
                )
                .await
                .map(drop)
            }

            async fn unmap(
                &self,
                domain: &str,
            ) -> Result<(), super::super::super::types::ApiError> {
                admin::delete_domain_handler(
                    State(self.state.clone()),
                    Path(domain.to_string()),
                    OptionalSecurityContext(None),
                )
                .await
                .map(drop)
            }

            fn route(&self, domain: &str) -> Option<String> {
                self.state.domain_registry().lookup(domain)
            }

            /// The events the separate audit log holds for `key`.
            async fn logged(&self, key: &str) -> usize {
                self.events.events_for(key, 100, 0).await.unwrap().len()
            }
        }

        /// A store that cannot be written answers 503 and says nothing of why: the reason
        /// is the control database's, and goes to the log.
        fn unwritten(refused: &super::super::super::types::ApiError) {
            assert_eq!(refused.code, "SERVICE_UNAVAILABLE", "{refused}");
            assert!(!refused.error.contains("hunter2"), "{refused}");
        }

        #[tokio::test]
        async fn a_suspension_is_written_with_its_event_and_logged_once() {
            let rig = Rig::new(false);
            answer(rig.suspend("acme").await);
            assert_eq!(
                rig.writes(),
                vec![(
                    "acme".to_string(),
                    TenantChange::Suspended,
                    Some("admin_token".to_string()),
                    None
                )]
            );
            assert_eq!(rig.status("acme"), Some(TenantStatus::Suspended));
            assert_eq!(rig.logged("acme").await, 0, "the store records the event");
        }

        /// The settling task reads the store while a tenant is unsettled, refusing it meanwhile,
        /// and returns once none is.
        #[tokio::test]
        async fn the_settling_task_ends_once_the_tenant_settles() {
            use std::sync::atomic::Ordering;

            let rig = Rig::new(false);
            let registry = rig.state.tenant_registry().unwrap().clone();
            rig.store.stored_fails.store(true, Ordering::SeqCst);
            registry.unsettle("acme");
            let state = rig.state.clone();
            let mut settling = tokio::spawn(async move {
                super::super::super::tenant_reload::settle_while_unsettled(
                    &state,
                    std::time::Duration::from_millis(10),
                )
                .await;
            });
            let early =
                tokio::time::timeout(std::time::Duration::from_millis(100), &mut settling).await;
            assert!(early.is_err(), "it ended while the tenant was unsettled");
            assert!(registry.executor_for(Some("acme")).is_err(), "an unsettled tenant is served");

            rig.store.stored_fails.store(false, Ordering::SeqCst);
            let ended = tokio::time::timeout(std::time::Duration::from_secs(2), settling).await;
            assert!(ended.is_ok(), "it still runs once the tenant settled");
            assert!(!registry.is_unsettled("acme"));
            // The settled tenant is served as the store holds it: this store holds `acme` with
            // no registration, so it is rebuilt from none and held with the store's reason.
            let held = registry.held("acme").expect("served as stored: held");
            assert!(
                matches!(&held.reason, HoldReason::Refused(r) if r == "seeded with no registration"),
                "{:?}",
                held.reason
            );
        }

        #[tokio::test]
        async fn a_suspension_the_store_refuses_changes_nothing() {
            let rig = Rig::new(true);
            unwritten(&refusal(rig.suspend("acme").await));
            assert_eq!(rig.status("acme"), Some(TenantStatus::Active));
        }

        /// A write the store refused stored nothing: a store that then cannot be read leaves
        /// the tenant served as it was, not refused as one whose change may have been stored.
        #[tokio::test]
        async fn a_refused_write_over_an_unreadable_store_keeps_the_tenant_served() {
            use std::sync::atomic::Ordering;

            let rig = Rig::new(true);
            rig.store.stored_fails.store(true, Ordering::SeqCst);
            unwritten(&refusal(rig.suspend("acme").await));
            let registry = rig.state.tenant_registry().unwrap();
            assert!(!registry.is_unsettled("acme"));
            assert!(registry.executor_for(Some("acme")).is_ok(), "a refused write unserved it");
        }

        /// Each change to a tenant an earlier change left unsettled reads the store first, and
        /// is refused, writing nothing, while it cannot be read.
        #[tokio::test]
        async fn every_change_to_an_unsettled_tenant_reads_the_store_first() {
            use std::sync::atomic::Ordering;

            let not_known = |answer: Result<(), super::super::super::types::ApiError>| {
                let refused = refusal(answer);
                assert_eq!(refused.code, "SERVICE_UNAVAILABLE", "{refused}");
                assert!(
                    refused.error.contains("an earlier change's outcome is not known"),
                    "{refused}"
                );
            };
            let unsettled = |key: &str| {
                let rig = Rig::new(false);
                rig.store.stored_fails.store(true, Ordering::SeqCst);
                rig.state.tenant_registry().unwrap().unsettle(key);
                rig
            };

            let rig = unsettled("acme");
            not_known(rig.suspend("acme").await);
            assert!(rig.writes().is_empty(), "suspend: {:?}", rig.writes());

            let rig = unsettled("initech");
            not_known(rig.resume("initech").await);
            assert!(rig.writes().is_empty(), "resume: {:?}", rig.writes());

            let rig = unsettled("acme");
            let query = serde_json::from_value(serde_json::json!({})).unwrap();
            not_known(
                admin::delete_tenant_handler(
                    State(rig.state.clone()),
                    Path("acme".to_string()),
                    axum::extract::Query(query),
                    OptionalSecurityContext(None),
                )
                .await
                .map(drop),
            );
            assert!(rig.writes().is_empty(), "delete: {:?}", rig.writes());

            let rig = unsettled("acme");
            not_known(rig.map("acme.com", "acme").await);
            assert!(rig.writes().is_empty(), "map: {:?}", rig.writes());
        }

        /// Two domain moves that cross, `a.example` from acme to hooli and `h.example` from
        /// hooli to acme, take their tenants' locks in one order and both finish.
        #[tokio::test]
        async fn two_domain_moves_that_cross_both_finish() {
            let rig = Rig::new(false);
            rig.store
                .model
                .lock()
                .unwrap()
                .tenants
                .insert("hooli".to_string(), (false, false, None));
            rig.state.tenant_registry().unwrap().upsert(
                "hooli",
                Arc::new(Executor::read_only(CompiledSchema::default(), Arc::new(StubAdapter))),
            );
            for (domain, key) in [("a.example", "acme"), ("h.example", "hooli")] {
                rig.store
                    .model
                    .lock()
                    .unwrap()
                    .domains
                    .insert(domain.to_string(), key.to_string());
                rig.state.domain_registry().register(domain, key);
            }
            // Held here, so each move waits for acme with whatever it took before it. Each
            // move is spawned once the one before it waits on acme: the map, this test and
            // each waiting move hold acme's lock.
            let locks = rig.state.tenant_key_locks.clone();
            let waiting = |holders: usize| {
                let locks = locks.clone();
                async move {
                    tokio::time::timeout(std::time::Duration::from_secs(2), async {
                        while locks.holders("acme") != holders {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .expect("a move never waited on acme's lock");
                }
            };
            let acme = rig.state.tenant_key_locks.lock("acme").await;
            let state = rig.state.clone();
            let first =
                tokio::spawn(async move { Rig::map_on(&state, "a.example", "hooli").await });
            waiting(3).await;
            let state = rig.state.clone();
            let second =
                tokio::spawn(async move { Rig::map_on(&state, "h.example", "acme").await });
            waiting(4).await;
            drop(acme);
            let both = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                (first.await.unwrap(), second.await.unwrap())
            })
            .await
            .expect("the two moves wait on each other's tenant lock");
            answer(both.0);
            answer(both.1);
            assert_eq!(rig.route("a.example").as_deref(), Some("hooli"));
            assert_eq!(rig.route("h.example").as_deref(), Some("acme"));
        }

        #[tokio::test]
        async fn a_resumption_is_written_with_its_event() {
            let rig = Rig::new(false);
            answer(rig.resume("initech").await);
            let writes = rig.writes();
            assert_eq!(writes.len(), 1, "{writes:?}");
            assert_eq!((writes[0].0.as_str(), &writes[0].1), ("initech", &TenantChange::Resumed));
            assert_eq!(rig.status("initech"), Some(TenantStatus::Active));
        }

        #[tokio::test]
        async fn a_resumption_the_store_refuses_changes_nothing() {
            let rig = Rig::new(true);
            unwritten(&refusal(rig.resume("initech").await));
            assert_eq!(rig.status("initech"), Some(TenantStatus::Suspended));
        }

        #[tokio::test]
        async fn a_deletion_is_written_with_its_payload() {
            let rig = Rig::new(false);
            let _ = answer(delete_tenant(&rig.state, "acme", false).await);
            let writes = rig.writes();
            assert_eq!(writes.len(), 1, "{writes:?}");
            assert_eq!((writes[0].0.as_str(), &writes[0].1), ("acme", &TenantChange::Removed));
            assert_eq!(writes[0].3.as_ref().unwrap()["purged"], false);
            assert_eq!(rig.status("acme"), None);
            assert_eq!(rig.logged("acme").await, 0, "the store records the event");
        }

        #[tokio::test]
        async fn a_deletion_the_store_refuses_changes_nothing() {
            let rig = Rig::new(true);
            unwritten(&refusal(delete_tenant(&rig.state, "acme", false).await));
            assert_eq!(rig.status("acme"), Some(TenantStatus::Active));
        }

        #[tokio::test]
        async fn a_held_tenants_deletion_is_written_too() {
            let rig = Rig::new(false);
            let _ = answer(delete_tenant(&rig.state, "globex", false).await);
            let writes = rig.writes();
            assert_eq!(writes.len(), 1, "{writes:?}");
            assert_eq!((writes[0].0.as_str(), &writes[0].1), ("globex", &TenantChange::Removed));
            assert_eq!(writes[0].3.as_ref().unwrap()["held"], true);
            assert_eq!(rig.status("globex"), None);
        }

        #[tokio::test]
        async fn a_held_tenants_deletion_the_store_refuses_changes_nothing() {
            let rig = Rig::new(true);
            unwritten(&refusal(delete_tenant(&rig.state, "globex", false).await));
            assert_eq!(rig.status("globex"), Some(TenantStatus::Held));
        }

        #[tokio::test]
        async fn a_mapped_domain_is_written_with_its_event() {
            let rig = Rig::new(false);
            answer(rig.map("acme.com", "acme").await);
            assert_eq!(
                rig.writes(),
                vec![(
                    "acme".to_string(),
                    TenantChange::DomainMapped("acme.com".to_string()),
                    Some("admin_token".to_string()),
                    None
                )]
            );
            assert_eq!(rig.route("acme.com").as_deref(), Some("acme"));
            assert_eq!(rig.logged("acme").await, 0, "the store records the event");
        }

        /// A domain is written as a request's `Host` is compared, so the row a mapping
        /// writes is the row a removal under another spelling deletes.
        #[tokio::test]
        async fn a_domain_is_written_as_host_is_compared_whatever_its_spelling() {
            let rig = Rig::new(false);
            answer(rig.map("Acme.COM.:8443", "acme").await);
            answer(rig.unmap("ACME.com:443").await);
            let changes: Vec<TenantChange> = rig.writes().into_iter().map(|w| w.1).collect();
            assert_eq!(
                changes,
                [
                    TenantChange::DomainMapped("acme.com".to_string()),
                    TenantChange::DomainUnmapped("acme.com".to_string()),
                ]
            );
            assert_eq!(rig.route("acme.com"), None);
        }

        #[tokio::test]
        async fn a_mapping_the_store_refuses_maps_nothing() {
            let rig = Rig::new(true);
            unwritten(&refusal(rig.map("acme.com", "acme").await));
            assert_eq!(rig.route("acme.com"), None);
        }

        /// The event goes to the tenant the domain mapped to.
        #[tokio::test]
        async fn an_unmapped_domain_is_written_against_its_tenant() {
            let rig = Rig::new(false);
            rig.state.domain_registry().register("acme.com", "acme");
            answer(rig.unmap("acme.com").await);
            let writes = rig.writes();
            assert_eq!(writes.len(), 1, "{writes:?}");
            assert_eq!(
                (writes[0].0.as_str(), &writes[0].1),
                ("acme", &TenantChange::DomainUnmapped("acme.com".to_string()))
            );
            assert_eq!(rig.route("acme.com"), None);
        }

        #[tokio::test]
        async fn an_unmapping_the_store_refuses_keeps_the_route() {
            let rig = Rig::new(true);
            rig.store
                .model
                .lock()
                .unwrap()
                .domains
                .insert("acme.com".to_string(), "acme".to_string());
            rig.state.domain_registry().register("acme.com", "acme");
            unwritten(&refusal(rig.unmap("acme.com").await));
            assert_eq!(rig.route("acme.com").as_deref(), Some("acme"));
        }

        /// Without a store, a domain change is recorded in the audit log, like the
        /// tenant's other changes.
        #[tokio::test]
        async fn without_a_store_domain_changes_are_logged() {
            let events = Arc::new(InMemoryAuditLog::new());
            let state = make_multitenant_state().with_tenant_audit_log(events.clone());
            let executor =
                Arc::new(Executor::read_only(CompiledSchema::default(), Arc::new(StubAdapter)));
            state.tenant_registry().unwrap().upsert("acme", executor);
            let body = serde_json::from_value(serde_json::json!({ "tenant_key": "acme" })).unwrap();
            let _ = answer(
                admin::upsert_domain_handler(
                    State(state.clone()),
                    Path("acme.com".to_string()),
                    OptionalSecurityContext(None),
                    axum::Json(body),
                )
                .await,
            );
            let _ = answer(
                admin::delete_domain_handler(
                    State(state.clone()),
                    Path("acme.com".to_string()),
                    OptionalSecurityContext(None),
                )
                .await,
            );
            let kinds: Vec<_> = events
                .events_for("acme", 100, 0)
                .await
                .unwrap()
                .into_iter()
                .map(|event| event.event.as_str())
                .collect();
            assert_eq!(kinds, ["domain_unmapped", "domain_mapped"], "newest first");
        }

        /// A request refused for its own reasons writes nothing.
        #[tokio::test]
        async fn a_refused_request_writes_nothing() {
            let rig = Rig::new(false);
            rig.state.domain_registry().register("acme.com", "acme");
            assert_eq!(refusal(delete_tenant(&rig.state, "acme", false).await).code, "CONFLICT");
            assert_eq!(refusal(delete_tenant(&rig.state, "gone", false).await).code, "NOT_FOUND");
            assert_eq!(refusal(rig.suspend("globex").await).code, "CONFLICT");
            assert_eq!(refusal(rig.suspend("gone").await).code, "NOT_FOUND");
            assert_eq!(refusal(rig.resume("gone").await).code, "NOT_FOUND");
            assert_eq!(refusal(rig.map("acme.com", "gone").await).code, "NOT_FOUND");
            assert_eq!(refusal(rig.unmap("nowhere.com").await).code, "NOT_FOUND");
            // What is not a host name maps nothing, so there is nothing to remove.
            assert_eq!(refusal(rig.unmap("acme.com:x:y").await).code, "NOT_FOUND");
            assert!(rig.writes().is_empty(), "{:?}", rig.writes());
        }

        /// Without a store, the separate audit log keeps recording, as before.
        #[tokio::test]
        async fn without_a_store_the_audit_log_records() {
            let events = Arc::new(InMemoryAuditLog::new());
            let state = make_multitenant_state().with_tenant_audit_log(events.clone());
            let executor =
                Arc::new(Executor::read_only(CompiledSchema::default(), Arc::new(StubAdapter)));
            state.tenant_registry().unwrap().upsert("acme", executor);
            let _ = answer(
                admin::suspend_tenant_handler(
                    State(state.clone()),
                    Path("acme".to_string()),
                    OptionalSecurityContext(None),
                )
                .await,
            );
            assert_eq!(events.events_for("acme", 100, 0).await.unwrap().len(), 1);
        }

        /// `PUT /api/v1/admin/tenants/{key}`: with a store, a registration names its
        /// credentials by `connection_ref`, resolved before any pool is built and stored as
        /// references; without one, it sends `connection`, as before.
        #[cfg(feature = "secrets")]
        mod register {
            #![allow(clippy::panic)] // Reason: test code

            use fraiseql_error::FraiseQLError;

            use super::*;
            use crate::{
                routes::api::types::ApiError,
                secrets_manager::{Secret, SecretsBackend, SecretsError, SecretsManager},
                tenancy::{
                    credentials::TenantSecretResolver, pool_factory::TenantPoolConfig,
                    secret_ref::SecretRefScope, store::TenantRecord,
                },
            };

            const PRIMARY: &str = "postgres://hooli:hunter2@db.internal/hooli";
            const REPLICA: &str = "postgres://hooli:hunter2@replica0.internal/hooli";

            /// A path-style backend holding hooli's, acme's and globex's primaries and
            /// hooli's replica 0, under `fraiseql/tenants`.
            struct Vault;

            #[async_trait]
            impl SecretsBackend for Vault {
                fn name(&self) -> &'static str {
                    "vault"
                }

                async fn health_check(&self) -> Result<(), SecretsError> {
                    Ok(())
                }

                async fn get_secret(&self, name: &str) -> Result<Secret, SecretsError> {
                    match name {
                        "fraiseql/tenants/hooli/primary" => Ok(Secret::new(PRIMARY.to_string())),
                        "fraiseql/tenants/hooli/replica/0" => Ok(Secret::new(REPLICA.to_string())),
                        "fraiseql/tenants/acme/primary" | "fraiseql/tenants/globex/primary" => {
                            Ok(Secret::new(format!("postgres://x:hunter2@db.internal/{name}")))
                        },
                        _ => Err(SecretsError::NotFound(name.to_string())),
                    }
                }

                async fn get_secret_with_expiry(
                    &self,
                    name: &str,
                ) -> Result<(Secret, fraiseql_time::Timestamp), SecretsError> {
                    Ok((self.get_secret(name).await?, fraiseql_time::Timestamp::now()))
                }

                async fn rotate_secret(&self, name: &str) -> Result<Secret, SecretsError> {
                    self.get_secret(name).await
                }
            }

            /// What the factory was asked to build, and how it fails when it does.
            #[derive(Default)]
            struct Factory {
                pools: Mutex<Vec<TenantPoolConfig>>,
                /// `(connection, message)`: a pool error when `connection`, else a
                /// validation error.
                fail:  Mutex<Option<(bool, String)>>,
            }

            impl Factory {
                fn install(self: &Arc<Self>, state: AppState) -> AppState {
                    let factory = self.clone();
                    state.with_tenant_executor_factory(Arc::new(move |_, _, pool, _| {
                        factory.pools.lock().unwrap().push(pool);
                        let fail = factory.fail.lock().unwrap().clone();
                        Box::pin(async move {
                            match fail {
                                Some((true, message)) => {
                                    Err(FraiseQLError::ConnectionPool { message })
                                },
                                Some((false, message)) => Err(FraiseQLError::validation(message)),
                                None => Ok(Arc::new(Executor::read_only(
                                    CompiledSchema::default(),
                                    Arc::new(StubAdapter),
                                ))),
                            }
                        })
                    }))
                }

                fn built(&self) -> Vec<TenantPoolConfig> {
                    self.pools.lock().unwrap().clone()
                }
            }

            fn resolver() -> Arc<TenantSecretResolver> {
                Arc::new(
                    TenantSecretResolver::new(
                        SecretRefScope::new("fraiseql/tenants").unwrap(),
                        Arc::new(SecretsManager::new(Arc::new(Vault))),
                    )
                    .unwrap(),
                )
            }

            /// The store rig, registering through `factory` and resolving through `Vault`.
            fn stored(refuse: bool) -> (Rig, Arc<Factory>) {
                let rig = Rig::new(refuse);
                let factory = Arc::new(Factory::default());
                let state = factory.install(rig.state.clone()).with_tenant_secrets(resolver());
                (Rig { state, ..rig }, factory)
            }

            fn schema() -> serde_json::Value {
                serde_json::to_value(CompiledSchema::default()).unwrap()
            }

            fn by_ref(key: &str) -> serde_json::Value {
                serde_json::json!({
                    "schema": schema(),
                    "connection_ref": { "secret_ref": format!("fraiseql/tenants/{key}/primary") },
                })
            }

            /// A registration that committed with its answer lost, over a store that could not
            /// then be read: the registration sent again is made, without a restart.
            #[tokio::test]
            async fn a_registration_of_unknown_outcome_is_made_when_sent_again() {
                use std::sync::atomic::Ordering;

                let (rig, _factory) = stored(false);
                rig.store.lose_next.store(true, Ordering::SeqCst);
                rig.store.committed_fails.store(true, Ordering::SeqCst);
                rig.store.stored_fails.store(true, Ordering::SeqCst);
                let first = put(&rig.state, "hooli", by_ref("hooli")).await.unwrap_err();
                assert_eq!(first.code, "CHANGE_OUTCOME_UNKNOWN", "{first}");

                rig.store.committed_fails.store(false, Ordering::SeqCst);
                rig.store.stored_fails.store(false, Ordering::SeqCst);
                let again = put(&rig.state, "hooli", by_ref("hooli")).await;
                assert_eq!(again.unwrap(), "updated", "the stored registration is replaced");
                assert_eq!(rig.status("hooli"), Some(TenantStatus::Active));
            }

            /// A tenant stored active with a registration is refused while unsettled, and
            /// served again, rebuilt from that registration, once the settling task reads it.
            #[tokio::test]
            async fn an_unsettled_tenant_stored_active_is_served_once_it_settles() {
                use std::sync::atomic::Ordering;

                let (rig, factory) = stored(false);
                assert_eq!(put(&rig.state, "hooli", by_ref("hooli")).await.unwrap(), "created");
                let registry = rig.state.tenant_registry().unwrap().clone();
                let opened = factory.built().len();
                rig.store.stored_fails.store(true, Ordering::SeqCst);
                registry.unsettle("hooli");
                let state = rig.state.clone();
                let settling = tokio::spawn(async move {
                    crate::routes::api::tenant_reload::settle_while_unsettled(
                        &state,
                        std::time::Duration::from_millis(10),
                    )
                    .await;
                });
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                assert!(
                    registry.executor_for(Some("hooli")).is_err(),
                    "an unsettled tenant is served"
                );

                rig.store.stored_fails.store(false, Ordering::SeqCst);
                let ended = tokio::time::timeout(std::time::Duration::from_secs(2), settling).await;
                assert!(ended.is_ok(), "it still runs once the tenant settled");
                assert!(!registry.is_unsettled("hooli"));
                assert!(
                    registry.executor_for(Some("hooli")).is_ok(),
                    "the settled tenant is refused"
                );
                assert_eq!(rig.status("hooli"), Some(TenantStatus::Active));
                assert_eq!(factory.built().len(), opened + 1, "rebuilt from its registration");
            }

            async fn put(
                state: &AppState,
                key: &str,
                body: serde_json::Value,
            ) -> Result<&'static str, ApiError> {
                let body = serde_json::from_value(body).unwrap();
                admin::upsert_tenant_handler(
                    State(state.clone()),
                    Path(key.to_string()),
                    OptionalSecurityContext(None),
                    axum::Json(body),
                )
                .await
                .map(|answer| answer.0.status)
            }

            fn record(change: &TenantChange) -> &TenantRecord {
                match change {
                    TenantChange::Created(record) | TenantChange::ConfigChanged(record) => record,
                    other => panic!("expected a registration, got {other:?}"),
                }
            }

            fn refused(answer: Result<&'static str, ApiError>, code: &str) -> ApiError {
                let refused = answer.expect_err("the registration is refused");
                assert_eq!(refused.code, code, "{refused}");
                assert!(!refused.error.contains("hunter2"), "{refused}");
                refused
            }

            #[tokio::test]
            async fn a_new_tenant_is_stored_with_its_references_only() {
                let (rig, factory) = stored(false);
                let body = serde_json::json!({
                    "schema": schema(),
                    "connection_ref": {
                        "secret_ref": "fraiseql/tenants/hooli/primary",
                        "read_replica_secret_refs": ["fraiseql/tenants/hooli/replica/0"],
                        "max_connections": 3,
                    },
                    "max_concurrent": 4,
                });

                assert_eq!(put(&rig.state, "hooli", body).await.unwrap(), "created");

                let writes = rig.writes();
                assert_eq!(writes.len(), 1, "{writes:?}");
                assert_eq!(writes[0].0, "hooli");
                assert!(matches!(writes[0].1, TenantChange::Created(_)), "{writes:?}");
                let stored = record(&writes[0].1);
                assert_eq!(stored.schema, schema());
                assert_eq!(stored.connection_ref.secret_ref, "fraiseql/tenants/hooli/primary");
                assert_eq!(
                    stored.connection_ref.read_replica_secret_refs,
                    ["fraiseql/tenants/hooli/replica/0"]
                );
                assert_eq!(stored.connection_ref.max_connections, 3);
                assert_eq!(stored.quota.max_concurrent, Some(4));
                assert!(!format!("{writes:?}").contains("hunter2"), "{writes:?}");

                let built = factory.built();
                assert_eq!(built.len(), 1);
                assert_eq!(built[0].connection_string, PRIMARY);
                assert_eq!(built[0].read_replica_urls, [REPLICA]);
                assert_eq!(built[0].max_connections, 3);
                assert_eq!(rig.status("hooli"), Some(TenantStatus::Active));
            }

            #[tokio::test]
            async fn a_registered_tenant_registered_again_is_a_config_change() {
                let (rig, _) = stored(false);
                assert_eq!(put(&rig.state, "acme", by_ref("acme")).await.unwrap(), "updated");
                let writes = rig.writes();
                assert_eq!(writes.len(), 1, "{writes:?}");
                assert!(matches!(writes[0].1, TenantChange::ConfigChanged(_)), "{writes:?}");
            }

            #[tokio::test]
            async fn a_held_tenant_registered_again_is_served() {
                let (rig, _) = stored(false);
                assert_eq!(put(&rig.state, "globex", by_ref("globex")).await.unwrap(), "updated");
                let writes = rig.writes();
                assert_eq!(writes.len(), 1, "{writes:?}");
                assert!(matches!(writes[0].1, TenantChange::ConfigChanged(_)), "{writes:?}");
                assert_eq!(rig.status("globex"), Some(TenantStatus::Active));
                assert_eq!(rig.state.tenant_registry().unwrap().held_count(), 0);
            }

            #[tokio::test]
            async fn a_registration_the_store_refuses_registers_nothing() {
                let (rig, _) = stored(true);
                unwritten(&put(&rig.state, "hooli", by_ref("hooli")).await.unwrap_err());
                assert_eq!(rig.status("hooli"), None);
            }

            /// Each refusal is answered before a pool is built, and writes nothing.
            #[tokio::test]
            async fn a_refused_registration_builds_and_writes_nothing() {
                let (rig, factory) = stored(false);
                let url = serde_json::json!({
                    "schema": schema(),
                    "connection": { "connection_string": PRIMARY },
                });
                let message = refused(put(&rig.state, "hooli", url).await, "VALIDATION_ERROR");
                assert!(message.error.contains("`connection` is refused"), "{message}");

                let neither = serde_json::json!({ "schema": schema() });
                let message = refused(put(&rig.state, "hooli", neither).await, "VALIDATION_ERROR");
                assert!(message.error.contains("`connection_ref` is required"), "{message}");

                let both = serde_json::json!({
                    "schema": schema(),
                    "connection": { "connection_string": PRIMARY },
                    "connection_ref": { "secret_ref": "fraiseql/tenants/hooli/primary" },
                });
                refused(put(&rig.state, "hooli", both).await, "VALIDATION_ERROR");

                let message =
                    refused(put(&rig.state, "hooli", by_ref("acme")).await, "VALIDATION_ERROR");
                assert!(
                    message.error.contains("`connection_ref.secret_ref` is refused"),
                    "{message}"
                );

                let missing = serde_json::json!({
                    "schema": schema(),
                    "connection_ref": {
                        "secret_ref": "fraiseql/tenants/hooli/primary",
                        "read_replica_secret_refs": [
                            "fraiseql/tenants/hooli/replica/0",
                            "fraiseql/tenants/hooli/replica/1",
                        ],
                    },
                });
                let message =
                    refused(put(&rig.state, "hooli", missing).await, "SERVICE_UNAVAILABLE");
                assert!(message.error.contains("read_replica_secret_refs[1]"), "{message}");

                assert!(factory.built().is_empty(), "{:?}", factory.built());
                assert!(rig.writes().is_empty(), "{:?}", rig.writes());
                assert_eq!(rig.status("hooli"), None);
            }

            /// A driver's error can name the host or the password without the whole URL,
            /// so a pool error is never repeated.
            #[tokio::test]
            async fn a_pool_that_cannot_connect_repeats_no_resolved_url() {
                let (rig, factory) = stored(false);
                *factory.fail.lock().unwrap() =
                    Some((true, "db.internal: password hunter2 refused for hooli".to_string()));
                let message =
                    refused(put(&rig.state, "hooli", by_ref("hooli")).await, "SERVICE_UNAVAILABLE");
                assert!(!message.error.contains("db.internal"), "{message}");
                assert!(rig.writes().is_empty(), "{:?}", rig.writes());
            }

            #[tokio::test]
            async fn a_refusal_naming_a_resolved_url_repeats_none_of_it() {
                let with_replica = serde_json::json!({
                    "schema": schema(),
                    "connection_ref": {
                        "secret_ref": "fraiseql/tenants/hooli/primary",
                        "read_replica_secret_refs": ["fraiseql/tenants/hooli/replica/0"],
                    },
                });
                for url in [PRIMARY, REPLICA] {
                    let (rig, factory) = stored(false);
                    *factory.fail.lock().unwrap() =
                        Some((false, format!("{url} names no database the schema reads")));
                    let message = refused(
                        put(&rig.state, "hooli", with_replica.clone()).await,
                        "SERVICE_UNAVAILABLE",
                    );
                    assert!(!message.error.contains(".internal"), "{message}");
                }
            }

            #[tokio::test]
            async fn a_schema_refusal_naming_no_url_is_answered_as_it_is() {
                let (rig, factory) = stored(false);
                *factory.fail.lock().unwrap() =
                    Some((false, "Incompatible compiled schema: no tb_tenant".to_string()));
                let message =
                    refused(put(&rig.state, "hooli", by_ref("hooli")).await, "VALIDATION_ERROR");
                assert!(message.error.contains("no tb_tenant"), "{message}");
            }

            #[tokio::test]
            async fn a_store_without_a_resolver_registers_nothing() {
                let rig = Rig::new(false);
                let factory = Arc::new(Factory::default());
                let state = factory.install(rig.state.clone());
                refused(put(&state, "hooli", by_ref("hooli")).await, "INTERNAL_ERROR");
                assert!(factory.built().is_empty());
            }

            /// Without a store, `connection` is the shape, and `connection_ref` is refused.
            #[tokio::test]
            async fn without_a_store_a_registration_sends_a_url() {
                let events = Arc::new(InMemoryAuditLog::new());
                let factory = Arc::new(Factory::default());
                let state = factory
                    .install(make_multitenant_state())
                    .with_tenant_audit_log(events.clone())
                    .with_tenant_secrets(resolver());

                let message =
                    refused(put(&state, "hooli", by_ref("hooli")).await, "VALIDATION_ERROR");
                assert!(message.error.contains("needs [tenancy.persistence]"), "{message}");
                let neither = serde_json::json!({ "schema": schema() });
                let message = refused(put(&state, "hooli", neither).await, "VALIDATION_ERROR");
                assert!(message.error.contains("`connection` is required"), "{message}");
                assert!(factory.built().is_empty(), "{:?}", factory.built());

                let url = serde_json::json!({
                    "schema": schema(),
                    "connection": { "connection_string": PRIMARY },
                });
                assert_eq!(put(&state, "hooli", url).await.unwrap(), "created");
                assert_eq!(factory.built()[0].connection_string, PRIMARY);
                let logged = events.events_for("hooli", 100, 0).await.unwrap();
                assert_eq!(logged.len(), 1, "{logged:?}");
            }

            /// Without a store, a pool error is answered with its text, as before.
            #[tokio::test]
            async fn without_a_store_a_pool_error_is_answered_as_it_is() {
                let factory = Arc::new(Factory::default());
                let state = factory.install(make_multitenant_state());
                *factory.fail.lock().unwrap() = Some((true, "pool timed out".to_string()));
                let url = serde_json::json!({
                    "schema": schema(),
                    "connection": { "connection_string": "postgres://unused" },
                });
                let refused = put(&state, "hooli", url).await.unwrap_err();
                assert!(refused.error.contains("pool timed out"), "{refused}");
            }

            /// Two registrations of one key at once. The registration served must be the one
            /// the registry keeps, whichever order the two writes and the two memory updates
            /// run in.
            mod concurrent {
                use std::{
                    future::Future,
                    sync::atomic::{AtomicBool, Ordering},
                    time::Duration,
                };

                use tokio::sync::Notify;

                use super::*;
                use crate::tenancy::registry::TenantQuota;

                /// Commits every write in order. The first one, once committed, is held until
                /// `release`: the request that made it pauses between its registry write and
                /// its memory update.
                #[derive(Default)]
                struct Held {
                    model:   Mutex<Model>,
                    writes:  Mutex<Vec<TenantChange>>,
                    first:   AtomicBool,
                    entered: Notify,
                    release: Notify,
                }

                #[async_trait]
                impl TenantStore for Held {
                    async fn apply(
                        &self,
                        key: &str,
                        change: TenantChange,
                        change_id: uuid::Uuid,
                        _actor: &AuditActor,
                        _payload: Option<serde_json::Value>,
                    ) -> Result<(), ApplyError> {
                        self.model.lock().unwrap().commit(key, &change, change_id);
                        self.writes.lock().unwrap().push(change);
                        if !self.first.swap(true, Ordering::SeqCst) {
                            self.entered.notify_one();
                            self.release.notified().await;
                        }
                        Ok(())
                    }

                    async fn committed(
                        &self,
                        _key: &str,
                        change_id: uuid::Uuid,
                    ) -> FraiseQLResult<bool> {
                        Ok(self.model.lock().unwrap().committed.contains(&change_id))
                    }

                    async fn stored(&self, key: &str) -> FraiseQLResult<StoredKey> {
                        Ok(self.model.lock().unwrap().stored(key))
                    }
                }

                fn rig() -> (AppState, Arc<Held>) {
                    let store = Arc::new(Held::default());
                    let state = Arc::new(Factory::default())
                        .install(make_multitenant_state().with_tenant_store(store.clone()))
                        .with_tenant_secrets(resolver());
                    (state, store)
                }

                /// `key` by reference, its quota marked with `max_concurrent`.
                fn marked(key: &str, max_concurrent: u32) -> serde_json::Value {
                    let mut body = by_ref(key);
                    body["max_concurrent"] = serde_json::json!(max_concurrent);
                    body
                }

                /// `key` registered on `state`, as a request run on its own.
                fn put_on(
                    state: &AppState,
                    key: &'static str,
                    body: serde_json::Value,
                ) -> impl Future<Output = Result<&'static str, ApiError>> + Send + 'static
                {
                    let state = state.clone();
                    async move { put(&state, key, body).await }
                }

                /// `key` deleted from `state`, as a request run on its own.
                fn delete_on(
                    state: &AppState,
                    key: &'static str,
                ) -> impl Future<Output = Result<&'static str, ApiError>> + Send + 'static
                {
                    let state = state.clone();
                    async move {
                        let query = serde_json::from_value(serde_json::json!({})).unwrap();
                        admin::delete_tenant_handler(
                            State(state),
                            Path(key.to_string()),
                            axum::extract::Query(query),
                            OptionalSecurityContext(None),
                        )
                        .await
                        .map(|answer| answer.0.status)
                    }
                }

                /// `first` is held after its write while `second` runs; `second` is given
                /// time to finish before `first` is released.
                async fn forced<A, B>(
                    store: &Held,
                    first: impl Future<Output = A> + Send + 'static,
                    second: impl Future<Output = B> + Send + 'static,
                ) -> (A, B)
                where
                    A: Send + 'static,
                    B: Send + 'static,
                {
                    let first = tokio::spawn(first);
                    store.entered.notified().await;
                    let mut second = tokio::spawn(second);
                    let finished =
                        tokio::time::timeout(Duration::from_millis(300), &mut second).await;
                    store.release.notify_one();
                    let first = first.await.unwrap();
                    let second = match finished {
                        Ok(answer) => answer,
                        Err(_) => second.await,
                    };
                    (first, second.unwrap())
                }

                /// `key` registered before the cell, its write not held.
                async fn registered(state: &AppState, store: &Held, key: &str) {
                    store.first.store(true, Ordering::SeqCst);
                    assert_eq!(put(state, key, marked(key, 1)).await.unwrap(), "created");
                    store.first.store(false, Ordering::SeqCst);
                }

                fn stored_quota(store: &Held) -> TenantQuota {
                    let writes = store.writes.lock().unwrap();
                    record(writes.last().expect("a registration was stored")).quota.clone()
                }

                #[tokio::test]
                async fn two_replacements_at_once_serve_the_one_stored() {
                    let (state, store) = rig();
                    registered(&state, &store, "hooli").await;

                    let (first, second) = forced(
                        &store,
                        put_on(&state, "hooli", marked("hooli", 2)),
                        put_on(&state, "hooli", marked("hooli", 3)),
                    )
                    .await;
                    assert_eq!((first.unwrap(), second.unwrap()), ("updated", "updated"));

                    let served = state.tenant_registry().unwrap().tenant_quota("hooli").unwrap();
                    assert_eq!(
                        served,
                        stored_quota(&store),
                        "the registration served is the one the registry keeps"
                    );
                }

                #[tokio::test]
                async fn the_second_of_two_first_registrations_is_a_replacement() {
                    let (state, store) = rig();
                    let (first, second) = forced(
                        &store,
                        put_on(&state, "acme", marked("acme", 1)),
                        put_on(&state, "acme", marked("acme", 2)),
                    )
                    .await;
                    assert_eq!(
                        (first.unwrap(), second.unwrap()),
                        ("created", "updated"),
                        "the second sees the first"
                    );

                    let writes = store.writes.lock().unwrap().clone();
                    assert!(matches!(writes[0], TenantChange::Created(_)), "{writes:?}");
                    assert!(matches!(writes[1], TenantChange::ConfigChanged(_)), "{writes:?}");
                    drop(writes);
                    let served = state.tenant_registry().unwrap().tenant_quota("acme").unwrap();
                    assert_eq!(served, stored_quota(&store));
                }

                #[tokio::test]
                async fn a_replacement_and_a_deletion_at_once_serve_what_is_stored() {
                    let (state, store) = rig();
                    registered(&state, &store, "hooli").await;

                    let (replaced, deleted) = forced(
                        &store,
                        put_on(&state, "hooli", marked("hooli", 2)),
                        delete_on(&state, "hooli"),
                    )
                    .await;
                    assert_eq!((replaced.unwrap(), deleted.unwrap()), ("updated", "removed"));

                    let writes = store.writes.lock().unwrap().clone();
                    assert!(matches!(writes.last(), Some(TenantChange::Removed)), "{writes:?}");
                    assert!(
                        state.tenant_registry().unwrap().tenant_status("hooli").is_err(),
                        "the registry no longer keeps hooli, so it is not served"
                    );
                }

                /// A deletion decides between a held tenant and a served one before it
                /// writes: a held tenant registered again meanwhile is served, not held.
                #[tokio::test]
                async fn a_held_tenant_registered_again_and_deleted_at_once_is_not_served() {
                    let (state, store) = rig();
                    let registry = state.tenant_registry().unwrap().clone();
                    assert!(registry.hold(
                        "globex",
                        HoldReason::Unreachable("connection refused".to_string()),
                        None,
                        false
                    ));

                    let (registered, deleted) = forced(
                        &store,
                        put_on(&state, "globex", marked("globex", 2)),
                        delete_on(&state, "globex"),
                    )
                    .await;
                    assert_eq!((registered.unwrap(), deleted.unwrap()), ("updated", "removed"));

                    let writes = store.writes.lock().unwrap().clone();
                    assert!(matches!(writes.last(), Some(TenantChange::Removed)), "{writes:?}");
                    assert!(registry.held("globex").is_none(), "nothing is held");
                    assert!(
                        registry.tenant_status("globex").is_err(),
                        "the registry no longer keeps globex, so it is not served"
                    );
                }

                /// A key's lock goes once nothing holds or awaits it, and not before: a
                /// change still waiting keeps the next one out.
                #[tokio::test]
                async fn a_key_lock_outlives_its_holder_only_while_awaited() {
                    let locks = Arc::new(admin::TenantKeyLocks::default());
                    let first = locks.lock("hooli").await;
                    let mut second = tokio::spawn({
                        let locks = locks.clone();
                        async move { locks.lock("hooli").await }
                    });
                    // The second awaits the lock: the map, the first and the second hold it.
                    while locks.holders("hooli") != 3 {
                        tokio::task::yield_now().await;
                    }
                    drop(first);
                    let second = (&mut second).await.unwrap();
                    let third =
                        tokio::time::timeout(Duration::from_millis(100), locks.lock("hooli")).await;
                    assert!(third.is_err(), "a lock still held excludes the next change");
                    drop(second);
                    assert!(!locks.has("hooli"), "the last holder removes the key");
                }
            }
        }

        /// Two changes that meet, a client that leaves, a commit whose answer is lost: what is
        /// served stays what the store keeps.
        ///
        /// The store here commits each change when `apply` is called, then waits to be released
        /// before it answers, so a test chooses the order in which changes commit and in which
        /// their callers carry on. Each test asserts only that served and stored agree once
        /// every change is settled, so it holds for any order the code allows.
        mod races {
            use std::time::Duration;

            use tokio::sync::oneshot;

            use super::*;

            /// Commits every change as it arrives, then waits to be released before answering;
            /// with `lose_answers`, answers an error after the commit; with `unreadable`, cannot
            /// be asked afterwards whether a change committed.
            #[derive(Default)]
            struct Parked {
                lose_answers: bool,
                unreadable:   bool,
                park:         bool,
                stored_fails: bool,
                writes:       Mutex<Vec<(String, TenantChange)>>,
                model:        Mutex<Model>,
                waiting:      Mutex<Vec<(TenantChange, oneshot::Sender<()>)>>,
            }

            #[async_trait]
            impl TenantStore for Parked {
                async fn apply(
                    &self,
                    key: &str,
                    change: TenantChange,
                    change_id: uuid::Uuid,
                    _actor: &AuditActor,
                    _payload: Option<serde_json::Value>,
                ) -> Result<(), ApplyError> {
                    self.writes.lock().unwrap().push((key.to_string(), change.clone()));
                    self.model.lock().unwrap().commit(key, &change, change_id);
                    if self.park {
                        let (release, released) = oneshot::channel();
                        self.waiting.lock().unwrap().push((change, release));
                        let _ = released.await;
                    }
                    if self.lose_answers {
                        return Err(ApplyError::Unknown(fraiseql_error::FraiseQLError::database(
                            "connection reset while committing",
                        )));
                    }
                    Ok(())
                }

                /// Every write is committed before it answers.
                async fn committed(
                    &self,
                    _key: &str,
                    change_id: uuid::Uuid,
                ) -> FraiseQLResult<bool> {
                    if self.unreadable {
                        return Err(unreadable());
                    }
                    Ok(self.model.lock().unwrap().committed.contains(&change_id))
                }

                async fn stored(&self, key: &str) -> FraiseQLResult<StoredKey> {
                    if self.stored_fails {
                        return Err(unreadable());
                    }
                    Ok(self.model.lock().unwrap().stored(key))
                }
            }

            impl Parked {
                /// Whether `change` is parked within a short wait: `false` when the code keeps
                /// it from reaching the store while another change is parked.
                async fn arrives(&self, change: &TenantChange) -> bool {
                    for _ in 0..60 {
                        if self.waiting.lock().unwrap().iter().any(|(c, _)| c == change) {
                            return true;
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    false
                }

                fn release(&self, change: &TenantChange) {
                    let mut parked = self.waiting.lock().unwrap();
                    let at = parked.iter().position(|(c, _)| c == change).unwrap();
                    let (_, release) = parked.remove(at);
                    let _ = release.send(());
                }

                /// `key`'s status as the store keeps it: its last suspension or resumption.
                fn stored_status(&self, key: &str, initially: TenantStatus) -> TenantStatus {
                    self.writes.lock().unwrap().iter().filter(|(k, _)| k == key).fold(
                        initially,
                        |status, (_, change)| match change {
                            TenantChange::Suspended => TenantStatus::Suspended,
                            TenantChange::Resumed => TenantStatus::Active,
                            _ => status,
                        },
                    )
                }

                /// The tenant `domain` maps to as the store keeps it.
                fn stored_route(&self, domain: &str) -> Option<String> {
                    self.writes.lock().unwrap().iter().fold(None, |route, (key, change)| {
                        match change {
                            TenantChange::DomainMapped(d) if d == domain => Some(key.clone()),
                            TenantChange::DomainUnmapped(d) if d == domain => None,
                            _ => route,
                        }
                    })
                }
            }

            /// `acme` and `initech` served and active, over `store`.
            fn state_over(store: Arc<Parked>) -> AppState {
                *store.model.lock().unwrap() = Model::seeded(&["acme", "initech"], &[]);
                let state = make_multitenant_state().with_tenant_store(store);
                let registry = state.tenant_registry().unwrap();
                for key in ["acme", "initech"] {
                    let executor = Arc::new(Executor::read_only(
                        CompiledSchema::default(),
                        Arc::new(StubAdapter),
                    ));
                    registry.upsert(key, executor);
                }
                state
            }

            fn served_status(state: &AppState, key: &str) -> TenantStatus {
                state.tenant_registry().unwrap().tenant_status(key).unwrap()
            }

            async fn suspend(state: AppState) {
                let _ = admin::suspend_tenant_handler(
                    State(state),
                    Path("acme".to_string()),
                    OptionalSecurityContext(None),
                )
                .await;
            }

            async fn resume(state: AppState) {
                let _ = admin::resume_tenant_handler(
                    State(state),
                    Path("acme".to_string()),
                    OptionalSecurityContext(None),
                )
                .await;
            }

            async fn map(state: AppState, key: &'static str) {
                let body =
                    serde_json::from_value(serde_json::json!({ "tenant_key": key })).unwrap();
                let _ = admin::upsert_domain_handler(
                    State(state),
                    Path("acme.example".to_string()),
                    OptionalSecurityContext(None),
                    axum::Json(body),
                )
                .await;
            }

            async fn map_domain(state: AppState, domain: &'static str, key: &'static str) {
                let body =
                    serde_json::from_value(serde_json::json!({ "tenant_key": key })).unwrap();
                let _ = admin::upsert_domain_handler(
                    State(state),
                    Path(domain.to_string()),
                    OptionalSecurityContext(None),
                    axum::Json(body),
                )
                .await;
            }

            async fn delete(state: AppState, key: &'static str) {
                let query = serde_json::from_value(serde_json::json!({})).unwrap();
                let _ = admin::delete_tenant_handler(
                    State(state),
                    Path(key.to_string()),
                    axum::extract::Query(query),
                    OptionalSecurityContext(None),
                )
                .await;
            }

            /// A domain moved to `initech` while `initech` is deleted: the host never routes
            /// to a tenant that is gone.
            #[tokio::test]
            async fn a_domain_moved_to_a_tenant_being_deleted_never_routes_to_it_gone() {
                let store = Arc::new(Parked {
                    park: true,
                    ..Parked::default()
                });
                let state = state_over(store.clone());
                let _ = state.domain_registry().register("acme.example", "acme");
                let moved = TenantChange::DomainMapped("acme.example".to_string());
                let moving = tokio::spawn(map_domain(state.clone(), "acme.example", "initech"));
                assert!(store.arrives(&moved).await);
                let deleting = tokio::spawn(delete(state.clone(), "initech"));
                if store.arrives(&TenantChange::Removed).await {
                    store.release(&TenantChange::Removed);
                    deleting.await.unwrap();
                    store.release(&moved);
                    moving.await.unwrap();
                } else {
                    store.release(&moved);
                    moving.await.unwrap();
                    if store.arrives(&TenantChange::Removed).await {
                        store.release(&TenantChange::Removed);
                    }
                    deleting.await.unwrap();
                }
                let route = state.domain_registry().lookup("acme.example");
                let registry = state.tenant_registry().unwrap();
                assert!(
                    route.as_deref().is_none_or(|key| registry.tenant_status(key).is_ok()),
                    "the host routes to {route:?}, which is not registered"
                );
            }

            /// Two domain changes that swap the tenants of two domains, at once: both finish.
            /// Each takes its domain, then both tenants' keys, in one order.
            #[tokio::test]
            async fn two_domain_changes_that_swap_tenants_both_finish() {
                let store = Arc::new(Parked {
                    park: true,
                    ..Parked::default()
                });
                let state = state_over(store.clone());
                let _ = state.domain_registry().register("a.example", "acme");
                let _ = state.domain_registry().register("b.example", "initech");
                let mut first = tokio::spawn(map_domain(state.clone(), "a.example", "initech"));
                let mut second = tokio::spawn(map_domain(state.clone(), "b.example", "acme"));
                let finished = tokio::time::timeout(Duration::from_secs(5), async {
                    let (mut first_done, mut second_done) = (false, false);
                    while !(first_done && second_done) {
                        let parked: Vec<_> = store.waiting.lock().unwrap().drain(..).collect();
                        for (_, release) in parked {
                            let _ = release.send(());
                        }
                        if !first_done {
                            first_done =
                                tokio::time::timeout(Duration::from_millis(10), &mut first)
                                    .await
                                    .is_ok();
                        }
                        if !second_done {
                            second_done =
                                tokio::time::timeout(Duration::from_millis(10), &mut second)
                                    .await
                                    .is_ok();
                        }
                    }
                })
                .await;
                assert!(finished.is_ok(), "two domain changes wait on each other");
                assert_eq!(state.domain_registry().lookup("a.example").as_deref(), Some("initech"));
                assert_eq!(state.domain_registry().lookup("b.example").as_deref(), Some("acme"));
            }

            /// A suspension whose answer is lost and whose id cannot be looked up, though it
            /// committed: the answer says the outcome is unknown, and the tenant is served as the
            /// store holds it, suspended.
            #[tokio::test]
            async fn a_suspension_of_unknown_outcome_that_committed_is_not_served() {
                let store = Arc::new(Parked {
                    lose_answers: true,
                    unreadable: true,
                    ..Parked::default()
                });
                let state = state_over(store.clone());
                let refused = admin::suspend_tenant_handler(
                    State(state.clone()),
                    Path("acme".to_string()),
                    OptionalSecurityContext(None),
                )
                .await
                .unwrap_err();
                assert_eq!(refused.code, "CHANGE_OUTCOME_UNKNOWN", "{refused}");
                assert_eq!(served_status(&state, "acme"), TenantStatus::Suspended);
                assert!(state.tenant_registry().unwrap().executor_for(Some("acme")).is_err());
            }

            /// The same, over a store that cannot be read at all: the tenant is refused until
            /// it can, and never served as it was before the change.
            #[tokio::test]
            async fn a_suspension_of_unknown_outcome_over_an_unreadable_store_is_refused() {
                let store = Arc::new(Parked {
                    lose_answers: true,
                    unreadable: true,
                    stored_fails: true,
                    ..Parked::default()
                });
                let state = state_over(store.clone());
                let refused = admin::suspend_tenant_handler(
                    State(state.clone()),
                    Path("acme".to_string()),
                    OptionalSecurityContext(None),
                )
                .await
                .unwrap_err();
                assert_eq!(refused.code, "CHANGE_OUTCOME_UNKNOWN", "{refused}");
                let served = state.tenant_registry().unwrap().executor_for(Some("acme"));
                assert!(served.is_err(), "a tenant of unknown stored state is served");
            }

            /// A resumption commits, a suspension commits, the suspension is applied, then the
            /// resumption: a tenant stored suspended must not be served active.
            #[tokio::test]
            async fn a_suspension_and_a_resumption_that_meet_serve_what_is_stored() {
                let store = Arc::new(Parked {
                    park: true,
                    ..Parked::default()
                });
                let state = state_over(store.clone());
                let resuming = tokio::spawn(resume(state.clone()));
                assert!(store.arrives(&TenantChange::Resumed).await);
                let suspending = tokio::spawn(suspend(state.clone()));
                if store.arrives(&TenantChange::Suspended).await {
                    store.release(&TenantChange::Suspended);
                    suspending.await.unwrap();
                    store.release(&TenantChange::Resumed);
                    resuming.await.unwrap();
                } else {
                    store.release(&TenantChange::Resumed);
                    resuming.await.unwrap();
                    assert!(store.arrives(&TenantChange::Suspended).await);
                    store.release(&TenantChange::Suspended);
                    suspending.await.unwrap();
                }
                assert_eq!(
                    served_status(&state, "acme"),
                    store.stored_status("acme", TenantStatus::Active),
                    "served and stored disagree"
                );
            }

            /// Two mappings of one domain, to `acme` then `initech`, that meet: the host must
            /// route where the store says.
            #[tokio::test]
            async fn two_mappings_of_one_domain_that_meet_route_where_the_store_says() {
                let store = Arc::new(Parked {
                    park: true,
                    ..Parked::default()
                });
                let state = state_over(store.clone());
                let to_acme = TenantChange::DomainMapped("acme.example".to_string());
                let first = tokio::spawn(map(state.clone(), "acme"));
                assert!(store.arrives(&to_acme).await);
                let second = tokio::spawn(map(state.clone(), "initech"));
                // Both changes carry the same domain: the second is the one still parked once
                // the first is released.
                let both = {
                    let mut met = false;
                    for _ in 0..60 {
                        if store.waiting.lock().unwrap().len() == 2 {
                            met = true;
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    met
                };
                if both {
                    // Release the later commit (initech) first, then the earlier one.
                    let (_, release) = store.waiting.lock().unwrap().remove(1);
                    let _ = release.send(());
                    second.await.unwrap();
                    store.release(&to_acme);
                    first.await.unwrap();
                } else {
                    store.release(&to_acme);
                    first.await.unwrap();
                    assert!(store.arrives(&to_acme).await);
                    store.release(&to_acme);
                    second.await.unwrap();
                }
                assert_eq!(
                    state.domain_registry().lookup("acme.example"),
                    store.stored_route("acme.example"),
                    "the host routes to another tenant than the store maps it to"
                );
            }

            /// A client that leaves after the store committed its change: the change is served
            /// all the same, once it settles.
            #[tokio::test]
            async fn a_change_whose_client_leaves_after_the_commit_is_served() {
                let store = Arc::new(Parked {
                    park: true,
                    ..Parked::default()
                });
                let state = state_over(store.clone());
                let suspending = tokio::spawn(suspend(state.clone()));
                assert!(store.arrives(&TenantChange::Suspended).await);
                suspending.abort();
                let _ = suspending.await;
                if store.waiting.lock().unwrap().iter().any(|(c, _)| *c == TenantChange::Suspended)
                {
                    store.release(&TenantChange::Suspended);
                }
                let mut settled = false;
                for _ in 0..200 {
                    if served_status(&state, "acme")
                        == store.stored_status("acme", TenantStatus::Active)
                    {
                        settled = true;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                assert!(
                    settled,
                    "stored {:?}, served {:?}",
                    store.stored_status("acme", TenantStatus::Active),
                    served_status(&state, "acme")
                );
            }

            /// A commit whose answer is lost: the change is stored, so it is served, and the
            /// answer does not say it was not made.
            #[tokio::test]
            async fn a_change_whose_commit_answer_is_lost_is_served_as_stored() {
                let store = Arc::new(Parked {
                    lose_answers: true,
                    ..Parked::default()
                });
                let state = state_over(store.clone());
                let answer = admin::suspend_tenant_handler(
                    State(state.clone()),
                    Path("acme".to_string()),
                    OptionalSecurityContext(None),
                )
                .await;
                assert_eq!(
                    served_status(&state, "acme"),
                    store.stored_status("acme", TenantStatus::Active),
                    "served and stored disagree"
                );
                if let Err(refused) = answer {
                    assert!(
                        !refused.error.contains("was not changed"),
                        "the change is stored and the answer says it was not: {refused}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_conflict_answers_409() {
        use axum::response::IntoResponse;
        let response = super::super::types::ApiError::conflict("x").into_response();
        assert_eq!(response.status(), axum::http::StatusCode::CONFLICT);
    }

    /// A domain mapped again under another spelling replaces its mapping, as an exact
    /// repeat does: the registry holds one mapping per host as `Host` is compared.
    #[tokio::test]
    async fn a_domain_mapped_under_another_spelling_replaces_its_mapping() {
        let state = make_multitenant_state();
        for key in ["tenant-abc", "tenant-def"] {
            let executor =
                Arc::new(Executor::read_only(CompiledSchema::default(), Arc::new(StubAdapter)));
            state.tenant_registry().unwrap().upsert(key, executor);
        }
        let _ = upsert_domain_at(&state, "api.acme.com", "tenant-abc").await.unwrap();
        let _ = upsert_domain_at(&state, "API.Acme.com.:443", "tenant-def").await.unwrap();
        assert_eq!(state.domain_registry().len(), 1);
        assert_eq!(state.domain_registry().lookup("api.acme.com"), Some("tenant-def".to_string()));
    }

    /// A domain that is not a host name is refused, and maps nothing.
    #[tokio::test]
    async fn a_domain_that_is_not_a_host_name_is_refused() {
        let state = make_multitenant_state();
        let executor =
            Arc::new(Executor::read_only(CompiledSchema::default(), Arc::new(StubAdapter)));
        state.tenant_registry().unwrap().upsert("tenant-abc", executor);
        for domain in ["a:b:c", "[]", ":443"] {
            let refused = upsert_domain_at(&state, domain, "tenant-abc").await.err().unwrap();
            assert_eq!(refused.code, "VALIDATION_ERROR", "{domain}");
        }
        assert!(state.domain_registry().is_empty());
    }

    /// The tenant caches and the gates a registration runs read one flag, so the gates
    /// check a tenant's schema under the cache it gets.
    #[test]
    fn registration_gates_and_tenant_caches_read_one_cache_flag() {
        use fraiseql_core::schema::{RlsConfig, SecurityConfig};

        use crate::tenancy::{TENANT_CACHE_ENABLED, tenant_cache_config};

        assert_eq!(tenant_cache_config().enabled, TENANT_CACHE_ENABLED);
        // Refused only under a cache: tenants share nothing a request could tell apart.
        let multi_tenant_without_rls = CompiledSchema {
            security: Some(SecurityConfig {
                multi_tenant: true,
                rls: RlsConfig { enabled: false },
                ..SecurityConfig::default()
            }),
            ..CompiledSchema::new()
        };
        let gates = super::super::tenant_admin::registration_gates(&make_multitenant_state());
        assert_eq!(
            crate::server::schema_gates::check_static(&multi_tenant_without_rls, &gates).is_err(),
            TENANT_CACHE_ENABLED,
            "the gates must see the tenant's cache as the tenant gets it"
        );
    }

    /// A tenant's schema whose session variable reads a header a credential is read from is
    /// refused at registration, as at boot: the fixed names, and the header the tenant's
    /// `[security.api_keys] header` names whether or not API keys are enabled.
    #[test]
    fn a_tenant_session_variable_from_a_credential_header_is_refused_at_registration() {
        use crate::tenancy::registry::TenantQuota;

        let state = make_multitenant_state();
        let register = |header: &str, api_keys: Option<serde_json::Value>| {
            let mut schema = serde_json::to_value(CompiledSchema::default()).unwrap();
            schema["session_variables"] = serde_json::json!({"variables": [
                {"name": "app.value", "source": "header", "header": header}]});
            if let Some(api_keys) = api_keys {
                schema["security"] = serde_json::json!({ "api_keys": api_keys });
            }
            super::super::tenant_admin::check_registration(&state, &schema, &TenantQuota::default())
        };
        for header in [
            "Authorization",
            "proxy-authorization",
            "COOKIE",
            "X-Api-Key",
        ] {
            let refused = register(header, None).expect_err(header);
            assert_eq!(refused.code, "VALIDATION_ERROR", "{refused}");
            assert!(refused.error.contains(&format!("`{header}`")), "{refused}");
        }
        for enabled in [true, false] {
            let api_keys = serde_json::json!({"enabled": enabled, "header": "X-Tenant-Key"});
            let refused = register("x-tenant-key", Some(api_keys.clone())).expect_err("configured");
            assert!(refused.error.contains("[security.api_keys]"), "{refused}");
            register("x-tenant-id", Some(api_keys)).expect("another header registers");
        }
        register("x-tenant-id", None).expect("another header registers");
    }

    /// A tenant's requests are admitted by the server that serves it: a session variable on
    /// the header that server reads an API key from is refused at registration, in any case,
    /// though the tenant's own schema configures no API keys.
    #[test]
    fn a_tenant_session_variable_from_the_servers_api_key_header_is_refused_at_registration() {
        use crate::tenancy::registry::TenantQuota;

        let register = |state: &AppState, header: &str| {
            let mut schema = serde_json::to_value(CompiledSchema::default()).unwrap();
            schema["session_variables"] = serde_json::json!({"variables": [
                {"name": "app.value", "source": "header", "header": header}]});
            super::super::tenant_admin::check_registration(state, &schema, &TenantQuota::default())
        };
        let served = make_multitenant_state().with_api_key_authenticator(Arc::new(
            crate::api_key::static_key_authenticator_on("X-Service-Key", "k"),
        ));
        let refused = register(&served, "x-SERVICE-key").expect_err("the server's header");
        assert_eq!(refused.code, "VALIDATION_ERROR", "{refused}");
        assert!(refused.error.contains("`app.value`"), "{refused}");
        assert!(refused.error.contains("`x-SERVICE-key`"), "{refused}");
        assert!(refused.error.contains("the server serving this schema"), "{refused}");
        register(&served, "x-tenant-id").expect("another header registers");
        // The refusal is the serving server's header: without it, the schema registers.
        register(&make_multitenant_state(), "x-service-key").expect("no server reads it");
    }

    /// Tenant registration through the real factory, against PostgreSQL.
    mod registration_gates {
        use std::{sync::Arc, time::Duration};

        use axum::{
            Json,
            extract::{Path, State},
        };
        use fraiseql_core::{
            cache::CachedDatabaseAdapter,
            db::postgres::{
                PostgresAdapter, PostgresTlsConfig, ReadReplicaPolicy, TransactionRetry,
                VectorScanConfig,
            },
            runtime::Executor,
            schema::{
                CompiledSchema, DebugConfig, FieldDefinition, FieldEncryptionConfig, FieldType,
                LocaleConfig, LocaleSource, TenancyConfig, TenancyMode, TypeDefinition,
            },
        };

        use crate::{
            extractors::OptionalSecurityContext,
            routes::{
                api::{tenant_admin::upsert_tenant_handler, types::ApiError},
                graphql::AppState,
            },
            tenancy::{TenantExecutorRegistry, make_executor_factory},
        };

        struct Rig {
            state: AppState,
            url:   String,
            pool:  sqlx::PgPool,
            _svc:  fraiseql_test_support::Service,
        }

        async fn rig() -> Rig {
            let svc = fraiseql_test_support::postgres().await.expect(
                "DATABASE_URL must be set (or enable fraiseql-test-support/local-testcontainers)",
            );
            let url = svc.url().to_string();
            let pool = sqlx::PgPool::connect(&url).await.unwrap();
            let adapter = Arc::new(PostgresAdapter::new(&url).await.unwrap());
            let state =
                AppState::new(Arc::new(Executor::read_only(CompiledSchema::new(), adapter)));
            let registry = TenantExecutorRegistry::new(state.executor.clone());
            let state =
                state.with_tenant_registry(Arc::new(registry)).with_tenant_executor_factory(
                    make_executor_factory::<CachedDatabaseAdapter<PostgresAdapter>>(
                        PostgresTlsConfig::default(),
                        ReadReplicaPolicy::default(),
                        VectorScanConfig::default(),
                        TransactionRetry::off(),
                    ),
                );
            Rig {
                state,
                url,
                pool,
                _svc: svc,
            }
        }

        impl Rig {
            /// `PUT /api/v1/admin/tenants/{key}` with `schema`, the tenant's connections
            /// named `application`.
            async fn register(
                &self,
                key: &str,
                schema: &CompiledSchema,
                application: &str,
            ) -> Result<(), ApiError> {
                let separator = if self.url.contains('?') { '&' } else { '?' };
                let body = serde_json::from_value(serde_json::json!({
                    "schema": serde_json::to_value(schema).unwrap(),
                    "connection": {
                        "connection_string":
                            format!("{}{separator}application_name={application}", self.url),
                    },
                }))
                .unwrap();
                upsert_tenant_handler(
                    State(self.state.clone()),
                    Path(key.to_string()),
                    OptionalSecurityContext(None),
                    Json(body),
                )
                .await
                .map(|_| ())
            }

            fn executor(&self, key: &str) -> Option<Arc<Executor>> {
                let registry = self.state.tenant_registry().unwrap();
                registry.executor_for(Some(key)).ok().map(|executor| Arc::clone(&executor))
            }

            async fn connections(&self, application: &str) -> i64 {
                sqlx::query_scalar(
                    "SELECT count(*) FROM pg_catalog.pg_stat_activity WHERE application_name = $1",
                )
                .bind(application)
                .fetch_one(&self.pool)
                .await
                .unwrap()
            }

            /// The connections open under `application` once none are, or after 10 s: a
            /// dropped pool closes its connections as their tasks end.
            async fn connections_left(&self, application: &str) -> i64 {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
                loop {
                    let open = self.connections(application).await;
                    if open == 0 || tokio::time::Instant::now() >= deadline {
                        return open;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }

        fn encrypted() -> CompiledSchema {
            let mut schema = CompiledSchema::new();
            let mut user = TypeDefinition::new("User", "v_user");
            user.fields
                .push(FieldDefinition::new("email", FieldType::String).with_encryption(
                    FieldEncryptionConfig {
                        key_reference: "keys/user-email".to_string(),
                        algorithm:     "AES-256-GCM".to_string(),
                    },
                ));
            schema.types.push(user);
            schema
        }

        /// A schema allowing a locale PostgreSQL has no ICU collation for.
        fn without_its_collation() -> CompiledSchema {
            CompiledSchema {
                locale: Some(
                    LocaleConfig::new(
                        "en-US",
                        vec!["en-US".to_string(), "tlh-Latn".to_string()],
                        std::collections::BTreeMap::new(),
                        vec![LocaleSource::Header {
                            header: "accept-language".to_string(),
                        }],
                    )
                    .unwrap(),
                ),
                ..CompiledSchema::new()
            }
        }

        #[tokio::test]
        async fn a_tenant_schema_marking_a_field_for_encryption_is_refused_and_not_registered() {
            let rig = rig().await;
            let refused = rig.register("tg_reg_enc", &encrypted(), "tg_reg_enc").await.unwrap_err();
            assert_eq!(refused.code, "VALIDATION_ERROR", "{refused:?}");
            assert!(refused.error.contains("User.email"), "{refused:?}");
            assert!(rig.executor("tg_reg_enc").is_none(), "a refused tenant is not registered");
        }

        /// The gates registration runs read the whole schema: a field marked for encryption
        /// on a type only a function-only mutation returns is refused as a public one is.
        #[tokio::test]
        async fn a_tenant_schema_whose_only_encrypted_field_only_functions_reach_is_refused() {
            use fraiseql_core::schema::{MutationDefinition, OperationAudience};

            let mut schema = encrypted();
            let mut seal = MutationDefinition::new("sealUser", "User");
            seal.expose = OperationAudience::Functions;
            schema.mutations.push(seal);
            assert!(
                schema.public_view().find_type("User").is_none(),
                "no client reaches the encrypted field"
            );
            let rig = rig().await;
            let registered = rig.register("tg_reg_fnenc", &schema, "tg_reg_fnenc").await;
            assert!(
                registered.is_err(),
                "a tenant with a field marked for encryption was registered"
            );
            let refused = registered.unwrap_err();
            assert_eq!(refused.code, "VALIDATION_ERROR", "{refused:?}");
            assert!(refused.error.contains("User.email"), "{refused:?}");
            assert!(rig.executor("tg_reg_fnenc").is_none(), "a refused tenant is not registered");
        }

        /// An update a gate refuses leaves the tenant served by the executor it had, and
        /// leaves no pool of its own behind: the static half refuses before the factory
        /// runs, the live half before the factory hands its executor back.
        #[tokio::test]
        async fn a_refused_update_keeps_the_previous_executor_and_leaves_no_pool() {
            let rig = rig().await;
            rig.register("tg_reg_upd", &CompiledSchema::new(), "tg_reg_upd_ok")
                .await
                .unwrap();
            let before = rig.executor("tg_reg_upd").unwrap();
            assert!(
                rig.connections("tg_reg_upd_ok").await > 0,
                "precondition: a registered tenant's pool holds connections the count sees"
            );

            let refused =
                rig.register("tg_reg_upd", &encrypted(), "tg_reg_upd_static").await.unwrap_err();
            assert!(refused.error.contains("User.email"), "{refused:?}");
            let refused = rig
                .register("tg_reg_upd", &without_its_collation(), "tg_reg_upd_live")
                .await
                .unwrap_err();
            assert_eq!(refused.code, "VALIDATION_ERROR", "{refused:?}");
            assert!(refused.error.contains("tlh-Latn"), "{refused:?}");

            let after = rig.executor("tg_reg_upd").unwrap();
            assert!(Arc::ptr_eq(&before, &after), "the previous executor must still serve");
            assert_eq!(rig.connections_left("tg_reg_upd_static").await, 0);
            assert_eq!(rig.connections_left("tg_reg_upd_live").await, 0);
        }

        /// The boot-only subsystem checks are not run at registration, deliberately: each
        /// builds a server subsystem once, from the server's own schema. A tenant schema's
        /// `[debug]` section, which boot refuses in production with `database_explain` on,
        /// registers, and the server's own debug settings are unchanged.
        #[tokio::test]
        async fn a_registration_does_not_run_the_boot_subsystem_checks() {
            let rig = rig().await;
            let schema = CompiledSchema {
                debug_config: Some(DebugConfig {
                    enabled: true,
                    database_explain: true,
                    ..DebugConfig::default()
                }),
                ..CompiledSchema::new()
            };
            rig.register("tg_reg_dbg", &schema, "tg_reg_dbg").await.unwrap();
            assert!(rig.executor("tg_reg_dbg").is_some());
            assert!(rig.state.debug_config.is_none(), "the server's debug settings are its own");
        }

        /// `schema`, in schema-per-tenant mode.
        fn in_schema_mode(mut schema: CompiledSchema) -> CompiledSchema {
            let mut security = schema.security.take().unwrap_or_default();
            security.tenancy = TenancyConfig {
                mode:         TenancyMode::Schema,
                tenant_claim: "tenant_id".to_string(),
                shared_types: Vec::new(),
            };
            schema.security = Some(security);
            schema
        }

        impl Rig {
            async fn sql(&self, statement: &str) {
                // Reason: test SQL: the cell's own fixture DDL, from literals in this module.
                sqlx::raw_sql(sqlx::AssertSqlSafe(statement.to_string()))
                    .execute(&self.pool)
                    .await
                    .unwrap();
            }

            /// A test database outlives a run: the tenant's schema is dropped first, so
            /// what the cell sees is what this run's registration left.
            async fn fresh_tenant_schema(&self, key: &str) {
                self.sql(&format!("DROP SCHEMA IF EXISTS tenant_{key} CASCADE")).await;
            }

            async fn tenant_schema_exists(&self, key: &str) -> bool {
                sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_namespace WHERE nspname = $1)",
                )
                .bind(format!("tenant_{key}"))
                .fetch_one(&self.pool)
                .await
                .unwrap()
            }

            /// The backends open under `application`.
            async fn backends(&self, application: &str) -> Vec<i32> {
                sqlx::query_scalar(
                    "SELECT pid FROM pg_catalog.pg_stat_activity WHERE application_name = $1 \
                     ORDER BY pid",
                )
                .bind(application)
                .fetch_all(&self.pool)
                .await
                .unwrap()
            }
        }

        /// A schema-mode registration a gate refuses provisions nothing: the tenant's
        /// schema is created only once every gate has passed.
        #[tokio::test]
        async fn a_refused_schema_mode_registration_leaves_no_tenant_schema() {
            let rig = rig().await;
            rig.fresh_tenant_schema("tg_reg_sch_new").await;
            let refused = rig
                .register(
                    "tg_reg_sch_new",
                    &in_schema_mode(without_its_collation()),
                    "tg_reg_sch_new",
                )
                .await
                .unwrap_err();
            assert_eq!(refused.code, "VALIDATION_ERROR", "{refused:?}");
            assert!(refused.error.contains("tlh-Latn"), "{refused:?}");
            assert!(rig.executor("tg_reg_sch_new").is_none());
            assert!(
                !rig.tenant_schema_exists("tg_reg_sch_new").await,
                "a refused registration must not leave its schema behind"
            );
        }

        /// A refused update of a schema-mode tenant leaves the schema it serves, and what
        /// the schema holds, as they were.
        #[tokio::test]
        async fn a_refused_schema_mode_update_keeps_the_tenants_schema() {
            let rig = rig().await;
            rig.fresh_tenant_schema("tg_reg_sch_upd").await;
            rig.register(
                "tg_reg_sch_upd",
                &in_schema_mode(CompiledSchema::new()),
                "tg_reg_sch_upd",
            )
            .await
            .unwrap();
            let before = rig.executor("tg_reg_sch_upd").unwrap();
            rig.sql("CREATE TABLE tenant_tg_reg_sch_upd.t_kept (id int)").await;
            rig.sql("INSERT INTO tenant_tg_reg_sch_upd.t_kept VALUES (1)").await;

            let refused = rig
                .register(
                    "tg_reg_sch_upd",
                    &in_schema_mode(without_its_collation()),
                    "tg_reg_sch_upd_refused",
                )
                .await
                .unwrap_err();
            assert!(refused.error.contains("tlh-Latn"), "{refused:?}");

            assert!(Arc::ptr_eq(&before, &rig.executor("tg_reg_sch_upd").unwrap()));
            let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM tenant_tg_reg_sch_upd.t_kept")
                .fetch_one(&rig.pool)
                .await
                .unwrap();
            assert_eq!(kept, 1, "the tenant's schema and its rows must survive the refusal");
        }

        /// A new schema-mode tenant's schema is created after its pool's connections are
        /// open. A view of the same name in `public` already exists then; once the tenant's
        /// own view is created, a read on the pool's one connection (opened before the
        /// schema existed) resolves the tenant's.
        #[tokio::test]
        async fn a_new_schema_mode_tenant_reads_its_own_schema_on_its_first_connection() {
            let rig = rig().await;
            rig.fresh_tenant_schema("tg_reg_sch_ok").await;
            rig.sql("DROP VIEW IF EXISTS public.v_tg_reg_marker").await;
            rig.sql(
                "CREATE VIEW public.v_tg_reg_marker AS \
                 SELECT jsonb_build_object('marker', 'public') AS data",
            )
            .await;
            let schema = CompiledSchema::from_json(
                &serde_json::json!({
                    "fraiseql_version": fraiseql_core::schema::CURRENT_FRAISEQL_VERSION,
                    "types": [{
                        "name": "Marker",
                        "sql_source": "v_tg_reg_marker",
                        "fields": [{ "name": "marker", "field_type": "String" }],
                    }],
                    "queries": [{
                        "name": "markers",
                        "return_type": "Marker",
                        "returns_list": true,
                        "sql_source": "v_tg_reg_marker",
                    }],
                    "mutations": [],
                    "security": { "tenancy": { "mode": "schema", "tenant_claim": "tenant_id" } },
                })
                .to_string(),
                false,
            )
            .unwrap();

            let separator = if rig.url.contains('?') { '&' } else { '?' };
            let body = serde_json::from_value(serde_json::json!({
                "schema": serde_json::to_value(&schema).unwrap(),
                "connection": {
                    "connection_string":
                        format!("{}{separator}application_name=tg_reg_sch_ok", rig.url),
                    "max_connections": 1,
                },
            }))
            .unwrap();
            upsert_tenant_handler(
                State(rig.state.clone()),
                Path("tg_reg_sch_ok".to_string()),
                OptionalSecurityContext(None),
                Json(body),
            )
            .await
            .map(|_| ())
            .unwrap();
            assert!(rig.tenant_schema_exists("tg_reg_sch_ok").await);
            let first = rig.backends("tg_reg_sch_ok").await;
            assert_eq!(first.len(), 1, "the pool holds the one connection it opened: {first:?}");

            rig.sql(
                "CREATE VIEW tenant_tg_reg_sch_ok.v_tg_reg_marker AS \
                 SELECT jsonb_build_object('marker', 'tenant') AS data",
            )
            .await;
            let read = rig
                .executor("tg_reg_sch_ok")
                .unwrap()
                .execute("{ markers { marker } }", None)
                .await
                .unwrap();
            rig.sql("DROP VIEW public.v_tg_reg_marker").await;

            assert_eq!(
                read["data"]["markers"],
                serde_json::json!([{ "marker": "tenant" }]),
                "{read}"
            );
            assert_eq!(rig.backends("tg_reg_sch_ok").await, first, "the same connection served it");
        }
    }
}

mod usage_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics acceptable
    #![allow(clippy::missing_panics_doc)] // Reason: test helpers
    #![allow(clippy::missing_errors_doc)] // Reason: test helpers
    #![allow(missing_docs)] // Reason: test code

    use std::sync::Arc;

    use async_trait::async_trait;
    use axum::{
        Router,
        body::Body,
        http::{Method, Request, StatusCode},
        middleware,
        routing::get,
    };
    use fraiseql_core::{
        db::{
            WhereClause,
            traits::DatabaseAdapter,
            types::{DatabaseType, JsonbValue, PoolMetrics},
        },
        error::Result as FraiseQLResult,
        runtime::Executor,
        schema::CompiledSchema,
    };
    use tower::ServiceExt as _;

    use super::super::usage::usage_handler;
    use crate::{
        middleware::{BearerAuthState, bearer_auth_middleware},
        routes::graphql::AppState,
        usage::aggregator::UsageAggregator,
    };

    #[derive(Debug, Clone)]
    struct StubAdapter;

    #[async_trait]
    impl DatabaseAdapter for StubAdapter {
        // A test double: the session variables a read carries are accepted (#1115).
        fn applies_session_variables(&self) -> bool {
            true
        }

        async fn execute_where_query(
            &self,
            _view: &str,
            _where_clause: Option<&WhereClause>,
            _limit: Option<u32>,
            _offset: Option<u32>,
            _order_by: Option<&[fraiseql_core::db::types::OrderByClause]>,
        ) -> FraiseQLResult<Vec<JsonbValue>> {
            Ok(vec![])
        }

        async fn execute_with_projection(
            &self,
            _view: &str,
            _projection: Option<&fraiseql_core::schema::SqlProjectionHint>,
            _where_clause: Option<&WhereClause>,
            _limit: Option<u32>,
            _offset: Option<u32>,
            _order_by: Option<&[fraiseql_core::db::types::OrderByClause]>,
        ) -> FraiseQLResult<Vec<JsonbValue>> {
            Ok(vec![])
        }

        fn database_type(&self) -> DatabaseType {
            DatabaseType::PostgreSQL
        }

        async fn health_check(&self) -> FraiseQLResult<()> {
            Ok(())
        }

        fn pool_metrics(&self) -> PoolMetrics {
            PoolMetrics::default()
        }

        async fn execute_raw_query(
            &self,
            _sql: &str,
        ) -> FraiseQLResult<Vec<std::collections::HashMap<String, serde_json::Value>>> {
            Ok(vec![])
        }

        async fn execute_parameterized_aggregate(
            &self,
            _sql: &str,
            _params: &[serde_json::Value],
        ) -> FraiseQLResult<Vec<std::collections::HashMap<String, serde_json::Value>>> {
            Ok(vec![])
        }
    }

    fn make_state_with_usage(usage: Arc<UsageAggregator>) -> AppState {
        let schema = CompiledSchema::default();
        let executor = Arc::new(Executor::read_only(schema, Arc::new(StubAdapter)));
        AppState::new(executor).with_usage(usage)
    }

    fn make_router(usage: Arc<UsageAggregator>) -> Router {
        let state = make_state_with_usage(usage);
        Router::new().route("/api/v1/admin/usage", get(usage_handler)).with_state(state)
    }

    fn make_authed_router(usage: Arc<UsageAggregator>) -> Router {
        let state = make_state_with_usage(usage);
        let auth_state = BearerAuthState::new("secret-token".to_string());
        Router::new()
            .route("/api/v1/admin/usage", get(usage_handler))
            .route_layer(middleware::from_fn_with_state(auth_state, bearer_auth_middleware))
            .with_state(state)
    }

    async fn body_json(resp: axum::response::Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn test_usage_invalid_period_returns_400() {
        let router = make_router(Arc::new(UsageAggregator::new()));

        for bad_period in &["2026", "26-04", "2026/04", "2026-13", "2026-00", ""] {
            let req = Request::builder()
                .method(Method::GET)
                .uri(format!("/api/v1/admin/usage?tenant_id=acme&period={bad_period}"))
                .body(Body::empty())
                .unwrap();

            let resp = router.clone().oneshot(req).await.unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "expected 400 for period {bad_period:?}"
            );

            let json = body_json(resp).await;
            assert_eq!(json["error"], "invalid period format");
        }
    }

    #[tokio::test]
    async fn test_usage_happy_path_response_shape() {
        let usage = Arc::new(UsageAggregator::new());
        let event = |entity: &str| crate::usage::events::MutationAuditEvent {
            mutation_name: format!("create_{entity}"),
            entity_type:   entity.to_owned(),
            operation:     "create".to_owned(),
            tenant_id:     "acme".to_owned(),
            period:        "2026-05".to_owned(),
        };
        for _ in 0..3 {
            usage.record(&event("User"));
        }
        for _ in 0..2 {
            usage.record(&event("Order"));
        }

        let router = make_router(Arc::clone(&usage));

        let req = Request::builder()
            .method(Method::GET)
            .uri("/api/v1/admin/usage?tenant_id=acme&period=2026-05")
            .body(Body::empty())
            .unwrap();

        let resp = router.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let json = body_json(resp).await;
        assert_eq!(json["tenant_id"], "acme");
        assert_eq!(json["period"], "2026-05");
        assert_eq!(json["usage"]["mutations"]["User"], 3);
        assert_eq!(json["usage"]["mutations"]["Order"], 2);
    }

    #[tokio::test]
    async fn test_usage_unknown_tenant_returns_empty_mutations() {
        let usage = Arc::new(UsageAggregator::new());
        let router = make_router(Arc::clone(&usage));

        let req = Request::builder()
            .method(Method::GET)
            .uri("/api/v1/admin/usage?tenant_id=nobody&period=2026-05")
            .body(Body::empty())
            .unwrap();

        let resp = router.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let json = body_json(resp).await;
        assert_eq!(json["tenant_id"], "nobody");
        assert_eq!(json["period"], "2026-05");
        assert!(json["usage"]["mutations"].is_object());
        assert_eq!(json["usage"]["mutations"].as_object().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn test_usage_unknown_period_returns_empty_mutations() {
        let usage = Arc::new(UsageAggregator::new());
        usage.record(&crate::usage::events::MutationAuditEvent {
            mutation_name: "create_user".to_owned(),
            entity_type:   "User".to_owned(),
            operation:     "create".to_owned(),
            tenant_id:     "acme".to_owned(),
            period:        "2026-04".to_owned(),
        });

        let router = make_router(usage);

        let req = Request::builder()
            .method(Method::GET)
            .uri("/api/v1/admin/usage?tenant_id=acme&period=2026-05")
            .body(Body::empty())
            .unwrap();

        let resp = router.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let json = body_json(resp).await;
        assert!(json["usage"]["mutations"].as_object().unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_usage_unauthenticated_returns_401() {
        let router = make_authed_router(Arc::new(UsageAggregator::new()));

        let req = Request::builder()
            .method(Method::GET)
            .uri("/api/v1/admin/usage?tenant_id=acme&period=2026-05")
            .body(Body::empty())
            .unwrap();

        let resp = router.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_usage_wrong_token_returns_403() {
        let router = make_authed_router(Arc::new(UsageAggregator::new()));

        let req = Request::builder()
            .method(Method::GET)
            .uri("/api/v1/admin/usage?tenant_id=acme&period=2026-05")
            .header("Authorization", "Bearer wrong-token")
            .body(Body::empty())
            .unwrap();

        let resp = router.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn test_usage_correct_token_returns_200() {
        let router = make_authed_router(Arc::new(UsageAggregator::new()));

        let req = Request::builder()
            .method(Method::GET)
            .uri("/api/v1/admin/usage?tenant_id=acme&period=2026-05")
            .header("Authorization", "Bearer secret-token")
            .body(Body::empty())
            .unwrap();

        let resp = router.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
}

/// Timestamps are written as clients read them today: the fraction padded to `.120`, and
/// a `Z` suffix.
mod stored_time_format {
    use fraiseql_storage::PolicySource;
    use fraiseql_time::Timestamp;

    use super::super::storage_policies::BucketPolicyResponse;

    #[test]
    fn a_bucket_policy_writes_its_update_time_in_the_stored_form() {
        let response = BucketPolicyResponse {
            bucket:     "b".to_owned(),
            source:     PolicySource::Store,
            access:     "private",
            rules:      None,
            updated_at: Some(
                Timestamp::parse_rfc3339("2025-11-20T12:00:00.12Z").expect("a valid instant"),
            ),
        };
        assert_eq!(
            serde_json::to_value(&response).expect("it writes"),
            serde_json::json!({
                "bucket": "b",
                "source": "store",
                "access": "private",
                "updated_at": "2025-11-20T12:00:00.120Z"
            })
        );
    }
}
