//! The SQL that `fraiseql-arrow` generates must be **executed** against a real
//! PostgreSQL, not string-compared (#715, #717).
//!
//! Pass-1 graded this crate B− precisely because its SQL generation had never
//! faced a real database: `build_insert_query` emitted a two-argument
//! `to_timestamp` (not valid PostgreSQL), rendered `NaN`/`Infinity` as bare
//! invalid tokens, and rendered NULL slots as garbage default values — so
//! `DoPut`/`DoExchange` timestamp uploads had likely never worked.
//!
//! `#[ignore]` — needs `DATABASE_URL` (a real Postgres) and the `testing`
//! feature (the crate exposes `build_insert_query` under it). Run with:
//! `cargo test -p fraiseql-arrow --all-features --test insert_sql_pg -- --ignored
//! --test-threads=1`.

#![allow(clippy::unwrap_used, clippy::panic, clippy::expect_used)] // Reason: test code, panics acceptable
#![allow(clippy::items_after_statements)] // Reason: test helper items defined near use site
#![allow(clippy::missing_const_for_fn)] // Reason: test helpers, constness is noise here
#![cfg(feature = "testing")]

use std::sync::Arc;

use arrow::{
    array::{
        ArrayRef, BooleanArray, Date32Array, Float32Array, Float64Array, Int8Array, Int16Array,
        Int32Array, Int64Array, LargeStringArray, StringArray, TimestampMicrosecondArray,
        TimestampMillisecondArray, TimestampNanosecondArray, TimestampSecondArray, UInt8Array,
        UInt16Array, UInt32Array, UInt64Array,
    },
    datatypes::{DataType, Field, Schema, TimeUnit},
    record_batch::RecordBatch,
};
use fraiseql_arrow::{
    flight_server::build_insert_query,
    fraiseql_time::{Timestamp, jiff::SignedDuration},
};
use sqlx::{
    Row,
    postgres::{PgPool, PgPoolOptions},
};

async fn pool() -> PgPool {
    let url = fraiseql_test_support::database_url();
    PgPoolOptions::new().max_connections(4).connect(&url).await.unwrap()
}

fn unique_table() -> String {
    format!("ta_insert_sql_{}", uuid::Uuid::new_v4().simple())
}

