use serde_json::json;

use super::{annotate, is_refused, mark_refused, unknown_json_keys, unknown_keys};

fn sample() -> serde_json::Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "tls": { "anyOf": [ { "$ref": "#/$defs/Tls" }, { "type": "null" } ] },
            "name": { "type": "string" }
        },
        "$defs": {
            "Tls": {
                "type": "object",
                "additionalProperties": false,
                "properties": { "cert_path": { "type": "string" } }
            }
        }
    })
}

#[test]
fn a_refused_key_under_an_optional_section_is_written_into_its_definition() {
    let mut schema = sample();
    mark_refused(&mut schema, "tls", "cert_file", "spelled `cert_path` here");
    let node = &schema["$defs"]["Tls"]["properties"]["cert_file"];
    assert!(is_refused(node), "{node}");
    assert_eq!(node["deprecated"], true);
    assert_eq!(node["description"], "spelled `cert_path` here");
    assert!(!is_refused(&schema["$defs"]["Tls"]["properties"]["cert_path"]));
}

#[test]
fn a_refused_top_level_table_the_type_never_had_is_added() {
    let mut schema = sample();
    mark_refused(&mut schema, "server", "", "the keys are top-level");
    assert!(is_refused(&schema["properties"]["server"]));
    assert!(!is_refused(&schema["properties"]["name"]));
}

#[test]
fn a_refused_table_keeps_the_keys_under_it() {
    let mut schema = json!({
        "type": "object",
        "properties": { "old": { "type": "object", "properties": { "k": { "type": "string" } } } }
    });
    mark_refused(&mut schema, "old", "", "retired");
    assert!(is_refused(&schema["properties"]["old"]));
    assert_eq!(schema["properties"]["old"]["properties"]["k"]["type"], "string");
}

#[test]
fn an_annotation_lands_on_the_key_through_an_optional_section() {
    let mut schema = sample();
    annotate(&mut schema, "tls.cert_path", "x-env", json!("TLS_CERT"));
    annotate(&mut schema, "name", "x-env", json!("NAME"));
    assert_eq!(schema["$defs"]["Tls"]["properties"]["cert_path"]["x-env"], "TLS_CERT");
    assert_eq!(schema["$defs"]["Tls"]["properties"]["cert_path"]["type"], "string");
    assert_eq!(schema["properties"]["name"]["x-env"], "NAME");
}

#[test]
fn an_annotation_never_adds_a_key() {
    let mut schema = sample();
    let before = schema.clone();
    annotate(&mut schema, "observers", "x-env", json!("OBS"));
    annotate(&mut schema, "tls.cert_file", "x-env", json!("TLS"));
    annotate(&mut schema, "name.inner", "x-env", json!("INNER"));
    assert_eq!(schema, before);
}

// ── the walk, over a TOML file and over a JSON document ─────────────────────────────────

/// A closed object of items, each closed, with one key refused by name, and a second object
/// whose one rule says which of two spellings must be present.
fn listed() -> serde_json::Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "items": {"type": "array", "items": {"$ref": "#/$defs/Item"}},
            "pair": {"$ref": "#/$defs/Pair"}
        },
        "$defs": {
            "Item": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "name": {"type": "string"},
                    "old": {"not": {}, "deprecated": true}
                }
            },
            "Pair": {
                "type": "object",
                "additionalProperties": false,
                "properties": {"path": {"type": "string"}, "json_path": {"type": "string"}},
                "allOf": [{"oneOf": [{"required": ["path"]}, {"required": ["json_path"]}]}]
            }
        }
    })
}

fn where_and_what(found: &[super::UnknownKey]) -> Vec<(String, String)> {
    found.iter().map(|u| (u.table.clone(), u.key.clone())).collect()
}

/// A JSON document's key is named by its object's path, with each array index.
#[test]
fn a_json_key_is_named_by_its_indexed_path() {
    let document = json!({"items": [{"name": "a"}, {"name": "b", "nmae": "c"}]});
    assert_eq!(
        where_and_what(&unknown_json_keys(&listed(), &document)),
        vec![("items[1]".to_owned(), "nmae".to_owned())]
    );
}

/// A TOML table in an array of tables is named as the array, as before.
#[test]
fn a_toml_key_in_an_array_of_tables_is_named_by_the_array() {
    let file: toml::Table =
        toml::from_str("[[items]]\nname = \"a\"\nnmae = \"b\"\n").expect("TOML");
    assert_eq!(
        where_and_what(&unknown_keys(&listed(), &file)),
        vec![("items".to_owned(), "nmae".to_owned())]
    );
}

/// A key the schema marks refused is reported in a JSON document, and left to the loader
/// that refuses it by name in a TOML file.
#[test]
fn a_refused_key_is_unknown_in_a_json_document_only() {
    let document = json!({"items": [{"old": 1}]});
    assert_eq!(
        where_and_what(&unknown_json_keys(&listed(), &document)),
        vec![("items[0]".to_owned(), "old".to_owned())]
    );
    let file: toml::Table = toml::from_str("[[items]]\nold = 1\n").expect("TOML");
    assert_eq!(where_and_what(&unknown_keys(&listed(), &file)), Vec::new());
}

/// An object whose `allOf` only says which keys must be present is still walked.
#[test]
fn a_rule_on_which_keys_are_present_does_not_stop_the_walk() {
    let document = json!({"pair": {"path": "a", "pth": "b"}});
    assert_eq!(
        where_and_what(&unknown_json_keys(&listed(), &document)),
        vec![("pair".to_owned(), "pth".to_owned())]
    );
}

/// A document that is not an object is left to serde.
#[test]
fn a_json_document_that_is_not_an_object_has_no_unknown_key() {
    assert_eq!(where_and_what(&unknown_json_keys(&listed(), &json!([1]))), Vec::new());
}

/// A value written as a string or as an object: an object is the object arm's to judge, so
/// a key that arm does not take is reported, and the string arm does not take it.
#[test]
fn an_arm_of_another_kind_does_not_take_an_object() {
    let schema = json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "routing": {"oneOf": [
                {"type": "string", "enum": ["any"]},
                {"type": "object", "additionalProperties": false,
                 "properties": {"replica": {"type": "integer"}}}
            ]}
        }
    });
    assert_eq!(
        where_and_what(&unknown_json_keys(&schema, &json!({"routing": {"replcia": 5}}))),
        vec![("routing".to_owned(), "replcia".to_owned())]
    );
    assert_eq!(
        where_and_what(&unknown_json_keys(&schema, &json!({"routing": "any"}))),
        Vec::new()
    );
}
