#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable
//! The CLI tools that work on the whole compiled schema see the operations only functions
//! call, and what only they reach.
//!
//! A function's query reads its view like any other, so the tools that generate and check
//! the database objects behind a schema must not lose a type only such an operation
//! returns.
//!
//! **Execution engine:** none · **Infrastructure:** none · **Parallelism:** safe

use std::{fs, process::Command};

use tempfile::TempDir;

/// `items` is public; `hiddenReport` is for functions and is the only reader of
/// `HiddenResult`.
const COMPILED_SCHEMA: &str = r#"{
    "types": [
        {"name": "Item", "sql_source": "v_item", "fields": [{"name": "id", "field_type": "ID"}]},
        {"name": "HiddenResult", "sql_source": "v_hidden",
         "fields": [{"name": "id", "field_type": "ID"}]}
    ],
    "queries": [
        {"name": "items", "return_type": "Item", "returns_list": true, "sql_source": "v_item"},
        {"name": "hiddenReport", "return_type": "HiddenResult", "sql_source": "v_hidden",
         "expose": "functions"}
    ]
}"#;

#[test]
fn generate_views_finds_a_type_only_a_function_only_query_returns() {
    let dir = TempDir::new().unwrap();
    let schema = dir.path().join("schema.compiled.json");
    let output = dir.path().join("tv_hidden.sql");
    fs::write(&schema, COMPILED_SCHEMA).unwrap();
    let run = Command::new(env!("CARGO_BIN_EXE_fraiseql-cli"))
        .arg("generate-views")
        .arg("-s")
        .arg(&schema)
        .args(["-e", "HiddenResult", "--view", "tv_hidden", "-o"])
        .arg(&output)
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "generate-views failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(fs::read_to_string(&output).unwrap().contains("v_hidden"));
}
