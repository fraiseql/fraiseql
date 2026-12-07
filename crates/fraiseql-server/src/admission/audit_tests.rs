//! The audit record's context: quoted values, so a value cannot add a field.
#![allow(clippy::unwrap_used)] // Reason: test code
#![allow(clippy::string_slice)] // Reason: test code, a panic fails the test

use super::context;

/// Parse a context back into its fields, as a reader of the record would: `name="value"`
/// pairs joined by `; `, each value a JSON string.
fn fields(context: &str) -> Vec<(String, String)> {
    let mut fields = Vec::new();
    let mut rest = context;
    while !rest.is_empty() {
        let (name, after) = rest.split_once('=').unwrap();
        let mut stream = serde_json::Deserializer::from_str(after).into_iter::<String>();
        let value = stream.next().unwrap().unwrap();
        let consumed = stream.byte_offset();
        fields.push((name.to_string(), value));
        rest = after[consumed..].strip_prefix("; ").unwrap_or(&after[consumed..]);
    }
    fields
}

#[test]
fn each_present_field_is_named_and_quoted() {
    let context = context(&[
        ("peer_ip", Some("198.51.100.7")),
        ("tenant", None),
        ("requested_tenant", Some("acme")),
    ]);
    assert_eq!(context, r#"peer_ip="198.51.100.7"; requested_tenant="acme""#);
}

#[test]
fn a_value_naming_another_field_stays_one_value() {
    let hostile = r#"x"; tenant="p1844b"; requested_tenant=y\"#;
    let context = context(&[
        ("peer_ip", Some("198.51.100.7")),
        ("tenant", Some("p1844a")),
        ("requested_tenant", Some(hostile)),
    ]);
    assert_eq!(
        fields(&context),
        [
            ("peer_ip".to_string(), "198.51.100.7".to_string()),
            ("tenant".to_string(), "p1844a".to_string()),
            ("requested_tenant".to_string(), hostile.to_string()),
        ],
        "{context}"
    );
}

#[test]
fn a_long_value_is_cut_on_a_character_boundary() {
    let long = "é".repeat(200);
    let context = context(&[("requested_tenant", Some(long.as_str()))]);
    let [(_, value)] = fields(&context).try_into().unwrap();
    assert!(value.len() <= super::MAX_VALUE_LEN && long.starts_with(&value), "{value}");
}

#[test]
fn a_bounded_context_keeps_a_value_to_its_own_bound() {
    let statement = "x".repeat(super::MAX_VALUE_LEN * 2);
    let context = super::context_bounded(&[("sql", Some(statement.as_str()))], 1024);
    let [(_, value)] = fields(&context).try_into().unwrap();
    assert_eq!(value, statement);
    let cut = super::context_bounded(&[("sql", Some(statement.as_str()))], 10);
    let [(_, value)] = fields(&cut).try_into().unwrap();
    assert_eq!(value, "x".repeat(10));
}
