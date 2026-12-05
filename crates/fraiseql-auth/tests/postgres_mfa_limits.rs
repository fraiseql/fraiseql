//! The limits on second-factor guessing, held by the PostgreSQL MFA store.
//!
//! A challenge takes five wrong codes, then is spent. A user's ten wrong codes in a
//! fifteen-minute window refuse every challenge, new and open, and the removal of the
//! second factor, until the window ends. An expired challenge verifies nothing and is
//! removed. A code that passes clears the user's count.
//!
//! The in-memory store's tests hold the same limits; these hold the store a deployment
//! runs, whose counters are SQL.
//!
//! Each enrollment has its recovery codes cleared: every wrong code would otherwise be
//! checked against ten bcrypt hashes at the production cost, seconds per code. The
//! counters are charged after that check either way.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** each test runs on a database of its own.

#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr)] // Reason: test code — panics and skip diagnostics are acceptable

use fraiseql_auth::{AuthError, MfaStore as _, PgMfaStore};
use fraiseql_test_support::boot_locks::{FreshDatabase, fresh_database};
use sqlx::{PgPool, postgres::PgPoolOptions};
use totp_rs::{Algorithm, Secret, TOTP};

const USER: &str = "mfa-limits-user";
/// `MAX_CHALLENGE_ATTEMPTS`: wrong codes a challenge takes before it is spent.
const CHALLENGE_ATTEMPTS: usize = 5;
/// `MAX_USER_FAILURES`: wrong codes a user has in one window.
const USER_FAILURES: usize = 10;
/// `FAILURE_WINDOW_SECS`.
const WINDOW_SECS: i64 = 900;
/// Not a TOTP code (six digits) and not a recovery code.
const WRONG: &str = "not-a-code";

struct Rig {
    _db:    FreshDatabase,
    pool:   PgPool,
    mfa:    PgMfaStore,
    secret: String,
}

impl Rig {
    async fn wrong(&self, challenge: &str) -> AuthError {
        self.mfa.verify_challenge(challenge, WRONG).await.unwrap_err()
    }

    async fn right(&self, challenge: &str) -> Result<String, AuthError> {
        self.mfa.verify_challenge(challenge, &totp_now(&self.secret)).await
    }

    /// Spend `n` wrong codes, a fresh challenge for each run of `CHALLENGE_ATTEMPTS`.
    async fn spend(&self, n: usize) {
        let mut challenge = self.mfa.create_challenge(USER).await.unwrap();
        for i in 0..n {
            if i > 0 && i % CHALLENGE_ATTEMPTS == 0 {
                challenge = self.mfa.create_challenge(USER).await.unwrap();
            }
            assert!(is_invalid(&self.wrong(&challenge).await), "wrong code {i}");
        }
    }

