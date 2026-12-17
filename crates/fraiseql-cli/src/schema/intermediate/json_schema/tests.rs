//! The authoring format's JSON Schema, and the walk of a schema document against it.
#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable

use serde_json::{Value, json};

use super::{
    ALIASES, AUTHORING_JSON_SCHEMA_PATH, TOML_OWNED, authoring_json_schema,
    authoring_json_schema_url, refuse_unread_keys, unknown_keys,
};
use crate::schema::intermediate::IntermediateSchema;

// ── the committed file ──────────────────────────────────────────────────────────────────

/// The committed schema is the generated one. `make bless-authoring-schema` rewrites it.
#[test]
fn the_committed_authoring_schema_is_the_generated_one() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(AUTHORING_JSON_SCHEMA_PATH);
    let generated = serde_json::to_string_pretty(&authoring_json_schema()).unwrap() + "\n";
    if std::env::var_os("FRAISEQL_BLESS_AUTHORING_SCHEMA").is_some() {
        std::fs::write(&path, &generated).unwrap();
    }
    let committed = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        committed == generated,
        "{AUTHORING_JSON_SCHEMA_PATH} is not the schema the compiler generates; run `make \
         bless-authoring-schema`"
    );
}

/// The schema names itself by this release's URL.
#[test]
fn the_schema_is_named_by_this_releases_url() {
    let schema = authoring_json_schema();
    assert_eq!(schema["$id"], json!(authoring_json_schema_url()));
    assert!(
        authoring_json_schema_url().contains(&format!("/v{}/", env!("CARGO_PKG_VERSION"))),
        "{}",
        authoring_json_schema_url()
    );
}

// ── what the schema says is closed ──────────────────────────────────────────────────────

/// The objects an authored document can write an unknown key into unrefused: serde drops
/// it, so the schema leaves them open too. Each is a definition, or a shape written inline
/// where it is used.
const OPEN: &[&str] = &[
    "DebugConfig",
    "HierarchyDefinition",
    "IntermediateAggregateQuery",
    "IntermediateAppliedDirective",
    "IntermediateDimensionPath",
    "IntermediateDimensions",
    "IntermediateDirective",
    "IntermediateFactTable",
    "IntermediateFilter",
    "IntermediateFragment",
    "IntermediateFragmentFieldDef",
    "IntermediateMeasure",
    "RestConfig",
    "SourceDefinition",
    "SubscriptionHooksConfig",
    "SubscriptionsConfig",
    "ValidationRule",
    "inject_params {source, claim}",
    "read_routing {replica}",
];

/// The name [`OPEN`] gives the object at `pointer`.
fn open_name(pointer: &str) -> String {
    if pointer.ends_with("/additionalProperties/oneOf/1") {
        return "inject_params {source, claim}".to_owned();
    }
    if pointer.ends_with("/read_routing/oneOf/1/properties/replica") {
        return "read_routing {replica}".to_owned();
    }
    pointer
        .strip_prefix("/$defs/")
        .and_then(|rest| rest.split('/').next())
        .unwrap_or(pointer)
        .to_owned()
}

fn open_objects(node: &Value, pointer: &str, found: &mut std::collections::BTreeSet<String>) {
    match node {
        Value::Object(object) => {
            if object.contains_key("properties")
                && object.get("additionalProperties") != Some(&Value::Bool(false))
            {
                found.insert(open_name(pointer));
            }
            for (key, child) in object {
                open_objects(child, &format!("{pointer}/{key}"), found);
            }
        },
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                open_objects(child, &format!("{pointer}/{index}"), found);
            }
        },
        _ => {},
    }
}

/// Every object of the schema is closed, but the ones [`OPEN`] lists, and each one listed is
/// open: a shape closed or opened without the list following fails here.
#[test]
fn every_object_is_closed_but_those_listed_open() {
    let mut found = std::collections::BTreeSet::new();
    open_objects(&authoring_json_schema(), "", &mut found);
    let listed: std::collections::BTreeSet<String> =
        OPEN.iter().map(|name| (*name).to_owned()).collect();
    assert_eq!(found, listed, "the open objects of the schema are not the ones listed");
}

