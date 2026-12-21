//! Extension route mounting: the core admin APIs, every capability's routes, storage,
//! and admission control.

use axum::{Router, middleware};
use tracing::info;

use super::super::{BearerAuthState, Server, bearer_auth_middleware};
use crate::{
    admission::{self, AdmissionPolicy, Refusal},
    capability::REGISTRY,
    routes::graphql::AppState,
};

impl Server {
    /// Mount the core admin APIs, every capability's routes, storage, and admission
    /// control.
    pub(super) fn mount_extensions(&self, mut app: Router, state: &AppState) -> Router {
        // Async operations (#391): mounted only when `[async_operations]` is
        // configured (boot already refused a config with no usable table), and
        // behind the deployment's auth layer like every data-serving transport
        // (#812's single-seam rule). The handlers additionally hard-require an
        // authenticated principal — a submission snapshots the caller's
        // security context for the background execution.
        if let Some(ref runtime) = self.async_operations {
            let ops_router = crate::routes::async_operations::router(
                crate::routes::async_operations::AsyncOperationsState {
                    runtime: runtime.clone(),
                    app:     state.clone(),
                },
            );
            app = self.mounts.merge(
                app,
                super::Mount::auth_layer("async-operations"),
                self.attach_auth(
                    ops_router,
                    super::AuthPosture::Authenticated,
                    "async-operations",
                    // Submit takes a `JSON` body, status only reads, and cancel is a DELETE.
                    super::AccessCookie::Accepted,
                ),
            );
            info!("Async-operations endpoints mounted (/operations/v1)");
        }

        // Tenant admin credentials (#1089): minted and revoked by the deployment
        // administrator only, so behind the platform bearer gate, where a tenant admin token
        // is just a wrong token.
        if let (Some(token), Some(tokens)) = (self.config.admin_token.as_ref(), &self.admin_tokens)
        {
            let auth_state =
                BearerAuthState::with_limiter(token.clone(), self.admin_failure_limiter.clone());
            let router =
                crate::api::admin_token_management_router(crate::api::AdminTokenManagementState {
                    tokens: tokens.clone(),
                })
                .route_layer(middleware::from_fn_with_state(auth_state, bearer_auth_middleware));
            app = self.mounts.merge(app, super::Mount::admin_token("admin"), router);
            info!("Tenant admin credentials managed at /api/admin-tokens (admin bearer token)");
        }

        // RBAC Management API: core, on every build with the admin token and a pool.
        app = self.mount_rbac(app);

        // API-key management (#627) — mounted only when the authenticator is
        // Postgres-backed, behind the same admin bearer gate as RBAC. Operates
        // on the SAME store the authenticator reads.
        if let Some(store) = self.api_key_authenticator.as_ref().and_then(|a| a.postgres_store()) {
            if let Some(ref token) = self.config.admin_token {
                info!("API-key management endpoints enabled (admin bearer token required)");
                let mgmt_state = crate::api::ApiKeyManagementState {
                    store: std::sync::Arc::new(store.clone()),
                };
                let auth_state = BearerAuthState::with_limiter(
                    token.clone(),
                    self.admin_failure_limiter.clone(),
                );
                let mgmt_router = crate::api::api_key_management_router(mgmt_state).route_layer(
                    middleware::from_fn_with_state(auth_state, bearer_auth_middleware),
                );
                app = self.mounts.merge(app, super::Mount::admin_token("admin"), mgmt_router);
            } else {
                tracing::error!(
                    "API-key management disabled — [security.api_keys] storage = \"postgres\" \
                     is active but admin_token is not set. Keys can be authenticated but not \
                     managed over HTTP; set admin_token to enable the management endpoints."
                );
            }
        }

        // SCIM 2.0 provisioning (#946). Two surfaces, two credentials, on purpose: the
        // `/scim/v2/*` routes take a provisioning token that grants provisioning and
        // nothing else, while `/api/scim/tokens` — which mints those credentials — sits
        // behind the admin bearer.
        #[cfg(feature = "auth")]
        if let (Some(scim_cfg), Some(auth_pool), Some(rbac)) =
            (self.config.scim.as_ref(), self.auth_pool.as_ref(), self.rbac.as_ref())
        {
            if scim_cfg.enabled {
                if let Some(ref token) = self.config.admin_token {
                    let tokens = std::sync::Arc::new(fraiseql_auth::scim::PgScimTokenStore::new(
                        auth_pool.clone(),
                    ));
                    let scim_state = crate::api::ScimState {
                        pool:           auth_pool.clone(),
                        tokens:         tokens.clone(),
                        session_store:  std::sync::Arc::new(
                            fraiseql_auth::PostgresSessionStore::new(auth_pool.clone()),
                        ),
                        denial:         self.access_denial(),
                        rbac:           rbac.clone(),
                        base_url:       scim_cfg.base_url.clone(),
                        client_address: state.client_address.clone(),
                    };
                    app = self.mounts.merge(
                        app,
                        super::Mount::admin_token("scim"),
                        crate::api::scim_router(scim_state),
                    );

                    // Accepts tenant administrators (#1089); the router enforces their tenant.
                    let auth_state = self.admin_principal_state(token);
                    let token_router = crate::api::scim_token_management_router(
                        crate::api::ScimTokenManagementState { tokens },
                    )
                    .route_layer(middleware::from_fn_with_state(
                        auth_state,
                        crate::middleware::admin_principal_middleware,
                    ));
                    app = self.mounts.merge(app, super::Mount::admin_token("admin"), token_router);
                    info!(
                        "SCIM 2.0 provisioning mounted at /scim/v2 (provisioning bearer token); \
                         credentials managed at /api/scim/tokens (admin bearer token)"
                    );
                } else {
                    // validate() refuses this combination; an embedder that skips it lands
                    // here and must not get a provisioning surface with no way to issue a
                    // credential for it.
                    tracing::error!(
                        "SCIM disabled — [scim] enabled = true but admin_token is not set, so \
                         no provisioning credential could ever be minted."
                    );
                }
            }
        }

        // Every capability's routes (MCP, the SAML IdP admin API, the identity-cache flush,
        // the email suppression API, the observer admin API, the inbound webhook receiver,
        // REST), before the admission layer below, which wraps whatever is merged by then.
        app = self.mount_capability_routes(app, state);

        // Mount storage routes when StorageState was pre-built during server construction.
        if let Some(ref storage_state) = self.storage_state {
            app = self.mount_storage_state(app, storage_state, state);
        }

        // Wire admission controller into the router via Extension.
        if let Some(ref admission_cfg) = self.config.admission_control {
            use std::sync::Arc;

            use axum::Extension;

            use crate::resilience::backpressure::AdmissionController;

            let controller = Arc::new(AdmissionController::new(
                admission_cfg.max_concurrent,
                admission_cfg.max_queue_depth,
            ));
            info!(
                max_concurrent = admission_cfg.max_concurrent,
                max_queue_depth = admission_cfg.max_queue_depth,
                "Admission control enabled — requests above the concurrency limit receive 503"
            );
            // A real gate, not an `Extension`. Inserting the controller into the request
            // extension map stored a value that nothing read back out, so the limit was
            // never applied while the log said it was (#860). The Extension stays for
            // embedders that inspect the controller.
            app = app
                .layer(axum::middleware::from_fn_with_state(
                    Arc::clone(&controller),
                    crate::resilience::admission_middleware,
                ))
                .layer(Extension(controller));
        }

        app
    }

