//! The fixture's admission: its `Authorization` read is its owner's; its cookie read is not.

pub fn authorization(headers: &HeaderMap) -> Option<&HeaderValue> {
    headers.get(header::AUTHORIZATION)
}

pub fn cookie(headers: &HeaderMap) -> Option<&HeaderValue> {
    headers.get(header::COOKIE)
}

pub async fn ended(store: &Store) -> bool {
    store.check_token(None, "sub", None).await.is_err()
}
