//! Each admin credential the admin plane refuses writes one record at step
//! `admin_authenticate`, naming the transport peer its failure budget keys and no
//! principal: on the bearer gate, the tenant-admin gate and the SQL console's gate, one
//! cell per place each refuses.
#![allow(clippy::unwrap_used)] // Reason: test code, panics acceptable

use std::{net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    Router,
    body::Body,
    extract::ConnectInfo,
    http::{Request, StatusCode},
    middleware::from_fn_with_state,
    routing::get,
};
use tower::ServiceExt as _;

use super::{
    AdminDualAuthState, AdminPrincipalState, BearerAuthState, admin_dual_auth_middleware,
    admin_principal_middleware, bearer_auth_middleware,
};
use crate::{admission::audit::captured, api::admin_principal::PgAdminTokenStore};

/// The transport peer every request here comes from.
const PEER: &str = "203.0.113.9";

/// The admin token each gate accepts.
const TOKEN: &str = "admin-tok3n";

/// A marker no record may carry: every refused credential here holds it.
const MARKER: &str = "qz7Marker4vX";

/// The admin gates.
#[derive(Clone, Copy, Debug)]
enum Gate {
    Bearer,
    Principal,
    Dual,
}

const GATES: [Gate; 3] = [Gate::Bearer, Gate::Principal, Gate::Dual];

/// `gate` over one route, accepting [`TOKEN`], with a failure budget of `max_failures`.
/// The tenant-admin gate's credential store is `store`, when one is given.
fn app(gate: Gate, max_failures: u32, store: Option<Arc<PgAdminTokenStore>>) -> Router {
    let route = Router::new().route("/", get(|| async { "served" }));
    match gate {
        Gate::Bearer => route.layer(from_fn_with_state(
            BearerAuthState::with_max_failures(TOKEN.to_string(), max_failures),
            bearer_auth_middleware,
        )),
        Gate::Principal => route.layer(from_fn_with_state(
            AdminPrincipalState::new(TOKEN.to_string(), store, max_failures),
            admin_principal_middleware,
        )),
        Gate::Dual => route.layer(from_fn_with_state(
            AdminDualAuthState::new(TOKEN.to_string(), None, max_failures),
            admin_dual_auth_middleware,
        )),
    }
}

/// What a request was answered and recorded.
struct Answer {
    status:  StatusCode,
    /// Each record as `event@step/reason`.
    records: Vec<String>,
}

/// Send a request carrying `authorization` (none when `None`) and a forwarded address to
/// `app`, from [`PEER`]. Every record names the peer alone and carries no [`MARKER`].
async fn send(app: &Router, authorization: Option<&str>) -> Answer {
    let mut request = Request::builder().uri("/").header("x-forwarded-for", "198.51.100.1");
    if let Some(authorization) = authorization {
        request = request.header("authorization", authorization);
    }
    let mut request = request.body(Body::empty()).unwrap();
    let peer: SocketAddr = format!("{PEER}:443").parse().unwrap();
    request.extensions_mut().insert(ConnectInfo(peer));
    captured::take_entries();
    let status = app.clone().oneshot(request).await.unwrap().status();
    let entries = captured::take_entries();
    for entry in &entries {
        assert_eq!(entry.subject, None, "no principal authenticated: {entry:?}");
        assert_eq!(
            entry.context.as_deref(),
            Some(format!("peer_ip=\"{PEER}\"").as_str()),
            "the transport peer, never the forwarded address"
        );
        assert!(!format!("{entry:?}").contains(MARKER), "{entry:?}");
    }
    Answer {
        status,
        records: entries
            .iter()
            .map(|e| {
                format!(
                    "{}@{}/{}",
                    e.event_type.as_str(),
                    e.operation,
                    e.error_message.as_deref().unwrap_or_default()
                )
            })
            .collect(),
    }
}

#[tokio::test]
async fn a_request_with_no_credential_is_recorded() {
    for gate in GATES {
        let answer = send(&app(gate, 5, None), None).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{gate:?}");
        assert_eq!(
            answer.records,
            ["auth_failure@admin_authenticate/Missing Authorization header"],
            "{gate:?}"
        );
    }
}

#[tokio::test]
async fn an_authorization_header_that_is_not_a_bearer_credential_is_recorded() {
    for gate in GATES {
        let answer = send(&app(gate, 5, None), Some(&format!("Basic {MARKER}"))).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{gate:?}");
        assert_eq!(
            answer.records,
            ["auth_failure@admin_authenticate/Invalid Authorization header format"],
            "{gate:?}"
        );
    }
}

/// A token that authenticates no one is recorded, and so is the one whose failure spends
/// the budget and is answered `429`. The accepted token is served, with no record.
#[tokio::test]
async fn a_token_that_authenticates_no_one_is_recorded() {
    for gate in GATES {
        let app = app(gate, 2, None);
        let wrong = format!("Bearer {MARKER}");
        for want in [StatusCode::FORBIDDEN, StatusCode::TOO_MANY_REQUESTS] {
            let answer = send(&app, Some(&wrong)).await;
            assert_eq!(answer.status, want, "{gate:?}");
            assert_eq!(
                answer.records,
                ["auth_failure@admin_authenticate/Invalid token"],
                "{gate:?}"
            );
        }

        let answer = send(&self::app(gate, 2, None), Some(&format!("Bearer {TOKEN}"))).await;
        assert_eq!(answer.status, StatusCode::OK, "{gate:?}");
        assert!(answer.records.is_empty(), "{gate:?}: {:?}", answer.records);
    }
}

/// A tenant-admin token (one carrying its prefix) the credential store cannot check is
/// refused `503`, recorded as an identity that could not be resolved.
#[tokio::test]
async fn a_token_the_credential_store_cannot_check_is_recorded() {
    let unreachable = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(Duration::from_millis(200))
        .connect_lazy("postgres://nobody:nothing@127.0.0.1:1/none")
        .unwrap();
    let store = Some(Arc::new(PgAdminTokenStore::new(unreachable)));
    let tenant_admin = format!("Bearer {}{MARKER}", crate::api::admin_principal::TOKEN_PREFIX);
    let answer = send(&app(Gate::Principal, 5, store), Some(&tenant_admin)).await;
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(answer.records, ["admission_refused@admin_authenticate/identity unavailable"]);
}
