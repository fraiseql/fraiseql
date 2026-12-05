use super::*;

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs()
}

// L-state-store-doc: at capacity the store must evict the oldest entry (LRU), not
// reject new authorization flows with a 500.
#[tokio::test]
async fn store_evicts_oldest_at_capacity_instead_of_rejecting() {
    let store = InMemoryStateStore::with_max_states(2);
    let now = now_secs();
    store.store("s1".into(), "p".into(), now + 100).await.unwrap();
    store.store("s2".into(), "p".into(), now + 200).await.unwrap();
    // Third insert at capacity must SUCCEED by evicting the oldest (s1).
    store.store("s3".into(), "p".into(), now + 300).await.unwrap();

    assert_eq!(store.states.len(), 2, "store should stay at capacity, not grow");
    assert!(store.retrieve("s1").await.is_err(), "oldest (s1) should have been evicted");
    assert!(store.retrieve("s3").await.is_ok(), "newest (s3) should be present");
}

/// #788: `retrieve` must reject an entry whose stored expiry is in the past,
/// not return it and leave enforcement solely to the caller. Directly inserts
/// a past-expiry entry (bypassing `store`'s cleanup) to isolate `retrieve`.
#[tokio::test]
async fn retrieve_rejects_an_expired_entry() {
    let store = InMemoryStateStore::new();
    let now = now_secs();
    store.states.insert("stale".into(), ("provider".into(), now - 1));

    assert!(
        matches!(store.retrieve("stale").await, Err(crate::error::AuthError::InvalidState)),
        "an entry whose expiry has passed must be rejected as InvalidState"
    );
}

#[tokio::test]
async fn retrieve_returns_the_real_stored_expiry() {
    let store = InMemoryStateStore::new();
    let now = now_secs();
    store.store("s".into(), "provider".into(), now + 500).await.unwrap();

    let (provider, expiry) = store.retrieve("s").await.expect("valid state");
    assert_eq!(provider, "provider");
    assert_eq!(
        expiry,
        now + 500,
        "the caller must receive the real expiry, not a fabricated one"
    );
}
