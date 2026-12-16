//! REST response and error types.
//!
//! [`RestResponse`] wraps HTTP status, headers, and optional body.
//! [`RestError`] maps [`FraiseQLError`] to HTTP status codes and structured
//! error responses.

use axum::http::StatusCode;
use fraiseql_error::FraiseQLError;
use serde_json::json;

use crate::error::{ClientInputSqlState, ErrorCode, classify_client_input_sqlstate};

/// HTTP response with status, headers, and optional body.
pub struct RestResponse {
    /// HTTP status code.
    pub status:  StatusCode,
    /// Response headers.
    pub headers: axum::http::HeaderMap,
    /// Response body (None for 204 No Content).
    pub body:    Option<serde_json::Value>,
}

/// REST-specific error with HTTP status code.
#[derive(Debug)]
pub struct RestError {
    /// HTTP status code.
    pub status:           StatusCode,
    /// Error code string.
    pub code:             &'static str,
    /// Human-readable error message.
    pub message:          String,
    /// Structured details for field-level errors.
    pub details:          Option<serde_json::Value>,
    /// Seconds the client should wait before retrying, sent as `Retry-After`: set from
    /// an error that names a wait (a spent cost window, a rate limit). A wait of 0 names
    /// none. Non-zero, so that it fits beside `status` and leaves the error no larger.
    pub retry_after_secs: Option<std::num::NonZeroU32>,
}

impl RestError {
    /// Whether this error's message was written by the database driver.
    ///
    /// The REST spelling of [`ErrorCode::carries_database_text`]. `RestError.code` is a
    /// wire string rather than the enum, so the question is asked of the string — and
    /// `database_text_codes_agree_across_surfaces` pins the two lists equal, because two
    /// hand-maintained copies of one security policy are exactly how a surface ends up
    /// enforcing less than its sibling (#1153, and #966 before it).
    #[must_use]
    pub fn carries_database_text(&self) -> bool {
        matches!(
            self.code,
            "INTERNAL_SERVER_ERROR" | "DATABASE_ERROR" | "BAD_USER_INPUT" | "CONSTRAINT_VIOLATION"
        )
    }

    /// The [`ErrorCode`] this error corresponds to, for choosing the replacement message
    /// class when it is sanitized.
    ///
    /// Only the two client-fault database codes need distinguishing; everything else
    /// takes the generic internal message. This never widens *what* is sanitized —
    /// [`carries_database_text`](Self::carries_database_text) is the only thing that
    /// decides that.
    #[must_use]
    pub fn database_error_code(&self) -> ErrorCode {
        match self.code {
            "BAD_USER_INPUT" => ErrorCode::BadUserInput,
            "CONSTRAINT_VIOLATION" => ErrorCode::ConstraintViolation,
            _ => ErrorCode::InternalServerError,
        }
    }

