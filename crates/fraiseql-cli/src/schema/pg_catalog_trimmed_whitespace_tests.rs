use super::TRIMMED_WHITESPACE;

/// The set is exactly the characters `str::trim` strips, over every code point.
#[test]
fn the_set_is_rusts_whitespace() {
    let listed: std::collections::BTreeSet<char> = TRIMMED_WHITESPACE.chars().collect();
    let rust: std::collections::BTreeSet<char> = (0..=u32::from(char::MAX))
        .filter_map(char::from_u32)
        .filter(|c| c.is_whitespace())
        .collect();
    assert_eq!(listed, rust);
    assert_eq!(listed.len(), TRIMMED_WHITESPACE.chars().count(), "no character twice");
}
