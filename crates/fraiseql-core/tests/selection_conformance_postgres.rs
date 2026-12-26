//! Selection-set conformance against **real PostgreSQL**.
//!
//! The unit-level suite (`graphql_selection_conformance.rs`) drives a mock
//! adapter, so for `node(id:)` it can only assert the *projection SQL* the
//! runtime built — the mock ignores the hint and hands back the fixture row
//! whole. That is precisely the gap #827 lived in: the projection and the bytes
//! the client receives are two different claims, and only a real database
//! connects them.
//!
//! This suite asserts the bytes. Each fixture row carries a `secret` field that
//! no query selects, so a projection that degraded to "select the whole `data`
//! column" is visible in the response rather than inferred from a SQL string.
//!
//! # Running
//!
//! ```bash
//! DATABASE_URL=postgres://…  cargo test -p fraiseql-core --test selection_conformance_postgres
//! ```
//!
//! Runs in the Dagger `integration: postgres` leg via its `--test '*'` sweep.
//!
//! **Parallelism:** no test writes to the fixture, so the tests run in parallel, in one
//! process (`cargo test`) or one per test (`cargo nextest`). The first to reach the
//! database provisions it, under an advisory lock; the others find it stamped and read it.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable
#![allow(clippy::print_stderr)] // Reason: skip diagnostic when no backing Postgres

use std::sync::Arc;

use fraiseql_core::{
    cache::{CacheConfig, CachedDatabaseAdapter, QueryResultCache},
    db::{postgres::PostgresAdapter, traits::DatabaseAdapter},
    runtime::{Executor, relay::encode_node_id},
    schema::{
        CompiledSchema, FieldDefinition, FieldDenyPolicy, FieldType, InterfaceDefinition,
        RoleDefinition, SecurityConfig, SessionVariableMapping, SessionVariableSource, SourceKind,
        UnionDefinition,
    },
    security::{FieldAuthorizer, FieldAuthzDecision, FieldAuthzRequest, SecurityContext},
};
use fraiseql_test_utils::schema_builder::{TestQueryBuilder, TestSchemaBuilder, TestTypeBuilder};
use serde_json::{Value, json};

/// Uniquely named so it cannot collide with the fixtures other suites share in
/// the same database.
const VIEW: &str = "v_selection_conformance_user";

const ALICE_UUID: &str = "aaaa0000-0000-0000-0000-000000000001";

/// `pk_user` is both a real column (the keyset cursor the relay SQL orders and
/// filters on) and a `data` key (the runtime reads the emitted cursor out of the
/// JSONB blob).
const FIXTURE: &str = r#"
DROP TABLE IF EXISTS v_selection_conformance_user;
CREATE TABLE v_selection_conformance_user (pk_user bigint, data jsonb);
INSERT INTO v_selection_conformance_user (pk_user, data) VALUES
  (1, '{"id":"aaaa0000-0000-0000-0000-000000000001","name":"Alice","pk_user":1,
     "email":"alice@example.com","secret":"SECRET-VALUE",
     "profile":{"tier":"gold","zone":"eu","address":{"city":"Paris","zip":"75001"}}}'::jsonb),
  (2, '{"id":"bbbb0000-0000-0000-0000-000000000002","name":"Bob","pk_user":2,
     "email":"bob@example.com","secret":"SECRET-VALUE",
     "profile":{"tier":"silver","zone":"us","address":{"city":"Austin","zip":"73301"}}}'::jsonb);
"#;

/// Numbers whose text `serde_json` writes back otherwise: a scale, a width past `u64`, more
/// digits than an `f64` holds, an exponent, `-0`. `jsonb` keeps a number's scale and digits
/// and drops its exponent. `magnitude` is a `Float`, which serves an integer of any width as
/// read; an `Int` holds 32 bits (§ 3.5.1), and [`COUNTER_FIXTURE`] reads that rule.
const MEASURE_VIEW: &str = "v_selection_conformance_measure";
const MEASURE_FIXTURE: &str = r#"
DROP TABLE IF EXISTS v_selection_conformance_measure;
CREATE TABLE v_selection_conformance_measure (data jsonb);
INSERT INTO v_selection_conformance_measure (data) VALUES
  ('{"price":1.50,"score":0.1,"total":100.00,"magnitude":7}'::jsonb),
  ('{"price":12345678901234567890.12,"score":1e3,"total":123456789012345678.99,
     "magnitude":18446744073709551616}'::jsonb),
  ('{"price":100000000000000000000,"score":-0,"total":2.5E-3,"magnitude":-9223372036854775809}'::jsonb),
  ('{"price":19.99,"score":1.5e300,"total":-0.0,"magnitude":1234567890123456789}'::jsonb),
  ('{"price":0.000000000000000000001,"score":0.3333333333333333333333,"total":1.0,
     "magnitude":0}'::jsonb);
DROP TABLE IF EXISTS v_selection_conformance_ledger CASCADE;
CREATE TABLE v_selection_conformance_ledger (pk_ledger bigint, data jsonb);
INSERT INTO v_selection_conformance_ledger (pk_ledger, data) VALUES
  (1, '{"total":1.50,"entry":{"amount":100.00,"memo":"m","splits":[0.10,2.500]},
     "lines":[{"amount":-0.001,"qty":2},{"amount":0,"qty":1}],"rates":[0.10,[2.50],null]}'::jsonb),
  (2, '{"total":12345678901234567890.12,"entry":null,"lines":[],"rates":[]}'::jsonb);
CREATE OR REPLACE FUNCTION fn_selection_conformance_ledger() RETURNS SETOF v_selection_conformance_ledger LANGUAGE sql STABLE AS 'SELECT * FROM v_selection_conformance_ledger';
"#;

/// Every key stored `snake_case` under a `camelCase` field, at the root, in a nested object
/// two levels deep and in a list of objects holding an object, plus keys no query selects.
const PARITY_VIEW: &str = "v_selection_conformance_parity";
const PARITY_FIXTURE: &str = r#"
DROP TABLE IF EXISTS v_selection_conformance_parity;
CREATE TABLE v_selection_conformance_parity (data jsonb);
INSERT INTO v_selection_conformance_parity (data) VALUES
  ('{"id":"c1","display_name":"Ada","unselected":"ROOT",
     "home_address":{"postal_code":"75001","street_line":"1 rue","unselected":"D1",
       "home_region":{"region_name":"IDF","unselected":"D2"}},
     "past_orders":[{"order_total":12,"unselected":"L1",
       "ship_to":{"postal_code":"69001","street_line":"2 rue","unselected":"L2"}}]}'::jsonb),
  ('{"id":"c2","display_name":"Bob","home_address":null,"past_orders":[]}'::jsonb);
"#;

/// Lists of objects: an empty list, a `null` list, a missing one, a `null` element, elements
/// holding keys nobody selects and objects of their own, in an order the rows must keep.
const ROSTER_VIEW: &str = "v_selection_conformance_roster";
const ROSTER_FIXTURE: &str = r#"
DROP TABLE IF EXISTS v_selection_conformance_roster;
CREATE TABLE v_selection_conformance_roster (pk_roster bigint, data jsonb);
INSERT INTO v_selection_conformance_roster (pk_roster, data) VALUES
  (1, '{"name":"r1","members":[{"name":"c","role":"lead","unselected":"E1"},
       {"name":"a","role":null}],"reserves":[{"name":"q","role":"cook"},null],
     "crew":[{"name":"z","role":"cook","home":{"city":"Lyon","zip":"1"},
         "tasks":[{"what":"fry"},{"what":"boil"}]},
       {"name":"y","role":"mate","home":null,"tasks":[]},{"name":"x","role":"cook"}]}'::jsonb),
  (2, '{"name":"r2","members":[],"crew":[{"name":"w","role":"mate","home":{"city":"Nice"}}]}'::jsonb),
  (3, '{"name":"r3","members":null,"crew":[]}'::jsonb),
  (4, '{"name":"r4","crew":[]}'::jsonb);
"#;

/// Decimals at the root, in a nested object, in a list of objects and in a list of lists.
const LEDGER_VIEW: &str = "v_selection_conformance_ledger";
/// A set-returning function over [`LEDGER_VIEW`]'s rows.
const LEDGER_FUNCTION: &str = "fn_selection_conformance_ledger";

/// Values of the union `Party` (`Org | Person`), alone and in a list: one of each member, one
/// whose stored `__typename` names an object type that is not a member, one that names no
/// type, and `null`. Each member holds a `Decimal`, and an `Org` a key no type declares.
const HOLDING_VIEW: &str = "v_selection_conformance_holding";
/// A set-returning function over [`HOLDING_VIEW`]'s rows.
const HOLDING_FUNCTION: &str = "fn_selection_conformance_holding";
const HOLDING_FIXTURE: &str = r#"
DROP TABLE IF EXISTS v_selection_conformance_holding CASCADE;
CREATE TABLE v_selection_conformance_holding (pk_holding bigint, data jsonb);
INSERT INTO v_selection_conformance_holding (pk_holding, data) VALUES
  (1, '{"pk_holding":1,"label":"L",
     "holder":{"__typename":"Bank","balance":98765432109876543.210,"note":"H-NOTE",
       "branch":{"name":"b","code":"BC-1","note":"BR-NOTE"}},"party":{"__typename":"Org","credit":12345678901234567.80,"name":"o",
       "note":"ORG-NOTE"},
     "parties":[{"__typename":"Org","credit":1.10,"name":"o1","note":"ORG-NOTE"},
       {"__typename":"Person","limit":0.10,"credit":2.50,"name":"p1"},null]}'::jsonb),
  (2, '{"pk_holding":2,"label":"L",
     "holder":{"__typename":"Fund","balance":1.50,"manager":"m",
       "branch":{"name":"f","code":"FC-2","note":"BR-NOTE"}},"party":{"__typename":"Person","limit":0.10,"credit":5.50,"name":"p"},
     "parties":[]}'::jsonb),
  (3, '{"pk_holding":3,"label":"L",
     "holder":{"__typename":"Ledger","balance":9.90,"note":"H-NOTE",
       "branch":{"name":"x","code":"XC-3","note":"BR-NOTE"}},"party":{"__typename":"Ledger","credit":9.90,"name":"x"}}'::jsonb),
  (4, '{"pk_holding":4,"label":"L","holder":{"balance":7.70,"note":"H-NOTE",
       "branch":{"name":"n","code":"NC-4","note":"BR-NOTE"}},"party":{"credit":7.70,"name":"n"}}'::jsonb),
  (5, '{"pk_holding":5,"label":"L","holder":null,"party":null}'::jsonb);
CREATE OR REPLACE FUNCTION fn_selection_conformance_holding() RETURNS SETOF v_selection_conformance_holding LANGUAGE sql STABLE AS 'SELECT * FROM v_selection_conformance_holding ORDER BY pk_holding';
"#;

/// Values of the interface `Holder`, implemented by `Bank`, alone and in a list: a
/// `Decimal` with more digits than an `f64` keeps, a `BigInt` past 2^53, a `UUID` and a
/// `LocalDateTime`, each a scalar served as the text the database stored.
const ACCOUNT_VIEW: &str = "v_selection_conformance_account";
/// A set-returning function over [`ACCOUNT_VIEW`]'s rows.
const ACCOUNT_FUNCTION: &str = "fn_selection_conformance_account";
const ACCOUNT_FIXTURE: &str = r#"
DROP TABLE IF EXISTS v_selection_conformance_account CASCADE;
CREATE TABLE v_selection_conformance_account (pk_account bigint, data jsonb);
INSERT INTO v_selection_conformance_account (pk_account, data) VALUES
  (1, '{"pk_account":1,"holder":{"__typename":"Bank","balance":98765432109876543.210,
       "units":9007199254740993,"ref":"0b7e9f5c-1f0a-4c1e-9d3b-2a4f6c8e0d11",
       "since":"2026-11-22T10:15:30.123456","name":"b"},
     "holders":[{"__typename":"Bank","balance":1.50,"units":9007199254740995,
       "ref":"0b7e9f5c-1f0a-4c1e-9d3b-2a4f6c8e0d12","since":"2026-01-02T03:04:05","name":"b1"},
       null]}'::jsonb),
  (2, '{"pk_account":2,"holder":null,"holders":[]}'::jsonb);
CREATE OR REPLACE FUNCTION fn_selection_conformance_account() RETURNS SETOF v_selection_conformance_account LANGUAGE sql STABLE AS 'SELECT * FROM v_selection_conformance_account ORDER BY pk_account';
"#;

