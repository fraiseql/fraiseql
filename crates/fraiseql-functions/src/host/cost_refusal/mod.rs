//! A guest's query refused by a cost budget, carried out of the run as that refusal.
//!
//! The host refuses a query against a spent per-minute window with
//! `CostExceeded { retry_after_secs: Some(wait) }`, which can succeed once the window
//! resets, and a query over a per-request ceiling with `CostExceeded { retry_after_secs:
//! None }`, which cannot. The guest sees either as an error. When the run fails with it,
//! the run fails as that refusal: a window's with its wait, so durable dispatch can retry
//! it after the wait, and a ceiling's with none, so it stays permanent and is answered as
//! the client error it is.
//!
//! Which failure is a refusal is decided by what the host recorded, never by the guest's
//! text. [`Refusals::host`] wraps a run's host so that every cost refusal its queries
//! return is recorded, and [`Refusals::of`] names a failure a refusal only when it carries
//! the text the host wrote for one of them. So a guest that writes that text with no
//! refusal made, or that drops a refusal and fails on its own, fails as it otherwise
//! would; a guest that tags its failure permanent stays permanent; and the wait is the
//! recorded one, clamped to the window, whatever the guest's text says.

use std::sync::{Arc, Mutex, PoisonError};

use fraiseql_error::{FraiseQLError, Result};

use super::{
    HttpResponse,
    dyn_context::{BoxFuture, DynHostContext},
};

/// The longest wait a window refusal can name: the window is a minute.
pub const MAX_WINDOW_WAIT_SECS: u64 = 60;

/// Whether `error` is a cost budget's refusal: a spent window's or a per-request
/// ceiling's. The run names a failure as one from what [`Refusals`] recorded.
pub const fn is_cost_refusal(error: &FraiseQLError) -> bool {
    matches!(error, FraiseQLError::CostExceeded { .. })
}

/// One cost refusal a run's query was answered with.
struct Refusal {
    /// The error's text, as the guest received it.
    text:    String,
    message: String,
    cost:    u64,
    limit:   u64,
    /// A window's wait, clamped to [`MAX_WINDOW_WAIT_SECS`]; `None` for a ceiling.
    wait:    Option<u64>,
}

/// The cost refusals one run's queries were answered with.
#[derive(Clone, Default)]
pub struct Refusals(Arc<Mutex<Vec<Refusal>>>);

impl Refusals {
    /// `inner`, recording the cost refusals its queries return.
    pub fn host(&self, inner: Arc<dyn DynHostContext>) -> Arc<dyn DynHostContext> {
        Arc::new(RecordingHost {
            inner,
            refusals: self.clone(),
        })
    }

    fn record(&self, error: &FraiseQLError) {
        if let FraiseQLError::CostExceeded {
            message,
            cost,
            limit,
            retry_after_secs,
        } = error
        {
            self.0.lock().unwrap_or_else(PoisonError::into_inner).push(Refusal {
                text:    error.to_string(),
                message: message.clone(),
                cost:    *cost,
                limit:   *limit,
                wait:    retry_after_secs.map(|wait| wait.min(MAX_WINDOW_WAIT_SECS)),
            });
        }
    }

    /// The refusal a run that failed with `failure` failed as: one this run's host
    /// recorded, whose text `failure` carries. `None` when it carries none, or when the
    /// guest tagged it permanent.
    pub fn of(&self, failure: &str) -> Option<FraiseQLError> {
        if failure.contains(crate::types::PERMANENT_ERROR_MARKER) {
            return None;
        }
        let refusals = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        refusals.iter().find(|refusal| failure.contains(&refusal.text)).map(|refusal| {
            FraiseQLError::CostExceeded {
                message:          refusal.message.clone(),
                cost:             refusal.cost,
                limit:            refusal.limit,
                retry_after_secs: refusal.wait,
            }
        })
    }
}

/// A run's host, recording the cost refusals its queries return.
struct RecordingHost {
    inner:    Arc<dyn DynHostContext>,
    refusals: Refusals,
}

impl DynHostContext for RecordingHost {
    fn query(
        &self,
        graphql: &str,
        variables: serde_json::Value,
    ) -> BoxFuture<'_, Result<serde_json::Value>> {
        let graphql = graphql.to_string();
        Box::pin(async move {
            let answer = self.inner.query(&graphql, variables).await;
            if let Err(error) = &answer {
                self.refusals.record(error);
            }
            answer
        })
    }

    fn sql_query(
        &self,
        sql: &str,
        params: &[serde_json::Value],
    ) -> BoxFuture<'_, Result<Vec<serde_json::Value>>> {
        self.inner.sql_query(sql, params)
    }

    fn http_request(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: Option<&[u8]>,
    ) -> BoxFuture<'_, Result<HttpResponse>> {
        self.inner.http_request(method, url, headers, body)
    }

    fn storage_get(
        &self,
        bucket: &str,
        key: &str,
        tenant: Option<&str>,
    ) -> BoxFuture<'_, Result<Vec<u8>>> {
        self.inner.storage_get(bucket, key, tenant)
    }

    fn storage_put(
        &self,
        bucket: &str,
        key: &str,
        body: &[u8],
        content_type: &str,
        tenant: Option<&str>,
    ) -> BoxFuture<'_, Result<()>> {
        self.inner.storage_put(bucket, key, body, content_type, tenant)
    }

    fn send_email<'a>(
        &'a self,
        request: &'a crate::outbound::SendEmailRequest,
    ) -> BoxFuture<'a, Result<crate::outbound::SendEmailResponse>> {
        self.inner.send_email(request)
    }

    fn storage_download_url<'a>(
        &'a self,
        request: &'a crate::host::DownloadUrlRequest,
    ) -> BoxFuture<'a, Result<String>> {
        self.inner.storage_download_url(request)
    }

    fn auth_context(&self) -> Result<serde_json::Value> {
        self.inner.auth_context()
    }

    fn env_var(&self, name: &str) -> Result<Option<String>> {
        self.inner.env_var(name)
    }

    fn event_payload(&self) -> &crate::types::EventPayload {
        self.inner.event_payload()
    }

    fn log(&self, level: crate::types::LogLevel, message: &str) {
        self.inner.log(level, message);
    }

    fn idempotency_token(&self) -> Option<String> {
        self.inner.idempotency_token()
    }

    fn cursor(&self) -> BoxFuture<'_, Result<Option<serde_json::Value>>> {
        self.inner.cursor()
    }

    fn advance_cursor(&self, value: serde_json::Value) -> BoxFuture<'_, Result<()>> {
        self.inner.advance_cursor(value)
    }
}
