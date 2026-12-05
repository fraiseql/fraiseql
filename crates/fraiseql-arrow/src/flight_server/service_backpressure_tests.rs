#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use arrow_flight::FlightData;
use futures::StreamExt;
use tonic::Status;

use super::{FLIGHT_DATA_CHANNEL_BUFFER, spawn_flight_data_stream};

/// F011: when the consumer is slow, the producer must park on
/// `tx.send()` once `FLIGHT_DATA_CHANNEL_BUFFER` messages are in flight
/// rather than continuing to produce ahead.
#[tokio::test]
async fn producer_parks_when_channel_buffer_full() {
    // Total messages exceed the channel buffer by a healthy margin.
    let total = FLIGHT_DATA_CHANNEL_BUFFER + 6;
    let produced = Arc::new(AtomicUsize::new(0));
    let produced_clone = Arc::clone(&produced);

    let stream = spawn_flight_data_stream(move |tx| async move {
        for i in 0..total {
            let msg: std::result::Result<FlightData, Status> = Ok(FlightData {
                data_body: vec![i as u8].into(),
                ..Default::default()
            });
            if tx.send(msg).await.is_err() {
                return;
            }
            produced_clone.fetch_add(1, Ordering::SeqCst);
        }
    });

    // Pin the stream so we can poll it incrementally.
    let mut stream = Box::pin(stream);

    // Let the producer run ahead as far as the channel allows.
    // ReceiverStream + bounded channel(N) means the producer can
    // enqueue up to N + 1 messages before parking (N in the channel,
    // 1 in the `send()` future).
    tokio::time::sleep(Duration::from_millis(50)).await;

    let ahead = produced.load(Ordering::SeqCst);
    assert!(
        ahead <= FLIGHT_DATA_CHANNEL_BUFFER + 1,
        "producer ran ahead by {ahead} messages (buffer is {FLIGHT_DATA_CHANNEL_BUFFER}); \
             backpressure is not engaged"
    );
    assert!(
        ahead >= FLIGHT_DATA_CHANNEL_BUFFER,
        "producer only produced {ahead} messages before parking; expected to fill the buffer"
    );

    // Consume the stream and verify we receive all messages.
    let mut received = 0_usize;
    while stream.next().await.is_some() {
        received += 1;
    }
    assert_eq!(received, total);
    assert_eq!(produced.load(Ordering::SeqCst), total);
}

/// If the consumer drops the stream, the producer must terminate cleanly
/// without leaking the spawned task.
#[tokio::test]
async fn producer_exits_when_consumer_drops() {
    let produced = Arc::new(AtomicUsize::new(0));
    let produced_clone = Arc::clone(&produced);

    let stream = spawn_flight_data_stream(move |tx| async move {
        for i in 0..1_000_usize {
            let msg: std::result::Result<FlightData, Status> = Ok(FlightData {
                data_body: vec![(i % 256) as u8].into(),
                ..Default::default()
            });
            if tx.send(msg).await.is_err() {
                return;
            }
            produced_clone.fetch_add(1, Ordering::SeqCst);
        }
    });

    let mut stream = Box::pin(stream);

    // Pull two messages, then drop the consumer.
    for _ in 0..2 {
        stream.next().await.unwrap().unwrap();
    }
    drop(stream);

    // Give the producer task a moment to observe the channel close
    // and exit.
    tokio::time::sleep(Duration::from_millis(50)).await;

    // The producer should not have iterated the full 1000 items.
    let final_count = produced.load(Ordering::SeqCst);
    assert!(
        final_count < 1_000,
        "producer kept running after consumer dropped (produced {final_count})"
    );
}