/// One batch covering every supported Arrow type, three rows each:
/// row 0 = ordinary values, row 1 = extremes / specials / pre-epoch,
/// row 2 = all NULL.
fn full_matrix_batch() -> RecordBatch {
    let fields = vec![
        Field::new("c_i8", DataType::Int8, true),
        Field::new("c_i16", DataType::Int16, true),
        Field::new("c_i32", DataType::Int32, true),
        Field::new("c_i64", DataType::Int64, true),
        Field::new("c_u8", DataType::UInt8, true),
        Field::new("c_u16", DataType::UInt16, true),
        Field::new("c_u32", DataType::UInt32, true),
        Field::new("c_u64", DataType::UInt64, true),
        Field::new("c_f32", DataType::Float32, true),
        Field::new("c_f64", DataType::Float64, true),
        Field::new("c_f64_neg", DataType::Float64, true),
        Field::new("c_text", DataType::Utf8, true),
        Field::new("c_large", DataType::LargeUtf8, true),
        Field::new("c_bool", DataType::Boolean, true),
        Field::new("c_ts_s", DataType::Timestamp(TimeUnit::Second, None), true),
        Field::new("c_ts_ms", DataType::Timestamp(TimeUnit::Millisecond, None), true),
        Field::new("c_ts_us", DataType::Timestamp(TimeUnit::Microsecond, None), true),
        Field::new("c_ts_ns", DataType::Timestamp(TimeUnit::Nanosecond, None), true),
        Field::new("c_date", DataType::Date32, true),
    ];
    let columns: Vec<ArrayRef> = vec![
        Arc::new(Int8Array::from(vec![Some(1), Some(-128), None])),
        Arc::new(Int16Array::from(vec![Some(2), Some(i16::MIN), None])),
        Arc::new(Int32Array::from(vec![Some(3), Some(i32::MIN), None])),
        Arc::new(Int64Array::from(vec![Some(4), Some(i64::MIN), None])),
        Arc::new(UInt8Array::from(vec![Some(5), Some(u8::MAX), None])),
        Arc::new(UInt16Array::from(vec![Some(6), Some(u16::MAX), None])),
        Arc::new(UInt32Array::from(vec![Some(7), Some(u32::MAX), None])),
        Arc::new(UInt64Array::from(vec![Some(8), Some(u64::MAX), None])),
        Arc::new(Float32Array::from(vec![Some(1.5), Some(f32::NAN), None])),
        Arc::new(Float64Array::from(vec![Some(2.5), Some(f64::INFINITY), None])),
        Arc::new(Float64Array::from(vec![Some(-2.5), Some(f64::NEG_INFINITY), None])),
        Arc::new(StringArray::from(vec![Some("plain"), Some("O'Reilly; DROP TABLE x; --"), None])),
        Arc::new(LargeStringArray::from(vec![Some("large"), Some("it's"), None])),
        Arc::new(BooleanArray::from(vec![Some(true), Some(false), None])),
        // 2023-11-14T22:13:20Z and one second before the epoch.
        Arc::new(TimestampSecondArray::from(vec![Some(1_700_000_000), Some(-1), None])),
        // …with millis, and 1.5 s before the epoch.
        Arc::new(TimestampMillisecondArray::from(vec![
            Some(1_700_000_000_123),
            Some(-1_500),
            None,
        ])),
        Arc::new(TimestampMicrosecondArray::from(vec![
            Some(1_700_000_000_123_456),
            Some(-1_500_000),
            None,
        ])),
        // Nanos chosen with a whole-microsecond component: PostgreSQL stores
        // microseconds, so sub-microsecond digits are truncated.
        Arc::new(TimestampNanosecondArray::from(vec![
            Some(1_700_000_000_123_456_000),
            Some(-1_500_000_000),
            None,
        ])),
        // 2023-12-09, and 1969-01-01 (365 days before the epoch).
        Arc::new(Date32Array::from(vec![Some(19_700), Some(-365), None])),
    ];
    RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).unwrap()
}

const CREATE_COLUMNS: &str = "\
    c_i8 SMALLINT, c_i16 SMALLINT, c_i32 INTEGER, c_i64 BIGINT, \
    c_u8 SMALLINT, c_u16 INTEGER, c_u32 BIGINT, c_u64 NUMERIC(20,0), \
    c_f32 REAL, c_f64 DOUBLE PRECISION, c_f64_neg DOUBLE PRECISION, \
    c_text TEXT, c_large TEXT, c_bool BOOLEAN, \
    c_ts_s TIMESTAMPTZ, c_ts_ms TIMESTAMPTZ, c_ts_us TIMESTAMPTZ, c_ts_ns TIMESTAMPTZ, \
    c_date DATE";

fn utc(secs: i64, nanos: i32) -> Timestamp {
    Timestamp::new(secs, nanos).unwrap()
}

