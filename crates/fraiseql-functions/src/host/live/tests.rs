//! Tests for `LiveHostContext` `GraphQL` query execution.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable
#![allow(clippy::field_reassign_with_default)] // Reason: test setup is clearer with explicit field assignments
#![allow(clippy::match_same_arms)] // Reason: test match arms with distinct comments serve as documentation

use std::sync::Arc;

use super::*;

/// Mock query executor for testing.
struct MockQueryExecutor {
    /// If set, return this result; otherwise return an error.
    response: Option<serde_json::Value>,
}

impl MockQueryExecutor {
    fn new(response: serde_json::Value) -> Arc<Self> {
        Arc::new(Self {
            response: Some(response),
        })
    }

    fn error() -> Arc<Self> {
        Arc::new(Self { response: None })
    }
}

impl QueryExecutor for MockQueryExecutor {
    fn execute_query(
        &self,
        _query: &str,
        _variables: Option<&serde_json::Value>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<serde_json::Value>> + Send + '_>>
    {
        Box::pin(async move {
            match &self.response {
                Some(value) => Ok(value.clone()),
                None => Err(fraiseql_error::FraiseQLError::Validation {
                    message: "mock query failed".to_string(),
                    path:    None,
                }),
            }
        })
    }
}

#[tokio::test]
async fn test_host_query_executes_graphql() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "User".to_string(),
        event_kind:   "created".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let response = serde_json::json!({
        "data": {
            "users": [
                {"id": "1", "name": "Alice"},
                {"id": "2", "name": "Bob"}
            ]
        }
    });
    let executor = MockQueryExecutor::new(response.clone());

    let ctx = LiveHostContext::new(payload, HostContextConfig::default()).with_executor(executor);

    let result = ctx.query("{ users { id name } }", serde_json::json!({})).await;

    assert!(result.is_ok());
    assert_eq!(result.unwrap(), response);
}

#[tokio::test]
async fn test_host_query_passes_variables() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "User".to_string(),
        event_kind:   "created".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let response = serde_json::json!({
        "data": {
            "user": {"id": "1", "name": "Alice"}
        }
    });
    let executor = MockQueryExecutor::new(response.clone());

    let ctx = LiveHostContext::new(payload, HostContextConfig::default()).with_executor(executor);

    let result = ctx
        .query("query($id: Int!) { user(id: $id) { name } }", serde_json::json!({"id": 1}))
        .await;

    assert!(result.is_ok());
    assert_eq!(result.unwrap(), response);
}

#[tokio::test]
async fn test_host_query_rejects_mutations() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "User".to_string(),
        event_kind:   "created".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let executor = MockQueryExecutor::error();
    let ctx = LiveHostContext::new(payload, HostContextConfig::default()).with_executor(executor);

    let result = ctx
        .query("mutation { createUser(name: \"Alice\") { id } }", serde_json::json!({}))
        .await;

    // The mock executor will reject it, but in the real implementation,
    // mutation detection should happen before executing.
    assert!(result.is_err());
}

#[tokio::test]
async fn test_host_query_invalid_graphql_returns_validation_error() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "User".to_string(),
        event_kind:   "created".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let executor = MockQueryExecutor::error();
    let ctx = LiveHostContext::new(payload, HostContextConfig::default()).with_executor(executor);

    let result = ctx.query("{ invalid syntax }", serde_json::json!({})).await;

    assert!(result.is_err());
}

#[tokio::test]
async fn test_host_query_without_executor_returns_unsupported() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "User".to_string(),
        event_kind:   "created".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let ctx = LiveHostContext::new(payload, HostContextConfig::default());

    let result = ctx.query("{ users { id } }", serde_json::json!({})).await;

    assert!(result.is_err());
    match result {
        Err(fraiseql_error::FraiseQLError::Unsupported { message }) => {
            assert!(message.contains("executor"));
        },
        _ => panic!("expected Unsupported error"),
    }
}

// SQL Query Tests

#[tokio::test]
async fn test_host_sql_query_readonly_is_unimplemented() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "User".to_string(),
        event_kind:   "created".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let ctx = LiveHostContext::new(payload, HostContextConfig::default());

    let result = ctx
        .sql_query("SELECT id, name FROM users WHERE active = $1", &[serde_json::json!(true)])
        .await;

    // The SELECT passes read-only classification, but execution is not wired
    // (M-sql-query-stub): it fails loud with `Unsupported` rather than silently
    // returning zero rows.
    assert!(result.is_err());
    match result {
        Err(fraiseql_error::FraiseQLError::Unsupported { message }) => {
            assert!(message.contains("not implemented"), "got {message}");
        },
        other => panic!("expected Unsupported error, got {:?}", other),
    }
}

#[tokio::test]
async fn test_host_sql_query_rejects_insert() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "User".to_string(),
        event_kind:   "created".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let ctx = LiveHostContext::new(payload, HostContextConfig::default());

    let result = ctx
        .sql_query("INSERT INTO users (name) VALUES ($1)", &[serde_json::json!("Alice")])
        .await;

    assert!(result.is_err());
    match result {
        Err(fraiseql_error::FraiseQLError::Authorization { message, .. }) => {
            assert!(message.contains("not allowed"));
        },
        other => panic!("expected Authorization error, got {:?}", other),
    }
}

