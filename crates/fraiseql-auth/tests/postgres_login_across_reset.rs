//! A password login and a password reset that overlap: the session the login mints must
//! not outlive the reset.
//!
//! A login verifies the password against the stored hash, then mints a session. A reset
//! writes the new hash and then ends the user's sessions. Each test orders the two steps
//! of each one against the other: the login is paused on a lock the test holds, the reset
//! runs, and the test waits until PostgreSQL shows where each one stands before it lets
//! the other go on. Nothing depends on timing.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** each test runs on a database of its own.

#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr)] // Reason: test code — panics and skip diagnostics are acceptable

mod common;

use std::{net::SocketAddr, sync::Arc, time::Duration};

use async_trait::async_trait;
use axum::{
    Json,
    body::to_bytes,
    extract::{ConnectInfo, State},
    http::StatusCode,
    response::Response,
};
use fraiseql_auth::{
    AccountStore, AuthError, LocalPasswordAuthenticator, MfaStore as _, PgMfaStore,
    PostgresAccountStore, PostgresSessionStore, Refresh, ResetEmailSender, SessionStore,
    local_password::routes::{CredentialsRequest, LocalPasswordRouteState, password_login},
    totp_mfa::{MfaRouteState, MfaVerifyRequest, mfa_verify},
};
use fraiseql_test_support::boot_locks::{FreshDatabase, fresh_database};
use serde_json::Value;
use sqlx::{PgPool, Row as _, postgres::PgPoolOptions};

const EMAIL: &str = "crossing@example.com";
const OLD: &str = "correct horse battery staple";
const NEW: &str = "a reset sets this password";
/// The advisory lock a paused session insert waits on.
const HOLD: i64 = 0x6c6f_6769;

/// Hands each reset link to the test: the authenticator sends it from a task of its own.
struct RecordingSender {
    sent: tokio::sync::mpsc::UnboundedSender<String>,
}

#[async_trait]
impl ResetEmailSender for RecordingSender {
    async fn send_reset_link(&self, _to: &str, token: &str) -> Result<(), AuthError> {
        self.sent.send(token.to_string()).unwrap();
        Ok(())
    }
}

struct Rig {
    db:            FreshDatabase,
    pool:          PgPool,
    authenticator: Arc<LocalPasswordAuthenticator>,
    sessions:      Arc<PostgresSessionStore>,
    links:         tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<String>>,
    user_id:       String,
}

async fn rig(tag: &str) -> Option<Rig> {
    let db = fresh_database(tag).await?;
    let pool = PgPoolOptions::new().max_connections(8).connect(&db.url()).await.unwrap();
    PostgresAccountStore::new(pool.clone()).init().await.unwrap();
    let sessions = Arc::new(common::minting_store(pool.clone()));
    sessions.init().await.unwrap();
    PgMfaStore::new(pool.clone()).init().await.unwrap();
    let (sent, links) = tokio::sync::mpsc::unbounded_channel();
    let sender = Arc::new(RecordingSender { sent });
    let accounts: Arc<dyn AccountStore> = Arc::new(PostgresAccountStore::new(pool.clone()));
    let authenticator = LocalPasswordAuthenticator::with_params(pool.clone(), accounts, 8, 1, 1)
        .unwrap()
        .with_email_sender(sender as Arc<dyn ResetEmailSender>)
        .with_session_store(Arc::clone(&sessions) as Arc<dyn SessionStore>);
    authenticator.init().await.unwrap();
    let user_id = authenticator.signup(EMAIL, OLD).await.unwrap();
    Some(Rig {
        db,
        pool,
        authenticator: Arc::new(authenticator),
        sessions,
        links: tokio::sync::Mutex::new(links),
        user_id,
    })
}

macro_rules! skip_if_no_db {
    ($tag:literal) => {
        match rig($tag).await {
            Some(rig) => rig,
            None => {
                eprintln!("skipping login-across-reset test: DATABASE_URL not set");
                return;
            },
        }
    };
}

fn peer() -> ConnectInfo<SocketAddr> {
    ConnectInfo("127.0.0.1:4000".parse().unwrap())
}

async fn body(response: Response) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// `POST /auth/v1/password/login` with the old password.
async fn login(rig: &Rig) -> (StatusCode, Value) {
    login_through(rig, Arc::clone(&rig.authenticator)).await
}

