#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable
//! The two computations of a period flag agree: the SQL a projected read runs, and the
//! Rust a read that shapes whole documents runs, given the same instant.
//!
//! One statement builds every row from its own `now()`, projects the three flags of each
//! in SQL, and returns that `now()`; the Rust computation is then run against the same
//! instant. The rows' dates are days from today in `Pacific/Kiritimati` (+14) or
//! `Pacific/Pago_Pago` (-11), 25 hours apart, so the two dates differ at every instant and
//! a computation that read either row in the other's zone, or a zoneless row in anything
//! but the default zone, disagrees on some row whenever it runs. Each row is also checked
//! against the stated rules, so the two cannot agree on a wrong answer.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** safe (no table)

use fraiseql_core::{
    db::{
        PeriodKind, PeriodRead, PostgresProjectionGenerator, ProjectionField,
        postgres::PostgresAdapter, traits::DatabaseAdapter,
    },
    fraiseql_time::jiff::Timestamp,
    runtime::period,
    schema::{PeriodFlag, PeriodFlagKind},
};
use serde_json::{Map, Value};

const KIRITIMATI: &str = "Pacific/Kiritimati";
const PAGO_PAGO: &str = "Pacific/Pago_Pago";

/// A row: its zone (`None`, no zone key), its start and end as days from that zone's
/// today, and its exclusion key's stored JSON.
struct Row {
    zone:     Option<&'static str>,
    start:    Option<i32>,
    end:      Option<i32>,
    excluded: &'static str,
}

const fn row(zone: Option<&'static str>, start: Option<i32>, end: Option<i32>) -> Row {
    Row {
        zone,
        start,
        end,
        excluded: "null",
    }
}

fn rows() -> Vec<Row> {
    let mut rows = Vec::new();
    for zone in [Some(KIRITIMATI), Some(PAGO_PAGO), None] {
        for start in [-1, 0, 1] {
            for end in [None, Some(-1), Some(0), Some(1)] {
                rows.push(row(zone, Some(start), end));
            }
        }
        rows.push(row(zone, None, Some(1)));
    }
    // Only JSON `true` excludes: a string that reads as true to a cast does not.
    for excluded in ["true", "false", "\"true\"", "1"] {
        rows.push(Row {
            excluded,
            ..row(Some(KIRITIMATI), Some(0), None)
        });
    }
    rows
}

/// The default zone a zoneless row is read in.
const DEFAULT_ZONE: &str = KIRITIMATI;

fn declared(flag: PeriodFlagKind) -> PeriodFlag {
    PeriodFlag {
        name: "stay".to_string(),
        flag,
        start: "startDate".to_string(),
        end: Some("endDate".to_string()),
        zone: Some("timeZone".to_string()),
        default_zone: DEFAULT_ZONE.to_string(),
        exclude_when: Some("cancelled".to_string()),
    }
}

/// `row` as SQL building its stored document, its dates from `now()` in its zone.
fn document_sql(row: &Row) -> String {
    let zone = row.zone.unwrap_or(DEFAULT_ZONE);
    let date = |days: Option<i32>| {
        days.map_or_else(
            || "NULL::text".to_string(),
            |d| format!("((now() AT TIME ZONE '{zone}')::date + {d})::text"),
        )
    };
    let zone_key = row.zone.map_or_else(String::new, |z| format!(", 'time_zone', '{z}'"));
    format!(
        "jsonb_build_object('start_date', {}, 'end_date', {}, 'cancelled', '{}'::jsonb{zone_key})",
        date(row.start),
        date(row.end),
        row.excluded,
    )
}

/// `(current, past, future)` by the stated rules.
fn by_the_rules(row: &Row) -> (bool, bool, bool) {
    let excluded = row.excluded == "true";
    let current = row.start.is_some_and(|s| s <= 0) && row.end.is_none_or(|e| e >= 0) && !excluded;
    let past = row.end.is_some_and(|e| e < 0);
    let future = row.start.is_some_and(|s| s > 0);
    (current, past, future)
}