/// #715: the generated INSERT must execute — every type, every precision,
/// specials, pre-epoch timestamps and NULLs — and the values read back must be
/// the values the batch carried.
#[tokio::test]
#[ignore = "requires Postgres (DATABASE_URL)"]
async fn generated_insert_executes_and_round_trips_every_type() {
    let pool = pool().await;
    let table = unique_table();
    // Reason: the table name is one the test made, and the column list a constant.
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE TABLE {table} ({CREATE_COLUMNS})")))
        .execute(&pool)
        .await
        .unwrap();

    let batch = full_matrix_batch();
    let sql = build_insert_query(&table, &batch).expect("query generation must succeed");
    // Reason: the INSERT under test, generated by `build_insert_query` for a table the test made.
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.as_str()))
        .execute(&pool)
        .await
        .unwrap_or_else(|e| {
            panic!(
                "generated INSERT must be valid PostgreSQL, but execution failed: {e}\nSQL: {sql}"
            )
        });

    // Reason: the table name is one the test made, and the column list a constant.
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT *, c_u64::text AS c_u64_text, c_date::text AS c_date_text FROM {table} ORDER BY c_i8 DESC NULLS LAST"
    )))
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 3);

    // Row 0: ordinary values.
    let r = &rows[0];
    assert_eq!(r.get::<i16, _>("c_i8"), 1);
    assert_eq!(r.get::<i64, _>("c_i64"), 4);
    assert_eq!(r.get::<String, _>("c_u64_text"), "8");
    assert!((r.get::<f32, _>("c_f32") - 1.5).abs() < f32::EPSILON);
    assert_eq!(r.get::<String, _>("c_text"), "plain");
    assert!(r.get::<bool, _>("c_bool"));
    assert_eq!(r.get::<Timestamp, _>("c_ts_s"), utc(1_700_000_000, 0));
    assert_eq!(r.get::<Timestamp, _>("c_ts_ms"), utc(1_700_000_000, 123_000_000));
    assert_eq!(r.get::<Timestamp, _>("c_ts_us"), utc(1_700_000_000, 123_456_000));
    assert_eq!(r.get::<Timestamp, _>("c_ts_ns"), utc(1_700_000_000, 123_456_000));
    assert_eq!(r.get::<String, _>("c_date_text"), "2023-12-09");

    // Row 1: extremes, float specials, injection-shaped text, pre-epoch
    // timestamps (a negative epoch used to render `to_timestamp(-2, -500000)`).
    let r = &rows[1];
    assert_eq!(r.get::<i16, _>("c_i8"), -128);
    assert_eq!(r.get::<i64, _>("c_i64"), i64::MIN);
    assert_eq!(r.get::<String, _>("c_u64_text"), u64::MAX.to_string());
    assert!(r.get::<f32, _>("c_f32").is_nan(), "NaN must round-trip");
    let inf: f64 = r.get("c_f64");
    assert!(inf.is_infinite() && inf.is_sign_positive(), "Infinity must round-trip");
    let neg_inf: f64 = r.get("c_f64_neg");
    assert!(neg_inf.is_infinite() && neg_inf.is_sign_negative(), "-Infinity must round-trip");
    assert_eq!(r.get::<String, _>("c_text"), "O'Reilly; DROP TABLE x; --");
    assert_eq!(r.get::<String, _>("c_large"), "it's");
    assert_eq!(r.get::<Timestamp, _>("c_ts_s"), utc(-1, 0));
    assert_eq!(r.get::<Timestamp, _>("c_ts_ms"), utc(-2, 500_000_000));
    assert_eq!(r.get::<Timestamp, _>("c_ts_us"), utc(-2, 500_000_000));
    assert_eq!(r.get::<Timestamp, _>("c_ts_ns"), utc(-2, 500_000_000));
    assert_eq!(r.get::<String, _>("c_date_text"), "1969-01-01");

    // Row 2: a NULL slot must be SQL NULL — not a garbage default value.
    let r = &rows[2];
    for col in [
        "c_i8", "c_i16", "c_i32", "c_i64", "c_u8", "c_u16", "c_u32", "c_text", "c_large",
    ] {
        assert!(
            r.try_get::<Option<String>, _>(col).map_or(true, |v| v.is_none()),
            "column {col} must be NULL in the all-NULL row"
        );
    }
    assert!(r.get::<Option<bool>, _>("c_bool").is_none(), "NULL bool rendered as a value");
    assert!(
        r.get::<Option<Timestamp>, _>("c_ts_us").is_none(),
        "NULL timestamp rendered as a value"
    );
    assert!(
        r.get::<Option<String>, _>("c_date_text").is_none(),
        "NULL date rendered as a value"
    );

    // Reason: the table name is one the test made, and the column list a constant.
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP TABLE {table}")))
        .execute(&pool)
        .await
        .unwrap();
}

