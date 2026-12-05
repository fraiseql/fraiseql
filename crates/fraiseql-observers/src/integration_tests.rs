use serde_json::json;
use uuid::Uuid;

use super::*;

#[test]
fn test_entity_event_creation() {
    let event = EntityEvent::new(
        EventKind::Created,
        "Order".to_string(),
        Uuid::new_v4(),
        json!({"total": 100}),
    );

    assert_eq!(event.event_type, EventKind::Created);
    assert_eq!(event.entity_type, "Order");
    assert_eq!(event.data["total"], 100);
}

#[test]
fn test_observer_error_codes() {
    let err = ObserverError::ActionExecutionFailed {
        reason: "timeout".to_string(),
    };

    assert!(err.is_transient());
    assert_eq!(err.code(), ObserverErrorCode::ActionExecutionFailed);
}

#[test]
fn test_webhook_action_validation() {
    let invalid = ActionConfig::Webhook {
        url:                None,
        url_env:            None,
        method:             None,
        headers:            std::collections::HashMap::new(),
        body_template:      None,
        signing_secret:     None,
        signing_secret_env: None,
        headers_env:        std::collections::HashMap::new(),
    };

    assert!(
        invalid.validate().is_err(),
        "webhook with no url must return error, got: {:?}",
        invalid.validate()
    );

    let valid = ActionConfig::Webhook {
        url:                Some("https://example.com".to_string()),
        url_env:            None,
        method:             None,
        headers:            std::collections::HashMap::new(),
        body_template:      Some("{}".to_string()),
        signing_secret:     None,
        signing_secret_env: None,
        headers_env:        std::collections::HashMap::new(),
    };

    valid
        .validate()
        .unwrap_or_else(|e| panic!("expected Ok for valid webhook config: {e}"));
}

#[test]
fn test_retry_config_defaults() {
    let config = RetryConfig::default();
    assert_eq!(config.max_attempts, 3);
    assert_eq!(config.initial_delay_ms, 1000);
    assert_eq!(config.max_delay_ms, 60000);
}
