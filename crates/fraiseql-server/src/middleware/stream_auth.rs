//! Mid-delivery authorization for long-lived responses.
//!
//! The HTTP auth middleware validates a principal **once**, at request entry. That is
//! the whole of the guarantee for a buffered response, which is over in milliseconds.
//! It is not the whole of the guarantee for a response that stays open: a subscription
//! runs for an unbounded duration, and a `@stream` delivery runs for as long as the
//! result set takes. Over that window a token can expire, be revoked individually, or
//! be caught by a `revoke-all` epoch — and a transport that only checked at entry keeps
//! serving the revoked principal until the connection happens to end.
//!
//! [`StreamAuthGuard`] is the one implementation of that re-check, shared by every
//! long-lived transport, so the two cannot answer the question differently. Beyond the
//! token, it re-identifies the subject: a subject `[identity.enrichment]` no longer
//! resolves stops being served, as a new request from it would be refused.

use std::sync::Arc;

use axum::http::HeaderMap;
use fraiseql_core::security::SecurityContext;

use crate::{
    admission::{
        AdmissionPolicy, Origin,
        audit::{self, Kind},
    },
    middleware::oidc_auth::SessionTokenClaims,
    routes::graphql::AppState,
    token_revocation::TokenRevocationManager,
};

/// Why a long-lived response stops being served. Each transport words it on its own wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamRefusal {
    /// The token no longer authenticates: expired, revoked, missing a required `jti`, or
    /// uncheckable under a fail-closed revocation posture.
    Unauthenticated(&'static str),
    /// The subject is no longer admitted: the identity resolver denies it.
    Forbidden(&'static str),
    /// The identity resolver could not answer, so the subject cannot be admitted.
    Unavailable(&'static str),
}

impl StreamRefusal {
    /// The reason the client is told.
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Unauthenticated(reason) | Self::Forbidden(reason) | Self::Unavailable(reason) => {
                reason
            },
        }
    }

    /// The error code `/graphql` answers the same refusal with.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Unauthenticated(_) => "UNAUTHENTICATED",
            Self::Forbidden(_) => "FORBIDDEN",
            Self::Unavailable(_) => "SERVICE_UNAVAILABLE",
        }
    }
}

/// What re-identifies a subject: the principal as the auth layer produced it, before
/// any enrichment, and the request it was admitted with.
#[derive(Clone)]
struct IdentityRecheck {
    app:           AppState,
    headers:       HeaderMap,
    /// The connection's peer, the address a refusal is recorded from.
    peer:          Option<std::net::IpAddr>,
    /// `None` when the auth layer produced no principal: the subject is identified again
    /// from the request alone, as admission identified it (an API key on its headers).
    authenticated: Option<SecurityContext>,
    policy:        AdmissionPolicy,
    /// For a subject the auth layer did not produce, when its key is next looked up.
    key_lookup:    Option<KeyLookup>,
}

/// How often a subject identified from the request alone is identified again.
///
/// Its key is looked up in the key store, so at most once per `every`, the first one
/// interval after the response opened; between lookups the response keeps the principal
/// the last one identified. A zero interval looks it up at every re-check.
#[derive(Clone)]
struct KeyLookup {
    every: std::time::Duration,
    due:   tokio::time::Instant,
    /// How many lookups ran, for the tests that pin the cadence.
    #[cfg(test)]
    done:  usize,
}

impl KeyLookup {
    fn new(every: std::time::Duration) -> Self {
        Self {
            every,
            due: tokio::time::Instant::now() + every,
            #[cfg(test)]
            done: 0,
        }
    }

    /// Whether a lookup is due now; when it is, it counts as run.
    fn take(&mut self) -> bool {
        if tokio::time::Instant::now() < self.due {
            return false;
        }
        self.ran();
        true
    }

    /// A lookup ran, whichever path identified the subject: the next is due one interval
    /// from now.
    fn ran(&mut self) {
        self.due = tokio::time::Instant::now() + self.every;
        #[cfg(test)]
        {
            self.done += 1;
        }
    }
}

