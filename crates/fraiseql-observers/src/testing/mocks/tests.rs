use serde_json::json;

use super::*;
use crate::event::EventKind;

#[tokio::test]
async fn test_mock_event_source() {
    let event1 =
        EntityEvent::new(EventKind::Created, "Order".to_string(), Uuid::new_v4(), json!({"id": 1}));
    let event2 =
        EntityEvent::new(EventKind::Updated, "Order".to_string(), Uuid::new_v4(), json!({"id": 2}));

    let mut source = MockEventSource::new(vec![event1.clone(), event2.clone()]);

    let e1 = source.next_event().await;
    assert!(e1.is_some());
    assert_eq!(e1.unwrap().data["id"], 1);

    let e2 = source.next_event().await;
    assert!(e2.is_some());
    assert_eq!(e2.unwrap().data["id"], 2);

    let e3 = source.next_event().await;
    assert!(e3.is_none());
}

#[tokio::test]
async fn test_mock_action_executor_success() {
    let executor = MockActionExecutor::new();

    let event =
        EntityEvent::new(EventKind::Created, "Order".to_string(), Uuid::new_v4(), json!({}));

    let action = ActionConfig::Email {
        to:               Some("user@example.com".to_string()),
        to_template:      None,
        subject:          Some("Test".to_string()),
        subject_template: None,
        body_template:    Some("Body".to_string()),
        reply_to:         None,
    };

    let result = executor.execute(&event, &action).await;
    result.unwrap_or_else(|e| panic!("expected Ok from mock executor: {e}"));
    assert_eq!(executor.execution_count(), 1);
}

#[tokio::test]
async fn test_mock_action_executor_failure() {
    let executor = MockActionExecutor::new();
    executor.set_should_fail(true, Some("Test failure".to_string()));

    let event =
        EntityEvent::new(EventKind::Created, "Order".to_string(), Uuid::new_v4(), json!({}));

    let action = ActionConfig::Email {
        to:               Some("user@example.com".to_string()),
        to_template:      None,
        subject:          Some("Test".to_string()),
        subject_template: None,
        body_template:    Some("Body".to_string()),
        reply_to:         None,
    };

    let result = executor.execute(&event, &action).await;
    assert!(
        matches!(result, Err(ObserverError::ActionExecutionFailed { .. })),
        "should_fail executor must return ActionExecutionFailed, got: {result:?}"
    );
}

#[tokio::test]
async fn test_mock_dlq() {
    let dlq = MockDeadLetterQueue::new();

    let event =
        EntityEvent::new(EventKind::Created, "Order".to_string(), Uuid::new_v4(), json!({}));

    let action = ActionConfig::Email {
        to:               Some("user@example.com".to_string()),
        to_template:      None,
        subject:          Some("Test".to_string()),
        subject_template: None,
        body_template:    Some("Body".to_string()),
        reply_to:         None,
    };

    let id = dlq.push(event, action, "Error".to_string()).await.unwrap();

    assert_eq!(dlq.item_count(), 1);

    let items = dlq.get_pending(10).await.unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id, id);

    dlq.mark_success(id).await.unwrap();
    assert_eq!(dlq.item_count(), 0);
}

#[test]
fn test_mock_template_renderer_substitution() {
    let data = json!({"name": "John", "total": 100});
    let template = "Hello {{ name }}, your total is {{ total }}";

    let result = MockTemplateRenderer::simple_substitute(template, &data);
    assert_eq!(result, "Hello John, your total is 100");
}