/// `Int` fields (§ 3.5.1): `n` holds integers in range, `wide` one past it, `whole` a whole
/// decimal, `frac` a fractional one; `inner.m`, a non-null `Int`, one past the range in the
/// first row; `big` is a `Float` holding the same digits as `wide`.
/// § 3.5 result coercion of a stored value of each JSON kind, at each of the five built-in
/// scalars the raw path splices. Each case is one row whose `data` holds the stored value
/// under all five keys; beside it, what each scalar serves, or `None` for a field error. A
/// coercion is made only when it serves exactly the stored information: a numeric string
/// in its canonical form, an integer's or a boolean's text, the text `true` or `false`. An
/// `ID` is a string (§ 3.5.5): a string as stored, an integer as its decimal text.
/// A stored text that must never reach an error is `s3cr3t`.
const KIND_VIEW: &str = "v_selection_conformance_kind";
type KindCase = (&'static str, [Option<&'static str>; 5]);
const KIND_CASES: &[KindCase] = &[
    // stored                 Int            Float             String               Boolean   ID
    (
        r#""42""#,
        [
            Some("42"),
            Some("42"),
            Some(r#""42""#),
            None,
            Some(r#""42""#),
        ],
    ),
    (
        r#""-7""#,
        [
            Some("-7"),
            Some("-7"),
            Some(r#""-7""#),
            None,
            Some(r#""-7""#),
        ],
    ),
    (r#""0""#, [Some("0"), Some("0"), Some(r#""0""#), None, Some(r#""0""#)]),
    (r#""-0""#, [None, Some("-0.0"), Some(r#""-0""#), None, Some(r#""-0""#)]),
    (r#""042""#, [None, None, Some(r#""042""#), None, Some(r#""042""#)]),
    (r#""+42""#, [None, None, Some(r#""+42""#), None, Some(r#""+42""#)]),
    (r#"" 42""#, [None, None, Some(r#"" 42""#), None, Some(r#"" 42""#)]),
    (
        r#""4.2e1""#,
        [
            None,
            Some("42.0"),
            Some(r#""4.2e1""#),
            None,
            Some(r#""4.2e1""#),
        ],
    ),
    (
        r#""42.0""#,
        [
            None,
            Some("42.0"),
            Some(r#""42.0""#),
            None,
            Some(r#""42.0""#),
        ],
    ),
    (
        r#""3000000000""#,
        [
            None,
            Some("3000000000"),
            Some(r#""3000000000""#),
            None,
            Some(r#""3000000000""#),
        ],
    ),
    (r#""1.5""#, [None, Some("1.5"), Some(r#""1.5""#), None, Some(r#""1.5""#)]),
    (r#""1e400""#, [None, None, Some(r#""1e400""#), None, Some(r#""1e400""#)]),
    (r#""NaN""#, [None, None, Some(r#""NaN""#), None, Some(r#""NaN""#)]),
    (r#""s3cr3t""#, [None, None, Some(r#""s3cr3t""#), None, Some(r#""s3cr3t""#)]),
    (r#""""#, [None, None, Some(r#""""#), None, Some(r#""""#)]),
    (
        r#""true""#,
        [
            None,
            None,
            Some(r#""true""#),
            Some("true"),
            Some(r#""true""#),
        ],
    ),
    (
        r#""false""#,
        [
            None,
            None,
            Some(r#""false""#),
            Some("false"),
            Some(r#""false""#),
        ],
    ),
    (r#""TRUE""#, [None, None, Some(r#""TRUE""#), None, Some(r#""TRUE""#)]),
    (
        "42",
        [
            Some("42"),
            Some("42"),
            Some(r#""42""#),
            None,
            Some(r#""42""#),
        ],
    ),
    ("0", [Some("0"), Some("0"), Some(r#""0""#), None, Some(r#""0""#)]),
    ("1", [Some("1"), Some("1"), Some(r#""1""#), None, Some(r#""1""#)]),
    (
        "3000000000",
        [
            None,
            Some("3000000000"),
            Some(r#""3000000000""#),
            None,
            Some(r#""3000000000""#),
        ],
    ),
    ("1.5", [None, Some("1.5"), None, None, None]),
    ("1.50", [None, Some("1.5"), None, None, None]),
    ("3.0", [Some("3"), Some("3.0"), None, None, None]),
    ("true", [None, None, Some(r#""true""#), Some("true"), None]),
    ("false", [None, None, Some(r#""false""#), Some("false"), None]),
    (r#"{"s3cr3t": 1}"#, [None, None, None, None, None]),
    (r#"["s3cr3t"]"#, [None, None, None, None, None]),
    (
        "null",
        [
            Some("null"),
            Some("null"),
            Some("null"),
            Some("null"),
            Some("null"),
        ],
    ),
];
const KIND_FIELDS: [&str; 5] = ["int", "float", "string", "boolean", "id"];
/// The same four fields, each holding its own kind: read raw, as stored.
const KIND_CLEAN_VIEW: &str = "v_selection_conformance_kind_clean";

const COUNTER_VIEW: &str = "v_selection_conformance_counter";
const COUNTER_FIXTURE: &str = r#"
DROP TABLE IF EXISTS v_selection_conformance_counter;
CREATE TABLE v_selection_conformance_counter (pk_counter bigint, data jsonb);
INSERT INTO v_selection_conformance_counter (pk_counter, data) VALUES
  (1, '{"n":7,"wide":3000000000,"whole":3.0,"frac":2.5,"big":3000000000,
     "inner":{"m":4294967296,"tag":"a"}}'::jsonb),
  (2, '{"n":-2147483648,"wide":2147483647,"whole":-4.00,"frac":1,"big":1.5,
     "inner":{"m":5,"tag":"b"}}'::jsonb);
"#;

/// Temporal fields written from the column type each scalar is written from (`timestamptz`,
/// `timestamp`, `date`, `time`), so each holds a value in its scalar's format, as the
/// database writes it: `jsonb_build_object` writes each through `to_jsonb`.
const CLOCK_VIEW: &str = "v_selection_conformance_clock";
const CLOCK_FIXTURE: &str = r"
DROP TABLE IF EXISTS v_selection_conformance_clock;
CREATE TABLE v_selection_conformance_clock (pk_clock bigint, data jsonb);
INSERT INTO v_selection_conformance_clock (pk_clock, data)
SELECT n, jsonb_build_object(
    'case', 'clean',
    'at', timestamptz '2026-07-01 12:00:00.5+02' + n * interval '1 day',
    'local', timestamp '2026-07-01 12:00:00' + n * interval '1 hour',
    'day', date '2026-07-01' + n::int,
    'clock', time '09:30:00.25' + n * interval '1 minute',
    'opens', time '08:00:00',
    'inner', jsonb_build_object('at', timestamptz '1999-12-31 23:59:59+00'))
FROM generate_series(1, 2) AS n;
";

/// [`CLOCK_VIEW`]'s first document with one value replaced, one case per row: a value outside
/// its scalar's format, at each scalar and below an object, a value of another kind, and a
/// `null` under the non-null `opens`. Beside each, the field its error is at. A `clean` row
/// changes nothing.
const CLOCK_DRIFT_VIEW: &str = "v_selection_conformance_clock_drift";
const CLOCK_DRIFTS: &[(&str, &str, &[&str])] = &[
    ("clean", "{}", &[]),
    ("offsetless", r#"{"at": "2026-07-01T12:00:00"}"#, &["at"]),
    ("seconds_offset", r#"{"at": "1890-01-01T00:00:00+00:09:21"}"#, &["at"]),
    ("zoned_local", r#"{"local": "2026-07-01T12:00:00Z"}"#, &["local"]),
    ("no_such_day", r#"{"day": "2026-02-30"}"#, &["day"]),
    ("number_day", r#"{"day": 7}"#, &["day"]),
    ("object_clock", r#"{"clock": {"t": 1}}"#, &["clock"]),
    ("hour_24", r#"{"clock": "24:00:00"}"#, &["clock"]),
    ("nested", r#"{"inner": {"at": "2026-07-01T12:00:00"}}"#, &["inner", "at"]),
    ("no_opens", r#"{"opens": null}"#, &["opens"]),
];

/// A document of 120 keys, past the 50 pairs one `jsonb_build_object` call could carry (#1544).
const WIDE_VIEW: &str = "v_selection_conformance_wide";
const WIDE_FIELDS: usize = 120;

/// The `i`-th wide field: letters only (`kaa`, `kab`, …), so its stored key is its own name.
fn wide_field(i: usize) -> String {
    let letter = |n: usize| char::from(b'a' + u8::try_from(n % 26).unwrap());
    format!("k{}{}", letter(i / 26), letter(i))
}

fn schema() -> CompiledSchema {
    let user_type = TestTypeBuilder::new("User", VIEW)
        .relay_node()
        .with_implements(&["Node"])
        .with_simple_field("id", FieldType::Uuid)
        .with_simple_field("name", FieldType::String)
        .with_simple_field("email", FieldType::String)
        .with_simple_field("secret", FieldType::String)
        // A nested single object, so `__typename` inside one has somewhere to land (#912).
        .with_simple_field("profile", FieldType::Object("Profile".to_string()))
        // An abstract position: its `__typename` is the concrete type of each value.
        .with_nullable_field("partner", FieldType::Interface("Node".to_string()))
        .build();

    let profile_type = TestTypeBuilder::new("Profile", "v_selection_conformance_profile")
        .with_simple_field("tier", FieldType::String)
        .with_simple_field("zone", FieldType::String)
        .with_simple_field("address", FieldType::Object("Address".to_string()))
        .build();
    let address_type = TestTypeBuilder::new("Address", "v_selection_conformance_address")
        .with_simple_field("city", FieldType::String)
        .with_simple_field("zip", FieldType::String)
        .build();
    let mut wide_type = TestTypeBuilder::new("Wide", WIDE_VIEW);
    for i in 0..WIDE_FIELDS {
        wide_type = wide_type.with_simple_field(&wide_field(i), FieldType::Int);
    }
    let counter_type = TestTypeBuilder::new("Counter", COUNTER_VIEW)
        .with_nullable_field("n", FieldType::Int)
        .with_nullable_field("wide", FieldType::Int)
        .with_nullable_field("whole", FieldType::Int)
        .with_nullable_field("frac", FieldType::Int)
        .with_nullable_field("big", FieldType::Float)
        .with_nullable_field("inner", FieldType::Object("CounterInner".to_string()))
        .build();
    let clock_type = |name: &str, view: &str| {
        TestTypeBuilder::new(name, view)
            .with_nullable_field("case", FieldType::String)
            .with_nullable_field("at", FieldType::DateTime)
            .with_nullable_field("local", FieldType::LocalDateTime)
            .with_nullable_field("day", FieldType::Date)
            .with_nullable_field("clock", FieldType::Time)
            .with_simple_field("opens", FieldType::Time)
            .with_nullable_field("inner", FieldType::Object("ClockInner".to_string()))
            .build()
    };
    let clock_inner_type =
        TestTypeBuilder::new("ClockInner", "v_selection_conformance_clock_inner")
            .with_nullable_field("at", FieldType::DateTime)
            .build();
    let clocks_query = TestQueryBuilder::new("clocks", "Clock")
        .returns_list(true)
        .with_sql_source(CLOCK_VIEW)
        .build();
    let mut drifts_query = TestQueryBuilder::new("drifts", "ClockDrift")
        .returns_list(true)
        .with_sql_source(CLOCK_DRIFT_VIEW)
        .build();
    drifts_query.auto_params.has_where = true;
    let counter_inner_type =
        TestTypeBuilder::new("CounterInner", "v_selection_conformance_counter_inner")
            .with_simple_field("m", FieldType::Int)
            .with_nullable_field("tag", FieldType::String)
            .build();
    let measure_type = TestTypeBuilder::new("Measure", MEASURE_VIEW)
        .with_simple_field("price", FieldType::Decimal)
        .with_simple_field("score", FieldType::Float)
        .with_simple_field("total", FieldType::Decimal)
        .with_simple_field("magnitude", FieldType::Float)
        .build();
    let entry_type = TestTypeBuilder::new("Entry", "v_selection_conformance_entry")
        .with_simple_field("amount", FieldType::Decimal)
        .with_simple_field("memo", FieldType::String)
        .with_simple_field("qty", FieldType::Int)
        .with_simple_field(
            "splits",
            FieldType::List {
                item:           Box::new(FieldType::Decimal),
                nullable_items: true,
            },
        )
        .build();
    let ledger_type = TestTypeBuilder::new("Ledger", LEDGER_VIEW)
        .with_simple_field("total", FieldType::Decimal)
        .with_nullable_field("entry", FieldType::Object("Entry".to_string()))
        .with_simple_field(
            "lines",
            FieldType::List {
                item:           Box::new(FieldType::Object("Entry".to_string())),
                nullable_items: false,
            },
        )
        .with_simple_field(
            "rates",
            FieldType::List {
                item:           Box::new(FieldType::List {
                    item:           Box::new(FieldType::Decimal),
                    nullable_items: true,
                }),
                nullable_items: true,
            },
        )
        .build();
    // `Holding.party` is of the union `Party`: an `Org` or a `Person`, each holding a
    // `Decimal`, and each a `credit` (a `Person`'s is another field of the same name).
    let holding_type = TestTypeBuilder::new("Holding", HOLDING_VIEW)
        .with_nullable_field("label", FieldType::String)
        .with_nullable_field("party", FieldType::Union("Party".to_string()))
        .with_nullable_field("holder", FieldType::Interface("Holder".to_string()))
        .with_nullable_field(
            "parties",
            FieldType::List {
                item:           Box::new(FieldType::Union("Party".to_string())),
                nullable_items: true,
            },
        )
        .build();
    let org_type = TestTypeBuilder::new("Org", "v_selection_conformance_org")
        .with_simple_field("credit", FieldType::Decimal)
        .with_simple_field("name", FieldType::String)
        .build();
    let person_type = TestTypeBuilder::new("Person", "v_selection_conformance_person")
        .with_simple_field("limit", FieldType::Decimal)
        .with_simple_field("credit", FieldType::Decimal)
        .with_simple_field("name", FieldType::String)
        .build();
    let fund_type = TestTypeBuilder::new("Fund", "v_selection_conformance_fund")
        .with_implements(&["Holder"])
        .with_simple_field("balance", FieldType::Decimal)
        .with_nullable_field("branch", FieldType::Object("Branch".to_string()))
        .with_simple_field("manager", FieldType::String)
        .build();
    let branch_type = TestTypeBuilder::new("Branch", "v_selection_conformance_branch")
        .with_simple_field("name", FieldType::String)
        .with_nullable_field("code", FieldType::String)
        .build();
    let holdings_query = TestQueryBuilder::new("holdings", "Holding")
        .returns_list(true)
        .with_sql_source(HOLDING_VIEW)
        .build();
    let mut holding_rows_query = TestQueryBuilder::new("holdingRows", "Holding")
        .returns_list(true)
        .with_sql_source(HOLDING_FUNCTION)
        .build();
    holding_rows_query.sql_source_kind = SourceKind::Function;
    let holdings_connection_query = TestQueryBuilder::new("holdingsConnection", "Holding")
        .returns_list(true)
        .with_sql_source(HOLDING_VIEW)
        .relay_cursor_column("pk_holding")
        .build();
    // `Account.holder` is of the interface `Holder`, which `Bank` and `Fund` implement.
    let account_type = TestTypeBuilder::new("Account", ACCOUNT_VIEW)
        .with_nullable_field("holder", FieldType::Interface("Holder".to_string()))
        .with_nullable_field(
            "holders",
            FieldType::List {
                item:           Box::new(FieldType::Interface("Holder".to_string())),
                nullable_items: true,
            },
        )
        .build();
    let mut bank_type = TestTypeBuilder::new("Bank", "v_selection_conformance_bank")
        .with_simple_field("balance", FieldType::Decimal)
        .with_simple_field("units", FieldType::BigInt)
        .with_simple_field("ref", FieldType::Uuid)
        .with_simple_field("since", FieldType::LocalDateTime)
        .with_simple_field("name", FieldType::String)
        .with_nullable_field("branch", FieldType::Object("Branch".to_string()))
        .build();
    bank_type.implements.push("Holder".to_string());
    let accounts_query = TestQueryBuilder::new("accounts", "Account")
        .returns_list(true)
        .with_sql_source(ACCOUNT_VIEW)
        .build();
    let mut account_rows_query = TestQueryBuilder::new("accountRows", "Account")
        .returns_list(true)
        .with_sql_source(ACCOUNT_FUNCTION)
        .build();
    account_rows_query.sql_source_kind = SourceKind::Function;
    let region_type = TestTypeBuilder::new("ParityRegion", "v_selection_conformance_region")
        .with_simple_field("regionName", FieldType::String)
        .build();
    let parity_address_type = TestTypeBuilder::new("ParityAddress", "v_selection_conformance_pa")
        .with_simple_field("postalCode", FieldType::String)
        .with_simple_field("streetLine", FieldType::String)
        .with_nullable_field("homeRegion", FieldType::Object("ParityRegion".to_string()))
        .build();
    let order_type = TestTypeBuilder::new("ParityOrder", "v_selection_conformance_order")
        .with_simple_field("orderTotal", FieldType::Int)
        .with_nullable_field("shipTo", FieldType::Object("ParityAddress".to_string()))
        .build();
    let customer_type = TestTypeBuilder::new("ParityCustomer", PARITY_VIEW)
        .with_simple_field("id", FieldType::String)
        .with_simple_field("displayName", FieldType::String)
        .with_nullable_field("homeAddress", FieldType::Object("ParityAddress".to_string()))
        .with_simple_field(
            "pastOrders",
            FieldType::List {
                item:           Box::new(FieldType::Object("ParityOrder".to_string())),
                nullable_items: false,
            },
        )
        .build();
    let home_type = TestTypeBuilder::new("RosterHome", "v_selection_conformance_home")
        .with_simple_field("city", FieldType::String)
        .build();
    let task_type = TestTypeBuilder::new("RosterTask", "v_selection_conformance_task")
        .with_simple_field("what", FieldType::String)
        .build();
    let member_type = TestTypeBuilder::new("Member", "v_selection_conformance_member")
        .with_simple_field("name", FieldType::String)
        .with_nullable_field("role", FieldType::String)
        .with_nullable_field("home", FieldType::Object("RosterHome".to_string()))
        .with_nullable_field(
            "tasks",
            FieldType::List {
                item:           Box::new(FieldType::Object("RosterTask".to_string())),
                nullable_items: false,
            },
        )
        .build();
    let roster_type = TestTypeBuilder::new("Roster", ROSTER_VIEW)
        .with_simple_field("name", FieldType::String)
        .with_nullable_field(
            "members",
            FieldType::List {
                item:           Box::new(FieldType::Object("Member".to_string())),
                nullable_items: true,
            },
        )
        .with_simple_field(
            "crew",
            FieldType::List {
                item:           Box::new(FieldType::Object("Member".to_string())),
                nullable_items: false,
            },
        )
        .with_nullable_field(
            "reserves",
            FieldType::List {
                item:           Box::new(FieldType::Object("Member".to_string())),
                nullable_items: true,
            },
        )
        .build();
    let rosters_query = TestQueryBuilder::new("rosters", "Roster")
        .returns_list(true)
        .with_sql_source(ROSTER_VIEW)
        .build();
    let customers_query = TestQueryBuilder::new("customers", "ParityCustomer")
        .returns_list(true)
        .with_sql_source(PARITY_VIEW)
        .build();
    // The same view read with its entry's amount as a `Float`.
    let entry_estimate_type =
        TestTypeBuilder::new("EntryEstimate", "v_selection_conformance_entry")
            .with_simple_field("amount", FieldType::Float)
            .build();
    let ledger_estimate_type = TestTypeBuilder::new("LedgerEstimate", LEDGER_VIEW)
        .with_nullable_field("entry", FieldType::Object("EntryEstimate".to_string()))
        .build();
    let ledger_estimates_query = TestQueryBuilder::new("ledgerEstimates", "LedgerEstimate")
        .returns_list(true)
        .with_sql_source(LEDGER_VIEW)
        .build();
    let ledgers_query = TestQueryBuilder::new("ledgers", "Ledger")
        .returns_list(true)
        .with_sql_source(LEDGER_VIEW)
        .build();
    // The same rows read from a set-returning function.
    let mut ledger_rows_query = TestQueryBuilder::new("ledgerRows", "Ledger")
        .returns_list(true)
        .with_sql_source(LEDGER_FUNCTION)
        .build();
    ledger_rows_query.sql_source_kind = SourceKind::Function;
    let kind_type = |name: &str, view: &str| {
        TestTypeBuilder::new(name, view)
            .with_nullable_field("int", FieldType::Int)
            .with_nullable_field("float", FieldType::Float)
            .with_nullable_field("string", FieldType::String)
            .with_nullable_field("boolean", FieldType::Boolean)
            .with_nullable_field("id", FieldType::Id)
            .build()
    };
    let kinds_query = TestQueryBuilder::new("kinds", "Kind")
        .returns_list(true)
        .with_sql_source(KIND_VIEW)
        .build();
    let mut clean_kinds_query = TestQueryBuilder::new("cleanKinds", "CleanKind")
        .returns_list(true)
        .with_sql_source(KIND_CLEAN_VIEW)
        .build();
    clean_kinds_query.auto_params.has_where = true;
    clean_kinds_query.auto_params.has_order_by = true;
    // The same rows behind a Relay connection, whose page reads the stored document.
    let kinds_connection_query = TestQueryBuilder::new("kindsConnection", "Kind")
        .returns_list(true)
        .with_sql_source(KIND_VIEW)
        .relay_cursor_column("pk_kind")
        .build();
    let counters_query = TestQueryBuilder::new("counters", "Counter")
        .returns_list(true)
        .with_sql_source(COUNTER_VIEW)
        .build();
    let measures_query = TestQueryBuilder::new("measures", "Measure")
        .returns_list(true)
        .with_sql_source(MEASURE_VIEW)
        .build();
    let wides_query = TestQueryBuilder::new("wides", "Wide")
        .returns_list(true)
        .with_sql_source(WIDE_VIEW)
        .build();

    let users_query = TestQueryBuilder::new("users", "User")
        .returns_list(true)
        .with_sql_source(VIEW)
        .build();
    // One user, picked by a filter: a single root.
    let mut user_query = TestQueryBuilder::new("user", "User")
        .returns_list(false)
        .with_sql_source(VIEW)
        .build();
    user_query.auto_params.has_where = true;

    // The same rows behind a Relay connection, so the relay runner's arguments
    // can be asserted in rows against a real database (#904).
    let mut connection_query = TestQueryBuilder::new("usersConnection", "User")
        .returns_list(true)
        .with_sql_source(VIEW)
        .relay_cursor_column("pk_user")
        .build();
    connection_query.auto_params.has_where = true;
    connection_query.auto_params.has_order_by = true;

    let mut schema = TestSchemaBuilder::new()
        .with_type(user_type)
        .with_type(profile_type)
        .with_type(address_type)
        .with_type(wide_type.build())
        .with_type(measure_type)
        .with_type(counter_type)
        .with_type(counter_inner_type)
        .with_type(entry_type)
        .with_type(ledger_type)
        .with_query(ledgers_query)
        .with_query(ledger_rows_query)
        .with_type(holding_type)
        .with_type(org_type)
        .with_type(person_type)
        .with_type(bank_type)
        .with_type(fund_type)
        .with_type(branch_type)
        .with_query(holdings_query)
        .with_query(holding_rows_query)
        .with_query(holdings_connection_query)
        .with_type(account_type)
        .with_query(accounts_query)
        .with_query(account_rows_query)
        .with_type(entry_estimate_type)
        .with_type(region_type)
        .with_type(parity_address_type)
        .with_type(order_type)
        .with_type(customer_type)
        .with_query(customers_query)
        .with_type(home_type)
        .with_type(task_type)
        .with_type(member_type)
        .with_type(roster_type)
        .with_query(rosters_query)
        .with_type(ledger_estimate_type)
        .with_query(ledger_estimates_query)
        .with_query(users_query)
        .with_query(user_query)
        .with_query(measures_query)
        .with_query(counters_query)
        .with_type(clock_type("Clock", CLOCK_VIEW))
        .with_type(clock_type("ClockDrift", CLOCK_DRIFT_VIEW))
        .with_type(clock_inner_type)
        .with_query(clocks_query)
        .with_query(drifts_query)
        .with_type(kind_type("Kind", KIND_VIEW))
        .with_type(kind_type("CleanKind", KIND_CLEAN_VIEW))
        .with_query(kinds_query)
        .with_query(clean_kinds_query)
        .with_query(kinds_connection_query)
        .with_query(wides_query)
        .with_query(connection_query)
        .build();
    schema.interfaces.push(
        InterfaceDefinition::new("Node").with_field(FieldDefinition::new("id", FieldType::Id)),
    );
    // `CleanKind` is a Node type, as `relay = true` compiles one, so `node(id:)` can name it.
    for ty in schema.types.iter_mut().filter(|t| t.name == "CleanKind") {
        ty.relay = true;
        ty.implements.push("Node".to_string());
    }
    schema.interfaces.push(
        InterfaceDefinition::new("Holder")
            .with_field(FieldDefinition::new("balance", FieldType::Decimal))
            .with_field(FieldDefinition::new("units", FieldType::BigInt))
            .with_field(FieldDefinition::new("ref", FieldType::Uuid))
            .with_field(FieldDefinition::new("since", FieldType::LocalDateTime))
            .with_field(FieldDefinition::new("name", FieldType::String))
            .with_field(FieldDefinition::nullable(
                "branch",
                FieldType::Object("Branch".to_string()),
            )),
    );
    let mut party = UnionDefinition::new("Party");
    party.member_types = vec!["Org".to_string(), "Person".to_string()];
    schema.unions.push(party);
    // The relay types `fraiseql compile` injects for `Kind` (`converter/relay.rs`), so its
    // connection's nodes are completed as a compiled schema's are.
    schema.types.extend([
        TestTypeBuilder::new("KindEdge", "")
            .with_field(FieldDefinition::new("cursor", FieldType::String))
            .with_field(FieldDefinition::nullable("node", FieldType::Object("Kind".into())))
            .build(),
        TestTypeBuilder::new("KindConnection", "")
            .with_field(FieldDefinition::new(
                "edges",
                FieldType::list(FieldType::Object("KindEdge".into())),
            ))
            .with_field(FieldDefinition::new("pageInfo", FieldType::Object("PageInfo".into())))
            .build(),
        TestTypeBuilder::new("PageInfo", "")
            .with_field(FieldDefinition::new("hasNextPage", FieldType::Boolean))
            .with_field(FieldDefinition::new("hasPreviousPage", FieldType::Boolean))
            .with_field(FieldDefinition::nullable("startCursor", FieldType::String))
            .with_field(FieldDefinition::nullable("endCursor", FieldType::String))
            .build(),
    ]);
    schema.build_indexes();
    schema
}

async fn executor() -> Option<Executor> {
    executor_for(schema()).await
}

/// The fixture, provisioned once per process: every test reads it, and none writes to it.
/// Provisioning it per test raced, each test dropping and re-creating the tables the
/// others were reading.
static PROVISIONED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

/// Where the fixture's provisioning is stamped with the digest of its statements.
const STAMP: &str = "selection_conformance_fixture_stamp";

/// [`executor`] over `schema`, reading the one fixture.
async fn executor_for(schema: CompiledSchema) -> Option<Executor> {
    let pg = fraiseql_test_support::postgres().await?;
    PROVISIONED.get_or_init(|| provision(pg.url())).await;
    let adapter = PostgresAdapter::new(pg.url()).await.expect("connect to the bound PostgreSQL");
    Some(Executor::new_with_relay(schema, Arc::new(adapter)))
}

/// Provisions the fixture unless the database holds it already, stamped with the digest of
/// these very statements. One transaction under an advisory lock, so of the processes
/// starting at once the first provisions and the others wait, then find the stamp: no
/// table is dropped while a test reads it.
async fn provision(url: &str) {
    use std::hash::{DefaultHasher, Hash as _, Hasher as _};

    let statements = fixture_statements();
    let mut hasher = DefaultHasher::new();
    statements.hash(&mut hasher);
    let digest = format!("{:016x}", hasher.finish());

    let (mut client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
        .await
        .expect("connect to provision");
    let connection = tokio::spawn(connection);
    let transaction = client.transaction().await.expect("begin provisioning");
    transaction
        .batch_execute(&format!(
            "SELECT pg_advisory_xact_lock(hashtext('{STAMP}'));
             CREATE TABLE IF NOT EXISTS {STAMP} (digest text NOT NULL)"
        ))
        .await
        .expect("lock the conformance fixture");
    let stamped = transaction
        .query_opt(&format!("SELECT 1 FROM {STAMP} WHERE digest = $1"), &[&digest])
        .await
        .expect("read the fixture's stamp")
        .is_some();
    if !stamped {
        for stmt in &statements {
            transaction
                .batch_execute(stmt)
                .await
                .unwrap_or_else(|e| panic!("provision the conformance fixture: {e}\n{stmt}"));
        }
        transaction
            .execute(&format!("DELETE FROM {STAMP}"), &[])
            .await
            .expect("clear the fixture's stamp");
        transaction
            .execute(&format!("INSERT INTO {STAMP} (digest) VALUES ($1)"), &[&digest])
            .await
            .expect("stamp the fixture");
    }
    transaction.commit().await.expect("commit the conformance fixture");
    drop(client);
    connection.await.expect("join the provisioning connection").ok();
}

/// Every statement that creates the tables the suite reads, replacing any a previous run
/// left.
fn fixture_statements() -> Vec<String> {
    let mut statements = Vec::new();
    for stmt in FIXTURE
        .split(";\n")
        .chain(MEASURE_FIXTURE.split(";\n"))
        .chain(PARITY_FIXTURE.split(";\n"))
        .chain(ROSTER_FIXTURE.split(";\n"))
        .chain(HOLDING_FIXTURE.split(";\n"))
        .chain(ACCOUNT_FIXTURE.split(";\n"))
        .chain(COUNTER_FIXTURE.split(";\n"))
        .chain(CLOCK_FIXTURE.split(";\n"))
    {
        if stmt.trim().is_empty() {
            continue;
        }
        statements.push(stmt.to_string());
    }
    let kind_rows = KIND_CASES
        .iter()
        .enumerate()
        .map(|(i, (stored, _))| {
            let value = stored.replace('\'', "''");
            let document = KIND_FIELDS
                .iter()
                .map(|f| format!(r#""{f}": {value}"#))
                .collect::<Vec<_>>()
                .join(", ");
            format!(r#"({i}, '{{"pk_kind": {i}, {document}}}'::jsonb)"#)
        })
        .collect::<Vec<_>>()
        .join(", ");
    for stmt in [
        format!("DROP TABLE IF EXISTS {KIND_VIEW}"),
        format!("CREATE TABLE {KIND_VIEW} (pk_kind bigint, data jsonb)"),
        format!("INSERT INTO {KIND_VIEW} (pk_kind, data) VALUES {kind_rows}"),
        format!("DROP TABLE IF EXISTS {KIND_CLEAN_VIEW}"),
        format!("CREATE TABLE {KIND_CLEAN_VIEW} (pk_kind bigint, data jsonb)"),
        format!(
            r#"INSERT INTO {KIND_CLEAN_VIEW} (pk_kind, data) VALUES
               (1, '{{"id": 1, "int": 7, "float": 1.50, "string": "x", "boolean": true}}'::jsonb),
               (2, '{{"id": 2, "int": -2147483648, "float": 2, "string": "", "boolean": false}}'::jsonb)"#
        ),
    ] {
        statements.push(stmt);
    }
    let drift_rows = CLOCK_DRIFTS
        .iter()
        .map(|(case, patch, _)| {
            format!(r#"('{{"case": "{case}"}}'::jsonb || '{}'::jsonb)"#, patch.replace('\'', "''"))
        })
        .collect::<Vec<_>>()
        .join(", ");
    for stmt in [
        format!("DROP TABLE IF EXISTS {CLOCK_DRIFT_VIEW}"),
        format!("CREATE TABLE {CLOCK_DRIFT_VIEW} (pk_clock bigint, data jsonb)"),
        format!(
            "INSERT INTO {CLOCK_DRIFT_VIEW} (pk_clock, data) \
             SELECT row_number() OVER (), clean.data || drift.patch \
             FROM (SELECT data FROM {CLOCK_VIEW} WHERE pk_clock = 1) AS clean, \
             (VALUES {drift_rows}) AS drift (patch)"
        ),
    ] {
        statements.push(stmt);
    }
    let wide_document = (0..WIDE_FIELDS)
        .map(|i| format!("'{}', {i}", wide_field(i)))
        .collect::<Vec<_>>();
    let wide_document = wide_document
        .chunks(50)
        .map(|chunk| format!("jsonb_build_object({})", chunk.join(", ")))
        .collect::<Vec<_>>()
        .join(" || ");
    for stmt in [
        format!("DROP TABLE IF EXISTS {WIDE_VIEW}"),
        format!("CREATE TABLE {WIDE_VIEW} (data jsonb)"),
        format!("INSERT INTO {WIDE_VIEW} (data) SELECT {wide_document}"),
    ] {
        statements.push(stmt);
    }
    statements
}

/// Response keys of `data.node`, in response order.
fn node_keys(response: &Value) -> Vec<String> {
    response["data"]["node"]
        .as_object()
        .unwrap_or_else(|| panic!("expected an object at data.node, got: {response}"))
        .keys()
        .cloned()
        .collect()
}

/// Response keys of the first `users` row, in response order.
fn user_keys(response: &Value) -> Vec<String> {
    response["data"]["users"][0]
        .as_object()
        .unwrap_or_else(|| panic!("expected an object at data.users[0], got: {response}"))
        .keys()
        .cloned()
        .collect()
}

/// `name` of every node in a relay connection, in page order.
fn edge_names(response: &Value) -> Vec<String> {
    response["data"]["usersConnection"]["edges"]
        .as_array()
        .unwrap_or_else(|| panic!("expected edges at data.usersConnection, got: {response}"))
        .iter()
        .map(|e| {
            e["node"]["name"]
                .as_str()
                .unwrap_or_else(|| panic!("edge node has no name: {response}"))
                .to_string()
        })
        .collect()
}

/// One case: a document, and exactly the response keys it must produce.
struct Case {
    name:   &'static str,
    query:  &'static str,
    expect: &'static [&'static str],
}

/// `node(id:)` — the entry point that expanded no spreads and evaluated no
/// directives (#827).
const NODE_MATRIX: &[Case] = &[
    Case {
        name:   "node with a named spread",
        query:  "fragment F on User { name email } query { node(id: \"@ID@\") { id ...F } }",
        expect: &["id", "name", "email"],
    },
    Case {
        name:   "node with a spread-only selection",
        query:  "fragment F on User { name } query { node(id: \"@ID@\") { ...F } }",
        expect: &["name"],
    },
    Case {
        name:   "node with a skipped spread",
        query:  "fragment F on User { email } query { node(id: \"@ID@\") { id ...F @skip(if: \
                 true) } }",
        expect: &["id"],
    },
    Case {
        name:   "node with an included spread",
        query:  "fragment F on User { email } query { node(id: \"@ID@\") { id ...F @include(if: \
                 true) } }",
        expect: &["id", "email"],
    },
    Case {
        name:   "node with a skipped field",
        query:  "{ node(id: \"@ID@\") { id ... on User { name @skip(if: true) } } }",
        expect: &["id"],
    },
    Case {
        name:   "node with an inline fragment",
        query:  "{ node(id: \"@ID@\") { id ... on User { email } } }",
        expect: &["id", "email"],
    },
    Case {
        name:   "node with a skipped inline fragment",
        query:  "{ node(id: \"@ID@\") { id ... on User @skip(if: true) { email } } }",
        expect: &["id"],
    },
    Case {
        name:   "node with a nested spread",
        query:  "fragment Inner on User { email } fragment Outer on User { name ...Inner } query \
                 { node(id: \"@ID@\") { id ...Outer } }",
        expect: &["id", "name", "email"],
    },
    Case {
        name:   "node with everything skipped",
        query:  "{ node(id: \"@ID@\") { id @skip(if: true) } }",
        expect: &[],
    },
];

#[tokio::test]
async fn node_query_returns_exactly_the_requested_fields() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };
    let node_id = encode_node_id("User", ALICE_UUID);

    let mut failures = Vec::new();
    for case in NODE_MATRIX {
        let query = case.query.replace("@ID@", &node_id);
        match exec.execute(&query, None).await {
            Ok(response) => {
                let keys = node_keys(&response);
                if keys != case.expect {
                    failures.push(format!(
                        "{}: expected {:?}, got {keys:?}\n    response: {response}",
                        case.name, case.expect
                    ));
                }
            },
            Err(e) => failures.push(format!("{}: execution failed: {e}", case.name)),
        }
    }
    assert!(
        failures.is_empty(),
        "{} case(s) failed:\n  {}",
        failures.len(),
        failures.join("\n  ")
    );
}

/// The same matrix through `/graphql`'s regular query path, so the two entry
/// points are pinned to one answer rather than each to its own.
const QUERY_MATRIX: &[Case] = &[
    Case {
        name:   "named spread",
        query:  "fragment F on User { name email } query { users { id ...F } }",
        expect: &["id", "name", "email"],
    },
    Case {
        name:   "skipped spread",
        query:  "fragment F on User { name email } query { users { id ...F @skip(if: true) } }",
        expect: &["id"],
    },
    Case {
        name:   "spread at its document position",
        query:  "fragment F on User { name } query { users { email ...F id } }",
        expect: &["email", "name", "id"],
    },
    Case {
        name:   "nested spread, inner skipped",
        query:  "fragment Inner on User { email } fragment Outer on User { name ...Inner \
                 @skip(if: true) } query { users { id ...Outer } }",
        expect: &["id", "name"],
    },
    Case {
        name:   "everything skipped",
        query:  "{ users { id @skip(if: true) } }",
        expect: &[],
    },
    Case {
        name:   "inline fragment on the type",
        query:  "{ users { id ... on User { email } } }",
        expect: &["id", "email"],
    },
    Case {
        name:   "inline fragment on an interface the type implements",
        query:  "{ users { ... on Node { id } name } }",
        expect: &["id", "name"],
    },
    Case {
        name:   "inline-only selection",
        query:  "{ users { ... on User { name email } } }",
        expect: &["name", "email"],
    },
    Case {
        name:   "skipped inline fragment",
        query:  "{ users { id ... on User @skip(if: true) { email } } }",
        expect: &["id"],
    },
    Case {
        name:   "included inline fragment",
        query:  "{ users { id ... on User @include(if: true) { email } } }",
        expect: &["id", "email"],
    },
    Case {
        name:   "inline fragment beside an untyped one",
        query:  "{ users { ... on User { email } ... { name } } }",
        expect: &["email", "name"],
    },
    Case {
        name:   "inline fragment inside a named one",
        query:  "fragment F on User { ... on User { name } } query { users { id ...F } }",
        expect: &["id", "name"],
    },
    Case {
        name:   "inline fragments nested, at their document position",
        query:  "{ users { email ... on Node { ... on User { name } id } } }",
        expect: &["email", "name", "id"],
    },
];

#[tokio::test]
async fn regular_query_returns_exactly_the_requested_fields() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };

    let mut failures = Vec::new();
    for case in QUERY_MATRIX {
        match exec.execute(case.query, None).await {
            Ok(response) if !response["data"]["users"][0].is_object() => {
                failures.push(format!("{}: no user row\n    response: {response}", case.name));
            },
            Ok(response) => {
                let keys = user_keys(&response);
                if keys != case.expect {
                    failures.push(format!(
                        "{}: expected {:?}, got {keys:?}\n    response: {response}",
                        case.name, case.expect
                    ));
                }
            },
            Err(e) => failures.push(format!("{}: execution failed: {e}", case.name)),
        }
    }
    assert!(
        failures.is_empty(),
        "{} case(s) failed:\n  {}",
        failures.len(),
        failures.join("\n  ")
    );
}

/// The over-disclosure half of #827, stated as its own assertion rather than
/// left implicit in a field-set comparison: whatever the selection resolves to,
/// `secret` is never served unless it was asked for.
#[tokio::test]
async fn an_unselected_field_never_reaches_the_response() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };
    let node_id = encode_node_id("User", ALICE_UUID);

    for query in [
        format!("fragment F on User {{ name }} query {{ node(id: \"{node_id}\") {{ ...F }} }}"),
        format!("{{ node(id: \"{node_id}\") {{ id @skip(if: true) }} }}"),
        format!("{{ node(id: \"{node_id}\") {{ id }} }}"),
        "fragment F on User { name } query { users { ...F } }".to_string(),
    ] {
        let response = exec.execute(&query, None).await.expect("query must run");
        let rendered = response.to_string();
        assert!(
            !rendered.contains("SECRET-VALUE"),
            "unselected field served for `{query}`: {rendered}"
        );
    }

    // …and it *is* served when the client asks for it, so the assertion above is
    // not passing because the column is unreachable.
    let response = exec
        .execute(&format!("{{ node(id: \"{node_id}\") {{ ... on User {{ secret }} }} }}"), None)
        .await
        .expect("query must run");
    assert_eq!(response["data"]["node"]["secret"], json!("SECRET-VALUE"), "{response}");
}

/// GraphQL § 5.3.1: a field selected on `node` is a field of `Node`, which declares
/// `id` alone (and `__typename`, as every type does). Any other field is selected through
/// a fragment on the type that has it. Written on `node` itself — directly, under an
/// alias, under a `@skip` that drops it, inside a fragment with no type or one on `Node`,
/// alone or beside another root — it is refused, naming the field and `Node`.
#[tokio::test]
async fn a_field_node_does_not_declare_is_refused_outside_a_fragment() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };
    let node_id = encode_node_id("User", ALICE_UUID);
    let node = |selection: &str| format!("node(id: \"{node_id}\") {{ {selection} }}");

    for (query, field) in [
        (format!("{{ {} }}", node("id name")), "name"),
        (format!("{{ {} }}", node("nm: name")), "name"),
        (format!("{{ {} }}", node("id name @skip(if: true)")), "name"),
        (format!("{{ {} }}", node("... { email }")), "email"),
        (format!("{{ {} }}", node("... on Node { email }")), "email"),
        (format!("fragment N on Node {{ id name }} {{ {} }}", node("...N")), "name"),
        (format!("{{ {} users {{ id }} }}", node("id name")), "name"),
    ] {
        let error = exec.execute(&query, None).await.expect_err(&query).to_string();
        assert!(
            error.contains(&format!("`{field}`")) && error.contains("`Node`"),
            "{query}: {error}"
        );
        assert!(error.contains(&format!("... on User {{ {field} }}")), "{query}: {error}");
    }

    for (query, keys) in [
        (
            format!("{{ {} }}", node("id __typename ... on User { name }")),
            vec!["id", "__typename", "name"],
        ),
        (
            format!("fragment F on User {{ email }} {{ {} }}", node("id ...F")),
            vec!["id", "email"],
        ),
        (
            format!("fragment N on Node {{ id }} {{ {} }}", node("...N ... on User { name }")),
            vec!["id", "name"],
        ),
    ] {
        let response = exec.execute(&query, None).await.expect(&query);
        assert_eq!(node_keys(&response), keys, "{query}: {response}");
    }
}

/// A multi-root query fans out into one synthetic sub-query per root. Fragment
/// definitions and directives do not travel in a re-serialized root unless they
/// were resolved first.
#[tokio::test]
async fn multi_root_query_carries_fragments_and_directives() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };

    let response = exec
        .execute(
            "fragment F on User { name } query { a: users { id ...F } b: users { id email \
             @skip(if: true) } }",
            None,
        )
        .await
        .expect("multi-root query with a fragment must run");

    let a_keys: Vec<String> = response["data"]["a"][0]
        .as_object()
        .unwrap_or_else(|| panic!("{response}"))
        .keys()
        .cloned()
        .collect();
    let b_keys: Vec<String> = response["data"]["b"][0]
        .as_object()
        .unwrap_or_else(|| panic!("{response}"))
        .keys()
        .cloned()
        .collect();
    assert_eq!(a_keys, vec!["id", "name"], "{response}");
    assert_eq!(b_keys, vec!["id"], "{response}");
}

/// #939: an undeclared field is a validation error, and execution never starts.
///
/// The symptom is only visible against a real database: the unknown name was
/// lowered into the projection as `data->>'phantom_field'`, which PostgreSQL
/// evaluates to NULL and the runtime serialises as a legitimate-looking `null`
/// under HTTP 200 with no `errors` array. A mock adapter that hands back the
/// fixture row cannot produce that null, so it cannot show the defect.
#[tokio::test]
async fn an_undeclared_field_never_reaches_the_database() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };

    let err = exec
        .execute("{ users { phantom_field } }", None)
        .await
        .expect_err("a selection on an undeclared field is an invalid document (§ 5.3.1)");
    let msg = err.to_string();
    assert!(
        msg.contains("phantom_field") && msg.contains("User"),
        "the error names the field and the type it is not on, got: {msg}"
    );

    // The same document one level down, and through a spread.
    for query in [
        "{ users { id profile { nope } } }",
        "fragment F on User { emial } query { users { id ...F } }",
    ] {
        let err = exec.execute(query, None).await.expect_err(&format!("invalid: {query}"));
        assert!(
            matches!(err, fraiseql_core::error::FraiseQLError::Validation { .. }),
            "expected a validation error for `{query}`, got: {err:?}"
        );
    }

    // Control: the declared shape still executes against the same fixture, so
    // the assertions above are not passing because the query is broken for some
    // unrelated reason.
    let ok = exec
        .execute("{ users { id name email } }", None)
        .await
        .expect("the declared shape must still run");
    assert_eq!(ok["data"]["users"][0]["name"], json!("Alice"), "{ok}");
}

/// #912: a nested `__typename` survives the real SQL projection.
///
/// This is the case only a real database can make: `__typename` is a meta-field,
/// not a JSONB key, so it is stripped from the projection at every depth — a
/// projection that emitted it would produce `data->>'__typename'`, a literal
/// NULL. The mock-adapter suite cannot see that, because the mock hands back the
/// fixture row whole and never applies the hint at all.
#[tokio::test]
async fn nested_typename_survives_the_sql_projection() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };

    let response = exec
        .execute("{ users { id profile { __typename tier } } }", None)
        .await
        .expect("nested-typename query must run");

    let profile = response["data"]["users"][0]["profile"]
        .as_object()
        .unwrap_or_else(|| panic!("expected a profile object: {response}"));

    assert_eq!(
        profile.get("__typename").and_then(Value::as_str),
        Some("Profile"),
        "`__typename` is `String!` — a requested nested one is neither null nor absent: {response}"
    );
    assert_eq!(
        profile.get("tier").and_then(Value::as_str),
        Some("gold"),
        "the sibling field must still be projected: {response}"
    );
    let keys: Vec<&str> = profile.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        vec!["__typename", "tier"],
        "the response's fields follow the query's order: {response}"
    );

    // Control: unrequested stays absent, never present-and-null.
    let plain = exec
        .execute("{ users { profile { tier } } }", None)
        .await
        .expect("control query must run");
    assert!(
        !plain["data"]["users"][0]["profile"]
            .as_object()
            .unwrap_or_else(|| panic!("{plain}"))
            .contains_key("__typename"),
        "an unrequested `__typename` must be absent, not null: {plain}"
    );
}

/// #904: an inline `where:` on a Relay connection must narrow the page.
///
/// Asserted in **rows**, not in the absence of an error. A dropped filter does
/// not fail the query — it succeeds and serves every row the caller is allowed
/// to see, shaped exactly like the filtered set the client asked for. Only a
/// row count distinguishes the two.
#[tokio::test]
async fn relay_inline_arguments_narrow_the_page() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };

    // Control: no arguments — the whole connection.
    let all = exec
        .execute("{ usersConnection { edges { node { name } } } }", None)
        .await
        .expect("unfiltered relay query must run");
    assert_eq!(
        edge_names(&all),
        vec!["Alice", "Bob"],
        "the unfiltered connection is the baseline the filtered cases narrow: {all}"
    );

    // Inline `where:` — one row.
    let inline = exec
        .execute(
            r#"{ usersConnection(where: { name: { eq: "Alice" } }) { edges { node { name } } } }"#,
            None,
        )
        .await
        .expect("inline-filtered relay query must run");
    assert_eq!(
        edge_names(&inline),
        vec!["Alice"],
        "an inline `where:` must narrow the page; serving both rows is the whole of #904 — \
         the response is a superset of what was asked for, and nothing says so: {inline}"
    );

    // The variable form of the same filter agrees.
    let via_variable = exec
        .execute(
            "query($w: UserWhereInput) { usersConnection(where: $w) { edges { node { name } } } }",
            Some(&json!({"w": {"name": {"eq": "Alice"}}})),
        )
        .await
        .expect("variable-filtered relay query must run");
    assert_eq!(
        edge_names(&via_variable),
        edge_names(&inline),
        "the inline and variable forms of `where:` must return the same rows: {via_variable}"
    );

    // Inline `first:` bounds the page against the real LIMIT.
    let first_one = exec
        .execute("{ usersConnection(first: 1) { edges { node { name } } } }", None)
        .await
        .expect("inline `first:` relay query must run");
    assert_eq!(
        edge_names(&first_one),
        vec!["Alice"],
        "an inline `first: 1` must bound the page to one edge: {first_one}"
    );
}

/// The keys of an object, in response order.
fn keys_of(value: &Value) -> Vec<String> {
    value
        .as_object()
        .unwrap_or_else(|| panic!("expected an object, got: {value}"))
        .keys()
        .cloned()
        .collect()
}

/// GraphQL § 6.3: a nested object's fields come back in the order the selection asks for them,
/// at every depth (#1563). jsonb stores keys shortest first, so a projection built as jsonb
/// answered `tier, zone, address` and `zip, city`.
#[tokio::test]
async fn nested_objects_follow_the_selection_order() {
    let Some(executor) = executor().await else {
        eprintln!("skipping: no PostgreSQL bound");
        return;
    };
    let response = executor
        .execute("{ users { profile { zone address { city zip } tier } } }", None)
        .await
        .unwrap();
    let profile = &response["data"]["users"][0]["profile"];
    assert_eq!(keys_of(profile), ["zone", "address", "tier"], "{response}");
    assert_eq!(keys_of(&profile["address"]), ["city", "zip"], "{response}");
}

/// 120 fields selected in reverse: all of them come back, in that order (#1544, #1563).
#[tokio::test]
async fn a_wide_selection_comes_back_whole_and_in_order() {
    let Some(executor) = executor().await else {
        eprintln!("skipping: no PostgreSQL bound");
        return;
    };
    let selected: Vec<String> = (0..WIDE_FIELDS).rev().map(wide_field).collect();
    let response = executor
        .execute(&format!("{{ wides {{ {} }} }}", selected.join(" ")), None)
        .await
        .unwrap();
    assert!(response.get("errors").is_none(), "{response}");
    assert_eq!(keys_of(&response["data"]["wides"][0]), selected, "{response}");
}

/// `__typename` is a field like any other in the response: answered where it was selected,
/// under its alias, at the root as below it (§ 6.3).
#[tokio::test]
async fn typename_is_answered_where_it_was_selected_under_its_alias() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };
    for (query, keys) in [
        ("{ users { name __typename } }", vec!["name", "__typename"]),
        ("{ users { kind: __typename name } }", vec!["kind", "name"]),
        ("{ users { name kind: __typename } }", vec!["name", "kind"]),
    ] {
        let response = exec.execute(query, None).await.unwrap();
        let user = &response["data"]["users"][0];
        assert_eq!(keys_of(user), keys, "{query}: {response}");
        let typename = user[keys.iter().find(|k| **k != "name").unwrap()].as_str();
        assert_eq!(typename, Some("User"), "{query}: {response}");
    }
}

/// A type name is written into the SQL as a quoted literal: whatever a compiled schema
/// names its type, the database reads it as data and answers it as written.
#[tokio::test]
async fn a_typename_is_quoted_as_data_whatever_it_holds() {
    let name = "Quote'd'); DROP TABLE x; --";
    let quoted = TestTypeBuilder::new(name, VIEW)
        .with_simple_field("name", FieldType::String)
        .build();
    let quoted_query = TestQueryBuilder::new("quoted", name)
        .returns_list(true)
        .with_sql_source(VIEW)
        .build();
    let schema = TestSchemaBuilder::new().with_type(quoted).with_query(quoted_query).build();
    let Some(exec) = executor_for(schema).await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };

    let body = exec
        .execute_operation_body("{ quoted { __typename name } }", None, None)
        .await
        .unwrap();
    assert!(body.is_raw(), "answered from the projection");
    let response: Value = serde_json::from_slice(&body.into_bytes().unwrap()).unwrap();
    assert_eq!(response["data"]["quoted"][0]["__typename"], json!(name), "{response}");
}

/// Reads the database answers whole: every field a stored scalar, or an object whose
/// sub-fields are. Such a read needs no shaping in Rust, so its body is the bytes the
/// database returned.
const RAW_ELIGIBLE: &[&str] = &[
    "{ users { id name email } }",
    "{ users { email id } }",
    "{ users { handle: name id } }",
    "{ users { name profile { tier address { city zip } } } }",
    "query Named { users { name } }",
    "{ wides { kaa kab kbb kep } }",
    "{ measures { price score total magnitude } }",
    // An `Int` holding only integers in range, beside a `Float` holding one past it.
    "{ counters { n big } }",
    // `__typename` of a statically concrete position is the literal the projection writes,
    // where it was selected and under its alias, at every depth.
    "{ users { __typename name } }",
    "{ users { name __typename } }",
    "{ users { kind: __typename name } }",
    "{ users { profile { __typename tier } } }",
    "{ users { name profile { tier address { city kind: __typename } } __typename } }",
    r#"{ user(where: { name: { eq: "Alice" } }) { name __typename } }"#,
    // Selected twice, one response key: merged before the read (§ 5.3.2).
    "{ users { __typename name __typename } }",
    // A list of objects is built from its elements' selected sub-fields, in element order:
    // an empty list, a `null` list and a missing one stay what they are.
    "{ rosters { name members { name role } } }",
    "{ rosters { members { who: name } crew { role name } } }",
    "{ rosters { crew { name home { city } } name } }",
    "{ rosters { crew { __typename name } } }",
    "{ rosters { crew { name tasks { what } } } }",
    "{ customers { id pastOrders { orderTotal shipTo { postalCode } } } }",
    "{ customers { pastOrders { orderTotal } displayName } }",
    "{ ledgers { lines { amount qty } } }",
    // Temporal values in their scalars' formats, as the database writes each column type.
    "{ clocks { at local day clock opens inner { at } } }",
    "{ clocks { day } }",
    "{ clocks { case inner { at } } }",
    r#"{ drifts(where: { case: { eq: "clean" } }) { at local day clock opens inner { at } } }"#,
];

/// Reads that must stay on the `Value` path: each needs a step the bytes cannot take.
const RAW_INELIGIBLE: &[(&str, &str)] = &[
    (
        "`__typename` below an interface position",
        "{ users { name partner { __typename id } } }",
    ),
    ("two root fields", "{ users { name } wides { kaa } }"),
    ("a list of scalars", "{ ledgers { entry { splits } } }"),
    ("a list of lists", "{ ledgers { rates } }"),
    (
        "a relay connection",
        "{ usersConnection(first: 1) { edges { node { name } } } }",
    ),
    ("nothing selected", "{ users { id @skip(if: true) } }"),
];

/// The body the `Value` path serializes, for the same document.
async fn value_body(exec: &Executor, query: &str) -> Vec<u8> {
    let value = exec.execute(query, None).await.unwrap_or_else(|e| panic!("{query}: {e}"));
    serde_json::to_vec(&value).unwrap()
}

/// Whether a response's root field holds rows. Two bodies of no rows agree whatever path
/// read them, so a differential over an empty read compares nothing.
fn holds_rows(body: &[u8]) -> bool {
    let value: Value = serde_json::from_slice(body).unwrap();
    value["data"]
        .as_object()
        .and_then(|data| data.values().next())
        .is_some_and(|root| root.as_array().map_or(root.is_object(), |rows| !rows.is_empty()))
}

#[tokio::test]
async fn an_eligible_read_is_answered_raw_with_the_value_paths_bytes() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };

    let mut failures = Vec::new();
    for query in RAW_ELIGIBLE {
        let expected = value_body(&exec, query).await;
        assert!(holds_rows(&expected), "{query}: the fixture returned no rows");
        let body = exec
            .execute_operation_body(query, None, None)
            .await
            .unwrap_or_else(|e| panic!("{query}: {e}"));
        if !body.is_raw() {
            failures.push(format!("{query}: answered as a `Value`, not raw"));
            continue;
        }
        let bytes = body.into_bytes().unwrap();
        if bytes != expected {
            failures.push(format!(
                "{query}:\n    raw   {}\n    value {}",
                String::from_utf8_lossy(&bytes),
                String::from_utf8_lossy(&expected)
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} read(s) failed:\n  {}",
        failures.len(),
        failures.join("\n  ")
    );
}

/// The body of `query`, parsed, and whether it was answered raw.
async fn answer(exec: &Executor, query: &str) -> (Value, bool) {
    let body = exec
        .execute_operation_body(query, None, None)
        .await
        .unwrap_or_else(|e| panic!("{query}: {e}"));
    let raw = body.is_raw();
    (serde_json::from_slice(&body.into_bytes().unwrap()).unwrap(), raw)
}

/// The path of each error of `response`, and whether its message names `needle`.
fn error_paths(response: &Value, needle: &str) -> Vec<(Value, bool)> {
    response["errors"].as_array().map_or_default(|errors| {
        errors
            .iter()
            .map(|e| (e["path"].clone(), e["message"].as_str().unwrap_or("").contains(needle)))
            .collect()
    })
}

/// An `Int` is a signed 32-bit integer (§ 3.5.1). A read the projection answers whole, a
/// flat list of scalars, is the one the raw path splices as the database wrote it: a value
/// outside the range under an `Int` is still a field error at its path, its field `null`.
#[tokio::test]
async fn an_int_outside_the_32_bit_range_is_a_field_error_on_the_raw_eligible_read() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };

    let (response, _) = answer(&exec, "{ counters { n wide } }").await;
    let rows = &response["data"]["counters"];
    assert_eq!(rows[0], json!({"n": 7, "wide": null}), "{response}");
    assert_eq!(rows[1], json!({"n": -2_147_483_648, "wide": 2_147_483_647}), "{response}");
    assert_eq!(
        error_paths(&response, "a signed 32-bit integer, and the stored value is a number"),
        vec![(json!(["counters", 0, "wide"]), true)],
        "{response}"
    );
}

/// A whole number written with a fraction is the integer it is (§ 3.5.1 allows a coercion
/// that loses nothing); a fractional one is no `Int`'s.
#[tokio::test]
async fn an_int_holding_a_whole_decimal_is_served_as_the_integer_and_a_fraction_is_refused() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };

    let (response, _) = answer(&exec, "{ counters { whole frac } }").await;
    let rows = &response["data"]["counters"];
    assert_eq!(rows[0], json!({"whole": 3, "frac": null}), "{response}");
    assert_eq!(rows[1], json!({"whole": -4, "frac": 1}), "{response}");
    assert!(rows[0]["whole"].is_i64() && rows[1]["whole"].is_i64(), "{response}");
    assert_eq!(
        error_paths(&response, "a signed 32-bit integer, and the stored value is a number"),
        vec![(json!(["counters", 0, "frac"]), true)],
        "{response}"
    );
}

/// A non-null `Int` outside the range nulls its nearest nullable ancestor (§ 6.4.4).
#[tokio::test]
async fn a_non_null_int_outside_the_range_nulls_its_nullable_parent() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };

    let (response, _) = answer(&exec, "{ counters { n inner { m tag } } }").await;
    let rows = &response["data"]["counters"];
    assert_eq!(rows[0], json!({"n": 7, "inner": null}), "{response}");
    assert_eq!(
        rows[1],
        json!({"n": -2_147_483_648, "inner": {"m": 5, "tag": "b"}}),
        "{response}"
    );
    assert_eq!(
        error_paths(&response, "a signed 32-bit integer, and the stored value is a number"),
        vec![(json!(["counters", 0, "inner", "m"]), true)],
        "{response}"
    );
}

/// A temporal value outside its scalar's format, or of another kind, is completed on the
/// `Value` path, whichever path the read could take: the raw copy defers each such row, so
/// the one refusal is completion's, a field error at its path that never quotes the value.
/// Each case is one row, read alone, so a check skipped at any one scalar shows.
#[tokio::test]
async fn a_temporal_value_outside_its_format_is_refused_by_completion_on_either_path() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };

    let mut failures = Vec::new();
    for (case, patch, at) in CLOCK_DRIFTS.iter().filter(|(_, _, at)| !at.is_empty()) {
        let query = format!(
            r#"{{ drifts(where: {{ case: {{ eq: "{case}" }} }}) {{ at local day clock opens inner {{ at }} }} }}"#
        );
        let expected = value_body(&exec, &query).await;
        let body = exec
            .execute_operation_body(&query, None, None)
            .await
            .unwrap_or_else(|e| panic!("{query}: {e}"));
        let raw = body.is_raw();
        let bytes = body.into_bytes().unwrap();
        let response: Value = serde_json::from_slice(&bytes).unwrap();
        let mut path = vec![json!("drifts"), json!(0)];
        path.extend(at.iter().map(|key| json!(key)));
        let stored = at
            .iter()
            .fold(serde_json::from_str::<Value>(patch).unwrap(), |v, key| v[key].clone());
        let quoted = match &stored {
            Value::String(text) => Some(text.clone()),
            Value::Object(_) => Some(stored.to_string()),
            _ => None,
        };
        let paths: Vec<Value> = error_paths(&response, "").into_iter().map(|(p, _)| p).collect();
        if raw {
            failures.push(format!("{case}: answered raw: {response}"));
        } else if bytes != expected {
            failures.push(format!(
                "{case}: the two paths disagree\n    raw   {response}\n    value {}",
                String::from_utf8_lossy(&expected)
            ));
        } else if paths != [Value::Array(path.clone())] {
            failures.push(format!("{case}: no field error at {path:?}: {response}"));
        } else if quoted.as_deref().is_some_and(|text| {
            response["errors"].as_array().into_iter().flatten().any(|error| {
                error["message"].as_str().is_some_and(|message| message.contains(text))
            })
        }) {
            failures.push(format!("{case}: the error quotes the stored value: {response}"));
        }
    }
    assert!(
        failures.is_empty(),
        "{} case(s) failed:\n  {}",
        failures.len(),
        failures.join("\n  ")
    );
}

/// A temporal value outside its format under a field the read does not select is no
/// concern of the read: only the selected keys are held to their scalars, so the read is
/// still answered raw, with the `Value` path's bytes.
#[tokio::test]
async fn a_temporal_value_outside_its_format_under_an_unselected_field_keeps_the_read_raw() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };

    for (case, selection) in [
        ("offsetless", "local day clock opens"),
        ("number_day", "at local clock inner { at }"),
        ("nested", "at day"),
    ] {
        let query =
            format!(r#"{{ drifts(where: {{ case: {{ eq: "{case}" }} }}) {{ {selection} }} }}"#);
        let expected = value_body(&exec, &query).await;
        assert!(holds_rows(&expected), "{query}: the fixture returned no rows");
        let body = exec.execute_operation_body(&query, None, None).await.unwrap();
        assert!(body.is_raw(), "{query}: answered as a `Value`, not raw");
        assert_eq!(body.into_bytes().unwrap(), expected, "{query}");
    }
}

/// A read the raw path does not take is completed by the same rule.
#[tokio::test]
async fn an_int_outside_the_range_is_a_field_error_on_the_value_path_too() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };

    let (response, raw) = answer(&exec, "{ counters { wide } measures { price } }").await;
    assert!(!raw, "two root fields are read as `Value`s");
    assert_eq!(response["data"]["counters"][0], json!({"wide": null}), "{response}");
    assert_eq!(
        error_paths(&response, "a signed 32-bit integer, and the stored value is a number"),
        vec![(json!(["counters", 0, "wide"]), true)],
        "{response}"
    );
}

#[tokio::test]
async fn an_ineligible_read_stays_on_the_value_path() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };

    let mut failures = Vec::new();
    for (why, query) in RAW_INELIGIBLE {
        let expected = value_body(&exec, query).await;
        let body = exec
            .execute_operation_body(query, None, None)
            .await
            .unwrap_or_else(|e| panic!("{query}: {e}"));
        if body.is_raw() {
            failures.push(format!("{why}: answered raw"));
        } else if body.into_bytes().unwrap() != expected {
            failures.push(format!("{why}: the `Value` body differs from `execute`'s"));
        }
    }
    assert!(
        failures.is_empty(),
        "{} read(s) failed:\n  {}",
        failures.len(),
        failures.join("\n  ")
    );
}

/// An authenticated caller with nothing that gates the fixture.
fn principal() -> SecurityContext {
    SecurityContext {
        user_id:          fraiseql_core::prelude::UserId::new("conformance"),
        tenant_id:        None,
        roles:            vec![],
        scopes:           vec![],
        attributes:       std::collections::HashMap::new(),
        request_id:       "req-conformance".to_string(),
        ip_address:       None,
        authenticated_at: fraiseql_time::Timestamp::now(),
        expires_at:       fraiseql_time::Timestamp::now()
            + fraiseql_time::jiff::SignedDuration::from_hours(1),
        issuer:           None,
        audience:         None,
        email:            None,
        display_name:     None,
    }
}

/// The same reads for an authenticated caller, whose session variables ride on the read's
/// connection: answered raw, and the bytes the `Value` path serializes for that caller.
#[tokio::test]
async fn an_authenticated_eligible_read_is_answered_raw_with_the_value_paths_bytes() {
    let mut schema = schema();
    schema.session_variables.variables.push(SessionVariableMapping {
        name:   "app.conformance".to_string(),
        source: SessionVariableSource::Literal {
            value: "on".to_string(),
        },
    });
    let Some(exec) = executor_for(schema).await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };
    let principal = principal();

    let mut failures = Vec::new();
    for query in RAW_ELIGIBLE {
        let value = exec
            .execute_operation_with_security(
                query,
                None,
                &fraiseql_core::security::AdmittedCaller::for_test(principal.clone()),
                None,
            )
            .await
            .unwrap_or_else(|e| panic!("{query}: {e}"));
        let expected = serde_json::to_vec(&value).unwrap();
        assert!(holds_rows(&expected), "{query}: the fixture returned no rows");
        let body = exec
            .execute_operation_with_security_body(
                query,
                None,
                &fraiseql_core::security::AdmittedCaller::for_test(principal.clone()),
                None,
            )
            .await
            .unwrap_or_else(|e| panic!("{query}: {e}"));
        if !body.is_raw() {
            failures.push(format!("{query}: answered as a `Value`, not raw"));
        } else if body.into_bytes().unwrap() != expected {
            failures.push(format!("{query}: the raw body differs from the `Value` body"));
        }
    }
    assert!(
        failures.is_empty(),
        "{} read(s) failed:\n  {}",
        failures.len(),
        failures.join("\n  ")
    );
}

/// [`schema`] with `User.secret` and `Profile.zone` masked for a caller without the
/// `auditor` role, which grants their scopes, and `nullable` or not.
fn masked_schema(nullable: bool) -> CompiledSchema {
    let mut schema = schema();
    for (type_name, field, scope) in [
        ("User", "secret", "read:secret"),
        ("Profile", "zone", "read:zone"),
    ] {
        let field = schema
            .types
            .iter_mut()
            .find(|t| t.name == type_name)
            .and_then(|t| t.fields.iter_mut().find(|f| f.name == field))
            .unwrap();
        field.requires_scope = Some(scope.to_string());
        field.on_deny = FieldDenyPolicy::Mask;
        field.nullable = nullable;
    }
    let mut security = SecurityConfig::new();
    security.add_role(RoleDefinition::new(
        "auditor",
        vec!["read:secret".to_string(), "read:zone".to_string()],
    ));
    schema.security = Some(security);
    schema
}

/// Reads that select a masked field, at the root and below it, under an alias or not.
/// Masked fields are nullable here, as a field that can read as `null` is.
const MASKED_READS: &[&str] = &[
    "{ users { name secret } }",
    "{ users { hidden: secret name profile { tier zone } } }",
    "{ users { profile { address { city } region: zone } secret } }",
    r#"{ user(where: { name: { eq: "Alice" } }) { secret name } }"#,
];

/// A caller masked alike reads the masked fields as `null` raw, with the bytes the `Value`
/// path serializes; a caller allowed to read them reads them raw. On one executor, in
/// turn, so a projection kept for one caller is in place when the other reads: it never
/// serves the stored value to the masked caller, nor `null` to the allowed one.
#[tokio::test]
async fn a_masked_read_is_answered_raw_with_the_value_paths_bytes() {
    let Some(exec) = executor_for(masked_schema(true)).await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };
    let masked = principal();
    let allowed = SecurityContext {
        roles: vec!["auditor".to_string()],
        ..principal()
    };

    let mut failures = Vec::new();
    for query in MASKED_READS {
        for (who, caller) in [
            ("allowed", &allowed),
            ("masked", &masked),
            ("allowed", &allowed),
        ] {
            let value = exec
                .execute_operation_with_security(
                    query,
                    None,
                    &fraiseql_core::security::AdmittedCaller::for_test(caller.clone()),
                    None,
                )
                .await
                .unwrap_or_else(|e| panic!("{query}: {e}"));
            let expected = serde_json::to_vec(&value).unwrap();
            assert!(holds_rows(&expected), "{query}: the fixture returned no rows");
            let body = exec
                .execute_operation_with_security_body(
                    query,
                    None,
                    &fraiseql_core::security::AdmittedCaller::for_test(caller.clone()),
                    None,
                )
                .await
                .unwrap_or_else(|e| panic!("{query}: {e}"));
            if !body.is_raw() {
                failures.push(format!("{who} {query}: answered as a `Value`, not raw"));
                continue;
            }
            let bytes = body.into_bytes().unwrap();
            let text = String::from_utf8_lossy(&bytes);
            let stored = ["SECRET-VALUE", "\"eu\""].iter().any(|v| text.contains(v));
            if bytes != expected {
                failures.push(format!(
                    "{who} {query}:\n    raw   {text}\n    value {}",
                    String::from_utf8_lossy(&expected)
                ));
            } else if stored != (who == "allowed") {
                failures.push(format!("{who} {query}: {text}"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} read(s) failed:\n  {}",
        failures.len(),
        failures.join("\n  ")
    );
}

/// Whether `query`, for `caller`, is answered with the `Value` path's bytes or its error,
/// and whether raw: `Err` with what differs.
async fn as_the_value_path(
    exec: &Executor,
    query: &str,
    caller: &SecurityContext,
) -> Result<bool, String> {
    let value = exec
        .execute_operation_with_security(
            query,
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(caller.clone()),
            None,
        )
        .await;
    let body = exec
        .execute_operation_with_security_body(
            query,
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(caller.clone()),
            None,
        )
        .await;
    match (value, body) {
        (Ok(value), Ok(body)) => {
            let expected = serde_json::to_vec(&value).unwrap();
            let raw = body.is_raw();
            let bytes = body.into_bytes().unwrap();
            if bytes == expected {
                Ok(raw)
            } else {
                Err(format!(
                    "{query}:\n    body  {}\n    value {}",
                    String::from_utf8_lossy(&bytes),
                    String::from_utf8_lossy(&expected)
                ))
            }
        },
        (Err(value), Err(body)) if value.to_string() == body.to_string() => Ok(false),
        (value, body) => Err(format!("{query}: value {value:?}, body {body:?}")),
    }
}

/// A `null` under a key some non-null field is selected under, or where no key names it,
/// is completed in Rust (§ 6.4.4); under a nullable field's key alone it is served raw.
/// Each is answered with the `Value` path's bytes, or its error.
#[tokio::test]
async fn a_null_at_a_non_null_position_is_completed_as_the_value_path_completes_it() {
    let mut strict = masked_schema(false);
    let ledger = TestTypeBuilder::new("StrictLedger", LEDGER_VIEW)
        .with_simple_field(
            "rates",
            FieldType::List {
                item:           Box::new(FieldType::List {
                    item:           Box::new(FieldType::Decimal),
                    nullable_items: true,
                }),
                nullable_items: false,
            },
        )
        .build();
    strict.types.push(ledger);
    strict.queries.push(
        TestQueryBuilder::new("strictLedgers", "StrictLedger")
            .returns_list(true)
            .with_sql_source(LEDGER_VIEW)
            .build(),
    );
    strict.build_indexes();
    let nullable = masked_schema(true);
    let caller = principal();

    // (schema, query, answered raw)
    let cases: [(&CompiledSchema, &str, bool); 6] = [
        // A masked nullable field: its `null` needs no completion.
        (&nullable, "{ users { id name secret } }", true),
        // `zone` is non-null at the root (an alias of `name`) and masked, so `null`, below:
        // the key is non-null somewhere, so the read is completed in Rust.
        (&nullable, "{ users { zone: name profile { zone } } }", false),
        // The `null` under the non-null use of the key: completed, up to the nearest
        // nullable parent.
        (&strict, "{ users { name profile { secret: tier } secret } }", false),
        // A masked non-null field.
        (&strict, "{ users { name secret } }", false),
        (&strict, "{ users { name profile { tier zone } } }", false),
        // A `null` element of a `[T]!` whose elements are non-null: a list is never raw.
        (&strict, "{ strictLedgers { rates } }", false),
    ];
    let mut failures = Vec::new();
    for (schema, query, raw) in cases {
        let Some(exec) = executor_for(schema.clone()).await else {
            eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
            return;
        };
        match as_the_value_path(&exec, query, &caller).await {
            Ok(answered_raw) if answered_raw == raw => {},
            Ok(answered_raw) => {
                failures.push(format!("{query}: raw {answered_raw}, expected {raw}"));
            },
            Err(differs) => failures.push(differs),
        }
    }
    assert!(
        failures.is_empty(),
        "{} read(s) failed:\n  {}",
        failures.len(),
        failures.join("\n  ")
    );
}

/// A list of objects answers the elements it stored, in their order, each holding what its
/// selection names: `[]` for no elements, `null` for a `null` or missing list, a `null`
/// element kept, and a list inside an element read from that element's own.
#[tokio::test]
async fn a_list_of_objects_answers_its_stored_elements_in_order() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };
    let response = exec
        .execute(
            "{ rosters { members { name } crew { who: name tasks { what } } reserves { name } } }",
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        column(&response, "rosters", "members"),
        vec![
            json!([{"name": "c"}, {"name": "a"}]),
            json!([]),
            Value::Null,
            Value::Null
        ],
        "{response}"
    );
    assert_eq!(
        column(&response, "rosters", "crew")[0],
        json!([
            {"who": "z", "tasks": [{"what": "fry"}, {"what": "boil"}]},
            {"who": "y", "tasks": []},
            {"who": "x", "tasks": null},
        ]),
        "{response}"
    );
    assert_eq!(
        column(&response, "rosters", "reserves"),
        vec![
            json!([{"name": "q"}, null]),
            Value::Null,
            Value::Null,
            Value::Null
        ],
        "{response}"
    );
}

/// A `null` element sits under no key, so a list holding one may hold it at a non-null
/// element type, and the read is completed in Rust (§ 6.4.4), with the `Value` path's bytes.
#[tokio::test]
async fn a_list_holding_a_null_element_is_completed_as_the_value_path_completes_it() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };
    for query in [
        "{ rosters { name reserves { name role } } }",
        "{ rosters { reserves { who: name } crew { role name } } }",
    ] {
        assert_eq!(as_the_value_path(&exec, query, &principal()).await, Ok(false), "{query}");
    }
}

/// What PostgreSQL itself prints for `expr` over `view`'s rows, in table order: the digits a
/// `Decimal` was stored with.
async fn stored_digits(view: &str, expr: &str) -> Vec<Value> {
    let pg = fraiseql_test_support::postgres().await.unwrap();
    let adapter = PostgresAdapter::new(pg.url()).await.unwrap();
    adapter
        .execute_raw_query(&format!("SELECT {expr} AS v FROM {view}"))
        .await
        .unwrap()
        .into_iter()
        .map(|mut row| row.remove("v").unwrap())
        .collect()
}

/// The values of `field` in each edge's node of a connection at `root`.
fn node_column(response: &Value, root: &str, field: &str) -> Vec<Value> {
    response["data"][root]["edges"]
        .as_array()
        .unwrap_or_else(|| panic!("expected edges at data.{root}: {response}"))
        .iter()
        .map(|edge| edge["node"][field].clone())
        .collect()
}

/// A union field read through inline fragments answers each value's member, named by its
/// stored `__typename`, with exactly the fields that member's fragment selects, a `Decimal`
/// with its digits. A value of a member no fragment names, of a type
/// that is not a member, or that names no type answers `{}` (#1825).
#[tokio::test]
async fn a_union_field_answers_the_fields_its_members_fragments_select() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };
    let org = json!({"credit": "12345678901234567.80", "name": "o"});
    let cases = [
        (
            "{ holdings { party { ... on Org { credit name } } } }",
            vec![org.clone(), json!({}), json!({}), json!({}), Value::Null],
        ),
        (
            "{ holdingRows { party { ... on Org { credit name } } } }",
            vec![org, json!({}), json!({}), json!({}), Value::Null],
        ),
        (
            "{ holdings { party { ... on Org { credit } ... on Person { limit name } } } }",
            vec![
                json!({"credit": "12345678901234567.80"}),
                json!({"limit": "0.10", "name": "p"}),
                json!({}),
                json!({}),
                Value::Null,
            ],
        ),
        // The same field name on two members: each value answers its own member's.
        (
            "{ holdings { party { ... on Org { credit } ... on Person { credit } } } }",
            vec![
                json!({"credit": "12345678901234567.80"}),
                json!({"credit": "5.50"}),
                json!({}),
                json!({}),
                Value::Null,
            ],
        ),
    ];
    let mut failures = Vec::new();
    for (query, expected) in cases {
        let response = exec.execute(query, None).await.unwrap_or_else(|e| panic!("{query}: {e}"));
        let root = if query.contains("holdingRows") {
            "holdingRows"
        } else {
            "holdings"
        };
        let got = column(&response, root, "party");
        if got != expected || response.to_string().contains("ORG-NOTE") {
            failures.push(format!("{query}\n    got      {got:?}\n    expected {expected:?}"));
        }
    }
    assert!(
        failures.is_empty(),
        "{} read(s) failed:\n  {}",
        failures.len(),
        failures.join("\n  ")
    );
}

/// `__typename` selected below a union answers each value's member, under its alias, and a
/// member's fragment keeps its aliases (#1825).
#[tokio::test]
async fn typename_below_a_union_is_the_member_its_value_names() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };
    let query = "{ holdings { party { kind: __typename ... on Org { c: credit } } } }";
    let response = exec.execute(query, None).await.unwrap();
    let parties = column(&response, "holdings", "party");
    assert_eq!(
        parties[..2],
        [
            json!({"kind": "Org", "c": "12345678901234567.80"}),
            json!({"kind": "Person"})
        ],
        "{response}"
    );
    // A value that names no member is no `Org`: its fragment selects nothing of it, and it
    // is not answered as the non-member type it names.
    for party in &parties[2..4] {
        assert!(party.get("c").is_none(), "{response}");
        assert_ne!(party["kind"], "Ledger", "{response}");
    }
}

/// A list of union values answers each element as the member it names, a `null` element
/// kept, an empty list `[]` and a missing one `null` (#1825).
#[tokio::test]
async fn a_list_of_union_values_answers_each_element_as_its_member() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };
    let query = "{ holdings { parties { ... on Org { credit } ... on Person { limit } } } }";
    let response = exec.execute(query, None).await.unwrap();
    assert_eq!(
        column(&response, "holdings", "parties"),
        vec![
            json!([{"credit": "1.10"}, {"limit": "0.10"}, null]),
            json!([]),
            Value::Null,
            Value::Null,
            Value::Null,
        ],
        "{response}"
    );
    assert!(!response.to_string().contains("ORG-NOTE"), "{response}");
}

/// A union field read through a Relay connection answers each node's member (#1825).
#[tokio::test]
async fn a_union_field_read_through_a_connection_answers_its_members_fields() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };
    let query = "{ holdingsConnection(first: 2) { edges { node { party { \
                 ... on Org { credit } ... on Person { limit } } } } } }";
    let response = exec.execute(query, None).await.unwrap();
    assert_eq!(
        node_column(&response, "holdingsConnection", "party"),
        vec![
            json!({"credit": "12345678901234567.80"}),
            json!({"limit": "0.10"})
        ],
        "{response}"
    );
}

/// [`schema`] with `Org.credit` needing `read:credit`, which the `auditor` role grants,
/// denied by `on_deny`; `Person.credit` needs nothing. With `policy`, `Holding.label` is
/// also policy-gated: its read takes the stored documents and projects them in Rust.
fn gated_party_schema(on_deny: FieldDenyPolicy, policy: bool) -> CompiledSchema {
    let mut schema = schema();
    for t in &mut schema.types {
        for f in &mut t.fields {
            match (t.name.as_str(), f.name.as_str()) {
                ("Org", "credit") => {
                    f.requires_scope = Some("read:credit".to_string());
                    f.on_deny = on_deny;
                },
                ("Holding", "label") => f.authorize = policy,
                _ => {},
            }
        }
    }
    let mut security = SecurityConfig::new();
    security.add_role(RoleDefinition::new("auditor", vec!["read:credit".to_string()]));
    schema.security = Some(security);
    schema
}

/// Allows a policy-gated field to an `auditor`, and masks it for anyone else.
struct AuditorsOnly;

impl FieldAuthorizer for AuditorsOnly {
    fn authorize_field(
        &self,
        req: &FieldAuthzRequest<'_>,
    ) -> fraiseql_core::error::Result<FieldAuthzDecision> {
        Ok(if req.principal.roles.iter().any(|r| r == "auditor") {
            FieldAuthzDecision::Allow
        } else {
            FieldAuthzDecision::Deny {
                code:    "not_auditor".to_string(),
                on_deny: FieldDenyPolicy::Mask,
            }
        })
    }
}

/// A member's gated field stays out of reach of a caller its gate denies, though the union's
/// value is read whole: masked or refused by its scope, on the SQL-projected path and on the
/// stored documents a policy-gated root field makes the read take. Each read answers the
/// `Value` path's bytes (#1825).
///
/// Where the SQL projection is shaped, a value is masked as the member it names, so another
/// member's field of the same name is not masked by it. The stored documents are masked
/// after their projection, which holds no `__typename` the query did not select: a value
/// there is masked as every member it could be, and `Person.credit` is masked with
/// `Org.credit`.
#[tokio::test]
async fn a_gated_field_of_a_member_stays_gated_when_the_union_is_read_whole() {
    let masked = principal();
    let allowed = SecurityContext {
        roles: vec!["auditor".to_string()],
        ..principal()
    };
    let query =
        "{ holdings { label party { ... on Org { credit name } ... on Person { credit } } } }";
    let org_allowed = json!({"credit": "12345678901234567.80", "name": "o"});
    let org_masked = json!({"credit": null, "name": "o"});
    let person = json!({"credit": "5.50"});
    let person_masked = json!({"credit": null});

    let scope_mask = gated_party_schema(FieldDenyPolicy::Mask, false);
    let scope_reject = gated_party_schema(FieldDenyPolicy::Reject, false);
    let stored = gated_party_schema(FieldDenyPolicy::Mask, true);
    // (case, schema, caller, `label` and the first two parties, or `None` for a refusal)
    let cases: [(&str, &CompiledSchema, &SecurityContext, Option<(Value, [&Value; 2])>); 6] = [
        (
            "mask, allowed",
            &scope_mask,
            &allowed,
            Some((json!("L"), [&org_allowed, &person])),
        ),
        ("mask, masked", &scope_mask, &masked, Some((json!("L"), [&org_masked, &person]))),
        (
            "reject, allowed",
            &scope_reject,
            &allowed,
            Some((json!("L"), [&org_allowed, &person])),
        ),
        ("reject, refused", &scope_reject, &masked, None),
        (
            "stored, allowed",
            &stored,
            &allowed,
            Some((json!("L"), [&org_allowed, &person])),
        ),
        (
            "stored, masked",
            &stored,
            &masked,
            Some((Value::Null, [&org_masked, &person_masked])),
        ),
    ];
    let mut failures = Vec::new();
    for (name, schema, caller, expected) in cases {
        let Some(exec) = Box::pin(executor_with_authorizer(schema.clone())).await else {
            eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
            return;
        };
        let value = exec
            .execute_operation_with_security(
                query,
                None,
                &fraiseql_core::security::AdmittedCaller::for_test(caller.clone()),
                None,
            )
            .await;
        match (value, expected) {
            (Ok(response), Some((label, parties))) => {
                let got = column(&response, "holdings", "party");
                if column(&response, "holdings", "label")[0] != label
                    || got[..2] != [parties[0].clone(), parties[1].clone()]
                    || got[2..4].iter().any(|p| p != &json!({}))
                    || response.to_string().contains("ORG-NOTE")
                {
                    failures.push(format!("{name}: {response}"));
                }
            },
            (Err(fraiseql_core::error::FraiseQLError::Authorization { .. }), None) => {},
            (got, _) => failures.push(format!("{name}: {got:?}")),
        }
        if let Err(differs) = as_the_value_path(&exec, query, caller).await {
            failures.push(format!("{name}: {differs}"));
        }
    }
    assert!(
        failures.is_empty(),
        "{} read(s) failed:\n  {}",
        failures.len(),
        failures.join("\n  ")
    );
}

/// [`executor_for`] `schema`, with [`AuditorsOnly`] deciding its policy-gated fields.
async fn executor_with_authorizer(schema: CompiledSchema) -> Option<Executor> {
    let pg = fraiseql_test_support::postgres().await?;
    executor_for(schema.clone()).await?;
    let adapter = PostgresAdapter::new(pg.url()).await.expect("connect to the bound PostgreSQL");
    let config = fraiseql_core::runtime::RuntimeConfig::default()
        .with_field_authorizer(Arc::new(AuditorsOnly));
    Some(Executor::with_config_and_relay(schema, Arc::new(adapter), config))
}

/// A field of every row of a response's root list.
fn column(response: &Value, root: &str, field: &str) -> Vec<Value> {
    response["data"][root]
        .as_array()
        .unwrap_or_else(|| panic!("expected a list at data.{root}: {response}"))
        .iter()
        .map(|row| row[field].clone())
        .collect()
}

/// A `Decimal` is a JSON string of the digits PostgreSQL stored, on the `Value` path
/// and on the raw path alike; a `Float` and an `Int` stay numbers.
#[tokio::test]
async fn a_decimal_is_answered_as_the_digits_it_was_stored_with() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };
    let price = stored_digits(MEASURE_VIEW, "data->>'price'").await;
    let total = stored_digits(MEASURE_VIEW, "data->>'total'").await;
    assert!(price.iter().all(Value::is_string), "{price:?}");

    let tree = exec
        .execute("{ measures { __typename price total score } }", None)
        .await
        .unwrap();
    let raw_body = exec
        .execute_operation_body("{ measures { price total score } }", None, None)
        .await
        .unwrap();
    assert!(raw_body.is_raw(), "the read without `__typename` is answered raw");
    let raw: Value = serde_json::from_slice(&raw_body.into_bytes().unwrap()).unwrap();
    for (path, response) in [("value", &tree), ("raw", &raw)] {
        assert_eq!(column(response, "measures", "price"), price, "{path}: {response}");
        assert_eq!(column(response, "measures", "total"), total, "{path}: {response}");
        assert!(
            column(response, "measures", "score").iter().all(Value::is_number),
            "{path}: a Float stays a number: {response}"
        );
    }
}

/// A `Decimal` keeps its digits in a nested object, in a list of objects and in a list
/// of lists, under an alias, and on the `Value` path a `__typename` forces.
#[tokio::test]
async fn a_decimal_below_the_root_keeps_its_digits() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };
    let expected = json!([
        {"total": "1.50", "entry": {"amount": "100.00"},
         "lines": [{"amount": "-0.001", "qty": 2}, {"amount": "0", "qty": 1}],
         "rates": ["0.10", ["2.50"], null]},
        {"total": "12345678901234567890.12", "entry": null, "lines": [], "rates": []}
    ]);
    let response = exec
        .execute("{ ledgers { total entry { amount } lines { amount qty } rates } }", None)
        .await
        .unwrap();
    assert_eq!(response["data"]["ledgers"], expected, "{response}");

    let typed = exec
        .execute("{ ledgers { __typename total entry { __typename amount } lines { amount qty } rates } }", None)
        .await
        .unwrap();
    assert_eq!(
        column(&typed, "ledgers", "total"),
        column(&response, "ledgers", "total"),
        "{typed}"
    );
    assert_eq!(typed["data"]["ledgers"][0]["entry"]["amount"], "100.00", "{typed}");

    let aliased = exec
        .execute("{ ledgers { t: total entry { a: amount } lines { n: amount } } }", None)
        .await
        .unwrap();
    assert_eq!(
        aliased["data"]["ledgers"][0],
        json!({"t": "1.50", "entry": {"a": "100.00"}, "lines": [{"n": "-0.001"}, {"n": "0"}]}),
        "{aliased}"
    );
}

/// A read from a set-returning function keeps every `Decimal`'s digits, at the root, in a
/// nested object and in a list of objects, which it reads as the stored array.
#[tokio::test]
async fn a_decimal_read_from_a_function_keeps_its_digits() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };
    let response = exec
        .execute("{ ledgerRows { total entry { amount } lines { amount } } }", None)
        .await
        .unwrap();
    assert_eq!(
        column(&response, "ledgerRows", "total"),
        vec![json!("1.50"), json!("12345678901234567890.12")],
        "{response}"
    );
    let first = &response["data"]["ledgerRows"][0];
    assert_eq!(first["entry"]["amount"], "100.00", "{response}");
    let nested = exec.execute("{ ledgers { entry { splits } } }", None).await.unwrap();
    assert_eq!(
        nested["data"]["ledgers"][0]["entry"]["splits"],
        json!(["0.10", "2.500"]),
        "a list inside a projected object is read as its stored array: {nested}"
    );
    assert_eq!(first["lines"], json!([{"amount": "-0.001"}, {"amount": "0"}]), "{response}");
}

/// A read answered from the cache hands back the digits the first read did, and a read
/// of the same rows as a `Float` never answers it.
#[tokio::test]
async fn a_cached_decimal_keeps_its_digits() {
    if executor().await.is_none() {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    }
    let pg = fraiseql_test_support::postgres().await.unwrap();
    let adapter = PostgresAdapter::new(pg.url()).await.unwrap();
    let cache = QueryResultCache::new(CacheConfig::enabled());
    let cached = Arc::new(CachedDatabaseAdapter::new(adapter, cache, "decimal-v1".to_string()));
    let exec = Executor::new_with_relay(schema(), Arc::clone(&cached));
    let hits = || cached.cache().metrics().unwrap().hits;

    let estimate = exec.execute("{ ledgerEstimates { entry { amount } } }", None).await.unwrap();
    assert_eq!(estimate["data"]["ledgerEstimates"][0]["entry"]["amount"], json!(100.0));
    let entries = json!([{ "amount": "100.00" }, null]);
    for (read, hit) in [("first", 0), ("cached", 1)] {
        let response = exec.execute("{ ledgers { entry { amount } } }", None).await.unwrap();
        assert_eq!(json!(column(&response, "ledgers", "entry")), entries, "{read}: {response}");
        assert_eq!(hits(), hit, "{read}: answered from the cache {} times", hits());
    }
}

/// A direct read takes the stored row whole, with no projection, so a read of the rows as a
/// `Float` and a later one as a `Decimal` run the same SQL; only the shape they are decoded
/// with tells their cache entries apart.
#[tokio::test]
async fn a_cached_direct_read_keeps_the_shape_it_was_read_with() {
    if executor().await.is_none() {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    }
    let pg = fraiseql_test_support::postgres().await.unwrap();
    let adapter = PostgresAdapter::new(pg.url()).await.unwrap();
    let cache = QueryResultCache::new(CacheConfig::enabled());
    let cached = Arc::new(CachedDatabaseAdapter::new(adapter, cache, "decimal-v1".to_string()));
    let exec = Executor::new_with_relay(schema(), Arc::clone(&cached));
    let matcher = fraiseql_core::runtime::QueryMatcher::new(exec.public_schema().clone());
    let direct = |document: &'static str| {
        let (exec, matcher) = (&exec, &matcher);
        async move {
            let query_match = matcher.match_query(document, None).unwrap();
            exec.execute_query_direct(&query_match, None, None, None).await.unwrap()
        }
    };

    let estimate = direct("{ ledgerEstimates { entry { amount } } }").await;
    assert_eq!(estimate["data"]["ledgerEstimates"][0]["entry"]["amount"], json!(100.0));
    for read in ["first", "cached"] {
        let response = direct("{ ledgers { entry { amount } } }").await;
        assert_eq!(
            json!(column(&response, "ledgers", "entry")),
            json!([{ "amount": "100.00" }, null]),
            "{read}: {response}"
        );
    }
    assert_eq!(cached.cache().metrics().unwrap().hits, 1, "the second Decimal read is a hit");
}

/// A direct read (REST) answers what the GraphQL read of the same selection answers, key
/// order included, at every depth: a `camelCase` field stored `snake_case` at the root, in
/// a nested object two levels down and in a list of objects holding one, `__typename`
/// below the root, and a leaf selection of an object field.
#[tokio::test]
async fn a_direct_read_answers_what_the_graphql_read_answers() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };
    let matcher = fraiseql_core::runtime::QueryMatcher::new(exec.public_schema().clone());
    let mut differ = Vec::new();
    for document in [
        "{ customers { id displayName } }",
        "{ customers { displayName homeAddress { postalCode } } }",
        "{ customers { homeAddress { streetLine homeRegion { regionName } postalCode } } }",
        "{ customers { pastOrders { orderTotal shipTo { postalCode } } } }",
        "{ customers { homeAddress { __typename postalCode homeRegion { __typename regionName } } } }",
        "{ customers { pastOrders { __typename shipTo { __typename streetLine } } } }",
    ] {
        let graphql = exec.execute(document, None).await.unwrap();
        let query_match = matcher.match_query(document, None).unwrap();
        let direct = exec.execute_query_direct(&query_match, None, None, None).await;
        match direct {
            Ok(direct) if direct["data"] == graphql["data"] => {},
            Ok(direct) => differ.push(format!(
                "{document}\n    graphql: {}\n    direct:  {}",
                graphql["data"], direct["data"]
            )),
            Err(e) => differ.push(format!("{document}\n    graphql: {graphql}\n    direct: {e}")),
        }
    }

    // A REST leaf selection of an object field reads it whole, as its type, which GraphQL
    // spells as every field in declaration order.
    let mut leaf = matcher
        .match_query("{ customers { id homeAddress { postalCode } } }", None)
        .unwrap();
    let mut roots = leaf.selections.to_vec();
    roots[0].nested_fields[1].nested_fields.clear();
    leaf.selections = roots.into();
    let whole =
        "{ customers { id homeAddress { postalCode streetLine homeRegion { regionName } } } }";
    let graphql = exec.execute(whole, None).await.unwrap();
    match exec.execute_query_direct(&leaf, None, None, None).await {
        Ok(direct) if direct["data"] == graphql["data"] => {},
        Ok(direct) => differ.push(format!(
            "leaf homeAddress\n    graphql: {}\n    direct:  {}",
            graphql["data"], direct["data"]
        )),
        Err(e) => differ.push(format!("leaf homeAddress\n    direct: {e}")),
    }
    assert!(differ.is_empty(), "the two reads differ:\n  {}", differ.join("\n  "));
}

/// Every case of [`KIND_CASES`], at each of the four scalars, read two ways: as the raw path's
/// flat list and through the `Value` path (a second root field). Both serve the table's
/// value, or `null` with a field error at the position, and the two answers are identical.
#[tokio::test]
async fn a_stored_value_of_another_kind_is_coerced_only_when_nothing_is_lost() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };

    let (flat, _) = answer(&exec, "{ kinds { int float string boolean id } }").await;
    let (through_values, raw) =
        answer(&exec, "{ kinds { int float string boolean id } measures { price } }").await;
    assert!(!raw, "two root fields are read as `Value`s");
    let (connection, _) = answer(
        &exec,
        "{ kindsConnection(first: 100) { edges { node { int float string boolean id } } } }",
    )
    .await;

    let mut refused = Vec::new();
    for (i, (stored, served)) in KIND_CASES.iter().enumerate() {
        for (field, served) in KIND_FIELDS.iter().zip(served) {
            if served.is_none() {
                refused.push(json!(["kinds", i, field]));
            }
            let expected: Value =
                served.map_or(Value::Null, |text| serde_json::from_str(text).unwrap());
            let nodes = &connection["data"]["kindsConnection"]["edges"];
            for got in [
                &flat["data"]["kinds"][i][field],
                &through_values["data"]["kinds"][i][field],
                &nodes[i]["node"][field],
            ] {
                assert_eq!(got, &expected, "{stored} at `{field}`");
                // `json!(42) != json!(42.0)`: the served number's form is pinned too.
                assert_eq!(got.to_string(), expected.to_string(), "{stored} at `{field}`");
            }
        }
    }
    for response in [&flat, &through_values] {
        let mut paths: Vec<Value> =
            error_paths(response, "").into_iter().map(|(path, _)| path).collect();
        paths.sort_by_key(Value::to_string);
        let mut expected = refused.clone();
        expected.sort_by_key(Value::to_string);
        assert_eq!(paths, expected, "{response}");
    }
    assert_eq!(flat["errors"], through_values["errors"], "the two paths disagree");
    let mut connection_paths: Vec<Value> = error_paths(&connection, "")
        .into_iter()
        .map(|(path, _)| match path.as_array().map(Vec::as_slice) {
            Some([_, _, i, _, field]) => json!(["kinds", i, field]),
            _ => path,
        })
        .collect();
    connection_paths.sort_by_key(Value::to_string);
    refused.sort_by_key(Value::to_string);
    assert_eq!(connection_paths, refused, "{connection}");
}

/// A refusal names the kind of the stored value, never the value itself.
#[tokio::test]
async fn no_refusal_quotes_the_stored_value() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };

    for query in [
        "{ kinds { int float string boolean id } }",
        "{ counters { n wide whole frac inner { m } } }",
    ] {
        let (response, _) = answer(&exec, query).await;
        let errors = response["errors"].to_string();
        assert!(response["errors"].as_array().is_some_and(|e| !e.is_empty()), "{response}");
        for stored in [
            "s3cr3t",
            "3000000000",
            "4294967296",
            "2.5",
            "1.5",
            "NaN",
            "1e400",
        ] {
            assert!(!errors.contains(stored), "`{stored}` reached an error: {errors}");
        }
    }
}