    /// Merge the routes of every compiled-in capability that has some, recording each
    /// one `/health` reports as serving.
    fn mount_capability_routes(&self, mut app: Router, state: &AppState) -> Router {
        let cx = crate::server::capabilities::ServeCx {
            server: self,
            app:    state,
        };
        for registration in REGISTRY.iter().filter(|registration| registration.compiled_in) {
            if let Some(routes) = registration.capability.routes(&cx) {
                app = self.mounts.merge(
                    app,
                    super::Mount::capability(registration.meta.name),
                    routes,
                );
                self.capability_starts.record_serving(registration.meta.name);
            }
        }
        app
    }

    /// Mount the inbound webhook receiver at `POST /webhooks/{provider}`.
    ///
    /// Requires a database pool (the receiver pipeline is Postgres-backed) and at
    /// least one `[webhooks.*]` route; otherwise the receiver is not mounted. The
    /// spine and idempotency tables are created at startup in
    /// [`serve_with_shutdown`](Server::serve_with_shutdown). The function-dispatch
    /// hooks from `state` are attached so a persisted message fires its
    /// `after:ingest` functions.
    #[cfg(feature = "inbound")]
    pub(in crate::server) fn add_inbound_routes(&self, app: Router, state: &AppState) -> Router {
        let Some(db_pool) = self.application_pool() else {
            if !self.webhook_routes.is_empty() {
                tracing::error!(
                    "Inbound webhook routes NOT mounted — a database pool is required but none is configured"
                );
            }
            return app;
        };
        if self.webhook_routes.is_empty() {
            return app;
        }

        // #1321: the routes were built and validated in the builder, where a bad
        // configuration could still stop the boot. This mounts what was built —
        // there is no second construction from the same config, so nothing here can
        // disagree with what boot accepted, and nothing here can fail.
        let mut inbound_state = crate::inbound::WebhookInboundState::new(
            db_pool.clone(),
            &self.webhook_routes,
            |name| std::env::var(name).ok(),
        );
        // #1175: validated in `provision_persistent_schemas`, so the error arm is unreachable.
        if let Ok(settings) = self.config.inbound_dispatch.settings() {
            inbound_state = inbound_state.with_dispatch_lease(settings.lease);
        }
        if let Some(ref hooks) = state.before_mutation_hooks {
            inbound_state = inbound_state.with_hooks(std::sync::Arc::clone(hooks));
            // #594: thread the request-path executor factory so after:ingest
            // functions can `fraiseql_query` write back under their `run_as` ceiling
            // — the same factory the after:mutation route handlers use.
            inbound_state = inbound_state.with_query_executor_factory(
                crate::routes::after_mutation::make_query_executor_factory(
                    crate::query_bridge::ExecutorSource::of(state),
                ),
            );
        }
        info!(
            routes = self.webhook_routes.len(),
            "Inbound webhook routes mounted at POST /webhooks/{{provider}}"
        );
        self.mounts.merge(
            app,
            super::Mount::signature("webhooks"),
            crate::inbound::webhook_router(inbound_state),
        )
    }

