#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

use std::time::Duration;

use futures::StreamExt as _;
use tokio::time::Instant;

use super::{Feed, Tick, ticks};

const HEARTBEAT: Duration = Duration::from_secs(10);

/// When each of the first `count` pings arrives, measured from the start.
async fn ping_times(
    feed: impl futures::Stream<Item = Feed> + Send + 'static,
    count: usize,
) -> Vec<Duration> {
    let start = Instant::now();
    let mut ticks = Box::pin(ticks(feed, HEARTBEAT));
    let mut times = Vec::new();
    // Bounded in the test's own clock: a ping that never comes fails the test.
    let deadline = HEARTBEAT * (u32::try_from(count).unwrap() + 1);
    while times.len() < count {
        let tick = tokio::time::timeout_at(start + deadline, ticks.next())
            .await
            .expect("a ping is due by then");
        if matches!(tick, Some(Tick::Ping)) {
            times.push(start.elapsed());
        }
    }
    times
}

fn every(period: Duration) -> impl futures::Stream<Item = Feed> + Send + 'static {
    futures::stream::unfold((), move |()| async move {
        tokio::time::sleep(period).await;
        Some((Feed::Last(axum::response::sse::Event::default()), ()))
    })
}

#[tokio::test(start_paused = true)]
async fn an_idle_stream_is_pinged_every_heartbeat() {
    let times = ping_times(futures::stream::pending(), 3).await;
    assert_eq!(times, vec![HEARTBEAT, HEARTBEAT * 2, HEARTBEAT * 3]);
}

#[tokio::test(start_paused = true)]
async fn a_steady_feed_does_not_hold_a_ping_back() {
    let times = ping_times(every(Duration::from_millis(1)), 3).await;
    assert_eq!(times, vec![HEARTBEAT, HEARTBEAT * 2, HEARTBEAT * 3]);
}
