#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable
use std::sync::Arc;

use uuid::Uuid;

use super::*;
use crate::schema::{CompiledSchema, SecurityConfig, SubscriptionDefinition};

#[path = "variable_position_tests.rs"]
mod variable_position;

fn create_test_schema() -> CompiledSchema {
    CompiledSchema {
        subscriptions: vec![
            SubscriptionDefinition::new("OrderCreated", "Order").with_topic("order_created"),
            SubscriptionDefinition::new("OrderUpdated", "Order").with_topic("order_updated"),
            SubscriptionDefinition::new("UserDeleted", "User").with_topic("user_deleted"),
        ],
        ..Default::default()
    }
}

/// Same subscriptions as [`create_test_schema`] but flagged multi-tenant
/// (`security.multi_tenant = true`), so the manager's tenant gate fails closed.
fn create_multi_tenant_schema() -> CompiledSchema {
    let mut schema = create_test_schema();
    schema.security = Some(SecurityConfig {
        multi_tenant: true,
        ..Default::default()
    });
    schema
}

/// `schema` with the types its subscriptions deliver, each an `id` and the keys these tests
/// filter on, so a subscription to one can be planned.
fn with_types(mut schema: CompiledSchema) -> CompiledSchema {
    use crate::schema::{FieldDefinition, FieldType, TypeDefinition};
    for (name, view) in [("Order", "v_order"), ("User", "v_user")] {
        if schema.find_type(name).is_some() {
            continue;
        }
        let mut fields = vec![FieldDefinition::new("id", FieldType::Id)];
        for key in ["status", "user_id", "tenant_id", "author_id", "owner_id"] {
            fields.push(FieldDefinition::nullable(key, FieldType::String));
        }
        fields.push(FieldDefinition::nullable("amount", FieldType::Int));
        schema.types.push(TypeDefinition {
            fields,
            ..TypeDefinition::new(name, view)
        });
    }
    schema.build_indexes();
    schema
}

/// A manager whose subscribers are planned, as every subscriber is (ruling AA 4): each
/// subscribes to `subscription { <name> { id } }`, anonymously, and its read of an event's
/// row returns that row from `rows`, read by its `id`.
struct Planned {
    manager:  SubscriptionManager,
    executor: crate::runtime::Executor,
    rx:       tokio::sync::broadcast::Receiver<SubscriptionPayload>,
}

impl Planned {
    fn new(schema: CompiledSchema, rows: &[serde_json::Value]) -> Self {
        let schema = with_types(schema);
        let rows = rows.iter().cloned().map(crate::db::types::JsonbValue::new).collect();
        let adapter = crate::runtime::executor::test_support::CapturingMockAdapter::new(rows)
            .answering_by_id();
        let executor = crate::runtime::Executor::new(schema.clone(), Arc::new(adapter));
        let manager = SubscriptionManager::new(Arc::new(schema));
        let rx = manager.receiver();
        Self {
            manager,
            executor,
            rx,
        }
    }

    fn plan(&self, name: &str) -> Arc<crate::runtime::SubscriptionPlan> {
        let document =
            crate::graphql::parse_query(&format!("subscription {{ {name} {{ id }} }}")).unwrap();
        Arc::new(
            self.executor
                .plan_subscription(&document, Some(&serde_json::json!({})), None)
                .unwrap(),
        )
    }

    fn subscribe(
        &self,
        name: &str,
        user_context: serde_json::Value,
        arguments: serde_json::Value,
        connection_id: &str,
    ) -> Result<SubscriptionId, SubscriptionError> {
        self.subscribe_with_rls(name, user_context, arguments, connection_id, Vec::new())
    }

    fn subscribe_with_rls(
        &self,
        name: &str,
        user_context: serde_json::Value,
        arguments: serde_json::Value,
        connection_id: &str,
        rls_conditions: Vec<(String, serde_json::Value)>,
    ) -> Result<SubscriptionId, SubscriptionError> {
        self.manager.subscribe_planned(
            self.plan(name),
            user_context,
            arguments,
            connection_id,
            rls_conditions,
        )
    }

    /// Publish `event` and serve what it routes: the payloads its subscribers are delivered.
    async fn deliver(&mut self, event: SubscriptionEvent) -> Vec<SubscriptionPayload> {
        self.manager.publish_event(event);
        let mut delivered = Vec::new();
        let mut reads = crate::runtime::SubscriberReads::default();
        while let Ok(payload) = self.rx.try_recv() {
            if let Some(served) = self.manager.serve(payload, &mut reads).await.unwrap() {
                delivered.push(served);
            }
        }
        delivered
    }

    /// How many subscribers `event` is delivered to.
    async fn delivered(&mut self, event: SubscriptionEvent) -> usize {
        self.deliver(event).await.len()
    }
}

#[test]
fn test_subscription_id() {
    let id1 = SubscriptionId::new();
    let id2 = SubscriptionId::new();
    assert_ne!(id1, id2);

    let uuid = Uuid::new_v4();
    let id3 = SubscriptionId::from_uuid(uuid);
    assert_eq!(id3.0, uuid);
}

#[test]
fn test_subscription_event_creation() {
    let event = SubscriptionEvent::new(
        "Order",
        "ord_123",
        SubscriptionOperation::Create,
        serde_json::json!({"id": "ord_123", "amount": 99.99}),
    );

    assert!(event.event_id.starts_with("evt_"));
    assert_eq!(event.entity_type, "Order");
    assert_eq!(event.entity_id, "ord_123");
    assert_eq!(event.operation, SubscriptionOperation::Create);
}

#[test]
fn test_subscription_manager_subscribe() {
    let planned = Planned::new(create_test_schema(), &[]);

    let id = planned
        .subscribe(
            "OrderCreated",
            serde_json::json!({"user_id": "usr_123"}),
            serde_json::json!({}),
            "conn_1",
        )
        .unwrap();

    assert_eq!(planned.manager.subscription_count(), 1);
    assert_eq!(planned.manager.connection_count(), 1);

    let sub = planned.manager.get_subscription(id).unwrap();
    assert_eq!(sub.subscription_name, "OrderCreated");
    assert_eq!(sub.connection_id, "conn_1");
}

/// A plan for a subscription the manager's schema does not hold (planned against another
/// schema) is refused.
#[test]
fn test_subscription_manager_subscribe_not_found() {
    let mut elsewhere = create_test_schema();
    elsewhere
        .subscriptions
        .push(SubscriptionDefinition::new("NonExistent", "Order"));
    let plan = Planned::new(elsewhere, &[]).plan("NonExistent");
    let manager = SubscriptionManager::new(Arc::new(create_test_schema()));

    let result = manager.subscribe_planned(
        plan,
        serde_json::json!({}),
        serde_json::json!({}),
        "conn_1",
        vec![],
    );

    assert!(matches!(result, Err(SubscriptionError::SubscriptionNotFound(_))));
}

#[test]
fn test_subscription_manager_unsubscribe() {
    let planned = Planned::new(create_test_schema(), &[]);

    let id = planned
        .subscribe("OrderCreated", serde_json::json!({}), serde_json::json!({}), "conn_1")
        .unwrap();

    assert_eq!(planned.manager.subscription_count(), 1);

    planned.manager.unsubscribe(id).unwrap();

    assert_eq!(planned.manager.subscription_count(), 0);
}

#[test]
fn test_subscription_manager_unsubscribe_connection() {
    let planned = Planned::new(create_test_schema(), &[]);

    // Create multiple subscriptions for same connection
    planned
        .subscribe("OrderCreated", serde_json::json!({}), serde_json::json!({}), "conn_1")
        .unwrap();

    planned
        .subscribe("OrderUpdated", serde_json::json!({}), serde_json::json!({}), "conn_1")
        .unwrap();

    assert_eq!(planned.manager.subscription_count(), 2);

    planned.manager.unsubscribe_connection("conn_1");

    assert_eq!(planned.manager.subscription_count(), 0);
    assert_eq!(planned.manager.connection_count(), 0);
}

