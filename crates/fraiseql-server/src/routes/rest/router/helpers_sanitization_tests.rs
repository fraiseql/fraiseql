//! H7: REST internal (5xx) error bodies must not leak raw DB/SQL text when error
//! sanitization is enabled — previously the REST path wrote `err.to_string()`
//! (schema names, constraint detail, SQL fragments) verbatim into the body.
#![allow(clippy::unwrap_used, clippy::expect_used)] // Reason: test code, panics are acceptable

use fraiseql_error::FraiseQLError;

use super::{RestError, RestResponse, rest_result_to_response};
use crate::config::error_sanitization::{ErrorSanitizationConfig, ErrorSanitizer};

fn enabled_sanitizer() -> ErrorSanitizer {
    ErrorSanitizer::new(ErrorSanitizationConfig {
        enabled: true,
        ..ErrorSanitizationConfig::default()
    })
}

/// A realistic raw Postgres error for a non-22/23 SQLSTATE (undefined function),
/// which the `From<FraiseQLError>` mapper routes to a 500.
fn raw_db_error() -> FraiseQLError {
    FraiseQLError::Database {
        message:    "function app.fn_secret(integer) does not exist in SELECT app.fn_secret($1)"
            .into(),
        sql_state:  Some("42883".into()),
        constraint: None,
    }
}

async fn body_message(response: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    json["error"]["message"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn internal_db_error_is_sanitized_when_enabled() {
    let err = RestError::from(raw_db_error());
    assert_eq!(err.status, axum::http::StatusCode::INTERNAL_SERVER_ERROR);

    let response = rest_result_to_response(Err(err), &enabled_sanitizer());
    let message = body_message(response).await;

    assert_eq!(message, "An internal error occurred");
    for leak in ["fn_secret", "does not exist", "SELECT", "app."] {
        assert!(!message.contains(leak), "client body must not leak `{leak}`: {message}");
    }
}

#[tokio::test]
async fn internal_db_error_passes_through_when_sanitization_disabled() {
    // Without sanitization, behaviour is unchanged (matches the GraphQL surface):
    // the raw message is still rendered — this is the leak the gate now closes.
    let err = RestError::from(raw_db_error());
    let response = rest_result_to_response(Err(err), &ErrorSanitizer::disabled());
    let message = body_message(response).await;
    assert!(
        message.contains("fn_secret") && message.contains("does not exist"),
        "disabled sanitizer must render the raw message: {message}"
    );
}

#[tokio::test]
async fn a_client_input_4xx_is_sanitized_but_still_reads_as_the_caller_s_fault() {
    // ⚠ Inverted by #1153, deliberately — this assertion used to require the opposite.
    //
    // It previously demanded that the raw Postgres text survive at 400, reasoning that
    // the message tells the caller what they did wrong. #1153 established the reverse:
    // SQLSTATE classes 22 and 23 are precisely the faults a caller can provoke on
    // demand, so sanitizing only 5xx left the sanitizer's reach as the *complement* of
    // the reachable set — while the compiled artefact advertised
    // `sanitize_database_errors: true`. The text is Postgres-authored and not a surface
    // this project controls: 22P02 names a column's type, 22001 its width, and the
    // class-23 case that prompted the fix returned a function name, two table names the
    // client never referenced, an FK column and the constraint identifier.
    //
    // What the caller keeps is the actionable part — the error *code* — plus a message
    // that still attributes the fault to the request rather than to the server. Only
    // the free text is withheld.
    //
    // Do not restore `contains("not-a-uuid")` to settle a DX complaint. Re-widening
    // means deciding per SQLSTATE class which Postgres message text is safe to forward,
    // and that taxonomy is exactly what #1153 removed.
    let err = RestError::from(FraiseQLError::Database {
        message:    "invalid input syntax for type uuid: \"not-a-uuid\"".into(),
        sql_state:  Some("22P02".into()),
        constraint: None,
    });
    assert_eq!(err.status, axum::http::StatusCode::BAD_REQUEST);

    let response = rest_result_to_response(Err(err), &enabled_sanitizer());
    let message = body_message(response).await;

    // Positive assertion first: absence-only checks pass on an unsanitized message too.
    assert_eq!(message, "The request contains an invalid value");
    assert!(!message.contains("not-a-uuid"), "raw database text must not survive: {message}");
    assert!(
        !message.to_lowercase().contains("internal"),
        "a client fault must not be described as an internal error: {message}"
    );
}

#[tokio::test]
async fn ok_responses_are_unaffected() {
    let response = rest_result_to_response(
        Ok(RestResponse {
            status:  axum::http::StatusCode::OK,
            headers: axum::http::HeaderMap::new(),
            body:    Some(serde_json::json!({"data": {"id": 1}})),
        }),
        &enabled_sanitizer(),
    );
    assert_eq!(response.status(), axum::http::StatusCode::OK);
}
