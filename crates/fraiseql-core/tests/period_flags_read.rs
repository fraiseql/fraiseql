#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable

//! Read-time period flags: `isCurrent`, `isPast` and `isFuture` computed at read time
//! against "today" in the **row's** time zone, executed against PostgreSQL.
//!
//! A booking stores a `start_date`, an `end_date` (or none) and the `time_zone` of its
//! owner; the flags are never stored. Inclusive semantics, with `today` the date of `now()`
//! in the row's zone:
//!
//! - `isCurrent`: `start <= today AND (end IS NULL OR end >= today)`, and not when the row's
//!   `exclude_when` key is `true`;
//! - `isPast`: `end < today`;
//! - `isFuture`: `start > today`.
//!
//! The clock is never moved. Each fixture row's dates are derived from the database's own
//! `now()` in that row's zone, as offsets in days from that zone's "today", so every row lands
//! on the side of its boundary the cell expects: a start or an end of exactly today, the day
//! before, the day after. The zones are `Pacific/Chatham` (+13:45 / +12:45), `Asia/Kolkata`
//! (+5:30) and `America/St_Johns` (-3:30 / -2:30), whose midnights fall on quarter and half
//! hours, and `Pacific/Kiritimati` (+14) beside `Pacific/Pago_Pago` (-11): those two are 25
//! hours apart, so their dates differ at every instant, and a read that took one zone for
//! every row gets one of them wrong whenever it runs. The schema's default zone, for a row
//! with none, is whichever of those two has a date other than UTC's at the time of the run
//! (one always does), so a fallback to UTC or to the session zone is caught too.
//!
//! A cell whose fixture and read straddle a zone's midnight would compare against two
//! different days, so each cell reads every zone's date before seeding and after reading,
//! and runs again if any moved.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** each cell creates and drops its own `tv_period_*` table.

use std::{collections::HashMap, sync::Arc};

use fraiseql_core::{
    db::{postgres::PostgresAdapter, traits::DatabaseAdapter},
    runtime::Executor,
    schema::CompiledSchema,
};
use serde_json::{Value, json};

const CHATHAM: &str = "Pacific/Chatham";
const KOLKATA: &str = "Asia/Kolkata";
const ST_JOHNS: &str = "America/St_Johns";
const KIRITIMATI: &str = "Pacific/Kiritimati";
const PAGO_PAGO: &str = "Pacific/Pago_Pago";

