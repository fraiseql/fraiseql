//! The fixture's admission: its `Authorization` read and its tenant's resolution and dispatch
//! are its owner's; its cookie read is not.

pub fn authorization(headers: &HeaderMap) -> Option<&HeaderValue> {
    headers.get(header::AUTHORIZATION)
}

pub fn cookie(headers: &HeaderMap) -> Option<&HeaderValue> {
    headers.get(header::COOKIE)
}

pub fn tenant(state: &AppState, headers: &HeaderMap) -> Result<TenantDispatch, Refusal> {
    let key = dispatch::resolve_tenant_key(state, None, headers)?;
    dispatch::dispatch_to_tenant(state, key.as_deref())
}

pub async fn ended(store: &Store) -> bool {
    store.check_token(None, "sub", None).await.is_err()
}
