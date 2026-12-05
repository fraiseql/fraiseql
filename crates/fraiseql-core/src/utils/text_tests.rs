use super::*;

#[test]
fn short_string_unchanged() {
    assert_eq!(truncate_at_char_boundary("hello", 100), "hello");
    assert_eq!(truncate_for_display("hello", 100), "hello");
}

#[test]
fn exact_length_unchanged() {
    assert_eq!(truncate_at_char_boundary("abcde", 5), "abcde");
    assert_eq!(truncate_for_display("abcde", 5), "abcde");
}

#[test]
fn ascii_truncates_at_limit() {
    let s = "a".repeat(200);
    assert_eq!(truncate_at_char_boundary(&s, 50).len(), 50);
    let display = truncate_for_display(&s, 50);
    assert!(display.ends_with("..."));
    assert_eq!(display.len(), 53);
}

#[test]
fn does_not_split_multibyte_char() {
    // "é" is two bytes (0xC3 0xA9). A cut at an odd byte must step back to
    // the preceding boundary rather than panic.
    let s = "é".repeat(10); // 20 bytes
    let truncated = truncate_at_char_boundary(&s, 5);
    // 5 lands mid-char → step back to 4 (two whole 'é').
    assert_eq!(truncated, "éé");
    assert!(s.is_char_boundary(truncated.len()));
}

#[test]
fn display_preserves_validity_on_multibyte() {
    let s = "héllo wörld ".repeat(20);
    for max in 0..s.len() {
        let out = truncate_for_display(&s, max);
        // Must always be valid UTF-8 (String guarantees it) and never panic.
        assert!(out.is_char_boundary(0));
    }
}

#[test]
fn zero_max_bytes() {
    assert_eq!(truncate_at_char_boundary("abc", 0), "");
    assert_eq!(truncate_for_display("abc", 0), "...");
}
