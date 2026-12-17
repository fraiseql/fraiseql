#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable

//! A schema document's keys are read against the published JSON Schema of the authoring
//! format (#1647): every key no object of the document takes is refused in one run, each a
//! coded diagnostic pathed to where it is written, with the spelling meant when one is near.
//!
//! Serde stops at the first key it does not know and names a line and column. The cells
//! below hold two or more such keys, or one beside another refusal, so a reader that stopped
//! at the first would fail them. Both compile workflows are covered: the JSON document
//! (`commands::compile`) and the TOML project that merges its schema files
//! (`schema::merger`) deserialize at two different places.

use std::{fs, path::Path, process::Command};

use serde_json::{Value, json};
use tempfile::TempDir;

/// The committed JSON Schema of the authoring format, from the repository root.
const AUTHORING_SCHEMA: &str = "docs/schemas/fraiseql-authoring.schema.json";

/// A type and its list query, which compile as they are.
fn document() -> Value {
    json!({
        "types": [{"name": "Order", "sql_source": "v_order",
                   "fields": [{"name": "id", "type": "ID", "nullable": false},
                              {"name": "total", "type": "Float", "nullable": false}]}],
        "queries": [{"name": "orders", "return_type": "Order", "returns_list": true,
                     "sql_source": "v_order"}]
    })
}

/// `fraiseql --json compile <input>` in `dir`.
fn compile(dir: &Path, input: &str) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_fraiseql-cli"))
        .args([
            "--json",
            "compile",
            input,
            "--output",
            "schema.compiled.json",
        ])
        .current_dir(dir)
        .output()
        .unwrap()
}

/// `compile` refused `input`: exit 2, stdout one JSON document, and the
/// `[code, path, suggestion]` of each of its diagnostics, in order.
fn refused(dir: &Path, input: &str) -> Vec<Value> {
    let out = compile(dir, input);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(2),
        "stdout:\n{stdout}\nstderr:\n{}",
        stderr.lines().filter(|l| !l.contains(" INFO ")).collect::<Vec<_>>().join("\n")
    );
    let report: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("stdout is not one JSON document ({e}):\n{stdout}"));
    report["error"]["diagnostics"]
        .as_array()
        .unwrap_or_else(|| panic!("no diagnostics: {report}"))
        .iter()
        .map(|d| json!([d["code"], d["path"], d["suggestion"]]))
        .collect()
}

/// [`refused`] on `document` written as `schema.json`.
fn refused_document(document: &Value) -> Vec<Value> {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("schema.json"), document.to_string()).unwrap();
    refused(dir.path(), "schema.json")
}

/// An unknown key at `path`, suggesting `suggestion` (or nothing).
fn unknown(path: &str, suggestion: Option<&str>) -> Value {
    json!([
        "E-CONFIG-UNKNOWN-KEY",
        path,
        suggestion.map(|s| format!("`{s}`"))
    ])
}

// ── the JSON workflow ───────────────────────────────────────────────────────────────────

/// Two misspelt keys in two objects of the document: each is refused, where it is written,
/// with the key meant.
#[test]
fn every_unknown_key_of_a_schema_document_is_reported_in_one_run() {
    let mut doc = document();
    doc["types"][0]["fields"][1]["nulable"] = json!(true);
    doc["queries"][0]["retruns_list"] = json!(true);
    assert_eq!(
        refused_document(&doc),
        vec![
            unknown("types[0].fields[1].nulable", Some("nullable")),
            unknown("queries[0].retruns_list", Some("returns_list")),
        ]
    );
}

/// A key the document's top level does not take is refused at the top level.
#[test]
fn an_unknown_top_level_key_is_reported() {
    let mut doc = document();
    doc["mutaions"] = json!([]);
    doc["types"][0]["sql_sorce"] = json!("v_order");
    assert_eq!(
        refused_document(&doc),
        vec![
            unknown("types[0].sql_sorce", Some("sql_source")),
            unknown("mutaions", Some("mutations"))
        ]
    );
}

