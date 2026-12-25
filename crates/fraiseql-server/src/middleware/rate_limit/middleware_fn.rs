//! Rate limit middleware function and supporting helpers.
//!
//! Contains the axum middleware entry-point and IP extraction logic. The subject a
//! per-user decision is keyed on comes from [`super::identity`], which verifies it —
//! this module never reads an unverified claim.

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use tracing::warn;

use super::{
    config::RateLimitConfig,
    dispatch::RateLimiter,
    identity::VerifiedSubject,
    key::{is_private_or_loopback, normalise_ip_key},
};

/// Rate limit middleware response.
///
/// Carries the number of seconds the client should wait before retrying,
/// derived from the active rate-limit configuration at the time the request
/// was rejected.  This value is emitted as both the `Retry-After` HTTP header
/// and in the GraphQL error message body.
#[derive(Debug)]
pub struct RateLimitExceeded {
    /// Seconds until the token bucket refills by at least one token.
    pub retry_after_secs: u32,
}

impl IntoResponse for RateLimitExceeded {
    fn into_response(self) -> Response {
        let retry = self.retry_after_secs;
        let retry_str = retry.to_string();
        let body = format!(
            r#"{{"errors":[{{"message":"Rate limit exceeded. Please retry after {retry} second{s}."}}]}}"#,
            s = if retry == 1 { "" } else { "s" }
        );
        (
            StatusCode::TOO_MANY_REQUESTS,
            [
                ("Content-Type", "application/json"),
                ("Retry-After", retry_str.as_str()),
            ],
            body,
        )
            .into_response()
    }
}

/// Emitted at most once when the server appears to be behind a proxy but
/// `trust_proxy_headers` is `false` — rate limiting would bucket all requests
/// under the proxy's IP in that configuration.
static PROXY_WARNING_LOGGED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// How a transport reads a client's address: by the rate limiter's `extract_real_ip`, with
/// the proxy trust the rate limiter was configured with. The default trusts no proxy
/// header and reads the peer.
#[derive(Debug, Clone, Default)]
pub struct ClientAddress {
    trust_proxy_headers: bool,
    trusted_proxy_cidrs: std::sync::Arc<[ipnet::IpNet]>,
}

impl ClientAddress {
    /// The rule `[security.rate_limiting]` configures: read `X-Forwarded-For` only when
    /// `trust_proxy_headers` is set and the peer is in `trusted_proxy_cidrs`.
    #[must_use]
    pub fn new(trust_proxy_headers: bool, trusted_proxy_cidrs: &[ipnet::IpNet]) -> Self {
        Self {
            trust_proxy_headers,
            trusted_proxy_cidrs: trusted_proxy_cidrs.into(),
        }
    }

    /// The address a request from `peer` with `headers` comes from, as the rate limiter
    /// keys it.
    #[must_use]
    pub fn of(&self, headers: &axum::http::HeaderMap, peer: Option<IpAddr>) -> String {
        extract_real_ip(headers, self.trust_proxy_headers, &self.trusted_proxy_cidrs, peer)
    }

    /// The address [`Self::of`] would read, kept unresolved: what it is read from, so a
    /// request that is never refused never pays for reading it. Resolved by
    /// [`DeferredAddress::resolve`], by the same rule.
    pub(crate) fn deferred(
        &self,
        headers: &axum::http::HeaderMap,
        peer: Option<IpAddr>,
    ) -> DeferredAddress {
        DeferredAddress {
            rule: self.clone(),
            peer,
            // Only a rule that trusts a proxy ever reads the header.
            forwarded: if self.trust_proxy_headers {
                headers.get_all(X_FORWARDED_FOR).iter().cloned().collect()
            } else {
                Vec::new()
            },
        }
    }
}

/// A client address not read yet: the peer, the `X-Forwarded-For` lines a proxy-trusting
/// rule reads, and the rule ([`ClientAddress::deferred`]).
#[derive(Debug, Clone)]
pub struct DeferredAddress {
    rule:      ClientAddress,
    peer:      Option<IpAddr>,
    forwarded: Vec<axum::http::HeaderValue>,
}

impl DeferredAddress {
    /// The address, as [`ClientAddress::of`] reads it from the same request.
    pub fn resolve(&self) -> String {
        real_ip(
            self.forwarded.iter(),
            self.rule.trust_proxy_headers,
            &self.rule.trusted_proxy_cidrs,
            self.peer,
        )
    }
}

/// The header a trusted proxy names the client in.
const X_FORWARDED_FOR: &str = "x-forwarded-for";

