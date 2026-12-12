#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable
#![allow(clippy::panic)] // Reason: test code, panics are the failure mechanism
//! A function root's parameters filled from the request's `where`.
//!
//! An argument declared `"from_where": "<field>.<op>"` is a parameter of the function, filled
//! from that operand of the request's `where`, and not a GraphQL argument. It compiles into
//! the query's `where_bound`, at its position among the function's parameters, and is
//! refused wherever the operand could not be read: on a relation, without `where`, on a field
//! the return type has not got or of another type, twice, or off a query.
//!
//! **Execution engine:** in-memory · **Infrastructure:** none · **Parallelism:** safe

use fraiseql_cli::schema::{ConvertOptions, SchemaConverter, intermediate::IntermediateSchema};
use fraiseql_core::schema::{BoundOperator, FieldType, QueryDefinition};
use serde_json::{Value, json};

fn corpus(queries: Value) -> Value {
    let mut schema = json!({
        "types": [{
            "name": "Event",
            "sql_source": "v_event",
            "is_input": false,
            "fields": [{"name": "date", "type": "Date", "nullable": false},
                       {"name": "amount", "type": "Int", "nullable": false},
                       {"name": "tags", "type": "[String]", "nullable": true}]
        }],
        "mutations": [],
    });
    schema["queries"] = queries;
    schema
}

/// `events(grain:)` read from `fn_events(p_grain, p_date_from, p_date_to, p_tenant_id)`.
fn events() -> Value {
    json!({
        "name": "events",
        "return_type": "Event",
        "returns_list": true,
        "nullable": false,
        "sql_source": "fn_events",
        "sql_source_kind": "function",
        "arguments": [
            {"name": "grain", "type": "String", "nullable": true},
            {"name": "dateFrom", "type": "Date", "nullable": true, "from_where": "date.gte"},
            {"name": "dateTo", "type": "Date", "nullable": true, "from_where": "date.lte"}
        ],
        "auto_params": {"where": true, "order_by": true, "limit": true, "offset": true},
        "inject_params": {"tenant_id": "jwt:tenant_id"}
    })
}

fn convert(corpus: Value) -> anyhow::Result<fraiseql_cli::schema::CompiledArtifact> {
    let intermediate: IntermediateSchema =
        serde_json::from_value(corpus).expect("the corpus must deserialize");
    SchemaConverter::convert_artifact(intermediate, &ConvertOptions::default())
}

fn compiled(query: Value) -> QueryDefinition {
    let artifact =
        convert(corpus(Value::Array(vec![query]))).expect("this declaration must compile");
    artifact.schema.queries.into_iter().find(|q| q.name == "events").unwrap()
}

fn refused(query: Value) -> String {
    match convert(corpus(Value::Array(vec![query]))) {
        Ok(_) => panic!("this declaration must not compile"),
        Err(error) => format!("{error:#}"),
    }
}

fn with_argument(index: usize, key: &str, value: Value) -> Value {
    let mut query = events();
    query["arguments"][index][key] = value;
    query
}

#[test]
fn a_from_where_argument_compiles_into_a_parameter_at_its_position_and_not_an_argument() {
    let query = compiled(events());
    let names: Vec<&str> = query.arguments.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["grain"]);
    let bound: Vec<(&str, &str, BoundOperator, usize)> = query
        .where_bound
        .iter()
        .map(|b| (b.argument.name.as_str(), b.field.as_str(), b.operator, b.position))
        .collect();
    assert_eq!(
        bound,
        [
            ("dateFrom", "date", BoundOperator::Gte, 1),
            ("dateTo", "date", BoundOperator::Lte, 2)
        ]
    );
    assert_eq!(query.where_bound[0].argument.arg_type, FieldType::Date);
    assert_eq!(query.function_arity(), 4, "grain, dateFrom, dateTo, then tenant_id");
}