    #[cfg(feature = "mcp")]
    pub(in crate::server) fn mount_mcp(
        &self,
        mut app: Router,
        state: &AppState,
        mcp_cfg: &fraiseql_core::schema::McpConfig,
    ) -> Router {
        if mcp_cfg.transport.serves_http() {
            // The validator `/graphql` uses (#376 auth parity): an external provider's
            // (`[auth]`) or the server's own issuer's (`[auth_issuer]`).
            let validator =
                self.oidc_validator.clone().map(crate::mcp::handler::McpTokenValidator::Oidc);

            // SECURITY: Check require_auth flag before mounting.
            let mount_mcp = if mcp_cfg.require_auth {
                if let Some(ref v) = validator {
                    info!(
                        path = %mcp_cfg.path,
                        validator = ?v,
                        "MCP HTTP endpoint: require_auth=true, token validator present. \
                         Every request to the endpoint needs a credential that resolves, and \
                         tool calls fail closed without a valid security context."
                    );
                    true
                } else {
                    tracing::error!(
                        path = %mcp_cfg.path,
                        "MCP HTTP endpoint NOT mounted — require_auth=true but no token \
                         validator is configured. Configure [auth] or [auth_issuer], or set \
                         require_auth=false (development only)."
                    );
                    false
                }
            } else {
                tracing::warn!(
                    path = %mcp_cfg.path,
                    "MCP HTTP endpoint mounted without authentication (require_auth=false). \
                     Enable require_auth in production."
                );
                true
            };

            // `validator` is `Some` whenever `require_auth` mounts at all (above).
            let auth = match (mcp_cfg.require_auth, validator) {
                (true, Some(validator)) => {
                    crate::mcp::http::McpAuth::Required(std::sync::Arc::new(
                        crate::mcp::http::McpCredentialGate::new(state.clone(), validator),
                    ))
                },
                // Without `require_auth` a bearer token sent is still validated, so one that
                // is not a bearer credential is refused rather than read as none.
                (false, Some(_)) => {
                    crate::mcp::http::McpAuth::Optional(std::sync::Arc::new(state.clone()))
                },
                _ => crate::mcp::http::McpAuth::Open,
            };
            if mount_mcp {
                use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;

                // The session is built from the whole `AppState`, so an MCP tool
                // call reaches the same tenant registry, domain registry and error
                // sanitizer the `/graphql` handler does (#858).
                let session_state = state.clone();
                let cfg = mcp_cfg.clone();
                let oidc = self.oidc_validator.clone();
                // The `[session_state]` store, for per-thread continuity (#967).
                // Handed over unconditionally; `[mcp] session_state` decides
                // whether the service uses it, so the two switches stay separate:
                // having a store is the deployment's, using it for MCP is the
                // operator's.
                #[cfg(feature = "auth")]
                let session_store = self.session_state.clone();
                let mcp_router = crate::mcp::http::mcp_router(
                    &mcp_cfg.path,
                    move || {
                        let validator =
                            oidc.clone().map(crate::mcp::handler::McpTokenValidator::Oidc);
                        let service = crate::mcp::handler::FraiseQLMcpService::new(
                            session_state.clone(),
                            cfg.clone(),
                        )
                        .with_token_validator(validator);
                        #[cfg(feature = "auth")]
                        let service = service.with_session_state(session_store.clone());
                        service
                    },
                    std::sync::Arc::new(LocalSessionManager::default()),
                    auth,
                );
                app = self.mounts.merge(app, super::Mount::mcp_gate("mcp"), mcp_router);
                info!(path = %mcp_cfg.path, "MCP HTTP endpoint mounted");
            }
        }
        app
    }

