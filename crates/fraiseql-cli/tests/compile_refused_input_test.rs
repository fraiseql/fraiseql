#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable
//! A refused schema, through the real binary: every error `compile` finds in one run, each
//! as a diagnostic with a stable code, a path, a message and a suggestion.
//!
//! A refused schema and a refused configuration are both refused input. They exit 2, and
//! under `--json` stdout holds one JSON document and nothing else, so one assertion
//! ([`refused_input`]) reads both.
//!
//! **Execution engine:** none · **Infrastructure:** none · **Parallelism:** safe

use std::{fs, process::Command};

use serde_json::{Value, json};
use tempfile::TempDir;

/// The schema an SDK emits: one type and its list query.
fn document() -> Value {
    json!({
        "types": [{"name": "Order", "sql_source": "v_order",
                   "fields": [{"name": "id", "type": "ID", "nullable": false}]}],
        "queries": [{"name": "orders", "return_type": "Order", "returns_list": true,
                     "sql_source": "v_order"}]
    })
}

/// [`document`] with three errors that do not depend on each other: a query named twice,
/// a query returning a type nobody declared, and a query whose view name is not an
/// identifier.
fn document_with_three_errors() -> Value {
    let mut document = document();
    document["queries"] = json!([
        {"name": "orders", "return_type": "Order", "returns_list": true,
         "sql_source": "v_order"},
        {"name": "orders", "return_type": "Order", "returns_list": true,
         "sql_source": "v_order"},
        {"name": "order", "return_type": "Ordr", "returns_list": false,
         "sql_source": "v_order"},
        {"name": "order_lines", "return_type": "Order", "returns_list": true,
         "sql_source": "v_order; drop table x"},
    ]);
    document
}

struct Run {
    code:   Option<i32>,
    stdout: String,
    stderr: String,
}

