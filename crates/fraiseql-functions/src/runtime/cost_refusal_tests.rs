//! A guest's query refused by a cost budget fails the run as that refusal, on both
//! runtimes: a spent window's with its wait, a per-request ceiling's with none, which
//! keeps it permanent; and a guest cannot claim a refusal the host did not make.
//!
//! The wait comes from what the host recorded, never from the guest's text, and is
//! clamped to the minute window.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code

use std::sync::Arc;

use fraiseql_error::FraiseQLError;

use crate::{
    EventPayload, FunctionModule, HostContext, ResourceLimits,
    host::{HttpResponse, dyn_context::DynHostContext},
};

/// What a spent window answers: the message the tenant registry writes, and its wait.
fn window_refusal(wait: u64) -> FraiseQLError {
    FraiseQLError::CostExceeded {
        message:          format!(
            "Tenant 't1' per-minute cost budget of 10 is exhausted; retry in {wait}s"
        ),
        cost:             4,
        limit:            10,
        retry_after_secs: Some(wait),
    }
}

/// What a per-request ceiling answers: no wait, as asking again cannot work.
fn ceiling_refusal() -> FraiseQLError {
    FraiseQLError::CostExceeded {
        message:          "the operation's cost of 40 exceeds per_request_max 10".to_string(),
        cost:             40,
        limit:            10,
        retry_after_secs: None,
    }
}

/// The text a guest would have to write itself: what the host writes for a seven-second wait.
fn fabricated_text() -> String {
    window_refusal(7).to_string()
}

/// The text a guest would have to write itself to claim a ceiling's refusal.
fn fabricated_ceiling_text() -> String {
    ceiling_refusal().to_string()
}

/// Whether `error` is the ceiling's refusal, as the host made it.
fn is_ceiling_refusal(error: &FraiseQLError) -> bool {
    matches!(
        error,
        FraiseQLError::CostExceeded { message, cost: 40, limit: 10, retry_after_secs: None }
            if *message == "the operation's cost of 40 exceeds per_request_max 10"
    )
}

/// A host whose every query is refused with `refusal`, or answered when it is `None`.
struct RefusingHost {
    event:   EventPayload,
    refusal: Option<fn() -> FraiseQLError>,
}

fn event(data: serde_json::Value) -> EventPayload {
    EventPayload {
        trigger_type: "after:mutation:createOrder".to_string(),
        entity: "Order".to_string(),
        event_kind: "created".to_string(),
        data,
        timestamp: fraiseql_time::Timestamp::now(),
    }
}

fn host(
    data: serde_json::Value,
    refusal: Option<fn() -> FraiseQLError>,
) -> Arc<dyn DynHostContext> {
    Arc::new(RefusingHost {
        event: event(data),
        refusal,
    })
}

// Reason: `HostContext` is async because the live implementation performs I/O; this
// one answers from memory and still has to present the awaited signature.
#[allow(unknown_lints, clippy::unused_async_trait_impl)]
impl HostContext for RefusingHost {
    async fn query(
        &self,
        _graphql: &str,
        _variables: serde_json::Value,
    ) -> fraiseql_error::Result<serde_json::Value> {
        match self.refusal {
            Some(refusal) => Err(refusal()),
            None => Ok(serde_json::json!({ "data": { "users": [] } })),
        }
    }

    async fn sql_query(
        &self,
        _sql: &str,
        _params: &[serde_json::Value],
    ) -> fraiseql_error::Result<Vec<serde_json::Value>> {
        Ok(vec![])
    }

    async fn http_request(
        &self,
        _method: &str,
        _url: &str,
        _headers: &[(String, String)],
        _body: Option<&[u8]>,
    ) -> fraiseql_error::Result<HttpResponse> {
        Err(FraiseQLError::validation("no network here"))
    }

    async fn storage_get(
        &self,
        _bucket: &str,
        _key: &str,
        _tenant: Option<&str>,
    ) -> fraiseql_error::Result<Vec<u8>> {
        Ok(vec![])
    }

    async fn storage_put(
        &self,
        _bucket: &str,
        _key: &str,
        _body: &[u8],
        _content_type: &str,
        _tenant: Option<&str>,
    ) -> fraiseql_error::Result<()> {
        Ok(())
    }

    async fn send_email(
        &self,
        _request: &crate::outbound::SendEmailRequest,
    ) -> fraiseql_error::Result<crate::outbound::SendEmailResponse> {
        Err(FraiseQLError::validation("no mail here"))
    }

    fn auth_context(&self) -> fraiseql_error::Result<serde_json::Value> {
        Ok(serde_json::json!({}))
    }

    fn env_var(&self, _name: &str) -> fraiseql_error::Result<Option<String>> {
        Ok(None)
    }

    fn event_payload(&self) -> &EventPayload {
        &self.event
    }

