//! A type's periods compile to their flag fields.
//!
//! A type declares a period by the stored keys of its start, end, zone and exclusion; the
//! compiler adds its three flags (`isCurrent`, `isPast`, `isFuture` unless renamed) as
//! `Boolean!` fields carrying the period, with the project's default zone
//! (`[periods] default_zone`) resolved into each. A flag whose name another field or flag of
//! the type already has is refused, naming both declarations.
#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable

use fraiseql_core::schema::{CompiledSchema, FieldType, PeriodFlagKind};
use serde_json::{Value, json};

use super::SchemaConverter;
use crate::schema::intermediate::IntermediateSchema;

/// A `Booking` declaring `periods`, in a project whose default zone is `default_zone`.
fn document(periods: &Value, default_zone: Option<&str>) -> Value {
    let mut doc = json!({
        "version": "2.0.0",
        "types": [{
            "name": "Booking",
            "sql_source": "v_booking",
            "fields": [
                {"name": "id", "type": "ID", "nullable": false},
                {"name": "start_date", "type": "Date", "nullable": false},
                {"name": "end_date", "type": "Date", "nullable": true},
                {"name": "time_zone", "type": "String", "nullable": true},
                {"name": "cancelled", "type": "Boolean", "nullable": true}
            ],
            "periods": periods
        }]
    });
    if let Some(zone) = default_zone {
        doc["periods"] = json!({ "default_zone": zone });
    }
    doc
}

fn convert(doc: Value) -> Result<CompiledSchema, String> {
    let intermediate: IntermediateSchema =
        serde_json::from_value(doc).map_err(|e| format!("parse: {e}"))?;
    SchemaConverter::convert(intermediate).map_err(|e| format!("{e:#}"))
}

fn stay() -> Value {
    json!({
        "name": "stay",
        "start": "start_date",
        "end": "end_date",
        "zone": "time_zone",
        "exclude_when": "cancelled"
    })
}

#[test]
fn a_period_compiles_to_its_three_flags_with_the_default_zone() {
    let compiled = convert(document(&json!([stay()]), Some("Asia/Kolkata")))
        .unwrap_or_else(|e| panic!("compiles: {e}"));
    let booking = &compiled.types[0];
    for (name, kind) in [
        ("isCurrent", PeriodFlagKind::Current),
        ("isPast", PeriodFlagKind::Past),
        ("isFuture", PeriodFlagKind::Future),
    ] {
        let flag = booking
            .fields
            .iter()
            .find(|f| f.name == name)
            .unwrap_or_else(|| panic!("`{name}` is compiled"));
        assert_eq!(flag.field_type, FieldType::Boolean, "{name}");
        assert!(!flag.nullable, "{name} is non-null");
        let period = flag.period.as_ref().unwrap_or_else(|| panic!("{name} carries its period"));
        assert_eq!(period.flag, kind, "{name}");
        assert_eq!(period.name, "stay");
        assert_eq!(period.start, "start_date");
        assert_eq!(period.end.as_deref(), Some("end_date"));
        assert_eq!(period.zone.as_deref(), Some("time_zone"));
        assert_eq!(period.exclude_when.as_deref(), Some("cancelled"));
        assert_eq!(period.default_zone, "Asia/Kolkata");
    }
}

#[test]
fn a_period_names_its_flags() {
    let mut period = stay();
    period["flags"] = json!({ "current": "isActive", "past": "hasEnded", "future": "isUpcoming" });
    let compiled = convert(document(&json!([period]), Some("UTC")))
        .unwrap_or_else(|e| panic!("compiles: {e}"));
    let names: Vec<&str> = compiled.types[0]
        .fields
        .iter()
        .filter(|f| f.period.is_some())
        .map(|f| f.name.as_str())
        .collect();
    assert_eq!(names, ["isActive", "hasEnded", "isUpcoming"]);
}

/// Without a default zone, a row with no zone has no "today": the project declares one.
#[test]
fn a_period_in_a_project_without_a_default_zone_is_refused() {
    let err = convert(document(&json!([stay()]), None)).expect_err("refused");
    assert!(
        err.contains("Booking") && err.contains("stay") && err.contains("[periods] default_zone"),
        "{err}"
    );
}

#[test]
fn an_unknown_default_zone_is_refused() {
    let err = convert(document(&json!([stay()]), Some("Mars/Olympus_Mons"))).expect_err("refused");
    assert!(err.contains("Mars/Olympus_Mons") && err.contains("default_zone"), "{err}");
}

/// A flag named like a field of the type: both declarations are named.
#[test]
fn a_flag_named_like_a_field_is_refused_naming_both() {
    let mut period = stay();
    period["flags"] = json!({ "current": "cancelled" });
    let err = convert(document(&json!([period]), Some("UTC"))).expect_err("refused");
    assert!(
        err.contains("Booking.periods[0]")
            && err.contains("`current` flag `cancelled`")
            && err.contains("Booking.fields[4]"),
        "{err}"
    );
}

/// Two periods on one type: their flags need names of their own.
#[test]
fn two_periods_with_the_same_flag_names_are_refused_naming_both() {
    let mut billing = stay();
    billing["name"] = json!("billing");
    let err = convert(document(&json!([stay(), billing]), Some("UTC"))).expect_err("refused");
    assert!(
        err.contains("Booking.periods[1]")
            && err.contains("`current` flag `isCurrent`")
            && err.contains("Booking.periods[0]"),
        "{err}"
    );
}

#[test]
fn two_periods_with_one_name_are_refused() {
    let mut again = stay();
    again["flags"] = json!({ "current": "a", "past": "b", "future": "c" });
    let err = convert(document(&json!([stay(), again]), Some("UTC"))).expect_err("refused");
    assert!(err.contains("Booking.periods[1]") && err.contains("`stay`"), "{err}");
}
