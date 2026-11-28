//! The arguments of one field or one directive hold each name once, however they are built.

#![allow(clippy::unwrap_used)] // Reason: test code, panics acceptable

use super::types::{Arguments, DuplicateArgument, GraphQLArgument};

fn argument(name: &str, value_json: &str) -> GraphQLArgument {
    GraphQLArgument {
        name:       name.to_string(),
        value_type: "int".to_string(),
        value_json: value_json.to_string(),
    }
}

#[test]
fn building_from_a_list_refuses_a_repeated_name_and_names_it() {
    let built = Arguments::try_from(vec![
        argument("limit", "1"),
        argument("offset", "0"),
        argument("limit", "2"),
    ]);
    assert_eq!(
        built.unwrap_err(),
        DuplicateArgument {
            name:  "limit".to_string(),
            index: 2,
        }
    );
}

#[test]
fn deserializing_refuses_a_repeated_name() {
    let json = r#"[
        {"name": "limit", "value_type": "int", "value_json": "1"},
        {"name": "limit", "value_type": "int", "value_json": "2"}
    ]"#;
    let error = serde_json::from_str::<Arguments>(json).unwrap_err().to_string();
    assert!(error.contains("the argument `limit` is given twice"), "{error}");
}

#[test]
fn an_argument_is_read_by_name_and_the_list_keeps_the_written_order() {
    let arguments =
        Arguments::try_from(vec![argument("offset", "5"), argument("limit", "10")]).unwrap();
    assert_eq!(arguments.get("limit").unwrap().value_json, "10");
    assert!(arguments.get("first").is_none());
    let names: Vec<&str> = arguments.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["offset", "limit"]);

    let json = serde_json::to_string(&arguments).unwrap();
    assert_eq!(serde_json::from_str::<Arguments>(&json).unwrap(), arguments);
}

#[test]
fn replacing_an_argument_keeps_its_place_and_removing_it_drops_only_it() {
    let mut arguments =
        Arguments::try_from(vec![argument("locale", "\"fr\""), argument("limit", "10")]).unwrap();
    assert!(arguments.replace(argument("locale", "\"fr-FR\"")));
    assert!(!arguments.replace(argument("first", "1")));
    let held: Vec<(&str, &str)> =
        arguments.iter().map(|a| (a.name.as_str(), a.value_json.as_str())).collect();
    assert_eq!(held, [("locale", "\"fr-FR\""), ("limit", "10")]);

    assert_eq!(arguments.remove("locale").unwrap().value_json, "\"fr-FR\"");
    assert!(arguments.remove("locale").is_none());
    assert_eq!(arguments.len(), 1);
}