/// The per-delivery authorization guard for a long-lived response (#771, #958).
///
/// - **Expiry** is a clock comparison against the principal's `expires_at` (the JWT `exp` claim;
///   service-account principals carry their mint-time ceiling).
/// - **Revocation** consults the configured revocation store (never the `IdP`) with the token's
///   `jti`/`iat` claims, exactly like the HTTP middleware does at request time. It applies only to
///   JWT principals (the claims extension is the marker); a store outage follows the manager's
///   configured fail-open/fail-closed posture.
///
/// The claims extension being the marker is why an auth layer that authenticates a
/// principal without inserting `SessionTokenClaims` silently disables the revocation
/// half of this guard for every connection it admits (#1112).
#[derive(Clone)]
pub struct StreamAuthGuard {
    /// When the principal's token expires. `None` for anonymous connections.
    expires_at: Option<fraiseql_time::Timestamp>,
    /// The principal's subject, for the revocation `revoke-all` epoch check.
    sub:        Option<String>,
    /// The validated bearer token's `jti`/`iat` claims. `None` when the
    /// connection did not authenticate with a JWT — which also disables the
    /// revocation re-check for it.
    claims:     Option<SessionTokenClaims>,
    /// The revocation store to consult, when configured.
    revocation: Option<Arc<TokenRevocationManager>>,
    /// The subject's identity, re-resolved on every full re-check. `None` for an
    /// anonymous connection, or a transport mounted without application state.
    identity:   Option<IdentityRecheck>,
}

impl StreamAuthGuard {
    /// Build a guard for `principal`, with the token claims and revocation manager the
    /// request carried.
    #[must_use]
    pub fn new(
        principal: Option<&SecurityContext>,
        claims: Option<SessionTokenClaims>,
        revocation: Option<Arc<TokenRevocationManager>>,
    ) -> Self {
        Self {
            expires_at: principal.map(|p| p.expires_at),
            sub: principal.map(|p| p.user_id.to_string()),
            // Revocation is a JWT concern: without decoded token claims there is
            // no jti/iat to check (anonymous or service-account connection).
            revocation: if claims.is_some() { revocation } else { None },
            claims,
            identity: None,
        }
    }

    /// Re-identify the subject on every full re-check, as `policy` admitted it.
    ///
    /// `authenticated` is the principal the auth layer produced, **before** enrichment:
    /// an enriched principal already carries what a resolve would merge, and resolving it
    /// again would only confirm the answer it was admitted with. `None` when the auth
    /// layer produced none: the subject is identified again from the request alone, as
    /// admission identified it, its key looked up at most once per the application's
    /// `stream_key_recheck_interval`. A refusal is recorded as from `peer`.
    #[must_use]
    pub fn with_identity(
        mut self,
        app: Option<&AppState>,
        headers: &HeaderMap,
        peer: Option<std::net::IpAddr>,
        authenticated: Option<SecurityContext>,
        policy: AdmissionPolicy,
    ) -> Self {
        self.identity = app.map(|app| IdentityRecheck {
            app: app.clone(),
            headers: headers.clone(),
            peer,
            key_lookup: authenticated
                .is_none()
                .then(|| KeyLookup::new(app.stream_key_recheck_interval)),
            authenticated,
            policy,
        });
        self
    }

    /// Whether any mid-delivery re-check applies to this principal.
    #[must_use]
    pub const fn applies(&self) -> bool {
        self.expires_at.is_some()
    }

    /// Has the principal's token expired?
    fn expired(&self) -> bool {
        self.expires_at.is_some_and(|exp| exp <= fraiseql_time::Timestamp::now())
    }

    /// Record that the response served as `principal` is closed, at [`audit::RECHECK`]:
    /// from the client address its request was admitted from, as admission names it. A
    /// guard with no application state names the address of a request with no peer.
    fn record(&self, kind: Kind, reason: &'static str, principal: Option<&SecurityContext>) {
        let address = match self.identity.as_ref() {
            Some(identity) => identity.app.client_address.of(&identity.headers, identity.peer),
            None => crate::middleware::ClientAddress::default().of(&HeaderMap::new(), None),
        };
        audit::record(kind, reason, &Origin::new(address, principal), audit::RECHECK, None);
    }

    /// Refuse an expired principal, recording the close.
    fn refuse_expired(&self, principal: Option<&SecurityContext>) -> StreamRefusal {
        self.record(Kind::AuthFailure, crate::admission::TOKEN_EXPIRED, principal);
        StreamRefusal::Unauthenticated(crate::admission::TOKEN_EXPIRED)
    }