/// Where a row's zone comes from.
#[derive(Clone, Copy, Debug)]
enum Zone {
    /// The row's `time_zone` key holds this zone.
    Named(&'static str),
    /// The row has no `time_zone` key: the schema's default zone applies.
    Missing,
    /// The row's `time_zone` key is JSON `null`: the schema's default zone applies.
    Null,
    /// The row's `time_zone` key holds a name no time zone has; its dates are UTC's.
    Unknown(&'static str),
}

/// One period: its zone, its start and end as days from that zone's today, and whether the
/// `exclude_when` key is set.
#[derive(Clone, Copy, Debug)]
struct Spec {
    zone:      Zone,
    start:     i32,
    end:       Option<i32>,
    cancelled: bool,
}

const fn spec(zone: Zone, start: i32, end: Option<i32>, cancelled: bool) -> Spec {
    Spec {
        zone,
        start,
        end,
        cancelled,
    }
}

/// The booking rows, `id` = index + 1. Each row's `contract` (an embedded object) and the one
/// item of its `slots` list carry the period of the next row, so the embedded flags differ
/// from the row's own.
const ROWS: [Spec; 12] = [
    // Starts and ends today: current, at both inclusive boundaries.
    spec(Zone::Named(CHATHAM), 0, Some(0), false),
    // Starts tomorrow.
    spec(Zone::Named(CHATHAM), 1, Some(3), false),
    // Ended yesterday.
    spec(Zone::Named(CHATHAM), -5, Some(-1), false),
    // Open-ended, started today.
    spec(Zone::Named(KOLKATA), 0, None, false),
    // Open-ended, starts tomorrow.
    spec(Zone::Named(KOLKATA), 1, None, false),
    // Ends today.
    spec(Zone::Named(ST_JOHNS), -2, Some(0), false),
    // Current by its dates, excluded by `cancelled`.
    spec(Zone::Named(ST_JOHNS), 0, Some(0), true),
    // Today in each of two zones whose dates always differ.
    spec(Zone::Named(KIRITIMATI), 0, Some(0), false),
    spec(Zone::Named(PAGO_PAGO), 0, Some(0), false),
    // Ended yesterday in Pago Pago.
    spec(Zone::Named(PAGO_PAGO), -3, Some(-1), false),
    // No zone, and a `null` zone: the default zone's today.
    spec(Zone::Missing, 0, Some(0), false),
    spec(Zone::Null, 1, Some(2), false),
];

/// Every zone a cell's dates depend on.
const ZONES: [&str; 6] = [CHATHAM, KOLKATA, ST_JOHNS, KIRITIMATI, PAGO_PAGO, "UTC"];

/// `(isCurrent, isPast, isFuture)` as the semantics state them.
const fn flags(spec: Spec) -> (bool, bool, bool) {
    let current = spec.start <= 0
        && match spec.end {
            None => true,
            Some(end) => end >= 0,
        }
        && !spec.cancelled;
    let past = match spec.end {
        None => false,
        Some(end) => end < 0,
    };
    (current, past, spec.start > 0)
}

/// The period declared on a type whose documents carry the keys it names.
fn period(flag: &str, default_zone: &str) -> Value {
    json!({
        "name": "period",
        "flag": flag,
        "start": "start_date",
        "end": "end_date",
        "zone": "time_zone",
        "default_zone": default_zone,
        "exclude_when": "cancelled"
    })
}

/// The three flag fields of a period.
fn flag_fields(default_zone: &str) -> Vec<Value> {
    [("isCurrent", "current"), ("isPast", "past"), ("isFuture", "future")]
        .into_iter()
        .map(|(name, flag)| {
            json!({ "name": name, "field_type": "Boolean", "period": period(flag, default_zone) })
        })
        .collect()
}

/// The fields every period-bearing type stores.
fn stored_fields() -> Vec<Value> {
    vec![
        json!({ "name": "start_date", "field_type": "Date" }),
        json!({ "name": "end_date", "field_type": "Date", "nullable": true }),
        json!({ "name": "time_zone", "field_type": "String", "nullable": true }),
        json!({ "name": "cancelled", "field_type": "Boolean", "nullable": true }),
    ]
}

fn schema(view: &str, default_zone: &str) -> CompiledSchema {
    let mut term = vec![json!({ "name": "id", "field_type": "ID" })];
    term.extend(stored_fields());
    term.extend(flag_fields(default_zone));
    let mut booking = vec![
        json!({ "name": "id", "field_type": "ID" }),
        json!({ "name": "pk", "field_type": "Int" }),
        json!({ "name": "contract", "field_type": { "Object": "Term" } }),
        json!({ "name": "slots", "field_type": { "List": { "item": { "Object": "Term" } } } }),
    ];
    booking.extend(stored_fields());
    booking.extend(flag_fields(default_zone));
    let document = json!({
        "types": [
            {
                "name": "Booking",
                "sql_source": view,
                "relay": true,
                "implements": ["Node"],
                "fields": booking
            },
            { "name": "Term", "sql_source": "", "embedded": true, "fields": term }
        ],
        "interfaces": [
            { "name": "Node", "fields": [{ "name": "id", "field_type": "ID" }] }
        ],
        "queries": [
            {
                "name": "bookings", "return_type": "Booking", "returns_list": true,
                "sql_source": view, "auto_params": { "has_where": true }
            },
            {
                "name": "bookingsConnection", "return_type": "Booking", "returns_list": true,
                "sql_source": view, "relay": true, "relay_cursor_column": "pk"
            }
        ]
    });
    CompiledSchema::from_json(&document.to_string(), false)
        .unwrap_or_else(|e| panic!("load the schema: {e}"))
}

/// A JSON object, in SQL, carrying the period `spec`, its dates derived from `now()` in its
/// zone (`default_zone` where it has none).
fn period_sql(spec: Spec, default_zone: &str) -> String {
    let zone = match spec.zone {
        Zone::Named(zone) => zone,
        Zone::Missing | Zone::Null => default_zone,
        Zone::Unknown(_) => "UTC",
    };
    let today = format!("(now() AT TIME ZONE '{zone}')::date");
    let end = spec
        .end
        .map_or_else(|| "NULL".to_string(), |end| format!("to_jsonb(({today} + {end})::text)"));
    let zone_key = match spec.zone {
        Zone::Named(zone) | Zone::Unknown(zone) => {
            format!("jsonb_build_object('time_zone', '{zone}')")
        },
        Zone::Missing => "'{}'::jsonb".to_string(),
        Zone::Null => "jsonb_build_object('time_zone', NULL)".to_string(),
    };
    format!(
        "(jsonb_build_object('start_date', ({today} + {start})::text, 'cancelled', {cancelled}) \
         || jsonb_strip_nulls(jsonb_build_object('end_date', {end})) || {zone_key})",
        start = spec.start,
        cancelled = spec.cancelled,
    )
}

/// Every zone's date, as the database reads it now.
async fn dates(adapter: &PostgresAdapter) -> Vec<Value> {
    let zones: Vec<String> = ZONES.iter().map(|z| format!("'{z}'")).collect();
    let rows: Vec<HashMap<String, Value>> = adapter
        .execute_raw_query(&format!(
            "SELECT (now() AT TIME ZONE z)::date::text AS d FROM unnest(ARRAY[{}]) AS z",
            zones.join(", ")
        ))
        .await
        .unwrap();
    rows.into_iter().map(|mut r| r.remove("d").unwrap()).collect()
}

/// The schema's default zone for this run: one of Kiritimati and Pago Pago, whichever has a
/// date other than UTC's now.
async fn default_zone(adapter: &PostgresAdapter) -> &'static str {
    let rows: Vec<HashMap<String, Value>> = adapter
        .execute_raw_query(&format!(
            "SELECT (now() AT TIME ZONE '{KIRITIMATI}')::date <> (now() AT TIME ZONE 'UTC')::date \
             AS kiritimati"
        ))
        .await
        .unwrap();
    if rows[0]["kiritimati"] == json!(true) {
        KIRITIMATI
    } else {
        PAGO_PAGO
    }
}

/// A table of the cell's own, `tv_<tag>`, holding `rows`, and an executor over it.
struct Cell {
    adapter:  PostgresAdapter,
    executor: Executor,
}

async fn cell(tag: &str, rows: &[Spec]) -> Option<Cell> {
    let url = fraiseql_test_support::try_database_url()?;
    let adapter = PostgresAdapter::new(&url).await.unwrap();
    let view = format!("tv_{tag}");
    let default_zone = default_zone(&adapter).await;
    let values: Vec<String> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let pk = i + 1;
            let next = rows[(i + 1) % rows.len()];
            let next = period_sql(next, default_zone);
            format!(
                "({pk}, jsonb_build_object('id', '{pk}', 'pk', {pk}, 'contract', \
                 {next} || jsonb_build_object('id', 'c{pk}'), 'slots', \
                 jsonb_build_array({next} || jsonb_build_object('id', 's{pk}'))) || {own})",
                own = period_sql(*row, default_zone),
            )
        })
        .collect();
    for ddl in [
        format!("DROP TABLE IF EXISTS {view}"),
        format!("CREATE TABLE {view} (pk bigint, data jsonb)"),
        format!("INSERT INTO {view} VALUES {}", values.join(", ")),
    ] {
        let _: Vec<HashMap<String, Value>> = adapter.execute_raw_query(&ddl).await.unwrap();
    }
    let executor = Executor::new_with_relay(
        schema(&view, default_zone),
        Arc::new(PostgresAdapter::new(&url).await.unwrap()),
    );
    Some(Cell { adapter, executor })
}

