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
        json!({ "name": "next_id", "field_type": "ID" }),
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
                "fields": booking,
                "relationships": [{
                    "name": "next", "target_type": "Booking", "cardinality": "ManyToOne",
                    "foreign_key": "next_id", "referenced_key": "id"
                }]
            },
            { "name": "Term", "sql_source": "", "embedded": true, "fields": term },
            {
                "name": "Ledger",
                "sql_source": format!("{view}_ledger"),
                "relay": true,
                "fields": [
                    { "name": "id", "field_type": "ID" },
                    { "name": "pk", "field_type": "Int" },
                    { "name": "booking_id", "field_type": "ID" }
                ],
                "relationships": [{
                    "name": "booking", "target_type": "Booking", "cardinality": "ManyToOne",
                    "foreign_key": "booking_id", "referenced_key": "id"
                }]
            }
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
            },
            {
                "name": "ledgersConnection", "return_type": "Ledger", "returns_list": true,
                "sql_source": format!("{view}_ledger"), "relay": true,
                "relay_cursor_column": "pk"
            },
            {
                "name": "nodes", "return_type": "Node", "returns_list": true,
                "sql_source": view
            },
            {
                "name": "bookingsFromFunction", "return_type": "Booking", "returns_list": true,
                "function": "listBookings"
            }
        ],
        "mutations": [
            {
                "name": "touchBooking", "return_type": "Booking",
                "sql_source": format!("fn_{view}"),
                "operation": { "Update": { "table": view } }, "changelog": false,
                "arguments": [{ "name": "pk", "arg_type": "Int", "nullable": false }]
            }
        ],
        "subscriptions": [{ "name": "bookingChanged", "return_type": "Booking" }]
    });
    CompiledSchema::from_json(&document.to_string(), false)
        .unwrap_or_else(|e| panic!("load the schema: {e}"))
}

/// The ledgers alone, each embedding its stay: a period type whose read scopes its rows by
/// tenant, as the ledgers' reads scope theirs, so a stay is read as a level of its own,
/// filtered on the tenant key it carries. Ledger is the schema's one Node type.
fn scoped_schema(view: &str, default_zone: &str) -> CompiledSchema {
    let mut stay = vec![
        json!({ "name": "id", "field_type": "ID" }),
        json!({ "name": "tenant_id", "field_type": "String" }),
    ];
    stay.extend(stored_fields());
    stay.extend(flag_fields(default_zone));
    let ledgers = format!("{view}_ledger");
    let scope = json!({ "tenant_id": { "source": "jwt", "claim": "tenant" } });
    let document = json!({
        "types": [
            {
                "name": "Ledger",
                "sql_source": ledgers,
                "relay": true,
                "implements": ["Node"],
                "fields": [
                    { "name": "id", "field_type": "ID" },
                    { "name": "pk", "field_type": "Int" },
                    {
                        "name": "stay", "field_type": { "Object": "Stay" },
                        "scoped_like_parent": true
                    }
                ]
            },
            { "name": "Stay", "sql_source": format!("{view}_stay"), "fields": stay }
        ],
        "interfaces": [
            { "name": "Node", "fields": [{ "name": "id", "field_type": "ID" }] }
        ],
        "queries": [
            {
                "name": "ledgers", "return_type": "Ledger", "returns_list": true,
                "sql_source": ledgers, "inject_params": scope
            },
            {
                "name": "ledgersConnection", "return_type": "Ledger", "returns_list": true,
                "sql_source": ledgers, "relay": true, "relay_cursor_column": "pk",
                "inject_params": scope
            },
            {
                "name": "stays", "return_type": "Stay", "returns_list": true,
                "sql_source": format!("{view}_stay"), "inject_params": scope
            }
        ]
    });
    CompiledSchema::from_json(&document.to_string(), false)
        .unwrap_or_else(|e| panic!("load the scoped schema: {e}"))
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
    cell_of(tag, rows, schema).await
}