    /// The full re-check of the response served as `principal`: expiry, revocation, and
    /// the subject's identity, answering how the subject is identified now. An expiry or
    /// a revocation is recorded here; an identity refusal is recorded by admission.
    ///
    /// # Errors
    ///
    /// [`StreamRefusal::Unauthenticated`] when the principal has expired, has been
    /// revoked, lacks a required `jti`, or could not be checked under a fail-closed
    /// revocation posture; [`StreamRefusal::Forbidden`] when the identity resolver now
    /// denies the subject; [`StreamRefusal::Unavailable`] when it cannot answer.
    async fn reidentify(
        &mut self,
        principal: Option<&SecurityContext>,
    ) -> Result<Reidentified, StreamRefusal> {
        use fraiseql_core::security::EnrichmentOutcome;

        use crate::admission::Refusal;

        if self.expired() {
            return Err(self.refuse_expired(principal));
        }
        if let (Some(revocation), Some(sub), Some(claims)) =
            (self.revocation.as_ref(), self.sub.as_deref(), self.claims.as_ref())
        {
            // The manager already applied its fail-open posture internally; an error here
            // (a revoked token, a missing required jti, or a store outage under
            // fail-closed) terminates.
            // Recorded as the auth layer records a token its revocation check refuses.
            if let Err(rejection) = crate::admission::revocation::check_claims(
                revocation,
                claims.jti.as_deref(),
                sub,
                claims.iat,
            )
            .await
            {
                self.record(Kind::AuthFailure, crate::admission::TOKEN_REVOKED, principal);
                return Err(StreamRefusal::Unauthenticated(rejection.reason()));
            }
        }
        let Some(identity) = self.identity.as_mut() else {
            return Ok(Reidentified::NothingToIdentify);
        };
        if identity.key_lookup.as_mut().is_some_and(|lookup| !lookup.take()) {
            return Ok(Reidentified::NotDue);
        }
        match crate::admission::identify(
            &identity.app,
            &identity.headers,
            identity.peer,
            identity.authenticated.clone(),
            &identity.policy,
        )
        .await
        {
            Ok(identified) => {
                Ok(Reidentified::As(identified.into_security_context().map(Box::new)))
            },
            Err(Refusal::IdentityUnavailable) => {
                Err(StreamRefusal::Unavailable(EnrichmentOutcome::UNAVAILABLE_MESSAGE))
            },
            // The key no longer authenticates: the refusal admission gives it.
            Err(Refusal::InvalidApiKey) => {
                Err(StreamRefusal::Unauthenticated(crate::admission::INVALID_API_KEY))
            },
            Err(_) => Err(StreamRefusal::Forbidden(EnrichmentOutcome::DENIED_MESSAGE)),
        }
    }
}

/// What a full re-check found the subject to be.
#[derive(Debug)]
enum Reidentified {
    /// The guard has nothing to identify the subject again with: a transport mounted
    /// without application state.
    NothingToIdentify,
    /// The subject's key is not due to be looked up again yet.
    NotDue,
    /// The subject, identified again as the policy admitted it.
    As(Option<Box<SecurityContext>>),
}

/// The one principal a long-lived response is served as, and the guard that re-checks it.
///
/// It is the response's only identity. Every identification of the subject replaces it
/// with the principal found: a [`Self::recheck`], and [`Self::identified_now`] for a new
/// operation or a policy reload. Nothing else holds one, so it never goes back to an older
/// identification: a re-check whose lookup is not due keeps the latest. A transport that
/// re-derives what it serves from [`Self::current`] after each of them stops applying a
/// role or field the resolver no longer grants, with no reconnect. The re-derivation runs
/// every time: nothing compares the old principal with the new one, so an identification
/// that changes nothing re-derives the same answer and the client sees nothing of it.
#[derive(Clone)]
pub struct StreamPrincipal {
    guard:     StreamAuthGuard,
    principal: Option<SecurityContext>,
    /// The refusal that closed the response: answered again to every later check, which
    /// records nothing, so a close is recorded once.
    closed:    Option<StreamRefusal>,
}

impl StreamPrincipal {
    /// Serve `principal`, re-checked by `guard`.
    #[must_use]
    pub const fn new(guard: StreamAuthGuard, principal: Option<SecurityContext>) -> Self {
        Self {
            guard,
            principal,
            closed: None,
        }
    }

    /// The principal the response is served as now.
    #[must_use]
    pub const fn current(&self) -> Option<&SecurityContext> {
        self.principal.as_ref()
    }

    /// Whether any mid-delivery re-check applies to this principal.
    #[must_use]
    pub const fn applies(&self) -> bool {
        self.guard.applies()
    }

