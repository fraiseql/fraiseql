use super::sql_text_literal;

#[test]
fn text_without_a_backslash_is_a_plain_literal() {
    assert_eq!(sql_text_literal("it's"), "'it''s'");
    assert_eq!(sql_text_literal(""), "''");
}

#[test]
fn text_with_a_backslash_is_an_escape_string() {
    assert_eq!(sql_text_literal(r"a\'b"), r"E'a\\''b'");
    assert_eq!(sql_text_literal(r"\"), r"E'\\'");
}
