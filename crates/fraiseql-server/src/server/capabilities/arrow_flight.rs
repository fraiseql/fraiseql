//! Arrow Flight, on a port of its own.

#[cfg(feature = "arrow")]
use std::sync::Arc;

#[cfg(feature = "arrow")]
use tracing::{error, info};

#[cfg(feature = "arrow")]
use super::{RunCx, ServeCx};
use crate::capability::Capability;
#[cfg(feature = "arrow")]
use crate::capability::Started;

/// Every `arrow` build serves Flight on `flight_bind_addr`, bound when the capability starts,
/// once it has a session secret to sign its sessions with.
#[derive(Debug)]
pub struct ArrowFlight;

#[async_trait::async_trait]
impl Capability for ArrowFlight {
    #[cfg(feature = "arrow")]
    fn configured(&self, cx: &ServeCx<'_>) -> bool {
        cx.server.flight_parts.is_some() || cx.server.flight_without_secret
    }

    #[cfg(feature = "arrow")]
    async fn start(&self, cx: &mut RunCx<'_>) -> crate::Result<Started> {
        let server = &mut *cx.server;
        let Some(parts) = server.flight_parts.take() else {
            // Not kept for want of a session secret, which the builder logged.
            return Ok(if server.flight_without_secret {
                Started::Degraded
            } else {
                Started::Running
            });
        };
        let uploads = parts.uploads();
        // Built here, where the server's state exists: a session's user runs as the
        // principal the server's admission builds from its claims and resolves, as every
        // other transport's caller does. The declared views are read here too, before
        // either listener binds, so a view that cannot be served stops the start, naming it.
        let mut flight_service = parts
            .into_service(crate::admission::flight::caller_admission(
                #[cfg(feature = "auth")]
                cx.app.identity.clone(),
            ))
            .await
            .map_err(|e| crate::ServerError::ConfigError(e.to_string()))?;
        #[cfg(feature = "auth")]
        if !cx.app.identity.is_empty() {
            info!("Arrow Flight resolves identity before dispatch (#1349)");
        }
        // The Flight handshake is fail-closed on a missing validator: without the server's,
        // no session opens however `[auth]` is set.
        if let Some(validator) = server.oidc_validator.as_ref() {
            info!("Enabling OIDC authentication for Arrow Flight");
            flight_service.set_bearer_admission(crate::admission::flight::bearer_admission(
                Arc::clone(validator),
            ));
        } else {
            info!("Arrow Flight initialized without authentication (dev mode)");
        }
        if uploads {
            tracing::warn!(
                tables = ?server.config.flight_upload_tables,
                "Arrow Flight Upload is ENABLED for these tables: clients may INSERT into them \
                 without passing the mutation pipeline's authorizer or field RBAC"
            );
        } else {
            info!("Arrow Flight Upload disabled: flight_upload_tables is empty");
        }
        // Bound here, before the start is reported, so the report is what happened: a port
        // another socket holds leaves the server serving without Flight, reported not started
        // (`/health`), where it was reported running while a background task logged that it
        // never served. `TCP_NODELAY` as `Server::serve` sets it.
        let bound = tonic::transport::server::TcpIncoming::bind(server.config.flight_bind_addr)
            .and_then(|incoming| {
                let addr = incoming.local_addr()?;
                Ok((incoming.with_nodelay(Some(true)), addr))
            });
        let (incoming, flight_addr) = match bound {
            Ok(bound) => bound,
            Err(e) => {
                error!(
                    error = %e,
                    addr = %server.config.flight_bind_addr,
                    "Arrow Flight could not bind its address; serving without it"
                );
                return Ok(Started::Degraded);
            },
        };
        let _ = server.flight_bound_addr.set(flight_addr);

        wire_policy(&mut flight_service, cx.app.clone());
        // The server's rate limits, as HTTP and gRPC charge them; none when it sets none.
        let limiter = server.rate_limiter.clone().filter(|limiter| limiter.config().enabled);
        if let Some(limiter) = limiter.as_ref() {
            flight_service.set_session_call_limit(Arc::new(limits::UserLimit(Arc::clone(limiter))));
        }
        // `[server] request_timeout_secs` bounds a call until its answer starts; a stream
        // already flowing is not bounded by it.
        let timeout = server.config.request_timeout_secs.map(std::time::Duration::from_secs);
        // Every call's client address, read once by the HTTP rule, and charged when a limiter
        // is set.
        let caller = limits::CallerLayer {
            client_address: cx.app.client_address.clone(),
            limiter,
        };

        info!("Arrow Flight server listening on grpc://{}", flight_addr);

        // Spawn Flight server in background, registered on the server's
        // JoinSet. The set's `shutdown` step abort-then-awaits the gRPC
        // server when the HTTP server exits.
        server.tasks.spawn(async move {
            let mut builder = tonic::transport::Server::builder();
            if let Some(timeout) = timeout {
                builder = builder.timeout(timeout);
            }
            if let Err(e) = builder
                .layer(caller)
                .add_service(flight_service.into_server())
                .serve_with_incoming(incoming)
                .await
            {
                error!(error = %e, "Arrow Flight server terminated with error");
            }
        });
        Ok(Started::Running)
    }
}

/// Attach what the server enforces to a Flight service, at serve time: the token revocation
/// check, the tenant claim its principals are built with, the refusal record, and the policy
/// seam its GraphQL tickets execute through.
#[cfg(feature = "arrow")]
fn wire_policy(
    flight_service: &mut fraiseql_arrow::FraiseQLFlightService,
    app_state: crate::routes::graphql::AppState,
) {
    // #954: attach the policy seam, never a bare executor, here where the `AppState` it
    // enforces policy from exists. Without it Flight is the one transport that skips tenant
    // resolution, the suspended-tenant gate, per-tenant quotas and trusted documents.
    // Every refusal of a Flight call is recorded in the server's audit trail, as HTTP's are:
    // the server never serves Flight without its recorder.
    let tenant_claim = app_state.executor().public_schema().tenant_claim().to_string();
    flight_service.set_refusal_recorder(Arc::new(refusals::AuditTrail {
        tenant_claim: tenant_claim.clone(),
    }));

    // The handshake and every session-authenticated call consult the revocation store, as
    // `/graphql` does: a revoked token opens no session, and a session ends at its next
    // call once the token it was opened with is revoked.
    if let Some(manager) = app_state.revocation_manager.clone() {
        flight_service.set_revocation_check(crate::admission::flight::revocation_check(manager));
        info!("Arrow Flight consults the token revocation store");
    }

    // A session token's principal carries the tenant claim and attributes a token gives
    // every other transport.
    flight_service.set_tenant_claim(tenant_claim);
    flight_service.set_executor(crate::arrow::policy_seam::policy_gated_executor(app_state));
    info!(
        "Arrow Flight GraphQL execution enabled through the policy seam (tenant \
         dispatch, trusted documents, per-tenant quotas)"
    );
}

#[cfg(all(test, feature = "arrow"))]
mod tests;

#[cfg(feature = "arrow")]
mod limits;

#[cfg(feature = "arrow")]
mod refusals;