    /// Identify the subject now, as admission identifies it from the principal the auth
    /// layer produced, as `/graphql` identifies each request, and serve as what it found:
    /// the principal a new operation is planned and scoped as, and every running one is
    /// derived again from. The identification is the interval's key lookup, so the next
    /// one is due an interval from now. A response with nothing to identify the subject
    /// again with (no application state) answers [`Self::current`].
    ///
    /// A refusal leaves the principal as it was; the transport ends what runs as it.
    ///
    /// # Errors
    ///
    /// The refusal [`identify`](crate::admission::identify) gives, which records it:
    /// [`Refusal::IdentityDenied`](crate::admission::Refusal::IdentityDenied) when the
    /// identity resolver denies the subject,
    /// [`Refusal::IdentityUnavailable`](crate::admission::Refusal::IdentityUnavailable) when
    /// it cannot answer. [`Refusal::IdentityDenied`](crate::admission::Refusal::IdentityDenied)
    /// too, recorded here, when a response opened by a principal finds its subject identified
    /// as no one.
    pub async fn identified_now(
        &mut self,
    ) -> Result<Option<&SecurityContext>, crate::admission::Refusal> {
        let Some(identity) = self.guard.identity.as_mut() else {
            return Ok(self.principal.as_ref());
        };
        let identified = crate::admission::identify(
            &identity.app,
            &identity.headers,
            identity.peer,
            identity.authenticated.clone(),
            &identity.policy,
        )
        .await;
        if let Some(lookup) = identity.key_lookup.as_mut() {
            lookup.ran();
        }
        let identified = identified?;
        let origin = identified.origin().clone();
        match identified.into_security_context() {
            None if self.principal.is_some() => {
                let refusal = crate::admission::Refusal::IdentityDenied;
                audit::refused(&refusal, &origin, audit::IDENTIFY, None);
                Err(refusal)
            },
            now => {
                self.principal = now;
                Ok(self.principal.as_ref())
            },
        }
    }

    /// Cheap per-delivery check: the principal's token has not expired.
    ///
    /// # Errors
    ///
    /// [`StreamRefusal::Unauthenticated`] when it has, the close recorded; the refusal
    /// that closed the response, recorded once, when it is already closed.
    pub fn unexpired(&mut self) -> Result<(), StreamRefusal> {
        if let Some(refusal) = self.closed {
            return Err(refusal);
        }
        if self.guard.expired() {
            let refusal = self.guard.refuse_expired(self.principal.as_ref());
            self.closed = Some(refusal);
            return Err(refusal);
        }
        Ok(())
    }

    /// Re-check the principal and serve as the subject is identified now; when its key's
    /// lookup is not due, as the latest identification found it. The caller re-derives
    /// what it serves from the answer, every time.
    ///
    /// # Errors
    ///
    /// The guard's [`StreamRefusal`]; and [`StreamRefusal::Forbidden`] when a response
    /// opened by a principal finds its subject identified as no one: it is never served
    /// on as the principal it held, nor as an anonymous reader.
    ///
    /// A close is recorded once: the refusal that closed the response is answered again to
    /// every later re-check, which records nothing.
    pub async fn recheck(&mut self) -> Result<Option<&SecurityContext>, StreamRefusal> {
        if let Some(refusal) = self.closed {
            return Err(refusal);
        }
        let found = match self.guard.reidentify(self.principal.as_ref()).await {
            Ok(found) => found,
            Err(refusal) => {
                self.closed = Some(refusal);
                return Err(refusal);
            },
        };
        if let Err(refusal) = settle(&mut self.principal, found) {
            self.guard
                .record(Kind::AdmissionRefused, refusal.reason(), self.principal.as_ref());
            self.closed = Some(refusal);
            return Err(refusal);
        }
        Ok(self.principal.as_ref())
    }
}

/// Apply what a re-check `found` to the `held` principal.
fn settle(held: &mut Option<SecurityContext>, found: Reidentified) -> Result<(), StreamRefusal> {
    match found {
        Reidentified::As(Some(now)) => {
            *held = Some(*now);
            Ok(())
        },
        // Held, and identified as no one or not identified at all: never served on as the
        // principal it held, nor as an anonymous reader.
        Reidentified::As(None) | Reidentified::NothingToIdentify if held.is_some() => Err(
            StreamRefusal::Forbidden(fraiseql_core::security::EnrichmentOutcome::DENIED_MESSAGE),
        ),
        Reidentified::NotDue | Reidentified::NothingToIdentify | Reidentified::As(None) => Ok(()),
    }
}

#[cfg(test)]
mod tests;

#[cfg(all(test, feature = "auth"))]
pub(crate) mod closes;