    async fn failure_count(&self) -> i32 {
        sqlx::query_scalar("SELECT failure_count FROM auth.tb_mfa_enrollment WHERE user_id = $1")
            .bind(USER)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn challenges(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM auth.tb_mfa_challenge")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

async fn rig(tag: &str) -> Option<Rig> {
    let db = fresh_database(tag).await?;
    let pool = PgPoolOptions::new().max_connections(4).connect(&db.url()).await.unwrap();
    let mfa = PgMfaStore::new(pool.clone());
    mfa.init().await.unwrap();
    let enrollment = mfa.begin_enrollment(USER, "fraiseql", USER, None).await.unwrap();
    mfa.confirm_enrollment(USER, &totp_now(&enrollment.secret_base32))
        .await
        .unwrap();
    sqlx::query("UPDATE auth.tb_mfa_enrollment SET recovery_code_hashes = '{}' WHERE user_id = $1")
        .bind(USER)
        .execute(&pool)
        .await
        .unwrap();
    Some(Rig {
        _db: db,
        pool,
        mfa,
        secret: enrollment.secret_base32,
    })
}

macro_rules! skip_if_no_db {
    ($tag:literal) => {
        match rig($tag).await {
            Some(rig) => rig,
            None => {
                eprintln!("skipping MFA limits test: DATABASE_URL not set");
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

const fn is_invalid(e: &AuthError) -> bool {
    matches!(e, AuthError::InvalidToken { .. })
}

const fn is_rate_limited(e: &AuthError) -> bool {
    matches!(e, AuthError::RateLimited { retry_after_secs } if *retry_after_secs > 0)
}

#[tokio::test]
async fn a_challenge_takes_four_wrong_codes_and_still_verifies() {
    let rig = skip_if_no_db!("mfa_lim_four");
    let challenge = rig.mfa.create_challenge(USER).await.unwrap();
    for _ in 1..CHALLENGE_ATTEMPTS {
        assert!(is_invalid(&rig.wrong(&challenge).await));
    }
    assert_eq!(rig.right(&challenge).await.unwrap(), USER);
}

#[tokio::test]
async fn a_challenge_is_spent_by_its_fifth_wrong_code() {
    let rig = skip_if_no_db!("mfa_lim_fifth");
    let challenge = rig.mfa.create_challenge(USER).await.unwrap();
    for _ in 0..CHALLENGE_ATTEMPTS {
        assert!(is_invalid(&rig.wrong(&challenge).await));
    }
    assert_eq!(rig.challenges().await, 0, "the spent challenge is removed");
    let refused = rig.right(&challenge).await.unwrap_err();
    assert!(is_invalid(&refused), "the right code on a spent challenge: {refused:?}");
}

#[tokio::test]
async fn the_users_tenth_wrong_code_refuses_every_challenge() {
    let rig = skip_if_no_db!("mfa_lim_tenth");
    rig.spend(USER_FAILURES - 1).await;
    // Under the budget, a challenge is still issued, and kept open across the tenth.
    let open = rig.mfa.create_challenge(USER).await.unwrap();
    assert!(is_invalid(&rig.wrong(&open).await));
    assert_eq!(rig.failure_count().await, i32::try_from(USER_FAILURES).unwrap());

    let refused = rig.mfa.create_challenge(USER).await.unwrap_err();
    assert!(is_rate_limited(&refused), "a new challenge: {refused:?}");
    let refused = rig.mfa.challenge_if_enrolled(USER).await.unwrap_err();
    assert!(is_rate_limited(&refused), "a sign-in's challenge: {refused:?}");
    let before = rig.challenges().await;
    let refused = rig.right(&open).await.unwrap_err();
    assert!(is_rate_limited(&refused), "the right code on an open challenge: {refused:?}");
    assert_eq!(rig.challenges().await, before - 1, "the refused challenge is removed");
    let refused = rig.mfa.unenroll(USER, &totp_now(&rig.secret)).await.unwrap_err();
    assert!(is_rate_limited(&refused), "removing the second factor: {refused:?}");
    assert!(rig.mfa.is_enrolled(USER).await);
}

#[tokio::test]
async fn the_budget_returns_with_the_next_window() {
    let rig = skip_if_no_db!("mfa_lim_window");
    rig.spend(USER_FAILURES).await;
    assert!(is_rate_limited(&rig.mfa.create_challenge(USER).await.unwrap_err()));

    sqlx::query(
        "UPDATE auth.tb_mfa_enrollment SET failure_window_start = failure_window_start - $2
         WHERE user_id = $1",
    )
    .bind(USER)
    .bind(WINDOW_SECS)
    .execute(&rig.pool)
    .await
    .unwrap();
    let challenge = rig.mfa.create_challenge(USER).await.unwrap();
    assert!(is_invalid(&rig.wrong(&challenge).await));
    assert_eq!(rig.failure_count().await, 1, "a wrong code opens a new window");
}

#[tokio::test]
async fn a_passed_code_clears_the_users_count() {
    let rig = skip_if_no_db!("mfa_lim_clear");
    rig.spend(USER_FAILURES - 1).await;
    let challenge = rig.mfa.create_challenge(USER).await.unwrap();
    assert_eq!(rig.right(&challenge).await.unwrap(), USER);
    assert_eq!(rig.failure_count().await, 0);
}

#[tokio::test]
async fn an_expired_challenge_verifies_nothing_and_is_removed() {
    let rig = skip_if_no_db!("mfa_lim_expired");
    let challenge = rig.mfa.create_challenge(USER).await.unwrap();
    sqlx::query(
        "UPDATE auth.tb_mfa_challenge
         SET expires_at = extract(epoch FROM now())::bigint - 1",
    )
    .execute(&rig.pool)
    .await
    .unwrap();
    let refused = rig.right(&challenge).await.unwrap_err();
    assert!(
        matches!(&refused, AuthError::InvalidToken { reason } if reason.contains("expired")),
        "the right code on an expired challenge: {refused:?}"
    );
    assert_eq!(rig.challenges().await, 0, "the expired challenge is removed");
    assert_eq!(rig.failure_count().await, 0, "an expired challenge charges nothing");
}
