//! A test file: never scanned.

fn reads(headers: &HeaderMap) -> bool {
    headers.contains_key(header::AUTHORIZATION)
}