    /// 400 Bad Request.
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status:           StatusCode::BAD_REQUEST,
            code:             "BAD_REQUEST",
            message:          message.into(),
            details:          None,
            retry_after_secs: None,
        }
    }

    /// 400 Bad Request — client-input data exception (SQLSTATE class 22, #413).
    pub fn bad_user_input(message: impl Into<String>) -> Self {
        Self {
            status:           StatusCode::BAD_REQUEST,
            code:             "BAD_USER_INPUT",
            message:          message.into(),
            details:          None,
            retry_after_secs: None,
        }
    }

    /// 400 Bad Request — integrity-constraint violation (SQLSTATE class 23, #413).
    pub fn constraint_violation(message: impl Into<String>) -> Self {
        Self {
            status:           StatusCode::BAD_REQUEST,
            code:             "CONSTRAINT_VIOLATION",
            message:          message.into(),
            details:          None,
            retry_after_secs: None,
        }
    }

    /// 401 Unauthorized — no authenticated principal on a route that requires one.
    ///
    /// The single construction site for the `require_auth` refusal. Before #810 this
    /// shape existed inline in the SSE handler only, and the GET/POST/PUT/PATCH/DELETE
    /// handlers never consulted the flag at all — while the served `OpenAPI` advertised
    /// `BearerAuth` and a documented 401 on every one of them.
    #[must_use]
    pub fn unauthenticated() -> Self {
        Self {
            status:           StatusCode::UNAUTHORIZED,
            code:             "UNAUTHENTICATED",
            message:          "Authentication required".to_string(),
            details:          None,
            retry_after_secs: None,
        }
    }

    /// 403 Forbidden.
    #[must_use]
    pub fn forbidden() -> Self {
        Self {
            status:           StatusCode::FORBIDDEN,
            code:             "FORBIDDEN",
            message:          "Access denied".to_string(),
            details:          None,
            retry_after_secs: None,
        }
    }

    /// 403 Forbidden by a rule written in SQL: [`forbidden`](Self::forbidden), naming
    /// the rule's identifier in `details.identifier`.
    #[must_use]
    pub fn refused(identifier: &str) -> Self {
        Self {
            details: Some(json!({ "identifier": identifier })),
            ..Self::forbidden()
        }
    }

    /// 503 Service Unavailable.
    ///
    /// Distinct from [`forbidden`](Self::forbidden) because the two say different
    /// things to a client: a denial is final, a transient resolver failure is
    /// retryable. Collapsing them would turn an outage into an apparent permission
    /// error (#1336).
    #[must_use]
    pub fn service_unavailable(message: impl Into<String>) -> Self {
        Self {
            status:           StatusCode::SERVICE_UNAVAILABLE,
            code:             "SERVICE_UNAVAILABLE",
            message:          message.into(),
            details:          None,
            retry_after_secs: None,
        }
    }

    /// 404 Not Found.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self {
            status:           StatusCode::NOT_FOUND,
            code:             "NOT_FOUND",
            message:          message.into(),
            details:          None,
            retry_after_secs: None,
        }
    }

    /// 422 Unprocessable Entity.
    pub fn unprocessable_entity(message: impl Into<String>, details: serde_json::Value) -> Self {
        Self {
            status:           StatusCode::UNPROCESSABLE_ENTITY,
            code:             "UNPROCESSABLE_ENTITY",
            message:          message.into(),
            details:          Some(details),
            retry_after_secs: None,
        }
    }

    /// 406 Not Acceptable — the client named a representation this route does not
    /// offer.
    ///
    /// Refusing rather than substituting the JSON envelope is deliberate: a client
    /// that asks for `application/x-ndjson` is asking to be handed a dataset, and
    /// silently serving it one page of an envelope instead is #811's failure mode
    /// wearing a different header.
    pub fn not_acceptable(message: impl Into<String>) -> Self {
        Self {
            status:           StatusCode::NOT_ACCEPTABLE,
            code:             "NOT_ACCEPTABLE",
            message:          message.into(),
            details:          None,
            retry_after_secs: None,
        }
    }

    /// 500 Internal Server Error.
    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            status:           StatusCode::INTERNAL_SERVER_ERROR,
            code:             "INTERNAL_SERVER_ERROR",
            message:          message.into(),
            details:          None,
            retry_after_secs: None,
        }
    }

    /// Build a `RestError` whose HTTP status is the canonical
    /// [`FraiseQLError::status_code`] — the single source of truth shared with the
    /// GraphQL mapper (L-error-map-triplication). The `code` string is derived from
    /// that status. Used for every variant that does not need a bespoke message
    /// (e.g. `Conflict` → 409, `RateLimited` → 429, `ServiceUnavailable` → 503,
    /// `Unsupported` → 501), so no variant silently collapses to 500
    /// (M-rest-error-mapper). 5xx messages are scrubbed by the error sanitizer
    /// downstream.
    fn from_canonical_status(err: &FraiseQLError) -> Self {
        let status =
            StatusCode::from_u16(err.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let code = match status {
            StatusCode::CONFLICT => "CONFLICT",
            StatusCode::REQUEST_TIMEOUT => "REQUEST_TIMEOUT",
            StatusCode::TOO_MANY_REQUESTS => "RATE_LIMITED",
            // `ResponseTooLarge` is the only variant that carries a 413, and without this
            // arm it fell to the wildcard and was reported as `INTERNAL_SERVER_ERROR`
            // beside a 413 status — a body contradicting its own status line, telling the
            // client a server fault where the variant's own documentation says
            // "permanent for the request as issued ... the caller narrows `?select=`".
            StatusCode::PAYLOAD_TOO_LARGE => "RESPONSE_TOO_LARGE",
            // A tenant over its storage quota (#633), the only variant carrying a 507.
            StatusCode::INSUFFICIENT_STORAGE => "INSUFFICIENT_STORAGE",
            StatusCode::NOT_IMPLEMENTED => "NOT_IMPLEMENTED",
            StatusCode::SERVICE_UNAVAILABLE => "SERVICE_UNAVAILABLE",
            StatusCode::BAD_REQUEST => "BAD_REQUEST",
            StatusCode::NOT_FOUND => "NOT_FOUND",
            StatusCode::UNAUTHORIZED => "UNAUTHENTICATED",
            StatusCode::FORBIDDEN => "FORBIDDEN",
            _ => "INTERNAL_SERVER_ERROR",
        };
        let retry_after_secs = match err {
            FraiseQLError::CostExceeded {
                retry_after_secs, ..
            } => retry_after_secs.and_then(wait),
            FraiseQLError::RateLimited {
                retry_after_secs, ..
            } => wait(*retry_after_secs),
            _ => None,
        };
        Self {
            status,
            code,
            message: err.to_string(),
            details: None,
            retry_after_secs,
        }
    }

    /// Convert to a JSON error body.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        let mut error = json!({
            "error": {
                "code": self.code,
                "message": self.message,
            }
        });
        if let Some(ref details) = self.details {
            error["error"]["details"] = details.clone();
        }
        error
    }
}

