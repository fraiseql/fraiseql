//! A compiled schema's operations only functions call are not part of what a client of it
//! sees: every command that renders or judges the schema a client is served answers for
//! `S` exactly as for `S′`, `S` with those operations, and what only they reached, deleted.
//!
//! `S` has a public query `items` and a federation entity `Item`; a query `hiddenReport`
//! and a mutation `hideItem` only functions call return `HiddenResult`, which nothing else
//! reaches, and `hiddenReport` carries a cost weight.

#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

use std::path::{Path, PathBuf};

use fraiseql_core::schema::CompiledSchema;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    federation::{check, graph},
    generate_client::{self, ClientLanguage},
    validate_documents,
};
use crate::output::OutputFormatter;

/// `S` when `hidden`, else `S′`, as `fraiseql compile` writes it.
fn document(hidden: bool) -> Value {
    let mut types = vec![json!({"name": "Item", "sql_source": "v_item", "fields": [
        {"name": "id", "field_type": "ID", "nullable": false},
        {"name": "label", "field_type": "String", "nullable": false}
    ]})];
    let mut queries = vec![json!({"name": "items", "return_type": "Item",
        "returns_list": true, "nullable": false, "sql_source": "v_item", "arguments": []})];
    let mut mutations = vec![json!({"name": "saveItem", "return_type": "Item",
        "sql_source": "fn_save_item", "arguments": []})];
    if hidden {
        types.push(json!({"name": "HiddenResult", "sql_source": "v_hidden", "fields": [
            {"name": "id", "field_type": "ID", "nullable": false},
            {"name": "note", "field_type": "String", "nullable": false}
        ]}));
        queries.push(json!({"name": "hiddenReport", "return_type": "HiddenResult",
            "returns_list": true, "nullable": false, "sql_source": "v_hidden",
            "arguments": [], "expose": "functions"}));
        mutations.push(json!({"name": "hideItem", "return_type": "HiddenResult",
            "sql_source": "fn_hide_item", "arguments": [], "expose": "functions"}));
    }
    let weights = if hidden {
        json!({"hiddenReport": 1_000_000})
    } else {
        json!({})
    };
    json!({
        "types": types, "queries": queries, "mutations": mutations,
        "operation_cost_weights": weights,
        "federation": {"enabled": true, "version": "v2", "service_name": "inventory",
            "entities": [{"name": "Item", "key_fields": ["id"]}]}
    })
}

/// `S` or `S′`, written where a command reads it.
fn written(dir: &Path, hidden: bool) -> PathBuf {
    let schema =
        CompiledSchema::from_json_with_function_operations(&document(hidden).to_string(), false)
            .unwrap();
    assert_eq!(schema.has_function_only_operations(), hidden, "the fixture is S or S′");
    let path = dir.join(if hidden {
        "s.compiled.json"
    } else {
        "s_prime.compiled.json"
    });
    std::fs::write(&path, schema.to_json().unwrap()).unwrap();
    path
}

/// Every file under `dir`, by its path relative to `dir`.
fn tree(dir: &Path) -> Vec<(String, String)> {
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(at) = pending.pop() {
        for entry in std::fs::read_dir(&at).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                let name = path.strip_prefix(dir).unwrap().display().to_string();
                files.push((name, std::fs::read_to_string(&path).unwrap()));
            }
        }
    }
    files.sort();
    files
}

/// Run `command` on `S` and on `S′`; both answers.
fn on_both<T>(command: impl Fn(&Path, &Path) -> T) -> (T, T) {
    let dir = tempfile::tempdir().unwrap();
    let s = written(dir.path(), true);
    let s_prime = written(dir.path(), false);
    (command(dir.path(), &s), command(dir.path(), &s_prime))
}

#[test]
fn a_generated_client_is_the_one_generated_without_the_function_only_operations() {
    for language in [
        ClientLanguage::TypeScript,
        ClientLanguage::Python,
        ClientLanguage::Go,
        ClientLanguage::Rust,
    ] {
        let (s, s_prime) = on_both(|dir, schema| {
            let out = dir.join(format!("client-{}", schema.file_name().unwrap().display()));
            generate_client::run(language, Some(schema), &out, false).unwrap();
            tree(&out)
        });
        assert!(
            s.iter().any(|(_, text)| text.contains("items")),
            "{language:?}: the public query is generated"
        );
        assert_eq!(s, s_prime, "{language:?}");
    }
}

#[cfg(feature = "federation")]
#[test]
fn the_subgraph_sdl_is_the_one_without_the_function_only_operations() {
    let (s, s_prime) = on_both(|_, schema| super::federation::sdl::render(schema).unwrap());
    assert!(s.contains("type Item"), "the public type is rendered: {s}");
    assert_eq!(s, s_prime);
}

#[test]
fn the_federation_graph_is_the_one_without_the_function_only_operations() {
    let (s, s_prime) = on_both(|_, schema| {
        let result = graph::run(&[schema.display().to_string()], graph::GraphFormat::Json).unwrap();
        serde_json::to_value(result).unwrap()
    });
    assert_eq!(s["data"]["subgraphs"][0]["owns"], json!(["Item"]), "{s}");
    assert_eq!(s, s_prime);
}

/// The other subgraph defines `HiddenResult` too, without `@shareable`: composed with the
/// schema a client of this one is served, there is nothing to share.
#[test]
fn a_federation_check_is_the_one_without_the_function_only_operations() {
    let (s, s_prime) = on_both(|dir, schema| {
        let other = dir.join("other.compiled.json");
        let mut theirs = CompiledSchema::new();
        theirs
            .types
            .push(fraiseql_core::schema::TypeDefinition::new("HiddenResult", "v_theirs"));
        theirs.types[0].fields.push(fraiseql_core::schema::FieldDefinition::new(
            "note",
            fraiseql_core::schema::FieldType::String,
        ));
        std::fs::write(&other, theirs.to_json().unwrap()).unwrap();
        let result =
            check::run(&schema.display().to_string(), Some(&other.display().to_string()), false)
                .unwrap();
        let mut answer = serde_json::to_value(result).unwrap();
        answer["data"]["schema"] = json!("<schema>");
        answer
    });
    assert_eq!(s["status"], "success", "{s}");
    assert_eq!(s, s_prime);
}

/// `hiddenReport` weighs a million in `S`; a document naming it is scored as in `S′`, where
/// nothing weighs it.
#[test]
fn a_documents_cost_is_scored_without_the_function_only_operations() {
    let (s, s_prime) = on_both(|dir, schema| {
        let query = "{ hiddenReport { id } }";
        let manifest = dir.join("manifest.json");
        let key = format!("sha256:{}", hex::encode(Sha256::digest(query.as_bytes())));
        std::fs::write(&manifest, json!({"version": 1, "documents": {key: query}}).to_string())
            .unwrap();
        validate_documents::run(
            &manifest.display().to_string(),
            Some(100_000),
            Some(&schema.display().to_string()),
            &OutputFormatter::new(true, true),
        )
        .unwrap()
    });
    assert!(s_prime, "the document is within the ceiling without a weight");
    assert_eq!(s, s_prime);
}
