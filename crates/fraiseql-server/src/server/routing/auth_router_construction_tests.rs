use super::*;

/// Session store double: never invoked — the test only constructs the router.
struct NoopSessionStore;

fn double_error() -> fraiseql_auth::AuthError {
    fraiseql_auth::AuthError::ConfigError {
        message: "construction-only double".to_string(),
    }
}

#[async_trait::async_trait]
impl fraiseql_auth::SessionStore for NoopSessionStore {
    async fn create_session(
        &self,
        _user_id: &str,
        _expires_at: u64,
    ) -> fraiseql_auth::Result<fraiseql_auth::TokenPair> {
        Err(double_error())
    }

    async fn revoke_all_sessions(&self, _user_id: &str) -> fraiseql_auth::Result<()> {
        Ok(())
    }
}

/// axum validates path-capture syntax inside `Router::route`, so a bad
/// literal panics here in `cargo test` rather than at first server boot.
#[tokio::test]
async fn social_router_constructs() {
    let state = fraiseql_auth::MultiProviderAuthState::new(
        Arc::new(fraiseql_auth::InMemoryStateStore::new()),
        Arc::new(NoopSessionStore),
    );
    let _router = social_router(Arc::new(state));
}

/// Same gate for the `[auth.local]` OTP group (#367).
#[tokio::test]
async fn otp_router_constructs() {
    let _router: Router = Router::new()
        .route("/auth/v1/otp", post(crate::auth::otp_send))
        .route("/auth/v1/verify", post(crate::auth::otp_verify))
        .with_state(Arc::new(fraiseql_auth::OtpRouteState {
            otp_store:       Arc::new(fraiseql_auth::InMemoryOtpStore::new()),
            email_delivery:  Arc::new(fraiseql_auth::NoopEmailDelivery),
            session_store:   Arc::new(NoopSessionStore),
            account_store:   None,
            allow_gate:      None,
            session_cookies: None,
        }));
}

/// Same gate for the `[auth.local]` MFA group (#367).
#[tokio::test]
async fn mfa_router_constructs() {
    let _router: Router = Router::new()
        .route("/auth/v1/mfa/enroll", post(mfa_enroll))
        .route("/auth/v1/mfa/confirm", post(mfa_confirm))
        .route("/auth/v1/mfa/verify", post(mfa_verify))
        .route("/auth/v1/mfa/unenroll", post(mfa_unenroll))
        .with_state(Arc::new(fraiseql_auth::MfaRouteState {
            mfa_store:       Arc::new(fraiseql_auth::InMemoryMfaStore::new()),
            session_store:   Arc::new(NoopSessionStore),
            issuer:          "FraiseQL".to_string(),
            verify_limiter:  Arc::new(fraiseql_auth::KeyedRateLimiter::new(
                fraiseql_auth::AuthRateLimitConfig {
                    enabled:      true,
                    max_requests: 50,
                    window_secs:  60,
                },
            )),
            session_cookies: None,
        }));
}
