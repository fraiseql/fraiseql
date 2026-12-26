//! A transport that reads its own credential. `check_token` in a doc comment is not a
//! site, nor is `headers.get(header::COOKIE)`.

use axum::http::header::{self, AUTHORIZATION};

use crate::token_revocation::check_token;

/// The revocation store, called directly.
async fn withdraw(store: &Store, jti: &str) -> bool {
    store.check_token(Some(jti), "sub", None).await.is_ok()
}

/// A validated token's revocation, asked by hand.
async fn ended(state: &AppState, user: &User, token: &str, origin: &Origin) -> bool {
    revocation::check_revocation(state.revocation(), user, token, || origin.clone(), "ended")
        .await
        .is_err()
}

/// The request's tenant, resolved by hand.
fn tenant_of(state: &AppState, headers: &HeaderMap) -> Option<String> {
    crate::tenancy::dispatch::resolve_tenant_key(state, None, headers).ok().flatten()
}

/// A token's claims asked of the store by hand.
async fn claims_of(state: &AppState, jti: &str, sub: &str) -> bool {
    revocation::check_claims(state.revocation(), Some(jti), sub, None).await.is_ok()
}

/// A bearer token validated by hand, outside admission's bearer step.
async fn validated(state: &AppState, token: &str) -> bool {
    state.validator().validate_token(token).await.is_ok()
}

/// A tenant's cost meter taken by hand: the function passed as a value.
fn metered(state: &AppState, keys: &[Option<&str>]) {
    keys.iter().for_each(|key| drop(key.map(|k| dispatch::tenant_cost_meter(state, k, None))));
}

/// A tenant's executor, dispatched to by hand: the function passed as a value.
fn serve_all(state: &AppState, keys: &[Option<&str>]) {
    keys.iter().for_each(|key| drop(dispatch::dispatch_to_tenant(state, *key)));
}

/// The identity resolver, passed as a value.
fn enrich_all(items: Vec<Item>) {
    items.iter().for_each(crate::identity::resolve_request_identity);
}

/// The access cookie, read by hand.
fn cookie(headers: &HeaderMap) -> Option<&str> {
    headers.get(header::COOKIE)?.to_str().ok()
}

/// A call's `authorization` metadata, by literal, in another case.
fn token(request: &Request) -> Option<&MetadataValue> {
    request.metadata().get("Authorization")
}

impl Reader {
    /// A service account's secret header, read by hand.
    fn secret<'h>(&self, headers: &'h HeaderMap) -> Option<&'h HeaderValue> {
        headers.get(&self.header_name)
    }
}

/// The service-account header, by its constant.
fn account(headers: &HeaderMap) -> Option<&HeaderValue> {
    headers.get(&crate::service_account::SERVICE_ACCOUNT_HEADER)
}

/// The service-account header, by literal, in another case.
fn account_literal(headers: &HeaderMap) -> bool {
    headers.contains_key("X-Api-Key")
}

/// A configured secret header, by the authenticator's accessor.
fn configured<'h>(keys: &Keys, headers: &'h HeaderMap) -> Option<&'h HeaderValue> {
    headers.get(keys.header_name())
}

/// A configured secret header, by the accessor of an indexed receiver.
fn indexed<'h>(s: &State, headers: &'h HeaderMap) -> Option<&'h HeaderValue> {
    headers.get(s.list[0].header_name())
}

/// A configured secret header, by the accessor of a called receiver.
fn chained(s: &State, t: &str, headers: &HeaderMap) -> bool {
    headers.contains_key(s.keys_for(t).header_name())
}

/// A configured secret header, by the field of an indexed receiver.
fn indexed_field<'h>(s: &State, headers: &'h HeaderMap) -> Option<&'h HeaderValue> {
    headers.get(&s.list[0].header_name)
}

/// The header name held in a value, then read under another name.
fn held(headers: &HeaderMap) -> bool {
    let name = AUTHORIZATION;
    headers.contains_key(name)
}

/// Inside a macro whose arguments are expressions.
fn logged(value: &str) {
    tracing::debug!("{:?}", bearer_credential(value));
}

/// Inside a macro whose arguments are not all expressions.
fn logged_field(value: &str) {
    tracing::debug!(token = ?bearer_credential(value), "read");
}

/// Twins: each is accepted.
fn twins(headers: &mut HeaderMap, client: &Client, url: &str, token: &str) {
    // check_token(..) and headers.get(header::COOKIE) in a comment are not sites;
    let _ = "nor is store.check_token( or headers.get(header::AUTHORIZATION) in a string";
    headers.insert(header::AUTHORIZATION, value());
    headers.append(header::SET_COOKIE, value());
    let _ = client.get(url).header("Authorization", format!("Bearer {token}"));
    let _ = headers.get(header::CONTENT_TYPE);
    let _ = headers.get("x-request-id");
    let _ = headers.get(&self.tenant_header);
    headers.insert(SERVICE_ACCOUNT_HEADER, value());
    let _ = headers.get("x-api-key-id");
    let _ = headers.get(keys.header_name_of(tenant));
}

fn admitted_by_hand(principal: SecurityContext) -> AdmittedCaller {
    AdmittedCaller::from_admission(principal)
}

fn declared_by_hand(run_as: &RunAs) -> DeclaredCaller {
    DeclaredCaller::from_run_as(run_as, "job", "firing")
}

fn served_unidentified(principal: SecurityContext) -> AdmittedCaller {
    crate::admission::not_identified(principal)
}

#[cfg(test)]
mod tests {
    fn reads(headers: &HeaderMap, store: &Store) {
        let _ = headers.get(header::COOKIE);
        let _ = store.check_token(None, "sub", None);
    }
}

#[cfg(test)]
fn helper(headers: &HeaderMap) -> bool {
    headers.contains_key(header::AUTHORIZATION)
}
