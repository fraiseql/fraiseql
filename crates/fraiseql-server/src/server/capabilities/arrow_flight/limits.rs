//! The server's rate limits on Flight, charged as HTTP and gRPC charge them: the handshake
//! and every call without a session to the client address, a session call to its user.

use std::{
    net::IpAddr,
    sync::Arc,
    task::{Context, Poll},
};

use futures::future::BoxFuture;
use tracing::warn;

use crate::middleware::RateLimiter;

/// The refusal of a call over its client address's budget.
const ADDRESS_REFUSAL: &str = "Rate limit exceeded for this client address";
/// The refusal of a session call over its user's budget.
const USER_REFUSAL: &str = "Rate limit exceeded for this user";
/// The handshake's path: the one call that opens a session.
const HANDSHAKE: &str = "/arrow.flight.protocol.FlightService/Handshake";

/// A session call's user, charged to the server's per-user limit: the same buckets HTTP
/// and gRPC charge, so a user's budget is one budget across transports.
pub(super) struct UserLimit(pub(super) Arc<RateLimiter>);

impl fraiseql_arrow::SessionCallLimit for UserLimit {
    fn admit<'a>(
        &'a self,
        user_id: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            if self.0.check_user_limit(user_id).await.allowed {
                Ok(())
            } else {
                warn!(user_id, "Arrow Flight rate limit exceeded for a user");
                Err(USER_REFUSAL.to_string())
            }
        })
    }
}

/// The layer charging the client address: the handshake, and every call that carries no
/// `authorization`, so no session, before it is served; a call whose `authorization` fails
/// the session check, after it is refused. A session call that is admitted is charged to
/// its user ([`UserLimit`]), and not also to the address it shares.
#[derive(Clone)]
pub(super) struct AddressLimitLayer(pub(super) Arc<RateLimiter>);

impl<S> tower::Layer<S> for AddressLimitLayer {
    type Service = AddressLimit<S>;

    fn layer(&self, inner: S) -> Self::Service {
        AddressLimit {
            inner,
            limiter: Arc::clone(&self.0),
        }
    }
}

/// [`AddressLimitLayer`]'s service.
#[derive(Clone)]
pub(super) struct AddressLimit<S> {
    inner:   S,
    limiter: Arc<RateLimiter>,
}

impl<S, B> tower::Service<http::Request<B>> for AddressLimit<S>
where
    S: tower::Service<http::Request<B>, Response = http::Response<tonic::body::Body>>
        + Clone
        + Send
        + 'static,
    S::Future: Send + 'static,
    B: Send + 'static,
{
    type Error = S::Error;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;
    type Response = S::Response;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: http::Request<B>) -> Self::Future {
        // The service polled ready is the one called; a fresh clone takes its place.
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        let before = req.uri().path() == HANDSHAKE
            || !req.headers().contains_key(http::header::AUTHORIZATION);
        // The client address by the HTTP and gRPC rule: proxy headers count only from a
        // trusted proxy, and the peer otherwise.
        let config = self.limiter.config();
        let address = crate::middleware::rate_limit::extract_real_ip(
            req.headers(),
            config.trust_proxy_headers,
            &config.trusted_proxy_cidrs,
            peer_ip(&req),
        );
        let limiter = Arc::clone(&self.limiter);
        Box::pin(async move {
            if before && !limiter.check_ip_limit(&address).await.allowed {
                return Ok(refuse_address(&address));
            }
            let response = inner.call(req).await?;
            // A call whose `authorization` failed the session check had no session: it is
            // charged to the address after the fact, and refused as over the address's
            // budget once that is spent, so a stream of bad tokens is throttled as HTTP
            // throttles it. A session call that was admitted is not charged here.
            if !before
                && tonic::Status::from_header_map(response.headers())
                    .is_some_and(|status| status.code() == tonic::Code::Unauthenticated)
                && !limiter.check_ip_limit(&address).await.allowed
            {
                return Ok(refuse_address(&address));
            }
            Ok(response)
        })
    }
}

/// The refusal of a call over its client address's budget.
fn refuse_address(address: &str) -> http::Response<tonic::body::Body> {
    warn!(ip = %address, "Arrow Flight rate limit exceeded for a client address");
    tonic::Status::resource_exhausted(ADDRESS_REFUSAL).into_http()
}

/// The connection's peer, as tonic records it.
fn peer_ip<B>(req: &http::Request<B>) -> Option<IpAddr> {
    req.extensions()
        .get::<tonic::transport::server::TcpConnectInfo>()
        .and_then(tonic::transport::server::TcpConnectInfo::remote_addr)
        .map(|addr| addr.ip())
}