#[tokio::test]
async fn test_subscription_event_matching() {
    let mut planned = Planned::new(create_test_schema(), &[serde_json::json!({"id": "ord_123"})]);

    // Subscribe to OrderCreated
    planned
        .subscribe("OrderCreated", serde_json::json!({}), serde_json::json!({}), "conn_1")
        .unwrap();

    // Create event should match
    let create_event = SubscriptionEvent::new(
        "Order",
        "ord_123",
        SubscriptionOperation::Create,
        serde_json::json!({"id": "ord_123"}),
    );

    assert_eq!(planned.delivered(create_event).await, 1);

    // Update event should not match (wrong operation)
    let update_event = SubscriptionEvent::new(
        "Order",
        "ord_123",
        SubscriptionOperation::Update,
        serde_json::json!({"id": "ord_123"}),
    );

    assert_eq!(planned.delivered(update_event).await, 0);
}

#[tokio::test]
async fn test_subscription_event_wrong_entity() {
    let mut planned = Planned::new(create_test_schema(), &[serde_json::json!({"id": "usr_123"})]);

    // Subscribe to OrderCreated
    planned
        .subscribe("OrderCreated", serde_json::json!({}), serde_json::json!({}), "conn_1")
        .unwrap();

    // User event should not match (wrong entity)
    let user_event = SubscriptionEvent::new(
        "User",
        "usr_123",
        SubscriptionOperation::Create,
        serde_json::json!({"id": "usr_123"}),
    );

    assert_eq!(planned.delivered(user_event).await, 0);
}

/// A subscriber's events carry its own delivery position, counting from one.
#[tokio::test]
async fn test_subscription_sequence_numbers() {
    let rows: Vec<_> = (1..=3).map(|i| serde_json::json!({"id": format!("ord_{i}")})).collect();
    let mut planned = Planned::new(create_test_schema(), &rows);

    planned
        .subscribe("OrderCreated", serde_json::json!({}), serde_json::json!({}), "conn_1")
        .unwrap();

    let mut positions = Vec::new();
    for i in 1..=3 {
        let event = SubscriptionEvent::new(
            "Order",
            format!("ord_{i}"),
            SubscriptionOperation::Create,
            serde_json::json!({"id": format!("ord_{}", i)}),
        );
        for payload in planned.deliver(event).await {
            positions.push(payload.event.sequence_number);
        }
    }

    assert_eq!(positions, [1, 2, 3]);
}

// =========================================================================

// =========================================================================
// Transport Adapter Tests
// =========================================================================

#[test]
fn test_webhook_config_builder() {
    let config = WebhookConfig::new("https://api.example.com/webhooks")
        .with_secret("my-secret")
        .with_timeout(10_000)
        .with_max_retries(5)
        .with_retry_delay(500)
        .with_header("X-Custom-Header", "custom-value");

    assert_eq!(config.url, "https://api.example.com/webhooks");
    assert_eq!(config.secret, Some("my-secret".to_string()));
    assert_eq!(config.timeout_ms, 10_000);
    assert_eq!(config.max_retries, 5);
    assert_eq!(config.retry_delay_ms, 500);
    assert_eq!(config.headers.get("X-Custom-Header"), Some(&"custom-value".to_string()));
}

#[test]
fn test_webhook_config_defaults() {
    let config = WebhookConfig::new("https://api.example.com/webhooks");

    assert_eq!(config.url, "https://api.example.com/webhooks");
    assert!(config.secret.is_none());
    assert_eq!(config.timeout_ms, 30_000);
    assert_eq!(config.max_retries, 3);
    assert_eq!(config.retry_delay_ms, 1000);
    assert!(config.headers.is_empty());
}

/// The delivered event (Kafka and webhook alike) spells `operation` exactly as
/// `SubscriptionOperation` serializes: `CREATE`, `UPDATE`, `DELETE`. Both transports used
/// its `Debug` form (`Create`).
#[test]
fn every_outbound_payload_spells_operation_as_the_enum_serializes() {
    for operation in [
        SubscriptionOperation::Create,
        SubscriptionOperation::Update,
        SubscriptionOperation::Delete,
    ] {
        let event = SubscriptionEvent {
            event_id: "evt_1".to_string(),
            entity_type: "Order".to_string(),
            entity_id: "ord_1".to_string(),
            operation,
            data: serde_json::json!({"id": "ord_1"}),
            old_data: None,
            timestamp: fraiseql_time::Timestamp::now(),
            sequence_number: 1,
            tenant_id: None,
            change_spine: None,
            errors: Vec::new(),
            captured: false,
        };
        let expected = serde_json::to_value(operation).unwrap();
        assert_eq!(expected, serde_json::json!(operation.to_string()), "fixture: serde = Display");

        let delivered = serde_json::to_value(DeliveredEvent::from_event(&event, "orders")).unwrap();
        assert_eq!(delivered["operation"], expected, "delivered event for {operation:?}");
    }
}

#[test]
fn delivered_event_carries_the_event_and_its_subscription() {
    let event = SubscriptionEvent {
        event_id:        "evt_123".to_string(),
        entity_type:     "Order".to_string(),
        entity_id:       "ord_456".to_string(),
        operation:       SubscriptionOperation::Create,
        data:            serde_json::json!({"id": "ord_456", "total": 99.99}),
        old_data:        None,
        timestamp:       fraiseql_time::Timestamp::now(),
        sequence_number: 42,
        tenant_id:       None,
        change_spine:    None,
        errors:          Vec::new(),
        captured:        false,
    };

    let payload = DeliveredEvent::from_event(&event, "order_created");

    assert_eq!(payload.event_id, "evt_123");
    assert_eq!(payload.subscription_name, "order_created");
    assert_eq!(payload.entity_type, "Order");
    assert_eq!(payload.entity_id, "ord_456");
    assert_eq!(payload.operation, SubscriptionOperation::Create);
    assert_eq!(payload.data["total"], 99.99);
    assert!(payload.old_data.is_none());
    assert_eq!(payload.sequence_number, 42);
}

#[test]
fn test_webhook_adapter_debug() {
    let config = WebhookConfig::new("https://api.example.com/webhooks").with_secret("secret-key");
    let adapter = WebhookAdapter::new(config).unwrap();

    let debug = format!("{:?}", adapter);
    assert!(debug.contains("WebhookAdapter"));
    assert!(debug.contains("https://api.example.com/webhooks"));
    assert!(debug.contains("has_secret: true"));
}

#[test]
fn test_webhook_adapter_name() {
    let config = WebhookConfig::new("https://api.example.com/webhooks");
    let adapter = WebhookAdapter::new(config).unwrap();

    assert_eq!(adapter.name(), "webhook");
}

#[test]
fn test_kafka_config_builder() {
    let config = KafkaConfig::new("kafka+ssl://localhost:9093", "events")
        .with_client_id("test-client")
        .with_acks("all")
        .with_timeout(5_000)
        .with_compression("gzip");

    assert_eq!(config.endpoint, "kafka+ssl://localhost:9093");
    assert_eq!(config.default_topic, "events");
    assert_eq!(config.client_id, "test-client");
    assert_eq!(config.acks, "all");
    assert_eq!(config.timeout_ms, 5_000);
    assert_eq!(config.compression, Some("gzip".to_string()));
}

#[test]
fn test_kafka_config_defaults() {
    let config = KafkaConfig::new("kafka+ssl://localhost:9093", "events");

    assert_eq!(config.endpoint, "kafka+ssl://localhost:9093");
    assert_eq!(config.default_topic, "events");
    assert_eq!(config.client_id, "fraiseql");
    assert_eq!(config.acks, "all"); // Default: wait for all replicas
    // 5s, not the CDC sink's 30s: at-most-once delivery has no outbox behind it, so a
    // long timeout parks a hot-path task instead of buying a second chance (#1102).
    assert_eq!(config.timeout_ms, 5_000);
    assert!(config.compression.is_none());
}

