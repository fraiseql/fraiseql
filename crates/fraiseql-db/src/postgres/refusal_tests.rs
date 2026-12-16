//! The message a refusal written in SQL is recognised by.

use super::refusal_identifier;

#[test]
fn the_identifier_after_forbidden_is_the_refusals() {
    assert_eq!(refusal_identifier("forbidden:region").as_deref(), Some("region"));
    assert_eq!(refusal_identifier("forbidden:order_list_2").as_deref(), Some("order_list_2"));
}

/// The identifier is a translation key, and the message is nothing but the refusal: any other
/// text is a server fault, kept from the client.
#[test]
fn any_other_message_is_not_a_refusal() {
    for message in [
        "forbidden:",
        "forbidden:Region",
        "forbidden:2region",
        "forbidden: region",
        "forbidden:region ",
        "forbidden:region extra",
        "forbidden:re-gion",
        "Forbidden:region",
        " forbidden:region",
        "permission denied for table tb_order",
        "region",
    ] {
        assert_eq!(refusal_identifier(message), None, "{message:?}");
    }
}

/// PostgreSQL's identifier length bounds the identifier: 63 bytes is one, 64 is not.
#[test]
fn the_identifier_is_at_most_63_bytes() {
    let longest = format!("r{}", "x".repeat(62));
    assert_eq!(refusal_identifier(&format!("forbidden:{longest}")), Some(longest));
    let longer = format!("r{}", "x".repeat(63));
    assert_eq!(refusal_identifier(&format!("forbidden:{longer}")), None);
}