/// A read whose four scalars each hold their own kind is spliced as the database wrote it.
#[tokio::test]
async fn a_read_whose_values_are_each_of_their_own_kind_stays_raw() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };

    let (response, raw) = answer(&exec, "{ cleanKinds { int float string boolean } }").await;
    assert!(raw, "{response}");
    assert_eq!(
        response["data"]["cleanKinds"],
        json!([
            {"int": 7, "float": 1.50, "string": "x", "boolean": true},
            {"int": -2_147_483_648, "float": 2, "string": "", "boolean": false},
        ]),
        "{response}"
    );
    assert!(response.get("errors").is_none(), "{response}");
}

/// The projection read a `String` field with `->>`, which prints any stored JSON as text, so
/// an object a view nested under a `String` reached the client as its JSON text. Read as
/// stored, it is a field error (§ 3.5), the field `null`, on the projected read.
#[tokio::test]
async fn an_object_stored_under_a_string_is_a_field_error_on_the_projected_read() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };

    let row = KIND_CASES.iter().position(|(stored, _)| stored.starts_with('{')).unwrap();
    let (response, _) = answer(&exec, "{ kinds { string } }").await;
    assert_eq!(response["data"]["kinds"][row], json!({"string": null}), "{response}");
    assert!(
        error_paths(&response, "a `String`, and the stored value is an object")
            .contains(&(json!(["kinds", row, "string"]), true)),
        "{response}"
    );
}

