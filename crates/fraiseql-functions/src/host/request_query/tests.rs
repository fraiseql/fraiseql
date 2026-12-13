//! Tests for the `request:query` host surface (#1329).
//!
//! The surface is a *type*, so the table in the module doc is checked against code
//! rather than maintained by hand: every op outside it is asserted to refuse, by
//! name, and the two that are inside are asserted to work.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable

use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
};

use fraiseql_core::security::{GuestQueryBridge, SecurityContext};

use super::*;
use crate::{HostContext, host::live::HostContextConfig};

/// A bridge that records the document it was asked for and answers a constant.
struct RecordingReader {
    seen: Mutex<Vec<(String, Option<serde_json::Value>)>>,
}

impl GuestQueryBridge for RecordingReader {
    fn query<'a>(
        &'a self,
        graphql: &'a str,
        variables: Option<&'a serde_json::Value>,
    ) -> Pin<Box<dyn Future<Output = fraiseql_error::Result<serde_json::Value>> + Send + 'a>> {
        self.seen.lock().unwrap().push((graphql.to_string(), variables.cloned()));
        Box::pin(async move { Ok(serde_json::json!({"data": {"ok": true}})) })
    }
}

fn principal() -> SecurityContext {
    SecurityContext::system_job("quote-preview", "req-1329", vec![], vec![], None)
}

fn host_with(
    reader: Option<Arc<dyn GuestQueryBridge>>,
    principal: Option<&SecurityContext>,
) -> RequestQueryHost {
    RequestQueryHost::new(
        request_query_payload("quotePreview", serde_json::json!({"sku": "ABC-1"})),
        reader,
        principal,
        HostContextConfig::default(),
    )
}

/// The payload a guest receives names the field and carries the arguments.
#[test]
fn the_payload_names_the_field_and_carries_the_arguments() {
    let payload = request_query_payload("quotePreview", serde_json::json!({"sku": "ABC-1"}));
    assert_eq!(payload.trigger_type, "request:query");
    assert_eq!(payload.entity, "quotePreview");
    assert_eq!(payload.event_kind, "request");
    assert_eq!(payload.data, serde_json::json!({"sku": "ABC-1"}));
}

/// The read reaches the bridge, and an empty variables object is not forwarded as
/// "variables were supplied".
#[tokio::test]
async fn the_read_reaches_the_bridge() {
    let reader = Arc::new(RecordingReader {
        seen: Mutex::new(Vec::new()),
    });
    let host = host_with(Some(Arc::clone(&reader) as Arc<dyn GuestQueryBridge>), None);

    host.query("{ rows { id } }", serde_json::Value::Null).await.unwrap();
    let seen = reader.seen.lock().unwrap().clone();
    assert_eq!(seen, vec![("{ rows { id } }".to_string(), None)]);
}

/// A host built with no bridge refuses the read loudly rather than answering from
/// nowhere.
#[tokio::test]
async fn a_host_with_no_bridge_refuses_the_read() {
    let host = host_with(None, None);
    let error = host.query("{ rows { id } }", serde_json::Value::Null).await.unwrap_err();
    assert!(error.to_string().contains("read bridge"), "got: {error}");
}

/// Every op outside the surface refuses, and the refusal names the op **and** the
/// trigger kind — a guest author reading a stack trace needs to know which surface
/// said no.
#[tokio::test]
async fn the_ops_outside_the_surface_refuse_by_name() {
    let host = host_with(None, None);

    for (op, error) in [
        ("sql_query", host.sql_query("SELECT 1", &[]).await.err()),
        ("storage_get", host.storage_get("b", "k", None).await.err()),
        ("storage_put", host.storage_put("b", "k", b"x", "text/plain", None).await.err()),
    ] {
        let error = error.unwrap_or_else(|| panic!("`{op}` must refuse"));
        let message = error.to_string();
        assert!(message.contains(op), "the refusal must name the op; got: {message}");
        assert!(message.contains("request:query"), "and the trigger kind asking; got: {message}");
    }
}

/// A `request:query` function reads a variable it declares that the operator grants, and
/// is refused one it does not declare, or one the operator does not grant, by name.
#[test]
fn a_variable_is_read_when_declared_and_granted() {
    let host = |declared: &[&str], granted: &[&str]| {
        RequestQueryHost::new(
            request_query_payload("quotePreview", serde_json::json!({})),
            None,
            None,
            HostContextConfig {
                declared_env_vars: declared.iter().map(ToString::to_string).collect(),
                allowed_env_vars: granted.iter().map(ToString::to_string).collect(),
                ..HostContextConfig::default()
            },
        )
    };
    // `PATH` is set in every process the suite runs in, so a read returns a value.
    let read = host(&["PATH"], &["PATH"]).env_var("PATH").unwrap();
    assert!(
        read.is_some_and(|path| !path.is_empty()),
        "a declared, granted variable is read"
    );

    let undeclared = host(&[], &["PATH"]).env_var("PATH").unwrap_err().to_string();
    assert!(
        undeclared.contains("`PATH`") && undeclared.contains("`env`"),
        "a granted variable the function does not declare is refused, naming `env`: {undeclared}"
    );
    let ungranted = host(&["PATH"], &[]).env_var("PATH").unwrap_err().to_string();
    assert!(
        ungranted.contains("`PATH`") && ungranted.contains("FRAISEQL_FUNCTIONS_ALLOWED_ENV_VARS"),
        "a declared variable the operator does not grant is refused, naming the grant: \
         {ungranted}"
    );
}