/// `read` over a fresh cell, run again when a zone's date moved between seeding and reading.
/// `None` when no database is available.
async fn stable<T, F>(tag: &str, rows: &[Spec], read: F) -> Option<T>
where
    F: AsyncFn(&Executor) -> T,
{
    for _ in 0..3 {
        let cell = cell(tag, rows).await?;
        let before = dates(&cell.adapter).await;
        let out = read(&cell.executor).await;
        if dates(&cell.adapter).await == before {
            return Some(out);
        }
    }
    panic!("a zone's date moved during each of three runs");
}

/// The response of `query`, which must have no errors.
async fn data(executor: &Executor, query: &str) -> Value {
    let response = executor.execute(query, None).await.unwrap_or_else(|e| panic!("{query}: {e}"));
    assert!(response.get("errors").is_none(), "{query}: {response}");
    response["data"].clone()
}

/// The rows of `root` in `data`, a list or a connection's nodes, ordered by `id`.
fn rows_of(data: &Value, root: &str) -> Vec<Value> {
    let rows = &data[root];
    let mut rows: Vec<Value> = rows.get("edges").map_or_else(
        || rows.as_array().unwrap_or_else(|| panic!("{data}")).clone(),
        |edges| edges.as_array().unwrap().iter().map(|e| e["node"].clone()).collect(),
    );
    rows.sort_by_key(|r| r["id"].as_str().unwrap().parse::<usize>().unwrap());
    rows
}

