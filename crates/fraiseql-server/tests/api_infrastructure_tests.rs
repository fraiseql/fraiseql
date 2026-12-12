//! Tests for API infrastructure - routing, authentication, middleware
//!
//! **Execution engine:** none
//! **Infrastructure:** none
//! **Parallelism:** safe

/// Test API query endpoint types are correctly defined.
#[test]
fn test_api_query_response_types_defined() {
    use fraiseql_server::routes::api::query::{ExplainResponse, StatsResponse};

    // Verify response types exist and are properly structured
    let explain = ExplainResponse {
        query:          "test".to_string(),
        sql:            None,
        complexity:     fraiseql_server::routes::api::query::ComplexityInfo {
            depth:       1,
            complexity:  1,
            alias_count: 0,
        },
        warnings:       vec![],
        estimated_cost: 100,
        views_accessed: vec![],
        query_type:     "unknown".to_string(),
        database_plan:  None,
    };
    assert_eq!(explain.query, "test");

    let stats = StatsResponse {
        total_queries:      0,
        successful_queries: 0,
        failed_queries:     0,
        average_latency_ms: 0.0,
    };
    assert_eq!(stats.total_queries, 0);
}

/// Test API federation endpoint types are correctly defined.
#[cfg(feature = "federation")]
#[test]
fn test_api_federation_response_types_defined() {
    use fraiseql_server::routes::api::federation::{GraphResponse, SubgraphsResponse};

    let subgraphs = SubgraphsResponse { subgraphs: vec![] };
    assert!(subgraphs.subgraphs.is_empty());

    let graph = GraphResponse {
        format:  "json".to_string(),
        content: "{}".to_string(),
    };
    assert_eq!(graph.format, "json");
}

/// Test API schema endpoint types are correctly defined.
#[test]
fn test_api_schema_response_types_defined() {
    use fraiseql_server::routes::api::schema::{
        GraphQLSchemaResponse, JsonSchemaResponse, SchemaExport,
    };

    let graphql_schema = GraphQLSchemaResponse {
        schema: "type Query { hello: String }".to_string(),
    };
    assert!(!graphql_schema.schema.is_empty(), "expected a non-empty schema");

    let json_schema = JsonSchemaResponse {
        schema: SchemaExport::from(fraiseql_core::schema::CompiledSchema::default()),
    };
    assert!(
        serde_json::to_value(&json_schema).expect("serializes")["schema"]["queries"].is_array()
    );
}

/// Test API error types are correctly defined.
#[test]
fn test_api_error_types_defined() {
    use fraiseql_server::routes::api::types::{ApiError, ApiResponse};

    let error = ApiError::new("test error", "TEST_CODE");
    assert_eq!(error.code, "TEST_CODE");
    assert_eq!(error.error, "test error");

    let response: ApiResponse<String> = ApiResponse {
        status: "success".to_string(),
        data:   "test data".to_string(),
    };
    assert_eq!(response.status, "success");
}