/// The structs of the authoring format: each derives `JsonSchema`, so the schema describes
/// it, and denies a key it does not take, but the ones listed.
const NOT_CLOSED: &[&str] = &[
    "IntermediateAggregateQuery",
    "IntermediateAppliedDirective",
    "IntermediateDimensionPath",
    "IntermediateDimensions",
    "IntermediateDirective",
    "IntermediateFactTable",
    "IntermediateFilter",
    "IntermediateFragment",
    "IntermediateFragmentFieldDef",
    "IntermediateMeasure",
];

/// Each `Deserialize` item in the authoring format's source, with its attributes: the
/// item's name, whether it is a struct, and the attribute lines above it.
fn deserialized_items() -> Vec<(String, bool, String)> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/schema/intermediate");
    let mut items = Vec::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        let source = std::fs::read_to_string(&path).unwrap();
        let mut attributes = String::new();
        for line in source.lines() {
            let line = line.trim();
            if line.starts_with("#[") {
                attributes.push_str(line);
                attributes.push('\n');
                continue;
            }
            if line.starts_with("///") || line.starts_with("//") {
                continue;
            }
            let item = ["pub struct ", "pub enum ", "struct ", "enum "]
                .iter()
                .find_map(|lead| line.strip_prefix(lead));
            if let Some(rest) = item {
                if attributes.contains("Deserialize") {
                    let name: String =
                        rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
                    items.push((name, line.contains("struct "), attributes.clone()));
                }
            }
            attributes.clear();
        }
    }
    items
}

/// Every item the authoring format deserializes derives `JsonSchema`, and every struct of
/// it denies an unknown key, but those listed: a new item that does neither fails here.
#[test]
fn every_authoring_struct_is_described_and_closed() {
    let items = deserialized_items();
    assert!(items.len() > 30, "the source scan found too few items: {items:?}");
    let mut findings = Vec::new();
    for (name, is_struct, attributes) in &items {
        // The private shape `inject_params` reads its two spellings through; the field's
        // schema is written in `json_schema::inject_params`.
        if name == "Spec" {
            continue;
        }
        if !attributes.contains("JsonSchema") {
            findings.push(format!("{name} does not derive JsonSchema"));
        }
        let closed = attributes.contains("deny_unknown_fields");
        let listed = NOT_CLOSED.contains(&name.as_str());
        if *is_struct && !closed && !listed {
            findings.push(format!("{name} takes a key it does not read"));
        }
        if listed && closed {
            findings.push(format!("{name} is closed: remove it from NOT_CLOSED"));
        }
    }
    assert!(findings.is_empty(), "{}", findings.join("\n"));
}

// ── serde and the schema agree ──────────────────────────────────────────────────────────

/// A type and its list query, which compile as they are.
fn document() -> Value {
    json!({
        "types": [{"name": "Order", "sql_source": "v_order",
                   "fields": [{"name": "id", "type": "ID", "nullable": false}]}],
        "queries": [{"name": "orders", "return_type": "Order", "returns_list": true,
                     "sql_source": "v_order"}]
    })
}

/// `document` with `value` at the JSON pointer `at`.
fn with(at: &str, value: Value) -> Value {
    let mut doc = document();
    let (parent, key) = at.rsplit_once('/').unwrap();
    let target = if parent.is_empty() {
        &mut doc
    } else {
        doc.pointer_mut(parent).unwrap()
    };
    if let Value::Array(items) = target {
        items.push(value);
    } else {
        target[key] = value;
    }
    doc
}