/// The three flags of `object`.
fn flags_of(object: &Value) -> (Value, Value, Value) {
    (
        object["isCurrent"].clone(),
        object["isPast"].clone(),
        object["isFuture"].clone(),
    )
}

fn expected(spec: Spec) -> (Value, Value, Value) {
    let (current, past, future) = flags(spec);
    (json!(current), json!(past), json!(future))
}

const FLAGS: &str = "isCurrent isPast isFuture";

/// The flags of each row, of its embedded object and of its list item, on `root`.
fn assert_flags(data: &Value, root: &str) {
    let rows = rows_of(data, root);
    assert_eq!(rows.len(), ROWS.len(), "{data}");
    for (i, row) in rows.iter().enumerate() {
        let next = ROWS[(i + 1) % ROWS.len()];
        assert_eq!(flags_of(row), expected(ROWS[i]), "row {}: {:?}: {row}", i + 1, ROWS[i]);
        assert_eq!(flags_of(&row["contract"]), expected(next), "contract of row {}: {row}", i + 1);
        assert_eq!(flags_of(&row["slots"][0]), expected(next), "slot of row {}: {row}", i + 1);
    }
}

/// A document read projects the flags in SQL, at the root, in an embedded object and in a
/// list item.
#[tokio::test]
async fn a_document_read_computes_the_flags_in_each_rows_zone() {
    let query =
        format!("{{ bookings {{ id {FLAGS} contract {{ {FLAGS} }} slots {{ {FLAGS} }} }} }}");
    let Some(data) =
        stable("period_document", &ROWS, async |executor| data(executor, &query).await).await
    else {
        return;
    };
    assert_flags(&data, "bookings");
}

/// A relay connection reads each row whole and shapes it after the fetch: the flags agree
/// with the document read's.
#[tokio::test]
async fn a_connection_read_computes_the_same_flags() {
    let query = format!(
        "{{ bookingsConnection(first: 50) {{ edges {{ node {{ id {FLAGS} contract {{ {FLAGS} }} \
         slots {{ {FLAGS} }} }} }} }} }}"
    );
    let Some(data) =
        stable("period_connection", &ROWS, async |executor| data(executor, &query).await).await
    else {
        return;
    };
    assert_flags(&data, "bookingsConnection");
}

/// A row whose zone the database does not know is a read error naming the period and the
/// key, not a row read in some other zone.
#[tokio::test]
async fn an_unknown_zone_is_a_read_error_naming_the_key() {
    let rows = [spec(Zone::Unknown("Mars/Olympus_Mons"), 0, Some(0), false)];
    let Some(cell) = cell("period_unknown_zone", &rows).await else {
        return;
    };
    let response = cell
        .executor
        .execute("{ bookings { id isCurrent } }", None)
        .await
        .unwrap_or_else(|e| json!({ "errors": [{ "message": e.to_string() }] }));
    let errors = response["errors"].to_string();
    assert!(
        errors.contains("time_zone") && errors.contains("period"),
        "the error names the period and its zone key: {response}"
    );
    assert!(errors.contains("Mars/Olympus_Mons"), "and the zone: {response}");
}