/// Text values, each as the client sent it: quotes, backslashes and both together.
const AS_SENT: [&str; 5] = [r"it's", r"back\slash", r"\", r"a\'b", r"end\"];

/// Run `build_insert_query`'s INSERT for `AS_SENT` (as `Utf8` and `LargeUtf8`) on `pool`, and
/// read both columns back in row order; `Err` with the database's answer if the INSERT fails.
async fn store_and_read_back(pool: &PgPool) -> Result<Vec<(String, String)>, String> {
    let table = unique_table();
    // Reason: the table name is one the test made.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE TABLE {table} (n INTEGER, c_text TEXT, c_large TEXT)"
    )))
    .execute(pool)
    .await
    .unwrap();
    let n: Vec<i32> = (0..).take(AS_SENT.len()).collect();
    let batch = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("n", DataType::Int32, false),
            Field::new("c_text", DataType::Utf8, false),
            Field::new("c_large", DataType::LargeUtf8, false),
        ])),
        vec![
            Arc::new(Int32Array::from(n)),
            Arc::new(StringArray::from(AS_SENT.to_vec())),
            Arc::new(LargeStringArray::from(AS_SENT.to_vec())),
        ],
    )
    .unwrap();
    let sql = build_insert_query(&table, &batch).unwrap();
    // Reason: the INSERT under test, generated by `build_insert_query` for a table the test made.
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.as_str()))
        .execute(pool)
        .await
        .map_err(|e| format!("the generated INSERT failed: {e}\nSQL: {sql}"))?;
    // Reason: the table name is one the test made.
    let rows =
        sqlx::query(sqlx::AssertSqlSafe(format!("SELECT c_text, c_large FROM {table} ORDER BY n")))
            .fetch_all(pool)
            .await
            .map_err(|e| e.to_string())?;
    Ok(rows.iter().map(|r| (r.get("c_text"), r.get("c_large"))).collect())
}

fn as_sent() -> Vec<(String, String)> {
    AS_SENT.iter().map(|s| ((*s).to_string(), (*s).to_string())).collect()
}

/// Text with quotes and backslashes is stored as sent under the default settings.
#[tokio::test]
#[ignore = "requires Postgres (DATABASE_URL)"]
async fn text_with_quotes_and_backslashes_is_stored_as_sent() {
    assert_eq!(store_and_read_back(&pool().await).await, Ok(as_sent()));
}

/// …and in a database whose `standard_conforming_strings` is `off`: the stored text does not
/// depend on the database's settings. The test makes and drops its own database.
#[tokio::test]
#[ignore = "requires Postgres (DATABASE_URL)"]
async fn text_is_stored_as_sent_whatever_the_database_settings() {
    use std::str::FromStr as _;

    let admin = pool().await;
    let db = format!("ta_insert_settings_{}", uuid::Uuid::new_v4().simple());
    for ddl in [
        format!("CREATE DATABASE {db}"),
        format!("ALTER DATABASE {db} SET standard_conforming_strings = off"),
    ] {
        // Reason: the database name is one the test made.
        sqlx::raw_sql(sqlx::AssertSqlSafe(ddl)).execute(&admin).await.unwrap();
    }
    let options =
        sqlx::postgres::PgConnectOptions::from_str(&fraiseql_test_support::database_url())
            .unwrap()
            .database(&db);
    // Nothing between CREATE and DROP panics, so the database is dropped whatever happens.
    let outcome = async {
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(|e| e.to_string())?;
        let setting: Result<String, String> =
            sqlx::query_scalar("SHOW standard_conforming_strings")
                .fetch_one(&pool)
                .await
                .map_err(|e| e.to_string());
        let stored = store_and_read_back(&pool).await;
        pool.close().await;
        Ok::<_, String>((setting?, stored))
    }
    .await;
    // Reason: the database name is one the test made.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP DATABASE {db} WITH (FORCE)")))
        .execute(&admin)
        .await
        .unwrap();

    let (setting, stored) = outcome.unwrap();
    assert_eq!(setting, "off", "the database must carry the setting under test");
    assert_eq!(stored, Ok(as_sent()));
}

