//! The SQL string literal for a text value, where a query writes one into its SQL text
//! instead of binding it.

/// Render text as a SQL string literal that PostgreSQL reads back as the same text under
/// every setting of `standard_conforming_strings`.
///
/// Text without a backslash is `'…'` with each quote doubled, read the same way under every
/// setting. Text with one is an escape string, `E'…'`, with each backslash and each quote
/// doubled: an escape string's meaning does not depend on the setting.
///
/// This is the one place a text value becomes a literal: a hand-written quote-doubling
/// escaper elsewhere reads a backslash differently per setting.
#[must_use]
pub fn sql_text_literal(text: &str) -> String {
    if text.contains('\\') {
        format!("E'{}'", text.replace('\\', "\\\\").replace('\'', "''"))
    } else {
        format!("'{}'", text.replace('\'', "''"))
    }
}

#[cfg(test)]
mod tests;