impl From<FraiseQLError> for RestError {
    fn from(err: FraiseQLError) -> Self {
        match &err {
            FraiseQLError::NotFound { .. } => Self::not_found(err.to_string()),
            FraiseQLError::Validation { .. }
            | FraiseQLError::UnknownField { .. }
            | FraiseQLError::UnknownType { .. } => Self::bad_request(err.to_string()),
            FraiseQLError::Authorization { .. } => Self::forbidden(),
            FraiseQLError::Refused { identifier } => Self::refused(identifier),
            FraiseQLError::Misdirected => Self {
                status:           StatusCode::MISDIRECTED_REQUEST,
                code:             err.error_code(),
                message:          err.to_string(),
                details:          None,
                retry_after_secs: None,
            },
            FraiseQLError::Authentication { .. } => Self {
                status:           StatusCode::UNAUTHORIZED,
                code:             "UNAUTHENTICATED",
                message:          "Authentication required".to_string(),
                details:          None,
                retry_after_secs: None,
            },
            // Client-input DB faults (SQLSTATE 22xxx/23xxx) are 400, not 500 (#413);
            // genuine server faults (other classes, no SQLSTATE, connection pool) fall
            // through to the canonical 500. Mirrors the GraphQL mapper. This is the one
            // documented place where the REST status intentionally diverges from
            // `status_code()` (which maps all `Database` to 500).
            FraiseQLError::Database { sql_state, .. } => {
                match classify_client_input_sqlstate(sql_state.as_deref()) {
                    Some(ClientInputSqlState::DataException) => {
                        Self::bad_user_input(err.to_string())
                    },
                    Some(ClientInputSqlState::IntegrityConstraint) => {
                        Self::constraint_violation(err.to_string())
                    },
                    None => Self::from_canonical_status(&err),
                }
            },
            // Every other variant derives its HTTP status from the canonical
            // `status_code()` — so `Conflict` → 409, `RateLimited` → 429,
            // `Timeout`/`Cancelled` → 408, `ServiceUnavailable` → 503,
            // `Unsupported` → 501, and any future variant get the correct status
            // instead of silently collapsing to 500 (M-rest-error-mapper).
            _ => Self::from_canonical_status(&err),
        }
    }
}

/// A wait in seconds as `RestError` carries it: none for 0, and one past `u32::MAX`
/// seconds (136 years) held at the maximum.
fn wait(secs: u64) -> Option<std::num::NonZeroU32> {
    std::num::NonZeroU32::new(u32::try_from(secs).unwrap_or(u32::MAX))
}
