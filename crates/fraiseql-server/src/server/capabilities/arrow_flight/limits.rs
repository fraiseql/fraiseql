//! The server's rate limits on Flight, charged as HTTP and gRPC charge them: the handshake
//! and every call without a session to the client address, a session call to its user.
//! The client address is read once per call, by the HTTP rule, and handed to the call as
//! its [`CallerAddress`](fraiseql_arrow::CallerAddress): the address the limit charges is the
//! one a refusal's record names.

use std::{
    net::IpAddr,
    sync::Arc,
    task::{Context, Poll},
};

use futures::future::BoxFuture;
use tracing::warn;

use crate::middleware::{ClientAddress, RateLimiter};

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
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), tonic::Status>> + Send + 'a>>
    {
        Box::pin(async move {
            let checked = self.0.check_user_limit(user_id).await;
            if checked.allowed {
                Ok(())
            } else {
                warn!(user_id, "Arrow Flight rate limit exceeded for a user");
                Err(refusal(USER_REFUSAL, checked.retry_after_secs))
            }
        })
    }
}

/// The layer every Flight call passes: it reads the call's client address once, by the
/// HTTP rule, and hands it to the call.
///
/// With a limiter, it charges that address: the handshake, and every call that carries no
/// `authorization`, so no session, before it is served; a call whose `authorization` fails
/// the session check, after it is refused. A session call that is admitted is charged to
/// its user ([`UserLimit`]), and not also to the address it shares.
#[derive(Clone)]
pub(super) struct CallerLayer {
    pub(super) client_address: ClientAddress,
    pub(super) limiter:        Option<Arc<RateLimiter>>,
}

impl<S> tower::Layer<S> for CallerLayer {
    type Service = Caller<S>;

    fn layer(&self, inner: S) -> Self::Service {
        Caller {
            inner,
            client_address: self.client_address.clone(),
            limiter: self.limiter.clone(),
        }
    }
}

/// [`CallerLayer`]'s service.
#[derive(Clone)]
pub(super) struct Caller<S> {
    inner:          S,
    client_address: ClientAddress,
    limiter:        Option<Arc<RateLimiter>>,
}

impl<S, B> tower::Service<http::Request<B>> for Caller<S>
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

    fn call(&mut self, mut req: http::Request<B>) -> Self::Future {
        // The service polled ready is the one called; a fresh clone takes its place.
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        let before = req.uri().path() == HANDSHAKE
            || matches!(
                crate::admission::credential::authorization(req.headers()),
                crate::admission::credential::Authorization::Absent
            );
        // The client address by the HTTP and gRPC rule: proxy headers count only from a
        // trusted proxy, and the peer otherwise. Read once: the limit below charges it, and
        // the call's refusals are recorded as from it.
        let address = self.client_address.of(req.headers(), peer_ip(&req));
        req.extensions_mut().insert(fraiseql_arrow::CallerAddress(address.clone()));
        let Some(limiter) = self.limiter.clone() else {
            return Box::pin(inner.call(req));
        };
        Box::pin(async move {
            if before {
                let checked = limiter.check_ip_limit(&address).await;
                if !checked.allowed {
                    return Ok(refuse_address(&address, checked.retry_after_secs));
                }
            }
            let response = inner.call(req).await?;
            // A call whose `authorization` failed the session check had no session: it is
            // charged to the address after the fact, and refused as over the address's
            // budget once that is spent, so a stream of bad tokens is throttled as HTTP
            // throttles it. A session call that was admitted is not charged here.
            if !before
                && tonic::Status::from_header_map(response.headers())
                    .is_some_and(|status| status.code() == tonic::Code::Unauthenticated)
            {
                let checked = limiter.check_ip_limit(&address).await;
                if !checked.allowed {
                    return Ok(refuse_address(&address, checked.retry_after_secs));
                }
            }
            Ok(response)
        })
    }
}

/// The refusal of a call over its client address's budget.
fn refuse_address(address: &str, retry_after_secs: u32) -> http::Response<tonic::body::Body> {
    warn!(ip = %address, "Arrow Flight rate limit exceeded for a client address");
    refusal(ADDRESS_REFUSAL, retry_after_secs).into_http()
}

/// A refusal over a rate limit, naming the limiter's wait in `retry-after-ms` metadata:
/// the wait HTTP names in seconds in `Retry-After`, in the milliseconds gRPC clients
/// read. A wait of 0 names none.
fn refusal(message: &str, retry_after_secs: u32) -> tonic::Status {
    let mut status = tonic::Status::resource_exhausted(message);
    if retry_after_secs > 0 {
        let millis = u64::from(retry_after_secs) * 1000;
        status.metadata_mut().insert("retry-after-ms", millis.into());
    }
    status
}

/// The connection's peer, as tonic records it.
fn peer_ip<B>(req: &http::Request<B>) -> Option<IpAddr> {
    req.extensions()
        .get::<tonic::transport::server::TcpConnectInfo>()
        .and_then(tonic::transport::server::TcpConnectInfo::remote_addr)
        .map(|addr| addr.ip())
}