/// A key far from every spelling its object takes is refused with no suggestion; the
/// message lists what that object takes instead.
#[test]
fn a_key_near_no_spelling_lists_what_its_object_takes() {
    let mut doc = document();
    doc["queries"][0]["xyzzy"] = json!(1);
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("schema.json"), doc.to_string()).unwrap();
    assert_eq!(refused(dir.path(), "schema.json"), vec![unknown("queries[0].xyzzy", None)]);
    let report: Value = serde_json::from_slice(&compile(dir.path(), "schema.json").stdout).unwrap();
    let message = report["error"]["diagnostics"][0]["message"].as_str().unwrap().to_owned();
    for taken in ["return_type", "returns_list", "sql_source"] {
        assert!(message.contains(taken), "the message must list `{taken}`: {message}");
    }
}

/// A key the compiler reads under another name (the drift guard's refusal) and a key no
/// object takes are refused together, each once.
#[test]
fn a_drifted_key_and_an_unknown_key_are_reported_together() {
    let mut doc = document();
    doc["queries"][0]["return_array"] = json!(true);
    doc["types"][0]["fields"][0]["descripton"] = json!("the key");
    let found = refused_document(&doc);
    assert_eq!(
        found,
        vec![
            json!([
                "E-SCHEMA-RETIRED",
                "queries[0].return_array",
                "`returns_list`"
            ]),
            unknown("types[0].fields[0].descripton", Some("description")),
        ]
    );
}

/// A document naming the JSON Schema it is written against, for an editor, compiles.
#[test]
fn a_schema_pointer_is_taken() {
    let mut doc = document();
    doc["$schema"] = json!(format!(
        "https://raw.githubusercontent.com/fraiseql/fraiseql/v{}/{AUTHORING_SCHEMA}",
        env!("CARGO_PKG_VERSION")
    ));
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("schema.json"), doc.to_string()).unwrap();
    let out = compile(dir.path(), "schema.json");
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `$schema` is taken as a string only.
#[test]
fn a_schema_pointer_that_is_not_a_string_is_refused() {
    let mut doc = document();
    doc["$schema"] = json!(5);
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("schema.json"), doc.to_string()).unwrap();
    let out = compile(dir.path(), "schema.json");
    assert!(!out.status.success(), "a numeric `$schema` must be refused");
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(all.contains("$schema") || all.contains("invalid type"), "{all}");
}

// ── the TOML workflow ───────────────────────────────────────────────────────────────────

/// The schema files a project merges are read the same way: every unknown key of the
/// merged document, in one run.
#[test]
fn every_unknown_key_of_a_merged_project_is_reported_in_one_run() {
    let dir = TempDir::new().unwrap();
    let mut doc = document();
    doc["types"][0]["fields"][1]["nulable"] = json!(true);
    doc["queries"][0]["retruns_list"] = json!(true);
    fs::create_dir_all(dir.path().join("schema/orders")).unwrap();
    fs::write(dir.path().join("schema/orders/types.json"), doc.to_string()).unwrap();
    fs::write(
        dir.path().join("fraiseql.toml"),
        "[project]\nname = \"orders\"\n\n[domain_discovery]\nenabled = true\nroot_dir = \
         \"schema\"\n",
    )
    .unwrap();
    assert_eq!(
        refused(dir.path(), "fraiseql.toml"),
        vec![
            unknown("types[0].fields[1].nulable", Some("nullable")),
            unknown("queries[0].retruns_list", Some("returns_list")),
        ]
    );
}

// ── the committed schema ────────────────────────────────────────────────────────────────

