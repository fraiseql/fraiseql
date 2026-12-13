//! A period's flag fields, checked where every artifact loads.
//!
//! A flag field carries its period: the stored keys it is computed from and the zone a row
//! without one is read in. Its date keys and its zone reach the read's SQL, so a declaration
//! the read cannot compute is refused at load, naming the flag and what is wrong. Each test
//! changes one declaration of a schema that loads.
#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable

use serde_json::{Value, json};

use super::schema::CompiledSchema;

/// A period's declaration as the flag `flag` carries it.
fn period(flag: &str) -> Value {
    json!({
        "name": "period",
        "flag": flag,
        "start": "start_date",
        "end": "end_date",
        "zone": "time_zone",
        "default_zone": "Asia/Kolkata",
        "exclude_when": "cancelled"
    })
}

/// A `Booking` with a period and its three flags, and a query returning it.
fn schema() -> Value {
    json!({
        "types": [{
            "name": "Booking", "sql_source": "v_booking",
            "fields": [
                {"name": "id", "field_type": "ID"},
                {"name": "start_date", "field_type": "Date"},
                {"name": "end_date", "field_type": "Date", "nullable": true},
                {"name": "time_zone", "field_type": "String", "nullable": true},
                {"name": "cancelled", "field_type": "Boolean", "nullable": true},
                {"name": "isCurrent", "field_type": "Boolean", "period": period("current")},
                {"name": "isPast", "field_type": "Boolean", "period": period("past")},
                {"name": "isFuture", "field_type": "Boolean", "period": period("future")}
            ]
        }],
        "queries": [{
            "name": "bookings", "return_type": "Booking", "returns_list": true,
            "sql_source": "v_booking"
        }]
    })
}

fn load(schema: &Value) -> Result<CompiledSchema, String> {
    CompiledSchema::from_json(&schema.to_string(), false).map_err(|e| e.to_string())
}

/// The error loading `schema` after `change`, which must refuse it.
fn refused(change: impl FnOnce(&mut Value)) -> String {
    let mut schema = schema();
    change(&mut schema);
    match load(&schema) {
        Ok(_) => panic!("the schema loads; it should be refused: {}", schema["types"][0]),
        Err(err) => err,
    }
}

/// The flag field `name` of `Booking`.
fn flag<'a>(schema: &'a mut Value, name: &str) -> &'a mut Value {
    schema["types"][0]["fields"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|f| f["name"] == name)
        .unwrap()
}

#[test]
fn a_period_with_its_three_flags_loads_and_keeps_its_declaration() {
    let loaded = load(&schema()).expect("the schema loads");
    let flag = loaded.types[0].fields.iter().find(|f| f.name == "isCurrent").unwrap();
    let round_trip = serde_json::to_value(flag).unwrap();
    assert_eq!(round_trip["period"], period("current"), "{round_trip}");
}

#[test]
fn a_flag_that_is_not_a_non_null_boolean_is_refused() {
    let err = refused(|s| flag(s, "isPast")["field_type"] = json!("String"));
    assert!(err.contains("Booking.isPast") && err.contains("Boolean!"), "{err}");
    let err = refused(|s| flag(s, "isPast")["nullable"] = json!(true));
    assert!(err.contains("Booking.isPast") && err.contains("Boolean!"), "{err}");
}

#[test]
fn a_date_key_that_is_not_a_date_field_of_the_type_is_refused() {
    let err = refused(|s| flag(s, "isCurrent")["period"]["start"] = json!("starts_on"));
    assert!(err.contains("Booking.isCurrent") && err.contains("`starts_on`"), "{err}");
    let err = refused(|s| flag(s, "isCurrent")["period"]["end"] = json!("time_zone"));
    assert!(err.contains("`time_zone`") && err.contains("Date"), "{err}");
}

