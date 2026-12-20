//! A listed site, and a listed site that is gone.

pub fn presence(headers: &HeaderMap) -> bool {
    headers.contains_key(header::COOKIE)
}

pub fn gone(headers: &HeaderMap) -> bool {
    headers.is_empty()
}
