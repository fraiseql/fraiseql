use std::{sync::Arc, time::Duration};

use axum::response::sse::Event as SseEvent;
use fraiseql_core::{
    runtime::Executor,
    schema::{CompiledSchema, FieldDefinition, FieldType, TypeDefinition},
};
use fraiseql_test_utils::failing_adapter::FailingAdapter;
use futures::StreamExt as _;

use super::{Feed, StreamReader, served_frames};
use crate::middleware::stream_auth::{StreamAuthGuard, StreamPrincipal};

/// An anonymous reader of `Order`.
fn reader() -> StreamReader {
    let mut schema = CompiledSchema::new();
    schema.types.push(TypeDefinition {
        fields: vec![FieldDefinition::new("id", FieldType::Id)],
        ..TypeDefinition::new("Order", "v_order")
    });
    schema.build_indexes();
    let executor = Arc::new(Executor::new(schema, Arc::new(FailingAdapter::new())));
    let principal = StreamPrincipal::new(StreamAuthGuard::new(None, None, None), None);
    StreamReader::new(principal, executor, "Order".to_string())
}

/// A lag or a replay that could not be completed ends the response after its frame:
/// no ping holds it open.
#[tokio::test(start_paused = true)]
async fn a_terminal_frame_ends_the_response() {
    let feed = futures::stream::iter([Feed::Last(SseEvent::default().event("error"))])
        .chain(futures::stream::pending());
    let served = served_frames(feed, Duration::from_secs(1), reader()).collect::<Vec<_>>();
    let frames = tokio::time::timeout(Duration::from_secs(60), served)
        .await
        .expect("the response ends after its terminal frame");
    assert_eq!(frames.len(), 1, "the terminal frame, and nothing after it");
}
