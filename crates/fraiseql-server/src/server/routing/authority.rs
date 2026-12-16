//! An HTTP/2 request's `:authority`, presented to the routes as its `Host`.
//!
//! HTTP/2 carries the host in the `:authority` pseudo-header, which reaches the router as
//! the request URI's authority, not as a `Host` header. Tenant routing reads `Host`
//! ([`TenantKeyResolver`](crate::tenancy::key::TenantKeyResolver)), so without this an
//! HTTP/2 request would name no host at all. This layer decides nothing: it only gives
//! such a request the `Host` its authority names. A request that sends `Host` keeps it.

use axum::{
    extract::Request,
    http::{HeaderValue, header::HOST},
    middleware::Next,
    response::Response,
};

/// Insert the request URI's authority as `Host` when the request has no `Host` header.
pub(super) async fn authority_as_host(mut request: Request, next: Next) -> Response {
    if !request.headers().contains_key(HOST) {
        let authority =
            request.uri().authority().and_then(|a| HeaderValue::from_str(a.as_str()).ok());
        if let Some(authority) = authority {
            request.headers_mut().insert(HOST, authority);
        }
    }
    next.run(request).await
}
