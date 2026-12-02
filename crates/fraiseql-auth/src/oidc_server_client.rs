//! Server-side OIDC client for PKCE authorization code flows.
//!
//! This is a minimal, runtime-facing client that:
//! 1. Builds the OIDC `/authorize` redirect URL with PKCE parameters.
//! 2. Exchanges the authorization code + `code_verifier` for tokens.
// The client secret is loaded from the environment at runtime and is NEVER
// stored in the compiled schema or TOML config.

use std::{fmt, sync::Arc};

use serde::Deserialize;
use zeroize::Zeroizing;

use crate::error::AuthError;

// ---------------------------------------------------------------------------
// Token response from the provider
// ---------------------------------------------------------------------------

/// Minimal token response from the OIDC `/token` endpoint.
#[derive(Debug, Deserialize)]
pub struct OidcTokenResponse {
    /// The access token.
    pub access_token:  String,
    /// The OpenID Connect identity token (if requested).
    pub id_token:      Option<String>,
    /// Seconds until the access token expires.
    pub expires_in:    Option<u64>,
    /// Refresh token (if the provider issued one).
    pub refresh_token: Option<String>,
}

// ---------------------------------------------------------------------------
// OidcServerClient
// ---------------------------------------------------------------------------

/// Minimal OIDC client for server-side PKCE code exchange.
///
/// Constructed once at server startup from the compiled schema.
/// The client secret is read from the environment at that time and
/// held in memory — it is never written to disk or emitted in logs.
pub struct OidcServerClient {
    client_id:                String,
    /// Intentionally private: the secret must never be accessible via a field.
    /// Stored as `Zeroizing<String>` so the key material is wiped from memory
    /// when this struct is dropped.
    pub(crate) client_secret: Zeroizing<String>,
    server_redirect_uri:      String,
    authorization_endpoint:   String,
    token_endpoint:           String,
}

/// Custom `Debug` implementation that redacts the client secret.
#[allow(clippy::missing_fields_in_debug)] // Reason: endpoint fields omitted to keep debug concise and avoid leaking config in logs
impl fmt::Debug for OidcServerClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OidcServerClient")
            .field("client_id", &self.client_id)
            .field("client_secret", &"[REDACTED]")
            .field("authorization_endpoint", &self.authorization_endpoint)
            .finish_non_exhaustive()
    }
}

#[allow(clippy::panic)] // Reason: no client can exchange a code; `Client::default()` panics here too
fn unbuildable(error: &reqwest::Error) -> reqwest::Client {
    panic!("the token exchange HTTP client cannot be built: {error}")
}

impl OidcServerClient {
    /// Maximum byte length for an inbound PKCE `code_verifier` (RFC 7636 §4.1).
    ///
    /// Values longer than 128 characters exceed the RFC ceiling; rejecting them
    /// before the outbound token request prevents log injection and memory
    /// exhaustion on the provider side.
    pub(crate) const MAX_CODE_VERIFIER_BYTES: usize = 128;
    /// Maximum byte size accepted from the OIDC token endpoint response.
    ///
    /// A well-formed token response is a few KiB at most.  1 MiB prevents a
    /// malicious or compromised OIDC provider from exhausting server memory.
    pub(crate) const MAX_OIDC_RESPONSE_BYTES: usize = 1024 * 1024;
    /// Minimum byte length for an inbound PKCE `code_verifier` (RFC 7636 §4.1).
    ///
    /// RFC 7636 mandates that the code verifier be between 43 and 128 characters.
    /// Rejecting values below this floor prevents malformed verifiers — which
    /// a browser extension or man-in-the-browser attack might supply — from
    /// reaching the upstream OIDC provider.
    pub(crate) const MIN_CODE_VERIFIER_BYTES: usize = 43;