/// Each document, and whether the compiler takes it: the schema says the same.
#[test]
fn the_schema_takes_what_serde_takes() {
    let fact_table = json!({
        "table_name": "tf_sales", "measures": [], "denormalized_filters": [],
        "dimensions": {"name": "data", "paths": [{"name": "region", "path": "region",
                                                 "type": "text"}]}
    });
    let cases: Vec<(&str, Value, bool)> = vec![
        ("the base document", document(), true),
        (
            "`federation`, another spelling of federation_config",
            with("/federation", json!({})),
            true,
        ),
        (
            "a fact table's `type` and a dimension path's `path` and `type`",
            {
                let mut ft = fact_table;
                ft["type"] = json!("Sale");
                with("/fact_tables", json!([ft]))
            },
            true,
        ),
        (
            "both spellings of `federation_config`",
            {
                let mut doc = with("/federation", json!({}));
                doc["federation_config"] = json!({});
                doc
            },
            false,
        ),
        (
            "a dimension path with neither spelling of `json_path`",
            with(
                "/fact_tables",
                json!([{
                    "table_name": "tf_sales", "measures": [], "denormalized_filters": [],
                    "dimensions": {"name": "data",
                                   "paths": [{"name": "region", "data_type": "text"}]}
                }]),
            ),
            false,
        ),
        (
            "a `$schema` string",
            with("/$schema", json!("https://example.com/s.json")),
            true,
        ),
        ("a `$schema` number", with("/$schema", json!(5)), false),
        ("`inject` on a query", with("/queries/0/inject", json!({})), false),
        ("`return_array` on a query", with("/queries/0/return_array", json!(true)), false),
        ("`scope` on a field", with("/types/0/fields/0/scope", json!("read:x")), false),
        (
            "`expose` on a subscription",
            with(
                "/subscriptions",
                json!([{
            "name": "orderChanged", "entity_type": "Order", "expose": "public"}]),
            ),
            false,
        ),
        (
            "a removed `grpc_config` key",
            with("/grpc_config", json!({"include_types": []})),
            false,
        ),
        (
            "`inject_params` flat",
            with("/queries/0/inject_params", json!({"tenant_id": "jwt:org_id"})),
            true,
        ),
        (
            "`inject_params` nested",
            with(
                "/queries/0/inject_params",
                json!({"tenant_id": {"source": "jwt", "claim": "org_id"}}),
            ),
            true,
        ),
        (
            "`inject_params` with no source",
            with("/queries/0/inject_params", json!({"tenant_id": "org_id"})),
            false,
        ),
        (
            "`read_routing` primary",
            with("/queries/0/read_routing", json!("primary")),
            true,
        ),
        (
            "`read_routing` replica",
            with("/queries/0/read_routing", json!({"replica": {"max_lag_ms": 50}})),
            true,
        ),
        (
            "`read_routing` unknown",
            with("/queries/0/read_routing", json!("nearest")),
            false,
        ),
        (
            "an enum member stored as an integer",
            with(
                "/enums",
                json!([{
            "name": "Level", "values": [{"name": "LOW", "value": 1}]}]),
            ),
            true,
        ),
        (
            "a fragment's fields, a name and a selection",
            with(
                "/fragments",
                json!([{
            "name": "OrderBits", "on": "Order",
            "fields": ["id", {"name": "total"}]}]),
            ),
            true,
        ),
        ("an unknown top-level key", with("/mutaions", json!([])), false),
        ("an unknown field key", with("/types/0/fields/0/nulable", json!(true)), false),
    ];
    let validator = jsonschema::draft202012::new(&authoring_json_schema()).unwrap();
    let mut findings = Vec::new();
    for (case, doc, taken) in cases {
        let by_serde = serde_json::from_value::<IntermediateSchema>(doc.clone()).is_ok();
        let by_schema = validator.is_valid(&doc);
        if by_serde != taken || by_schema != taken {
            findings
                .push(format!("{case}: expected {taken}, serde {by_serde}, schema {by_schema}"));
        }
    }
    assert!(findings.is_empty(), "{}", findings.join("\n"));
}

