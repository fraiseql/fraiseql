//! UTF-8-safe string truncation helpers.
//!
//! Error, log, and audit paths routinely truncate user-controlled query text
//! for display. Slicing a `&str` at a fixed byte offset (`&s[..100]`) panics
//! when that offset lands inside a multi-byte UTF-8 character — a
//! remotely-triggerable abort if the truncated string is attacker-influenced
//! (audit H20). These helpers truncate on character boundaries instead.

/// Borrow the longest prefix of `s` that is at most `max_bytes` long and ends
/// on a UTF-8 character boundary.
///
/// Returns `s` unchanged when it already fits. Never panics and never splits a
/// character: if `max_bytes` falls inside a multi-byte character, the prefix is
/// shortened to the preceding boundary (so the result may be a few bytes
/// shorter than `max_bytes`).
#[must_use]
#[allow(clippy::string_slice)] // Reason: the loop stops `end` at a char boundary before the slice
pub fn truncate_at_char_boundary(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    // `end` is now a valid char boundary in `0..=max_bytes`; slicing is safe.
    &s[..end]
}

/// Render `s` for inclusion in an error/log message, truncated to `max_bytes`.
///
/// Returns `s` unchanged when it fits; otherwise a character-boundary-safe
/// prefix followed by a trailing `...`. This is the char-safe replacement for
/// the `if s.len() > N { format!("{}...", &s[..N]) } else { s.to_string() }`
/// snippet that was copy-pasted across the query-timeout, audit-export, and
/// error-formatting paths (audit H20).
#[must_use]
pub fn truncate_for_display(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        s.to_string()
    } else {
        format!("{}...", truncate_at_char_boundary(s, max_bytes))
    }
}

#[cfg(test)]
#[path = "text_tests.rs"]
mod text_tests;