    fn log(&self, _level: crate::LogLevel, _message: &str) {}
}

/// The wait a run's failure names, when it failed as a window refusal.
const fn window_wait(error: &FraiseQLError) -> Option<u64> {
    match error {
        FraiseQLError::CostExceeded {
            retry_after_secs, ..
        } => *retry_after_secs,
        _ => None,
    }
}

#[cfg(feature = "runtime-deno")]
mod deno {
    use super::*;
    use crate::{
        RuntimeType,
        runtime::deno::{DenoConfig, DenoRuntime},
    };

    async fn run(source: &str, host: Arc<dyn DynHostContext>) -> fraiseql_error::Result<()> {
        let module = FunctionModule::from_source(
            "refused".to_string(),
            source.to_string(),
            RuntimeType::Deno,
        );
        let event = host.event_payload().clone();
        DenoRuntime::new(&DenoConfig::default())
            .unwrap()
            .invoke_with_context(&module, event, host, ResourceLimits::default())
            .await
            .map(drop)
    }

    /// A guest that lets its query's error propagate.
    const PROPAGATE: &str = r"
export default async () => {
    await Deno.core.ops.fraiseql_query('{ users { id } }', '{}');
    return {};
};
";

    /// R1: a window refusal the guest propagates fails the run as that refusal, naming
    /// the window's wait, so durable dispatch can retry it.
    #[tokio::test]
    async fn a_propagated_window_refusal_fails_the_run_with_its_wait() {
        let error = run(PROPAGATE, host(serde_json::json!({}), Some(|| window_refusal(7))))
            .await
            .unwrap_err();
        assert_eq!(window_wait(&error), Some(7), "{error:?}");
        assert_eq!(error.status_code(), 429, "{error:?}");
    }

    /// R3: a per-request ceiling refusal the guest propagates fails the run as that
    /// refusal, with no wait: it stays permanent, as asking again cannot work.
    #[tokio::test]
    async fn a_propagated_ceiling_refusal_fails_the_run_as_itself() {
        let error = run(PROPAGATE, host(serde_json::json!({}), Some(ceiling_refusal)))
            .await
            .unwrap_err();
        assert!(is_ceiling_refusal(&error), "{error:?}");
        assert_eq!(error.status_code(), 400, "{error:?}");
    }

    /// R4: a wait past the minute window is clamped to it.
    #[tokio::test]
    async fn a_window_wait_is_clamped_to_the_minute() {
        let error = run(PROPAGATE, host(serde_json::json!({}), Some(|| window_refusal(900))))
            .await
            .unwrap_err();
        assert_eq!(window_wait(&error), Some(60), "{error:?}");
    }

    /// R9: a guest that throws the refusal's text, with no refusal made, is not a window
    /// refusal: it cannot choose a wait, and its error is classified as any other.
    #[tokio::test]
    async fn a_fabricated_refusal_is_not_a_window_refusal() {
        let source = format!(
            "export default async () => {{ throw new Error({}); }};",
            serde_json::to_string(&fabricated_text()).unwrap()
        );
        let error = run(&source, host(serde_json::json!({}), None)).await.unwrap_err();
        assert_eq!(window_wait(&error), None, "{error:?}");
        assert_eq!(error.status_code(), 501, "classified as any untagged throw: {error:?}");
    }

    /// R9: a guest that throws a ceiling refusal's text, with no refusal made, is not
    /// that refusal.
    #[tokio::test]
    async fn a_fabricated_ceiling_refusal_is_not_a_cost_refusal() {
        let source = format!(
            "export default async () => {{ throw new Error({}); }};",
            serde_json::to_string(&fabricated_ceiling_text()).unwrap()
        );
        let error = run(&source, host(serde_json::json!({}), None)).await.unwrap_err();
        assert!(!matches!(error, FraiseQLError::CostExceeded { .. }), "{error:?}");
        assert_eq!(error.status_code(), 501, "classified as any untagged throw: {error:?}");
    }

    /// R9: a guest that tags its throw permanent stays permanent, though a real refusal
    /// was made and the throw carries its text.
    #[tokio::test]
    async fn a_permanent_tag_outranks_a_refusal() {
        let source = r"
export default async () => {
    try {
        await Deno.core.ops.fraiseql_query('{ users { id } }', '{}');
    } catch (e) {
        throw Object.assign(new Error(String(e)), { fraiseqlPermanent: true });
    }
    return {};
};
";
        let error = run(source, host(serde_json::json!({}), Some(|| window_refusal(7))))
            .await
            .unwrap_err();
        assert_eq!(window_wait(&error), None, "{error:?}");
        assert_eq!(error.status_code(), 400, "{error:?}");
    }

