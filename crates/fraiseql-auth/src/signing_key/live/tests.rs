#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable

use std::{collections::VecDeque, sync::Arc};

use serde_json::json;
use tokio::sync::Notify;

use super::*;
use crate::signing_key::SigningKey;

const NOW: u64 = 1_800_000_000;

/// One read of the table: the `kid`s it publishes, and whether it waits for the test.
struct Load {
    kids: &'static [&'static str],
    hold: Option<Hold>,
}

/// A read that tells the test it started, then waits until the test releases it.
#[derive(Clone)]
struct Hold {
    started: Arc<Notify>,
    release: Arc<Notify>,
}

impl Hold {
    fn new() -> Self {
        Self {
            started: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        }
    }
}

/// A table whose reads answer in the order the test scripted them.
struct ScriptedStore {
    loads: Mutex<VecDeque<Load>>,
}

impl ScriptedStore {
    fn new(loads: impl IntoIterator<Item = Load>) -> Self {
        Self {
            loads: Mutex::new(loads.into_iter().collect()),
        }
    }
}

fn publishing(kids: &[&str]) -> KeyRing {
    KeyRing {
        active:    SigningKey::generate().unwrap().0,
        published: kids.iter().map(|kid| json!({ "kid": kid })).collect(),
    }
}

impl RingStore for ScriptedStore {
    async fn load(&self, _now: u64, _publish_window_secs: u64) -> Result<KeyRing> {
        let load = self.loads.lock().unwrap().pop_front();
        let Some(load) = load else {
            panic!("a read the test did not script");
        };
        if let Some(hold) = load.hold {
            hold.started.notify_one();
            hold.release.notified().await;
        }
        Ok(publishing(load.kids))
    }

    fn ensure_active(&self, _now: u64) -> impl Future<Output = Result<Option<String>>> + Send {
        std::future::ready(Ok(None))
    }

    fn sweep(
        &self,
        _now: u64,
        _publish_window_secs: u64,
    ) -> impl Future<Output = Result<u64>> + Send {
        std::future::ready(Ok(0))
    }
}

fn ring(loads: impl IntoIterator<Item = Load>) -> Arc<LiveKeyRing<ScriptedStore>> {
    Arc::new(LiveKeyRing::new(ScriptedStore::new(loads), 60, 60, Duration::from_secs(3600)))
}

#[tokio::test]
async fn an_invalidation_during_a_read_is_not_undone_by_it() {
    let hold = Hold::new();
    let ring = ring([
        Load {
            kids: &["a"],
            hold: None,
        },
        // Read before the table changed, and landing after the invalidation.
        Load {
            kids: &["a"],
            hold: Some(hold.clone()),
        },
        Load {
            kids: &["b"],
            hold: None,
        },
    ]);
    ring.reload(NOW).await.unwrap();

    let in_flight = tokio::spawn({
        let ring = Arc::clone(&ring);
        async move { ring.reload(NOW).await }
    });
    hold.started.notified().await;
    ring.invalidate();
    hold.release.notify_one();
    in_flight.await.unwrap().unwrap();

    assert_eq!(
        ring.published_key("a", NOW).await.unwrap(),
        None,
        "the lookup after the invalidation re-reads the table"
    );
}

#[tokio::test]
async fn an_older_read_landing_last_does_not_replace_a_newer_one() {
    let hold = Hold::new();
    let ring = ring([
        Load {
            kids: &["old"],
            hold: Some(hold.clone()),
        },
        Load {
            kids: &["new"],
            hold: None,
        },
    ]);

    let older = tokio::spawn({
        let ring = Arc::clone(&ring);
        async move { ring.reload(NOW).await }
    });
    hold.started.notified().await;
    ring.reload(NOW).await.unwrap();
    hold.release.notify_one();
    older.await.unwrap().unwrap();

    let held = ring.current().unwrap();
    assert!(held.published_key("new").is_some(), "the newer read is held");
    assert!(held.published_key("old").is_none(), "the older read is not");
}

#[tokio::test]
async fn overlapping_reads_with_no_invalidation_each_land_in_turn() {
    let (first, second) = (Hold::new(), Hold::new());
    let ring = ring([
        Load {
            kids: &["a"],
            hold: None,
        },
        Load {
            kids: &["a"],
            hold: Some(first.clone()),
        },
        Load {
            kids: &["a"],
            hold: Some(second.clone()),
        },
    ]);
    ring.reload(NOW).await.unwrap();
    ring.invalidate();

    let spawn_read = |at: u64| {
        let ring = Arc::clone(&ring);
        tokio::spawn(async move { ring.reload(at).await })
    };
    // Each read starts before the one before it lands: there is always one in flight.
    let one = spawn_read(NOW + 100);
    first.started.notified().await;
    let two = spawn_read(NOW + 200);
    second.started.notified().await;
    first.release.notify_one();
    one.await.unwrap().unwrap();

    assert!(
        ring.signing_ring(NOW + 150).is_ok(),
        "the first read to land is held: the ring signs from it"
    );
    assert_eq!(
        ring.published_key("a", NOW + 150).await.unwrap(),
        Some(json!({ "kid": "a" })),
        "and it answers without reading the table again"
    );

    second.release.notify_one();
    two.await.unwrap().unwrap();
    assert!(ring.signing_ring(NOW + 250).is_ok(), "the next read to land is held in turn");
}