#[test]
fn delivered_event_carries_the_previous_row_of_an_update() {
    let event = SubscriptionEvent {
        event_id:        "evt_789".to_string(),
        entity_type:     "User".to_string(),
        entity_id:       "usr_123".to_string(),
        operation:       SubscriptionOperation::Update,
        data:            serde_json::json!({"id": "usr_123", "name": "John"}),
        old_data:        Some(serde_json::json!({"id": "usr_123", "name": "Jane"})),
        timestamp:       fraiseql_time::Timestamp::now(),
        sequence_number: 100,
        tenant_id:       None,
        change_spine:    None,
        errors:          Vec::new(),
        captured:        false,
    };

    let message = DeliveredEvent::from_event(&event, "user_updated");

    assert_eq!(message.operation, SubscriptionOperation::Update);
    assert_eq!(message.data["name"], "John");
    assert_eq!(message.old_data.unwrap()["name"], "Jane");
}

#[test]
fn test_kafka_adapter_name() {
    let config = KafkaConfig::new("kafka+ssl://broker.invalid:9093", "events");
    let adapter = KafkaAdapter::new(config).unwrap();

    assert_eq!(adapter.name(), "kafka");
}

// ── #1102: the transport guard reaches this adapter ─────────────────────────
//
// The guard itself is tested in `fraiseql_guard::kafka` and the connect contract in
// `fraiseql_kafka`. What these assert is that *this* adapter consults them — it did not,
// which is the whole of #1102: it set no `security.protocol` at all, so librdkafka took
// the bare broker list as PLAINTEXT and shipped entity after-images and pre-images in the
// clear. Both directions, because a guard tested one way is how #816 shipped inverted.

#[cfg(feature = "kafka")]
#[test]
fn a_scheme_less_endpoint_is_refused_by_the_subscription_transport() {
    temp_env::with_var_unset("FRAISEQL_KAFKA_ALLOW_PLAINTEXT", || {
        let err = KafkaAdapter::new(KafkaConfig::new("localhost:9092", "events"))
            .expect_err("a bare bootstrap list must be refused, not read as PLAINTEXT");
        assert!(format!("{err}").contains("scheme"), "{err}");
    });
}

#[cfg(feature = "kafka")]
#[test]
fn plaintext_is_refused_without_the_opt_in_and_accepted_with_it() {
    temp_env::with_var_unset("FRAISEQL_KAFKA_ALLOW_PLAINTEXT", || {
        assert!(
            KafkaAdapter::new(KafkaConfig::new("kafka://localhost:9092", "events")).is_err(),
            "plaintext must be refused without the development opt-in"
        );
    });
    temp_env::with_vars(
        [
            ("FRAISEQL_KAFKA_ALLOW_PLAINTEXT", Some("true")),
            ("FRAISEQL_ENV", Some("development")),
            ("FRAISEQL_PROFILE", None),
            ("KUBERNETES_SERVICE_HOST", None),
        ],
        || {
            assert!(
                KafkaAdapter::new(KafkaConfig::new("kafka://localhost:9092", "events")).is_ok(),
                "the opt-in in a declared development environment must be honoured — a \
                 guard that refuses everything is not a guard"
            );
        },
    );
}

#[cfg(feature = "kafka")]
#[test]
fn the_plaintext_opt_in_is_inert_in_production() {
    temp_env::with_vars(
        [
            ("FRAISEQL_KAFKA_ALLOW_PLAINTEXT", Some("true")),
            ("FRAISEQL_ENV", Some("production")),
            ("FRAISEQL_PROFILE", None),
            ("KUBERNETES_SERVICE_HOST", None),
        ],
        || {
            assert!(
                KafkaAdapter::new(KafkaConfig::new("kafka://localhost:9092", "events")).is_err(),
                "an opt-in honoured in production is not an escape hatch, it is the default"
            );
        },
    );
}

/// #784: the non-kafka stub must fail loud, not report successful delivery of
/// events it drops. `deliver` errors and `health_check` is false, matching the
/// posture of the other compiled-out runtime stubs.
///
/// Runs only on builds without the `kafka` feature (the local default set);
/// the all-features CI leg exercises the real adapter instead.
#[cfg(not(feature = "kafka"))]
#[tokio::test]
async fn test_kafka_stub_fails_loud() {
    let config = KafkaConfig::new("kafka+ssl://localhost:9093", "events");
    let adapter = KafkaAdapter::new(config).unwrap();

    let event = SubscriptionEvent::new(
        "Order",
        "ord_123",
        SubscriptionOperation::Create,
        serde_json::json!({"id": "ord_123"}),
    );

    let delivered = adapter.deliver(&event, "test_sub").await;
    assert!(delivered.is_err(), "stub deliver must not report success: {delivered:?}");
    assert!(!adapter.health_check().await, "stub health_check must not report healthy");
}

#[test]
fn test_transport_manager_new() {
    let manager = TransportManager::new();
    assert!(manager.is_empty());
    assert_eq!(manager.adapter_count(), 0);
}

#[test]
fn test_transport_manager_add_adapter() {
    let mut manager = TransportManager::new();

    let webhook =
        WebhookAdapter::new(WebhookConfig::new("https://api.example.com/webhooks")).unwrap();
    manager.add_adapter(Box::new(webhook));

    assert!(!manager.is_empty());
    assert_eq!(manager.adapter_count(), 1);
}

#[test]
fn test_transport_manager_debug() {
    let mut manager = TransportManager::new();
    let webhook =
        WebhookAdapter::new(WebhookConfig::new("https://api.example.com/webhooks")).unwrap();
    manager.add_adapter(Box::new(webhook));

    let debug = format!("{:?}", manager);
    assert!(debug.contains("TransportManager"));
    assert!(debug.contains("adapter_count: 1"));
}

#[test]
fn test_delivery_result_all_succeeded() {
    let result = DeliveryResult {
        successful: 3,
        failed:     0,
        errors:     vec![],
    };

    assert!(result.all_succeeded());
    assert!(result.any_succeeded());
}

#[test]
fn test_delivery_result_partial_failure() {
    let result = DeliveryResult {
        successful: 2,
        failed:     1,
        errors:     vec![("webhook".to_string(), "Connection refused".to_string())],
    };

    assert!(!result.all_succeeded());
    assert!(result.any_succeeded());
}

#[test]
fn test_delivery_result_all_failed() {
    let result = DeliveryResult {
        successful: 0,
        failed:     2,
        errors:     vec![
            ("webhook".to_string(), "Connection refused".to_string()),
            ("kafka".to_string(), "Broker unavailable".to_string()),
        ],
    };

    assert!(!result.all_succeeded());
    assert!(!result.any_succeeded());
}

// =========================================================================
// Filter Evaluation Tests
// =========================================================================

#[test]
fn test_get_json_pointer_value_simple() {
    use super::manager::get_json_pointer_value;

    let data = serde_json::json!({"id": "123", "name": "Test"});

    assert_eq!(get_json_pointer_value(&data, "/id"), Some(&serde_json::json!("123")));
    assert_eq!(get_json_pointer_value(&data, "/name"), Some(&serde_json::json!("Test")));
    assert_eq!(get_json_pointer_value(&data, "/missing"), None);
}

#[test]
fn test_get_json_pointer_value_nested() {
    use super::manager::get_json_pointer_value;

    let data = serde_json::json!({
        "user": {
            "profile": {
                "name": "Alice"
            }
        }
    });

    assert_eq!(
        get_json_pointer_value(&data, "/user/profile/name"),
        Some(&serde_json::json!("Alice"))
    );
}

#[test]
fn test_get_json_pointer_value_dot_notation() {
    use super::manager::get_json_pointer_value;

    let data = serde_json::json!({"user": {"name": "Bob"}});

    // Dot notation should be converted to JSON pointer
    assert_eq!(get_json_pointer_value(&data, "user.name"), Some(&serde_json::json!("Bob")));
}

#[test]
fn test_filter_condition_eq() {
    use super::manager::evaluate_filter_condition;
    use crate::schema::FilterOperator;

    assert!(evaluate_filter_condition(
        Some(&serde_json::json!("active")),
        FilterOperator::Eq,
        &serde_json::json!("active")
    ));

    assert!(!evaluate_filter_condition(
        Some(&serde_json::json!("active")),
        FilterOperator::Eq,
        &serde_json::json!("inactive")
    ));
}