#[test]
fn the_position_skips_an_auto_param_declared_as_an_argument() {
    let mut query = events();
    query["arguments"]
        .as_array_mut()
        .unwrap()
        .insert(0, json!({"name": "limit", "type": "Int", "nullable": true}));
    let query = compiled(query);
    assert_eq!(query.where_bound[0].position, 1, "limit is not a parameter of the function");
}

#[test]
fn the_parameter_reaches_the_artifact_and_reads_back() {
    let artifact = convert(corpus(json!([events()]))).unwrap();
    let json = serde_json::to_value(&artifact.schema).unwrap();
    let events = json["queries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|q| q["name"] == "events")
        .unwrap();
    assert_eq!(events["where_bound"][0]["field"], "date");
    assert_eq!(events["where_bound"][0]["operator"], "gte");
    assert_eq!(events["where_bound"][0]["position"], 1);
    let read_back: QueryDefinition = serde_json::from_value(events.clone()).unwrap();
    assert_eq!(read_back.where_bound, compiled(self::events()).where_bound);
}

#[test]
fn a_count_sibling_keeps_the_parameters() {
    let sibling = compiled(events()).count_sibling();
    assert_eq!(sibling.where_bound.len(), 2);
}

#[test]
fn from_where_on_a_relation_root_is_refused() {
    let mut query = events();
    query["sql_source"] = json!("v_event");
    query.as_object_mut().unwrap().remove("sql_source_kind");
    let message = refused(query);
    assert!(message.contains("reads a relation"), "{message}");
}

#[test]
fn from_where_without_a_where_is_refused() {
    let mut query = events();
    query["auto_params"]["where"] = json!(false);
    let message = refused(query);
    assert!(message.contains("auto_params.where"), "{message}");
}

#[test]
fn a_malformed_operand_is_refused() {
    for operand in ["date", "date.between", ".gte", "date.gte.x", "date.in"] {
        let message = refused(with_argument(1, "from_where", json!(operand)));
        assert!(message.contains("<field>.<op>"), "{operand}: {message}");
    }
}

#[test]
fn an_operand_of_a_field_the_type_has_not_got_is_refused() {
    let message = refused(with_argument(1, "from_where", json!("when.gte")));
    assert!(message.contains("has no field `when`"), "{message}");
}

#[test]
fn a_parameter_of_another_type_than_its_field_is_refused() {
    let message = refused(with_argument(1, "type", json!("String")));
    assert!(message.contains("own scalar or enum type"), "{message}");
}

#[test]
fn an_operand_of_a_list_field_is_refused() {
    let mut query = with_argument(1, "from_where", json!("tags.eq"));
    query["arguments"][1]["type"] = json!("[String]");
    let message = refused(query);
    assert!(message.contains("own scalar or enum type"), "{message}");
}

#[test]
fn two_parameters_reading_one_operand_are_refused() {
    let message = refused(with_argument(2, "from_where", json!("date.gte")));
    assert!(message.contains("two parameters read `where.date.gte`"), "{message}");
}

#[test]
fn a_parameter_named_like_an_argument_is_refused() {
    let message = refused(with_argument(1, "name", json!("grain")));
    assert!(message.contains("declared twice"), "{message}");
}

#[test]
fn an_auto_param_filled_from_where_is_refused() {
    let mut query = events();
    query["arguments"].as_array_mut().unwrap().push(
        json!({"name": "offset", "type": "Int", "nullable": true, "from_where": "amount.gte"}),
    );
    let message = refused(query);
    assert!(message.contains("is an auto-param"), "{message}");
}

#[test]
fn from_where_on_a_mutation_argument_is_refused() {
    let mut schema = corpus(json!([]));
    schema["mutations"] = json!([{
        "name": "createEvent",
        "return_type": "Event",
        "returns_list": false,
        "nullable": false,
        "sql_source": "fn_create_event",
        "operation": "insert",
        "arguments": [{"name": "date", "type": "Date", "nullable": false, "from_where": "date.eq"}]
    }]);
    let message = match convert(schema) {
        Ok(_) => panic!("must not compile"),
        Err(error) => format!("{error:#}"),
    };
    assert!(message.contains("only a query's arguments take it"), "{message}");
}
