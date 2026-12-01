//! How `/metrics` shortens a query text into a label value.

use super::truncate_label;

/// A label keeps at most 80 characters, cut between characters: a two-byte character that
/// straddles byte 80 is kept whole, as the 80th character, and nothing after it is.
#[test]
fn a_label_is_cut_after_its_eightieth_character_not_inside_one() {
    let text = format!("{}é tail", "a".repeat(79));
    assert_eq!(truncate_label(&text, 80), format!("{}é", "a".repeat(79)));
}

/// A text of 80 characters or fewer is kept whole, whatever its length in bytes.
#[test]
fn a_label_of_eighty_characters_is_kept_whole() {
    let text = "é".repeat(80);
    assert_eq!(truncate_label(&text, 80), text);
}

/// The cut comes before the escaping, so an escape is never split.
#[test]
fn a_label_is_escaped_after_it_is_cut() {
    let text = format!("{}\"x", "a".repeat(79));
    assert_eq!(truncate_label(&text, 80), format!("{}\\\"", "a".repeat(79)));
}