/// The repository's authoring documents: the examples, the SDK conformance references and
/// golden outputs, and the fuzz seeds of the authoring format, by their paths from `root`,
/// sorted.
///
/// Read from the tree rather than from git, which a test container does not have.
fn authoring_documents(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    if root.join("schema.json").is_file() {
        found.push("schema.json".to_owned());
    }
    files_under(root, "examples", &|name| name == "schema.json", &mut found);
    for dir in [
        "sdks/official/conformance/reference",
        "sdks/official/tests/fixtures/golden",
        "crates/fraiseql-cli/fuzz/seed_corpus/authoring_ir",
    ] {
        files_under(
            root,
            dir,
            &|name| Path::new(name).extension().is_some_and(|e| e == "json"),
            &mut found,
        );
    }
    found.sort();
    found
}

/// Every file under `root`/`dir` whose name `wanted` accepts, by its path from `root`. A
/// build or dependency directory is not read.
fn files_under(root: &Path, dir: &str, wanted: &dyn Fn(&str) -> bool, found: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(root.join(dir)) else {
        return;
    };
    for entry in entries {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = format!("{dir}/{name}");
        if entry.file_type().unwrap().is_dir() {
            if !matches!(name.as_str(), "target" | "node_modules" | ".venv") {
                files_under(root, &path, wanted, found);
            }
        } else if wanted(&name) {
            found.push(path);
        }
    }
}

/// The repository's authoring documents the compiler refuses, and why: the schema refuses
/// them too.
const REFUSED_ON_PURPOSE: &[(&str, &str)] = &[
    (
        "sdks/official/tests/fixtures/golden/06-tenant-scoped.json",
        "an SDK golden output the SDK suites compare against and nothing compiles; it writes \
         `tenant_scoped` on a type, which no type takes",
    ),
    (
        "sdks/official/tests/fixtures/golden/08-unset-sentinel.json",
        "an SDK golden output the SDK suites compare against and nothing compiles; it writes \
         a top-level `description` and `convention`, which the document does not take",
    ),
];

/// The authoring format's JSON Schema is committed, and it takes exactly the authoring
/// documents of the repository the compiler takes: an editor never flags a document the
/// compiler reads, nor passes one it refuses.
#[test]
fn the_committed_schema_takes_the_repositorys_documents_the_compiler_takes() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap();
    let schema = fs::read_to_string(root.join(AUTHORING_SCHEMA)).unwrap_or_default();
    assert!(
        !schema.is_empty(),
        "{AUTHORING_SCHEMA} is missing; run `make bless-authoring-schema`"
    );
    let schema: Value = serde_json::from_str(&schema).unwrap();
    let validator = jsonschema::draft202012::new(&schema).unwrap();
    let documents = authoring_documents(&root);
    assert!(documents.len() >= 20, "the corpus shrank: {documents:?}");
    let mut findings = Vec::new();
    let mut refused = Vec::new();
    for path in &documents {
        let document: Value = serde_json::from_str(&fs::read_to_string(root.join(path)).unwrap())
            .unwrap_or_else(|e| panic!("{path}: not JSON: {e}"));
        let by_compiler = serde_json::from_value::<
            fraiseql_cli::schema::intermediate::IntermediateSchema,
        >(document.clone());
        let by_schema: Vec<String> = validator
            .iter_errors(&document)
            .map(|error| format!("at `{}`: {error}", error.instance_path().as_str()))
            .collect();
        match (&by_compiler, by_schema.is_empty()) {
            (Ok(_), true) => {},
            (Err(_), false) => refused.push(path.as_str()),
            (Ok(_), false) => findings.push(format!(
                "{path}: the compiler takes it, the schema refuses it {}",
                by_schema.join("; ")
            )),
            (Err(e), true) => {
                findings
                    .push(format!("{path}: the compiler refuses it ({e}), the schema takes it"));
            },
        }
    }
    let on_purpose: Vec<&str> = REFUSED_ON_PURPOSE.iter().map(|(path, _)| *path).collect();
    assert!(
        findings.is_empty(),
        "the schema and the compiler disagree:\n{}",
        findings.join("\n")
    );
    assert_eq!(
        refused, on_purpose,
        "the documents both refuse are not the ones listed in REFUSED_ON_PURPOSE"
    );
}
