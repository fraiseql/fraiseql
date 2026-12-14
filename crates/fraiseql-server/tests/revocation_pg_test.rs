//! Integration test for the PostgreSQL token-revocation store (#357).
//!
//! Proves the Postgres backend actually persists and checks revoked `jti`s (the
//! server previously silently downgraded `backend = "postgres"` to in-memory).
//! Requires PostgreSQL (`DATABASE_URL`); skips gracefully when unset.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::print_stderr)] // Reason: test code.

use fraiseql_server::token_revocation::{PostgresRevocationStore, RevocationStore};
use sqlx::postgres::PgPoolOptions;

#[tokio::test]
async fn postgres_revocation_store_persists_and_checks_jtis() {
    let Some(database_url) = fraiseql_test_support::try_database_url() else {
        eprintln!(
            "skipping postgres_revocation_store_persists_and_checks_jtis: DATABASE_URL unset"
        );
        return;
    };

    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&database_url)
        .await
        .expect("connect to the warm test PostgreSQL");

    // `new` ensures the backing table exists (idempotent DDL).
    let store = PostgresRevocationStore::new(pool)
        .await
        .expect("PostgresRevocationStore schema creation should succeed");

    // Unique jti so repeated runs against the shared test DB don't collide.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let jti = format!("test-357-{nanos}");

    // A never-seen jti is not revoked.
    assert!(!store.is_revoked(&jti).await.unwrap(), "fresh jti must not be revoked");

    // After revoke with a long TTL it is revoked …
    store.revoke(&jti, 3600).await.unwrap();
    assert!(store.is_revoked(&jti).await.unwrap(), "revoked jti must report revoked");

    // … and revoking again is idempotent (ON CONFLICT), still revoked.
    store.revoke(&jti, 3600).await.unwrap();
    assert!(store.is_revoked(&jti).await.unwrap(), "re-revoke is idempotent");

    // revoke_all_for_user records a per-user epoch (M-revoke-all). A user with no
    // revoke-all has no epoch …
    let sub = format!("user-357-{nanos}");
    assert!(
        store.user_revoked_after(&sub).await.unwrap().is_none(),
        "a user with no revoke-all must have no epoch"
    );

    // … after revoke-all with a long TTL the epoch is present (a positive unix second) …
    store.revoke_all_for_user(&sub, 3600).await.unwrap();
    let epoch = store
        .user_revoked_after(&sub)
        .await
        .unwrap()
        .expect("revoke-all must persist an epoch");
    assert!(epoch > 1_577_836_800, "epoch must be a real unix timestamp (after 2020)");

    // … and a zero-TTL epoch is already expired, so it is not returned.
    let expired_sub = format!("expired-357-{nanos}");
    store.revoke_all_for_user(&expired_sub, 0).await.unwrap();
    assert!(
        store.user_revoked_after(&expired_sub).await.unwrap().is_none(),
        "a zero-ttl epoch must be treated as expired"
    );

    // Housekeeping call must succeed (the long-TTL rows are not yet expired).
    store.cleanup_expired().await.unwrap();
}