/// [`login`], through `authenticator`.
async fn login_through(
    rig: &Rig,
    authenticator: Arc<LocalPasswordAuthenticator>,
) -> (StatusCode, Value) {
    let state = Arc::new(LocalPasswordRouteState {
        authenticator,
        session_store: Arc::clone(&rig.sessions) as Arc<dyn SessionStore>,
        rate_limiter: None,
        session_cookies: None,
    });
    let request = CredentialsRequest {
        email:    EMAIL.to_string(),
        password: OLD.to_string(),
    };
    body(password_login(State(state), peer(), Json(request)).await).await
}

/// A reset token for the user, as the reset link carries it.
async fn reset_token(rig: &Rig) -> String {
    rig.authenticator.start_password_reset(EMAIL).await.unwrap();
    let mut links = rig.links.lock().await;
    tokio::time::timeout(Duration::from_secs(30), links.recv())
        .await
        .expect("a reset link is sent")
        .unwrap()
}

/// The user's session rows still open.
async fn open_rows(rig: &Rig) -> i64 {
    sqlx::query("SELECT count(*) FROM auth.sessions WHERE user_id = $1 AND revoked_at IS NULL")
        .bind(&rig.user_id)
        .fetch_one(&rig.pool)
        .await
        .unwrap()
        .get(0)
}

/// How many backends of this database wait for a lock of one of `events`.
async fn waiting(pool: &PgPool, events: &[&str]) -> i64 {
    let events: Vec<String> = events.iter().map(|e| (*e).to_string()).collect();
    sqlx::query(
        "SELECT count(*) FROM pg_stat_activity
         WHERE datname = current_database() AND wait_event_type = 'Lock'
           AND wait_event = ANY($1)",
    )
    .bind(&events)
    .fetch_one(pool)
    .await
    .unwrap()
    .get(0)
}

/// Wait until a backend waits for a lock of one of `events`.
async fn until_waiting(pool: &PgPool, events: &[&str], what: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while waiting(pool, events).await == 0 {
        assert!(std::time::Instant::now() < deadline, "{what} never came to wait for a lock");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Whether a refresh token still refreshes.
async fn refreshes(rig: &Rig, tokens: &Value) -> bool {
    let Some(token) = tokens.get("refresh_token").and_then(Value::as_str) else {
        return false;
    };
    matches!(rig.sessions.refresh(token).await.unwrap(), Refresh::Rotated(_))
}

/// The reset lands after the login verified the old password and before it minted: the
/// login is held where it reads the account, after verifying, until the reset is done.
#[tokio::test]
async fn a_login_that_verified_before_a_reset_does_not_mint_after_it() {
    let rig = skip_if_no_db!("login_reset_first");
    let token = reset_token(&rig).await;

    let mut held = rig.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE auth.tb_user IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *held)
        .await
        .unwrap();
    let rig = Arc::new(rig);
    let login_task = {
        let rig = Arc::clone(&rig);
        tokio::spawn(async move { login(&rig).await })
    };
    until_waiting(&rig.pool, &["relation"], "the login, past its password check,").await;
    tokio::time::timeout(
        Duration::from_secs(30),
        rig.authenticator.confirm_password_reset(&token, NEW),
    )
    .await
    .expect("the reset does not wait for the login")
    .unwrap();
    held.commit().await.unwrap();
    let (status, tokens) = login_task.await.unwrap();
    let open = open_rows(&rig).await;
    let refreshed = refreshes(&rig, &tokens).await;
    let rig = Arc::into_inner(rig).unwrap();
    rig.db.drop().await;

    assert_eq!(open, 0, "no session of the user is open after the reset");
    assert!(!refreshed, "the login's refresh token does not refresh");
    assert_eq!(status, StatusCode::UNAUTHORIZED, "the login is refused: {tokens}");
}

/// The login reaches its session insert first: the reset that follows ends the session.
#[tokio::test]
async fn a_session_a_login_is_minting_when_a_reset_lands_is_ended_by_it() {
    let rig = skip_if_no_db!("login_mint_first");
    let token = reset_token(&rig).await;

    // Reason: the only value formatted in is the lock key, a constant.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION auth.t_pause_insert() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN PERFORM pg_advisory_xact_lock_shared({HOLD}); RETURN NEW; END $$;
         CREATE TRIGGER t_pause_insert BEFORE INSERT ON auth.sessions
           FOR EACH ROW EXECUTE FUNCTION auth.t_pause_insert();"
    )))
    .execute(&rig.pool)
    .await
    .unwrap();
    let mut held = rig.pool.acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(HOLD)
        .execute(&mut *held)
        .await
        .unwrap();
    let rig = Arc::new(rig);
    let login_task = {
        let rig = Arc::clone(&rig);
        tokio::spawn(async move { login(&rig).await })
    };
    until_waiting(&rig.pool, &["advisory"], "the login's session insert").await;
    let reset_task = {
        let rig = Arc::clone(&rig);
        tokio::spawn(async move { rig.authenticator.confirm_password_reset(&token, NEW).await })
    };
    // The reset waits for the login: it changes the credential the login holds.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !reset_task.is_finished() && waiting(&rig.pool, &["transactionid", "tuple"]).await == 0 {
        assert!(std::time::Instant::now() < deadline, "the reset neither ended nor waited");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let reset_waited_on: Vec<String> = sqlx::query_scalar(
        "SELECT query FROM pg_stat_activity
         WHERE datname = current_database() AND wait_event_type = 'Lock'
           AND wait_event IN ('transactionid', 'tuple')",
    )
    .fetch_all(&rig.pool)
    .await
    .unwrap();
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(HOLD)
        .execute(&mut *held)
        .await
        .unwrap();
    drop(held.detach());
    let (_, tokens) = login_task.await.unwrap();
    reset_task.await.unwrap().unwrap();
    let open = open_rows(&rig).await;
    let refreshed = refreshes(&rig, &tokens).await;
    let rig = Arc::into_inner(rig).unwrap();
    rig.db.drop().await;

    assert_eq!(open, 0, "no session of the user is open after the reset");
    assert!(!refreshed, "the login's refresh token does not refresh");
    assert!(
        reset_waited_on.iter().any(|q| q.contains("UPDATE auth.tb_password_credential")),
        "the reset waits on the credential the login holds: {reset_waited_on:?}"
    );
}