#[test]
fn test_filter_condition_ne() {
    use super::manager::evaluate_filter_condition;
    use crate::schema::FilterOperator;

    assert!(evaluate_filter_condition(
        Some(&serde_json::json!("active")),
        FilterOperator::Ne,
        &serde_json::json!("inactive")
    ));

    assert!(!evaluate_filter_condition(
        Some(&serde_json::json!("active")),
        FilterOperator::Ne,
        &serde_json::json!("active")
    ));
}

#[test]
fn test_filter_condition_numeric_comparisons() {
    use super::manager::evaluate_filter_condition;
    use crate::schema::FilterOperator;

    // Greater than
    assert!(evaluate_filter_condition(
        Some(&serde_json::json!(100)),
        FilterOperator::Gt,
        &serde_json::json!(50)
    ));
    assert!(!evaluate_filter_condition(
        Some(&serde_json::json!(50)),
        FilterOperator::Gt,
        &serde_json::json!(100)
    ));

    // Greater than or equal
    assert!(evaluate_filter_condition(
        Some(&serde_json::json!(100)),
        FilterOperator::Gte,
        &serde_json::json!(100)
    ));

    // Less than
    assert!(evaluate_filter_condition(
        Some(&serde_json::json!(50)),
        FilterOperator::Lt,
        &serde_json::json!(100)
    ));

    // Less than or equal
    assert!(evaluate_filter_condition(
        Some(&serde_json::json!(100)),
        FilterOperator::Lte,
        &serde_json::json!(100)
    ));
}

#[test]
fn test_filter_condition_string_comparisons() {
    use super::manager::evaluate_filter_condition;
    use crate::schema::FilterOperator;

    // Contains
    assert!(evaluate_filter_condition(
        Some(&serde_json::json!("hello world")),
        FilterOperator::Contains,
        &serde_json::json!("world")
    ));

    // StartsWith
    assert!(evaluate_filter_condition(
        Some(&serde_json::json!("hello world")),
        FilterOperator::StartsWith,
        &serde_json::json!("hello")
    ));

    // EndsWith
    assert!(evaluate_filter_condition(
        Some(&serde_json::json!("hello world")),
        FilterOperator::EndsWith,
        &serde_json::json!("world")
    ));
}

#[test]
fn test_filter_condition_array_contains() {
    use super::manager::evaluate_filter_condition;
    use crate::schema::FilterOperator;

    assert!(evaluate_filter_condition(
        Some(&serde_json::json!(["a", "b", "c"])),
        FilterOperator::Contains,
        &serde_json::json!("b")
    ));

    assert!(!evaluate_filter_condition(
        Some(&serde_json::json!(["a", "b", "c"])),
        FilterOperator::Contains,
        &serde_json::json!("d")
    ));
}

#[test]
fn test_filter_condition_null_handling() {
    use super::manager::evaluate_filter_condition;
    use crate::schema::FilterOperator;

    // Missing value equals null
    assert!(evaluate_filter_condition(None, FilterOperator::Eq, &serde_json::Value::Null));

    // Missing value does not equal non-null
    assert!(!evaluate_filter_condition(
        None,
        FilterOperator::Eq,
        &serde_json::json!("value")
    ));
}

#[tokio::test]
async fn test_subscription_filter_matching() {
    use std::collections::HashMap;

    use crate::schema::{FilterOperator, StaticFilterCondition, SubscriptionFilter};

    let mut argument_paths = HashMap::new();
    argument_paths.insert("orderId".to_string(), "/id".to_string());

    let filter = SubscriptionFilter {
        argument_paths,
        static_filters: vec![StaticFilterCondition {
            path:     "/status".to_string(),
            operator: FilterOperator::Eq,
            value:    serde_json::json!("active"),
        }],
    };

    let schema = CompiledSchema {
        subscriptions: vec![
            SubscriptionDefinition::new("OrderUpdated", "Order")
                .with_topic("order_updated")
                // Declared because the filter names it: a filter key that is not a declared
                // argument is refused at subscribe, and refused by the compiler (#1262).
                .with_argument(crate::schema::ArgumentDefinition::optional(
                    "orderId",
                    crate::schema::FieldType::Id,
                ))
                .with_filter(filter),
        ],
        ..Default::default()
    };

    let mut planned = Planned::new(
        schema.clone(),
        &[
            serde_json::json!({"id": "ord_123", "status": "active"}),
            serde_json::json!({"id": "ord_456", "status": "active"}),
        ],
    );

    // Subscribe with a specific orderId
    planned
        .subscribe(
            "OrderUpdated",
            serde_json::json!({}),
            serde_json::json!({"orderId": "ord_123"}),
            "conn_1",
        )
        .unwrap();

    // Event matching the filter
    let matching_event = SubscriptionEvent::new(
        "Order",
        "ord_123",
        SubscriptionOperation::Update,
        serde_json::json!({"id": "ord_123", "status": "active"}),
    );
    assert_eq!(planned.delivered(matching_event).await, 1);

    // Event with wrong orderId
    let wrong_id_event = SubscriptionEvent::new(
        "Order",
        "ord_456",
        SubscriptionOperation::Update,
        serde_json::json!({"id": "ord_456", "status": "active"}),
    );
    assert_eq!(planned.delivered(wrong_id_event).await, 0);

    // The subscriber reads the row with the wrong status
    let mut planned =
        Planned::new(schema, &[serde_json::json!({"id": "ord_123", "status": "inactive"})]);
    planned
        .subscribe(
            "OrderUpdated",
            serde_json::json!({}),
            serde_json::json!({"orderId": "ord_123"}),
            "conn_1",
        )
        .unwrap();
    let wrong_status_event = SubscriptionEvent::new(
        "Order",
        "ord_123",
        SubscriptionOperation::Update,
        serde_json::json!({"id": "ord_123", "status": "active"}),
    );
    assert_eq!(
        planned.delivered(wrong_status_event).await,
        0,
        "filtered on the subscriber's read"
    );
}

// =========================================================================
// filter_fields Expansion Tests
// =========================================================================

/// Every filter key must name a declared argument (#1262) — `filter_fields` entries
/// included, since they expand into `argument_paths` at subscribe time. So a definition
/// built for a filter test declares the arguments it filters on.
fn optional_id_arg(name: &str) -> crate::schema::ArgumentDefinition {
    crate::schema::ArgumentDefinition::optional(name, crate::schema::FieldType::Id)
}

#[test]
fn test_filter_fields_auto_generates_argument_paths() {
    let mut def = SubscriptionDefinition::new("OrderCreated", "Order")
        .with_topic("order_created")
        .with_argument(optional_id_arg("user_id"))
        .with_argument(optional_id_arg("tenant_id"));
    def.filter_fields = vec!["user_id".to_string(), "tenant_id".to_string()];

    let planned = Planned::new(
        CompiledSchema {
            subscriptions: vec![def],
            ..Default::default()
        },
        &[],
    );

    // Subscribe with filter_fields variables
    let id = planned
        .subscribe(
            "OrderCreated",
            serde_json::json!({}),
            serde_json::json!({"user_id": "usr_1", "tenant_id": "t_1"}),
            "conn_1",
        )
        .unwrap();

    // The definition should now have argument_paths auto-generated
    let sub = planned.manager.get_subscription(id).unwrap();
    let filter = sub.definition.filter.as_ref().expect("filter should exist");
    assert_eq!(filter.argument_paths.get("user_id"), Some(&"/user_id".to_string()));
    assert_eq!(filter.argument_paths.get("tenant_id"), Some(&"/tenant_id".to_string()));
}