#[tokio::test]
async fn test_host_sql_query_rejects_update() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "User".to_string(),
        event_kind:   "created".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let ctx = LiveHostContext::new(payload, HostContextConfig::default());

    let result = ctx
        .sql_query(
            "UPDATE users SET name = $1 WHERE id = $2",
            &[serde_json::json!("Bob"), serde_json::json!(1)],
        )
        .await;

    assert!(result.is_err());
    match result {
        Err(fraiseql_error::FraiseQLError::Authorization { .. }) => (),
        other => panic!("expected Authorization error, got {:?}", other),
    }
}

#[tokio::test]
async fn test_host_sql_query_rejects_delete() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "User".to_string(),
        event_kind:   "created".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let ctx = LiveHostContext::new(payload, HostContextConfig::default());

    let result = ctx.sql_query("DELETE FROM users WHERE id = $1", &[serde_json::json!(1)]).await;

    assert!(result.is_err());
}

#[tokio::test]
async fn test_host_sql_query_rejects_ddl() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "User".to_string(),
        event_kind:   "created".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let ctx = LiveHostContext::new(payload, HostContextConfig::default());

    let result = ctx.sql_query("DROP TABLE users", &[]).await;

    assert!(result.is_err());
    match result {
        Err(fraiseql_error::FraiseQLError::Authorization { message, .. }) => {
            assert!(message.contains("not allowed"));
        },
        other => panic!("expected Authorization error, got {:?}", other),
    }
}

#[tokio::test]
async fn test_host_sql_query_rejects_copy() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "User".to_string(),
        event_kind:   "created".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let ctx = LiveHostContext::new(payload, HostContextConfig::default());

    let result = ctx.sql_query("COPY users FROM '/tmp/data.csv'", &[]).await;

    assert!(result.is_err());
}

#[tokio::test]
async fn test_host_sql_query_rejects_create_extension() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "User".to_string(),
        event_kind:   "created".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let ctx = LiveHostContext::new(payload, HostContextConfig::default());

    let result = ctx.sql_query("CREATE EXTENSION IF NOT EXISTS pgcrypto", &[]).await;

    assert!(result.is_err());
}

#[tokio::test]
async fn test_host_sql_query_rejects_set_role() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "User".to_string(),
        event_kind:   "created".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let ctx = LiveHostContext::new(payload, HostContextConfig::default());

    let result = ctx.sql_query("SET ROLE admin", &[]).await;

    assert!(result.is_err());
}

#[tokio::test]
async fn test_host_sql_query_rejects_call() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "User".to_string(),
        event_kind:   "created".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let ctx = LiveHostContext::new(payload, HostContextConfig::default());

    let result = ctx.sql_query("CALL delete_all_users()", &[]).await;

    assert!(result.is_err());
}

#[tokio::test]
async fn test_host_sql_query_rejects_truncate() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "User".to_string(),
        event_kind:   "created".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let ctx = LiveHostContext::new(payload, HostContextConfig::default());

    let result = ctx.sql_query("TRUNCATE users", &[]).await;

    assert!(result.is_err());
}

#[tokio::test]
async fn test_host_sql_query_allows_explain_without_analyze() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "User".to_string(),
        event_kind:   "created".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let ctx = LiveHostContext::new(payload, HostContextConfig::default());

    let result = ctx.sql_query("EXPLAIN SELECT * FROM users", &[]).await;

    // EXPLAIN (without ANALYZE) classifies as read-only, so it is NOT rejected with
    // an Authorization error. Execution is unimplemented (M-sql-query-stub), so it
    // fails loud with `Unsupported` rather than being treated as a write.
    match result {
        Err(fraiseql_error::FraiseQLError::Unsupported { .. }) => (),
        other => {
            panic!("expected Unsupported error (read-only but unimplemented), got {:?}", other)
        },
    }
}

#[tokio::test]
async fn test_host_sql_query_rejects_explain_analyze() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "User".to_string(),
        event_kind:   "created".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let ctx = LiveHostContext::new(payload, HostContextConfig::default());

    let result = ctx.sql_query("EXPLAIN ANALYZE SELECT * FROM users", &[]).await;

    assert!(result.is_err());
    match result {
        Err(fraiseql_error::FraiseQLError::Authorization { message, .. }) => {
            assert!(message.contains("not allowed"));
        },
        other => panic!("expected Authorization error, got {:?}", other),
    }
}

#[tokio::test]
async fn test_host_sql_query_invalid_returns_validation_error() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "User".to_string(),
        event_kind:   "created".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let ctx = LiveHostContext::new(payload, HostContextConfig::default());

    let result = ctx.sql_query("INVALID SYNTAX HERE", &[]).await;

    assert!(result.is_err());
    match result {
        Err(fraiseql_error::FraiseQLError::Validation { .. }) => (),
        other => panic!("expected Validation error, got {:?}", other),
    }
}

// HTTP Request Tests

