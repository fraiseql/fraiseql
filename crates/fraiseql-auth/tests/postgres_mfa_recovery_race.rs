//! A recovery code is used up once, however many verifications present it at once.
//!
//! A verification reads the enrollment, checks the code against its hashes (bcrypt, slow on
//! purpose), then writes the enrollment's hashes without the one it used. Two
//! verifications presenting one code, or a verification racing a re-enrollment, both read
//! the enrollment before either writes: each must be decided by what the enrollment holds
//! when it writes, not by what it read.
//!
//! Each test holds the enrollment row locked in a transaction of its own, starts the
//! verifications, waits until PostgreSQL shows them blocked behind the lock, then commits.
//! Nothing depends on timing.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** each test runs on a database of its own.

#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr)] // Reason: test code — panics and skip diagnostics are acceptable

use std::{sync::Arc, time::Duration};

use fraiseql_auth::{MfaStore as _, PgMfaStore};
use fraiseql_test_support::boot_locks::{FreshDatabase, fresh_database};
use sqlx::{PgPool, Row as _, postgres::PgPoolOptions};
use totp_rs::{Algorithm, Secret, TOTP};

const USER: &str = "mfa-race-user";

struct Rig {
    db:   FreshDatabase,
    pool: PgPool,
    mfa:  Arc<PgMfaStore>,
}

async fn rig(tag: &str) -> Option<Rig> {
    let db = fresh_database(tag).await?;
    let pool = PgPoolOptions::new().max_connections(8).connect(&db.url()).await.unwrap();
    let mfa = PgMfaStore::new(pool.clone());
    mfa.init().await.unwrap();
    Some(Rig {
        db,
        pool,
        mfa: Arc::new(mfa),
    })
}

macro_rules! skip_if_no_db {
    ($tag:literal) => {
        match rig($tag).await {
            Some(rig) => rig,
            None => {
                eprintln!("skipping MFA recovery race test: DATABASE_URL not set");
                return;
            },
        }
    };
}

fn totp_now(secret_base32: &str) -> String {
    let bytes = Secret::Encoded(secret_base32.to_string()).to_bytes().unwrap();
    TOTP::new(Algorithm::SHA1, 6, 1, 30, bytes, None, String::new())
        .unwrap()
        .generate_current()
        .unwrap()
}

/// Enroll `user` through the API and confirm it; its plaintext recovery codes.
async fn enrolled(mfa: &PgMfaStore, user: &str) -> Vec<String> {
    let enrollment = mfa.begin_enrollment(user, "fraiseql", user, None).await.unwrap();
    mfa.confirm_enrollment(user, &totp_now(&enrollment.secret_base32))
        .await
        .unwrap();
    enrollment.recovery_codes
}

/// A transaction holding `user`'s enrollment row locked.
async fn hold(pool: &PgPool, user: &str) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM auth.tb_mfa_enrollment WHERE user_id = $1 FOR UPDATE")
        .bind(user)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx
}

/// Wait until `n` backends of this database wait for a row lock.
async fn until_waiting(pool: &PgPool, n: i64) {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let waiting: i64 = sqlx::query(
            "SELECT count(*) FROM pg_stat_activity
             WHERE datname = current_database() AND wait_event_type = 'Lock'
               AND wait_event IN ('transactionid', 'tuple')",
        )
        .fetch_one(pool)
        .await
        .unwrap()
        .get(0);
        if waiting >= n {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "{n} verifications never came to wait");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Start `verify_challenge(challenge, code)` on its own task.
fn verify(mfa: &Arc<PgMfaStore>, challenge: String, code: String) -> tokio::task::JoinHandle<bool> {
    let mfa = Arc::clone(mfa);
    tokio::spawn(async move { mfa.verify_challenge(&challenge, &code).await.is_ok() })
}

async fn hashes(pool: &PgPool, user: &str) -> Vec<String> {
    sqlx::query("SELECT recovery_code_hashes FROM auth.tb_mfa_enrollment WHERE user_id = $1")
        .bind(user)
        .fetch_one(pool)
        .await
        .unwrap()
        .get(0)
}

#[tokio::test]
async fn one_recovery_code_presented_twice_at_once_verifies_once() {
    let rig = skip_if_no_db!("mfa_race_twice");
    let code = enrolled(&rig.mfa, USER).await.remove(0);
    let first = rig.mfa.create_challenge(USER).await.unwrap();
    let second = rig.mfa.create_challenge(USER).await.unwrap();

    let held = hold(&rig.pool, USER).await;
    let a = verify(&rig.mfa, first, code.clone());
    let b = verify(&rig.mfa, second, code);
    until_waiting(&rig.pool, 2).await;
    held.commit().await.unwrap();
    let verified = [a.await.unwrap(), b.await.unwrap()].into_iter().filter(|ok| *ok).count();
    rig.db.drop().await;

    assert_eq!(verified, 1, "a recovery code is used up by the first verification");
}

#[tokio::test]
async fn a_verification_racing_a_reenrollment_neither_succeeds_nor_restores_the_old_codes() {
    let rig = skip_if_no_db!("mfa_race_reenroll");
    let code = enrolled(&rig.mfa, USER).await.remove(0);
    let challenge = rig.mfa.create_challenge(USER).await.unwrap();
    // The codes a re-enrollment issues, taken from another user's enrollment: bcrypt
    // hashes, as the re-enrollment writes them.
    enrolled(&rig.mfa, "mfa-race-other").await;
    let renewed = hashes(&rig.pool, "mfa-race-other").await;

    let mut held = hold(&rig.pool, USER).await;
    let racing = verify(&rig.mfa, challenge, code);
    until_waiting(&rig.pool, 1).await;
    // The re-enrollment commits while the verification waits: the codes it read are gone.
    sqlx::query("UPDATE auth.tb_mfa_enrollment SET recovery_code_hashes = $2 WHERE user_id = $1")
        .bind(USER)
        .bind(&renewed)
        .execute(&mut *held)
        .await
        .unwrap();
    held.commit().await.unwrap();
    let verified = racing.await.unwrap();
    let after = hashes(&rig.pool, USER).await;
    rig.db.drop().await;

    assert!(!verified, "a code the re-enrollment replaced no longer verifies");
    assert_eq!(after, renewed, "the re-enrollment's codes are kept whole");
}