#[test]
fn a_zone_key_that_is_not_a_string_field_and_an_exclusion_that_is_not_a_boolean_are_refused() {
    let err = refused(|s| flag(s, "isFuture")["period"]["zone"] = json!("start_date"));
    assert!(err.contains("Booking.isFuture") && err.contains("String"), "{err}");
    let err = refused(|s| flag(s, "isFuture")["period"]["exclude_when"] = json!("end_date"));
    assert!(err.contains("Booking.isFuture") && err.contains("Boolean"), "{err}");
}

/// The default zone is written into the read's SQL: only a zone the time-zone database
/// knows by that exact name loads.
#[test]
fn an_unknown_or_malformed_default_zone_is_refused() {
    for zone in ["Mars/Olympus_Mons", "", "UTC'; SELECT 1; --"] {
        let err = refused(|s| flag(s, "isCurrent")["period"]["default_zone"] = json!(zone));
        assert!(
            err.contains("Booking.isCurrent") && err.contains("default zone"),
            "{zone}: {err}"
        );
    }
}

/// The flags of one period are computed from one declaration: a flag that disagrees with its
/// siblings, or a second flag of the same kind, is refused.
#[test]
fn the_flags_of_one_period_share_one_declaration() {
    let err = refused(|s| flag(s, "isPast")["period"]["zone"] = Value::Null);
    assert!(err.contains("period `period`") && err.contains("Booking"), "{err}");
    let err = refused(|s| flag(s, "isPast")["period"]["flag"] = json!("current"));
    assert!(err.contains("period `period`") && err.contains("current"), "{err}");
}

/// The schema of [`schema`], with a `Guest` holding a `Booking`, a `Plain` type holding
/// none, and a union of the two kinds.
fn reaching_schema() -> Value {
    let mut schema = schema();
    let types = schema["types"].as_array_mut().unwrap();
    types.push(json!({
        "name": "Guest", "sql_source": "v_guest",
        "fields": [
            {"name": "id", "field_type": "ID"},
            {"name": "stays", "field_type": {"List": {"item": {"Object": "Booking"}}}}
        ]
    }));
    types.push(json!({
        "name": "Plain", "sql_source": "v_plain",
        "fields": [{"name": "id", "field_type": "ID"}]
    }));
    schema["unions"] = json!([
        {"name": "Either", "member_types": ["Plain", "Booking"]},
        {"name": "Neither", "member_types": ["Plain"]}
    ]);
    schema
}

/// A document reaches a period through its own flag, a nested object's, or a union
/// member's; one that holds none, at any depth, does not.
#[test]
fn a_type_reaches_a_period_through_its_fields_and_its_members() {
    let schema = load(&reaching_schema()).unwrap();
    let reaches = |name| crate::runtime::period::reaches_period(&schema, name);
    assert!(reaches("Booking"));
    assert!(reaches("Guest"), "a list of `Booking`s holds its flags");
    assert!(reaches("Either"), "a union member holds them");
    assert!(!reaches("Plain"));
    assert!(!reaches("Neither"));
    assert!(!reaches("Unknown"));
    assert!(crate::runtime::period::declares_periods(&schema));
}

/// The answer is kept once asked, so a schema changed after it answers for itself: a
/// clone, and a schema re-indexed as a direct change is documented to be.
#[test]
fn a_changed_schema_answers_for_its_own_periods() {
    let mut schema = load(&reaching_schema()).unwrap();
    assert!(crate::runtime::period::reaches_period(&schema, "Guest"));

    let mut clone = schema.clone();
    clone.types.retain(|t| t.name != "Booking");
    assert!(
        !crate::runtime::period::reaches_period(&clone, "Guest"),
        "the clone has no `Booking` to reach"
    );
    assert!(
        crate::runtime::period::reaches_period(&schema, "Guest"),
        "the original still does"
    );

    for td in &mut schema.types {
        td.fields.retain(|f| f.period.is_none());
    }
    schema.build_indexes();
    assert!(!crate::runtime::period::reaches_period(&schema, "Booking"));
    assert!(!crate::runtime::period::declares_periods(&schema));
}