/// The client IP a request is rate-limited as: the forwarded client when the peer is a
/// trusted proxy, the peer otherwise.
///
/// From a trusted proxy, the client is the one [`forwarded_client`] reads from
/// `X-Forwarded-For`. Falls back to the TCP peer address when the header names none or
/// `trust_proxy` is false. `X-Real-IP` is never read: a proxy that sets it overwrites
/// it, one that does not passes the client's own value through, and nothing here can
/// tell which one is in front.
///
/// Every transport keys its IP limit by this one rule (#1638): it takes the headers
/// and the peer rather than an axum request so gRPC, which never has one, can call it.
/// A request whose peer is unknown and whose headers are not trusted is keyed
/// `unknown`, one bucket for all such requests.
///
/// **Security**: only enable `trust_proxy` when the server is guaranteed to sit
/// behind a proxy that sets these headers; otherwise clients can spoof the IP.
pub fn extract_real_ip(
    headers: &axum::http::HeaderMap,
    trust_proxy: bool,
    trusted_cidrs: &[ipnet::IpNet],
    peer: Option<IpAddr>,
) -> String {
    real_ip(headers.get_all(X_FORWARDED_FOR).iter(), trust_proxy, trusted_cidrs, peer)
}

/// [`extract_real_ip`]'s rule, over the request's `X-Forwarded-For` lines rather than its
/// headers: the one body both [`extract_real_ip`] and [`DeferredAddress::resolve`] run.
fn real_ip<'h>(
    forwarded: impl IntoIterator<Item = &'h axum::http::HeaderValue>,
    trust_proxy: bool,
    trusted_cidrs: &[ipnet::IpNet],
    peer: Option<IpAddr>,
) -> String {
    // The peer always parses; `normalise_ip_key` still applies the IPv6 /64 collapse, so
    // a direct IPv6 client cannot mint a bucket per address either.
    let peer_key = || {
        peer.map_or_else(
            || "unknown".to_string(),
            |ip| normalise_ip_key(&ip.to_string()).unwrap_or_else(|| ip.to_string()),
        )
    };
    if trust_proxy {
        // If trusted_cidrs is non-empty, verify the direct connection IP is a known proxy.
        if !trusted_cidrs.is_empty() {
            let from_trusted_proxy = peer.is_some_and(|direct| {
                // A dual-stack listener reports an IPv4 peer as `::ffff:a.b.c.d`.
                let direct = direct.to_canonical();
                trusted_cidrs.iter().any(|cidr| cidr.contains(&direct))
            });
            if !from_trusted_proxy {
                tracing::debug!(
                    direct = ?peer,
                    "Connection not from a trusted proxy CIDR; ignoring X-Forwarded-For"
                );
                return peer_key();
            }
        }

        if let Some(key) = forwarded_client(forwarded, trusted_cidrs) {
            return key;
        }
    } else if peer.is_some_and(is_private_or_loopback)
        && !PROXY_WARNING_LOGGED.load(std::sync::atomic::Ordering::Relaxed)
        && !PROXY_WARNING_LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed)
    {
        // The one reliable signal that a proxy sits in front: a request actually arriving
        // from a private address. The bind address is not one — `0.0.0.0` in a container
        // looks the same behind a proxy and exposed directly — so nothing is guessed at
        // boot. The auth endpoint rules run in every deployment, so this is
        // no longer only a global-limit concern: every user's sign-in shares one bucket.
        warn!(
            peer_ip = ?peer,
            "Rate limiter: peer address is loopback/RFC-1918 — server appears to be \
             behind a reverse proxy. All requests will share a single rate-limit bucket, \
             including the per-client auth endpoint rules, so once one fills, sign-in fails \
             for every user behind the proxy. Set `trust_proxy_headers = true` and \
             `trusted_proxy_cidrs` in [security.rate_limiting] to key on the forwarded \
             client address."
        );
    }
    peer_key()
}

/// The client `X-Forwarded-For` names, as seen by the proxies in `trusted_cidrs`.
///
/// Every proxy appends the address it received the request from, so the entries a
/// client sends come first and the ones the proxies add come last. The chain is read
/// from the right: each entry inside `trusted_cidrs` is a proxy of this deployment and is
/// skipped, and the first one outside them is the client. Every line of the header is
/// read, in order, as one list. When every entry is a trusted proxy the leftmost is the
/// client; an entry that is not an address ends the walk, with the leftmost trusted
/// entry before it, if any, as the client. `None` when the header names no client.
fn forwarded_client<'h>(
    forwarded: impl IntoIterator<Item = &'h axum::http::HeaderValue>,
    trusted_cidrs: &[ipnet::IpNet],
) -> Option<String> {
    let hops: Vec<Option<&str>> = forwarded
        .into_iter()
        .flat_map(|line| match line.to_str() {
            Ok(line) => line.split(',').map(Some).collect::<Vec<_>>(),
            Err(_) => vec![None],
        })
        .collect();
    let mut leftmost_trusted = None;
    for hop in hops.into_iter().rev() {
        // A dual-stack proxy writes an IPv4 hop as `::ffff:a.b.c.d`: it is matched and
        // keyed as the IPv4 address it is.
        let Some(ip) = hop
            .and_then(|hop| hop.trim().parse::<IpAddr>().ok())
            .map(|ip| ip.to_canonical())
        else {
            break;
        };
        if !trusted_cidrs.iter().any(|cidr| cidr.contains(&ip)) {
            return normalise_ip_key(&ip.to_string());
        }
        leftmost_trusted = Some(ip);
    }
    leftmost_trusted.and_then(|ip| normalise_ip_key(&ip.to_string()))
}