#[tokio::test]
async fn sql_and_rust_compute_the_same_flags_from_the_same_instant() {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        return;
    };
    let adapter = PostgresAdapter::new(&url).await.unwrap();
    let rows = rows();

    let kinds = [
        ("current", PeriodKind::Current, PeriodFlagKind::Current),
        ("past", PeriodKind::Past, PeriodFlagKind::Past),
        ("future", PeriodKind::Future, PeriodFlagKind::Future),
    ];
    let fields: Vec<ProjectionField> = kinds
        .iter()
        .map(|(name, kind, _)| {
            let read = PeriodRead::new(
                *kind,
                "start_date",
                Some("end_date"),
                Some("time_zone"),
                Some("cancelled"),
                DEFAULT_ZONE,
            )
            .unwrap();
            ProjectionField::period(*name, read)
        })
        .collect();
    let projection = PostgresProjectionGenerator::new()
        .generate_typed_projection_sql(&fields)
        .unwrap();
    let documents: Vec<String> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| format!("SELECT {i} AS i, {} AS data", document_sql(row)))
        .collect();
    let sql = format!(
        "SELECT i, data, ({projection})::jsonb AS flags, \
         (extract(epoch FROM now()) * 1000000)::bigint AS now_us \
         FROM ({}) AS t ORDER BY i",
        documents.join(" UNION ALL ")
    );
    let answer = adapter.execute_raw_query(&sql).await.unwrap();
    assert_eq!(answer.len(), rows.len());

    for (row, read) in rows.iter().zip(&answer) {
        let now = Timestamp::from_microsecond(read["now_us"].as_i64().unwrap()).unwrap();
        let document: Map<String, Value> = read["data"].as_object().unwrap().clone();
        let rust: Vec<bool> = kinds
            .iter()
            .map(|(_, _, kind)| period::flag(&declared(*kind), &document, now).unwrap())
            .collect();
        let sql: Vec<bool> = kinds
            .iter()
            .map(|(name, ..)| read["flags"][name].as_bool().unwrap_or_else(|| panic!("{read:?}")))
            .collect();
        let rules: [bool; 3] = by_the_rules(row).into();
        assert_eq!(sql, rules, "SQL, by the rules: {document:?}");
        assert_eq!(rust, sql, "Rust and SQL: {document:?}");
    }
}

/// A zone neither path knows is refused by both, each naming the period and the key.
#[tokio::test]
async fn an_unknown_zone_is_refused_by_both() {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        return;
    };
    let adapter = PostgresAdapter::new(&url).await.unwrap();
    let read = PeriodRead::new(
        PeriodKind::Current,
        "start_date",
        None,
        Some("time_zone"),
        None,
        DEFAULT_ZONE,
    )
    .unwrap();
    let projection = PostgresProjectionGenerator::new()
        .generate_typed_projection_sql(&[ProjectionField::period("current", read)])
        .unwrap();
    let sql = format!(
        "SELECT {projection} FROM (SELECT jsonb_build_object('start_date', '2026-01-01', \
         'time_zone', 'Mars/Olympus_Mons') AS data) AS t"
    );
    let err = adapter
        .execute_raw_query(&sql)
        .await
        .expect_err("the database refuses the zone");
    assert!(err.to_string().contains("Mars/Olympus_Mons"), "{err}");

    let document =
        serde_json::json!({ "start_date": "2026-01-01", "time_zone": "Mars/Olympus_Mons" });
    let err = period::flag(
        &declared(PeriodFlagKind::Current),
        document.as_object().unwrap(),
        Timestamp::now(),
    )
    .expect_err("Rust refuses the zone");
    let message = err.to_string();
    assert!(
        message.contains("stay")
            && message.contains("timeZone")
            && message.contains("Mars/Olympus_Mons"),
        "{message}"
    );
}