/// A login that verified the old password and was asked for a second factor does not
/// complete it after the reset.
#[tokio::test]
async fn a_second_factor_challenge_from_before_a_reset_does_not_complete_after_it() {
    let rig = skip_if_no_db!("login_mfa_reset");
    let mfa = Arc::new(PgMfaStore::new(rig.pool.clone()));
    let enrollment = mfa.begin_enrollment(&rig.user_id, "fraiseql", EMAIL, None).await.unwrap();
    let code = {
        use totp_rs::{Algorithm, Secret, TOTP};
        let bytes = Secret::Encoded(enrollment.secret_base32.clone()).to_bytes().unwrap();
        TOTP::new(Algorithm::SHA1, 6, 1, 30, bytes, None, String::new())
            .unwrap()
            .generate_current()
            .unwrap()
    };
    mfa.confirm_enrollment(&rig.user_id, &code).await.unwrap();
    let token = reset_token(&rig).await;

    let (status, challenge) = login(&rig).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "the login asks for a second factor");
    let challenge_token = challenge["challenge_token"].as_str().unwrap().to_string();
    rig.authenticator.confirm_password_reset(&token, NEW).await.unwrap();

    let state = Arc::new(MfaRouteState {
        mfa_store:       Arc::clone(&mfa) as Arc<dyn fraiseql_auth::MfaStore>,
        session_store:   Arc::clone(&rig.sessions) as Arc<dyn SessionStore>,
        issuer:          "fraiseql".to_string(),
        verify_limiter:  Arc::new(fraiseql_auth::rate_limiting::KeyedRateLimiter::new(
            fraiseql_auth::rate_limiting::AuthRateLimitConfig {
                enabled:      true,
                max_requests: 50,
                window_secs:  60,
            },
        )),
        session_cookies: None,
    });
    let request = MfaVerifyRequest {
        challenge_token,
        code: enrollment.recovery_codes[0].clone(),
    };
    let (status, tokens) = body(mfa_verify(State(state), peer(), None, Json(request)).await).await;
    let open = open_rows(&rig).await;
    rig.db.drop().await;

    assert_eq!(open, 0, "no session of the user is open after the reset");
    assert_ne!(status, StatusCode::OK, "the challenge does not complete: {tokens}");
}

/// The user's second factor, enrolled and confirmed: its first recovery code.
async fn enroll_second_factor(rig: &Rig, mfa: &PgMfaStore) -> String {
    let enrollment = mfa.begin_enrollment(&rig.user_id, "fraiseql", EMAIL, None).await.unwrap();
    let code = {
        use totp_rs::{Algorithm, Secret, TOTP};
        let bytes = Secret::Encoded(enrollment.secret_base32.clone()).to_bytes().unwrap();
        TOTP::new(Algorithm::SHA1, 6, 1, 30, bytes, None, String::new())
            .unwrap()
            .generate_current()
            .unwrap()
    };
    mfa.confirm_enrollment(&rig.user_id, &code).await.unwrap();
    enrollment.recovery_codes[0].clone()
}

