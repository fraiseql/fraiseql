//! A one-time code and an MFA challenge each verify once, however many correct
//! verifications present them at once.
//!
//! A verification checks what it presents, then deletes the code or the challenge: the
//! delete is what makes it single-use. Two verifications that both checked before either
//! deleted must not both succeed: only the one whose delete removed the row does.
//!
//! Each test holds the row locked in a transaction of its own, starts two verifications,
//! waits until PostgreSQL shows both blocked behind the lock, then commits. Nothing depends
//! on timing.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** each test runs on a database of its own.

#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr)] // Reason: test code — panics and skip diagnostics are acceptable

use std::{future::Future, sync::Arc, time::Duration};

use fraiseql_auth::{MfaStore as _, OtpStore as _, PgMfaStore, PgOtpStore};
use fraiseql_test_support::boot_locks::{FreshDatabase, fresh_database};
use sqlx::{PgPool, Row as _, postgres::PgPoolOptions};
use totp_rs::{Algorithm, Secret, TOTP};

const EMAIL: &str = "single-use@example.com";
const USER: &str = "single-use-user";

async fn rig(tag: &str) -> Option<(FreshDatabase, PgPool)> {
    let db = fresh_database(tag).await?;
    let pool = PgPoolOptions::new().max_connections(8).connect(&db.url()).await.unwrap();
    Some((db, pool))
}