    /// R9 for a ceiling: a guest's permanent tag outranks the ceiling's refusal too.
    #[tokio::test]
    async fn a_permanent_tag_outranks_a_ceiling_refusal() {
        let source = r"
export default async () => {
    try {
        await Deno.core.ops.fraiseql_query('{ users { id } }', '{}');
    } catch (e) {
        throw Object.assign(new Error(String(e)), { fraiseqlPermanent: true });
    }
    return {};
};
";
        let error = run(source, host(serde_json::json!({}), Some(ceiling_refusal)))
            .await
            .unwrap_err();
        assert!(!matches!(error, FraiseQLError::CostExceeded { .. }), "{error:?}");
        assert_eq!(error.status_code(), 400, "{error:?}");
    }

    /// A guest that swallows the refusal and fails on its own is classified by its own
    /// error, not the refusal's.
    #[tokio::test]
    async fn a_swallowed_refusal_does_not_name_the_failure() {
        let source = r"
export default async () => {
    try { await Deno.core.ops.fraiseql_query('{ users { id } }', '{}'); } catch (_) {}
    throw new Error('the guest failed on its own');
};
";
        let error = run(source, host(serde_json::json!({}), Some(|| window_refusal(7))))
            .await
            .unwrap_err();
        assert_eq!(window_wait(&error), None, "{error:?}");
        assert_eq!(error.status_code(), 501, "{error:?}");
    }
}

#[cfg(feature = "runtime-wasm")]
mod wasm {
    use super::*;
    use crate::runtime::wasm::{WasmConfig, WasmRuntime};

    async fn run(
        data: serde_json::Value,
        refusal: Option<fn() -> FraiseQLError>,
    ) -> fraiseql_error::Result<()> {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/functions/guest-query-error.wasm");
        let module = FunctionModule::from_bytecode(
            "refused".to_string(),
            bytes::Bytes::from(std::fs::read(&path).unwrap()),
        );
        let host = host(data, refusal);
        let event = host.event_payload().clone();
        WasmRuntime::new(&WasmConfig::default())
            .unwrap()
            .invoke_with_context(&module, event, host, ResourceLimits::default())
            .await
            .map(drop)
    }

    /// R2: as R1, on the WASM runtime.
    #[tokio::test]
    async fn a_propagated_window_refusal_fails_the_run_with_its_wait() {
        let error = run(serde_json::json!({ "mode": "propagate" }), Some(|| window_refusal(7)))
            .await
            .unwrap_err();
        assert_eq!(window_wait(&error), Some(7), "{error:?}");
        assert_eq!(error.status_code(), 429, "{error:?}");
    }

    /// R3 on WASM: a per-request ceiling refusal fails the run as itself, permanent.
    #[tokio::test]
    async fn a_propagated_ceiling_refusal_fails_the_run_as_itself() {
        let error = run(serde_json::json!({ "mode": "propagate" }), Some(ceiling_refusal))
            .await
            .unwrap_err();
        assert!(is_ceiling_refusal(&error), "{error:?}");
        assert_eq!(error.status_code(), 400, "{error:?}");
    }

    /// R9 on WASM: a guest that returns a ceiling refusal's text, with no refusal made,
    /// is not that refusal.
    #[tokio::test]
    async fn a_fabricated_ceiling_refusal_is_not_a_cost_refusal() {
        let data = serde_json::json!({ "mode": "fabricate", "text": fabricated_ceiling_text() });
        let error = run(data, None).await.unwrap_err();
        assert!(!matches!(error, FraiseQLError::CostExceeded { .. }), "{error:?}");
        assert_eq!(error.status_code(), 501, "classified as any untagged error: {error:?}");
    }

    /// R4 on WASM: a wait past the minute window is clamped to it.
    #[tokio::test]
    async fn a_window_wait_is_clamped_to_the_minute() {
        let error = run(serde_json::json!({ "mode": "propagate" }), Some(|| window_refusal(900)))
            .await
            .unwrap_err();
        assert_eq!(window_wait(&error), Some(60), "{error:?}");
    }

    /// R9 on WASM: a guest that returns the refusal's text, with no refusal made, is not
    /// a window refusal.
    #[tokio::test]
    async fn a_fabricated_refusal_is_not_a_window_refusal() {
        let data = serde_json::json!({ "mode": "fabricate", "text": fabricated_text() });
        let error = run(data, None).await.unwrap_err();
        assert_eq!(window_wait(&error), None, "{error:?}");
        assert_eq!(error.status_code(), 501, "classified as any untagged error: {error:?}");
    }

    /// On WASM, a guest that drops the refusal and fails on its own is classified by its
    /// own error.
    #[tokio::test]
    async fn a_swallowed_refusal_does_not_name_the_failure() {
        let error = run(serde_json::json!({ "mode": "swallow" }), Some(|| window_refusal(7)))
            .await
            .unwrap_err();
        assert_eq!(window_wait(&error), None, "{error:?}");
        assert_eq!(error.status_code(), 501, "{error:?}");
    }
}