/// A `where` and an `orderBy` on a `String` field read the stored value themselves, not the
/// projection, so reading the projected `String` as stored changes neither.
#[tokio::test]
async fn a_string_field_filters_and_sorts_as_text() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };

    let (filtered, _) =
        answer(&exec, r#"{ cleanKinds(where: { string: { eq: "x" } }) { int string } }"#).await;
    assert_eq!(filtered["data"]["cleanKinds"], json!([{"int": 7, "string": "x"}]), "{filtered}");
    let (sorted, _) =
        answer(&exec, "{ cleanKinds(orderBy: [{field: string, direction: ASC}]) { string } }")
            .await;
    assert_eq!(
        sorted["data"]["cleanKinds"],
        json!([{"string": ""}, {"string": "x"}]),
        "{sorted}"
    );
    let (sorted, _) =
        answer(&exec, "{ cleanKinds(orderBy: [{field: string, direction: DESC}]) { string } }")
            .await;
    assert_eq!(
        sorted["data"]["cleanKinds"],
        json!([{"string": "x"}, {"string": ""}]),
        "{sorted}"
    );
}

/// A cached read holds each of its rows by the text of its `id`, an integer's decimal text
/// included, so a write evicting the entity reaches the read. A direct read (REST, gRPC, an
/// export) takes the stored rows whole; a GraphQL read takes `id` from the projection.
#[tokio::test]
async fn a_cached_read_of_a_row_whose_id_is_an_integer_is_evicted_by_that_id() {
    if executor().await.is_none() {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    }
    let entity = fraiseql_core::cache::view_name_to_entity_type(KIND_CLEAN_VIEW).unwrap();
    for direct in [true, false] {
        let pg = fraiseql_test_support::postgres().await.unwrap();
        let adapter = PostgresAdapter::new(pg.url()).await.unwrap();
        let cache = QueryResultCache::new(CacheConfig::enabled());
        let cached = Arc::new(CachedDatabaseAdapter::new(adapter, cache, "id-v1".to_string()));
        let exec = Executor::new_with_relay(schema(), Arc::clone(&cached));
        let document = "{ cleanKinds { id } }";
        let response = if direct {
            let matcher = fraiseql_core::runtime::QueryMatcher::new(exec.public_schema().clone());
            let query_match = matcher.match_query(document, None).unwrap();
            exec.execute_query_direct(&query_match, None, None, None).await.unwrap()
        } else {
            exec.execute(document, None).await.unwrap()
        };
        assert!(response["data"]["cleanKinds"].is_array(), "{response}");
        cached.cache().run_pending_tasks();
        let evicted = cached.invalidate_by_entity(&entity, "1").unwrap();
        assert_eq!(evicted, 1, "direct: {direct}: {response}");
    }
}

