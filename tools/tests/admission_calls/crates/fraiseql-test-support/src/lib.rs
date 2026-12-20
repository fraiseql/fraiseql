//! A test-support crate: never scanned.

pub fn cookie(headers: &HeaderMap) -> Option<&HeaderValue> {
    headers.get(header::COOKIE)
}