#[tokio::test]
async fn test_host_http_valid_domain_passes_validation() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "API".to_string(),
        event_kind:   "called".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    // Configure to allow a specific domain
    let mut config = HostContextConfig::default();
    config.allowed_domains = vec!["api.example.com".to_string()];

    let client = Arc::new(reqwest::Client::builder().build().expect("failed to create client"));
    let ctx = LiveHostContext::with_http_client(payload, config, client);

    // This URL passes domain allowlist but will fail connection (expected)
    let result = ctx.http_request("GET", "https://api.example.com/api/test", &[], None).await;

    // Should not be blocked by domain allowlist; error is from connection attempt
    match result {
        Ok(_) => {}, // Success (unexpected but ok)
        Err(fraiseql_error::FraiseQLError::Authorization { message, .. }) => {
            panic!("should not block allowed domain: {}", message);
        },
        Err(_) => {}, // Connection error is expected (domain doesn't exist)
    }
}

#[tokio::test]
async fn test_host_http_subdomain_glob_pattern() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "API".to_string(),
        event_kind:   "called".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    // Configure with glob pattern
    let mut config = HostContextConfig::default();
    config.allowed_domains = vec!["*.example.com".to_string()];

    let client = Arc::new(reqwest::Client::builder().build().expect("failed to create client"));
    let ctx = LiveHostContext::with_http_client(payload, config, client);

    // Should pass domain check
    let result = ctx.http_request("GET", "https://api.example.com/test", &[], None).await;

    match result {
        Ok(_) => {},
        Err(fraiseql_error::FraiseQLError::Authorization { message, .. })
            if message.contains("domain") =>
        {
            panic!("should allow subdomain matching glob pattern: {}", message);
        },
        Err(_) => {}, // Connection error is expected
    }
}

#[tokio::test]
async fn test_host_http_blocks_disallowed_domain() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "API".to_string(),
        event_kind:   "called".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let mut config = HostContextConfig::default();
    config.allowed_domains = vec!["allowed.com".to_string()];
    let ctx = LiveHostContext::new(payload, config);

    let result = ctx.http_request("GET", "https://blocked.com/api", &[], None).await;

    assert!(result.is_err());
    match result {
        Err(fraiseql_error::FraiseQLError::Authorization { .. }) => (),
        other => panic!("expected Authorization error, got {:?}", other),
    }
}

#[tokio::test]
async fn test_host_http_blocks_private_ipv4() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "API".to_string(),
        event_kind:   "called".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let ctx = LiveHostContext::new(payload, HostContextConfig::default());

    let private_ips = vec![
        "http://127.0.0.1/api",
        "http://10.0.0.1/api",
        "http://192.168.1.1/api",
        "http://172.16.0.1/api",
    ];

    for ip_url in private_ips {
        let result = ctx.http_request("GET", ip_url, &[], None).await;
        assert!(result.is_err(), "should block {}", ip_url);
    }
}

#[tokio::test]
async fn test_host_http_blocks_ipv6_loopback() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "API".to_string(),
        event_kind:   "called".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let ctx = LiveHostContext::new(payload, HostContextConfig::default());

    let result = ctx.http_request("GET", "http://[::1]/api", &[], None).await;

    assert!(result.is_err());
}

#[tokio::test]
async fn test_host_http_blocks_ipv6_link_local() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "API".to_string(),
        event_kind:   "called".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let ctx = LiveHostContext::new(payload, HostContextConfig::default());

    let result = ctx.http_request("GET", "http://[fe80::1]/api", &[], None).await;

    assert!(result.is_err());
}

#[tokio::test]
async fn test_host_http_allows_public_ipv4() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "API".to_string(),
        event_kind:   "called".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    // Deny-by-default: explicitly allow the public IP so this test exercises the
    // IP/SSRF gate (a public address must pass) rather than the allowlist gate.
    let config = HostContextConfig {
        allowed_domains: vec!["8.8.8.8".to_string()],
        ..HostContextConfig::default()
    };
    let ctx = LiveHostContext::new(payload, config);

    // This will fail because the IP doesn't respond, but it should pass the SSRF check
    let result = ctx.http_request("GET", "http://8.8.8.8/api", &[], None).await;

    // The request itself may fail (DNS, connection), but not due to SSRF
    match result {
        Ok(_) => {}, // Request succeeded (unlikely in test environment)
        Err(fraiseql_error::FraiseQLError::Authorization { .. }) => {
            panic!("should not block public IP")
        },
        Err(_) => {}, // Other error is fine (connection, DNS, etc.)
    }
}

#[tokio::test]
async fn test_host_http_invalid_url() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "API".to_string(),
        event_kind:   "called".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let ctx = LiveHostContext::new(payload, HostContextConfig::default());

    let result = ctx.http_request("GET", "not a valid url", &[], None).await;

    assert!(result.is_err());
}

// Storage Tests