/// `fraiseql [--json] compile schema.json` in a directory holding `document` and, when
/// given, a `fraiseql.toml` of `toml`.
fn compile(document: &Value, toml: Option<&str>, json: bool) -> Run {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("schema.json"), document.to_string()).unwrap();
    if let Some(toml) = toml {
        fs::write(dir.path().join("fraiseql.toml"), toml).unwrap();
    }
    let mut command = Command::new(env!("CARGO_BIN_EXE_fraiseql-cli"));
    if json {
        command.arg("--json");
    }
    let out = command
        .args(["compile", "schema.json", "--output", "schema.compiled.json"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    Run {
        code:   out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// The document a failing `--json` run prints: stdout parses as one JSON document.
fn document_on_stdout(run: &Run) -> Value {
    serde_json::from_str(&run.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is not one JSON document ({e}):\n{}\nstderr:\n{}",
            run.stdout, run.stderr
        )
    })
}

/// A `--json` run refused as input: exit 2, stdout one JSON document whose `error.code` is
/// 2, and at least one diagnostic. Returns the diagnostics.
fn refused_input(run: &Run) -> Vec<Value> {
    assert_eq!(run.code, Some(2), "stdout:\n{}\nstderr:\n{}", run.stdout, run.stderr);
    let document = document_on_stdout(run);
    assert_eq!(document["error"]["code"], 2, "{document}");
    let diagnostics = document["error"]["diagnostics"]
        .as_array()
        .unwrap_or_else(|| panic!("no diagnostics: {document}"))
        .clone();
    assert!(!diagnostics.is_empty(), "{document}");
    diagnostics
}

#[test]
fn three_independent_schema_errors_are_three_coded_diagnostics_in_one_run() {
    let diagnostics = refused_input(&compile(&document_with_three_errors(), None, true));
    let errors: Vec<Value> = diagnostics
        .iter()
        .filter(|d| d["severity"] == "error")
        .map(|d| json!({"code": d["code"], "path": d["path"]}))
        .collect();
    assert_eq!(
        errors,
        vec![
            json!({"code": "E-SCHEMA-DUPLICATE-NAME", "path": "queries[1].name"}),
            json!({"code": "E-SCHEMA-UNKNOWN-TYPE", "path": "queries[2].return_type"}),
            json!({"code": "E-SCHEMA-INVALID-IDENTIFIER", "path": "Query.order_lines"}),
        ],
        "{diagnostics:#?}"
    );
    for diagnostic in &diagnostics {
        assert!(diagnostic["message"].as_str().is_some_and(|m| !m.is_empty()), "{diagnostic}");
        assert!(diagnostic["suggestion"].as_str().is_some_and(|s| !s.is_empty()), "{diagnostic}");
        assert_eq!(diagnostic["config"], Value::Null, "{diagnostic}");
    }
}

#[test]
fn a_refused_configuration_is_refused_input_like_a_refused_schema() {
    let diagnostics =
        refused_input(&compile(&document(), Some("[schema]\nname = \"app\"\n"), true));
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    let diagnostic = &diagnostics[0];
    assert_eq!(diagnostic["code"], "E-CONFIG-RETIRED", "{diagnostic}");
    assert_eq!(diagnostic["severity"], "error", "{diagnostic}");
    assert_eq!(diagnostic["path"], "schema", "{diagnostic}");
    assert_eq!(diagnostic["suggestion"], "`[project]`", "{diagnostic}");
    assert_eq!(diagnostic["config"]["code"], "E-CONFIG-RETIRED", "{diagnostic}");
    assert_eq!(diagnostic["config"]["table"], "schema", "{diagnostic}");
    assert_eq!(diagnostic["config"]["replacement"], "`[project]`", "{diagnostic}");
}

#[test]
fn a_refused_key_is_pathed_by_its_table_and_key() {
    let toml = "[project]\nname = \"app\"\nnmae = \"app\"\n";
    let diagnostics = refused_input(&compile(&document(), Some(toml), true));
    let diagnostic = &diagnostics[0];
    assert_eq!(diagnostic["code"], "E-CONFIG-UNKNOWN-KEY", "{diagnostic}");
    assert_eq!(diagnostic["path"], "project.nmae", "{diagnostic}");
    assert_eq!(diagnostic["suggestion"], "`name`", "{diagnostic}");
}

#[test]
fn a_failure_that_is_not_refused_input_prints_its_json_on_stdout_too() {
    let dir = TempDir::new().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_fraiseql-cli"))
        .args([
            "--json",
            "compile",
            "missing.json",
            "--output",
            "schema.compiled.json",
        ])
        .current_dir(dir.path())
        .output()
        .unwrap();
    let run = Run {
        code:   out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    };
    assert_eq!(run.code, Some(1), "{}", run.stderr);
    let document = document_on_stdout(&run);
    assert_eq!(document["error"]["code"], 1, "{document}");
    assert_eq!(document["error"]["diagnostics"], json!([]), "{document}");
}

#[test]
fn under_json_the_validation_text_goes_to_stderr() {
    let run = compile(&document_with_three_errors(), None, true);
    document_on_stdout(&run);
    assert!(run.stderr.contains("Duplicate query name"), "{}", run.stderr);
}

#[test]
fn in_text_every_diagnostic_is_on_stderr_with_its_code_and_hint() {
    let run = compile(&document_with_three_errors(), None, false);
    assert_eq!(run.code, Some(2), "{}", run.stderr);
    assert!(!run.stdout.contains("Duplicate query name"), "stdout:\n{}", run.stdout);
    for code in [
        "E-SCHEMA-INVALID-IDENTIFIER",
        "E-SCHEMA-DUPLICATE-NAME",
        "E-SCHEMA-UNKNOWN-TYPE",
    ] {
        assert!(run.stderr.contains(&format!("diagnostic: {code}")), "{code}:\n{}", run.stderr);
    }
    assert!(run.stderr.contains("hint: Query names must be unique"), "{}", run.stderr);
}

// ── every refused key of a fraiseql.toml, in one run ────────────────────────────────

/// `(code, path, suggestion)` of each diagnostic.
fn found(diagnostics: &[Value]) -> Vec<Value> {
    diagnostics
        .iter()
        .map(|d| json!([d["code"], d["path"], d["suggestion"]]))
        .collect()
}

/// The case reported from a real project's migration (#1647): three sections retired with
/// the `[fraiseql]` prefix took three edit-and-compile rounds. One run lists all three.
#[test]
fn three_retired_sections_are_three_diagnostics_in_one_run() {
    let toml = "[fraiseql.security.rate_limiting]\nenabled = true\n\n\
                [fraiseql.tenancy]\nmode = \"row\"\n\n\
                [fraiseql.mutations]\nerror_style = \"union\"\n";
    let diagnostics = refused_input(&compile(&document(), Some(toml), true));
    assert_eq!(
        found(&diagnostics),
        vec![
            json!(["E-CONFIG-RETIRED", "fraiseql.security", "`[security]`"]),
            json!(["E-CONFIG-RETIRED", "fraiseql.tenancy", "`[tenancy]`"]),
            json!([
                "E-CONFIG-RETIRED",
                "fraiseql.mutations",
                "`[mutation_defaults]`"
            ]),
        ],
        "{diagnostics:#?}"
    );
    for diagnostic in &diagnostics {
        assert!(
            diagnostic["config"]["file"]
                .as_str()
                .is_some_and(|f| f.ends_with("fraiseql.toml")),
            "{diagnostic}"
        );
    }
}

/// Every kind of refusal a `fraiseql.toml` can draw, each once, in one run: a schema table
/// beside a document, a key never applied, a retired table, a server-file spelling and a
/// key the grammar does not take. The key under the refused `[crud]` is not reported again
/// as unknown.
#[test]
fn every_kind_of_refused_key_is_listed_in_one_run() {
    let toml = "bind_addr = \"0.0.0.0:8080\"\n\n\
                [crud]\nnot_a_key = 1\n\n\
                [schema]\nname = \"app\"\n\n\
                [project]\nname = \"app\"\nnmae = \"app\"\n\n\
                [server]\nkeep_alive_secs = 5\n";
    let diagnostics = refused_input(&compile(&document(), Some(toml), true));
    assert_eq!(
        found(&diagnostics),
        vec![
            json!(["E-CONFIG-MISPLACED", "crud", null]),
            json!(["E-CONFIG-UNAPPLIED", "server.keep_alive_secs", null]),
            json!(["E-CONFIG-RETIRED", "schema", "`[project]`"]),
            json!([
                "E-CONFIG-MISPLACED",
                "bind_addr",
                "`[server] host` and `port`"
            ]),
            json!(["E-CONFIG-UNKNOWN-KEY", "project.nmae", "`name`"]),
        ],
        "{diagnostics:#?}"
    );
}

/// The catch-all `[fraiseql]` refusal is given only for what no other refusal names: a key
/// of its own that a row names is that row's, and so is each table under it.
#[test]
fn the_fraiseql_table_is_refused_only_for_what_no_other_refusal_names() {
    let named = "[fraiseql]\nschema_file = \"schema.json\"\n\n[fraiseql.tenancy]\nmode = \"row\"\n";
    let diagnostics = refused_input(&compile(&document(), Some(named), true));
    assert_eq!(
        found(&diagnostics),
        vec![
            json!(["E-CONFIG-RETIRED", "fraiseql.tenancy", "`[tenancy]`"]),
            json!(["E-CONFIG-UNREAD", "fraiseql.schema_file", null]),
        ],
        "{diagnostics:#?}"
    );

    let unnamed = "[fraiseql]\nsomething = 1\n\n[fraiseql.tenancy]\nmode = \"row\"\n";
    let diagnostics = refused_input(&compile(&document(), Some(unnamed), true));
    let paths: Vec<&Value> = diagnostics.iter().map(|d| &d["path"]).collect();
    assert_eq!(paths, [&json!("fraiseql.tenancy"), &json!("fraiseql")], "{diagnostics:#?}");
}

/// A TOML schema passed as the compile input lists every refused key in one run too.
#[test]
fn a_toml_schema_input_lists_every_refused_key_in_one_run() {
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("schema.toml"),
        "[schema]\nname = \"app\"\n\n[fraiseql.tenancy]\nmode = \"row\"\n",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_fraiseql-cli"))
        .args([
            "--json",
            "compile",
            "schema.toml",
            "--output",
            "schema.compiled.json",
        ])
        .current_dir(dir.path())
        .output()
        .unwrap();
    let run = Run {
        code:   out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    };
    let diagnostics = refused_input(&run);
    assert_eq!(
        found(&diagnostics),
        vec![
            json!(["E-CONFIG-RETIRED", "schema", "`[project]`"]),
            json!(["E-CONFIG-RETIRED", "fraiseql.tenancy", "`[tenancy]`"]),
        ],
        "{diagnostics:#?}"
    );
    for diagnostic in &diagnostics {
        assert_eq!(diagnostic["config"]["file"], "schema.toml", "{diagnostic}");
    }
}

/// Two keys one table does not take are two diagnostics: the walk goes on past the first.
#[test]
fn two_unknown_keys_in_one_table_are_two_diagnostics() {
    let toml = "[project]\nname = \"app\"\nnmae = \"app\"\nverison = \"1.0.0\"\n";
    let diagnostics = refused_input(&compile(&document(), Some(toml), true));
    assert_eq!(
        found(&diagnostics),
        vec![
            json!(["E-CONFIG-UNKNOWN-KEY", "project.nmae", "`name`"]),
            json!(["E-CONFIG-UNKNOWN-KEY", "project.verison", "`version`"]),
        ],
        "{diagnostics:#?}"
    );
}
