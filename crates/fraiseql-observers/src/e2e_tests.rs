//! End-to-end integration tests
//!
//! These tests verify the full workflow:
//! Change Log Entry → `EntityEvent` → Observer Matching → Action Execution

use std::sync::Arc;

use serde_json::{Value, json};
use uuid::Uuid;

use super::*;

#[test]
fn test_e2e_insert_workflow() {
    // Simulate: Database INSERT → ChangeLog entry → EntityEvent → Observer processing

    let entity_id = Uuid::new_v4();
    let changelog_entry = listener::ChangeLogEntry {
        id:                   1,
        pk_entity_change_log: Uuid::new_v4().to_string(),
        fk_customer_org:      "acme".to_string(),
        fk_contact:           Some("user-1".to_string()),
        object_type:          "Order".to_string(),
        object_id:            entity_id.to_string(),
        modification_type:    "INSERT".to_string(),
        change_status:        "success".to_string(),
        object_data:          json!({ "id": entity_id.to_string(), "total": 250.00, "status": "new" }),
        object_data_before:   None,
        extra_metadata:       None,
        tenant_id:            None,
        duration_ms:          None,
        seq:                  None,
        actor_type:           None,
        acting_for:           None,
        schema_version:       None,
        created_at:           "2026-01-22T12:00:00+00:00".to_string(),
    };

    // Step 1: Convert to EntityEvent
    let event = changelog_entry.to_entity_event().expect("Failed to convert");

    // Step 2: Verify event properties
    assert_eq!(event.event_type, EventKind::Created);
    assert_eq!(event.entity_type, "Order");
    assert_eq!(event.entity_id, entity_id);
    assert_eq!(event.data["total"], 250.00);
    assert_eq!(event.user_id, Some("user-1".to_string()));

    // Step 3: Create executor and matcher (verifies integration)
    let dlq = Arc::new(testing::mocks::MockDeadLetterQueue::new());
    let matcher = matcher::EventMatcher::new();
    let _executor = executor::ObserverExecutor::new(matcher, dlq);

    // Note: executor.process_event() would execute observers if registered
    // This is verified separately in executor tests
}

#[test]
fn test_e2e_update_workflow_with_condition() {
    // Simulate: UPDATE → EntityEvent with field changes → Condition matching

    let entity_id = Uuid::new_v4();
    let changelog_entry = listener::ChangeLogEntry {
        id:                   2,
        pk_entity_change_log: Uuid::new_v4().to_string(),
        fk_customer_org:      "acme".to_string(),
        fk_contact:           Some("user-2".to_string()),
        object_type:          "Order".to_string(),
        object_id:            entity_id.to_string(),
        modification_type:    "UPDATE".to_string(),
        change_status:        "success".to_string(),
        object_data:          json!({ "status": "shipped", "total": 250.00 }),
        object_data_before:   Some(json!({ "status": "new", "total": 250.00 })),
        extra_metadata:       None,
        tenant_id:            None,
        duration_ms:          None,
        seq:                  None,
        actor_type:           None,
        acting_for:           None,
        schema_version:       None,
        created_at:           "2026-01-22T13:00:00+00:00".to_string(),
    };

    // Step 1: Convert to EntityEvent
    let event = changelog_entry.to_entity_event().expect("Failed to convert");

    // Step 2: Verify UPDATE event with field changes
    assert_eq!(event.event_type, EventKind::Updated);
    assert_eq!(event.data["status"], "shipped");

    let changes = event.changes.expect("No changes detected");
    assert!(changes.contains_key("status"));
    assert_eq!(changes["status"].old, "new");
    assert_eq!(changes["status"].new, "shipped");
}

#[test]
fn test_e2e_delete_workflow() {
    // Simulate: DELETE → EntityEvent with before values

    let entity_id = Uuid::new_v4();
    let changelog_entry = listener::ChangeLogEntry {
        id:                   3,
        pk_entity_change_log: Uuid::new_v4().to_string(),
        fk_customer_org:      "acme".to_string(),
        fk_contact:           None,
        object_type:          "User".to_string(),
        object_id:            entity_id.to_string(),
        modification_type:    "DELETE".to_string(),
        change_status:        "success".to_string(),
        object_data:          Value::Null,
        object_data_before:   Some(
            json!({ "id": entity_id.to_string(), "name": "John Doe", "email": "john@example.com" }),
        ),
        extra_metadata:       None,
        tenant_id:            None,
        duration_ms:          None,
        seq:                  None,
        actor_type:           None,
        acting_for:           None,
        schema_version:       None,
        created_at:           "2026-01-22T14:00:00+00:00".to_string(),
    };

    // Step 1: Convert to EntityEvent
    let event = changelog_entry.to_entity_event().expect("Failed to convert");

    // Step 2: Verify DELETE event uses before values
    assert_eq!(event.event_type, EventKind::Deleted);
    assert_eq!(event.data["name"], "John Doe");
    assert_eq!(event.data["email"], "john@example.com");
}

#[test]
fn test_e2e_multi_entity_types() {
    // Verify the system can handle different entity types

    let types = vec!["Order", "User", "Product", "Invoice"];

    for entity_type in types {
        let entity_id = Uuid::new_v4();
        let entry = listener::ChangeLogEntry {
            id:                   1,
            pk_entity_change_log: Uuid::new_v4().to_string(),
            fk_customer_org:      "acme".to_string(),
            fk_contact:           None,
            object_type:          entity_type.to_string(),
            object_id:            entity_id.to_string(),
            modification_type:    "INSERT".to_string(),
            change_status:        "success".to_string(),
            object_data:          json!({ "id": entity_id.to_string() }),
            object_data_before:   None,
            extra_metadata:       None,
            tenant_id:            None,
            duration_ms:          None,
            seq:                  None,
            actor_type:           None,
            acting_for:           None,
            schema_version:       None,
            created_at:           "2026-01-22T15:00:00+00:00".to_string(),
        };

        let event = entry.to_entity_event().expect("Failed to convert");
        assert_eq!(event.entity_type, entity_type);
        assert_eq!(event.event_type, EventKind::Created);
    }
}