/// [`cell`], its executor over the schema `build` makes.
async fn cell_of(
    tag: &str,
    rows: &[Spec],
    build: fn(&str, &str) -> CompiledSchema,
) -> Option<Cell> {
    let url = fraiseql_test_support::try_database_url()?;
    let adapter = PostgresAdapter::new(&url).await.unwrap();
    let view = format!("tv_{tag}");
    let default_zone = default_zone(&adapter).await;
    let values: Vec<String> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let pk = i + 1;
            let next_pk = (i + 1) % rows.len() + 1;
            let next = rows[(i + 1) % rows.len()];
            let next = period_sql(next, default_zone);
            format!(
                "({pk}, jsonb_build_object('id', '{pk}', 'pk', {pk}, 'next_id', '{next_pk}', \
                 'contract', \
                 {next} || jsonb_build_object('id', 'c{pk}'), 'slots', \
                 jsonb_build_array({next} || jsonb_build_object('id', 's{pk}'))) || {own})",
                own = period_sql(*row, default_zone),
            )
        })
        .collect();
    // One ledger row per booking, `L<pk>` naming booking `<pk>`: a type with no period whose
    // rows embed one that has.
    // Each embeds stay `S<pk>` too, booking `<pk>`'s period, of tenant `t1` as the ledger is:
    // the scoped schema's level.
    let stay = |i: usize, row: &Spec| {
        format!(
            "{own} || jsonb_build_object('id', 'S{pk}', 'tenant_id', 't1')",
            pk = i + 1,
            own = period_sql(*row, default_zone),
        )
    };
    let stays: Vec<String> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| format!("({}, 't1', {})", i + 1, stay(i, row)))
        .collect();
    let ledgers: Vec<String> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            format!(
                "({pk}, 't1', jsonb_build_object('id', 'L{pk}', 'pk', {pk}, 'booking_id', \
                 '{pk}', 'tenant_id', 't1', 'stay', {stay}))",
                pk = i + 1,
                stay = stay(i, row),
            )
        })
        .collect();
    for ddl in [
        format!("DROP TABLE IF EXISTS {view}"),
        format!("CREATE TABLE {view} (pk bigint, data jsonb)"),
        format!("INSERT INTO {view} VALUES {}", values.join(", ")),
        format!("DROP TABLE IF EXISTS {view}_ledger"),
        format!("CREATE TABLE {view}_ledger (pk bigint, tenant_id text, data jsonb)"),
        format!("INSERT INTO {view}_ledger VALUES {}", ledgers.join(", ")),
        format!("DROP TABLE IF EXISTS {view}_stay"),
        format!("CREATE TABLE {view}_stay (pk bigint, tenant_id text, data jsonb)"),
        format!("INSERT INTO {view}_stay VALUES {}", stays.join(", ")),
    ]
    .into_iter()
    .chain(touch_function(&view))
    {
        let _: Vec<HashMap<String, Value>> = adapter.execute_raw_query(&ddl).await.unwrap();
    }
    let executor = Executor::new_with_relay(
        build(&view, default_zone),
        Arc::new(PostgresAdapter::new(&url).await.unwrap()),
    );
    Some(Cell { adapter, executor })
}

/// The mutation response contract, and `fn_<view>(pk)`: a write that changes nothing and
/// answers row `pk`'s document whole, as a mutation's function returns its entity.
fn touch_function(view: &str) -> Vec<String> {
    let response_columns = "succeeded BOOLEAN, state_changed BOOLEAN, \
         error_class app.mutation_error_class, status_detail TEXT, http_status SMALLINT, \
         message TEXT, entity_id UUID, entity_type TEXT, entity JSONB, updated_fields TEXT[], \
         cascade JSONB, error_detail JSONB, metadata JSONB";
    vec![
        "DO $$ BEGIN CREATE SCHEMA IF NOT EXISTS app; \
         EXCEPTION WHEN duplicate_schema OR unique_violation THEN NULL; END $$"
            .to_string(),
        "DO $$ BEGIN CREATE TYPE app.mutation_error_class AS ENUM ('validation','conflict',\
         'not_found','unauthorized','forbidden','internal','transaction_failed','timeout',\
         'rate_limited','service_unavailable'); \
         EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END $$"
            .to_string(),
        format!(
            "DO $$ BEGIN CREATE TYPE app.mutation_response AS ({response_columns}); \
             EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END $$"
        ),
        format!("DROP FUNCTION IF EXISTS fn_{view}(int)"),
        format!(
            "CREATE FUNCTION fn_{view}(p_pk int) RETURNS app.mutation_response \
             LANGUAGE plpgsql AS $$ DECLARE r app.mutation_response; BEGIN \
             r.succeeded := true; r.state_changed := false; r.message := ''; \
             r.entity_type := 'Booking'; \
             r.entity := (SELECT data FROM {view} WHERE pk = p_pk); \
             RETURN r; END; $$"
        ),
    ]
}