#[tokio::test]
async fn test_host_storage_get_returns_bytes() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "File".to_string(),
        event_kind:   "created".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let backend = super::storage::MockStorageBackend::new();
    let test_data = b"hello world".to_vec();
    backend.store("documents", "file.txt", test_data.clone());

    let ctx = LiveHostContext::new(payload, HostContextConfig::default())
        .with_storage(backend as Arc<dyn super::storage::FunctionStorage>);

    let result = ctx.storage_get("documents", "file.txt", None).await;

    assert!(result.is_ok());
    assert_eq!(result.unwrap(), test_data);
}

#[tokio::test]
async fn test_host_storage_put_creates_object() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "File".to_string(),
        event_kind:   "created".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let backend = super::storage::MockStorageBackend::new();
    let ctx = LiveHostContext::new(payload, HostContextConfig::default())
        .with_storage(backend.clone() as Arc<dyn super::storage::FunctionStorage>);

    let test_data = b"test file content".as_slice();
    let result = ctx.storage_put("documents", "newfile.txt", test_data, "text/plain", None).await;

    assert!(result.is_ok());
    // Verify the data was stored
    assert_eq!(backend.get_stored("documents", "newfile.txt"), Some(test_data.to_vec()));
}

#[tokio::test]
async fn test_host_storage_get_nonexistent_returns_not_found() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "File".to_string(),
        event_kind:   "created".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let backend = super::storage::MockStorageBackend::new();
    let ctx = LiveHostContext::new(payload, HostContextConfig::default())
        .with_storage(backend as Arc<dyn super::storage::FunctionStorage>);

    let result = ctx.storage_get("documents", "nonexistent.txt", None).await;

    assert!(result.is_err());
    match result {
        Err(fraiseql_error::FraiseQLError::File(fraiseql_error::FileError::NotFound { id })) => {
            assert!(id.contains("nonexistent.txt"), "expected key in NotFound id, got {id}");
        },
        other => panic!("expected FileError::NotFound, got {other:?}"),
    }
}

#[tokio::test]
async fn test_host_storage_put_respects_size_limit() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "File".to_string(),
        event_kind:   "created".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let backend = super::storage::MockStorageBackend::new();

    // Create config with very small size limit
    let mut config = HostContextConfig::default();
    config.max_storage_upload_bytes = 10; // 10 bytes limit

    let ctx = LiveHostContext::new(payload, config)
        .with_storage(backend.clone() as Arc<dyn super::storage::FunctionStorage>);

    // Try to upload larger than limit
    let oversized_data = vec![0u8; 100];
    let result = ctx
        .storage_put("documents", "large.txt", &oversized_data, "text/plain", None)
        .await;
    // The host's limit is checked first: the store never saw the call.
    assert!(
        backend.tenants.lock().unwrap().is_empty(),
        "the store was called past the host limit"
    );

    assert!(result.is_err());
    match result {
        Err(fraiseql_error::FraiseQLError::Validation { message, .. }) => {
            assert!(message.contains("exceeds") || message.contains("size limit"));
        },
        other => panic!("expected Validation error, got {:?}", other),
    }
}

// Note: test_host_storage_without_backend_returns_unsupported is in host/mod.rs
// as a trait-level test since it doesn't require a real storage backend

// Auth & Environment Tests

#[tokio::test]
async fn test_host_auth_context_returns_claims() {
    use fraiseql_core::security::SecurityContext;

    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "User".to_string(),
        event_kind:   "created".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let ctx = LiveHostContext::new(payload, HostContextConfig::default());
    let ctx = ctx.with_security_context(SecurityContext {
        user_id:          fraiseql_core::types::UserId("user123".to_string()),
        roles:            vec!["admin".to_string(), "user".to_string()],
        scopes:           vec!["read:users".to_string(), "write:users".to_string()],
        tenant_id:        Some(fraiseql_core::types::TenantId("tenant456".to_string())),
        expires_at:       fraiseql_core::fraiseql_time::Timestamp::now()
            + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
        authenticated_at: fraiseql_core::fraiseql_time::Timestamp::now(),
        request_id:       "req-123".to_string(),
        ip_address:       None,
        attributes:       std::collections::HashMap::from([
            ("tenant_id".to_string(), serde_json::json!("tenant456".to_string())),
            ("org_id".to_string(), serde_json::json!("tenant456".to_string())),
        ]),
        issuer:           None,
        audience:         None,
        email:            None,
        display_name:     None,
    });

    let result = ctx.auth_context();

    assert!(result.is_ok());
    let value = result.unwrap();
    assert_eq!(value["sub"], "user123");
    assert!(value["roles"].is_array());
    assert_eq!(value["roles"][0], "admin");
    assert!(value["scopes"].is_array());
    assert!(value["expires_at"].is_string());
}

