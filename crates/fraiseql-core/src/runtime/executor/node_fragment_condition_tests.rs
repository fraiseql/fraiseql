//! A fragment under `node(id:)`, held to the schema the caller may see by
//! `graphql::fragment_conditions` and `support::node_fragment_fields`: the shapes
//! `fragment_type_condition_pg` and `fragment_conditions_tests` leave out.
//!
//! `node` is typed `Node`, so each fragment written under it names a type a `Node` can be
//! (GraphQL § 5.5.1.2, § 5.5.2.3) and selects fields that type defines (§ 5.3.1). A type the
//! caller may not see is answered as one the schema does not define, a `node` reached
//! through a fragment on the root is held to the same rules, and so is the operator's
//! explain surface. Each case asserts what is served and the code a refusal carries; where
//! two refusals must be the same answer, it compares them with the type names masked.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable

use std::{collections::HashMap, sync::Arc};

use serde_json::json;

use crate::{
    error::FraiseQLError,
    runtime::{
        Executor,
        executor::test_support::{CapturingMockAdapter, declare_node_types},
    },
    schema::CompiledSchema,
    security::SecurityContext,
};

/// An id naming no row: the lookup reads nothing and answers `null`, so a refusal is the
/// document's own.
const ID: &str = "00000000-0000-0000-0000-000000000001";