/// An object whose stored `id` is an integer is refetched through `node` by the id a read
/// served it with, and `node` serves it with that same id: its decimal text.
#[tokio::test]
async fn an_integer_id_round_trips_through_node() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };
    let (listed, _) =
        answer(&exec, "{ cleanKinds(orderBy: [{field: int, direction: DESC}]) { id int } }").await;
    let first = &listed["data"]["cleanKinds"][0];
    assert_eq!(first, &json!({"id": "1", "int": 7}), "{listed}");
    let node_id = encode_node_id("CleanKind", first["id"].as_str().unwrap());
    let (refetched, _) = answer(
        &exec,
        &format!(r#"{{ node(id: "{node_id}") {{ id ... on CleanKind {{ int }} }} }}"#),
    )
    .await;
    assert_eq!(refetched["data"]["node"], *first, "{refetched}");
}

/// An interface field read with a plain selection answers each scalar its implementor
/// stores as the text the database stored: a `Decimal` keeps every digit, on the `Value`
/// path and raw, from a view and from a set-returning function, alone and in a list.
#[tokio::test]
async fn an_interface_field_answers_its_scalars_with_the_stored_text() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };
    let holder = json!({
        "balance": "98765432109876543.210",
        "units": "9007199254740993",
        "ref": "0b7e9f5c-1f0a-4c1e-9d3b-2a4f6c8e0d11",
        "since": "2026-11-22T10:15:30.123456",
        "name": "b",
    });
    let listed = json!([{
        "balance": "1.50",
        "units": "9007199254740995",
        "ref": "0b7e9f5c-1f0a-4c1e-9d3b-2a4f6c8e0d12",
        "since": "2026-01-02T03:04:05",
        "name": "b1",
    }, null]);
    let mut failures = Vec::new();
    for root in ["accounts", "accountRows"] {
        let query = format!(
            "{{ {root} {{ holder {{ balance units ref since name }} \
             holders {{ balance units ref since name }} }} }}"
        );
        let value = exec.execute(&query, None).await.unwrap_or_else(|e| panic!("{query}: {e}"));
        let (body, raw) = answer(&exec, &query).await;
        for (path, response) in [("value", &value), ("body", &body)] {
            let got = (column(response, root, "holder"), column(response, root, "holders"));
            let expected = (vec![holder.clone(), Value::Null], vec![listed.clone(), json!([])]);
            if got != expected {
                failures.push(format!(
                    "{query} ({path}, raw={raw})\n    got      {got:?}\n    expected {expected:?}"
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} read(s) failed:\n  {}",
        failures.len(),
        failures.join("\n  ")
    );
}

/// `query`, for `caller`, as the `Value` path answers it and as the body path does, each an
/// answer or its error's text.
async fn answers_for(exec: &Executor, query: &str, caller: &SecurityContext) -> [String; 2] {
    let value = exec
        .execute_operation_with_security(
            query,
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(caller.clone()),
            None,
        )
        .await
        .map_or_else(|e| format!("error: {e}"), |v| v.to_string());
    let body = exec
        .execute_operation_with_security_body(
            query,
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(caller.clone()),
            None,
        )
        .await
        .map_or_else(
            |e| format!("error: {e}"),
            |b| String::from_utf8_lossy(&b.into_bytes().unwrap()).into_owned(),
        );
    [value, body]
}

/// Each `(inline, written)` pair answered alike for `caller`, on both paths: `Err` naming
/// each pair that is not. `written` must be answered with data, unless `refused`.
async fn answered_alike(
    exec: &Executor,
    pairs: &[(&str, &str)],
    caller: &SecurityContext,
    refused: bool,
) -> Vec<String> {
    let mut failures = Vec::new();
    for (inline, written) in pairs {
        let expected = answers_for(exec, written, caller).await;
        let data = expected[0].starts_with("{\"data\":{") && !expected[0].contains("\"errors\"");
        if data == refused {
            failures.push(format!("{written}: the control answered {}", expected[0]));
            continue;
        }
        let got = answers_for(exec, inline, caller).await;
        if got != expected {
            failures.push(format!(
                "{inline}:\n    got      {got:?}\n    expected {expected:?} ({written})"
            ));
        }
    }
    failures
}

/// An inline fragment on the type a position holds, or on an interface that type implements,
/// selects on it (§ 6.3.2): at every root kind, it is answered as the same fields through a
/// named fragment are.
#[tokio::test]
async fn an_inline_fragment_on_the_type_is_answered_as_its_named_fragment_at_every_root() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };
    let pairs: &[(&str, &str)] = &[
        (
            "{ users { id ... on User { email } } }",
            "fragment F on User { email } query { users { id ...F } }",
        ),
        (
            "{ users { ... on Node { id } name } }",
            "fragment F on Node { id } query { users { ...F name } }",
        ),
        (
            "{ users { profile { ... on Profile { tier address { ... on Address { city } } } } } }",
            "fragment P on Profile { tier address { ...A } } fragment A on Address { city } \
             query { users { profile { ...P } } }",
        ),
        (
            r#"{ user(where: { name: { eq: "Alice" } }) { ... on User { name email } } }"#,
            r#"fragment F on User { name email } query { user(where: { name: { eq: "Alice" } }) { ...F } }"#,
        ),
        (
            "{ usersConnection(first: 2) { edges { node { id ... on User { email } } } } }",
            "fragment F on User { email } query { usersConnection(first: 2) { edges { node { id \
             ...F } } } }",
        ),
        (
            r#"{ users { ... on User { name } } user(where: { name: { eq: "Bob" } }) { ... on Node { id } } }"#,
            r#"fragment N on User { name } fragment I on Node { id } query { users { ...N } user(where: { name: { eq: "Bob" } }) { ...I } }"#,
        ),
        (
            "{ holdingRows { ... on Holding { label } } }",
            "fragment F on Holding { label } query { holdingRows { ...F } }",
        ),
    ];
    let failures = answered_alike(&exec, pairs, &principal(), false).await;
    assert!(
        failures.is_empty(),
        "{} pair(s) differ:\n  {}",
        failures.len(),
        failures.join("\n  ")
    );
}

