//! Bracket operator parsing for REST queries.
//!
//! Handles `?field[op]=value` syntax.

/// Parse a bracket key like `name[icontains]` into `("name", "icontains")`.
#[must_use]
pub fn parse_bracket_key(key: &str) -> Option<(String, String)> {
    let open = key.find('[')?;
    let close = key.find(']')?;
    if close <= open + 1 || close != key.len() - 1 {
        return None;
    }
    #[allow(clippy::string_slice)] // Reason: `open` is the offset of an ASCII `[`
    let field = &key[..open];
    #[allow(clippy::string_slice)] // Reason: `open` and `close` are offsets of an ASCII `[` and `]`
    let op = &key[open + 1..close];
    if field.is_empty() || op.is_empty() {
        return None;
    }
    Some((field.to_string(), op.to_string()))
}