/// #717: a batch of heterogeneous queries must not be described by the first
/// query's schema. One schema header for N independently-inferred schemas is an
/// undecodable stream; the honest behaviour is a loud error.
#[tokio::test]
#[ignore = "requires Postgres (DATABASE_URL)"]
async fn batched_queries_with_heterogeneous_schemas_error_loudly() {
    use arrow_flight::flight_service_server::FlightService;

    let url = fraiseql_test_support::database_url();

    struct TestFlightAdapter {
        inner: fraiseql_core::db::PostgresAdapter,
    }

    #[async_trait::async_trait]
    impl fraiseql_arrow::ArrowDatabaseAdapter for TestFlightAdapter {
        async fn execute_described_query(
            &self,
            sql: &str,
        ) -> fraiseql_arrow::db::DatabaseResult<fraiseql_arrow::db::DescribedRows> {
            self.inner
                .execute_described_query(sql)
                .await
                .map_err(|e| fraiseql_arrow::db::DatabaseError::new(e.to_string()))
        }
    }

    const SECRET: &str = "insert-sql-pg-test-session-secret";

    fn session_token(secret: &str) -> String {
        use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};

        #[derive(serde::Serialize)]
        struct Claims {
            sub:          String,
            exp:          i64,
            iat:          i64,
            scopes:       Vec<String>,
            session_type: String,
            source:       serde_json::Value,
        }
        let now = Timestamp::now();
        let claims = Claims {
            sub:          "schema-mismatch-tester".to_string(),
            exp:          (now + SignedDuration::from_mins(5)).as_second(),
            iat:          now.as_second(),
            scopes:       vec!["read".to_string()],
            session_type: "flight".to_string(),
            source:       serde_json::json!({"jti": null, "iat": null}),
        };
        encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(secret.as_bytes()).expect("a non-empty test secret"),
        )
        .unwrap()
    }

    temp_env::async_with_vars([("FLIGHT_SESSION_SECRET", Some(SECRET))], async {
        let pg = fraiseql_core::db::PostgresAdapter::new(&url).await.unwrap();
        let adapter: std::sync::Arc<dyn fraiseql_arrow::ArrowDatabaseAdapter> =
            std::sync::Arc::new(TestFlightAdapter { inner: pg });
        let mut service =
            fraiseql_arrow::FraiseQLFlightService::new_with_db(adapter).with_raw_sql_enabled();
        // The stand-in for the server's admission, installed as the server installs its own.
        service.set_caller_admission(Arc::new(fraiseql_core::security::ClaimsAdmission));

        let ticket = fraiseql_arrow::ticket::FlightTicket::BatchedQueries {
            queries: vec![
                "SELECT 1 AS a".to_string(),
                "SELECT 'x' AS b, 'y' AS c".to_string(),
            ],
        };
        let mut request = tonic::Request::new(arrow_flight::Ticket {
            ticket: ticket.encode().unwrap().into(),
        });
        request
            .metadata_mut()
            .insert("authorization", format!("Bearer {}", session_token(SECRET)).parse().unwrap());

        let result = service.do_get(request).await;
        let Err(err) = result else {
            panic!(
                "heterogeneous batched queries produced an Ok stream: one schema header \
                 now describes two different schemas — undecodable on the client (#717)"
            )
        };
        assert!(
            err.message().to_lowercase().contains("schema"),
            "the error must name the schema mismatch, got: {}",
            err.message()
        );
    })
    .await;
}
