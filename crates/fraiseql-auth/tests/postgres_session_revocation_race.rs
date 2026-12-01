//! Ending sessions while a refresh is in flight ends the session that refresh produces too.
//!
//! A refresh locks the row of the token it was given, marks it rotated and inserts the next
//! row of the session, all in one transaction. Ending a user's sessions, a session family
//! (a rotated token used again) or one session (logout) while that transaction is open must
//! not leave the row it inserts open: the holder of the new refresh token would otherwise
//! keep the session past "log out everywhere".
//!
//! Each test pauses the refresh just before it inserts the new row: a trigger the test
//! installs takes a shared advisory lock the test holds. The ending statement is started,
//! the test waits until PostgreSQL shows it blocked behind the refresh, then releases the
//! refresh. Nothing depends on timing.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** each test runs on a database of its own.

#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr)] // Reason: test code — panics and skip diagnostics are acceptable

mod common;

use std::{sync::Arc, time::Duration};

use fraiseql_auth::{
    PostgresAccountStore, PostgresSessionStore, Refresh, SessionLifetime, SessionStore as _,
};
use fraiseql_test_support::boot_locks::{FreshDatabase, fresh_database};
use sqlx::{PgPool, Row as _, postgres::PgPoolOptions};

const USER: &str = "race-user";
/// The advisory lock the insert trigger waits on.
const HOLD: i64 = 0x7365_7373;

struct Rig {
    db:    FreshDatabase,
    pool:  PgPool,
    store: Arc<PostgresSessionStore>,
}

async fn rig(tag: &str) -> Option<Rig> {
    let db = fresh_database(tag).await?;
    let pool = PgPoolOptions::new().max_connections(8).connect(&db.url()).await.unwrap();
    PostgresAccountStore::new(pool.clone()).init().await.unwrap();
    let store = common::minting_store(pool.clone()).with_lifetime(SessionLifetime {
        access_ttl_secs:   Some(600),
        absolute_ttl_secs: Some(86_400),
    });
    store.init().await.unwrap();
    Some(Rig {
        db,
        pool,
        store: Arc::new(store),
    })
}

macro_rules! skip_if_no_db {
    ($tag:literal) => {
        match rig($tag).await {
            Some(rig) => rig,
            None => {
                eprintln!("skipping session revocation race test: DATABASE_URL not set");
                return;
            },
        }
    };
}

fn in_an_hour() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600
}

/// Install the pause: from now on an insert into `auth.sessions` waits for [`HOLD`].
async fn install_pause(pool: &PgPool) {
    // Reason: the only value formatted in is the lock key, a constant.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION auth.t_pause_insert() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN PERFORM pg_advisory_xact_lock_shared({HOLD}); RETURN NEW; END $$;
         CREATE TRIGGER t_pause_insert BEFORE INSERT ON auth.sessions
           FOR EACH ROW EXECUTE FUNCTION auth.t_pause_insert();"
    )))
    .execute(pool)
    .await
    .unwrap();
}

/// A connection holding [`HOLD`]: inserts wait until it is dropped.
async fn hold(pool: &PgPool) -> sqlx::pool::PoolConnection<sqlx::Postgres> {
    let mut conn = pool.acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(HOLD)
        .execute(&mut *conn)
        .await
        .unwrap();
    conn
}

/// Release [`HOLD`] and close the connection that held it: returned to the pool, it would
/// keep the lock.
async fn release(mut held: sqlx::pool::PoolConnection<sqlx::Postgres>) {
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(HOLD)
        .execute(&mut *held)
        .await
        .unwrap();
    drop(held.detach());
}

/// Wait until a backend of this database waits for a lock of one of `events`
/// (`pg_stat_activity.wait_event`): `advisory` for the paused insert, `transactionid` or
/// `tuple` for a statement waiting on the refresh's row.
async fn until_waiting(pool: &PgPool, events: &[&str], what: &str) {
    let events: Vec<String> = events.iter().map(|e| (*e).to_string()).collect();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let waiting: i64 = sqlx::query(
            "SELECT count(*) FROM pg_stat_activity
             WHERE datname = current_database() AND wait_event_type = 'Lock'
               AND wait_event = ANY($1)",
        )
        .bind(&events)
        .fetch_one(pool)
        .await
        .unwrap()
        .get(0);
        if waiting >= 1 {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "{what} never came to wait for a lock");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The user's session rows still open.
async fn open_rows(pool: &PgPool) -> i64 {
    sqlx::query("SELECT count(*) FROM auth.sessions WHERE user_id = $1 AND revoked_at IS NULL")
        .bind(USER)
        .fetch_one(pool)
        .await
        .unwrap()
        .get(0)
}

/// Run `refresh(token)` until it waits at its insert, run `end` until it waits behind the
/// refresh, release both; the refresh's outcome and the open rows left after both commit.
async fn race<F, Fut>(rig: &Rig, token: String, end: F) -> (Refresh, i64)
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    install_pause(&rig.pool).await;
    let held = hold(&rig.pool).await;
    let store = rig.store.clone();
    let refresh = tokio::spawn(async move { store.refresh(&token).await.unwrap() });
    until_waiting(&rig.pool, &["advisory"], "the refresh's insert").await;
    let end = tokio::spawn(end());
    until_waiting(&rig.pool, &["transactionid", "tuple"], "the ending").await;
    release(held).await;
    let refreshed = refresh.await.unwrap();
    end.await.unwrap();
    (refreshed, open_rows(&rig.pool).await)
}