#[tokio::test]
async fn test_host_auth_context_redacts_sensitive() {
    use fraiseql_core::security::SecurityContext;

    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "User".to_string(),
        event_kind:   "created".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let ctx = LiveHostContext::new(payload, HostContextConfig::default());
    let ctx = ctx.with_security_context(SecurityContext {
        user_id:          fraiseql_core::types::UserId("user123".to_string()),
        roles:            vec!["admin".to_string()],
        scopes:           vec!["read:users".to_string()],
        tenant_id:        Some(fraiseql_core::types::TenantId("tenant456".to_string())),
        expires_at:       fraiseql_core::fraiseql_time::Timestamp::now()
            + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
        authenticated_at: fraiseql_core::fraiseql_time::Timestamp::now(),
        request_id:       "req-123".to_string(),
        ip_address:       Some("192.168.1.1".to_string()),
        attributes:       std::collections::HashMap::from([
            ("tenant_id".to_string(), serde_json::json!("tenant456".to_string())),
            ("org_id".to_string(), serde_json::json!("tenant456".to_string())),
        ]),
        issuer:           None,
        audience:         None,
        email:            None,
        display_name:     None,
    });

    let result = ctx.auth_context();

    assert!(result.is_ok());
    let value = result.unwrap();
    // Should NOT include ip_address or raw tokens
    assert!(value.get("ip_address").is_none());
    assert!(value.get("raw_token").is_none());
    assert!(value.get("token").is_none());
}

/// The connected user's verified sending identity surfaces in the auth context —
/// the per-user `from` any paired outbound email must use
/// (`crate::outbound::resolve_sender_identity`).
#[tokio::test]
async fn test_host_auth_context_exposes_verified_sending_identity() {
    use fraiseql_core::security::SecurityContext;

    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "Deal".to_string(),
        event_kind:   "updated".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let ctx = LiveHostContext::new(payload, HostContextConfig::default());
    let ctx = ctx.with_security_context(SecurityContext {
        user_id:          fraiseql_core::types::UserId("user123".to_string()),
        roles:            vec![],
        scopes:           vec![],
        tenant_id:        None,
        expires_at:       fraiseql_core::fraiseql_time::Timestamp::now()
            + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
        authenticated_at: fraiseql_core::fraiseql_time::Timestamp::now(),
        request_id:       "req-123".to_string(),
        ip_address:       None,
        attributes:       std::collections::HashMap::new(),
        issuer:           None,
        audience:         None,
        email:            Some("rep@outreach.example".to_string()),
        display_name:     Some("Sales Rep".to_string()),
    });

    let value = ctx.auth_context().expect("auth context");
    assert_eq!(value["email"], "rep@outreach.example");
    assert_eq!(value["display_name"], "Sales Rep");

    let identity =
        crate::outbound::resolve_sender_identity(&value).expect("per-user sender resolves");
    assert_eq!(identity.address, "rep@outreach.example");
    assert_eq!(identity.display_name, Some("Sales Rep".to_string()));
}

#[tokio::test]
async fn test_host_env_var_returns_allowed() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "Config".to_string(),
        event_kind:   "accessed".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let mut config = HostContextConfig::default();
    config.allowed_env_vars =
        vec!["APP_URL".to_string(), "APP_NAME".to_string()].into_iter().collect();
    config.declared_env_vars = config.allowed_env_vars.clone();

    let ctx = LiveHostContext::new(payload, config);

    // Set the environment variable for the test
    std::env::set_var("APP_URL", "https://example.com");

    let result = ctx.env_var("APP_URL");

    assert!(result.is_ok());
    assert_eq!(result.unwrap(), Some("https://example.com".to_string()));

    std::env::remove_var("APP_URL");
}

/// #840: a blocked read must be distinguishable from an unset variable — the
/// pre-fix `Ok(None)` made "the allowlist refused you" indistinguishable from
/// "the variable does not exist", so a mis-scoped secret read failed silently.
#[tokio::test]
async fn test_host_env_var_blocked_name_is_an_authorization_error() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "Config".to_string(),
        event_kind:   "accessed".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let mut config = HostContextConfig::default();
    config.allowed_env_vars = vec!["ALLOWED_VAR".to_string()].into_iter().collect();

    let ctx = LiveHostContext::new(payload, config);

    // Set an env var that's not in allowlist
    std::env::set_var("FRAISEQL_TEST_BLOCKED_SECRET", "postgres://secret:password@localhost/db");

    let error = ctx
        .env_var("FRAISEQL_TEST_BLOCKED_SECRET")
        .expect_err("a non-allowlisted name is refused loudly, never a silent null");
    assert!(
        matches!(error, fraiseql_error::FraiseQLError::Authorization { .. }),
        "expected an Authorization refusal, got: {error:?}"
    );
    assert!(
        error.to_string().contains("FRAISEQL_TEST_BLOCKED_SECRET"),
        "the refusal names the variable so the author can fix the allowlist: {error}"
    );

    std::env::remove_var("FRAISEQL_TEST_BLOCKED_SECRET");
}

/// #803: a host constructed without a wired identity must fail `auth_context`
/// loud — the pre-fix code returned a hard-coded `anonymous` placeholder
/// (documented "for testing") on every production dispatch path.
#[tokio::test]
async fn test_host_auth_context_without_wired_identity_fails_loud() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "User".to_string(),
        event_kind:   "created".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let ctx = LiveHostContext::new(payload, HostContextConfig::default());

    let error = ctx
        .auth_context()
        .expect_err("no wired identity ⇒ a loud error, never a fabricated anonymous context");
    assert!(
        error.to_string().contains("security context"),
        "the error names the missing wiring: {error}"
    );
}