#[test]
fn test_filter_fields_does_not_overwrite_explicit_argument_paths() {
    use std::collections::HashMap;

    use crate::schema::SubscriptionFilter;

    let mut argument_paths = HashMap::new();
    argument_paths.insert("user_id".to_string(), "/author/id".to_string());

    let mut def = SubscriptionDefinition::new("OrderCreated", "Order")
        .with_topic("order_created")
        .with_argument(optional_id_arg("user_id"))
        .with_argument(optional_id_arg("tenant_id"))
        .with_filter(SubscriptionFilter {
            argument_paths,
            static_filters: Vec::new(),
        });
    // filter_fields includes user_id (already in argument_paths) and tenant_id (new)
    def.filter_fields = vec!["user_id".to_string(), "tenant_id".to_string()];

    let planned = Planned::new(
        CompiledSchema {
            subscriptions: vec![def],
            ..Default::default()
        },
        &[],
    );

    let id = planned
        .subscribe(
            "OrderCreated",
            serde_json::json!({}),
            serde_json::json!({"user_id": "usr_1", "tenant_id": "t_1"}),
            "conn_1",
        )
        .unwrap();

    let sub = planned.manager.get_subscription(id).unwrap();
    let filter = sub.definition.filter.as_ref().unwrap();
    // Explicit path should be preserved, not overwritten
    assert_eq!(filter.argument_paths.get("user_id"), Some(&"/author/id".to_string()));
    // New field should be auto-generated
    assert_eq!(filter.argument_paths.get("tenant_id"), Some(&"/tenant_id".to_string()));
}

#[tokio::test]
async fn test_filter_fields_filtering_events() {
    let mut def = SubscriptionDefinition::new("OrderCreated", "Order")
        .with_topic("order_created")
        .with_argument(optional_id_arg("user_id"));
    def.filter_fields = vec!["user_id".to_string()];

    let mut planned = Planned::new(
        CompiledSchema {
            subscriptions: vec![def],
            ..Default::default()
        },
        &[
            serde_json::json!({"id": "ord_1", "user_id": "usr_1"}),
            serde_json::json!({"id": "ord_2", "user_id": "usr_2"}),
        ],
    );

    // Subscribe with user_id filter
    planned
        .subscribe(
            "OrderCreated",
            serde_json::json!({}),
            serde_json::json!({"user_id": "usr_1"}),
            "conn_1",
        )
        .unwrap();

    // Matching event
    let matching = SubscriptionEvent::new(
        "Order",
        "ord_1",
        SubscriptionOperation::Create,
        serde_json::json!({"id": "ord_1", "user_id": "usr_1"}),
    );
    assert_eq!(planned.delivered(matching).await, 1);

    // Non-matching event (different user_id)
    let non_matching = SubscriptionEvent::new(
        "Order",
        "ord_2",
        SubscriptionOperation::Create,
        serde_json::json!({"id": "ord_2", "user_id": "usr_2"}),
    );
    assert_eq!(planned.delivered(non_matching).await, 0);
}

// =============================================================================
// RLS event filtering tests (C2 fix verification)
// =============================================================================

#[tokio::test]
async fn test_rls_conditions_filter_subscription_events() {
    let mut planned = Planned::new(
        create_test_schema(),
        &[
            serde_json::json!({"id": "ord_1", "tenant_id": "tenant-abc", "amount": 50}),
            serde_json::json!({"id": "ord_2", "tenant_id": "tenant-xyz", "amount": 75}),
            serde_json::json!({"id": "ord_3", "amount": 100}),
        ],
    );

    // Subscribe with RLS: only tenant-abc events should match.
    planned
        .subscribe_with_rls(
            "OrderCreated",
            serde_json::json!({"user_id": "usr_1"}),
            serde_json::json!({}),
            "conn_1",
            vec![("tenant_id".to_string(), serde_json::json!("tenant-abc"))],
        )
        .unwrap();

    // Event for the correct tenant — should match.
    let matching = SubscriptionEvent::new(
        "Order",
        "ord_1",
        SubscriptionOperation::Create,
        serde_json::json!({"id": "ord_1", "tenant_id": "tenant-abc", "amount": 50}),
    );
    assert_eq!(planned.delivered(matching).await, 1, "same-tenant event must match");

    // Event for a different tenant — must NOT match.
    let other_tenant = SubscriptionEvent::new(
        "Order",
        "ord_2",
        SubscriptionOperation::Create,
        serde_json::json!({"id": "ord_2", "tenant_id": "tenant-xyz", "amount": 75}),
    );
    assert_eq!(planned.delivered(other_tenant).await, 0, "other-tenant event must be filtered");

    // Event with no tenant_id field — must NOT match.
    let missing_field = SubscriptionEvent::new(
        "Order",
        "ord_3",
        SubscriptionOperation::Create,
        serde_json::json!({"id": "ord_3", "amount": 100}),
    );
    assert_eq!(
        planned.delivered(missing_field).await,
        0,
        "event without tenant_id must be filtered"
    );
}

// =============================================================================
// Tenant-gate fail-closed tests (C7 — M-tenant-ws-failopen)
// =============================================================================

#[tokio::test]
async fn multi_tenant_tenantless_subscriber_receives_no_events() {
    // The fail-open hole: a subscriber whose context carries NO tenant_id used to
    // match every tenant's events. In multi-tenant mode it must now match nothing.
    let mut planned =
        Planned::new(create_multi_tenant_schema(), &[serde_json::json!({ "id": "ord_1" })]);
    planned
        .subscribe(
            "OrderCreated",
            serde_json::json!({ "user_id": "u1" }), // no tenant_id
            serde_json::json!({}),
            "conn_1",
        )
        .unwrap();

    let event = SubscriptionEvent::new(
        "Order",
        "ord_1",
        SubscriptionOperation::Create,
        serde_json::json!({ "id": "ord_1" }),
    )
    .with_tenant_id("tenant-a");

    assert_eq!(
        planned.delivered(event).await,
        0,
        "multi-tenant: a tenant-less subscriber must not receive any tenant's events",
    );
}

#[tokio::test]
async fn multi_tenant_subscriber_receives_only_same_tenant_events() {
    let rows: Vec<_> = (1..=3).map(|i| serde_json::json!({ "id": format!("ord_{i}") })).collect();
    let mut planned = Planned::new(create_multi_tenant_schema(), &rows);
    planned
        .subscribe(
            "OrderCreated",
            serde_json::json!({ "tenant_id": "tenant-a" }),
            serde_json::json!({}),
            "conn_1",
        )
        .unwrap();

    let same = SubscriptionEvent::new(
        "Order",
        "ord_1",
        SubscriptionOperation::Create,
        serde_json::json!({ "id": "ord_1" }),
    )
    .with_tenant_id("tenant-a");
    assert_eq!(planned.delivered(same).await, 1, "same-tenant event must match");

    let other = SubscriptionEvent::new(
        "Order",
        "ord_2",
        SubscriptionOperation::Create,
        serde_json::json!({ "id": "ord_2" }),
    )
    .with_tenant_id("tenant-b");
    assert_eq!(planned.delivered(other).await, 0, "different-tenant event must be filtered");

    // An event with no tenant tag must NOT reach a tenant-scoped subscriber in
    // multi-tenant mode (it could be from any tenant).
    let untagged = SubscriptionEvent::new(
        "Order",
        "ord_3",
        SubscriptionOperation::Create,
        serde_json::json!({ "id": "ord_3" }),
    );
    assert_eq!(
        planned.delivered(untagged).await,
        0,
        "multi-tenant: an untagged event must not reach a tenant-scoped subscriber",
    );
}

#[tokio::test]
async fn single_tenant_tenantless_subscriber_still_matches() {
    // Regression guard: single-tenant deployments (tenant ids typically absent)
    // must keep delivering events to tenant-less subscribers.
    let mut planned = Planned::new(create_test_schema(), &[serde_json::json!({ "id": "ord_1" })]);
    planned
        .subscribe(
            "OrderCreated",
            serde_json::json!({ "user_id": "u1" }),
            serde_json::json!({}),
            "conn_1",
        )
        .unwrap();

    let event = SubscriptionEvent::new(
        "Order",
        "ord_1",
        SubscriptionOperation::Create,
        serde_json::json!({ "id": "ord_1" }),
    );
    assert_eq!(
        planned.delivered(event).await,
        1,
        "single-tenant: a tenant-less subscriber must still receive untagged events",
    );
}