    /// The gate for admin routers that accept tenant administrators (#1089): `admin_token`
    /// as the platform, plus tenant admin tokens when a database pool exists.
    pub(in crate::server) fn admin_principal_state(
        &self,
        admin_token: &str,
    ) -> crate::middleware::AdminPrincipalState {
        crate::middleware::AdminPrincipalState::with_limiter(
            admin_token.to_string(),
            self.admin_tokens.clone(),
            self.admin_failure_limiter.clone(),
        )
    }

    fn mount_rbac(&self, mut app: Router) -> Router {
        // `rbac` is built whenever the admin token and a pool are set (#1632).
        if let (Some(token), Some(rbac)) = (self.config.admin_token.as_ref(), self.rbac.as_ref()) {
            info!("RBAC Management API endpoints enabled (admin bearer token required)");
            let rbac_state = crate::api::RbacManagementState { db: rbac.clone() };
            // Accepts tenant administrators (#1089); the router enforces their tenant.
            let auth_state = self.admin_principal_state(token);
            let rbac_router = crate::api::rbac_management_router(rbac_state).route_layer(
                middleware::from_fn_with_state(
                    auth_state,
                    crate::middleware::admin_principal_middleware,
                ),
            );
            app = self.mounts.merge(app, super::Mount::admin_token("admin"), rbac_router);
        } else if self.config.admin_token.is_some() {
            tracing::warn!(
                "RBAC Management API not mounted: admin_token is set but the server has no \
                 database pool to hold role assignments."
            );
        }
        app
    }

