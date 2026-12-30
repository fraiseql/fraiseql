#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable
//! `fraiseql compile` writes the same bytes for the same input, run after run.
//!
//! Each run is its own process, so each gets its own hash seed: a map the compiled schema
//! wrote in hash order would come out in another order from another run. The input
//! declares two or more keys in every keyed map the artifact carries, and the test
//! checks that before it compares, so a map that came out empty or with one key cannot
//! make the runs agree.
//!
//! **Execution engine:** none · **Infrastructure:** none · **Parallelism:** safe

use std::{collections::BTreeSet, fs, path::Path, process::Command};

use serde_json::{Value, json};
use tempfile::TempDir;

/// Separate compiler processes. A two-key map in hash order is not a fair coin: it can
/// arrive in one order up to about 5/8 of the time, so 32 runs leave it about one chance
/// in 3.4 million of coming out in one order every time.
const PROCESS_RUNS: usize = 32;

/// A fact table whose two mapped dimensions read declared columns.
fn fact_table(name: &str) -> Value {
    json!({
        "table_name": name,
        "measures": [{"name": "revenue", "sql_type": "bigint", "nullable": false}],
        "dimensions": {"name": "data", "paths": []},
        "denormalized_filters": [
            {"name": "region", "sql_type": "text", "indexed": true},
            {"name": "source", "sql_type": "text", "indexed": true}
        ],
        "native_dimension_mapping": {"category": "region", "channel": "source"}
    })
}

/// The schema document: a query with two `ID` arguments (two inferred native columns),
/// two fact tables, a subscription filtering on two arguments, and two session variables
/// that read the service accounts' enriched fields.
fn schema_document() -> Value {
    json!({
        "types": [{
            "name": "Order",
            "sql_source": "v_order",
            "fields": [
                {"name": "id", "type": "ID", "nullable": false},
                {"name": "customerId", "type": "ID", "nullable": false},
                {"name": "total", "type": "Float", "nullable": false}
            ]
        }],
        "queries": [
            {"name": "orders", "return_type": "Order", "returns_list": true,
             "nullable": false, "sql_source": "v_order"},
            {"name": "order", "return_type": "Order", "returns_list": false,
             "nullable": true, "sql_source": "v_order",
             "arguments": [
                 {"name": "id", "type": "ID", "nullable": false},
                 {"name": "customerId", "type": "ID", "nullable": false}
             ]}
        ],
        "subscriptions": [{
            "name": "orderUpdated",
            "return_type": "Order",
            "topic": "order_events",
            "arguments": [
                {"name": "orderId", "type": "ID", "nullable": true},
                {"name": "customerId", "type": "ID", "nullable": true}
            ],
            "filter": {"conditions": [
                {"argument": "orderId", "path": "$.id"},
                {"argument": "customerId", "path": "$.customer_id"}
            ]},
            "fields": ["id", "total"]
        }],
        "fact_tables": [fact_table("tf_sales"), fact_table("tf_returns")],
        "session_variables": {"variables": [
            {"name": "app.agent_role", "source": "enrichment", "field": "agent_role"},
            {"name": "app.agent_id", "source": "enrichment", "field": "agent_id"}
        ]}
    })
}

/// The project config beside it: two cost weights, two service accounts, each with two
/// enriched fields, and two hierarchies. The hierarchies are declared here rather than in
/// the document because this route lowers the table through a `serde_json::Value` first.
const PROJECT_TOML: &str = r#"[project]
name = "shop"

[cost_weights]
orders = 7
order = 3

[security.service_accounts.gateway]
secret_env = "GATEWAY_SECRET"
roles = ["reader"]
static_enriched = { agent_role = "gateway", agent_id = "gw-1" }

[security.service_accounts.reconciler]
secret_env = "RECONCILER_SECRET"
roles = ["reader"]
static_enriched = { agent_role = "reconciler", agent_id = "rc-1" }

[[security.role_definitions]]
name = "reader"
scopes = ["read:*"]

[hierarchies.category]
table = "tb_category"
path_column = "category_path"

[hierarchies.region]
table = "tb_region"
path_column = "region_path"
"#;

/// Compile `schema.json` in `dir` to `output`, in a process of its own.
fn compile(dir: &Path, output: &str) -> Vec<u8> {
    let result = Command::new(env!("CARGO_BIN_EXE_fraiseql-cli"))
        .args(["compile", "schema.json", "--output", output])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "compile failed: {}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    fs::read(dir.join(output)).unwrap()
}

/// Every keyed map the input fills, by JSON pointer into the artifact.
const MAPS: [&str; 8] = [
    "/queries/1/native_columns",
    "/fact_tables",
    "/fact_tables/tf_sales/native_dimension_mapping",
    "/operation_cost_weights",
    "/security/service_accounts",
    "/security/service_accounts/gateway/static_enriched",
    "/subscriptions/0/filter/argument_paths",
    "/hierarchies_config",
];

/// The keys of the map at `pointer`, in the order the artifact wrote them; empty when
/// `pointer` names no map.
fn keys_in_order(artifact: &Value, pointer: &str) -> Vec<String> {
    artifact
        .pointer(pointer)
        .and_then(Value::as_object)
        .map_or_else(Vec::new, |map| map.keys().cloned().collect())
}

#[test]
fn compiling_the_same_input_in_separate_processes_writes_the_same_bytes() {
    // The key order a run wrote is read back through `serde_json::Value`, which keeps it
    // only with `preserve_order`; without it every run would read back sorted and agree.
    let probe: Value = serde_json::from_str(r#"{"b": 0, "a": 0}"#).unwrap();
    assert_eq!(
        keys_in_order(&probe, ""),
        ["b", "a"],
        "serde_json reads objects back sorted in this build, so a run's key order is lost"
    );

    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("schema.json"), schema_document().to_string()).unwrap();
    fs::write(dir.path().join("fraiseql.toml"), PROJECT_TOML).unwrap();

    let runs: Vec<Vec<u8>> = (0..PROCESS_RUNS)
        .map(|run| compile(dir.path(), &format!("compiled-{run}.json")))
        .collect();
    let artifacts: Vec<Value> =
        runs.iter().map(|bytes| serde_json::from_slice(bytes).unwrap()).collect();

    // Per map: the key orders the runs wrote. Non-vacuity first: a map with fewer than
    // two keys has one order only, so it could not tell the runs apart.
    let mut counts = Vec::new();
    for pointer in MAPS {
        let orders: BTreeSet<Vec<String>> =
            artifacts.iter().map(|artifact| keys_in_order(artifact, pointer)).collect();
        for order in &orders {
            assert!(
                order.len() >= 2,
                "{pointer} has {} keys, so its order cannot vary",
                order.len()
            );
        }
        counts.push((pointer, orders.len()));
    }
    // Every map's count in the message, so a failure says which maps varied and which did not.
    assert!(
        counts.iter().all(|(_, orders)| *orders == 1),
        "key orders per map over {PROCESS_RUNS} compiles of one input:\n{}",
        counts
            .iter()
            .map(|(pointer, orders)| format!("{pointer}: {orders}"))
            .collect::<Vec<_>>()
            .join("\n")
    );

    // Whole files too: a map not listed in `MAPS`, or anything else that varies.
    let distinct: BTreeSet<&[u8]> = runs.iter().map(Vec::as_slice).collect();
    assert_eq!(
        distinct.len(),
        1,
        "{PROCESS_RUNS} compiles of one input wrote {} artifacts",
        distinct.len()
    );
}