#[tokio::test]
async fn test_rls_conditions_multiple_fields() {
    let mut planned = Planned::new(
        create_test_schema(),
        &[
            serde_json::json!({"id": "ord_1", "tenant_id": "tenant-abc", "author_id": "user-1"}),
            serde_json::json!({"id": "ord_2", "tenant_id": "tenant-abc", "author_id": "user-2"}),
        ],
    );

    // Subscribe with RLS: tenant + author must both match.
    planned
        .subscribe_with_rls(
            "OrderCreated",
            serde_json::json!({}),
            serde_json::json!({}),
            "conn_1",
            vec![
                ("tenant_id".to_string(), serde_json::json!("tenant-abc")),
                ("author_id".to_string(), serde_json::json!("user-1")),
            ],
        )
        .unwrap();

    // Both match.
    let both_match = SubscriptionEvent::new(
        "Order",
        "ord_1",
        SubscriptionOperation::Create,
        serde_json::json!({"id": "ord_1", "tenant_id": "tenant-abc", "author_id": "user-1"}),
    );
    assert_eq!(planned.delivered(both_match).await, 1);

    // Tenant matches but author doesn't.
    let wrong_author = SubscriptionEvent::new(
        "Order",
        "ord_2",
        SubscriptionOperation::Create,
        serde_json::json!({"id": "ord_2", "tenant_id": "tenant-abc", "author_id": "user-2"}),
    );
    assert_eq!(planned.delivered(wrong_author).await, 0);
}

#[tokio::test]
async fn test_rls_empty_conditions_allows_all() {
    let mut planned = Planned::new(
        create_test_schema(),
        &[serde_json::json!({"id": "ord_1", "tenant_id": "any-tenant"})],
    );

    // Admin: no RLS conditions.
    planned
        .subscribe_with_rls(
            "OrderCreated",
            serde_json::json!({}),
            serde_json::json!({}),
            "conn_admin",
            Vec::new(),
        )
        .unwrap();

    let event = SubscriptionEvent::new(
        "Order",
        "ord_1",
        SubscriptionOperation::Create,
        serde_json::json!({"id": "ord_1", "tenant_id": "any-tenant"}),
    );
    assert_eq!(planned.delivered(event).await, 1, "admin with no RLS should see all events");
}

#[test]
fn test_extract_rls_conditions_from_where_clause() {
    use super::super::extract_rls_conditions;
    use crate::backend::{WhereClause, WhereOperator};

    // AND(tenant_id = "abc", author_id = "user-1")
    let clause = WhereClause::And(vec![
        WhereClause::Field {
            path:     vec!["tenant_id".to_string()],
            operator: WhereOperator::Eq,
            value:    serde_json::json!("abc"),
        },
        WhereClause::Field {
            path:     vec!["author_id".to_string()],
            operator: WhereOperator::Eq,
            value:    serde_json::json!("user-1"),
        },
    ]);

    let conditions = extract_rls_conditions(&clause).expect("an all-Eq And tree extracts cleanly");
    assert_eq!(conditions.len(), 2);
    assert_eq!(conditions[0], ("tenant_id".to_string(), serde_json::json!("abc")));
    assert_eq!(conditions[1], ("author_id".to_string(), serde_json::json!("user-1")));
}

#[test]
fn test_extract_rls_conditions_refuses_non_eq_fail_closed() {
    use super::super::extract_rls_conditions;
    use crate::backend::{WhereClause, WhereOperator};

    // A non-Eq operator cannot be enforced on the event stream. Fail-closed (#596):
    // refuse rather than silently dropping the `score > 100` bound and delivering rows
    // it was meant to hide.
    let clause = WhereClause::And(vec![
        WhereClause::Field {
            path:     vec!["tenant_id".to_string()],
            operator: WhereOperator::Eq,
            value:    serde_json::json!("abc"),
        },
        WhereClause::Field {
            path:     vec!["score".to_string()],
            operator: WhereOperator::Gt,
            value:    serde_json::json!(100),
        },
    ]);

    let err = extract_rls_conditions(&clause)
        .expect_err("a non-Eq condition must refuse, not silently widen");
    assert!(err.contains("score"), "the error names the offending field: {err}");

    // `Or` is likewise unenforceable as flat equality → refuse.
    let or_clause = WhereClause::Or(vec![WhereClause::Field {
        path:     vec!["tenant_id".to_string()],
        operator: WhereOperator::Eq,
        value:    serde_json::json!("abc"),
    }]);
    assert!(extract_rls_conditions(&or_clause).is_err(), "Or shape must refuse");
}

// ── C20: Subscription RBAC error variants ────────────────────────────────

/// C20: Verify `AuthenticationRequired` and `Forbidden` error variants exist
/// and can be constructed. These are reserved for future subscription-level
/// RBAC enforcement (e.g., `requires_role` on subscription definitions).
///
/// Current state: the `subscribe()` method does not check authentication or
/// authorization — it accepts any `user_context`. These variants are not dead
/// code but rather forward-looking API surface for when subscription RBAC is
/// implemented.
#[test]
fn test_subscription_error_rbac_variants_constructible() {
    let auth_err = SubscriptionError::AuthenticationRequired("onOrderCreated".to_string());
    assert!(
        format!("{auth_err}").contains("Authentication required"),
        "AuthenticationRequired variant should format correctly: {auth_err}"
    );

    let forbidden_err = SubscriptionError::Forbidden("onOrderCreated".to_string());
    assert!(
        format!("{forbidden_err}").contains("Not authorized"),
        "Forbidden variant should format correctly: {forbidden_err}"
    );
}

mod change_spine_envelope_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable
    use super::super::{ChangeSpineEnvelope, SubscriptionEvent, SubscriptionOperation};

    #[test]
    fn serializes_camel_case_and_omits_none_fields() {
        let env = ChangeSpineEnvelope {
            actor_type:     Some("ai_agent".to_string()),
            acting_for:     None,
            schema_version: Some("v3".to_string()),
            tenant_id:      None,
            duration_ms:    Some(12),
            seq:            Some(42),
        };
        let v = serde_json::to_value(&env).unwrap();
        assert_eq!(v["actorType"], "ai_agent");
        assert_eq!(v["schemaVersion"], "v3");
        assert_eq!(v["durationMs"], 12);
        assert_eq!(v["seq"], 42);
        // None fields are omitted entirely (not serialized as null).
        let obj = v.as_object().unwrap();
        assert!(!obj.contains_key("actingFor"), "None acting_for is omitted");
        assert!(!obj.contains_key("tenantId"), "None tenant_id is omitted");
    }

    #[test]
    fn is_empty_distinguishes_stamped_from_unstamped() {
        assert!(ChangeSpineEnvelope::default().is_empty());
        let env = ChangeSpineEnvelope {
            actor_type: Some("system_job".to_string()),
            ..Default::default()
        };
        assert!(!env.is_empty());
    }

    #[test]
    fn with_change_spine_attaches_envelope_to_event() {
        let env = ChangeSpineEnvelope {
            actor_type: Some("human_user".to_string()),
            ..Default::default()
        };
        let event = SubscriptionEvent::new(
            "Order",
            "ord_1",
            SubscriptionOperation::Update,
            serde_json::json!({"id": "ord_1"}),
        )
        .with_change_spine(env);
        assert_eq!(
            event.change_spine.expect("envelope attached").actor_type.as_deref(),
            Some("human_user")
        );
    }
}