    fn mount_storage_state(
        &self,
        mut app: Router,
        storage_state: &fraiseql_storage::StorageState,
        state: &AppState,
    ) -> Router {
        // Authentication is applied when EITHER a static `storage_token` is set OR an OIDC
        // validator is configured, and each request is identified by
        // [`identify_storage_caller`]. A request with no credential is left anonymous: RLS
        // then permits only PublicRead reads.
        let storage_token = self.config.storage_token.clone();
        let validator = self.oidc_validator.clone();
        let admission_state = state.clone();

        // Fail closed (M-storage-legacy): with neither a storage_token nor an OIDC
        // validator there is no way to authenticate a caller, so no request could
        // ever carry an identity for RLS to scope. Refuse to mount rather than
        // expose an anonymous-only storage API by default.
        if storage_token.is_none() && validator.is_none() {
            tracing::error!(
                "SECURITY: storage API NOT mounted — neither storage_token nor an OIDC validator \
                 is configured, so no caller can be authenticated. Configure storage_token or an \
                 OIDC validator to enable the storage API."
            );
            return app;
        }

        let storage =
            fraiseql_storage::storage_router(storage_state.clone()).layer(middleware::from_fn(
                move |mut request: axum::extract::Request, next: axum::middleware::Next| {
                    let storage_token = storage_token.clone();
                    let validator = validator.clone();
                    let state = admission_state.clone();
                    async move {
                        let peer = request
                            .extensions()
                            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
                            .map(|info| info.0.ip());
                        let (user, objects, tenant, dispatch) = match admit_storage_request(
                            &state,
                            storage_token.as_deref(),
                            validator.as_deref(),
                            request.headers(),
                            peer,
                        )
                        .await
                        {
                            Ok(admitted) => admitted,
                            Err(refused) => return *refused,
                        };
                        if let Some(user) = user {
                            request.extensions_mut().insert(user);
                        }
                        request.extensions_mut().insert(objects);
                        let mut response = next.run(request).await;
                        // The tenant's concurrency permit is held until the handler is done.
                        drop(dispatch);
                        // A request for what another tenant holds is answered as absent
                        // and recorded here, where the admitted tenant is known.
                        if let Some(another) =
                            response.extensions_mut().remove::<fraiseql_storage::AnotherTenants>()
                        {
                            tenant.record_another_tenants(another.owner.key(), another.step);
                        }
                        response
                    }
                },
            ));
        app = self.mounts.merge(app, super::Mount::storage_admission("storage"), storage);
        info!("Storage API routes mounted at /storage/v1/");
        app
    }
}

/// Admit a storage request: identify its caller, then resolve its tenant and dispatch to
/// it, as every other transport does.
///
/// A suspended or unregistered tenant's users, and a request naming such a tenant, are
/// refused here as on `/graphql`. The storage admin carries no principal, so its tenant is
/// whatever the request's hints name. The admitted tenant is returned as the
/// [`ObjectTenant`](fraiseql_storage::ObjectTenant) the storage routes scope every object
/// to, beside the admitted tenant itself. The returned dispatch holds the tenant's
/// concurrency permit and must live until the handler has answered.
///
/// # Errors
///
/// The refusal response, as [`identify_storage_caller`] and [`storage_refusal`] word it.
async fn admit_storage_request(
    state: &AppState,
    storage_token: Option<&str>,
    validator: Option<&fraiseql_core::security::OidcValidator>,
    headers: &axum::http::HeaderMap,
    peer: Option<std::net::IpAddr>,
) -> Result<
    (
        Option<fraiseql_storage::StorageUser>,
        fraiseql_storage::ObjectTenant,
        admission::Tenant,
        crate::tenancy::dispatch::TenantDispatch,
    ),
    Box<axum::response::Response>,
> {
    let (user, identified) =
        identify_storage_caller(state, storage_token, validator, headers, peer).await?;
    let tenant = match identified {
        Some(identified) => identified.tenant(state, headers),
        None => admission::Tenant::of(
            state,
            None,
            headers,
            admission::Origin::new(state.client_address.of(headers, peer), None),
        ),
    }
    .map_err(|refusal| Box::new(storage_refusal(refusal)))?;
    let dispatch = tenant.dispatch(state).map_err(|refusal| Box::new(storage_refusal(refusal)))?;
    let objects = fraiseql_storage::ObjectTenant::new(tenant.key())
        .map_err(|e| Box::new(storage_refusal(admission::Refusal::Tenant(e))))?;
    Ok((user, objects, tenant, dispatch))
}