fn link(tenant: Option<&str>) -> crate::host::DownloadUrlRequest {
    crate::host::DownloadUrlRequest {
        bucket:          "reports".to_owned(),
        key:             "team-x/march.pdf".to_owned(),
        expires_in_secs: 120,
        tenant:          tenant.map(str::to_owned),
        filename:        Some("march.pdf".to_owned()),
    }
}

/// A download link reaches the store wired for the caller, and only a link does: the
/// store's other ops stay refused with it wired.
#[tokio::test]
async fn a_download_link_reaches_the_store_and_nothing_else_does() {
    let store = crate::host::live::storage::MockStorageBackend::new();
    store.store("reports", "team-x/march.pdf", b"bytes".to_vec());
    let host = host_with(None, Some(&principal())).with_storage(store.clone());

    let url = host.storage_download_url(&link(Some("acme"))).await.unwrap();
    let get = host.storage_get("reports", "team-x/march.pdf", None).await.unwrap_err();
    let put = host.storage_put("reports", "x", b"x", "text/plain", None).await.unwrap_err();

    assert_eq!(url, "https://store.test/reports/team-x/march.pdf?expires=120");
    assert_eq!(*store.tenants.lock().unwrap(), vec![Some("acme".to_owned())]);
    for (op, error) in [("storage_get", get), ("storage_put", put)] {
        assert!(
            matches!(&error, FraiseQLError::Authorization { action: Some(a), .. } if a == op),
            "{op}: {error:?}"
        );
    }
}

/// With no store wired, a link is refused rather than answered from nowhere.
#[tokio::test]
async fn a_download_link_without_a_store_is_refused() {
    let host = host_with(None, Some(&principal()));

    let error = host.storage_download_url(&link(None)).await.unwrap_err();

    assert!(error.to_string().contains("no storage configured"), "{error}");
}

/// `auth_context` answers the caller's identity, and refuses for an anonymous
/// request rather than fabricating one (#803).
#[test]
fn auth_context_answers_the_caller_and_refuses_when_anonymous() {
    let principal = principal();
    let host = host_with(None, Some(&principal));
    let context = host.auth_context().unwrap();
    assert!(context.is_object(), "got: {context}");

    let anonymous = host_with(None, None);
    let error = anonymous.auth_context().unwrap_err().to_string();
    assert!(
        error.contains("anonymously"),
        "an anonymous request has no identity to read; got: {error}"
    );
}

/// An outbound call to a host outside the allowlist is refused by the shared SSRF
/// guard — the same code the live host runs.
///
/// Asserted through the host rather than through `outbound_http::perform` directly,
/// because what this test is for is that the surface *reaches* the guard: a
/// `http_request` wired to a bare `reqwest` client would pass a direct test of the
/// validator and still make the call.
#[tokio::test]
async fn an_outbound_call_outside_the_allowlist_is_refused() {
    let host = RequestQueryHost::new(
        request_query_payload("quotePreview", serde_json::Value::Null),
        None,
        None,
        HostContextConfig {
            allowed_domains: vec!["api.example.com".to_string()],
            ..HostContextConfig::default()
        },
    );

    let error = host
        .http_request("GET", "http://169.254.169.254/latest/meta-data/", &[], None)
        .await
        .expect_err("the link-local metadata address must be refused");
    let message = error.to_string();
    assert!(
        !message.contains("request:query"),
        "this is the SSRF guard's refusal, not an off-surface one: {message}"
    );
}

/// `interpret_query_answer` maps "the guest returned nothing" to `null`, which the
/// engine then renders or refuses according to the field's nullability.
#[test]
fn a_guest_that_returns_nothing_answers_null() {
    assert_eq!(interpret_query_answer(None), serde_json::Value::Null);
    assert_eq!(
        interpret_query_answer(Some(serde_json::json!({"id": "q-1"}))),
        serde_json::json!({"id": "q-1"})
    );
}

/// A function that declares its operations reaches the bridge with those only: any
/// other root field gets the unknown-field answer and never reaches the bridge.
#[tokio::test]
async fn an_undeclared_operation_never_reaches_the_bridge() {
    let reader = Arc::new(RecordingReader {
        seen: Mutex::new(Vec::new()),
    });
    let host = host_with(Some(Arc::clone(&reader) as Arc<dyn GuestQueryBridge>), None)
        .with_declared_operations(crate::host::declared_operations::DeclaredOperations::new(
            "quote_preview",
            Some(vec!["rows".to_string()]),
        ));

    let refused = host.query("{ hidden { id } }", serde_json::Value::Null).await.unwrap_err();
    assert!(
        matches!(&refused, FraiseQLError::Validation { message, path: None }
            if message == "Query 'hidden' not found in schema"),
        "{refused:?}"
    );
    host.query("{ rows { id } }", serde_json::Value::Null).await.unwrap();
    let seen: Vec<String> = reader.seen.lock().unwrap().iter().map(|(d, _)| d.clone()).collect();
    assert_eq!(seen, vec!["{ rows { id } }".to_string()]);
}