mod protocol_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable
    use super::super::protocol::*;

    #[test]
    fn test_client_message_type_parsing() {
        assert_eq!(
            ClientMessageType::from_str("connection_init"),
            Some(ClientMessageType::ConnectionInit)
        );
        assert_eq!(ClientMessageType::from_str("subscribe"), Some(ClientMessageType::Subscribe));
        assert_eq!(ClientMessageType::from_str("invalid"), None);
    }

    #[test]
    fn test_server_message_connection_ack() {
        let msg = ServerMessage::connection_ack(None);
        assert_eq!(msg.message_type, "connection_ack");
        assert!(msg.id.is_none());

        let json = msg.to_json().unwrap();
        assert!(json.contains("connection_ack"));
    }

    #[test]
    fn test_server_message_next() {
        let data = serde_json::json!({"orderCreated": {"id": "ord_123"}});
        let msg = ServerMessage::next("op_1", data);

        assert_eq!(msg.message_type, "next");
        assert_eq!(msg.id, Some("op_1".to_string()));

        let json = msg.to_json().unwrap();
        assert!(json.contains("next"));
        assert!(json.contains("op_1"));
        assert!(json.contains("orderCreated"));
    }

    #[test]
    fn next_with_extensions_carries_data_and_extensions() {
        // The next payload must be the graphql-transport-ws ExecutionResult shape:
        // { data, extensions } — data untouched, envelope under extensions (#425).
        let data = serde_json::json!({ "orderUpdated": { "id": "ord_7" } });
        let extensions = serde_json::json!({ "changeSpine": { "actorType": "human_user" } });
        let msg = ServerMessage::next_with_extensions("op_2", data, extensions);

        assert_eq!(msg.message_type, "next");
        assert_eq!(msg.id, Some("op_2".to_string()));
        let payload = msg.payload.expect("next message has a payload");
        assert_eq!(payload["data"]["orderUpdated"]["id"], "ord_7");
        assert_eq!(payload["extensions"]["changeSpine"]["actorType"], "human_user");
    }

    #[test]
    fn test_server_message_error() {
        let errors = vec![GraphQLError::with_code(
            "Subscription not found",
            "SUBSCRIPTION_NOT_FOUND",
        )];
        let msg = ServerMessage::error("op_1", errors);

        assert_eq!(msg.message_type, "error");
        let json = msg.to_json().unwrap();
        assert!(json.contains("Subscription not found"));
    }

    #[test]
    fn test_server_message_complete() {
        let msg = ServerMessage::complete("op_1");

        assert_eq!(msg.message_type, "complete");
        assert_eq!(msg.id, Some("op_1".to_string()));
        assert!(msg.payload.is_none());
    }

    #[test]
    fn test_client_message_parsing() {
        let json = r#"{
            "type": "subscribe",
            "id": "op_1",
            "payload": {
                "query": "subscription { orderCreated { id } }"
            }
        }"#;

        let msg: ClientMessage = serde_json::from_str(json).unwrap();
        assert_eq!(msg.parsed_type(), Some(ClientMessageType::Subscribe));
        assert_eq!(msg.id, Some("op_1".to_string()));

        let payload = msg.subscription_payload().unwrap();
        assert!(payload.query.contains("orderCreated"));
    }

    #[test]
    fn test_close_codes() {
        assert_eq!(CloseCode::Normal.code(), 1000);
        assert_eq!(CloseCode::Unauthorized.code(), 4401);
        assert_eq!(CloseCode::SubscriberAlreadyExists.code(), 4409);
    }

    #[test]
    fn test_graphql_error() {
        let error = GraphQLError::with_code("Test error", "TEST_ERROR");
        assert_eq!(error.message, "Test error");
        assert!(error.extensions.is_some());

        let json = serde_json::to_string(&error).unwrap();
        assert!(json.contains("TEST_ERROR"));
    }
}

/// #611 (hot-reload, layer 2): a live subscription's server-owned RLS conditions can
/// be swapped in place, and delivery matching honours the new boundary on the very
/// next event — no reconnect required.
#[tokio::test]
async fn update_rls_conditions_applies_to_the_next_delivered_event() {
    let mut planned = Planned::new(
        create_test_schema(),
        &[serde_json::json!({"id": "order-1", "owner_id": "bob"})],
    );

    let sub_id = planned
        .subscribe_with_rls(
            "OrderCreated",
            serde_json::json!({}),
            serde_json::json!({}),
            "conn-611",
            vec![("owner_id".to_string(), serde_json::json!("alice"))],
        )
        .unwrap();

    let bob_event = || {
        SubscriptionEvent::new(
            "Order",
            "order-1",
            SubscriptionOperation::Create,
            serde_json::json!({"id": "order-1", "owner_id": "bob"}),
        )
    };

    // Scoped to alice: bob's row must not match.
    assert_eq!(
        planned.delivered(bob_event()).await,
        0,
        "alice-scoped sub must not see bob's row"
    );

    // The policy behind the subscription changes (hot-reload): re-derive to bob.
    planned
        .manager
        .update_rls_conditions(sub_id, vec![("owner_id".to_string(), serde_json::json!("bob"))])
        .unwrap();
    assert_eq!(
        planned.delivered(bob_event()).await,
        1,
        "the swapped-in conditions must apply to the next event"
    );
}

/// #611: updating a subscription that no longer exists reports `NotActive` so the
/// caller can treat it as already-gone instead of silently succeeding.
#[test]
fn update_rls_conditions_on_a_gone_subscription_is_an_error() {
    let schema = Arc::new(create_test_schema());
    let manager = SubscriptionManager::new(schema);
    let result = manager.update_rls_conditions(SubscriptionId::new(), vec![]);
    assert!(matches!(result, Err(SubscriptionError::NotActive(_))));
}

// =========================================================================
// #1262 — a filter reference that no client variable can satisfy
// =========================================================================

/// Build a subscription that declares `orderId` and filters on `filter_key`.
///
/// When `filter_key` is `"orderId"` the reference resolves; anything else dangles.
fn subscription_filtering_on(filter_key: &str) -> SubscriptionDefinition {
    use std::collections::HashMap;

    use crate::schema::{ArgumentDefinition, FieldType, SubscriptionFilter};

    let mut argument_paths = HashMap::new();
    argument_paths.insert(filter_key.to_string(), "/id".to_string());

    SubscriptionDefinition::new("OrderUpdated", "Order")
        .with_topic("order_updated")
        .with_argument(ArgumentDefinition::optional("orderId", FieldType::Id))
        .with_filter(SubscriptionFilter {
            argument_paths,
            static_filters: Vec::new(),
        })
}

fn manager_for(definition: SubscriptionDefinition) -> SubscriptionManager {
    SubscriptionManager::new(Arc::new(CompiledSchema {
        subscriptions: vec![definition],
        ..Default::default()
    }))
}

/// [`manager_for`], its subscribers planned and reading `rows`.
fn planned_for(definition: SubscriptionDefinition, rows: &[serde_json::Value]) -> Planned {
    Planned::new(
        CompiledSchema {
            subscriptions: vec![definition],
            ..Default::default()
        },
        rows,
    )
}

fn order_row(id: &str) -> serde_json::Value {
    serde_json::json!({"id": id})
}

fn order_event(id: &str) -> SubscriptionEvent {
    SubscriptionEvent::new(
        "Order",
        id,
        SubscriptionOperation::Update,
        serde_json::json!({"id": id}),
    )
}

/// The defect: the client sends `orderId` because that is the name the schema it
/// generated against declares, the filter is keyed by `no_such_argument`, the lookup
/// misses, and the condition contributes **nothing** — so the subscription that asked
/// to filter received every event on its topic.
///
/// A filter that matches nothing and a filter that matches everything are the same
/// thing at that lookup, which is why this cannot be resolved by looking at the
/// delivered events. It is refused at subscribe instead.
#[tokio::test]
async fn a_filter_naming_an_undeclared_argument_is_refused_at_subscribe() {
    let mut planned =
        planned_for(subscription_filtering_on("no_such_argument"), &[order_row("ord_999")]);

    let result = planned.subscribe(
        "OrderUpdated",
        serde_json::json!({}),
        serde_json::json!({"orderId": "ord_123"}),
        "conn_1",
    );

    let err = result.expect_err("a subscription whose filter cannot be applied must be refused");
    let message = err.to_string();
    assert!(
        message.contains("no_such_argument"),
        "the refusal names the reference: {message}"
    );
    assert!(message.contains("orderId"), "the refusal names what is declared: {message}");

    // And the consequence the refusal exists to prevent: an event the filter excludes
    // reaches nobody. Before the refusal this published to the subscriber.
    assert_eq!(
        planned.delivered(order_event("ord_999")).await,
        0,
        "an event outside the requested filter must reach no subscriber"
    );
}

