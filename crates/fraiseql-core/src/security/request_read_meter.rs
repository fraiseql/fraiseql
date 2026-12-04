//! The meter reads made on a request's behalf are charged to.
//!
//! A `before:mutation` hook adjudicating a write, and a function answering a
//! function-backed query, read through the engine's read bridge
//! ([`GuestQueryBridge`](super::GuestQueryBridge)) on behalf of the request that ran them,
//! so each read is charged to that request's cost budgets as its own reads are. The
//! transport that admitted the request holds its meter; the bridge is built deep in the
//! engine, from the write's or the field's own context. So the transport scopes the meter
//! around the work it hands the engine ([`with_request_read_meter`]), and the engine takes
//! it from the scope when it builds the bridge, on the request's task, before the guest
//! runs anywhere else.
//!
//! A transport's scope is explicit either way: [`RequestReadMeter::Metered`] when the
//! request's tenant has cost budgets, [`RequestReadMeter::Unmetered`] when it has none. A
//! read made outside any scope, as an embedder calling the executor directly makes, is
//! unmetered; the first such read in a process logs a warning, as that is also what a
//! transport that did not scope looks like.

use std::{
    future::Future,
    sync::{Arc, Once},
};

use super::CostMeter;

/// What a request's hooks' and functions' reads are charged to, for the work a transport
/// scopes.
#[derive(Debug, Clone)]
pub enum RequestReadMeter {
    /// The request's meter: each read is charged its estimated cost.
    Metered(Arc<dyn CostMeter>),
    /// The request has no cost budget to charge.
    Unmetered,
}

impl RequestReadMeter {
    /// `Metered` with `meter`, or `Unmetered` when there is none.
    #[must_use]
    pub fn from_meter(meter: Option<Arc<dyn CostMeter>>) -> Self {
        meter.map_or(Self::Unmetered, Self::Metered)
    }
}

tokio::task_local! {
    static REQUEST_READ_METER: RequestReadMeter;
}

/// Run `future` as the work of a request whose hooks' and functions' reads are charged to
/// `meter`.
pub async fn with_request_read_meter<F: Future>(meter: RequestReadMeter, future: F) -> F::Output {
    REQUEST_READ_METER.scope(meter, future).await
}

/// The scope a request's reads would be charged in, here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestReadScope {
    /// Inside a scope with a meter.
    Metered,
    /// Inside a scope with no meter.
    Unmetered,
    /// Outside any scope.
    Absent,
}

/// The scope a request's reads would be charged in, here: for a test asserting that a
/// transport scoped the work it hands the engine.
#[cfg(any(test, feature = "test-utils"))]
#[must_use]
pub fn request_read_scope() -> RequestReadScope {
    match REQUEST_READ_METER.try_with(|meter| matches!(meter, RequestReadMeter::Metered(_))) {
        Ok(true) => RequestReadScope::Metered,
        Ok(false) => RequestReadScope::Unmetered,
        Err(_) => RequestReadScope::Absent,
    }
}

/// The meter a request's reads are charged to here: the scope's, or `None` when it has
/// none or there is no scope, which warns once per process.
pub(crate) fn scoped_request_read_meter() -> Option<Arc<dyn CostMeter>> {
    static UNSCOPED: Once = Once::new();
    match REQUEST_READ_METER.try_with(Clone::clone) {
        Ok(RequestReadMeter::Metered(meter)) => Some(meter),
        Ok(RequestReadMeter::Unmetered) => None,
        Err(_) => {
            UNSCOPED.call_once(|| {
                tracing::warn!(
                    "reads made on a request's behalf (a before:mutation hook's, a \
                     function-backed query's) ran outside a request-read meter scope and were \
                     charged to no cost budget; a transport serving tenants with cost budgets \
                     scopes its requests with `with_request_read_meter`"
                );
            });
            None
        },
    }
}

#[cfg(test)]
#[path = "request_read_meter_tests.rs"]
mod tests;
