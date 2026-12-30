//! A root the caller cannot see is refused as unknown before its arguments are checked.
//!
//! A `requires_role` root is absent to a caller without the role: introspection omits it and
//! running it answers "not found". Each check of what a document writes on a root (its
//! argument names, the literal written at each, a variable's declared type, an enum member,
//! the fields selected on it) runs on the schema the caller may see, after that refusal, so a
//! document naming such a root is answered as one naming no root at all, whatever it writes.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable

use std::{collections::HashMap, sync::Arc};

use serde_json::{Value, json};

use crate::{
    compiler::fact_table::{
        DimensionColumn, FactRowScope, FactTableMetadata, FilterColumn, MeasureColumn, SqlType,
    },
    runtime::{
        Executor,
        executor::test_support::{CapturingMockAdapter, declare_node_types},
    },
    schema::CompiledSchema,
    security::SecurityContext,
};

/// `audit` and `purge` behind `admin`, with a `status: Status` each; `Ledger` behind
/// `admin`, read as the `tf_ledger` fact table.
fn schema() -> CompiledSchema {
    let doc = json!({
        "types": [
            {"name": "Item", "sql_source": "v_item", "fields": [
                {"name": "id", "field_type": "ID", "nullable": false}
            ]},
            {"name": "Ledger", "sql_source": "v_ledger", "requires_role": "admin", "fields": [
                {"name": "id", "field_type": "ID", "nullable": false}
            ]}
        ],
        "enums": [{"name": "Status", "values": [{"name": "OPEN"}, {"name": "CLOSED"}]}],
        "queries": [
            {"name": "items", "return_type": "Item", "returns_list": true, "nullable": false,
             "sql_source": "v_item", "auto_params": {"has_limit": true}, "arguments": []},
            {"name": "audit", "return_type": "Item", "returns_list": true, "nullable": false,
             "sql_source": "v_item", "requires_role": "admin",
             "auto_params": {"has_where": true, "has_limit": true},
             "arguments": [{"name": "status", "arg_type": {"Enum": "Status"},
                            "nullable": true}]}
        ],
        "mutations": [
            {"name": "purge", "return_type": "Item", "sql_source": "fn_purge",
             "requires_role": "admin",
             "arguments": [{"name": "page", "arg_type": "Int", "nullable": false},
                           {"name": "status", "arg_type": {"Enum": "Status"},
                            "nullable": true}]}
        ]
    });
    let mut schema = CompiledSchema::from_json(&doc.to_string(), false).expect("fixture loads");
    schema.add_fact_table("tf_ledger".to_string(), ledger());
    declare_node_types(&mut schema, &["Item", "Ledger"]);
    schema.build_indexes();
    schema
}

fn ledger() -> FactTableMetadata {
    FactTableMetadata {
        table_name:               "tf_ledger".to_string(),
        type_name:                Some("Ledger".to_string()),
        row_scope:                FactRowScope::Server,
        inject_params:            indexmap::IndexMap::default(),
        measures:                 vec![MeasureColumn {
            name:       "amount".to_string(),
            sql_type:   SqlType::Int,
            nullable:   false,
            additivity: crate::compiler::fact_table::Additivity::Additive,
            column:     None,
        }],
        dimensions:               DimensionColumn {
            name:  "data".to_string(),
            paths: vec![],
        },
        denormalized_filters:     vec![FilterColumn {
            name:      "region".to_string(),
            sql_type:  SqlType::Text,
            indexed:   true,
            hierarchy: None,
        }],
        calendar_dimensions:      vec![],
        grain:                    None,
        native_dimension_mapping: std::collections::BTreeMap::new(),
    }
}

fn caller(roles: &[&str]) -> SecurityContext {
    SecurityContext {
        user_id:          "user-1".into(),
        roles:            roles.iter().map(|r| (*r).to_string()).collect(),
        tenant_id:        None,
        scopes:           vec![],
        attributes:       HashMap::default(),
        request_id:       "req-1".to_string(),
        ip_address:       None,
        expires_at:       fraiseql_time::Timestamp::now()
            + fraiseql_time::jiff::SignedDuration::from_hours(1),
        authenticated_at: fraiseql_time::Timestamp::now(),
        issuer:           None,
        audience:         None,
        email:            None,
        display_name:     None,
    }
}

/// The message `document` is answered with, as `roles`, or `None` when it was served.
async fn answer(document: &str, variables: &Value, roles: &[&str]) -> Option<String> {
    let adapter = Arc::new(CapturingMockAdapter::new(vec![]));
    let executor = Executor::new_with_relay(schema(), adapter);
    match executor
        .execute_with_security(
            document,
            Some(variables),
            &crate::security::AdmittedCaller::for_test((caller(roles)).clone()),
        )
        .await
    {
        Err(error) => Some(error.to_string()),
        Ok(response) => response["errors"][0]["message"].as_str().map(str::to_string),
    }
}