/// Answer `challenge_token` with `code` at `POST /auth/v1/mfa/verify`.
async fn complete_challenge(
    rig: &Rig,
    mfa: &Arc<PgMfaStore>,
    challenge_token: String,
    code: String,
) -> (StatusCode, Value) {
    let state = Arc::new(MfaRouteState {
        mfa_store:       Arc::clone(mfa) as Arc<dyn fraiseql_auth::MfaStore>,
        session_store:   Arc::clone(&rig.sessions) as Arc<dyn SessionStore>,
        issuer:          "fraiseql".to_string(),
        verify_limiter:  Arc::new(fraiseql_auth::rate_limiting::KeyedRateLimiter::new(
            fraiseql_auth::rate_limiting::AuthRateLimitConfig {
                enabled:      true,
                max_requests: 50,
                window_secs:  60,
            },
        )),
        session_cookies: None,
    });
    let request = MfaVerifyRequest {
        challenge_token,
        code,
    };
    body(mfa_verify(State(state), peer(), None, Json(request)).await).await
}

/// A reset whose ending of the user's sessions fails still answers success, as it is
/// written to: the second-factor challenge issued before it must not complete after it
/// even then.
#[tokio::test]
async fn a_second_factor_challenge_does_not_outlive_a_reset_whose_session_ending_failed() {
    let rig = skip_if_no_db!("login_mfa_reset_ending_failed");
    let mfa = Arc::new(PgMfaStore::new(rig.pool.clone()));
    let recovery = enroll_second_factor(&rig, &mfa).await;
    let token = reset_token(&rig).await;

    let (status, challenge) = login(&rig).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "the login asks for a second factor");
    let challenge_token = challenge["challenge_token"].as_str().unwrap().to_string();
    sqlx::raw_sql(
        "CREATE FUNCTION auth.t_refuse_end() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'session ending refused by the test'; END $$;
         CREATE TRIGGER t_refuse_end BEFORE UPDATE ON auth.sessions
           FOR EACH STATEMENT EXECUTE FUNCTION auth.t_refuse_end();",
    )
    .execute(&rig.pool)
    .await
    .unwrap();
    rig.authenticator.confirm_password_reset(&token, NEW).await.unwrap();

    let (status, tokens) = complete_challenge(&rig, &mfa, challenge_token, recovery).await;
    rig.db.drop().await;

    assert_ne!(status, StatusCode::OK, "the challenge does not complete: {tokens}");
}

/// The password sign-in is disabled after the login verified the password and before it
/// minted: the login is held where it reads the account until the disable is done.
#[tokio::test]
async fn a_login_that_verified_before_a_disable_does_not_mint_after_it() {
    let rig = skip_if_no_db!("login_disable_first");

    let mut held = rig.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE auth.tb_user IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *held)
        .await
        .unwrap();
    let rig = Arc::new(rig);
    let login_task = {
        let rig = Arc::clone(&rig);
        tokio::spawn(async move { login(&rig).await })
    };
    until_waiting(&rig.pool, &["relation"], "the login, past its password check,").await;
    tokio::time::timeout(
        Duration::from_secs(30),
        rig.authenticator.set_password_disabled(&rig.user_id, true),
    )
    .await
    .expect("the disable does not wait for the login")
    .unwrap();
    held.commit().await.unwrap();
    let (status, tokens) = login_task.await.unwrap();
    let open = open_rows(&rig).await;
    let rig = Arc::into_inner(rig).unwrap();
    rig.db.drop().await;

    assert_eq!(open, 0, "no session of the user is open after the disable");
    assert_eq!(status, StatusCode::UNAUTHORIZED, "the login is refused: {tokens}");
}

