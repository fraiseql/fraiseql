//! GraphQL § 5.8.5 and § 6.1.2 on every operation a document can carry.
//!
//! A variable is declared at a type its position must be able to take (§ 5.8.5), wherever
//! the document uses it: at a root's argument, inside an input object or a list it writes
//! there, under a `where`, on a mutation, an aggregate root, a relay `node`, or one root of
//! several. And a supplied value must be of its declared type (§ 6.1.2). A write refused for
//! either names the variable, before any value is bound.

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

/// `items` (filterable, paged), `audit` (the same, behind `admin`), and three writes: one
/// taking a `NoteInput`, one a `String!`, one an `Int!`.
fn schema() -> CompiledSchema {
    let doc = json!({
        "types": [{"name": "Item", "sql_source": "v_item", "relay": true, "fields": [
            {"name": "id", "field_type": "ID", "nullable": false},
            {"name": "n", "field_type": "Int", "nullable": true},
            {"name": "label", "field_type": "String", "nullable": true}
        ]}],
        "queries": [
            {"name": "items", "return_type": "Item", "returns_list": true, "nullable": false,
             "sql_source": "v_item",
             "auto_params": {"has_where": true, "has_limit": true, "has_offset": true},
             "arguments": []},
            {"name": "audit", "return_type": "Item", "returns_list": true, "nullable": false,
             "sql_source": "v_item", "requires_role": "admin",
             "auto_params": {"has_limit": true}, "arguments": []},
            {"name": "itemPage", "return_type": "Item", "returns_list": true, "nullable": false,
             "sql_source": "v_item", "relay": true, "auto_params": {"has_where": true},
             "arguments": []}
        ],
        "mutations": [
            {"name": "saveNote", "return_type": "Item", "sql_source": "fn_save_note",
             "arguments": [{"name": "input", "arg_type": {"Input": "NoteInput"},
                            "nullable": false}]},
            {"name": "recordReceipt", "return_type": "Item", "sql_source": "fn_record_receipt",
             "arguments": [{"name": "orderLabel", "arg_type": "String", "nullable": false}]},
            {"name": "recordPage", "return_type": "Item", "sql_source": "fn_record_page",
             "arguments": [{"name": "page", "arg_type": "Int", "nullable": false}]}
        ],
        "input_types": [{"name": "NoteInput", "fields": [
            {"name": "label", "field_type": "String", "nullable": true},
            {"name": "n", "field_type": "Int", "nullable": true},
            {"name": "tags", "field_type": "[String!]", "nullable": true}
        ]}]
    });
    let mut schema = CompiledSchema::from_json(&doc.to_string(), false).expect("fixture loads");
    schema.add_fact_table("tf_sales".to_string(), sales());
    declare_node_types(&mut schema, &["Item"]);
    let item = schema.types.iter_mut().find(|t| t.name == "Item").unwrap();
    item.fields.iter_mut().find(|f| f.name == "label").unwrap().localized = true;
    schema.locale = Some(
        crate::schema::LocaleConfig::new(
            "en-US",
            ["en-US", "fr-FR"].map(String::from).to_vec(),
            std::collections::BTreeMap::new(),
            Vec::new(),
        )
        .unwrap(),
    );
    schema.build_indexes();
    schema
}