/// `read` over a fresh cell, run again when a zone's date moved between seeding and reading.
/// `None` when no database is available.
async fn stable<T, F>(tag: &str, rows: &[Spec], read: F) -> Option<T>
where
    F: AsyncFn(&Executor) -> T,
{
    stable_of(tag, rows, schema, read).await
}

/// [`stable`], over the schema `build` makes.
async fn stable_of<T, F>(
    tag: &str,
    rows: &[Spec],
    build: fn(&str, &str) -> CompiledSchema,
    read: F,
) -> Option<T>
where
    F: AsyncFn(&Executor) -> T,
{
    for _ in 0..3 {
        let cell = cell_of(tag, rows, build).await?;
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

/// The match of `query` over the executor's schema, as REST resolves a route to one.
fn matched(executor: &Executor, query: &str) -> fraiseql_core::runtime::QueryMatch {
    fraiseql_core::runtime::QueryMatcher::new(executor.whole_schema().clone())
        .match_query(query, None)
        .unwrap_or_else(|e| panic!("{query}: {e}"))
}

/// A direct read, as REST makes one, takes each document whole and computes its flags after
/// the fetch: they agree with the document read's.
#[tokio::test]
async fn a_direct_read_computes_the_same_flags() {
    let query =
        format!("{{ bookings {{ id {FLAGS} contract {{ {FLAGS} }} slots {{ {FLAGS} }} }} }}");
    let Some(rows) = stable("period_direct", &ROWS, async |executor| {
        executor
            .execute_query_direct(&matched(executor, &query), None, None, None)
            .await
            .unwrap_or_else(|e| panic!("{query}: {e}"))
    })
    .await
    else {
        return;
    };
    let rows = rows.get("data").map_or(rows.clone(), |data| data["bookings"].clone());
    assert_flags(&json!({ "bookings": rows }), "bookings");
}

/// A composed read, as REST makes one for a read with an embed, takes each level's
/// documents whole: the flags agree with the document read's, at the root and in the
/// embedded row.
#[tokio::test]
async fn a_composed_read_computes_the_same_flags_at_every_level() {
    let query =
        format!("{{ bookings {{ id {FLAGS} contract {{ {FLAGS} }} slots {{ {FLAGS} }} }} }}");
    let next = fraiseql_core::runtime::EmbedSelection {
        relationship: "next".to_string(),
        output_key: "next".to_string(),
        fields: ["id", "isCurrent", "isPast", "isFuture"].map(str::to_string).to_vec(),
        ..fraiseql_core::runtime::EmbedSelection::default()
    };
    let Some(rows) = stable("period_composed", &ROWS, async |executor| {
        executor
            .execute_query_composed(
                &matched(executor, &query),
                std::slice::from_ref(&next),
                &[],
                None,
                None,
                None,
            )
            .await
            .unwrap_or_else(|e| panic!("{query}: {e}"))
    })
    .await
    else {
        return;
    };
    let rows = rows.get("data").map_or(rows.clone(), |data| data["bookings"].clone());
    let data = json!({ "bookings": rows });
    assert_flags(&data, "bookings");
    for (i, row) in rows_of(&data, "bookings").iter().enumerate() {
        let next = ROWS[(i + 1) % ROWS.len()];
        assert_eq!(flags_of(&row["next"]), expected(next), "next of row {}: {row}", i + 1);
    }
}

/// A relay page of a type with no period, as REST makes one for a connection with an embed,
/// computes the flags of the rows it embeds.
#[tokio::test]
async fn a_relay_page_computes_the_flags_of_the_rows_it_embeds() {
    // The REST relay route's match: the root selects the node's fields, and the runner reads
    // them as `edges { cursor node { … } } pageInfo { … }`.
    let query = "{ ledgersConnection(first: 50) { id } }";
    let booking = fraiseql_core::runtime::EmbedSelection {
        relationship: "booking".to_string(),
        output_key: "booking".to_string(),
        fields: ["id", "isCurrent", "isPast", "isFuture"].map(str::to_string).to_vec(),
        ..fraiseql_core::runtime::EmbedSelection::default()
    };
    let Some(page) = stable("period_relay_embed", &ROWS, async |executor| {
        executor
            .execute_relay_composed(
                &matched(executor, query),
                std::slice::from_ref(&booking),
                &[],
                None,
                None,
            )
            .await
            .unwrap_or_else(|e| panic!("{query}: {e}"))
    })
    .await
    else {
        return;
    };
    let edges = page["data"]["ledgersConnection"]["edges"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(edges.len(), ROWS.len(), "{page}");
    for edge in &edges {
        let booking = &edge["node"]["booking"];
        let pk: usize = booking["id"]
            .as_str()
            .and_then(|id| id.parse().ok())
            .unwrap_or_else(|| panic!("an embedded booking with no id: {edge}"));
        assert_eq!(flags_of(booking), expected(ROWS[pk - 1]), "booking {pk}: {edge}");
    }
}

/// A caller whose token names tenant `t1`, the tenant of every ledger and stay.
fn tenant_t1() -> fraiseql_core::security::SecurityContext {
    fraiseql_core::security::SecurityContext {
        user_id:          "user-1".into(),
        roles:            vec![],
        tenant_id:        None,
        scopes:           vec![],
        attributes:       HashMap::from([("tenant".to_string(), json!("t1"))]),
        request_id:       "req-1".to_string(),
        ip_address:       None,
        expires_at:       fraiseql_time::Timestamp::now()
            + fraiseql_time::jiff::SignedDuration::from_hours(1),
        authenticated_at: fraiseql_time::Timestamp::now(),
        issuer:           None,
        audience:         None,
        email:            None,
        display_name:     None,
    }
}

/// Each ledger's stay whose flags are not its period's: on `root`, a list or a connection,
/// or (no root) on each of the response's `node(id:)` reads.
fn wrong_stay_flags(data: &Value, root: Option<&str>) -> Vec<String> {
    let ledgers: Vec<Value> = match root {
        Some(root) => data[root].get("edges").map_or_else(
            || data[root].as_array().cloned().unwrap_or_default(),
            |edges| edges.as_array().unwrap().iter().map(|e| e["node"].clone()).collect(),
        ),
        None => data.as_object().unwrap().values().cloned().collect(),
    };
    assert_eq!(ledgers.len(), ROWS.len(), "{data}");
    ledgers
        .iter()
        .filter_map(|ledger| {
            let stay = &ledger["stay"];
            let pk: usize = stay["id"]
                .as_str()
                .and_then(|id| id.strip_prefix('S'))
                .and_then(|pk| pk.parse().ok())
                .unwrap_or_else(|| panic!("a ledger with no stay: {ledger}"));
            (flags_of(stay) != expected(ROWS[pk - 1]))
                .then(|| format!("stay {pk}: {stay}, its period {:?}", ROWS[pk - 1]))
        })
        .collect()
}

/// A nested object whose type scopes its rows is read as a level of its own, in a list
/// read, a relay page and a `node(id:)` read: the level computes the flags of the rows it
/// reads.
#[tokio::test]
async fn a_scoped_nested_level_computes_the_flags_of_its_rows() {
    let caller = tenant_t1();
    let selection = format!("id stay {{ id {FLAGS} }}");
    let nodes: Vec<String> = (1..=ROWS.len())
        .map(|pk| {
            let id = fraiseql_core::runtime::relay::encode_node_id("Ledger", &format!("L{pk}"));
            format!("l{pk}: node(id: \"{id}\") {{ ... on Ledger {{ {selection} }} }}")
        })
        .collect();
    let mut wrong = Vec::new();
    for (reader, root, query) in [
        ("a list read", Some("ledgers"), format!("{{ ledgers {{ {selection} }} }}")),
        (
            "a relay page",
            Some("ledgersConnection"),
            format!("{{ ledgersConnection(first: 50) {{ edges {{ node {{ {selection} }} }} }} }}"),
        ),
        ("node(id:)", None, format!("{{ {} }}", nodes.join(" "))),
    ] {
        let Some(response) =
            stable_of("period_scoped_level", &ROWS, scoped_schema, async |executor| {
                executor
                    .execute_with_security(
                        &query,
                        None,
                        &fraiseql_core::security::AdmittedCaller::for_test(caller.clone()),
                    )
                    .await
                    .unwrap_or_else(|e| panic!("{query}: {e}"))
            })
            .await
        else {
            return;
        };
        assert!(response.get("errors").is_none(), "{query}: {response}");
        for stay in wrong_stay_flags(&response["data"], root) {
            wrong.push(format!("{reader}: {stay}"));
        }
    }
    assert!(wrong.is_empty(), "flags not the period's:\n{}", wrong.join("\n"));
}

/// A streamed read, as a REST export makes one, computes each row's flags as the row
/// arrives: they agree with the document read's.
#[tokio::test]
async fn a_streamed_read_computes_the_same_flags() {
    use futures::StreamExt;

    let query =
        format!("{{ bookings {{ id {FLAGS} contract {{ {FLAGS} }} slots {{ {FLAGS} }} }} }}");
    let Some(rows) = stable("period_stream", &ROWS, async |executor| {
        let stream = executor
            .stream_query_direct(matched(executor, &query), None, None)
            .await
            .unwrap_or_else(|e| panic!("{query}: {e}"));
        stream.map(Result::unwrap).collect::<Vec<Value>>().await
    })
    .await
    else {
        return;
    };
    assert_flags(&json!({ "bookings": rows }), "bookings");
}

/// A mutation's function returns its entity whole: its flags are computed when it is
/// served, and agree with the document read's.
#[tokio::test]
async fn a_mutations_entity_carries_the_same_flags() {
    let Some(rows) = stable("period_mutation", &ROWS, async |executor| {
        let mut rows = Vec::new();
        for pk in 1..=ROWS.len() {
            let data = data(
                executor,
                &format!(
                    "mutation {{ touchBooking(pk: {pk}) {{ id {FLAGS} contract {{ {FLAGS} }} \
                     slots {{ {FLAGS} }} }} }}"
                ),
            )
            .await;
            rows.push(data["touchBooking"].clone());
        }
        rows
    })
    .await
    else {
        return;
    };
    assert_flags(&json!({ "bookings": rows }), "bookings");
}

/// A subscriber is served each changed row from its own read of the row whole: the flags
/// agree with the document read's.
#[tokio::test]
async fn a_subscription_event_carries_the_same_flags() {
    use fraiseql_core::runtime::{Change, DeliveredRows, SubscriberReads};

    let document = fraiseql_core::graphql::parse_query(&format!(
        "subscription {{ bookingChanged {{ id {FLAGS} contract {{ {FLAGS} }} \
         slots {{ {FLAGS} }} }} }}"
    ))
    .unwrap();
    let Some(rows) = stable("period_subscription", &ROWS, async |executor| {
        let plan = executor.plan_subscription(&document, None, None).unwrap();
        let mut rows = Vec::new();
        for pk in 1..=ROWS.len() {
            let id = pk.to_string();
            let change = Change {
                event_id:  &id,
                entity_id: &id,
                deleted:   false,
                captured:  false,
            };
            let served = plan
                .serve_change(
                    change,
                    &mut DeliveredRows::default(),
                    &mut SubscriberReads::default(),
                    |_| true,
                )
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("row {pk} is served"));
            assert!(served.errors.is_empty(), "{served:?}");
            rows.push(served.data);
        }
        rows
    })
    .await
    else {
        return;
    };
    assert_flags(&json!({ "bookings": rows }), "bookings");
}

/// A read typed as an interface takes each document whole to type it: its flags are
/// computed after the fetch, and agree with the document read's.
#[tokio::test]
async fn an_abstract_read_computes_the_same_flags() {
    let query = format!(
        "{{ nodes {{ ... on Booking {{ id {FLAGS} contract {{ {FLAGS} }} slots {{ {FLAGS} }} }} \
         }} }}"
    );
    let Some(data) =
        stable("period_abstract", &ROWS, async |executor| data(executor, &query).await).await
    else {
        return;
    };
    assert_flags(&data, "nodes");
}

/// A relay `node` lookup reads its row whole: its flags agree with the document read's.
#[tokio::test]
async fn a_node_lookup_computes_the_same_flags() {
    let Some(rows) = stable("period_node", &ROWS, async |executor| {
        let mut rows = Vec::new();
        for pk in 1..=ROWS.len() {
            let id = fraiseql_core::runtime::relay::encode_node_id("Booking", &pk.to_string());
            let data = data(
                executor,
                &format!(
                    "{{ node(id: \"{id}\") {{ ... on Booking {{ id {FLAGS} \
                     contract {{ {FLAGS} }} slots {{ {FLAGS} }} }} }} }}"
                ),
            )
            .await;
            rows.push(data["node"].clone());
        }
        rows
    })
    .await
    else {
        return;
    };
    assert_flags(&json!({ "bookings": rows }), "bookings");
}

/// Answers every call with the documents it was built with.
struct Documents(Value);

impl fraiseql_core::runtime::QueryFunctionResolver for Documents {
    fn resolve<'a>(
        &'a self,
        _request: fraiseql_core::runtime::QueryFunctionRequest<'a>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = fraiseql_core::error::Result<Value>> + Send + 'a>,
    > {
        let value = self.0.clone();
        Box::pin(async move { Ok(value) })
    }
}

/// A function-backed query answers with documents the function returns, which carry no
/// flag: they are computed when the documents are served, and agree with the document
/// read's.
#[tokio::test]
async fn a_function_backed_query_computes_the_same_flags() {
    let query = format!(
        "{{ bookingsFromFunction {{ id {FLAGS} contract {{ {FLAGS} }} slots {{ {FLAGS} }} }} }}"
    );
    for _ in 0..3 {
        let Some(cell) = cell("period_function", &ROWS).await else {
            return;
        };
        let before = dates(&cell.adapter).await;
        let stored = cell
            .adapter
            .execute_raw_query("SELECT jsonb_agg(data ORDER BY pk) AS rows FROM tv_period_function")
            .await
            .unwrap();
        let config = fraiseql_core::runtime::RuntimeConfig::default()
            .with_query_function_resolver(Arc::new(Documents(stored[0]["rows"].clone())));
        let executor = Executor::with_config(
            cell.executor.whole_schema().clone(),
            Arc::new(
                PostgresAdapter::new(&fraiseql_test_support::try_database_url().unwrap())
                    .await
                    .unwrap(),
            ),
            config,
        );
        let data = data(&executor, &query).await;
        if dates(&cell.adapter).await == before {
            assert_flags(&data, "bookingsFromFunction");
            return;
        }
    }
    panic!("a zone's date moved during each of three runs");
}

/// The ids, in order, of the bookings `filter` selects.
async fn selected(executor: &Executor, filter: &str) -> Vec<usize> {
    let data = data(executor, &format!("{{ bookings(where: {filter}) {{ id }} }}")).await;
    rows_of(&data, "bookings")
        .iter()
        .map(|r| r["id"].as_str().unwrap().parse().unwrap())
        .collect()
}

/// The ids of the rows whose flag `pick` reads `value`, by the semantics.
fn ids_where(pick: fn((bool, bool, bool)) -> bool, nested: bool) -> Vec<usize> {
    (0..ROWS.len())
        .filter(|&i| {
            pick(flags(if nested {
                ROWS[(i + 1) % ROWS.len()]
            } else {
                ROWS[i]
            }))
        })
        .map(|i| i + 1)
        .collect()
}

/// A `where` on a flag selects the rows the flag reads true (or false) on, at the root and
/// through an embedded object.
#[tokio::test]
async fn a_where_on_a_flag_selects_by_each_rows_zone() {
    let Some(got) = stable("period_where", &ROWS, async |executor| {
        let mut got = Vec::new();
        for filter in [
            "{isCurrent: {eq: true}}",
            "{isCurrent: {eq: false}}",
            "{isPast: {eq: true}}",
            "{isFuture: {eq: true}}",
            "{contract: {isCurrent: {eq: true}}}",
        ] {
            got.push(selected(executor, filter).await);
        }
        got
    })
    .await
    else {
        return;
    };
    let want = [
        ids_where(|f| f.0, false),
        ids_where(|f| !f.0, false),
        ids_where(|f| f.1, false),
        ids_where(|f| f.2, false),
        ids_where(|f| f.0, true),
    ];
    assert_eq!(got, want, "isCurrent, not isCurrent, isPast, isFuture, contract isCurrent");
}

/// The suite's schema loads with no database.
#[test]
fn the_document_loads_without_a_database() {
    schema("tv_period_document", "UTC");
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