/// Identify a storage request's caller.
///
/// The bearer token comes from the `Authorization` header alone. Storage reads no access
/// cookie, as a mount declaring [`AccessCookie::Refused`](super::AccessCookie::Refused)
/// does: its uploads take a body a form can send. A header that is not a bearer credential
/// is refused as every door refuses it. A token that matches the configured
/// `storage_token` is the storage admin.
/// Otherwise the caller is identified as every transport identifies one: a service-account
/// secret, else a validated, unrevoked bearer token, then admission's steps for storage
/// (a static API key, enrichment). Without an OIDC validator, a token that is not the
/// `storage_token` is a rejected admin attempt.
///
/// Returns the storage user, and the admission result the tenant is resolved from: `None`
/// for the storage admin, which is not an admission principal.
///
/// # Errors
///
/// The refusal response: 401 for a credential, with `WWW-Authenticate`, and 403 or 503 for
/// a subject enrichment denies or cannot resolve. Each is recorded as from `peer`.
async fn identify_storage_caller(
    state: &AppState,
    storage_token: Option<&str>,
    validator: Option<&fraiseql_core::security::OidcValidator>,
    headers: &axum::http::HeaderMap,
    peer: Option<std::net::IpAddr>,
) -> Result<
    (Option<fraiseql_storage::StorageUser>, Option<admission::Identified>),
    Box<axum::response::Response>,
> {
    use axum::{
        http::{StatusCode, header},
        response::IntoResponse,
    };

    let origin = admission::Origin::new(state.client_address.of(headers, peer), None);
    let token = match admission::credential::authorization(headers) {
        admission::credential::Authorization::Bearer(token) => Some(token.to_owned()),
        admission::credential::Authorization::Absent => None,
        admission::credential::Authorization::Malformed(_) => {
            use crate::middleware::oidc_auth::{MALFORMED, STEP};
            admission::audit::record(
                admission::audit::Kind::AuthFailure,
                MALFORMED,
                &origin,
                STEP,
                None,
            );
            return Err(Box::new(
                (
                    StatusCode::UNAUTHORIZED,
                    [(header::WWW_AUTHENTICATE, "Bearer error=\"invalid_request\"")],
                    MALFORMED,
                )
                    .into_response(),
            ));
        },
    };
    if let Some(admin) = token.as_deref().and_then(|token| storage_admin_user(token, storage_token))
    {
        return Ok((Some(admin), None));
    }

    let principal = admission::service_account(state, headers, token.is_some(), &origin)
        .map_err(|refusal| Box::new(storage_refusal(refusal)))?;
    let (principal, claims) = match (principal, token, validator) {
        (Some(principal), ..) => (Some(principal), fraiseql_storage::ClaimValues::new()),
        (None, Some(token), Some(validator)) => {
            let user = validator.validate_token(&token).await.map_err(|e| {
                tracing::debug!(error = %e, "Storage auth: token validation failed");
                let refusal = Refusal::from_token_error(&e);
                admission::audit::refused(&refusal, &origin, "validate", None);
                Box::new(storage_refusal(refusal))
            })?;
            // #974: a token is the only credential carrying claims, so it is the only one
            // a `require_claims` rule can match.
            let claims = fraiseql_storage::normalise_claims(&user.extra_claims);
            let request_id = uuid::Uuid::new_v4().to_string();
            // The schema's tenant claim, as `/graphql` reads it: the tenant step dispatches
            // on it.
            let tenant_claim = state.executor().public_schema().tenant_claim().to_owned();
            let principal = fraiseql_core::security::SecurityContext::from_token_claims(
                &user,
                request_id,
                Some(&tenant_claim),
            );
            admission::check_revocation(
                state,
                &user,
                &token,
                &origin.as_principal(Some(&principal)),
            )
            .await
            .map_err(|refusal| Box::new(storage_refusal(refusal)))?;
            (Some(principal), claims)
        },
        (None, Some(_), None) => {
            tracing::debug!("Storage auth: bearer did not match storage_token");
            admission::audit::record(
                admission::audit::Kind::AuthFailure,
                "Invalid storage token",
                &origin,
                "validate",
                None,
            );
            return Err(Box::new(
                (StatusCode::UNAUTHORIZED, "Invalid storage token").into_response(),
            ));
        },
        (None, None, _) => (None, fraiseql_storage::ClaimValues::new()),
    };
    let identified =
        admission::identify(state, headers, peer, principal, &AdmissionPolicy::STORAGE)
            .await
            .map_err(|refusal| Box::new(storage_refusal(refusal)))?;
    let user = identified.security_context().map(|ctx| fraiseql_storage::StorageUser {
        user_id: Some(ctx.user_id.to_string()),
        roles: ctx.scopes.clone(),
        claims,
    });
    Ok((user, Some(identified)))
}