macro_rules! skip_if_no_db {
    ($tag:literal) => {
        match rig($tag).await {
            Some(rig) => rig,
            None => {
                eprintln!("skipping single-use race test: DATABASE_URL not set");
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

/// Wait until a backend of this database waits on a lock of kind `event`.
async fn until_waiting_on(pool: &PgPool, event: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let waiting: i64 = sqlx::query(
            "SELECT count(*) FROM pg_stat_activity
             WHERE datname = current_database() AND wait_event_type = 'Lock'
               AND wait_event = $1",
        )
        .bind(event)
        .fetch_one(pool)
        .await
        .unwrap()
        .get(0);
        if waiting >= 1 {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "nothing came to wait on {event}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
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

/// Lock the rows `locking` selects, run `verify` twice while they are held, release them;
/// how many of the two verifications succeeded.
async fn verified_while_held<F, Fut>(pool: &PgPool, locking: &str, key: &str, verify: F) -> usize
where
    F: Fn() -> Fut,
    Fut: Future<Output = bool> + Send + 'static,
{
    let mut held = pool.begin().await.unwrap();
    // Reason: `locking` is a string literal at every call in this file.
    sqlx::query(sqlx::AssertSqlSafe(locking.to_string()))
        .bind(key)
        .execute(&mut *held)
        .await
        .unwrap();
    let a = tokio::spawn(verify());
    let b = tokio::spawn(verify());
    until_waiting(pool, 2).await;
    held.commit().await.unwrap();
    [a.await.unwrap(), b.await.unwrap()].into_iter().filter(|ok| *ok).count()
}

#[tokio::test]
async fn one_email_code_presented_twice_at_once_verifies_once() {
    let (db, pool) = skip_if_no_db!("single_use_otp");
    let otp = Arc::new(PgOtpStore::new(pool.clone()));
    otp.init().await.unwrap();
    let code = otp.create_otp(EMAIL).await.unwrap().code.clone();

    let verified = verified_while_held(
        &pool,
        "SELECT 1 FROM auth.tb_otp_code WHERE email = $1 FOR UPDATE",
        EMAIL,
        || {
            let (otp, code) = (Arc::clone(&otp), code.clone());
            async move { otp.verify_otp(EMAIL, &code).await.is_ok() }
        },
    )
    .await;
    db.drop().await;

    assert_eq!(verified, 1, "an email code is used up by the first verification");
}

/// A code resent between a verification's read and its delete: the verification that
/// read the old code is refused, and the new code is the one left to verify.
///
/// The late verification runs on connections named `held`; a trigger holds that name
/// alone, after the code is read and before it is consumed, until the test lets it go.
#[tokio::test]
async fn a_code_resent_during_a_verification_is_the_one_left() {
    let (db, pool) = skip_if_no_db!("single_use_otp_resend");
    let otp = Arc::new(PgOtpStore::new(pool.clone()));
    otp.init().await.unwrap();
    let first = otp.create_otp(EMAIL).await.unwrap().code.clone();
    sqlx::raw_sql(
        "CREATE FUNCTION auth.t_hold_named() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           IF current_setting('application_name') = 'held' THEN
             PERFORM pg_advisory_xact_lock_shared(7270);
           END IF;
           RETURN NEW;
         END $$;
         CREATE TRIGGER t_hold_named BEFORE INSERT ON auth.tb_otp_send_budget
           FOR EACH ROW EXECUTE FUNCTION auth.t_hold_named();",
    )
    .execute(&pool)
    .await
    .unwrap();
    let held_options: sqlx::postgres::PgConnectOptions = db.url().parse().unwrap();
    let late = PgOtpStore::new(
        PgPoolOptions::new()
            .max_connections(2)
            .connect_with(held_options.application_name("held"))
            .await
            .unwrap(),
    );

    let mut gate = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(7270)")
        .execute(&mut *gate)
        .await
        .unwrap();
    let late_verification = {
        let first = first.clone();
        tokio::spawn(async move { late.verify_otp(EMAIL, &first).await })
    };
    until_waiting_on(&pool, "advisory").await;

    otp.verify_otp(EMAIL, &first).await.unwrap();
    let second = otp.create_otp(EMAIL).await.unwrap().code.clone();
    gate.commit().await.unwrap();
    let late_verified = late_verification.await.unwrap();
    let second_verified = otp.verify_otp(EMAIL, &second).await;
    db.drop().await;

    assert!(late_verified.is_err(), "the code it read was used up and replaced: refused");
    assert!(second_verified.is_ok(), "the resent code survives: {second_verified:?}");
}

#[tokio::test]
async fn one_mfa_challenge_presented_twice_at_once_verifies_once() {
    let (db, pool) = skip_if_no_db!("single_use_mfa");
    let mfa = Arc::new(PgMfaStore::new(pool.clone()));
    mfa.init().await.unwrap();
    let secret = mfa.begin_enrollment(USER, "fraiseql", USER, None).await.unwrap().secret_base32;
    mfa.confirm_enrollment(USER, &totp_now(&secret)).await.unwrap();
    let challenge = mfa.create_challenge(USER).await.unwrap();

    let verified = verified_while_held(
        &pool,
        "SELECT 1 FROM auth.tb_mfa_challenge WHERE user_id = $1 FOR UPDATE",
        USER,
        || {
            let (mfa, challenge, code) = (Arc::clone(&mfa), challenge.clone(), totp_now(&secret));
            async move { mfa.verify_challenge(&challenge, &code).await.is_ok() }
        },
    )
    .await;
    db.drop().await;

    assert_eq!(verified, 1, "an MFA challenge is used up by the first verification");
}

#[tokio::test]
async fn an_mfa_challenge_answered_by_a_code_and_a_recovery_code_at_once_verifies_once() {
    let (db, pool) = skip_if_no_db!("single_use_mfa_recovery");
    let mfa = Arc::new(PgMfaStore::new(pool.clone()));
    mfa.init().await.unwrap();
    let enrollment = mfa.begin_enrollment(USER, "fraiseql", USER, None).await.unwrap();
    let secret = enrollment.secret_base32;
    mfa.confirm_enrollment(USER, &totp_now(&secret)).await.unwrap();
    let recovery = enrollment.recovery_codes[0].clone();
    let challenge = mfa.create_challenge(USER).await.unwrap();

    let mut held = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM auth.tb_mfa_challenge WHERE user_id = $1 FOR UPDATE")
        .bind(USER)
        .execute(&mut *held)
        .await
        .unwrap();
    // The code's verification queues first, so it is the one that removes the challenge;
    // the recovery code's comes second and finds it gone.
    let by_code = {
        let (mfa, challenge, code) = (Arc::clone(&mfa), challenge.clone(), totp_now(&secret));
        tokio::spawn(async move { mfa.verify_challenge(&challenge, &code).await.is_ok() })
    };
    until_waiting(&pool, 1).await;
    let by_recovery = {
        let (mfa, recovery) = (Arc::clone(&mfa), recovery.clone());
        tokio::spawn(async move { mfa.verify_challenge(&challenge, &recovery).await.is_ok() })
    };
    until_waiting(&pool, 2).await;
    held.commit().await.unwrap();
    let (by_code, by_recovery) = (by_code.await.unwrap(), by_recovery.await.unwrap());
    let next = mfa.create_challenge(USER).await.unwrap();
    let recovery_again = mfa.verify_challenge(&next, &recovery).await;
    db.drop().await;

    assert!(by_code, "the verification that removed the challenge succeeds");
    assert!(
        !by_recovery,
        "the challenge is spent: the recovery code's verification is refused"
    );
    assert!(
        recovery_again.is_ok(),
        "a refused verification does not use the recovery code up: {recovery_again:?}"
    );
}

/// One recovery code presented to two challenges at once: one verification uses it, and
/// the other, finding it gone, is refused and leaves its challenge for the right code.
#[tokio::test]
async fn a_recovery_code_used_meanwhile_leaves_the_other_challenge_in_place() {
    let (db, pool) = skip_if_no_db!("single_use_mfa_recovery_twice");
    let mfa = Arc::new(PgMfaStore::new(pool.clone()));
    mfa.init().await.unwrap();
    let enrollment = mfa.begin_enrollment(USER, "fraiseql", USER, None).await.unwrap();
    let secret = enrollment.secret_base32;
    mfa.confirm_enrollment(USER, &totp_now(&secret)).await.unwrap();
    let recovery = enrollment.recovery_codes[0].clone();
    let challenges = [
        mfa.create_challenge(USER).await.unwrap(),
        mfa.create_challenge(USER).await.unwrap(),
    ];

    let mut held = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM auth.tb_mfa_enrollment WHERE user_id = $1 FOR UPDATE")
        .bind(USER)
        .execute(&mut *held)
        .await
        .unwrap();
    let verifications = challenges.clone().map(|challenge| {
        let (mfa, recovery) = (Arc::clone(&mfa), recovery.clone());
        tokio::spawn(async move { mfa.verify_challenge(&challenge, &recovery).await.is_ok() })
    });
    until_waiting(&pool, 2).await;
    held.commit().await.unwrap();
    let mut used = 0;
    for verification in verifications {
        used += usize::from(verification.await.unwrap());
    }
    let mut left_for_the_code = 0;
    for challenge in &challenges {
        let by_code = mfa.verify_challenge(challenge, &totp_now(&secret)).await;
        left_for_the_code += usize::from(by_code.is_ok());
    }
    db.drop().await;

    assert_eq!(used, 1, "the recovery code is used once");
    assert_eq!(left_for_the_code, 1, "the refused verification left its challenge in place");
}
