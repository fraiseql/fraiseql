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

/// An authored schema: `items` is public, `dueReport` is for functions; `extra` is
/// spliced into `dueReport`.
fn authored(extra: &str) -> String {
    format!(
        r#"{{
    "types": [{{"name": "Item", "fields": [{{"name": "id", "type": "ID", "nullable": false}}]}}],
    "queries": [
        {{"name": "items", "return_type": "Item", "returns_list": true, "sql_source": "v_item"}},
        {{"name": "dueReport", "return_type": "Item", "returns_list": true, "sql_source": "v_due",
          "expose": "functions"{extra}}}
    ]
}}"#
    )
}

fn compile(schema: &str) -> (bool, String, std::path::PathBuf, TempDir) {
    let dir = TempDir::new().unwrap();
    let input = dir.path().join("schema.json");
    let output = dir.path().join("schema.compiled.json");
    fs::write(&input, schema).unwrap();
    let run = Command::new(env!("CARGO_BIN_EXE_fraiseql-cli"))
        .current_dir(dir.path())
        .arg("compile")
        .arg(&input)
        .arg("-o")
        .arg(&output)
        .output()
        .unwrap();
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    (run.status.success(), log, output, dir)
}

/// The compiled artifact carries the operation's audience as authored.
#[test]
fn compile_writes_a_function_only_query_for_functions() {
    let (ok, log, output, _dir) = compile(&authored(""));
    assert!(ok, "compile failed:\n{log}");
    let compiled: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(output).unwrap()).unwrap();
    let due = compiled["queries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|q| q["name"] == "dueReport")
        .unwrap();
    assert_eq!(due["expose"], "functions");
}

/// A client surface on a function-only query fails the compile, naming the query.
#[test]
fn compile_refuses_a_response_cache_on_a_function_only_query() {
    let (ok, log, _, _dir) = compile(&authored(r#", "cache_ttl_seconds": 60"#));
    assert!(!ok, "compiled:\n{log}");
    assert!(log.contains("`dueReport`") && log.contains("cache_ttl_seconds"), "{log}");
}

/// A TOML-only project: `fraiseql compile fraiseql.toml` carries each `[queries.*]` and
/// `[mutations.*]` table's audience into the compiled schema.
#[test]
fn compile_writes_a_toml_function_only_operation_for_functions() {
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("fraiseql.toml"),
        r#"
[project]
name = "app"

[types.Item]
sql_source = "v_item"

[types.Item.fields.id]
type = "ID"

[queries.items]
return_type = "Item"
return_array = true
sql_source = "v_item"

[queries.dueReport]
return_type = "Item"
sql_source = "v_due"
expose = "functions"

[mutations.settleDue]
return_type = "Item"
sql_source = "fn_settle_due"
operation = "UPDATE"
expose = "functions"
"#,
    )
    .unwrap();
    let run = Command::new(env!("CARGO_BIN_EXE_fraiseql-cli"))
        .current_dir(dir.path())
        .args(["compile", "fraiseql.toml", "-o", "schema.compiled.json"])
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "compile failed:\n{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let compiled: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dir.path().join("schema.compiled.json")).unwrap())
            .unwrap();
    let audience = |list: &str, name: &str| {
        compiled[list].as_array().unwrap().iter().find(|o| o["name"] == name).unwrap()["expose"]
            .clone()
    };
    assert_eq!(audience("queries", "dueReport"), "functions");
    assert_eq!(audience("mutations", "settleDue"), "functions");
    assert_eq!(audience("queries", "items"), serde_json::Value::Null);
}

/// A function running as a global identity that declares a public mutation compiles,
/// and the compile report warns, naming the function and the mutation.
#[test]
fn compile_warns_when_a_global_identity_calls_a_public_mutation() {
    let schema = r#"{
    "types": [{"name": "Item", "fields": [{"name": "id", "type": "ID", "nullable": false}]}],
    "queries": [
        {"name": "items", "return_type": "Item", "returns_list": true, "sql_source": "v_item"}
    ],
    "mutations": [
        {"name": "enqueueDueInvoices", "return_type": "Item", "sql_source": "fn_enqueue",
         "operation": "insert", "arguments": []}
    ],
    "functions": [
        {"name": "nightly_invoices", "trigger": "cron:0 3 * * *", "runtime": "Deno",
         "run_as": {"roles": ["billing"]}, "operations": ["enqueueDueInvoices"]}
    ]
}"#;
    let (ok, log, _, _dir) = compile(schema);
    assert!(ok, "a warning must not fail the compile:\n{log}");
    assert!(
        log.contains(
            "function \"nightly_invoices\" runs as a global identity and calls mutation \
             \"enqueueDueInvoices\", which clients can also call"
        ),
        "{log}"
    );
}
