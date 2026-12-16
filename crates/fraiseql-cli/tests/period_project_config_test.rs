#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable
//! `[periods]` in `fraiseql.toml` beside an SDK `schema.json`, through the real binary: the
//! default zone reaches every flag a type's periods compile to, and a period in a project
//! without one is refused.
//!
//! **Execution engine:** none · **Infrastructure:** none · **Parallelism:** safe

use std::{fs, process::Command};

use serde_json::{Value, json};
use tempfile::TempDir;

/// A `Booking` with one period, and its list query.
fn document() -> Value {
    json!({
        "types": [{
            "name": "Booking", "sql_source": "v_booking",
            "fields": [
                {"name": "id", "type": "ID", "nullable": false},
                {"name": "start_date", "type": "Date", "nullable": false},
                {"name": "end_date", "type": "Date", "nullable": true},
                {"name": "time_zone", "type": "String", "nullable": true}
            ],
            "periods": [{"name": "stay", "start": "start_date", "end": "end_date",
                         "zone": "time_zone"}]
        }],
        "queries": [{"name": "bookings", "return_type": "Booking", "returns_list": true,
                     "sql_source": "v_booking"}],
        "mutations": []
    })
}

/// Compile the document beside a `fraiseql.toml` holding `section`: whether it succeeded,
/// its output, and the compiled schema.
fn compile(section: &str) -> (bool, String, Value) {
    compile_document(&document(), section)
}

/// [`compile`], of `document`.
fn compile_document(document: &Value, section: &str) -> (bool, String, Value) {
    let (ok, log, _, schema) = compile_with(document, section, &[]);
    (ok, log, schema)
}

/// [`compile_document`], with `extra` arguments to `compile`.
/// Compiles `document` under `section`: whether it compiled, its stdout and stderr together,
/// its stdout alone, and the compiled schema.
fn compile_with(document: &Value, section: &str, extra: &[&str]) -> (bool, String, String, Value) {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("schema.json"), document.to_string()).unwrap();
    fs::write(
        dir.path().join("fraiseql.toml"),
        format!("{section}\n[project]\nname = \"app\"\n"),
    )
    .unwrap();
    let out = dir.path().join("schema.compiled.json");
    let result = Command::new(env!("CARGO_BIN_EXE_fraiseql-cli"))
        .args(["compile", "schema.json", "--output", out.to_str().unwrap()])
        .args(extra)
        .current_dir(dir.path())
        .output()
        .unwrap();
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    let schema = fs::read_to_string(&out)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null);
    (
        result.status.success(),
        log,
        String::from_utf8_lossy(&result.stdout).into_owned(),
        schema,
    )
}

#[test]
fn the_default_zone_reaches_every_flag() {
    let (ok, log, schema) = compile("[periods]\ndefault_zone = \"Pacific/Chatham\"\n");
    assert!(ok, "{log}");
    let flags: Vec<(&str, &str)> = schema["types"][0]["fields"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f.get("period").is_some())
        .map(|f| (f["name"].as_str().unwrap(), f["period"]["default_zone"].as_str().unwrap()))
        .collect();
    assert_eq!(
        flags,
        [
            ("isCurrent", "Pacific/Chatham"),
            ("isPast", "Pacific/Chatham"),
            ("isFuture", "Pacific/Chatham")
        ],
        "{schema}"
    );
}

#[test]
fn a_period_without_the_section_is_refused() {
    let (ok, log, _) = compile("");
    assert!(!ok, "compiles without [periods]: {log}");
    assert!(log.contains("[periods] default_zone") && log.contains("stay"), "{log}");
}

/// A read with period flags is never cached: a query over one declaring a TTL is refused,
/// by name, at compile; the same query without it compiles.
#[test]
fn a_cache_ttl_on_a_read_with_period_flags_is_refused() {
    let section = "[periods]\ndefault_zone = \"UTC\"\n";
    let mut cached = document();
    cached["queries"][0]["cache_ttl_seconds"] = json!(60);
    let (ok, log, _) = compile_document(&cached, section);
    assert!(!ok, "compiled: {log}");
    assert!(
        log.contains("`bookings`") && log.contains("cache_ttl_seconds") && log.contains("period"),
        "{log}"
    );
    let (ok, log, _) = compile_document(&document(), section);
    assert!(ok, "{log}");
}

/// No index serves a `where` on a period flag: today is each row's own date, and the
/// stored dates' cast is not immutable. `compile`, and `compile --check`, say so for each
/// period, name the stored dates an indexed filter reads, and print no index for it. The
/// report ends compile's stdout.
#[test]
fn compile_says_no_index_serves_a_filter_on_a_period_flag() {
    for extra in [&[][..], &["--check"][..]] {
        let (ok, log, stdout, _) =
            compile_with(&document(), "[periods]\ndefault_zone = \"UTC\"\n", extra);
        assert!(ok, "{extra:?}: {log}");
        let Some((_, tail)) = stdout.split_once("\nPeriod flags (") else {
            panic!("{extra:?}: no period report: {log}");
        };
        let report = format!("Period flags ({tail}");
        assert_eq!(
            report.trim_end(),
            "Period flags (computed when a row is read; a filter on one reads every row):\n  \
         Booking.stay on v_booking: a `where` on isCurrent, isPast or isFuture reads every \
         row; no index serves it. Filter on start_date or end_date for an indexed read.",
            "{extra:?}: {log}"
        );
        assert!(!report.contains("CREATE INDEX"), "{extra:?}: {log}");
    }
}
