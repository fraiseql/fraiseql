use fraiseql_error::FraiseQLError;

use super::WebhookError;

#[test]
fn database_error_maps_to_retryable_5xx() {
    let err: FraiseQLError = WebhookError::Database("connection reset".into()).into();
    assert_eq!(
        err.status_code(),
        500,
        "a webhook DB blip must be a retryable 5xx, not a permanent 400"
    );
}

#[test]
fn missing_secret_maps_to_5xx() {
    let err: FraiseQLError = WebhookError::MissingSecret("stripe".into()).into();
    assert_eq!(err.status_code(), 500, "a server-side config error is not the sender's fault");
}

#[test]
fn invalid_payload_maps_to_4xx() {
    let err: FraiseQLError = WebhookError::InvalidPayload("bad json".into()).into();
    assert_eq!(err.status_code(), 400, "a malformed sender payload is a genuine 4xx");
}

#[test]
fn signature_invalid_maps_to_401() {
    let err: FraiseQLError = WebhookError::SignatureInvalid("signature mismatch".into()).into();
    assert_eq!(
        err.status_code(),
        401,
        "a forged signature is an authentication failure, not a 400/500"
    );
}
