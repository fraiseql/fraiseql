//! A stream sends a row's state once, however many changes to the row read it.

#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

use std::{sync::Arc, time::Duration};

use fraiseql_core::{
    db::types::JsonbValue,
    runtime::{Executor, subscription::SubscriptionOperation},
    schema::{CompiledSchema, FieldDefinition, FieldType, TypeDefinition},
};
use fraiseql_test_utils::failing_adapter::FailingAdapter;
use futures::StreamExt as _;

use super::{BridgeEvent, Feed, StreamReader, served_frames};
use crate::middleware::stream_auth::{StreamAuthGuard, StreamPrincipal};

/// Row `o1` of `v_order`, its `status` as given.
fn order(status: &str) -> JsonbValue {
    JsonbValue::new(serde_json::json!({"id": "o1", "status": status}))
}

/// An anonymous reader of `Order { id status }`, reading through `reads`.
fn reader(reads: FailingAdapter) -> StreamReader {
    let mut schema = CompiledSchema::new();
    schema.types.push(TypeDefinition {
        fields: vec![
            FieldDefinition::new("id", FieldType::Id),
            FieldDefinition::nullable("status", FieldType::String),
        ],
        ..TypeDefinition::new("Order", "v_order")
    });
    schema.build_indexes();
    let executor = Arc::new(Executor::new(schema, Arc::new(reads)));
    let principal = StreamPrincipal::new(StreamAuthGuard::new(None, None, None), None);
    StreamReader::new(principal, executor, "Order".to_string())
}

/// Two writes to a row land before either change is served, so both reads return the
/// second write's state: the stream sends it once, then the next state the row takes.
#[tokio::test(start_paused = true)]
async fn a_rows_state_is_not_sent_twice_in_a_row() {
    let reads = FailingAdapter::new().with_response("v_order", vec![order("paid")]);
    let writes = reads.clone();
    // The feed is pulled one change at a time, after the one before it is served: the
    // third write lands after the second change is read.
    let feed = futures::stream::iter(0..3)
        .map(move |i| {
            if i == 2 {
                writes.set_response("v_order", vec![order("shipped")]);
            }
            Feed::Event(Box::new(BridgeEvent::new(
                "Order",
                "o1",
                SubscriptionOperation::Update,
                serde_json::json!({"id": "o1"}),
            )))
        })
        .chain(futures::stream::pending());
    let frames: Vec<String> = served_frames(feed, Duration::from_secs(3600), reader(reads))
        .take(2)
        .map(|frame| format!("{frame:?}"))
        .collect()
        .await;
    assert!(frames[0].contains("paid"), "{frames:?}");
    assert!(
        frames[1].contains("shipped"),
        "the next state, not the same one again: {frames:?}"
    );
}