/// The positive control. Without it the refusal above could be produced by a check
/// that refuses every filtered subscription, and nothing here would notice.
#[tokio::test]
async fn a_filter_naming_a_declared_argument_still_subscribes_and_still_filters() {
    let mut planned = planned_for(
        subscription_filtering_on("orderId"),
        &[order_row("ord_123"), order_row("ord_999")],
    );

    planned
        .subscribe(
            "OrderUpdated",
            serde_json::json!({}),
            serde_json::json!({"orderId": "ord_123"}),
            "conn_1",
        )
        .expect("a resolvable filter reference must subscribe");

    assert_eq!(
        planned.delivered(order_event("ord_123")).await,
        1,
        "the matching event delivers"
    );
    assert_eq!(planned.delivered(order_event("ord_999")).await, 0, "the other event does not");
}

/// A **declared** argument the client omits is not the same defect, and must keep
/// working: a nullable argument left out means "do not filter on this one". The
/// runtime skips that condition by design, and that skip is the behaviour the
/// dangling reference was borrowing.
#[tokio::test]
async fn a_declared_argument_the_client_omits_still_means_no_filter() {
    let mut planned = planned_for(subscription_filtering_on("orderId"), &[order_row("ord_999")]);

    planned
        .subscribe("OrderUpdated", serde_json::json!({}), serde_json::json!({}), "conn_1")
        .expect("omitting an optional argument is not an error");

    assert_eq!(
        planned.delivered(order_event("ord_999")).await,
        1,
        "an unsupplied optional filter argument must not filter anything out"
    );
}

/// `filter_fields` expands into `argument_paths` at subscribe time, so a name there
/// is a variable lookup too and dangles exactly the same way. The check runs against
/// the post-expansion set.
#[test]
fn a_filter_fields_entry_naming_an_undeclared_argument_is_refused() {
    use crate::schema::{ArgumentDefinition, FieldType};

    let mut def = SubscriptionDefinition::new("OrderCreated", "Order")
        .with_topic("order_created")
        .with_argument(ArgumentDefinition::optional("userId", FieldType::Id));
    def.filter_fields = vec!["userId".to_string(), "tenant_id".to_string()];

    let planned = planned_for(def, &[]);

    let err = planned
        .subscribe(
            "OrderCreated",
            serde_json::json!({}),
            serde_json::json!({"userId": "usr_1", "tenant_id": "t_1"}),
            "conn_1",
        )
        .expect_err("a dangling filter_fields entry must be refused like any other");
    assert!(
        err.to_string().contains("tenant_id"),
        "the refusal names the dangling entry: {err}"
    );
}

/// #1614: a subscription's argument is adjudicated as a query field's is: a null item of a
/// `[T!]` argument is refused at subscribe, whether written inline or passed in a variable,
/// and a `[T]` argument takes one.
#[test]
fn a_null_item_at_a_non_null_list_argument_is_refused_at_subscribe() {
    use crate::schema::{ArgumentDefinition, FieldType};

    let manager = manager_for(
        SubscriptionDefinition::new("OrdersUpdated", "Order")
            .with_topic("order_updated")
            .with_argument(ArgumentDefinition::optional("ids", FieldType::list(FieldType::Id)))
            .with_argument(ArgumentDefinition::optional(
                "tags",
                FieldType::list_of_nullable(FieldType::String),
            )),
    );
    let arguments = |document: &str, variables: serde_json::Value| {
        let parsed = crate::graphql::parse_query(document).unwrap();
        manager.subscription_arguments(&parsed, Some(&variables))
    };

    let inline = arguments(
        r#"subscription { OrdersUpdated(ids: ["a", null]) { id } }"#,
        serde_json::json!({}),
    );
    let variable = arguments(
        "subscription($i: [ID!]) { OrdersUpdated(ids: $i) { id } }",
        serde_json::json!({ "i": [null] }),
    );
    // Declared with nullable items, the variable is refused before any value is read
    // (§ 5.8.5): the document says a null may arrive where none is accepted.
    let declared_nullable = arguments(
        "subscription($i: [ID]) { OrdersUpdated(ids: $i) { id } }",
        serde_json::json!({ "i": ["a"] }),
    );
    let loose =
        arguments("subscription { OrdersUpdated(tags: [null]) { id } }", serde_json::json!({}));

    let refused = |result: &crate::error::Result<serde_json::Value>, at: &str| {
        assert!(
            matches!(result, Err(crate::error::FraiseQLError::Validation { message, .. })
                if message.contains(at)),
            "expected the null item at `{at}` refused: {result:?}"
        );
    };
    refused(&inline, "ids[1]");
    refused(&variable, "ids[0]");
    refused(&declared_nullable, "is declared as `[ID]` but is used for argument `ids`");
    assert_eq!(loose.unwrap(), serde_json::json!({ "tags": [null] }));
}

/// A subscription's list argument holds each item to its type, as a query field's does: an
/// item of another type is refused at subscribe, naming the item and the type, never the
/// value.
#[test]
fn a_list_arguments_item_of_another_type_is_refused_at_subscribe() {
    use crate::schema::{ArgumentDefinition, FieldType};

    let manager = manager_for(
        SubscriptionDefinition::new("OrdersUpdated", "Order")
            .with_topic("order_updated")
            .with_argument(ArgumentDefinition::optional("ranks", FieldType::list(FieldType::Int))),
    );
    let arguments = |document: &str| {
        let parsed = crate::graphql::parse_query(document).unwrap();
        manager.subscription_arguments(&parsed, Some(&serde_json::json!({})))
    };

    let refused = arguments(r#"subscription { OrdersUpdated(ranks: [1, "12abc"]) { id } }"#);
    assert!(
        matches!(&refused, Err(crate::error::FraiseQLError::Validation { message, .. })
            if message.contains("`ranks[1]` has type `Int`") && !message.contains("12abc")),
        "{refused:?}"
    );
    assert_eq!(
        arguments("subscription { OrdersUpdated(ranks: [1, 2]) { id } }").unwrap(),
        serde_json::json!({ "ranks": [1, 2] })
    );
}

/// Timestamps are written as stored documents hold them today: the fraction padded to
/// `.120` / `.500`, none at a whole second, and a `Z` suffix. A document read and written
/// again keeps those bytes; webhooks, idempotency keys and JSONB comparisons depend on them.
mod stored_time_format {
    use crate::runtime::subscription::types::SubscriptionEvent;

    #[test]
    fn a_subscription_event_keeps_its_stored_timestamp() {
        let doc = serde_json::json!({"event_id":"e1","entity_type":"Order","entity_id":"1","operation":"CREATE","timestamp":"2025-11-20T12:00:00.120Z","sequence_number":1,"data":{}});
        let read: SubscriptionEvent =
            serde_json::from_value(doc.clone()).expect("the stored document reads");
        assert_eq!(serde_json::to_value(&read).expect("it writes"), doc);
    }
}

/// § 5.8.5 at a subscription: a variable is declared at a type its position can take, at the
/// argument and at an item of a list written there.
#[test]
fn a_subscriptions_variable_is_held_to_its_position() {
    use crate::schema::{ArgumentDefinition, FieldType};

    let manager = manager_for(
        SubscriptionDefinition::new("OrdersUpdated", "Order")
            .with_topic("order_updated")
            .with_argument(ArgumentDefinition::optional("rank", FieldType::Int))
            .with_argument(ArgumentDefinition::optional("ranks", FieldType::list(FieldType::Int))),
    );
    let arguments = |document: &str| {
        let parsed = crate::graphql::parse_query(document).unwrap();
        manager.subscription_arguments(&parsed, Some(&serde_json::json!({"r": 2})))
    };

    for (document, position) in [
        (
            "subscription($r: String) { OrdersUpdated(rank: $r) { id } }",
            "for argument `rank`",
        ),
        (
            "subscription($r: String) { OrdersUpdated(ranks: [1, $r]) { id } }",
            "at `ranks[1]`",
        ),
    ] {
        let refused = arguments(document);
        assert!(
            matches!(&refused, Err(crate::error::FraiseQLError::Validation { message, .. })
                if message.contains("Variable `$r` is declared as `String` but is used")
                    && message.contains(position)),
            "{document}: {refused:?}"
        );
    }
    // `ranks` publishes its items non-null, so the variable that fits one is `Int!`.
    assert!(arguments("subscription($r: Int!) { OrdersUpdated(ranks: [1, $r]) { id } }").is_ok());
}
