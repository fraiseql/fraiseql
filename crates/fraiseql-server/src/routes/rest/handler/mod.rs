//! REST request handler — direct execution without GraphQL parsing.
//!
//! Receives HTTP requests, resolves routes from [`RestRouteTable`], extracts
//! parameters via `RestParamExtractor`, builds a `QueryMatch` or mutation
//! call, and executes directly via the [`Executor`] APIs.

pub mod coercion;
pub mod headers;
pub mod mutation;
pub mod prefer;
pub mod query;
mod relay_page;
pub mod response;
pub mod routing;
pub mod search;

#[cfg(test)]
mod enum_values_tests;
#[cfg(test)]
mod search_relevance_tests;
#[cfg(test)]
mod tests;

// Re-export public types from submodules for external use
use std::sync::Arc;

use fraiseql_core::{
    runtime::Executor,
    schema::{CompiledSchema, RestConfig},
};
// Re-export header utilities for cross-module callers (streaming/, bulk/)
pub(crate) use headers::{set_preference_applied, set_request_id};
pub use prefer::{CountPreference, HandlingPreference, PreferHeader};
pub use query::refuse_unstreamable_request;
pub use response::{RestError, RestResponse};
pub use routing::{ResolvedGetQuery, ResolvedRoute};

use super::{idempotency::IdempotencyStore, resource::RestRouteTable};

// ---------------------------------------------------------------------------
// REST Handler
// ---------------------------------------------------------------------------

/// REST request handler — translates HTTP requests to direct executor calls.
///
/// This handler does NOT construct GraphQL strings. It builds typed
/// `QueryMatch` or mutation calls and executes them directly.
pub struct RestHandler<'a> {
    pub(super) executor:          &'a Arc<Executor>,
    pub(super) schema:            &'a CompiledSchema,
    pub(super) config:            &'a RestConfig,
    pub(super) route_table:       &'a RestRouteTable,
    pub(super) idempotency_store: Option<&'a Arc<dyn IdempotencyStore>>,
    pub(super) tenant:            Option<&'a str>,
    /// Charged with the cost the engine scores for each read, beside `per_request_max`.
    pub(super) cost_meter:        Option<Arc<dyn fraiseql_core::security::CostMeter>>,
    /// The headers the deployment reads an API key or a service-account secret from, which
    /// make a read's response private and are named in its `Vary`. The service-account
    /// header from [`Self::new`] on, so a handler that is never told the deployment's
    /// headers still reads `x-api-key` as a credential.
    pub(super) secret_headers:    std::borrow::Cow<'a, [axum::http::HeaderName]>,
}

/// The secret headers of a handler that is told none: the service-account header.
static SERVICE_ACCOUNT_ONLY: [axum::http::HeaderName; 1] =
    [crate::service_account::SERVICE_ACCOUNT_HEADER];

impl<'a> RestHandler<'a> {
    /// Create a new REST handler.
    #[must_use]
    pub fn new(
        executor: &'a Arc<Executor>,
        schema: &'a CompiledSchema,
        config: &'a RestConfig,
        route_table: &'a RestRouteTable,
    ) -> Self {
        Self {
            executor,
            schema,
            config,
            route_table,
            idempotency_store: None,
            tenant: None,
            cost_meter: None,
            secret_headers: std::borrow::Cow::Borrowed(&SERVICE_ACCOUNT_ONLY),
        }
    }

    /// Read a credential from `secret_headers` as well as `Authorization` and `Cookie` when
    /// deciding whether a read's response may be stored in a shared cache: the deployment's
    /// [`secret_headers`](crate::admission::credential::secret_headers), which hold the
    /// service-account header.
    #[must_use]
    pub fn with_secret_headers(mut self, secret_headers: Vec<axum::http::HeaderName>) -> Self {
        self.secret_headers = std::borrow::Cow::Owned(secret_headers);
        self
    }

    /// [`Self::with_secret_headers`], borrowing the set the router holds rather than copying
    /// it per request.
    #[must_use]
    pub(crate) fn with_secret_headers_of(
        mut self,
        secret_headers: &'a [axum::http::HeaderName],
    ) -> Self {
        self.secret_headers = std::borrow::Cow::Borrowed(secret_headers);
        self
    }

    /// Lend `meter` with the request budget, so the tenant's cost budgets are charged what
    /// the engine scores for the request's reads.
    #[must_use]
    pub fn with_cost_meter(
        mut self,
        meter: Option<Arc<dyn fraiseql_core::security::CostMeter>>,
    ) -> Self {
        self.cost_meter = meter;
        self
    }

    /// The request's budget: the compiled per-request ceilings, charged before the tenant's
    /// meter when the request lends one. Every charge a REST request makes goes to it.
    pub(in crate::routes::rest) fn request_budget(&self) -> fraiseql_core::security::RequestBudget {
        self.executor.request_budget().with_meter(self.cost_meter.clone())
    }

    /// The handler a bulk write runs on, charging this request's budget.
    pub(super) fn bulk_handler(&self) -> super::bulk::BulkHandler<'a> {
        super::bulk::BulkHandler::new(self.executor, self.schema, self.config, self.route_table)
            .with_cost_meter(self.cost_meter.clone())
    }

    /// Access the underlying executor.
    #[must_use]
    pub const fn executor(&self) -> &Arc<Executor> {
        self.executor
    }

    /// Access the REST configuration.
    #[must_use]
    pub const fn config(&self) -> &RestConfig {
        self.config
    }
}