#[tokio::test]
async fn ending_every_session_of_a_user_ends_the_one_a_refresh_is_producing() {
    let rig = skip_if_no_db!("race_all");
    let pair = rig.store.create_session(USER, in_an_hour()).await.unwrap();
    let store = rig.store.clone();
    let (refreshed, open) = race(&rig, pair.refresh_token, move || async move {
        store.revoke_all_sessions(USER).await.unwrap();
    })
    .await;
    let next = match refreshed {
        Refresh::Rotated(next) => Some(next.refresh_token),
        _ => None,
    };
    let next_refreshes = match next {
        Some(token) => matches!(rig.store.refresh(&token).await.unwrap(), Refresh::Rotated(_)),
        None => false,
    };
    rig.db.drop().await;

    assert_eq!(open, 0, "every session row of the user must be ended");
    assert!(!next_refreshes, "the refresh token the race produced must not refresh");
}

#[tokio::test]
async fn ending_a_family_on_reuse_ends_the_row_a_refresh_is_producing() {
    let rig = skip_if_no_db!("race_family");
    let first = rig.store.create_session(USER, in_an_hour()).await.unwrap();
    let Refresh::Rotated(second) = rig.store.refresh(&first.refresh_token).await.unwrap() else {
        panic!("the first refresh rotates");
    };
    // The first token was rotated long enough ago that using it again ends the family.
    sqlx::query(
        "UPDATE auth.sessions SET rotated_at = rotated_at - 3600 WHERE rotated_at IS NOT NULL",
    )
    .execute(&rig.pool)
    .await
    .unwrap();
    let store = rig.store.clone();
    let reused = first.refresh_token.clone();
    let (_, open) = race(&rig, second.refresh_token, move || async move {
        assert!(matches!(store.refresh(&reused).await.unwrap(), Refresh::Refused));
    })
    .await;
    rig.db.drop().await;

    assert_eq!(open, 0, "a reused token ends every row of its family, the newest included");
}

#[tokio::test]
async fn logging_out_ends_the_row_a_refresh_of_the_same_session_is_producing() {
    let rig = skip_if_no_db!("race_logout");
    let pair = rig.store.create_session(USER, in_an_hour()).await.unwrap();
    let store = rig.store.clone();
    let token = pair.refresh_token.clone();
    let (_, open) = race(&rig, pair.refresh_token, move || async move {
        store.end_session(&token).await.unwrap();
    })
    .await;
    rig.db.drop().await;

    assert_eq!(open, 0, "logging out ends every row of the session");
}

/// A refresh of a reused token holds that token's row, then ends its family in `id` order;
/// an ending that holds another row of the family and waits for the token's row forms a
/// cycle, and PostgreSQL aborts one of the two. A refresh that is aborted refuses the token,
/// as it was about to: the ending that won ends the family.
#[tokio::test]
async fn a_refresh_aborted_to_break_a_deadlock_refuses_its_token() {
    let rig = skip_if_no_db!("race_deadlock");
    let first = rig.store.create_session(USER, in_an_hour()).await.unwrap();
    let Refresh::Rotated(_) = rig.store.refresh(&first.refresh_token).await.unwrap() else {
        panic!("the first refresh rotates");
    };
    sqlx::query(
        "UPDATE auth.sessions SET rotated_at = rotated_at - 3600 WHERE rotated_at IS NOT NULL",
    )
    .execute(&rig.pool)
    .await
    .unwrap();

    // The ending: the family's newest row first. Its deadlock check waits longer than the
    // refresh's, so the refresh is the one PostgreSQL aborts.
    let mut ending = rig.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL deadlock_timeout = '30s'")
        .execute(&mut *ending)
        .await
        .unwrap();
    sqlx::query("SELECT 1 FROM auth.sessions WHERE rotated_at IS NULL FOR UPDATE")
        .execute(&mut *ending)
        .await
        .unwrap();
    let store = rig.store.clone();
    let reused = first.refresh_token.clone();
    let refresh = tokio::spawn(async move { store.refresh(&reused).await });
    until_waiting(&rig.pool, &["transactionid", "tuple"], "the refresh's family ending").await;
    sqlx::query("SELECT 1 FROM auth.sessions WHERE rotated_at IS NOT NULL FOR UPDATE")
        .execute(&mut *ending)
        .await
        .unwrap();
    sqlx::query("UPDATE auth.sessions SET revoked_at = NOW() WHERE user_id = $1")
        .bind(USER)
        .execute(&mut *ending)
        .await
        .unwrap();
    ending.commit().await.unwrap();
    let refreshed = refresh.await.unwrap();
    rig.db.drop().await;

    assert!(
        matches!(refreshed, Ok(Refresh::Refused)),
        "an aborted refresh refuses its token rather than failing: {refreshed:?}"
    );
}
