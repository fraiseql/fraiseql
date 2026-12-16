//! A refusal written in SQL reaches the engine as `FraiseQLError::Refused`.
//!
//! A rule in the database refuses a request by raising `insufficient_privilege` (SQLSTATE
//! `42501`) with the message `forbidden:<identifier>`. The identifier is read from the
//! error's own `MESSAGE`, on a read and on a write alike. Its `DETAIL` is never read, and
//! every other `42501`, PostgreSQL's own "permission denied" included, stays a `Database`
//! error with its SQLSTATE, as the boot's provisioning step reads it.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** drops and recreates its own `p3173_carrier` schema and `p3173_reader`
//! role → run `--test-threads=1`.
#![cfg(all(feature = "postgres", feature = "test-postgres"))]
#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable

use fraiseql_db::{DatabaseAdapter as _, PostgresAdapter, WriteRequest, Writer as _};
use fraiseql_error::FraiseQLError;
use tokio_postgres::NoTls;

const SCHEMA: &str = "p3173_carrier";

async fn setup() -> PostgresAdapter {
    let url = fraiseql_test_support::database_url();
    let (client, conn) = tokio_postgres::connect(&url, NoTls).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    client
        .batch_execute(&format!(
            "DROP SCHEMA IF EXISTS {SCHEMA} CASCADE;
             DROP ROLE IF EXISTS p3173_reader;
             CREATE ROLE p3173_reader NOLOGIN;
             CREATE SCHEMA {SCHEMA};
             GRANT USAGE ON SCHEMA {SCHEMA} TO p3173_reader;
             CREATE TABLE {SCHEMA}.tb_secret (id int);
             CREATE FUNCTION {SCHEMA}.fn_raise(p_message text, p_detail text)
                 RETURNS SETOF int LANGUAGE plpgsql AS $$
                 BEGIN
                     RAISE EXCEPTION USING MESSAGE = p_message, ERRCODE = '42501',
                         DETAIL = p_detail;
                 END $$;
             CREATE FUNCTION {SCHEMA}.fn_close() RETURNS SETOF int LANGUAGE plpgsql AS $$
                 BEGIN
                     RAISE EXCEPTION 'forbidden:order_close' USING ERRCODE = '42501';
                 END $$;"
        ))
        .await
        .unwrap();
    PostgresAdapter::new(&url).await.unwrap()
}

/// The error a read raising `message` (and `detail`) as `42501` becomes.
async fn read_raising(adapter: &PostgresAdapter, message: &str, detail: &str) -> FraiseQLError {
    adapter
        .execute_raw_query(&format!("SELECT * FROM {SCHEMA}.fn_raise('{message}', '{detail}')"))
        .await
        .expect_err("the read must be refused")
}

fn assert_refused(err: &FraiseQLError, identifier: &str) {
    let FraiseQLError::Refused { identifier: got } = err else {
        panic!("expected a refusal, got {err:?}");
    };
    assert_eq!(got, identifier, "the identifier is the message's: {err:?}");
}

fn assert_database_42501(err: &FraiseQLError) {
    let FraiseQLError::Database { sql_state, .. } = err else {
        panic!("expected a database error, got {err:?}");
    };
    assert_eq!(sql_state.as_deref(), Some("42501"), "{err:?}");
}

#[tokio::test]
async fn a_read_refused_by_rule_names_its_identifier() {
    let adapter = setup().await;
    let err = read_raising(&adapter, "forbidden:region", "region_outside_scope").await;
    assert_refused(&err, "region");
}

#[tokio::test]
#[allow(clippy::disallowed_methods)] // Reason: the adapter's own test, which drives its write directly
async fn a_write_refused_by_rule_names_its_identifier() {
    let adapter = setup().await;
    let err = adapter
        .execute_write(&WriteRequest::new(&format!("{SCHEMA}.fn_close"), &[]), &|_| Ok(()))
        .await
        .expect_err("the write must be refused");
    assert_refused(&err, "order_close");
}

/// The identifier is the `MESSAGE`'s: a `DETAIL` shaped like a refusal names nothing, and
/// does not replace the message's own identifier.
#[tokio::test]
async fn the_detail_is_never_read() {
    let adapter = setup().await;
    let err = read_raising(&adapter, "forbidden:region", "forbidden:other").await;
    assert_refused(&err, "region");
    let err = read_raising(&adapter, "not a refusal", "forbidden:region").await;
    assert_database_42501(&err);
}

#[tokio::test]
async fn a_message_of_another_shape_stays_a_database_error() {
    let adapter = setup().await;
    let err = read_raising(&adapter, "forbidden:Region", "").await;
    assert_database_42501(&err);
}

/// PostgreSQL's own refusal of a privilege the role lacks is the operator's to fix, not a
/// rule's answer: it keeps its kind and SQLSTATE.
#[tokio::test]
async fn a_missing_privilege_stays_a_database_error() {
    let adapter = setup().await;
    let err = adapter
        .execute_raw_query(&format!(
            "DO $$ BEGIN SET LOCAL ROLE p3173_reader; PERFORM * FROM {SCHEMA}.tb_secret; END $$"
        ))
        .await
        .expect_err("the role may not read the table");
    assert_database_42501(&err);
}
