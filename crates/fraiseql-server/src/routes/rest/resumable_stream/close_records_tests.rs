//! A REST stream ended because its reader may no longer be served is recorded once, at
//! `recheck`, from the client address its request was admitted from: an expired or a
//! revoked token as `auth_failure`, a reader identified as no one as `admission_refused`.
//! A stream served on writes no record.

#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

use std::{sync::Arc, time::Duration};

use axum::{http::HeaderMap, response::sse::Event as SseEvent};
use fraiseql_core::{
    fraiseql_time::jiff::SignedDuration,
    runtime::Executor,
    schema::{CompiledSchema, FieldDefinition, FieldType, TypeDefinition},
    security::{EnrichmentOutcome, SecurityContext},
};
use fraiseql_test_utils::failing_adapter::FailingAdapter;
use futures::StreamExt as _;

use super::{Feed, StreamReader, served_frames};
use crate::{
    admission::{AdmissionPolicy, TOKEN_EXPIRED, TOKEN_REVOKED},
    middleware::stream_auth::{
        StreamAuthGuard, StreamPrincipal,
        closes::{HOUR, assert_no_record, bearer, claims, revoked, take_the_close, unrevoked},
    },
    routes::graphql::AppState,
    token_revocation::TokenRevocationManager,
};

/// The address the stream's request came from.
const PEER: std::net::IpAddr = std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 9));

/// [`bearer`] as the security context the stream's request runs as, bound to no tenant.
fn context(expires_in: SignedDuration) -> SecurityContext {
    SecurityContext::from_token_claims(&bearer(expires_in), "req-close".to_string(), None)
}

fn executor() -> Arc<Executor> {
    let mut schema = CompiledSchema::new();
    schema.types.push(TypeDefinition {
        fields: vec![FieldDefinition::new("id", FieldType::Id)],
        ..TypeDefinition::new("Order", "v_order")
    });
    schema.build_indexes();
    Arc::new(Executor::new(schema, Arc::new(FailingAdapter::new())))
}

/// A reader of `Order` authenticated by a token that expires `expires_in` from now,
/// re-checked against `revocation`; identified again as the router identifies it when
/// `identified`, and by nothing otherwise.
fn reader(
    expires_in: SignedDuration,
    revocation: Option<Arc<TokenRevocationManager>>,
    identified: bool,
) -> StreamReader {
    let principal = context(expires_in);
    let executor = executor();
    let claims = revocation.as_ref().map(|_| claims());
    let guard = StreamAuthGuard::new(Some(&principal), claims, revocation);
    let guard = if identified {
        let app = AppState::new(Arc::clone(&executor));
        guard.with_identity(
            Some(&app),
            &HeaderMap::new(),
            Some(PEER),
            Some(principal.clone()),
            AdmissionPolicy::REST,
        )
    } else {
        guard
    };
    StreamReader::new(
        StreamPrincipal::new(
            guard,
            Some(fraiseql_core::security::AdmittedCaller::for_test(principal)),
        ),
        executor,
        "Order".to_string(),
    )
}

/// Every frame `reader` serves on a feed that sends nothing but keeps the stream open,
/// pinged every millisecond, until the stream ends or `frames` were served.
async fn served(reader: StreamReader, frames: usize) -> Vec<String> {
    let feed = futures::stream::pending::<Feed>();
    let served = served_frames(feed, Duration::from_millis(1), reader)
        .take(frames)
        .map(|frame: SseEvent| format!("{frame:?}"))
        .collect::<Vec<_>>();
    tokio::time::timeout(Duration::from_secs(60), served)
        .await
        .expect("the frames are served")
}

/// An expired token ends the stream at its first frame's re-check, recorded once: the
/// stream ends there, and no later tick re-checks it.
#[tokio::test(start_paused = true)]
async fn an_expired_token_is_recorded_once_at_the_recheck_that_ends_the_stream() {
    let frames = served(reader(-HOUR, None, true), 5).await;
    assert_eq!(frames.len(), 1, "the refusal, and nothing after it: {frames:?}");
    assert!(frames[0].contains(TOKEN_EXPIRED), "{frames:?}");
    let context = take_the_close("auth_failure", TOKEN_EXPIRED);
    assert!(context.contains(&format!("peer_ip=\"{PEER}\"")), "{context}");
}

/// A revoked token ends the stream at its first frame's re-check.
#[tokio::test(start_paused = true)]
async fn a_revoked_token_is_recorded_at_the_recheck_that_ends_the_stream() {
    let frames = served(reader(HOUR, Some(revoked().await), true), 5).await;
    assert_eq!(frames.len(), 1, "the refusal, and nothing after it: {frames:?}");
    assert!(frames[0].contains(TOKEN_REVOKED), "{frames:?}");
    let context = take_the_close("auth_failure", TOKEN_REVOKED);
    assert!(context.contains(&format!("peer_ip=\"{PEER}\"")), "{context}");
}

/// A reader nothing can identify again is identified as no one at its first re-check.
#[tokio::test(start_paused = true)]
async fn a_reader_identified_as_no_one_is_recorded_at_the_recheck_that_ends_the_stream() {
    let frames = served(reader(HOUR, None, false), 5).await;
    assert_eq!(frames.len(), 1, "the refusal, and nothing after it: {frames:?}");
    take_the_close("admission_refused", EnrichmentOutcome::DENIED_MESSAGE);
}

/// The control: a reader whose token stays valid and unrevoked is served on, re-checked at
/// every frame, and writes no record.
#[tokio::test(start_paused = true)]
async fn a_stream_served_on_writes_no_record() {
    let frames = served(reader(HOUR, Some(unrevoked()), true), 5).await;
    assert_eq!(frames.len(), 5, "served on: {frames:?}");
    assert_no_record("a stream served on");
}