    /// The HTTP client [`Self::exchange_code`] is meant to be given: bounded to 30 seconds
    /// and following no redirect. The exchange carries the client secret, so a redirect
    /// from the token endpoint is its answer, never a second address to send the secret
    /// to.
    ///
    /// # Panics
    ///
    /// When the TLS backend cannot initialise, where `reqwest::Client::default()` panics
    /// too; a client built any other way would follow redirects.
    #[must_use]
    pub fn token_exchange_client() -> reqwest::Client {
        reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|e| unbuildable(&e))
    }

    /// Construct a client directly from resolved credentials and endpoints.
    ///
    /// Prefer [`Self::from_compiled_schema`] in production code.
    /// This constructor exists for testing and direct wiring.
    pub fn new(
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
        server_redirect_uri: impl Into<String>,
        authorization_endpoint: impl Into<String>,
        token_endpoint: impl Into<String>,
    ) -> Self {
        Self {
            client_id:              client_id.into(),
            client_secret:          Zeroizing::new(client_secret.into()),
            server_redirect_uri:    server_redirect_uri.into(),
            authorization_endpoint: authorization_endpoint.into(),
            token_endpoint:         token_endpoint.into(),
        }
    }

    /// Build an `OidcServerClient` from the compiled schema JSON, resolving the
    /// OIDC endpoints by fetching the provider's discovery document **at boot**
    /// (#621).
    ///
    /// The compiled `auth` object carries only the client identity and the
    /// provider's `discovery_url`; `authorization_endpoint` / `token_endpoint` are
    /// resolved here from `discovery_url/.well-known/openid-configuration` under the
    /// shared SSRF guards. This keeps the compiler hermetic (no network at compile
    /// time) and the endpoints always fresh (no cached discovery going stale).
    ///
    /// Returns `Ok(None)` when the compiled schema declares no PKCE client (the `[auth]`
    /// group `discovery_url`, `client_id`, `client_secret_env`, `server_redirect_uri`,
    /// compiled as `auth.pkce`).
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::ConfigError`] when the declared client cannot be built:
    /// `auth.pkce` does not deserialize, the variable `client_secret_env` names is
    /// unset or empty, or the discovery document cannot be fetched, is refused by the
    /// SSRF gate, answers with an error status, or does not parse. A server with PKCE
    /// enabled refuses to start on any of these: serving on would mount no login.
    /// No error quotes the secret.
    pub async fn from_compiled_schema(
        schema_json: &serde_json::Value,
    ) -> Result<Option<Arc<Self>>, AuthError> {
        // ── Load the [auth] PKCE group (compiled `auth.pkce`, #621/#368) ──
        #[derive(Deserialize)]
        struct AuthCfg {
            discovery_url:       String,
            client_id:           String,
            client_secret_env:   String,
            server_redirect_uri: String,
        }

        let Some(section) = schema_json.get("auth").and_then(|v| v.get("pkce")) else {
            return Ok(None);
        };
        let auth_cfg: AuthCfg =
            serde_json::from_value(section.clone()).map_err(|e| AuthError::ConfigError {
                message: format!("[auth] is not a valid PKCE client: {e}"),
            })?;

        // ── Read client secret from env ───────────────────────────────────
        let client_secret = match std::env::var(&auth_cfg.client_secret_env) {
            Ok(secret) if !secret.is_empty() => secret,
            Ok(_) => {
                return Err(AuthError::ConfigError {
                    message: format!(
                        "[auth] client_secret_env {} is set but empty: the token \
                         exchange cannot authenticate the client without it",
                        auth_cfg.client_secret_env
                    ),
                });
            },
            Err(_) => {
                return Err(AuthError::ConfigError {
                    message: format!(
                        "[auth] client_secret_env {} is not set: the token exchange \
                         cannot authenticate the client without it",
                        auth_cfg.client_secret_env
                    ),
                });
            },
        };

        // ── Resolve endpoints via boot-time discovery (#621) ──────────────
        let discovery = crate::oidc_provider::fetch_oidc_discovery(&auth_cfg.discovery_url)
            .await
            .map_err(|e| AuthError::ConfigError {
            message: format!(
                "[auth] discovery against {} failed: {e}. Check discovery_url and \
                     that the provider is reachable",
                auth_cfg.discovery_url
            ),
        })?;

        Ok(Some(Arc::new(Self {
            client_id:              auth_cfg.client_id,
            client_secret:          Zeroizing::new(client_secret),
            server_redirect_uri:    auth_cfg.server_redirect_uri,
            authorization_endpoint: discovery.authorization_endpoint,
            token_endpoint:         discovery.token_endpoint,
        })))
    }

    /// Build the OIDC `/authorize` redirect URL with all required PKCE params.
    ///
    /// The `state`, `code_challenge`, and `redirect_uri` values are
    /// percent-encoded so that base64-url characters (+, /, =) do not
    /// break query string parsing on the provider side.
    #[must_use]
    pub fn authorization_url(
        &self,
        state: &str,
        code_challenge: &str,
        code_challenge_method: &str,
    ) -> String {
        format!(
            "{}?response_type=code\
             &client_id={}\
             &redirect_uri={}\
             &scope=openid%20email%20profile\
             &state={}\
             &code_challenge={}\
             &code_challenge_method={}",
            self.authorization_endpoint,
            urlencoding::encode(&self.client_id),
            urlencoding::encode(&self.server_redirect_uri),
            urlencoding::encode(state),
            urlencoding::encode(code_challenge),
            code_challenge_method,
        )
    }

    // 1 MiB

    /// Exchange an authorization code for tokens.
    ///
    /// Sends a `POST` to the provider's `/token` endpoint with the PKCE
    /// `code_verifier` and all required OAuth2 fields.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails, the provider returns a
    /// non-success status, the response exceeds `MAX_OIDC_RESPONSE_BYTES`, or
    /// the response body cannot be parsed as JSON.
    pub async fn exchange_code(
        &self,
        code: &str,
        code_verifier: &str,
        http: &reqwest::Client,
    ) -> Result<OidcTokenResponse, anyhow::Error> {
        // SECURITY: RFC 7636 §4.1 mandates 43–128 ASCII characters for code_verifier.
        // Reject out-of-range values before they reach the upstream OIDC provider.
        anyhow::ensure!(
            code_verifier.len() >= Self::MIN_CODE_VERIFIER_BYTES,
            "code_verifier too short ({} bytes, min {})",
            code_verifier.len(),
            Self::MIN_CODE_VERIFIER_BYTES,
        );
        anyhow::ensure!(
            code_verifier.len() <= Self::MAX_CODE_VERIFIER_BYTES,
            "code_verifier too long ({} bytes, max {})",
            code_verifier.len(),
            Self::MAX_CODE_VERIFIER_BYTES,
        );

        let resp = http
            .post(&self.token_endpoint)
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("code_verifier", code_verifier),
                ("redirect_uri", self.server_redirect_uri.as_str()),
                ("client_id", self.client_id.as_str()),
                ("client_secret", self.client_secret.as_str()),
            ])
            .send()
            .await?;

        let status = resp.status();

        // Read body with error propagation — unwrap_or_default() would silently
        // discard network errors and return an empty body, masking failures.
        let body_bytes = resp
            .bytes()
            .await
            .map_err(|e| anyhow::anyhow!("Failed to read token response: {e}"))?;

        // Size guard BEFORE the status check: a compromised provider could exhaust
        // memory by sending an oversized non-2xx response that bypassed a later cap.
        anyhow::ensure!(
            body_bytes.len() <= Self::MAX_OIDC_RESPONSE_BYTES,
            "OIDC token response too large ({} bytes, max {})",
            body_bytes.len(),
            Self::MAX_OIDC_RESPONSE_BYTES
        );

        if !status.is_success() {
            // Body is already bounded by the size check above — no need for .min().
            let body = String::from_utf8_lossy(&body_bytes);
            anyhow::bail!("token endpoint returned {status}: {body}");
        }

        Ok(serde_json::from_slice::<OidcTokenResponse>(&body_bytes)?)
    }
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------
