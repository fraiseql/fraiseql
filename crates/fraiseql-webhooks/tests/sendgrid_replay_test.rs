//! SR-4: O2 — SendGridVerifier used HMAC-SHA256 instead of ECDSA P-256.
//!       Any HMAC-signed payload was being accepted as a valid SendGrid webhook.
//!       Fix: verifier now uses ECDSA P-256 with SHA-256 (the SendGrid-specified algorithm).
//!
//! Tests generate a real P-256 key pair at runtime so no hard-coded key material
//! is required. This also ensures the test is not brittle to key rotation.
//!
//! **Infrastructure:** none
//! **Parallelism:** safe

#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable
#![allow(clippy::doc_markdown)] // Reason: doc comments use type names without backticks for readability

use std::collections::BTreeMap;

use base64::{Engine as _, engine::general_purpose};
use fraiseql_webhooks::{
    InboundRequest, SignatureError, SignatureVerifier, Verified,
    signature::sendgrid::SendGridVerifier,
};
use p256::{
    ecdsa::{DerSignature, SigningKey, signature::Signer as _},
    pkcs8::{EncodePublicKey as _, LineEnding},
};

/// Drive the scheme the way the route does: put the credential under the header
/// the scheme reads, and hand it the whole request.
///
/// The argument order is the one `verify` had before #1321, so the rewrite of
/// these call sites carried no judgement about which value is which.
fn check(
    verifier: &impl SignatureVerifier,
    payload: &[u8],
    signature: &str,
    secret: &str,
    timestamp: Option<&str>,
) -> Result<Verified, SignatureError> {
    let mut headers = BTreeMap::new();
    headers.insert(
        "X-Twilio-Email-Event-Webhook-Signature".to_ascii_lowercase(),
        signature.to_string(),
    );
    if let Some(timestamp) = timestamp {
        headers.insert(
            "X-Twilio-Email-Event-Webhook-Timestamp".to_ascii_lowercase(),
            timestamp.to_string(),
        );
    }
    verifier.verify(&InboundRequest::new(&headers, payload, None), secret)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Generate a fresh P-256 signing key pair and return
/// `(signing_key, pem_public_key)`.
fn generate_p256_key() -> (SigningKey, String) {
    let signing_key = loop {
        // A random 32-byte string is a valid scalar unless it is zero or not below the
        // group order; both are vanishingly rare, but retry rather than assume.
        if let Ok(key) = SigningKey::from_slice(&rand::random::<[u8; 32]>()) {
            break key;
        }
    };
    let pem = signing_key
        .verifying_key()
        .to_public_key_pem(LineEnding::LF)
        .expect("public key to PEM must succeed");
    (signing_key, pem)
}

/// Return the current Unix timestamp as a decimal string.
fn fresh_timestamp() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        .to_string()
}

/// Sign `timestamp + payload` with the provided signing key and return a
/// Base64-encoded DER signature (the format SendGrid uses).
fn sendgrid_sign(signing_key: &SigningKey, payload: &[u8], timestamp: &str) -> String {
    let mut message = timestamp.as_bytes().to_vec();
    message.extend_from_slice(payload);
    let signature: DerSignature = signing_key.sign(&message);
    general_purpose::STANDARD.encode(signature.as_ref())
}

// ---------------------------------------------------------------------------
// SR-4 regression tests
// ---------------------------------------------------------------------------

/// A valid ECDSA P-256 signature over `timestamp + payload` must be accepted.
///
/// Before the O2 fix, SendGridVerifier used HMAC-SHA256, which would have
/// rejected a real ECDSA signature.
#[test]
fn valid_ecdsa_p256_signature_over_timestamp_and_payload_verifies() {
    let (signing_key, pem_public_key) = generate_p256_key();
    let payload = b"[{\"email\":\"test@example.com\",\"event\":\"delivered\"}]";
    let timestamp = fresh_timestamp();

    let sig_b64 = sendgrid_sign(&signing_key, payload, &timestamp);
    let verifier = SendGridVerifier::new();

    let result = check(&verifier, payload, &sig_b64, &pem_public_key, Some(&timestamp));

    assert!(
        result.is_ok(),
        "O2 regression: valid ECDSA P-256 signature was rejected: {result:?}"
    );
}

/// An HMAC-SHA256 signature (the old wrong algorithm) must NOT verify.
///
/// Before the O2 fix, the verifier accepted HMAC signatures. This test ensures
/// a forged HMAC signature does NOT pass the ECDSA verifier.
#[test]
fn hmac_sha256_forged_signature_is_rejected_by_ecdsa_verifier() {
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;

    let (_signing_key, pem_public_key) = generate_p256_key();
    let payload = b"[{\"email\":\"test@example.com\",\"event\":\"bounce\"}]";
    let timestamp = fresh_timestamp();

    // Forge: compute HMAC-SHA256 over timestamp+payload (wrong algorithm)
    let mut mac = Hmac::<Sha256>::new_from_slice(b"forged_secret").unwrap();
    mac.update(timestamp.as_bytes());
    mac.update(payload);
    let forged_sig = general_purpose::STANDARD.encode(mac.finalize().into_bytes());

    let verifier = SendGridVerifier::new();
    let result = check(&verifier, payload, &forged_sig, &pem_public_key, Some(&timestamp));

    assert!(
        result.is_err(),
        "O2 regression: HMAC-SHA256 forged signature was accepted by ECDSA verifier"
    );
}

/// A signature computed over the correct payload but a different timestamp must
/// be rejected. SendGrid includes the timestamp in the signed message to prevent
/// replay attacks where only the body matches.
#[test]
fn signature_over_wrong_timestamp_is_rejected() {
    let (signing_key, pem_public_key) = generate_p256_key();
    let payload = b"[{\"event\":\"click\"}]";

    // Sign with a fresh timestamp
    let sign_ts = fresh_timestamp();
    // Claim a slightly different timestamp at verification (still fresh, but doesn't match signed
    // message)
    let verify_ts = format!("{}9", sign_ts); // append "9" to make it different but still parse as i64

    let sig_b64 = sendgrid_sign(&signing_key, payload, &sign_ts);

    let verifier = SendGridVerifier::new();
    // Verify claiming a different timestamp — signed message does not match
    let result = check(&verifier, payload, &sig_b64, &pem_public_key, Some(&verify_ts));

    assert!(result.is_err(), "O2 regression: signature over wrong timestamp was accepted");
}

/// A signature computed by one key must be rejected when verified against a
/// different public key. This ensures the verifier actually checks the key.
#[test]
fn signature_from_different_key_is_rejected() {
    let (signing_key_a, _pem_a) = generate_p256_key();
    let (_signing_key_b, pem_b) = generate_p256_key();

    let payload = b"[{\"event\":\"open\"}]";
    let timestamp = fresh_timestamp();

    // Sign with key A
    let sig_b64 = sendgrid_sign(&signing_key_a, payload, &timestamp);

    // Verify against key B — must fail
    let verifier = SendGridVerifier::new();
    let result = check(&verifier, payload, &sig_b64, &pem_b, Some(&timestamp));

    assert!(result.is_err(), "O2 regression: signature from key A verified against key B");
}

/// A completely invalid signature string must return an error, not Ok(false).
#[test]
fn invalid_base64_signature_returns_error() {
    let (_signing_key, pem_public_key) = generate_p256_key();
    let verifier = SendGridVerifier::new();
    let ts = fresh_timestamp();
    let result = check(&verifier, b"payload", "not-valid-base64!!!", &pem_public_key, Some(&ts));
    assert!(result.is_err(), "O2 regression: invalid base64 signature must return Err");
}
