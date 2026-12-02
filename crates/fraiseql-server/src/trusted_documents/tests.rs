//! The trusted-document store: resolution by mode, manifest loading and hot reload.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable
#![allow(clippy::cast_precision_loss)] // Reason: test metrics reporting
#![allow(clippy::cast_sign_loss)] // Reason: test data uses small positive integers
#![allow(clippy::cast_possible_truncation)] // Reason: test data values are bounded
#![allow(clippy::cast_possible_wrap)] // Reason: test data values are bounded
#![allow(clippy::missing_panics_doc)] // Reason: test helpers
#![allow(clippy::missing_errors_doc)] // Reason: test helpers
#![allow(missing_docs)] // Reason: test code
#![allow(clippy::items_after_statements)] // Reason: test helpers defined near use site

use std::collections::HashMap;

use super::*;

fn test_documents() -> HashMap<String, String> {
    let mut docs = HashMap::new();
    docs.insert("sha256:abc123".to_string(), "{ users { id } }".to_string());
    docs.insert("sha256:def456".to_string(), "mutation { createUser { id } }".to_string());
    docs
}

#[test]
fn strict_mode_rejects_raw_query() {
    let store = TrustedDocumentStore::from_documents(test_documents(), TrustedDocumentMode::Strict);
    let result = store.resolve(None, Some("{ users { id } }"));
    assert!(matches!(result, Err(TrustedDocumentError::ForbiddenRawQuery)));
}

#[test]
fn strict_mode_accepts_valid_document_id() {
    let store = TrustedDocumentStore::from_documents(test_documents(), TrustedDocumentMode::Strict);
    let result = store.resolve(Some("sha256:abc123"), None);
    assert_eq!(result.unwrap(), "{ users { id } }");
}

#[test]
fn strict_mode_rejects_unknown_document_id() {
    let store = TrustedDocumentStore::from_documents(test_documents(), TrustedDocumentMode::Strict);
    let result = store.resolve(Some("sha256:unknown"), None);
    assert!(matches!(result, Err(TrustedDocumentError::DocumentNotFound { .. })));
}

#[test]
fn permissive_mode_allows_raw_queries() {
    let store =
        TrustedDocumentStore::from_documents(test_documents(), TrustedDocumentMode::Permissive);
    let result = store.resolve(None, Some("{ arbitrary { query } }"));
    assert_eq!(result.unwrap(), "{ arbitrary { query } }");
}

#[test]
fn permissive_mode_uses_manifest_for_document_id() {
    let store =
        TrustedDocumentStore::from_documents(test_documents(), TrustedDocumentMode::Permissive);
    let result = store.resolve(Some("sha256:abc123"), None);
    assert_eq!(result.unwrap(), "{ users { id } }");
}

#[test]
fn document_id_without_prefix_is_resolved() {
    let store = TrustedDocumentStore::from_documents(test_documents(), TrustedDocumentMode::Strict);
    let result = store.resolve(Some("abc123"), None);
    assert_eq!(result.unwrap(), "{ users { id } }");
}

#[test]
fn disabled_store_passes_through() {
    let store = TrustedDocumentStore::disabled();
    let result = store.resolve(None, Some("{ anything }"));
    assert_eq!(result.unwrap(), "{ anything }");
}

#[test]
fn hot_reload_replaces_documents() {
    let store = TrustedDocumentStore::from_documents(test_documents(), TrustedDocumentMode::Strict);
    assert_eq!(store.document_count(), 2);

    let mut new_docs = HashMap::new();
    new_docs.insert("sha256:new123".to_string(), "{ new query }".to_string());
    store.replace_documents(new_docs);

    assert_eq!(store.document_count(), 1);
    let result = store.resolve(Some("sha256:new123"), None);
    assert_eq!(result.unwrap(), "{ new query }");

    let result = store.resolve(Some("sha256:abc123"), None);
    assert!(
        matches!(result, Err(TrustedDocumentError::DocumentNotFound { .. })),
        "expected DocumentNotFound after hot-reload removed old document, got: {result:?}"
    );
}

#[test]
fn manifest_file_loading() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("trusted-documents.json");
    let manifest = serde_json::json!({
        "version": 1,
        "documents": {
            "sha256:aaa": "{ users { id } }",
            "sha256:bbb": "{ posts { title } }"
        }
    });
    std::fs::write(&path, serde_json::to_string(&manifest).unwrap()).unwrap();

    let store =
        TrustedDocumentStore::from_manifest_file(&path, TrustedDocumentMode::Strict).unwrap();
    assert_eq!(store.document_count(), 2);
    let result = store.resolve(Some("sha256:aaa"), None);
    assert_eq!(result.unwrap(), "{ users { id } }");
}

#[test]
fn manifest_file_exceeding_size_limit_is_rejected() {
    use std::io::Write as _;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("huge-manifest.json");

    let mut f = std::fs::File::create(&path).unwrap();
    f.write_all(b"{\"version\":1,\"documents\":{}}").unwrap();
    let padding = vec![b' '; (MAX_MANIFEST_BYTES + 1) as usize];
    f.write_all(&padding).unwrap();
    drop(f);

    let result = TrustedDocumentStore::from_manifest_file(&path, TrustedDocumentMode::Strict);
    assert!(result.is_err(), "oversized manifest must be rejected");
    let msg = result.err().unwrap().to_string();
    assert!(
        msg.contains("too large") || msg.contains("10485760"),
        "error must mention size limit: {msg}"
    );
}

#[test]
fn manifest_file_at_size_limit_is_accepted_if_valid() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("small-manifest.json");
    let manifest = serde_json::json!({"version": 1, "documents": {}});
    std::fs::write(&path, serde_json::to_string(&manifest).unwrap()).unwrap();
    TrustedDocumentStore::from_manifest_file(&path, TrustedDocumentMode::Permissive)
        .unwrap_or_else(|e| panic!("small valid manifest must be accepted: {e}"));
}