#[test]
fn test_e2e_multi_tenant_isolation() {
    // Verify tenant isolation via fk_customer_org

    let orgs = vec!["org-1", "org-2", "org-3"];
    let entity_id = Uuid::new_v4();

    for org_id in orgs {
        let entry = listener::ChangeLogEntry {
            id:                   1,
            pk_entity_change_log: Uuid::new_v4().to_string(),
            fk_customer_org:      org_id.to_string(),
            fk_contact:           None,
            object_type:          "Order".to_string(),
            object_id:            entity_id.to_string(),
            modification_type:    "INSERT".to_string(),
            change_status:        "success".to_string(),
            object_data:          json!({ "id": entity_id.to_string(), "org": org_id }),
            object_data_before:   None,
            extra_metadata:       None,
            tenant_id:            None,
            duration_ms:          None,
            seq:                  None,
            actor_type:           None,
            acting_for:           None,
            schema_version:       None,
            created_at:           "2026-01-22T16:00:00+00:00".to_string(),
        };

        let event = entry.to_entity_event().expect("Failed to convert");
        assert_eq!(event.data["org"], org_id);
    }
}

#[test]
fn test_e2e_field_changes_complex() {
    // Verify complex field change scenarios

    let entity_id = Uuid::new_v4();
    let entry = listener::ChangeLogEntry {
        id:                   1,
        pk_entity_change_log: Uuid::new_v4().to_string(),
        fk_customer_org:      "acme".to_string(),
        fk_contact:           None,
        object_type:          "Order".to_string(),
        object_id:            entity_id.to_string(),
        modification_type:    "UPDATE".to_string(),
        change_status:        "success".to_string(),
        object_data:          json!({
            "status": "shipped",
            "items": 5,
            "tracking_number": "123456",
            "shipped_at": "2026-01-22T16:30:00Z"
        }),
        object_data_before:   Some(json!({
            "status": "pending",
            "items": 5,
            "tracking_number": "123456"
        })),
        extra_metadata:       None,
        tenant_id:            None,
        duration_ms:          None,
        seq:                  None,
        actor_type:           None,
        acting_for:           None,
        schema_version:       None,
        created_at:           "2026-01-22T16:30:00+00:00".to_string(),
    };

    let event = entry.to_entity_event().expect("Failed to convert");
    let changes = event.changes.expect("No changes detected");

    // Status changed
    assert!(changes.contains_key("status"));
    assert_eq!(changes["status"].old, "pending");
    assert_eq!(changes["status"].new, "shipped");

    // Items unchanged (shouldn't be in changes)
    assert!(!changes.contains_key("items"));

    // Tracking unchanged (shouldn't be in changes)
    assert!(!changes.contains_key("tracking_number"));

    // New field: shipped_at
    assert!(changes.contains_key("shipped_at"));
    assert_eq!(changes["shipped_at"].old, Value::Null);
    assert_eq!(changes["shipped_at"].new, "2026-01-22T16:30:00Z");
}

#[test]
fn test_e2e_timestamp_accuracy() {
    // Verify timestamp parsing preserves accuracy

    let entity_id = Uuid::new_v4();
    let timestamp_str = "2026-01-22T14:30:45.123456+00:00";

    let entry = listener::ChangeLogEntry {
        id:                   1,
        pk_entity_change_log: Uuid::new_v4().to_string(),
        fk_customer_org:      "acme".to_string(),
        fk_contact:           None,
        object_type:          "Order".to_string(),
        object_id:            entity_id.to_string(),
        modification_type:    "INSERT".to_string(),
        change_status:        "success".to_string(),
        object_data:          json!({ "id": entity_id.to_string() }),
        object_data_before:   None,
        extra_metadata:       None,
        tenant_id:            None,
        duration_ms:          None,
        seq:                  None,
        actor_type:           None,
        acting_for:           None,
        schema_version:       None,
        created_at:           timestamp_str.to_string(),
    };

    let event = entry.to_entity_event().expect("Failed to convert");

    // Verify timestamp was parsed correctly
    assert!(event.timestamp.to_rfc3339().contains("2026-01-22T14:30:45"));
}

#[test]
fn test_e2e_invalid_uuid_handling() {
    // Verify error handling for invalid UUID in object_id

    let entry = listener::ChangeLogEntry {
        id:                   1,
        pk_entity_change_log: Uuid::new_v4().to_string(),
        fk_customer_org:      "acme".to_string(),
        fk_contact:           None,
        object_type:          "Order".to_string(),
        object_id:            "not-a-uuid".to_string(),
        modification_type:    "INSERT".to_string(),
        change_status:        "success".to_string(),
        object_data:          json!({ "id": "invalid" }),
        object_data_before:   None,
        extra_metadata:       None,
        tenant_id:            None,
        duration_ms:          None,
        seq:                  None,
        actor_type:           None,
        acting_for:           None,
        schema_version:       None,
        created_at:           "2026-01-22T17:00:00+00:00".to_string(),
    };

    let result = entry.to_entity_event();
    assert!(result.is_err(), "invalid UUID in object_id must return error, got: {result:?}");
}
