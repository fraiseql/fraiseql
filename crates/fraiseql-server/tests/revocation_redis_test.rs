//! Cross-replica token revocation against a real Redis (#770).
//!
//! Two `TokenRevocationManager`s built through the shipped construction path
//! (`revocation_manager_from_schema_in`, production mode) and sharing one Redis
//! stand in for two server replicas. A token revoked on replica A must be
//! rejected on replica B — the property `backend = "redis"` promises and the
//! silent in-memory downgrade (#770) silently broke.
//!
//! Requires Redis (`REDIS_URL`); skips when unset or unreachable, and fails instead
//! where `FRAISEQL_TEST_REQUIRE_REDIS` is set. Wired into the
//! Dagger `integration: redis` leg, which binds a real Redis.
#![cfg(feature = "redis-rate-limiting")]
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::print_stderr)] // Reason: test code.

use fraiseql_core::schema::{CompiledSchema, SecurityConfig};
use fraiseql_guard::deployment::Deployment;
use fraiseql_server::{
    revoke_all_ttl,
    token_revocation::{TokenRejection, revocation_manager_from_schema_in},
};

fn schema_with_redis_revocation(redis_url: &str) -> CompiledSchema {
    let security = SecurityConfig {
        token_revocation: Some(fraiseql_core::schema::TokenRevocationSecurityConfig {
            enabled: true,
            backend: "redis".to_string(),
            redis_url: Some(redis_url.to_string()),
            require_jti: true,
            fail_open: false,
            ..Default::default()
        }),
        ..SecurityConfig::default()
    };
    CompiledSchema {
        security: Some(security),
        ..CompiledSchema::default()
    }
}

fn unique(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{prefix}-770-{nanos}")
}

#[tokio::test]
async fn a_token_revoked_on_one_replica_is_rejected_on_every_replica() {
    let Some(redis) = fraiseql_test_support::services::redis().await else {
        eprintln!(
            "skipping a_token_revoked_on_one_replica_is_rejected_on_every_replica: no reachable Redis at REDIS_URL"
        );
        return;
    };
    let url = redis.url().to_owned();

    let schema = schema_with_redis_revocation(&url);
    // Production mode: with Redis actually reachable this must boot, proving the
    // fail-loud guard refuses only what is genuinely unavailable.
    let replica_a = revocation_manager_from_schema_in(
        &schema,
        Deployment::Production,
        revoke_all_ttl::DEFAULT_SECS,
    )
    .await
    .expect("replica A boots against reachable Redis in production mode")
    .expect("token_revocation is enabled, so a manager is built");
    let replica_b = revocation_manager_from_schema_in(
        &schema,
        Deployment::Production,
        revoke_all_ttl::DEFAULT_SECS,
    )
    .await
    .expect("replica B boots against reachable Redis in production mode")
    .expect("token_revocation is enabled, so a manager is built");

    let jti = unique("jti");
    let sub = unique("sub");
    let now = fraiseql_time::Timestamp::now().as_second();

    // A fresh token passes on both replicas.
    replica_a
        .check_token(Some(&jti), &sub, Some(now))
        .await
        .expect("fresh token passes on replica A");
    replica_b
        .check_token(Some(&jti), &sub, Some(now))
        .await
        .expect("fresh token passes on replica B");

    // Revoke on A → rejected on B. This is the assertion the in-memory downgrade
    // fails: logout on one replica must log the user out everywhere.
    replica_a.revoke(&jti, 3600).await.expect("revoke on replica A");
    let rejection = replica_b
        .check_token(Some(&jti), &sub, Some(now))
        .await
        .expect_err("a token revoked on replica A must be rejected on replica B");
    assert!(
        matches!(rejection, TokenRejection::Revoked),
        "rejection must be Revoked, got {rejection:?}"
    );
}

#[tokio::test]
async fn a_revoke_all_epoch_recorded_on_one_replica_holds_on_every_replica() {
    let Some(redis) = fraiseql_test_support::services::redis().await else {
        eprintln!(
            "skipping a_revoke_all_epoch_recorded_on_one_replica_holds_on_every_replica: no reachable Redis at REDIS_URL"
        );
        return;
    };
    let url = redis.url().to_owned();

    let schema = schema_with_redis_revocation(&url);
    let replica_a = revocation_manager_from_schema_in(
        &schema,
        Deployment::Production,
        revoke_all_ttl::DEFAULT_SECS,
    )
    .await
    .expect("replica A boots")
    .expect("manager built");
    let replica_b = revocation_manager_from_schema_in(
        &schema,
        Deployment::Production,
        revoke_all_ttl::DEFAULT_SECS,
    )
    .await
    .expect("replica B boots")
    .expect("manager built");

    let sub = unique("sub-all");
    let issued_before_revocation = fraiseql_time::Timestamp::now().as_second() - 10;

    replica_a.revoke_all_for_user(&sub).await.expect("revoke-all on replica A");

    // A token issued before the epoch is rejected on the other replica even though
    // its jti was never individually revoked.
    let fresh_jti = unique("jti-all");
    let rejection = replica_b
        .check_token(Some(&fresh_jti), &sub, Some(issued_before_revocation))
        .await
        .expect_err("a pre-epoch token must be rejected on replica B after revoke-all on A");
    assert!(
        matches!(rejection, TokenRejection::Revoked),
        "rejection must be Revoked, got {rejection:?}"
    );
}

/// Two replicas on clocks a minute apart: a sign-out-everywhere from the one behind, after
/// one from the one ahead, does not move the epoch back or shorten what either recorded.
#[tokio::test]
async fn a_replica_behind_never_moves_an_epoch_or_an_expiry_back() {
    use std::{
        sync::Arc,
        time::{Duration, SystemTime},
    };

    use fraiseql_core::utils::clock::{Clock, ManualClock};
    use fraiseql_server::token_revocation::{RedisRevocationStore, RevocationStore};
    use redis::AsyncCommands;

    let Some(redis) = fraiseql_test_support::services::redis().await else {
        eprintln!(
            "skipping a_replica_behind_never_moves_an_epoch_or_an_expiry_back: no reachable Redis at REDIS_URL"
        );
        return;
    };
    let url = redis.url().to_owned();
    let ahead_clock = Arc::new(ManualClock::new());
    ahead_clock.set(SystemTime::now() + Duration::from_secs(30));
    let behind_clock = Arc::new(ManualClock::new());
    behind_clock.set(SystemTime::now() - Duration::from_secs(30));
    let ahead = RedisRevocationStore::new(&url).await.unwrap().with_clock(ahead_clock.clone());
    let behind = RedisRevocationStore::new(&url).await.unwrap().with_clock(behind_clock);
    let sub = unique("mono-sub");
    let jti = unique("mono-jti");

    ahead.revoke_all_for_user(&sub, 3_600).await.unwrap();
    ahead.revoke(&jti, 3_600).await.unwrap();
    behind.revoke_all_for_user(&sub, 60).await.unwrap();
    behind.revoke(&jti, 60).await.unwrap();

    assert_eq!(
        behind.user_revoked_after(&sub).await.unwrap(),
        Some(ahead_clock.now_secs_i64()),
        "the epoch stays at the later second"
    );
    let mut raw = redis::Client::open(url.as_str())
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    for (what, key) in [
        ("the epoch", format!("fraiseql:revoked:user:{sub}")),
        ("the jti", format!("fraiseql:revoked:{jti}")),
    ] {
        let left: i64 = raw.ttl(&key).await.unwrap();
        assert!(left > 3_000, "{what} keeps the longer retention, {left}s left");
        let _: () = raw.del(&key).await.unwrap();
    }
}