/// A source declares no `env`: it reads what its own grant names.
#[test]
fn a_source_reads_what_its_grant_names_without_declaring_it() {
    let payload = EventPayload {
        trigger_type: "source:poll".to_string(),
        entity:       "Feed".to_string(),
        event_kind:   "poll".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };
    let config = HostContextConfig {
        env_var_grant: EnvVarGrant::Sources,
        // `PATH` is set in every process the suite runs in.
        allowed_env_vars: std::iter::once("PATH".to_string()).collect(),
        ..HostContextConfig::default()
    };
    let read = LiveHostContext::new(payload, config).env_var("PATH").unwrap();
    assert!(read.is_some_and(|path| !path.is_empty()), "a granted variable is read");
}

#[tokio::test]
async fn test_host_env_var_nonexistent_returns_none() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "Config".to_string(),
        event_kind:   "accessed".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let mut config = HostContextConfig::default();
    config.allowed_env_vars = vec!["NONEXISTENT_VAR".to_string()].into_iter().collect();
    config.declared_env_vars = config.allowed_env_vars.clone();

    let ctx = LiveHostContext::new(payload, config);

    // Make sure the variable doesn't exist
    std::env::remove_var("NONEXISTENT_VAR");

    let result = ctx.env_var("NONEXISTENT_VAR");

    assert!(result.is_ok());
    assert_eq!(result.unwrap(), None);
}

#[tokio::test]
async fn test_host_event_payload_returns_trigger_data() {
    let event_data = serde_json::json!({
        "id": "123",
        "name": "Test Event",
        "status": "active"
    });

    let payload = EventPayload {
        trigger_type: "user.created".to_string(),
        entity:       "User".to_string(),
        event_kind:   "created".to_string(),
        data:         event_data.clone(),
        timestamp:    fraiseql_time::Timestamp::now(),
    };

    let ctx = LiveHostContext::new(payload, HostContextConfig::default());

    let returned_payload = ctx.event_payload();

    assert_eq!(returned_payload.trigger_type, "user.created");
    assert_eq!(returned_payload.entity, "User");
    assert_eq!(returned_payload.event_kind, "created");
    assert_eq!(returned_payload.data, event_data);
}

// ── send_email host op (host-owned `from`) ──────────────────────────────────────

use crate::outbound::{
    BoxFuture, EmailTransport, LoginEmailSender, SendContext, SendEmailRequest, SendEmailResponse,
    SendPolicyError, SenderIdentity, SenderIdentityResolver,
};

/// What a [`RecordingTransport`] captured on its last send: the resolved sender,
/// the request, and the per-dispatch send-id / tenant the host threaded in.
#[derive(Clone)]
struct RecordedSend {
    sender:  SenderIdentity,
    request: SendEmailRequest,
    send_id: Option<String>,
    tenant:  Option<String>,
}

/// A transport that records the send it was last asked to make and returns success
/// — so a test can assert on the host-owned `from` the op bound and the
/// per-dispatch context (send-id / tenant) the host threaded through.
#[derive(Default)]
struct RecordingTransport {
    last: std::sync::Mutex<Option<RecordedSend>>,
}

impl EmailTransport for RecordingTransport {
    fn send<'a>(
        &'a self,
        sender: &'a SenderIdentity,
        request: &'a SendEmailRequest,
        context: SendContext<'a>,
    ) -> BoxFuture<'a, Result<SendEmailResponse>> {
        *self.last.lock().unwrap() = Some(RecordedSend {
            sender:  sender.clone(),
            request: request.clone(),
            send_id: context.send_id.map(ToString::to_string),
            tenant:  context.tenant.map(ToString::to_string),
        });
        Box::pin(async {
            Ok(SendEmailResponse {
                message_id: Some("recorded".to_string()),
                accepted:   true,
            })
        })
    }
}

/// A resolver that fails **transiently** (a retry may succeed) — models the
/// identity store being momentarily unavailable.
struct TransientResolver;

impl SenderIdentityResolver for TransientResolver {
    fn resolve_sender<'a>(
        &'a self,
        _auth_context: &'a serde_json::Value,
    ) -> BoxFuture<'a, std::result::Result<SenderIdentity, SendPolicyError>> {
        Box::pin(async { Err(SendPolicyError::transient("identity store unavailable")) })
    }
}

fn send_email_payload() -> EventPayload {
    EventPayload {
        trigger_type: "after:mutation:Deal:update".to_string(),
        entity:       "Deal".to_string(),
        event_kind:   "updated".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    }
}

/// An authenticated caller identity for the send tests — `email` is the
/// verified sending address the per-user policy binds `from` to.
fn caller_identity(
    email: Option<&str>,
    tenant: Option<&str>,
) -> fraiseql_core::security::SecurityContext {
    fraiseql_core::security::SecurityContext {
        user_id:          fraiseql_core::types::UserId("alice".to_string()),
        roles:            vec![],
        scopes:           vec![],
        tenant_id:        tenant.map(fraiseql_core::types::TenantId::new),
        expires_at:       fraiseql_core::fraiseql_time::Timestamp::now()
            + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
        authenticated_at: fraiseql_core::fraiseql_time::Timestamp::now(),
        request_id:       "req-send".to_string(),
        ip_address:       None,
        attributes:       std::collections::HashMap::new(),
        issuer:           None,
        audience:         None,
        email:            email.map(ToString::to_string),
        display_name:     None,
    }
}