/// A field inside `... on T` is the field: masked, refused or allowed by its scope and by
/// the field authorizer exactly as written directly, with the same error.
#[tokio::test]
async fn a_gated_field_inside_an_inline_fragment_is_gated_as_written_directly() {
    let masked = principal();
    let allowed = SecurityContext {
        roles: vec!["auditor".to_string()],
        ..principal()
    };
    let scoped: &[(&str, &str)] = &[
        ("{ users { name ... on User { secret } } }", "{ users { name secret } }"),
        (
            "{ users { ... on Node { ... on User { hidden: secret } } } }",
            "{ users { hidden: secret } }",
        ),
        (
            "{ users { profile { tier ... on Profile { zone } } } }",
            "{ users { profile { tier zone } } }",
        ),
    ];
    let mut refusing = masked_schema(true);
    for t in &mut refusing.types {
        for f in &mut t.fields {
            if f.requires_scope.is_some() {
                f.on_deny = FieldDenyPolicy::Reject;
            }
        }
    }
    let authorized: &[(&str, &str)] =
        &[("{ holdings { ... on Holding { label } } }", "{ holdings { label } }")];

    let mut failures = Vec::new();
    for (schema, refuses) in [(masked_schema(true), false), (refusing, true)] {
        let Some(exec) = executor_for(schema).await else {
            eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
            return;
        };
        failures.extend(answered_alike(&exec, scoped, &allowed, false).await);
        failures.extend(answered_alike(&exec, scoped, &masked, refuses).await);
    }
    let Some(exec) =
        Box::pin(executor_with_authorizer(gated_party_schema(FieldDenyPolicy::Mask, true))).await
    else {
        return;
    };
    for caller in [&allowed, &masked] {
        failures.extend(answered_alike(&exec, authorized, caller, false).await);
    }
    assert!(
        failures.is_empty(),
        "{} pair(s) differ:\n  {}",
        failures.len(),
        failures.join("\n  ")
    );
}