/// The storage answer to an admission refusal.
fn storage_refusal(refusal: Refusal) -> axum::response::Response {
    use axum::{
        http::{StatusCode, header},
        response::IntoResponse,
    };

    let message = refusal.message().map(str::to_owned);
    match refusal {
        Refusal::IdentityDenied => {
            (StatusCode::FORBIDDEN, message.unwrap_or_default()).into_response()
        },
        Refusal::IdentityUnavailable => {
            (StatusCode::SERVICE_UNAVAILABLE, message.unwrap_or_default()).into_response()
        },
        Refusal::Tenant(error) | Refusal::Dispatch(error) | Refusal::Cost(error) => {
            let status = StatusCode::from_u16(error.status_code()).unwrap_or(StatusCode::FORBIDDEN);
            (status, error.to_string()).into_response()
        },
        Refusal::AmbiguousCredentials => (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer error=\"invalid_request\"")],
            message.unwrap_or_default(),
        )
            .into_response(),
        Refusal::TokenExpired
        | Refusal::TokenInvalid
        | Refusal::TokenRevoked
        | Refusal::InvalidApiKey => {
            let message = message.unwrap_or_default();
            (
                StatusCode::UNAUTHORIZED,
                [(
                    header::WWW_AUTHENTICATE,
                    format!("Bearer error=\"invalid_token\", error_description=\"{message}\""),
                )],
                message,
            )
                .into_response()
        },
    }
}

/// Map a presented bearer token to an admin [`fraiseql_storage::StorageUser`]
/// when it matches the configured static `storage_token`.
///
/// The comparison is constant-time. Returns `None` when no `storage_token` is
/// configured, the configured token is empty, or the presented token does not
/// match — in which case the caller falls back to OIDC validation or rejects
/// the request. The admin user carries the storage-admin role
/// ([`fraiseql_storage::STORAGE_ADMIN_ROLE`]) recognised by the storage RLS
/// evaluator, granting full access regardless of bucket ownership.
fn storage_admin_user(
    presented: &str,
    configured: Option<&str>,
) -> Option<fraiseql_storage::StorageUser> {
    let configured = configured?;
    // Reject an empty configured token outright so a misconfigured
    // `storage_token = ""` cannot grant admin to a bare `Authorization: Bearer`.
    if configured.is_empty() {
        return None;
    }
    if crate::middleware::auth::constant_time_compare(presented, configured) {
        Some(fraiseql_storage::StorageUser {
            user_id: Some("storage-admin".to_string()),
            // Grant the explicit storage-admin role, NOT the generic `"admin"`,
            // so it stays in lockstep with the storage RLS evaluator (M-storage-scope).
            roles:   vec![fraiseql_storage::STORAGE_ADMIN_ROLE.to_string()],
            // The static token carries no claims. It does not need any: the
            // storage-admin role bypasses policy evaluation entirely.
            claims:  fraiseql_storage::ClaimValues::new(),
        })
    } else {
        None
    }
}

#[cfg(test)]
mod tests;
