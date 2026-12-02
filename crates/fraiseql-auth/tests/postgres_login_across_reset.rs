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

use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use axum::{
    Json,
    body::to_bytes,
    extract::{ConnectInfo, State},
    http::StatusCode,
    response::Response,
};
use fraiseql_auth::{
    AccountStore, AuthError, DenyAccessTokens, LocalPasswordAuthenticator, MfaStore as _,
    PgMfaStore, PostgresAccountStore, PostgresSessionStore, Refresh, ResetEmailSender,
    SessionLifetime, SessionStore,
    local_password::routes::{
        CredentialsRequest, LocalPasswordRouteState, ResetConfirmRequest, password_login,
        password_reset_confirm,
    },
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

/// The sign-out-everywhere a reset records, as the server's token revocation does: it
/// can be made to fail, and it notes, when called, how many of the user's sessions were
/// written by then.
struct Denial {
    pool:          PgPool,
    fail:          AtomicBool,
    /// For each call: the user's session rows committed at that moment.
    rows_at_stamp: std::sync::Mutex<Vec<i64>>,
}

#[async_trait]
impl DenyAccessTokens for Denial {
    async fn deny(&self, _jtis: &[String]) -> Result<(), String> {
        Ok(())
    }

    async fn deny_all_for_user(&self, user_id: &str) -> Result<(), String> {
        let rows: i64 = sqlx::query("SELECT count(*) FROM auth.sessions WHERE user_id = $1")
            .bind(user_id)
            .fetch_one(&self.pool)
            .await
            .map_err(|e| e.to_string())?
            .get(0);
        self.rows_at_stamp.lock().unwrap().push(rows);
        if self.fail.load(Ordering::SeqCst) {
            return Err("the revocation store is unavailable".to_string());
        }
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
    denial:        Arc<Denial>,
}

async fn rig(tag: &str) -> Option<Rig> {
    let db = fresh_database(tag).await?;
    let pool = PgPoolOptions::new().max_connections(8).connect(&db.url()).await.unwrap();
    PostgresAccountStore::new(pool.clone()).init().await.unwrap();
    // Refreshable sessions: a refresh that is refused then says the session ended, not
    // that this store never refreshes.
    let sessions = Arc::new(common::minting_store(pool.clone()).with_lifetime(SessionLifetime {
        access_ttl_secs:   None,
        absolute_ttl_secs: Some(3600),
    }));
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
    let denial = Arc::new(Denial {
        pool:          pool.clone(),
        fail:          AtomicBool::new(false),
        rows_at_stamp: std::sync::Mutex::new(Vec::new()),
    });
    authenticator.set_access_denial(Arc::clone(&denial) as Arc<dyn DenyAccessTokens>);
    let user_id = authenticator.signup(EMAIL, OLD).await.unwrap();
    Some(Rig {
        db,
        pool,
        authenticator: Arc::new(authenticator),
        sessions,
        links: tokio::sync::Mutex::new(links),
        user_id,
        denial,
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
    login_as(rig, authenticator, OLD).await
}

/// `POST /auth/v1/password/login` with `password`, through `authenticator`.
async fn login_as(
    rig: &Rig,
    authenticator: Arc<LocalPasswordAuthenticator>,
    password: &str,
) -> (StatusCode, Value) {
    let state = Arc::new(LocalPasswordRouteState {
        authenticator,
        session_store: Arc::clone(&rig.sessions) as Arc<dyn SessionStore>,
        rate_limiter: None,
        session_cookies: None,
    });
    let request = CredentialsRequest {
        email:    EMAIL.to_string(),
        password: password.to_string(),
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
    enroll_with_secret(rig, mfa).await.1
}

/// Enroll the user in a second factor: its secret, and one of its recovery codes.
async fn enroll_with_secret(rig: &Rig, mfa: &PgMfaStore) -> (String, String) {
    let enrollment = mfa.begin_enrollment(&rig.user_id, "fraiseql", EMAIL, None).await.unwrap();
    let code = totp_now(&enrollment.secret_base32);
    mfa.confirm_enrollment(&rig.user_id, &code).await.unwrap();
    (enrollment.secret_base32, enrollment.recovery_codes[0].clone())
}

/// The code `secret` gives now.
fn totp_now(secret: &str) -> String {
    use totp_rs::{Algorithm, Secret, TOTP};
    let bytes = Secret::Encoded(secret.to_string()).to_bytes().unwrap();
    TOTP::new(Algorithm::SHA1, 6, 1, 30, bytes, None, String::new())
        .unwrap()
        .generate_current()
        .unwrap()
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

/// A reset whose ending of the user's sessions fails changes nothing, the pending
/// second-factor challenge included: the password is the one the challenge was owed for,
/// so the challenge still completes.
#[tokio::test]
async fn a_reset_that_cannot_end_the_sessions_keeps_the_challenge() {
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
    let reset = rig.authenticator.confirm_password_reset(&token, NEW).await;
    sqlx::raw_sql("DROP TRIGGER t_refuse_end ON auth.sessions")
        .execute(&rig.pool)
        .await
        .unwrap();

    let (status, tokens) = complete_challenge(&rig, &mfa, challenge_token, recovery).await;
    rig.db.drop().await;

    assert!(reset.is_err(), "the reset reports the failure: {reset:?}");
    assert_eq!(status, StatusCode::OK, "the challenge still completes: {tokens}");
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
    let rig = skip_if_no_db!("sign_out_challenges_fail");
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

/// Whether `password` signs the user in.
async fn signs_in_with(rig: &Rig, password: &str) -> bool {
    rig.authenticator.login(EMAIL, password).await.is_ok()
}

/// Make every ending of a session row fail.
async fn refuse_session_endings(pool: &PgPool) {
    sqlx::raw_sql(
        "CREATE FUNCTION auth.t_refuse_end() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'session ending refused by the test'; END $$;
         CREATE TRIGGER t_refuse_end BEFORE UPDATE ON auth.sessions
           FOR EACH STATEMENT EXECUTE FUNCTION auth.t_refuse_end();",
    )
    .execute(pool)
    .await
    .unwrap();
}

/// A reset that cannot end the user's sessions changes nothing: the old password and the
/// old refresh token still work, and the link still resets once the store recovers.
#[tokio::test]
async fn a_reset_that_cannot_end_the_sessions_changes_nothing() {
    let rig = skip_if_no_db!("reset_ending_fails");
    let (_, tokens) = login(&rig).await;
    let token = reset_token(&rig).await;
    refuse_session_endings(&rig.pool).await;

    let failed = rig.authenticator.confirm_password_reset(&token, NEW).await;
    let old_still_signs_in = signs_in_with(&rig, OLD).await;
    // A refresh rotates its row, an update the trigger would refuse too.
    sqlx::raw_sql("DROP TRIGGER t_refuse_end ON auth.sessions")
        .execute(&rig.pool)
        .await
        .unwrap();
    let refreshed = refreshes(&rig, &tokens).await;
    let retried = rig.authenticator.confirm_password_reset(&token, NEW).await;
    rig.db.drop().await;

    assert!(failed.is_err(), "the reset reports the failure: {failed:?}");
    assert!(old_still_signs_in, "the password is unchanged");
    assert!(refreshed, "the old refresh token still refreshes: nothing changed");
    assert!(retried.is_ok(), "the link is unspent and resets once the store recovers");
}

/// A reset whose sign-out-everywhere cannot be recorded changes nothing: no session is
/// ended, the password is unchanged, and the link still resets once the store recovers.
#[tokio::test]
async fn a_reset_whose_sign_out_everywhere_fails_changes_nothing() {
    let rig = skip_if_no_db!("reset_stamp_fails");
    let (_, tokens) = login(&rig).await;
    let token = reset_token(&rig).await;
    rig.denial.fail.store(true, Ordering::SeqCst);

    let failed = rig.authenticator.confirm_password_reset(&token, NEW).await;
    let open = open_rows(&rig).await;
    let old_still_signs_in = signs_in_with(&rig, OLD).await;
    let refreshed = refreshes(&rig, &tokens).await;
    rig.denial.fail.store(false, Ordering::SeqCst);
    let retried = rig.authenticator.confirm_password_reset(&token, NEW).await;
    rig.db.drop().await;

    assert!(failed.is_err(), "the reset reports the failure: {failed:?}");
    assert!(open >= 1, "no session row is ended");
    assert!(old_still_signs_in, "the password is unchanged");
    assert!(refreshed, "the old refresh token still refreshes");
    assert!(retried.is_ok(), "the link is unspent and resets once the store recovers");
}

/// An authenticator with no session store does not reset: it could not end the sessions
/// the old password opened.
#[tokio::test]
async fn a_reset_without_a_session_store_changes_nothing() {
    let rig = skip_if_no_db!("reset_no_store");
    let token = reset_token(&rig).await;
    let bare = LocalPasswordAuthenticator::with_params(
        rig.pool.clone(),
        Arc::new(PostgresAccountStore::new(rig.pool.clone())) as Arc<dyn AccountStore>,
        8,
        1,
        1,
    )
    .unwrap();
    bare.set_access_denial(Arc::clone(&rig.denial) as Arc<dyn DenyAccessTokens>);

    let failed = bare.confirm_password_reset(&token, NEW).await;
    let old_still_signs_in = signs_in_with(&rig, OLD).await;
    let retried = rig.authenticator.confirm_password_reset(&token, NEW).await;
    rig.db.drop().await;

    assert!(failed.is_err(), "the reset is refused: {failed:?}");
    assert!(old_still_signs_in, "the password is unchanged");
    assert!(retried.is_ok(), "the link is unspent");
}

/// An authenticator with no sign-out-everywhere does not reset: the access tokens the old
/// password signed would outlive it.
#[tokio::test]
async fn a_reset_without_a_sign_out_everywhere_changes_nothing() {
    let rig = skip_if_no_db!("reset_no_denial");
    let token = reset_token(&rig).await;
    let bare = LocalPasswordAuthenticator::with_params(
        rig.pool.clone(),
        Arc::new(PostgresAccountStore::new(rig.pool.clone())) as Arc<dyn AccountStore>,
        8,
        1,
        1,
    )
    .unwrap()
    .with_session_store(Arc::clone(&rig.sessions) as Arc<dyn SessionStore>);

    let failed = bare.confirm_password_reset(&token, NEW).await;
    let old_still_signs_in = signs_in_with(&rig, OLD).await;
    let retried = rig.authenticator.confirm_password_reset(&token, NEW).await;
    rig.db.drop().await;

    assert!(failed.is_err(), "the reset is refused: {failed:?}");
    assert!(old_still_signs_in, "the password is unchanged");
    assert!(retried.is_ok(), "the link is unspent");
}

/// `POST /auth/v1/password/reset/confirm` answers a failure to carry out the reset with a
/// server error, not as a bad link: the link is still good.
#[tokio::test]
async fn a_reset_that_fails_answers_a_server_error() {
    let rig = skip_if_no_db!("reset_route_5xx");
    let token = reset_token(&rig).await;
    rig.denial.fail.store(true, Ordering::SeqCst);
    let state = Arc::new(LocalPasswordRouteState {
        authenticator:   Arc::clone(&rig.authenticator),
        session_store:   Arc::clone(&rig.sessions) as Arc<dyn SessionStore>,
        rate_limiter:    None,
        session_cookies: None,
    });
    let request = ResetConfirmRequest {
        token,
        new_password: NEW.to_string(),
    };

    let (status, answer) =
        body(password_reset_confirm(State(state), peer(), Json(request)).await).await;
    rig.db.drop().await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{answer}");
    assert_eq!(answer["error"], "reset_failed", "{answer}");
}

/// The reset records its sign-out-everywhere only once every sign-in that checked the old
/// password has written its session: a sign-in still minting when the reset begins is
/// waited for, so the access token it hands out was issued before the sign-out-everywhere
/// and is refused by it.
#[tokio::test]
async fn a_reset_signs_out_after_a_sign_in_it_waited_for() {
    let rig = skip_if_no_db!("reset_stamp_after_mint");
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
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !reset_task.is_finished() && waiting(&rig.pool, &["transactionid", "tuple"]).await == 0 {
        assert!(std::time::Instant::now() < deadline, "the reset neither ended nor waited");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(HOLD)
        .execute(&mut *held)
        .await
        .unwrap();
    drop(held.detach());
    let (status, tokens) = login_task.await.unwrap();
    reset_task.await.unwrap().unwrap();
    let rows_at_stamp = rig.denial.rows_at_stamp.lock().unwrap().clone();
    let rig = Arc::into_inner(rig).unwrap();
    rig.db.drop().await;

    assert_eq!(status, StatusCode::OK, "the sign-in completes before the reset: {tokens}");
    assert_eq!(
        rows_at_stamp,
        vec![1],
        "the sign-out-everywhere is recorded once, after the sign-in wrote its session"
    );
}

/// A second factor redeemed before a reset and still minting its session when the reset
/// lands: the session must not outlive the reset.
#[tokio::test]
async fn a_second_factor_minting_when_a_reset_lands_does_not_outlive_it() {
    let rig = skip_if_no_db!("mfa_mint_across_reset");
    let mfa = Arc::new(PgMfaStore::new(rig.pool.clone()));
    let recovery = enroll_second_factor(&rig, &mfa).await;
    let token = reset_token(&rig).await;
    let (status, challenge) = login(&rig).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "the login asks for a second factor");
    let challenge_token = challenge["challenge_token"].as_str().unwrap().to_string();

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
    let redeem_task = {
        let (rig, mfa) = (Arc::clone(&rig), Arc::clone(&mfa));
        tokio::spawn(async move { complete_challenge(&rig, &mfa, challenge_token, recovery).await })
    };
    until_waiting(&rig.pool, &["advisory"], "the second factor's session insert").await;
    let reset_task = {
        let rig = Arc::clone(&rig);
        tokio::spawn(async move { rig.authenticator.confirm_password_reset(&token, NEW).await })
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !reset_task.is_finished() && waiting(&rig.pool, &["transactionid", "tuple"]).await == 0 {
        assert!(std::time::Instant::now() < deadline, "the reset neither ended nor waited");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(HOLD)
        .execute(&mut *held)
        .await
        .unwrap();
    drop(held.detach());
    let (_, tokens) = redeem_task.await.unwrap();
    reset_task.await.unwrap().unwrap();
    let open = open_rows(&rig).await;
    let refreshed = refreshes(&rig, &tokens).await;
    let rig = Arc::into_inner(rig).unwrap();
    rig.db.drop().await;

    assert_eq!(open, 0, "no session of the user is open after the reset");
    assert!(!refreshed, "the second factor's refresh token does not refresh");
}

/// A second factor redeemed before a sign-out-everywhere and still minting its session when
/// the sign-out-everywhere lands: the session must not outlive it.
#[tokio::test]
async fn a_second_factor_minting_when_a_sign_out_everywhere_lands_does_not_outlive_it() {
    let rig = skip_if_no_db!("mfa_mint_across_sign_out");
    let mfa = Arc::new(PgMfaStore::new(rig.pool.clone()));
    let recovery = enroll_second_factor(&rig, &mfa).await;
    let (status, challenge) = login(&rig).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "the login asks for a second factor");
    let challenge_token = challenge["challenge_token"].as_str().unwrap().to_string();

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
    let redeem_task = {
        let (rig, mfa) = (Arc::clone(&rig), Arc::clone(&mfa));
        tokio::spawn(async move { complete_challenge(&rig, &mfa, challenge_token, recovery).await })
    };
    until_waiting(&rig.pool, &["advisory"], "the second factor's session insert").await;
    let reset_task = {
        let rig = Arc::clone(&rig);
        tokio::spawn(async move { rig.sessions.revoke_all_sessions(&rig.user_id).await })
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !reset_task.is_finished() && waiting(&rig.pool, &["transactionid", "tuple"]).await == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "the sign-out-everywhere neither ended nor waited"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(HOLD)
        .execute(&mut *held)
        .await
        .unwrap();
    drop(held.detach());
    let (_, tokens) = redeem_task.await.unwrap();
    reset_task.await.unwrap().unwrap();
    let open = open_rows(&rig).await;
    let refreshed = refreshes(&rig, &tokens).await;
    let rig = Arc::into_inner(rig).unwrap();
    rig.db.drop().await;

    assert_eq!(open, 0, "no session of the user is open after the sign-out-everywhere");
    assert!(!refreshed, "the second factor's refresh token does not refresh");
}

/// The user's session rows, ended or not.
async fn all_rows(rig: &Rig) -> i64 {
    sqlx::query("SELECT count(*) FROM auth.sessions WHERE user_id = $1")
        .bind(&rig.user_id)
        .fetch_one(&rig.pool)
        .await
        .unwrap()
        .get(0)
}

/// The user's second-factor failures in the current window.
async fn failures(rig: &Rig) -> i32 {
    sqlx::query("SELECT failure_count FROM auth.tb_mfa_enrollment WHERE user_id = $1")
        .bind(&rig.user_id)
        .fetch_one(&rig.pool)
        .await
        .unwrap()
        .get(0)
}

/// A redemption that checked its code before a reset and consumes after it finds its
/// challenge spent: it is refused, mints nothing, keeps the failures already counted, and
/// leaves the recovery code it used unspent. The redemption is held where it reads the
/// enrollment, before its code check; nothing after that reads the database before the
/// consume.
#[tokio::test]
async fn a_redemption_whose_challenge_a_reset_spent_is_refused() {
    let rig = skip_if_no_db!("mfa_spent_by_reset");
    let mfa = Arc::new(PgMfaStore::new(rig.pool.clone()));
    let recovery = enroll_second_factor(&rig, &mfa).await;
    let token = reset_token(&rig).await;
    let (_, challenge) = login(&rig).await;
    let challenge_token = challenge["challenge_token"].as_str().unwrap().to_string();
    let (status, _) =
        complete_challenge(&rig, &mfa, challenge_token.clone(), "000000".to_string()).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "a wrong code is refused");
    let counted = failures(&rig).await;

    let mut held = rig.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE auth.tb_mfa_enrollment IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *held)
        .await
        .unwrap();
    let rig = Arc::new(rig);
    let redeem_task = {
        let (rig, mfa, recovery) = (Arc::clone(&rig), Arc::clone(&mfa), recovery.clone());
        tokio::spawn(async move { complete_challenge(&rig, &mfa, challenge_token, recovery).await })
    };
    until_waiting(&rig.pool, &["relation"], "the redemption, at its enrollment read,").await;
    tokio::time::timeout(
        Duration::from_secs(30),
        rig.authenticator.confirm_password_reset(&token, NEW),
    )
    .await
    .expect("the reset does not wait for the redemption")
    .unwrap();
    held.commit().await.unwrap();
    let (status, tokens) = redeem_task.await.unwrap();
    let minted = all_rows(&rig).await;
    let kept = failures(&rig).await;
    let (_, again) = login_as(&rig, Arc::clone(&rig.authenticator), NEW).await;
    let again = again["challenge_token"].as_str().unwrap().to_string();
    let (recovered, _) = complete_challenge(&rig, &mfa, again, recovery).await;
    let rig = Arc::into_inner(rig).unwrap();
    rig.db.drop().await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "the redemption is refused: {tokens}");
    assert_eq!(minted, 0, "no session row is written");
    assert_eq!((counted, kept), (1, 1), "the failure counted before is kept");
    assert_eq!(recovered, StatusCode::OK, "the recovery code is still unspent");
}

/// Two locks a test holds, paused on by triggers it installs: `HOLD` pauses a session
/// insert, `HOLD_ENDING` a session ending.
const HOLD_ENDING: i64 = 0x656e_6469;

async fn install_pauses(pool: &PgPool) {
    // Reason: the only values formatted in are the lock keys, constants.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION auth.t_pause_insert() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN PERFORM pg_advisory_xact_lock_shared({HOLD}); RETURN NEW; END $$;
         CREATE TRIGGER t_pause_insert BEFORE INSERT ON auth.sessions
           FOR EACH ROW EXECUTE FUNCTION auth.t_pause_insert();
         CREATE FUNCTION auth.t_pause_ending() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN PERFORM pg_advisory_xact_lock_shared({HOLD_ENDING}); RETURN NULL; END $$;
         CREATE TRIGGER t_pause_ending BEFORE UPDATE ON auth.sessions
           FOR EACH STATEMENT EXECUTE FUNCTION auth.t_pause_ending();"
    )))
    .execute(pool)
    .await
    .unwrap();
}

/// Wait until `task` is done or a backend waits on a row another transaction holds.
async fn until_done_or_waiting<T>(pool: &PgPool, task: &tokio::task::JoinHandle<T>, what: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !task.is_finished() && waiting(pool, &["transactionid", "tuple"]).await == 0 {
        assert!(std::time::Instant::now() < deadline, "{what} neither ended nor waited");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A redemption and a reset, each order twenty times: neither fails, and no session of
/// the user is open after the reset. The redemption first: paused at its session insert
/// while the reset runs. The reset first: paused at its session ending while the
/// redemption runs.
#[tokio::test]
async fn a_redemption_and_a_reset_in_either_order_never_fail_each_other() {
    let rig = Arc::new(skip_if_no_db!("mfa_reset_both_orders"));
    let mfa = Arc::new(PgMfaStore::new(rig.pool.clone()));
    let (secret, _) = enroll_with_secret(&rig, &mfa).await;
    install_pauses(&rig.pool).await;
    let mut password = OLD;
    for round in 0..40 {
        let redemption_first = round % 2 == 0;
        let next = if password == OLD { NEW } else { OLD };
        let token = reset_token(&rig).await;
        let (_, challenge) = login_as(&rig, Arc::clone(&rig.authenticator), password).await;
        let challenge_token = challenge["challenge_token"].as_str().unwrap().to_string();
        let mut held = rig.pool.acquire().await.unwrap();
        let key = if redemption_first { HOLD } else { HOLD_ENDING };
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(key)
            .execute(&mut *held)
            .await
            .unwrap();

        let redeem = |rig: Arc<Rig>| {
            let (mfa, code) = (Arc::clone(&mfa), totp_now(&secret));
            tokio::spawn(async move { complete_challenge(&rig, &mfa, challenge_token, code).await })
        };
        let reset = |rig: Arc<Rig>| {
            tokio::spawn(
                async move { rig.authenticator.confirm_password_reset(&token, next).await },
            )
        };
        let (redeem_task, reset_task) = if redemption_first {
            let redeem_task = redeem(Arc::clone(&rig));
            until_waiting(&rig.pool, &["advisory"], "the redemption's session insert").await;
            let reset_task = reset(Arc::clone(&rig));
            until_done_or_waiting(&rig.pool, &reset_task, "the reset").await;
            (redeem_task, reset_task)
        } else {
            let reset_task = reset(Arc::clone(&rig));
            until_waiting(&rig.pool, &["advisory"], "the reset's session ending").await;
            let redeem_task = redeem(Arc::clone(&rig));
            until_done_or_waiting(&rig.pool, &redeem_task, "the redemption").await;
            (redeem_task, reset_task)
        };
        sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(key)
            .execute(&mut *held)
            .await
            .unwrap();
        drop(held.detach());
        let (status, body) = redeem_task.await.unwrap();
        let reset = reset_task.await.unwrap();
        assert!(reset.is_ok(), "round {round}: the reset fails: {reset:?}");
        assert!(
            status == StatusCode::OK || status == StatusCode::UNPROCESSABLE_ENTITY,
            "round {round}: the redemption fails: {status} {body}"
        );
        assert_eq!(open_rows(&rig).await, 0, "round {round}: a session outlives the reset");
        password = next;
    }
    Arc::into_inner(rig).unwrap().db.drop().await;
}

/// A session store that starts a session only on its own connection, as before the
/// challenge and the session were written together.
#[derive(Default)]
struct TwoStepSessions {
    minted: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl SessionStore for TwoStepSessions {
    async fn create_session(
        &self,
        _user_id: &str,
        expires_at: u64,
    ) -> Result<fraiseql_auth::TokenPair, AuthError> {
        self.minted.fetch_add(1, Ordering::SeqCst);
        Ok(fraiseql_auth::TokenPair {
            access_token:  "access".to_string(),
            refresh_token: "refresh".to_string(),
            expires_in:    expires_at,
        })
    }

    async fn revoke_all_sessions(&self, _user_id: &str) -> Result<(), AuthError> {
        Ok(())
    }
}

/// A session store that cannot write its session in the transaction that takes the
/// challenge refuses the redemption: nothing is minted and the challenge is not spent.
#[tokio::test]
async fn a_store_that_cannot_write_the_session_with_the_challenge_refuses_it() {
    let rig = skip_if_no_db!("mfa_two_step_store");
    let mfa = PgMfaStore::new(rig.pool.clone());
    let (secret, _) = enroll_with_secret(&rig, &mfa).await;
    let (_, challenge) = login(&rig).await;
    let challenge_token = challenge["challenge_token"].as_str().unwrap().to_string();
    let sessions = TwoStepSessions::default();

    let redeemed = mfa.redeem_challenge(&challenge_token, &totp_now(&secret), &sessions, 0).await;
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM auth.tb_mfa_challenge")
        .fetch_one(&rig.pool)
        .await
        .unwrap();
    rig.db.drop().await;

    assert!(redeemed.is_err(), "the redemption is refused: {redeemed:?}");
    assert_eq!(sessions.minted.load(Ordering::SeqCst), 0, "no session is started");
    assert_eq!(left, 1, "the challenge is not spent");
}

/// A second-factor challenge issued before the user's password sign-in is disabled does
/// not complete after it.
#[tokio::test]
async fn a_challenge_from_before_a_disable_does_not_complete_after_it() {
    let rig = skip_if_no_db!("mfa_across_disable");
    let mfa = Arc::new(PgMfaStore::new(rig.pool.clone()));
    let (secret, _) = enroll_with_secret(&rig, &mfa).await;
    let (status, challenge) = login(&rig).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "the login asks for a second factor");
    let challenge_token = challenge["challenge_token"].as_str().unwrap().to_string();

    rig.authenticator.set_password_disabled(&rig.user_id, true).await.unwrap();
    let (status, tokens) = complete_challenge(&rig, &mfa, challenge_token, totp_now(&secret)).await;
    let open = open_rows(&rig).await;
    rig.db.drop().await;

    assert_ne!(status, StatusCode::OK, "the challenge does not complete: {tokens}");
    assert_eq!(open, 0, "no session is started");
}

/// Disabling a user's password sign-in leaves the sessions they already have.
#[tokio::test]
async fn a_disable_leaves_the_users_sessions_open() {
    let rig = skip_if_no_db!("disable_keeps_sessions");
    let (status, tokens) = login(&rig).await;
    assert_eq!(status, StatusCode::OK, "{tokens}");

    rig.authenticator.set_password_disabled(&rig.user_id, true).await.unwrap();
    let open = open_rows(&rig).await;
    let refreshed = refreshes(&rig, &tokens).await;
    rig.db.drop().await;

    assert_eq!(open, 1, "the session stays open");
    assert!(refreshed, "its refresh token still refreshes");
}
