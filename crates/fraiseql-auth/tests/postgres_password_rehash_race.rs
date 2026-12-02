//! A login that re-hashes a password does not write over a reset that landed meanwhile.
//!
//! A login whose stored hash used weaker Argon2 parameters than the current ones re-hashes
//! the password it verified and stores the new hash. A reset committed between the login's
//! read and its write must win: the login's write is for the password it verified, not for
//! the one the reset set.
//!
//! The test holds the credential row locked, writes the reset's hash in that transaction,
//! starts the login, waits until PostgreSQL shows its write blocked behind the lock, then
//! commits. Nothing depends on timing.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** the test runs on a database of its own.

#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr)] // Reason: test code — panics and skip diagnostics are acceptable

use std::{sync::Arc, time::Duration};

use fraiseql_auth::{AccountStore, LocalPasswordAuthenticator, PostgresAccountStore};
use fraiseql_test_support::boot_locks::fresh_database;
use sqlx::{PgPool, Row as _, postgres::PgPoolOptions};

const OLD: &str = "correct horse battery staple";
const NEW: &str = "a reset sets this password";

/// An authenticator hashing with `m_cost` kibibytes of memory, one pass, one lane.
fn authenticator(pool: &PgPool, m_cost: u32) -> LocalPasswordAuthenticator {
    let accounts: Arc<dyn AccountStore> = Arc::new(PostgresAccountStore::new(pool.clone()));
    LocalPasswordAuthenticator::with_params(pool.clone(), accounts, m_cost, 1, 1).unwrap()
}

async fn stored_hash(pool: &PgPool, user_id: &str) -> String {
    sqlx::query("SELECT password_hash FROM auth.tb_password_credential WHERE user_id = $1")
        .bind(user_id)
        .fetch_one(pool)
        .await
        .unwrap()
        .get(0)
}

/// Wait until a backend of this database waits for a row lock.
async fn until_waiting(pool: &PgPool) {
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
        if waiting >= 1 {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "the login's write never came to wait");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_rehash_on_login_does_not_undo_a_reset_committed_meanwhile() {
    let Some(db) = fresh_database("pw_rehash_race").await else {
        eprintln!("skipping password re-hash race test: DATABASE_URL not set");
        return;
    };
    let pool = PgPoolOptions::new().max_connections(8).connect(&db.url()).await.unwrap();
    // Stored with weak parameters, so a login under the current ones re-hashes.
    let weak = authenticator(&pool, 8);
    weak.init().await.unwrap();
    let user_id = weak.signup("racer@example.com", OLD).await.unwrap();
    // The hash a reset writes: the new password, hashed as the reset hashes it.
    let other = weak.signup("other@example.com", NEW).await.unwrap();
    let reset_hash = stored_hash(&pool, &other).await;
    let current = Arc::new(authenticator(&pool, 16));

    let mut held = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM auth.tb_password_credential WHERE user_id = $1 FOR UPDATE")
        .bind(&user_id)
        .execute(&mut *held)
        .await
        .unwrap();
    let login = {
        let current = Arc::clone(&current);
        tokio::spawn(async move { current.login("racer@example.com", OLD).await.is_ok() })
    };
    until_waiting(&pool).await;
    sqlx::query(
        "UPDATE auth.tb_password_credential SET password_hash = $1, updated_at = now() \
         WHERE user_id = $2",
    )
    .bind(&reset_hash)
    .bind(&user_id)
    .execute(&mut *held)
    .await
    .unwrap();
    held.commit().await.unwrap();
    let raced_login = login.await.unwrap();
    let old_works = current.login("racer@example.com", OLD).await.is_ok();
    let new_works = current.login("racer@example.com", NEW).await.is_ok();
    db.drop().await;

    assert!(raced_login, "the login verified the password it was given");
    assert!(!old_works, "the reset's password replaced the old one");
    assert!(new_works, "the reset's password signs in");
}