/// Keys a holder value carries that no selection below it asks for.
const HOLDER_NOTES: [&str; 2] = ["H-NOTE", "BR-NOTE"];

/// `holder { branch { name } }` of the first four holdings: a `Bank`, a `Fund`, a value of a
/// type that is not a member and one of no type.
fn branch_names() -> [Value; 4] {
    ["b", "f", "x", "n"].map(|name| json!({"branch": {"name": name}}))
}

/// An object read through a field of an interface answers the keys its selection asks for
/// and no other, from the view, the function and a Relay connection: below a value of a
/// member, of a type that is not one, and of no type alike.
#[tokio::test]
async fn an_object_below_an_interface_answers_only_its_selected_fields() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };
    let mut failures = Vec::new();
    for (query, root) in [
        ("{ holdings { holder { branch { name } } } }", "holdings"),
        ("{ holdingRows { holder { branch { name } } } }", "holdingRows"),
    ] {
        let response = exec.execute(query, None).await.unwrap();
        let got = column(&response, root, "holder");
        if got[..4] != branch_names()
            || got[4] != Value::Null
            || HOLDER_NOTES.iter().any(|n| response.to_string().contains(n))
        {
            failures.push(format!("{query}\n    got {got:?}"));
        }
        if let Err(differs) = as_the_value_path(&exec, query, &principal()).await {
            failures.push(differs);
        }
    }
    let query = "{ holdingsConnection { edges { node { holder { branch { name } } } } } }";
    let response = exec.execute(query, None).await.unwrap();
    let got = node_column(&response, "holdingsConnection", "holder");
    if got[..4] != branch_names() || HOLDER_NOTES.iter().any(|n| response.to_string().contains(n)) {
        failures.push(format!("{query}\n    got {got:?}"));
    }
    assert!(
        failures.is_empty(),
        "{} read(s) failed:\n  {}",
        failures.len(),
        failures.join("\n  ")
    );
}

