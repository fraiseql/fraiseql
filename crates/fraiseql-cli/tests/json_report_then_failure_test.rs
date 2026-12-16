#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable
//! A command that writes its own `--json` report and then fails leaves that report as the
//! one JSON document on stdout: the runner's error document does not follow it there.
//!
//! `fraiseql migrate` runs `confiture`, which writes its JSON report to the same stdout and
//! exits non-zero when the verb fails (`status` with migrations pending, `validate` with a
//! file it refuses). Here a stand-in `confiture` on `PATH` does just that for `migrate
//! validate`, which needs no database, so the shape is held without one or the real tool;
//! the postgres leg's `migrate_against_confiture` holds `status` against both.
//!
//! **Execution engine:** none · **Infrastructure:** none · **Parallelism:** safe
#![cfg(unix)]

use std::{fs, os::unix::fs::PermissionsExt, process::Command};

use serde_json::Value;
use tempfile::TempDir;

/// The report the stand-in prints for every verb but `--version`.
const REPORT: &str = r#"{"valid": false, "errors": ["20260101000000_probe.up.sql"]}"#;

/// `fraiseql --json migrate validate` against a stand-in `confiture` that prints [`REPORT`]
/// and exits 1.
fn validate_refused() -> std::process::Output {
    let dir = TempDir::new().unwrap();
    let bin = dir.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let confiture = bin.join("confiture");
    fs::write(
        &confiture,
        format!(
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'confiture 0.0.0'; exit 0; fi\n\
             printf '%s\\n' '{REPORT}'\nexit 1\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&confiture, fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir(dir.path().join("migrations")).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    Command::new(env!("CARGO_BIN_EXE_fraiseql-cli"))
        .args(["--json", "migrate", "validate", "--dir", "migrations"])
        .current_dir(dir.path())
        .env("PATH", path)
        .env_remove("DATABASE_URL")
        .output()
        .unwrap()
}

#[test]
fn a_failing_command_that_printed_its_json_report_leaves_it_alone_on_stdout() {
    let out = validate_refused();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let report: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!("stdout is not one JSON document ({e}):\n{stdout}\nstderr:\n{stderr}")
    });
    assert_eq!(report, serde_json::from_str::<Value>(REPORT).unwrap(), "{stdout}");
}

/// The failure is still reported, as the error document, on stderr.
#[test]
fn the_error_document_of_that_failure_is_on_stderr() {
    let out = validate_refused();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let error: Value = stderr
        .lines()
        .find_map(|line| {
            serde_json::from_str::<Value>(line).ok().filter(|v| v.get("error").is_some())
        })
        .unwrap_or_else(|| panic!("no error document on stderr:\n{stderr}"));
    assert_eq!(
        error["error"]["message"],
        "Migration validation failed. Check the output above for details.",
        "{error}"
    );
    assert_eq!(error["error"]["code"], 1, "{error}");
}

/// A command that prints text whatever `--json` says keeps stdout to that text when it
/// fails: its error document goes to stderr, as it did before the error moved to stdout for
/// the commands that speak `--json`. `init` prints its first line, then cannot create the
/// project under a path that is a file.
#[test]
fn a_command_that_does_not_speak_json_keeps_its_error_off_stdout() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("taken"), "").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_fraiseql-cli"))
        .args(["--json", "init", "taken/app", "--no-git"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(stdout, "Creating FraiseQL project: taken/app\n", "stderr:\n{stderr}");
    let error: Value = stderr
        .lines()
        .find_map(|line| {
            serde_json::from_str::<Value>(line).ok().filter(|v| v.get("error").is_some())
        })
        .unwrap_or_else(|| panic!("no error document on stderr:\n{stderr}"));
    assert_eq!(error["error"]["code"], 1, "{error}");
}

/// `compile` speaks `--json`, but once it has printed its success text the run's stdout is
/// that text: a later `--emit-ddl` failure's error document goes to stderr.
#[test]
fn a_failure_after_compile_printed_its_text_keeps_the_error_off_stdout() {
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("schema.json"),
        r#"{"types": [{"name": "Order", "sql_source": "v_order",
                       "fields": [{"name": "id", "type": "ID", "nullable": false}]}],
            "queries": [{"name": "orders", "return_type": "Order", "returns_list": true,
                         "sql_source": "v_order"}]}"#,
    )
    .unwrap();
    fs::write(dir.path().join("taken"), "").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_fraiseql-cli"))
        .args([
            "--json",
            "compile",
            "schema.json",
            "--output",
            "schema.compiled.json",
            "--emit-ddl",
            "taken",
        ])
        .current_dir(dir.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stdout.starts_with("✓ Schema compiled successfully"), "{stdout}");
    assert!(!stdout.contains("\"error\""), "the error document is on stdout:\n{stdout}");
    assert!(
        stderr.lines().any(|line| {
            serde_json::from_str::<Value>(line).is_ok_and(|v| v.get("error").is_some())
        }),
        "no error document on stderr:\n{stderr}"
    );
}

/// `run` speaks `--json` for a refusal before it starts, but once it has printed its
/// banner, stdout is that text: a later failure's error document goes to stderr. A database
/// URL of a scheme it does not serve is refused after the banner, with no database reached.
#[cfg(feature = "run-server")]
#[test]
fn a_failure_after_run_printed_its_banner_keeps_the_error_off_stdout() {
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("schema.json"),
        r#"{"types": [{"name": "Order", "sql_source": "v_order",
                       "fields": [{"name": "id", "type": "ID", "nullable": false}]}],
            "queries": [{"name": "orders", "return_type": "Order", "returns_list": true,
                         "sql_source": "v_order"}]}"#,
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_fraiseql-cli"))
        .args([
            "--json",
            "run",
            "schema.json",
            "--database",
            "mysql://localhost/app",
        ])
        .current_dir(dir.path())
        .env_remove("DATABASE_URL")
        .env_remove("FRAISEQL_DATABASE_URL")
        .env_remove("FRAISEQL_CONFIG")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_ne!(out.status.code(), Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stdout.starts_with("FraiseQL\n"), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(!stdout.contains("\"error\""), "the error document is on stdout:\n{stdout}");
    assert!(
        stderr.lines().any(|line| {
            serde_json::from_str::<Value>(line).is_ok_and(|v| v.get("error").is_some())
        }),
        "no error document on stderr:\n{stderr}"
    );
}