fn sales() -> FactTableMetadata {
    FactTableMetadata {
        table_name:               "tf_sales".to_string(),
        type_name:                None,
        row_scope:                FactRowScope::Server,
        inject_params:            indexmap::IndexMap::default(),
        measures:                 vec![MeasureColumn {
            name:       "revenue".to_string(),
            sql_type:   SqlType::Decimal,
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
        native_dimension_mapping: std::collections::HashMap::new(),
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

/// The message `document` is answered with, as `roles`: the error, or the first entry of
/// `errors`, or `None` when it was served.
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

/// `document` is refused by § 5.8.5: `$var` is declared `declared` where `position` is
/// expected.
async fn assert_misdeclared(document: &str, variables: Value, var: &str, declared: &str) {
    let message = answer(document, &variables, &["user"])
        .await
        .unwrap_or_else(|| panic!("{document}: served"));
    assert!(
        message.contains(&format!("Variable `${var}` is declared as `{declared}` but is used")),
        "{document}: not refused by its declaration: {message}"
    );
}

/// `document` is refused by § 6.1.2: `$var`'s value is not of its declared type.
async fn assert_value_refused(document: &str, variables: Value, var: &str) {
    let message = answer(document, &variables, &["user"])
        .await
        .unwrap_or_else(|| panic!("{document}: served"));
    assert!(
        message.contains(&format!("Variable `${var}` is declared `"))
            && message.contains("but was supplied"),
        "{document}: not refused by its value: {message}"
    );
}

// ── Mutations ──────────────────────────────────────────────────────────────

/// The three documents of the report: each variable is declared at a type its argument
/// cannot take, and carries a value of that wrong type.
#[tokio::test]
async fn a_writes_variable_declared_at_another_type_is_refused() {
    assert_misdeclared(
        "mutation ($orderLabel: Int!) { recordReceipt(orderLabel: $orderLabel) { id } }",
        json!({"orderLabel": "A-1"}),
        "orderLabel",
        "Int",
    )
    .await;
    assert_misdeclared(
        "mutation ($page: String!) { recordPage(page: $page) { id } }",
        json!({"page": 1}),
        "page",
        "String",
    )
    .await;
}

/// A value that fits the argument does not excuse its declaration.
#[tokio::test]
async fn a_writes_misdeclared_variable_is_refused_whatever_it_carries() {
    assert_misdeclared(
        "mutation ($orderLabel: Int!) { recordReceipt(orderLabel: $orderLabel) { id } }",
        json!({"orderLabel": 7}),
        "orderLabel",
        "Int",
    )
    .await;
}

/// Inside the input object a write takes, at a field and at a list's item.
#[tokio::test]
async fn a_variable_written_inside_a_writes_input_is_held_to_its_field() {
    assert_misdeclared(
        "mutation ($i: Int!) { saveNote(input: {label: $i}) { id } }",
        json!({"i": "not-an-int"}),
        "i",
        "Int",
    )
    .await;
    assert_misdeclared(
        "mutation ($i: Int!) { saveNote(input: {label: $i}) { id } }",
        json!({"i": 5}),
        "i",
        "Int",
    )
    .await;
    assert_misdeclared(
        "mutation ($t: Int) { saveNote(input: {tags: [\"a\", $t]}) { id } }",
        json!({}),
        "t",
        "Int",
    )
    .await;
}

/// A well-declared variable with a value of another type is refused by its value.
#[tokio::test]
async fn a_writes_variable_carrying_another_type_is_refused_by_its_value() {
    assert_value_refused(
        "mutation ($p: Int!) { recordPage(page: $p) { id } }",
        json!({"p": "1"}),
        "p",
    )
    .await;
    assert_value_refused(
        "mutation ($l: String) { saveNote(input: {label: $l}) { id } }",
        json!({"l": 5}),
        "l",
    )
    .await;
}

/// The second of two writes is held to the same rule as the first.
#[tokio::test]
async fn each_root_of_a_write_is_held_to_its_declarations() {
    let message = answer(
        "mutation ($p: String!) { a: recordReceipt(orderLabel: $p) { id } \
         b: recordPage(page: $p) { id } }",
        &json!({"p": "x"}),
        &["user"],
    )
    .await
    .unwrap_or_else(|| panic!("served"));
    assert!(
        message.contains("Variable `$p` is declared as `String` but is used"),
        "the second root's usage is not checked: {message}"
    );
}

// ── Reads ──────────────────────────────────────────────────────────────────

/// Under a `where`, through the filter input the query publishes.
#[tokio::test]
async fn a_variable_under_a_where_is_held_to_the_fields_type() {
    assert_misdeclared(
        "query ($n: String) { items(where: {n: {eq: $n}}) { id } }",
        json!({}),
        "n",
        "String",
    )
    .await;
}

/// One root of several: the re-serialised roots carry no declarations of their own.
#[tokio::test]
async fn each_root_of_a_read_is_held_to_its_declarations() {
    assert_misdeclared(
        "query ($l: String) { a: items { id } b: items(limit: $l) { id } }",
        json!({}),
        "l",
        "String",
    )
    .await;
}

/// An aggregate root's published arguments.
#[tokio::test]
async fn an_aggregate_roots_variable_is_held_to_its_argument() {
    assert_misdeclared(
        "query ($l: String) { sales_aggregate(limit: $l) { count } }",
        json!({}),
        "l",
        "String",
    )
    .await;
    assert_value_refused(
        "query ($l: Int) { sales_aggregate(limit: $l) { count } }",
        json!({"l": "x"}),
        "l",
    )
    .await;
}

/// The relay `node` root.
#[tokio::test]
async fn a_node_roots_variable_is_held_to_its_argument() {
    assert_misdeclared(
        "query ($id: Boolean) { node(id: $id) { id } }",
        json!({"id": true}),
        "id",
        "Boolean",
    )
    .await;
    assert_value_refused("query ($id: ID!) { node(id: $id) { id } }", json!({"id": true}), "id")
        .await;
}

// ── What stays ─────────────────────────────────────────────────────────────

/// A usage under a root the caller is not shown is not adjudicated: the root's own
/// refusal answers, the same whatever the variable is declared as, and names no type of it.
#[tokio::test]
async fn a_hidden_roots_usage_is_answered_by_the_roots_own_refusal() {
    let declared = |ty: &str| format!("query ($l: {ty}) {{ audit(limit: $l) {{ id }} }}");
    let misdeclared = answer(&declared("String"), &json!({}), &["user"]).await.unwrap();
    let declared_well = answer(&declared("Int"), &json!({}), &["user"]).await.unwrap();
    assert_eq!(misdeclared, declared_well, "a hidden root answered by its argument's type");
    assert!(!misdeclared.contains("is declared as"), "{misdeclared}");
}

/// The leniency § 5.8.5 is applied with: a client's generated `String` for a custom-typed
/// argument, and an `Int` at an `ID`.
#[tokio::test]
async fn a_compatible_declaration_is_served() {
    for (document, variables) in [
        ("query ($id: Int) { node(id: $id) { id } }", json!({"id": 1})),
        ("query ($l: Int) { items(limit: $l) { id } }", json!({"l": 2})),
        ("query ($n: Int) { items(where: {n: {eq: $n}}) { id } }", json!({"n": 2})),
    ] {
        let message = answer(document, &variables, &["user"]).await;
        assert!(
            message.as_deref().is_none_or(|m| !m.contains("Variable `$")),
            "{document}: {message:?}"
        );
    }
}

/// A relay connection's cursor window and its filter.
#[tokio::test]
async fn a_connections_variable_is_held_to_its_argument() {
    assert_misdeclared(
        "query ($f: String) { itemPage(first: $f) { edges { node { id } } } }",
        json!({}),
        "f",
        "String",
    )
    .await;
    assert_misdeclared(
        "query ($n: String) { itemPage(where: {n: {eq: $n}}) { edges { node { id } } } }",
        json!({}),
        "n",
        "String",
    )
    .await;
}

/// A localized field's `locale:` is published as a `String`, under a list root and a
/// connection's nodes alike.
#[tokio::test]
async fn a_localized_fields_locale_variable_is_held_to_its_type() {
    assert_misdeclared("query ($l: Int) { items { label(locale: $l) } }", json!({}), "l", "Int")
        .await;
    assert_misdeclared(
        "query ($l: Int) { itemPage { edges { node { label(locale: $l) } } } }",
        json!({}),
        "l",
        "Int",
    )
    .await;
    let message = answer(
        "query ($l: String) { items { label(locale: $l) } }",
        &json!({"l": "fr-FR"}),
        &["user"],
    )
    .await;
    assert!(message.as_deref().is_none_or(|m| !m.contains("Variable `$")), "{message:?}");
}

/// An argument of a selected field publishes no type, so a variable used there is not
/// adjudicated by its declaration: what answered it before answers it still.
#[tokio::test]
async fn a_nested_fields_untyped_argument_is_not_adjudicated() {
    let message =
        answer("query ($x: Int) { items { n(anything: $x) } }", &json!({"x": 1}), &["user"]).await;
    assert!(message.as_deref().is_none_or(|m| !m.contains("is declared as")), "{message:?}");
}

// ── Transports without a document ──────────────────────────────────────────

/// The entries a transport with structured arguments writes through (REST, gRPC) carry no
/// declarations: their values are held to the argument's type, as before, by the message
/// that names the argument.
#[tokio::test]
async fn a_payload_write_keeps_its_argument_value_check() {
    let executor = Executor::new(schema(), Arc::new(CapturingMockAdapter::new(vec![])));
    let caller = caller(&["user"]);
    let rest = executor
        .execute_mutation_with_security(
            "recordPage",
            &json!({"page": "1"}),
            Some(&crate::security::AdmittedCaller::for_test(caller.clone())),
        )
        .await
        .unwrap_err()
        .to_string();
    let selections = crate::runtime::executor::mutation::mutation_return_selections(
        executor.public_schema(),
        "recordPage",
    );
    let grpc = executor
        .execute_mutation_as(
            "recordPage",
            Some(&json!({"page": "1"})),
            Some(&crate::security::AdmittedCaller::for_test(caller.clone())),
            crate::runtime::WriteSelections::new(&selections).unwrap(),
        )
        .await
        .unwrap_err()
        .to_string();
    for message in [rest, grpc] {
        assert!(
            message.contains("Mutation.recordPage at `page` has type `Int`, but the request wrote"),
            "{message}"
        );
    }
}

/// A root selected through a fragment spread is held to its declarations as one written in
/// place.
#[tokio::test]
async fn a_root_selected_through_a_fragment_is_held_to_its_declarations() {
    assert_misdeclared(
        "query ($l: String) { ...Paged } fragment Paged on Query { items(limit: $l) { id } }",
        json!({}),
        "l",
        "String",
    )
    .await;
}

/// The explain surface holds a document to the rules its execution would be held to.
#[test]
fn an_explained_document_is_held_to_its_declarations() {
    let executor = Executor::new(schema(), Arc::new(CapturingMockAdapter::new(vec![])));
    let value = executor
        .plan_query("query ($l: Int) { items(limit: $l) { id } }", Some(&json!({"l": "x"})))
        .unwrap_err()
        .to_string();
    assert!(value.contains("Variable `$l` is declared `Int`"), "{value}");
    let usage = executor
        .plan_query("query ($l: String) { items(limit: $l) { id } }", None)
        .unwrap_err()
        .to_string();
    assert!(usage.contains("Variable `$l` is declared as `String` but is used"), "{usage}");
}