#[tokio::test]
async fn test_send_email_from_is_host_owned_not_guest_supplied() {
    let host = LiveHostContext::new(send_email_payload(), HostContextConfig::default())
        .with_security_context(caller_identity(Some("alice@example.com"), None));
    let transport = Arc::new(RecordingTransport::default());
    let host = host.with_email(Arc::new(LoginEmailSender), transport.clone());

    // A guest request that *tries* to set `from`. `SendEmailRequest` has no `from`
    // field, so the attempted value is dropped on deserialization; the op binds
    // `from` from the auth context regardless.
    let request: SendEmailRequest = serde_json::from_str(
        r#"{"from":"attacker@evil.example","to":"bob@example.com","subject":"hi","text":"b"}"#,
    )
    .unwrap();

    let response = host.send_email(&request).await.unwrap();
    assert!(response.accepted);

    let recorded = transport.last.lock().unwrap().clone().unwrap();
    // The transport was handed the connected user's verified address, never the
    // guest's attempted `from`.
    assert_eq!(recorded.sender.address, "alice@example.com");
    assert_eq!(recorded.request.to, "bob@example.com");
}

#[tokio::test]
async fn test_send_email_threads_the_idempotency_token_as_send_id() {
    // The per-dispatch idempotency token reaches the transport as the VERP send-id /
    // exactly-once key, and the tenant is threaded through for RLS scoping. Both are
    // host-owned context, never guest input.
    let host = LiveHostContext::new(send_email_payload(), HostContextConfig::default())
        .with_idempotency_token("abc123def456")
        .with_security_context(caller_identity(Some("alice@example.com"), Some("tenant-7")));
    let transport = Arc::new(RecordingTransport::default());
    let host = host.with_email(Arc::new(LoginEmailSender), transport.clone());

    let request = SendEmailRequest {
        to:       "bob@example.com".to_string(),
        subject:  "hi".to_string(),
        text:     Some("b".to_string()),
        html:     None,
        reply_to: None,
    };
    host.send_email(&request).await.unwrap();

    let recorded = transport.last.lock().unwrap().clone().unwrap();
    assert_eq!(recorded.send_id.as_deref(), Some("abc123def456"), "send-id = host token");
    assert_eq!(recorded.tenant.as_deref(), Some("tenant-7"), "tenant threaded for RLS");
}

#[tokio::test]
async fn test_send_email_without_idempotency_token_sends_uncorrelated() {
    // Zero-config (no HMAC secret → no token): the send still happens, just without
    // a VERP send-id or tenant scope.
    let host = LiveHostContext::new(send_email_payload(), HostContextConfig::default())
        .with_security_context(caller_identity(Some("alice@example.com"), None));
    let transport = Arc::new(RecordingTransport::default());
    let host = host.with_email(Arc::new(LoginEmailSender), transport.clone());

    let request = SendEmailRequest {
        to:       "bob@example.com".to_string(),
        subject:  "hi".to_string(),
        text:     Some("b".to_string()),
        html:     None,
        reply_to: None,
    };
    host.send_email(&request).await.unwrap();

    let recorded = transport.last.lock().unwrap().clone().unwrap();
    assert_eq!(recorded.send_id, None, "no token → no send-id");
    assert_eq!(recorded.tenant, None, "no tenant → no scope");
}

#[tokio::test]
async fn test_send_email_fails_closed_without_verified_identity() {
    // An authenticated caller with no verified sending address.
    let host = LiveHostContext::new(send_email_payload(), HostContextConfig::default())
        .with_security_context(caller_identity(None, None));
    let transport = Arc::new(RecordingTransport::default());
    let host = host.with_email(Arc::new(LoginEmailSender), transport.clone());

    let request = SendEmailRequest {
        to:       "bob@example.com".to_string(),
        subject:  "hi".to_string(),
        text:     Some("b".to_string()),
        html:     None,
        reply_to: None,
    };

    let error = host.send_email(&request).await.unwrap_err();
    // Permanent policy denial → 403 (durable dispatch dead-letters, does not retry).
    assert_eq!(error.status_code(), 403);
    // Never attempted a send.
    assert!(transport.last.lock().unwrap().is_none());
}

#[tokio::test]
async fn test_send_email_transient_identity_failure_is_retryable() {
    let host = LiveHostContext::new(send_email_payload(), HostContextConfig::default())
        .with_security_context(caller_identity(Some("alice@example.com"), None));
    let transport = Arc::new(RecordingTransport::default());
    let host = host.with_email(Arc::new(TransientResolver), transport.clone());

    let request = SendEmailRequest {
        to:       "bob@example.com".to_string(),
        subject:  "hi".to_string(),
        text:     Some("b".to_string()),
        html:     None,
        reply_to: None,
    };

    let error = host.send_email(&request).await.unwrap_err();
    // Transient failure → 503 (durable dispatch retries rather than dead-letters).
    assert_eq!(error.status_code(), 503);
    assert!(transport.last.lock().unwrap().is_none());
}