/// Each alias is a property beside the key it spells, in the object serde reads it in.
#[test]
fn every_alias_is_a_property_beside_its_key() {
    let schema = authoring_json_schema();
    for (definition, alias, key) in ALIASES {
        let object = match definition {
            None => &schema,
            Some(name) => &schema["$defs"][*name],
        };
        assert!(object["properties"].get(*key).is_some(), "{definition:?} has no `{key}`");
        assert!(object["properties"].get(*alias).is_some(), "{definition:?} has no `{alias}`");
    }
}

/// Each key a `fraiseql.toml` table owns names that table, and every runtime section the
/// compiler writes from one is among them.
#[test]
fn every_key_a_toml_table_owns_names_it() {
    let schema = authoring_json_schema();
    for (key, table) in TOML_OWNED {
        let description = schema["properties"][*key]["description"].as_str().unwrap_or_default();
        assert!(
            description.contains(&format!("The `[{table}]` table of fraiseql.toml owns")),
            "`{key}`: {description}"
        );
    }
    for (table, key) in crate::config::toml_schema::runtime_sections::RUNTIME_SECTIONS {
        assert!(TOML_OWNED.contains(&(*key, *table)), "`{key}` from `[{table}]` is not listed");
    }
}

// ── the walk ────────────────────────────────────────────────────────────────────────────

fn paths(doc: &Value) -> Vec<(String, Option<String>)> {
    unknown_keys(doc).into_iter().map(|d| (d.path, d.suggestion)).collect()
}

/// A key is named where it is written, through arrays and optional objects, in the order
/// the document writes them.
#[test]
fn an_unknown_key_is_named_by_its_path() {
    let mut doc = with("/types/0/fields/0/nulable", json!(true));
    doc["types"][0]["fields"][0]["deprecated"] = json!({"reasn": "old"});
    assert_eq!(
        paths(&doc),
        vec![
            ("types[0].fields[0].nulable".to_owned(), Some("`nullable`".to_owned())),
            ("types[0].fields[0].deprecated.reasn".to_owned(), Some("`reason`".to_owned())),
        ]
    );
}

/// A key the schema marks refused is refused by the walk where the drift guard does not
/// look: an interface's field takes no `scope` either.
#[test]
fn a_key_refused_by_name_is_refused_where_the_guard_does_not_look() {
    let doc = with(
        "/interfaces",
        json!([{"name": "Node", "fields": [
        {"name": "id", "type": "ID", "nullable": false, "scope": "read:x"}]}]),
    );
    assert_eq!(paths(&doc), vec![("interfaces[0].fields[0].scope".to_owned(), None)]);
}

/// A key the drift guard refuses is refused once, by the guard.
#[test]
fn a_drifted_key_is_refused_once() {
    let doc = with("/queries/0/inject", json!({}));
    let refused = refuse_unread_keys(&doc).unwrap_err();
    let found: Vec<(String, &str)> =
        refused.diagnostics.iter().map(|d| (d.path.clone(), d.code.as_str())).collect();
    assert_eq!(found, vec![("queries[0].inject".to_owned(), "E-SCHEMA-RETIRED")]);
}

/// A document that is not an object is left to serde.
#[test]
fn a_document_that_is_not_an_object_is_left_to_serde() {
    assert_eq!(unknown_keys(&json!([])), Vec::new());
    assert!(refuse_unread_keys(&document()).is_ok());
}

/// Each key the drift guard refuses by name is flagged in the schema, deprecated and not
/// taken, so an editor shows the guard's reason rather than an unknown key.
#[test]
fn every_key_refused_by_name_is_flagged() {
    let schema = authoring_json_schema();
    let refused = super::refused_by_name();
    assert!(refused.len() >= 10, "{refused:?}");
    for (definition, key, reason) in refused {
        let property = &schema["$defs"][definition]["properties"][&key];
        assert_eq!(property["not"], json!({}), "{definition}.{key}: {property}");
        assert_eq!(property["deprecated"], json!(true), "{definition}.{key}");
        assert_eq!(property["description"], json!(reason), "{definition}.{key}");
    }
}
