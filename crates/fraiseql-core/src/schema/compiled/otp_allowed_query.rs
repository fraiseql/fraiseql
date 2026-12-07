//! The statement behind `[auth.local] otp_allowed_query` (#1852).

/// Check an `otp_allowed_query` and lower its `$email` to the bound parameter `$1`.
///
/// Both the compiler and the server's boot check call this, so a hand-written config meets
/// the same rule. The address is always bound, never written into the text, and the rule
/// exists to refuse a query that could not work: this is the operator's own SQL, and what
/// stops it changing anything is the read-only transaction it runs in.
///
/// # Errors
///
/// Returns a message naming the problem unless the query is one `SELECT` that refers to
/// `$email`, with no other parameter, no comment, and no second statement.
pub fn otp_allowed_statement(query: &str) -> Result<String, String> {
    let query = query.trim();
    let first_word = query.split_whitespace().next().unwrap_or_default();
    if !first_word.eq_ignore_ascii_case("select") {
        return Err("it must be a single SELECT".to_string());
    }

    let mut statement = String::with_capacity(query.len());
    let mut refers_to_email = false;
    let mut quote = None;
    let mut rest = query;
    while let Some(c) = rest.chars().next() {
        if let Some(open) = quote {
            if c == open {
                quote = None;
            }
        } else if c == '\'' || c == '"' {
            quote = Some(c);
        } else if c == ';' {
            return Err("it must be a single statement, with no ';'".to_string());
        } else if rest.starts_with("--") || rest.starts_with("/*") {
            return Err("it must not contain a comment".to_string());
        } else if c == '$' {
            let after = rest.strip_prefix("$email").filter(|after| {
                !after.chars().next().is_some_and(|next| next.is_alphanumeric() || next == '_')
            });
            let Some(after) = after else {
                return Err(
                    "$email is the only parameter it may use, and it may not use dollar quoting"
                        .to_string(),
                );
            };
            statement.push_str("$1");
            refers_to_email = true;
            rest = after;
            continue;
        }
        statement.push(c);
        #[allow(clippy::string_slice)] // Reason: `c` is the first character of `rest`
        let after = &rest[c.len_utf8()..];
        rest = after;
    }
    if quote.is_some() {
        return Err("it has an unterminated quote".to_string());
    }
    if !refers_to_email {
        return Err("it must refer to the address as $email".to_string());
    }
    Ok(statement)
}

#[cfg(test)]
#[path = "otp_allowed_query_tests.rs"]
mod tests;