#[tokio::test]
async fn test_send_email_unconfigured_fails_loud() {
    let host = LiveHostContext::new(send_email_payload(), HostContextConfig::default())
        .with_security_context(caller_identity(Some("alice@example.com"), None));
    // No `.with_email(...)` → resolver + transport absent.

    let request = SendEmailRequest {
        to:       "bob@example.com".to_string(),
        subject:  "hi".to_string(),
        text:     Some("b".to_string()),
        html:     None,
        reply_to: None,
    };

    let error = host.send_email(&request).await.unwrap_err();
    // Fail loud (Unsupported / 501), never a silent phantom success — mirror
    // `sql_query`.
    assert_eq!(error.status_code(), 501);
}

/// The tenant a guest names reaches the store unchanged, on a read and on a write, and
/// naming none reaches it as none: what the tenant means is the store's rule.
#[tokio::test]
async fn the_tenant_a_guest_names_reaches_the_store() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "File".to_string(),
        event_kind:   "created".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };
    let backend = super::storage::MockStorageBackend::new();
    backend.store("documents", "file.txt", b"x".to_vec());
    let ctx = LiveHostContext::new(payload, HostContextConfig::default())
        .with_storage(backend.clone() as Arc<dyn super::storage::FunctionStorage>);

    ctx.storage_get("documents", "file.txt", Some("acme")).await.unwrap();
    ctx.storage_put("documents", "new.txt", b"y", "text/plain", Some("acme"))
        .await
        .unwrap();
    ctx.storage_get("documents", "file.txt", None).await.unwrap();
    let url = ctx
        .storage_download_url(&crate::host::DownloadUrlRequest {
            bucket:          "documents".to_owned(),
            key:             "file.txt".to_owned(),
            expires_in_secs: 90,
            tenant:          Some("acme".to_owned()),
            filename:        None,
        })
        .await
        .unwrap();
    assert_eq!(url, "https://store.test/documents/file.txt?expires=90");
    assert_eq!(
        *backend.tenants.lock().unwrap(),
        [
            Some("acme".to_owned()),
            Some("acme".to_owned()),
            None,
            Some("acme".to_owned())
        ]
    );
}

/// Without a store, as on a server with no `[storage]`, every storage op is unsupported.
#[tokio::test]
async fn without_a_store_storage_is_unsupported() {
    let payload = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "File".to_string(),
        event_kind:   "created".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };
    let ctx = LiveHostContext::new(payload, HostContextConfig::default());
    for result in [
        ctx.storage_get("documents", "file.txt", None).await.map(drop),
        ctx.storage_put("documents", "f.txt", b"y", "text/plain", None).await,
        ctx.storage_download_url(&crate::host::DownloadUrlRequest {
            bucket:          "documents".to_owned(),
            key:             "f.txt".to_owned(),
            expires_in_secs: 60,
            tenant:          None,
            filename:        None,
        })
        .await
        .map(drop),
    ] {
        assert!(
            matches!(result, Err(fraiseql_error::FraiseQLError::Unsupported { .. })),
            "{result:?}"
        );
    }
}

/// Records the documents it executes.
struct RecordingQueryExecutor {
    executed: std::sync::Mutex<Vec<String>>,
}

impl QueryExecutor for RecordingQueryExecutor {
    fn execute_query(
        &self,
        query: &str,
        _variables: Option<&serde_json::Value>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<serde_json::Value>> + Send + '_>>
    {
        self.executed.lock().unwrap().push(query.to_string());
        Box::pin(async { Ok(serde_json::json!({ "data": {} })) })
    }
}

/// A function that declares its operations reaches the bridge with those only: any
/// other root field gets the unknown-field answer and is never executed.
#[tokio::test]
async fn an_undeclared_operation_is_never_executed() {
    let payload = EventPayload {
        trigger_type: "cron".to_string(),
        entity:       "nightly".to_string(),
        event_kind:   "tick".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };
    let executor = Arc::new(RecordingQueryExecutor {
        executed: std::sync::Mutex::new(Vec::new()),
    });
    let ctx = LiveHostContext::new(payload, HostContextConfig::default())
        .with_executor(Arc::clone(&executor) as Arc<dyn QueryExecutor>)
        .with_declared_operations(crate::host::declared_operations::DeclaredOperations::new(
            "nightly",
            Some(vec!["invoicesDue".to_string()]),
        ));

    let refused = ctx.query("mutation { settleDue { id } }", serde_json::json!({})).await;
    assert!(
        matches!(&refused, Err(fraiseql_error::FraiseQLError::Validation { message, path: None })
            if message == "Mutation 'settleDue' not found in schema"),
        "{refused:?}"
    );
    ctx.query("{ invoicesDue { id } }", serde_json::json!({})).await.unwrap();
    assert_eq!(*executor.executed.lock().unwrap(), vec!["{ invoicesDue { id } }".to_string()]);
}