/// Each case: a document with `ROOT` for the root's name, and what the precise answer
/// mentions when the caller may see the root.
const QUERY_CASES: &[(&str, &str)] = &[
    ("{ ROOT(limt: 1) { id } }", "limt"),
    ("{ ROOT(limit: \"x\") { id } }", "has type `Int`"),
    ("query ($l: String) { ROOT(limit: $l) { id } }", "is declared as `String`"),
    ("{ ROOT(status: BOGUS) { id } }", "not one of its members"),
    ("{ ROOT { nope } }", "nope"),
];

const MUTATION_CASES: &[(&str, &str)] = &[
    ("mutation { ROOT(pag: 1) { id } }", "pag"),
    ("mutation { ROOT(page: \"x\") { id } }", "has type `Int`"),
    ("mutation ($p: String) { ROOT(page: $p) { id } }", "is declared as `String`"),
    ("mutation { ROOT(page: 1, status: BOGUS) { id } }", "not one of its members"),
    ("mutation { ROOT(page: 1) { nope } }", "nope"),
];

const AGGREGATE_CASES: &[(&str, &str)] = &[
    ("{ ROOT(groupBy: {nope: true}) { count } }", "nope"),
    ("{ ROOT(where: {region_eq: 1}) { count } }", "region_eq"),
    (
        "query ($r: Int) { ROOT(where: {region_eq: $r}) { count } }",
        "is declared as `Int`",
    ),
    ("{ ROOT { nope } }", "nope"),
];

/// `case` for `hidden` as a caller without the role, next to the same document for
/// `unknown`, a root no schema defines, each with the root's name written back as `ROOT`.
async fn as_unknown(case: &str, hidden: &str, unknown: &str) -> (String, String) {
    let refused = answer(&case.replace("ROOT", hidden), &json!({}), &["user"]).await;
    let absent = answer(&case.replace("ROOT", unknown), &json!({}), &["user"]).await;
    let (Some(refused), Some(absent)) = (refused, absent) else {
        panic!("{case}: served");
    };
    // An aggregate root is refused naming its fact table, `tf_` and the root's stem.
    let stem = |root: &str| root.trim_end_matches("_aggregate").to_string();
    (
        refused.replace(hidden, "ROOT").replace(&stem(hidden), "ROOT"),
        absent.replace(unknown, "ROOT").replace(&stem(unknown), "ROOT"),
    )
}

/// Each case, on each root kind, is answered to a caller without the role as the same
/// document naming no root is: whatever it writes, it learns nothing about the root.
#[tokio::test]
async fn a_root_the_caller_cannot_see_is_refused_as_unknown_whatever_it_writes() {
    let mut problems = Vec::new();
    for (hidden, unknown, cases) in [
        ("audit", "audix", QUERY_CASES),
        ("purge", "purgx", MUTATION_CASES),
        ("ledger_aggregate", "ledgex_aggregate", AGGREGATE_CASES),
    ] {
        for (case, _) in cases {
            let (refused, absent) = as_unknown(case, hidden, unknown).await;
            if refused != absent || !refused.contains("not found") {
                problems.push(format!("{case} [{hidden}]: {refused:?}, unknown: {absent:?}"));
            }
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

/// One root of several is refused as the root alone is.
#[tokio::test]
async fn a_root_the_caller_cannot_see_among_others_is_refused_as_unknown() {
    for (case, _) in QUERY_CASES {
        let case = case.replacen("{ ROOT", "{ items { id } ROOT", 1);
        let (refused, absent) = as_unknown(&case, "audit", "audix").await;
        assert_eq!(refused, absent, "{case}");
    }
}

/// The caller holding the role is answered precisely, as before.
#[tokio::test]
async fn a_root_the_caller_may_run_keeps_its_precise_answers() {
    for (hidden, cases) in [
        ("audit", QUERY_CASES),
        ("purge", MUTATION_CASES),
        ("ledger_aggregate", AGGREGATE_CASES),
    ] {
        for (case, precise) in cases {
            let document = case.replace("ROOT", hidden);
            let message = answer(&document, &json!({}), &["admin"]).await.unwrap();
            assert!(
                message.contains(precise) && !message.contains("not found"),
                "{document}: {message}"
            );
        }
    }
}

/// An unknown root is answered with the names of the roots the caller may run, never one it
/// may not.
#[tokio::test]
async fn a_suggestion_names_only_a_root_the_caller_may_run() {
    let refused = answer("{ audi { id } }", &json!({}), &["user"]).await.unwrap();
    assert!(!refused.contains("audit"), "{refused}");
    let suggested = answer("{ audi { id } }", &json!({}), &["admin"]).await.unwrap();
    assert!(suggested.contains("Did you mean 'audit'"), "{suggested}");
}

/// The operator's explain surface, which runs as no caller, is answered precisely.
#[test]
fn the_explain_surface_sees_every_root() {
    let executor = Executor::new(schema(), Arc::new(CapturingMockAdapter::new(vec![])));
    let message = executor.plan_query("{ audit(limt: 1) { id } }", None).unwrap_err().to_string();
    assert!(message.contains("Unknown argument 'limt'"), "{message}");
}