/// An interface value read through inline fragments answers the fields its member's
/// fragment selects; a value of a type that is not a member, or of no type, answers `{}`.
#[tokio::test]
async fn an_interface_field_answers_the_fields_its_members_fragments_select() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };
    let query = "{ holdings { holder { ... on Bank { balance } ... on Fund { manager } } } }";
    let response = exec.execute(query, None).await.unwrap();
    assert_eq!(
        column(&response, "holdings", "holder"),
        vec![
            json!({"balance": "98765432109876543.210"}),
            json!({"manager": "m"}),
            json!({}),
            json!({}),
            Value::Null,
        ],
        "{response}"
    );
    as_the_value_path(&exec, query, &principal()).await.unwrap();
}

/// `__typename` at an interface answers the member its stored value names. A value that
/// names no member is answered as the interface, as a union's is, and never as a type that
/// is not a member.
#[tokio::test]
async fn typename_at_an_interface_is_the_member_its_value_names() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };
    let query = "{ holdings { holder { kind: __typename } } }";
    let response = exec.execute(query, None).await.unwrap();
    let kinds: Vec<Value> = column(&response, "holdings", "holder")
        .iter()
        .map(|h| h["kind"].clone())
        .collect();
    assert_eq!(kinds[..2], [json!("Bank"), json!("Fund")], "{response}");
    assert_eq!(kinds[2..4], [json!("Holder"), json!("Holder")], "{response}");
    as_the_value_path(&exec, query, &principal()).await.unwrap();
}

/// A `Decimal` field of an interface keeps the digits it was stored with.
#[tokio::test]
async fn a_decimal_field_of_an_interface_keeps_its_digits() {
    let Some(exec) = executor().await else {
        eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
        return;
    };
    let query = "{ holdings { holder { balance } } }";
    let response = exec.execute(query, None).await.unwrap();
    let got = column(&response, "holdings", "holder");
    assert_eq!(
        got[..2],
        [
            json!({"balance": "98765432109876543.210"}),
            json!({"balance": "1.50"})
        ],
        "{response}"
    );
    as_the_value_path(&exec, query, &principal()).await.unwrap();
}

/// [`schema`] with `Branch.code` needing `read:code`, which the `auditor` role grants,
/// denied by `on_deny`. With `policy`, `Holding.label` is policy-gated: the read takes the
/// stored documents.
fn gated_holder_schema(on_deny: FieldDenyPolicy, policy: bool) -> CompiledSchema {
    let mut schema = schema();
    for t in &mut schema.types {
        for f in &mut t.fields {
            match (t.name.as_str(), f.name.as_str()) {
                ("Branch", "code") => {
                    f.requires_scope = Some("read:code".to_string());
                    f.on_deny = on_deny;
                },
                ("Holding", "label") => f.authorize = policy,
                _ => {},
            }
        }
    }
    let mut security = SecurityConfig::new();
    security.add_role(RoleDefinition::new("auditor", vec!["read:code".to_string()]));
    schema.security = Some(security);
    schema
}

/// A gated field of an object read through a field of an interface stays out of reach of a
/// caller its gate denies: masked or refused by its scope, on the SQL-projected path and on
/// the stored documents a policy-gated root field makes the read take, below a value of a
/// member, of a type that is not one, and of no type alike.
#[tokio::test]
async fn a_gated_field_below_an_interface_stays_gated() {
    let masked = principal();
    let allowed = SecurityContext {
        roles: vec!["auditor".to_string()],
        ..principal()
    };
    let query = "{ holdings { label holder { branch { name code } } } }";
    let named = [("b", "BC-1"), ("f", "FC-2"), ("x", "XC-3"), ("n", "NC-4")];
    let open = named.map(|(name, code)| json!({"branch": {"name": name, "code": code}}));
    let shut = named.map(|(name, _)| json!({"branch": {"name": name, "code": null}}));
    let scope_mask = gated_holder_schema(FieldDenyPolicy::Mask, false);
    let scope_reject = gated_holder_schema(FieldDenyPolicy::Reject, false);
    let stored = gated_holder_schema(FieldDenyPolicy::Mask, true);
    // (case, schema, caller, the first four holders, or `None` for a refusal)
    let cases: [(&str, &CompiledSchema, &SecurityContext, Option<&[Value; 4]>); 6] = [
        ("mask, allowed", &scope_mask, &allowed, Some(&open)),
        ("mask, masked", &scope_mask, &masked, Some(&shut)),
        ("reject, allowed", &scope_reject, &allowed, Some(&open)),
        ("reject, refused", &scope_reject, &masked, None),
        ("stored, allowed", &stored, &allowed, Some(&open)),
        ("stored, masked", &stored, &masked, Some(&shut)),
    ];
    let mut failures = Vec::new();
    for (name, schema, caller, expected) in cases {
        let Some(exec) = Box::pin(executor_with_authorizer(schema.clone())).await else {
            eprintln!("SKIP: no PostgreSQL (set DATABASE_URL)");
            return;
        };
        let value = exec
            .execute_operation_with_security(
                query,
                None,
                &fraiseql_core::security::AdmittedCaller::for_test(caller.clone()),
                None,
            )
            .await;
        match (value, expected) {
            (Ok(response), Some(holders)) => {
                let got = column(&response, "holdings", "holder");
                if got[..4] != holders[..]
                    || HOLDER_NOTES.iter().any(|n| response.to_string().contains(n))
                {
                    failures.push(format!("{name}: {response}"));
                }
            },
            (Err(fraiseql_core::error::FraiseQLError::Authorization { .. }), None) => {},
            (got, _) => failures.push(format!("{name}: {got:?}")),
        }
        if let Err(differs) = as_the_value_path(&exec, query, caller).await {
            failures.push(format!("{name}: {differs}"));
        }
    }
    assert!(
        failures.is_empty(),
        "{} read(s) failed:\n  {}",
        failures.len(),
        failures.join("\n  ")
    );
}