/// Every instant the Postgres store records or compares is read from the store's clock, not
/// the database's `NOW()`: with the store's clock two hours behind the database's, the
/// epoch is the store's second and its entries are live by the store's clock.
#[tokio::test]
async fn postgres_revocation_store_reads_every_instant_from_its_clock() {
    use std::{
        sync::Arc,
        time::{Duration, SystemTime},
    };

    use fraiseql_core::utils::clock::{Clock, ManualClock};

    let Some(database_url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping postgres_revocation_store_reads_every_instant_from_its_clock");
        return;
    };
    let pool = PgPoolOptions::new().max_connections(2).connect(&database_url).await.unwrap();
    let clock = Arc::new(ManualClock::new());
    clock.set(SystemTime::now() - Duration::from_secs(7_200));
    let store = PostgresRevocationStore::new(pool).await.unwrap().with_clock(clock.clone());
    let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_nanos();
    let sub = format!("clock-sub-{nanos}");
    let jti = format!("clock-jti-{nanos}");

    store.revoke_all_for_user(&sub, 3_600).await.unwrap();
    store.revoke(&jti, 3_600).await.unwrap();
    store.cleanup_expired().await.unwrap();

    assert_eq!(
        store.user_revoked_after(&sub).await.unwrap(),
        Some(clock.now_secs_i64()),
        "the epoch is the store's second, and live by the store's clock"
    );
    assert!(store.is_revoked(&jti).await.unwrap(), "the jti is live by the store's clock");

    // Two hours ahead: an expiry computed from any other clock would already have passed.
    clock.set(SystemTime::now() + Duration::from_secs(7_200));
    let ahead_sub = format!("clock-ahead-sub-{nanos}");
    let ahead_jti = format!("clock-ahead-jti-{nanos}");
    store.revoke_all_for_user(&ahead_sub, 60).await.unwrap();
    store.revoke(&ahead_jti, 60).await.unwrap();
    assert_eq!(
        store.user_revoked_after(&ahead_sub).await.unwrap(),
        Some(clock.now_secs_i64()),
        "its expiry is counted from the store's clock"
    );
    assert!(store.is_revoked(&ahead_jti).await.unwrap(), "its expiry is counted from it too");
}

/// Two replicas on clocks a minute apart: a sign-out-everywhere from the one behind, after
/// one from the one ahead, does not move the epoch back or shorten what either recorded.
#[tokio::test]
async fn postgres_revocation_store_never_moves_an_epoch_or_an_expiry_back() {
    use std::{
        sync::Arc,
        time::{Duration, SystemTime},
    };

    use fraiseql_core::utils::clock::{Clock, ManualClock};

    let Some(database_url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping postgres_revocation_store_never_moves_an_epoch_or_an_expiry_back");
        return;
    };
    let pool = PgPoolOptions::new().max_connections(2).connect(&database_url).await.unwrap();
    let ahead_clock = Arc::new(ManualClock::new());
    ahead_clock.set(SystemTime::now() + Duration::from_secs(30));
    let behind_clock = Arc::new(ManualClock::new());
    behind_clock.set(SystemTime::now() - Duration::from_secs(30));
    let ahead = PostgresRevocationStore::new(pool.clone())
        .await
        .unwrap()
        .with_clock(ahead_clock.clone());
    let behind = PostgresRevocationStore::new(pool.clone())
        .await
        .unwrap()
        .with_clock(behind_clock);
    let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_nanos();
    let sub = format!("mono-sub-{nanos}");
    let jti = format!("mono-jti-{nanos}");

    ahead.revoke_all_for_user(&sub, 3_600).await.unwrap();
    ahead.revoke(&jti, 3_600).await.unwrap();
    behind.revoke_all_for_user(&sub, 60).await.unwrap();
    behind.revoke(&jti, 60).await.unwrap();

    assert_eq!(
        behind.user_revoked_after(&sub).await.unwrap(),
        Some(ahead_clock.now_secs_i64()),
        "the epoch stays at the later second"
    );
    let expiry_of = |table: &'static str, column: &'static str, key: String| {
        let pool = pool.clone();
        async move {
            // Reason: the table and column names are literals at both calls below.
            sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!(
                "SELECT floor(EXTRACT(EPOCH FROM expires_at))::bigint FROM {table} WHERE {column} = $1"
            )))
            .bind(key)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let longer = ahead_clock.now_secs_i64() + 3_600;
    assert_eq!(
        expiry_of("fraiseql_control.fraiseql_revoked_users", "sub", sub).await,
        longer,
        "the epoch keeps the longer retention"
    );
    assert_eq!(
        expiry_of("fraiseql_control.fraiseql_revoked_tokens", "jti", jti).await,
        longer,
        "the jti keeps the longer lifetime"
    );
}