/// Rate limiting middleware for GraphQL requests.
///
/// Decision order:
/// 1. Per-path limit (auth endpoints) — always checked, uses path-specific window.
/// 2. Per-user limit — when the deployment configured a validator and this request's token
///    **verifies** against it. The subject then gets `rps_per_user` (default 10× `rps_per_ip`)
///    instead of the shared IP bucket, which is the point: many authenticated users behind one
///    egress address are not one client.
/// 3. Per-IP limit — everything else, including a token that fails to verify. A forged JWT
///    therefore cannot mint a bucket, which is what #1143 established and #1171 restored the
///    allowance without giving up.
///
/// # Errors
///
/// Returns `RateLimitExceeded` if the per-path, per-user, or per-IP rate limit is exceeded.
#[allow(clippy::cognitive_complexity)] // Reason: multi-dimension rate limiting (per-path, per-user, per-IP) with config lookups
pub async fn rate_limit_middleware(
    mut req: Request<Body>,
    next: Next,
) -> Result<Response, RateLimitExceeded> {
    // Get or create rate limiter from state
    let limiter = req
        .extensions()
        .get::<Arc<RateLimiter>>()
        .cloned()
        .unwrap_or_else(|| Arc::new(RateLimiter::new(RateLimitConfig::default())));

    // The shipped binary serves with connect info. A router served without it (an
    // embedding, a direct call) has no peer: every such caller is the one `unknown`
    // client, limited together, rather than refused with a 500 the auth rules never
    // reach.
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|ci| ci.0.ip());
    let ip = limiter.client_address().of(req.headers(), peer);
    let path = req.uri().path().to_string();

    // ── Per-path limit (strictest, always enforced) ───────────────────────
    let path_result = limiter.check_path_limit(&path, &ip).await;
    if !path_result.allowed {
        warn!(ip = %ip, path = %path, "Per-path rate limit exceeded");
        return Err(RateLimitExceeded {
            retry_after_secs: path_result.retry_after_secs,
        });
    }

    // The auth rules run without the global limit. With it off there is no
    // per-IP or per-user budget to charge, and none to report in the headers.
    if !limiter.config().enabled {
        return Ok(next.run(req).await);
    }

    // #1143: `X-Tenant-ID` is still not read here, and an *unverified* JWT `sub` never
    // will be. Both were folded into bucket keys without validation, and a fresh key is
    // a fresh *full* bucket — so varying either did not merely grow the map, it handed
    // the caller an unlimited budget. Measured then: 50 of 50 requests allowed against
    // `rps_per_ip = 1, burst = 1`, from one IP, unauthenticated.
    //
    // #1171 restores the per-user allowance on the only footing that is not that bypass:
    // a subject the deployment's own validator accepts. `VerifiedSubject::subject`
    // answers `None` for a missing, malformed, unsigned, expired or forged token, and
    // `None` buckets on the IP — infrastructure-derived, and not inflatable by the
    // caller. gRPC has kept its per-user limit throughout, because it authenticates
    // first.
    let validated = match req.extensions().get::<Arc<VerifiedSubject>>().cloned() {
        Some(identity) => identity.validated(req.headers()).await,
        None => None,
    };
    let verified_subject = validated.as_ref().and_then(|v| v.subject().map(str::to_owned));
    // The auth layer admits this answer rather than asking the validator again.
    if let Some(validated) = validated {
        req.extensions_mut().insert(validated);
    }

    // ── Per-user limit, or per-IP ─────────────────────────────────────────
    //
    // One or the other, never both: a verified caller's budget must not also be spent
    // from the address it shares with every other caller behind the same proxy, which
    // is the gap #1171 names.
    let (limit_result, limit_for_header) = if let Some(ref subject) = verified_subject {
        let result = limiter.check_user_limit(subject).await;
        if !result.allowed {
            // The subject is verified, so this is safe to log: it names a caller the
            // deployment already authenticated, not a string an anonymous client chose.
            warn!(user_id = %subject, "Per-user rate limit exceeded");
            return Err(RateLimitExceeded {
                retry_after_secs: result.retry_after_secs,
            });
        }
        (result, limiter.config().rps_per_user)
    } else {
        let result = limiter.check_ip_limit(&ip).await;
        if !result.allowed {
            warn!(ip = %ip, "IP rate limit exceeded");
            return Err(RateLimitExceeded {
                retry_after_secs: result.retry_after_secs,
            });
        }
        (result, limiter.config().rps_per_ip)
    };

    let remaining = limit_result.remaining;

    let response = next.run(req).await;

    // Add rate limit headers
    let mut response = response;
    // The header reports the budget this request was actually measured against, which
    // is `rps_per_user` for a verified caller. Reporting `rps_per_ip` to a client whose
    // real allowance is ten times that is a client-visible lie about its own quota.
    let limit = limit_for_header;
    if let Ok(limit_value) = format!("{limit}").parse() {
        response.headers_mut().insert("X-RateLimit-Limit", limit_value);
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    // Reason: remaining tokens is a small non-negative count that fits in u32
    if let Ok(remaining_value) = format!("{}", remaining as u32).parse() {
        response.headers_mut().insert("X-RateLimit-Remaining", remaining_value);
    }

    Ok(response)
}