/// `Item` and `Ledger` are Node types, `Ledger` behind `admin`; `Plain` is no Node type.
/// `Item` implements `Labelled`, and `Plain` alone implements `Shaped`.
fn schema() -> CompiledSchema {
    let doc = json!({
        "types": [
            {"name": "Item", "sql_source": "v_item", "fields": [
                {"name": "id", "field_type": "ID", "nullable": false},
                {"name": "label", "field_type": "String", "nullable": true}
            ]},
            {"name": "Ledger", "sql_source": "v_ledger", "requires_role": "admin", "fields": [
                {"name": "id", "field_type": "ID", "nullable": false}
            ]},
            {"name": "Plain", "sql_source": "v_plain", "fields": [
                {"name": "id", "field_type": "ID", "nullable": false}
            ]}
        ],
        "queries": [
            {"name": "items", "return_type": "Item", "returns_list": true, "nullable": false,
             "sql_source": "v_item", "arguments": []},
            {"name": "ledgers", "return_type": "Ledger", "returns_list": true,
             "nullable": false, "sql_source": "v_ledger", "requires_role": "admin",
             "arguments": []},
            {"name": "plains", "return_type": "Plain", "returns_list": true, "nullable": false,
             "sql_source": "v_plain", "arguments": []}
        ]
    });
    let mut schema = CompiledSchema::from_json(&doc.to_string(), false).expect("fixture loads");
    declare_node_types(&mut schema, &["Item", "Ledger"]);
    for (interface, implementor) in [("Labelled", "Item"), ("Shaped", "Plain")] {
        schema.interfaces.push(
            crate::schema::InterfaceDefinition::new(interface).with_field(
                crate::schema::FieldDefinition::new("id", crate::schema::FieldType::Id),
            ),
        );
        let ty = schema.types.iter_mut().find(|t| t.name == implementor).unwrap();
        ty.implements.push(interface.to_string());
    }
    schema.build_indexes();
    schema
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

/// What `document` is answered with, as `roles`: `Ok` when served, the refusal's code and
/// message when not.
async fn answer(document: &str, roles: &[&str]) -> Result<(), (String, String)> {
    let adapter = Arc::new(CapturingMockAdapter::new(vec![]));
    let executor = Executor::new_with_relay(schema(), adapter);
    refusal(
        executor
            .execute_with_security(
                document,
                Some(&json!({})),
                &crate::security::AdmittedCaller::for_test((caller(roles)).clone()),
            )
            .await,
    )
}

fn refusal(result: Result<serde_json::Value, FraiseQLError>) -> Result<(), (String, String)> {
    match result {
        Err(error) => Err((error.error_code().to_string(), error.to_string())),
        Ok(response) => match response["errors"].get(0) {
            None => Ok(()),
            Some(error) => Err((
                error["extensions"]["code"].as_str().unwrap_or_default().to_string(),
                error["message"].as_str().unwrap_or_default().to_string(),
            )),
        },
    }
}

const VALIDATION: &str = "GRAPHQL_VALIDATION_FAILED";

/// `fields` under `node` in a fragment on `condition`, inline, then spread by name.
fn documents(condition: &str, fields: &str) -> [String; 2] {
    [
        format!("{{ node(id: \"{ID}\") {{ id ... on {condition} {{ {fields} }} }} }}"),
        format!(
            "query {{ node(id: \"{ID}\") {{ id ...F }} }} fragment F on {condition} {{ {fields} }}"
        ),
    ]
}

fn assert_validation_refusal(document: &str, answer: &Result<(), (String, String)>) {
    match answer {
        Err((code, _)) => assert_eq!(code, VALIDATION, "{document}: {answer:?}"),
        Ok(()) => panic!("{document}: served"),
    }
}

/// A Node type the caller may not see is answered exactly as one the schema does not
/// define; to a caller holding its role it is a type like any other.
#[tokio::test]
async fn a_fragment_on_a_type_the_caller_cannot_see_is_refused_as_undefined() {
    for fields in ["id", "nope"] {
        let hidden = documents("Ledger", fields);
        let undefined = documents("Ledgex", fields);
        for (document, absent) in hidden.iter().zip(&undefined) {
            let refused = answer(document, &["user"]).await;
            assert_validation_refusal(document, &refused);
            let masked = |a: Result<(), (String, String)>, name: &str| {
                a.map_err(|(code, message)| (code, message.replace(name, "T")))
            };
            assert_eq!(
                masked(refused, "Ledger"),
                masked(answer(absent, &["user"]).await, "Ledgex"),
                "{document}"
            );
        }
    }
    for document in documents("Ledger", "id") {
        assert_eq!(answer(&document, &["admin"]).await, Ok(()), "{document}");
    }
    for document in documents("Ledger", "nope") {
        assert_validation_refusal(&document, &answer(&document, &["admin"]).await);
    }
}

/// The shapes a Relay client writes are served: a fragment on a Node type, on `Node`, one
/// with no type condition, one skipped.
#[tokio::test]
async fn a_well_typed_node_selection_is_served() {
    let mut documents_served: Vec<String> = Vec::new();
    documents_served.extend(documents("Item", "id label"));
    documents_served.extend(documents("Node", "id"));
    documents_served.extend(documents("Labelled", "id"));
    documents_served.push(format!("{{ node(id: \"{ID}\") {{ ... {{ id }} }} }}"));
    documents_served
        .push(format!("{{ node(id: \"{ID}\") {{ ... on Item @skip(if: true) {{ id }} }} }}"));
    for document in documents_served {
        assert_eq!(answer(&document, &["user"]).await, Ok(()), "{document}");
    }
}

/// A fragment nested in one on `Node`, an interface only a type that is no Node implements,
/// and a `node` reached through a fragment on the root, inline or by name: each is refused.
#[tokio::test]
async fn a_node_fragment_is_held_to_the_rules_wherever_it_is_written() {
    let mut refused: Vec<String> = Vec::new();
    refused.push(format!(
        "{{ node(id: \"{ID}\") {{ ... on Node {{ ... on Nosuch {{ id }} }} }} }}"
    ));
    refused.extend(documents("Shaped", "id"));
    refused.push(format!(
        "{{ ... on Query {{ node(id: \"{ID}\") {{ ... on Nosuch {{ id }} }} }} }}"
    ));
    refused.push(format!(
        "query {{ ...R }} fragment R on Query {{ node(id: \"{ID}\") {{ ... on Nosuch {{ id }} }} }}"
    ));
    for document in refused {
        assert_validation_refusal(&document, &answer(&document, &["user"]).await);
    }
}

/// Where the schema publishes no `node`, it is answered as any root the schema does not
/// define.
#[tokio::test]
async fn a_schema_without_node_refuses_it_as_an_undefined_root() {
    let doc = json!({
        "types": [{"name": "Item", "sql_source": "v_item", "fields": [
            {"name": "id", "field_type": "ID", "nullable": false}
        ]}],
        "queries": [{"name": "items", "return_type": "Item", "returns_list": true,
                     "nullable": false, "sql_source": "v_item", "arguments": []}]
    });
    let schema = CompiledSchema::from_json(&doc.to_string(), false).expect("fixture loads");
    let executor = Executor::new(schema, Arc::new(CapturingMockAdapter::new(vec![])));
    let ask = |root: &'static str| {
        let document = format!("{{ {root}(id: \"{ID}\") {{ id }} }}");
        let executor = &executor;
        async move {
            refusal(
                executor
                    .execute_with_security(
                        &document,
                        None,
                        &crate::security::AdmittedCaller::for_test((caller(&["user"])).clone()),
                    )
                    .await,
            )
            .map_err(|(code, message)| (code, message.replace(root, "R")))
        }
    };
    let node = ask("node").await;
    assert!(node.is_err(), "node served without a published node");
    assert_eq!(node, ask("nosuch").await);
}

/// The operator's explain surface holds a node fragment to the whole schema.
#[test]
fn the_explain_surface_holds_a_node_fragment_to_the_schema() {
    let executor = Executor::new(schema(), Arc::new(CapturingMockAdapter::new(vec![])));
    for document in [
        format!("{{ node(id: \"{ID}\") {{ ... on Nosuch {{ id }} }} }}"),
        format!("{{ node(id: \"{ID}\") {{ ... on Ledger {{ nope }} }} }}"),
    ] {
        let error = executor.plan_query(&document, None).unwrap_err();
        assert_eq!(error.error_code(), VALIDATION, "{document}: {error}");
    }
    let served = format!("{{ node(id: \"{ID}\") {{ ... on Ledger {{ id }} }} }}");
    assert!(executor.plan_query(&served, None).is_ok(), "{served}");
}