/// Two logins with the right password overlap, and the second, under a stronger policy,
/// re-hashes the stored password between the first one's check and its mint. The
/// stored hash is what a login verified, so the other login is refused and asked to sign
/// in again; the one that re-hashed signs in.
#[tokio::test]
async fn a_login_whose_verified_hash_was_rehashed_before_it_minted_is_refused() {
    let rig = skip_if_no_db!("login_rehash_between");
    let stronger = Arc::new(
        LocalPasswordAuthenticator::with_params(
            rig.pool.clone(),
            Arc::new(PostgresAccountStore::new(rig.pool.clone())) as Arc<dyn AccountStore>,
            16,
            1,
            1,
        )
        .unwrap()
        .with_session_store(Arc::clone(&rig.sessions) as Arc<dyn SessionStore>),
    );

    let mut held = rig.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE auth.tb_user IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *held)
        .await
        .unwrap();
    let rig = Arc::new(rig);
    let first = {
        let rig = Arc::clone(&rig);
        tokio::spawn(async move { login(&rig).await })
    };
    until_waiting(&rig.pool, &["relation"], "the first login, past its password check,").await;
    let second = {
        let (rig, stronger) = (Arc::clone(&rig), Arc::clone(&stronger));
        tokio::spawn(async move { login_through(&rig, stronger).await })
    };
    // The second login has re-hashed the password and waits where the first one does.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while waiting(&rig.pool, &["relation"]).await < 2 {
        assert!(std::time::Instant::now() < deadline, "the second login never came to wait");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    held.commit().await.unwrap();
    let (first_status, first_tokens) = first.await.unwrap();
    let (second_status, second_tokens) = second.await.unwrap();
    let open = open_rows(&rig).await;
    let rig = Arc::into_inner(rig).unwrap();
    rig.db.drop().await;

    assert_eq!(first_status, StatusCode::UNAUTHORIZED, "{first_tokens}");
    assert_eq!(second_status, StatusCode::OK, "{second_tokens}");
    assert_eq!(open, 1, "the second login's session, and only it");
}

/// A second-factor challenge issued before the user's sign-out-everywhere does not complete
/// after it: ending the user's sessions ends the sign-ins still owed a second factor.
#[tokio::test]
async fn a_second_factor_challenge_from_before_a_sign_out_everywhere_does_not_complete() {
    let rig = skip_if_no_db!("login_mfa_sign_out_everywhere");
    let mfa = Arc::new(PgMfaStore::new(rig.pool.clone()));
    let recovery = enroll_second_factor(&rig, &mfa).await;

    let (status, challenge) = login(&rig).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "the login asks for a second factor");
    let challenge_token = challenge["challenge_token"].as_str().unwrap().to_string();
    rig.sessions.revoke_all_sessions(&rig.user_id).await.unwrap();

    let (status, tokens) = complete_challenge(&rig, &mfa, challenge_token, recovery).await;
    let open = open_rows(&rig).await;
    rig.db.drop().await;

    assert_eq!(open, 0, "no session of the user is open after it");
    assert_ne!(status, StatusCode::OK, "the challenge does not complete: {tokens}");
}

/// Make every delete from the second-factor challenges fail.
async fn refuse_challenge_deletes(pool: &PgPool) {
    sqlx::raw_sql(
        "CREATE FUNCTION auth.t_refuse_delete() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'challenge delete refused by the test'; END $$;
         CREATE TRIGGER t_refuse_delete BEFORE DELETE ON auth.tb_mfa_challenge
           FOR EACH STATEMENT EXECUTE FUNCTION auth.t_refuse_delete();",
    )
    .execute(pool)
    .await
    .unwrap();
}

/// A sign-out-everywhere that cannot end the challenges fails, and ends no session.
#[tokio::test]
async fn a_sign_out_everywhere_that_cannot_end_the_challenges_fails() {
    let rig = skip_if_no_db!("sign_out_everywhere_challenges_fail");
    let (status, _) = login(&rig).await;
    assert_eq!(status, StatusCode::OK);
    refuse_challenge_deletes(&rig.pool).await;

    let ended = rig.sessions.revoke_all_sessions(&rig.user_id).await;
    let open = open_rows(&rig).await;
    rig.db.drop().await;

    assert!(ended.is_err(), "the failure is reported: {ended:?}");
    assert_eq!(open, 1, "the session ending is undone with it");
}

/// A reset that cannot end the challenges fails, and leaves the password as it was.
#[tokio::test]
async fn a_reset_that_cannot_end_the_challenges_fails_and_changes_nothing() {
    let rig = skip_if_no_db!("reset_challenges_fail");
    let token = reset_token(&rig).await;
    refuse_challenge_deletes(&rig.pool).await;

    let reset = rig.authenticator.confirm_password_reset(&token, NEW).await;
    let (status, _) = login(&rig).await;
    rig.db.drop().await;

    assert!(reset.is_err(), "the failure is reported: {reset:?}");
    assert_eq!(status, StatusCode::OK, "the old password still signs in");
}
