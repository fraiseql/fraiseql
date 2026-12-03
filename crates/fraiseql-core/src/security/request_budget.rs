//! The allowances one **request** holds, lent to every read it issues.
//!
//! A ceiling written as a per-request bound and enforced per read is not the control
//! the operator declared. `[validation] max_response_bytes` was that until `a09bc0dae`:
//! the REST `?select=` representation answers one request with the parent read plus one
//! sub-read per parent row per level, each read built a budget of its own, and the
//! ceiling therefore bounded every read and bounded their sum never.
//!
//! `[security.cost_budget] per_request_max` is the same control with the same defect —
//! its name says *per request* and `resolve_root_read` scores each read alone. This
//! module holds the running total that fixes it ([`CostBudget`]) and the object a
//! transport builds once per request and lends to each of its reads
//! ([`RequestBudget`]).
//!
//! # Why the two allowances travel as one object
//!
//! Because the read chokepoint already takes one of them, and a second
//! `Option<&_>` beside it would be positional. `RowReadPlan` records the same
//! preference one file over — "a named field is harder to pass in the wrong position
//! than the fourth element of a tuple" — and the composed `LATERAL` statement has more
//! per-request state to come. A third allowance is a field here, not a fifth argument
//! there.
//!
//! The members stay `Option`, because "the operator declared no ceiling" is a shape
//! the code has to handle either way, and it is not the same as a ceiling of zero.
//!
//! # Why a cost aggregate is accumulated rather than scored
//!
//! A GraphQL document is scored whole, nesting included (`estimate_query_cost`),
//! because the document *states* its shape before anything runs. A `?select=` does
//! not: how many sub-reads it issues is one per parent row per level, and the parent
//! rows are not back yet. There is no point at which the request's total cost could be
//! computed in advance.
//!
//! So it is accumulated — charged by each read as that read resolves. The property the
//! gate exists for survives: the charge happens in `resolve_root_read`, *before* the
//! statement is sent, so the read that crosses the ceiling is refused without reaching
//! the database. What changes is only which reads count against it.
//!
//! This is also a control the composed statement keeps. Under `LATERAL` the embedded
//! levels arrive in **one** read, and a running total charged once still bounds the
//! same work under the same ceiling. The arithmetic for scoring a nested projection is
//! the composition's to supply; the budget that score charges is this one, unchanged.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use super::response_budget::ResponseBudget;
use crate::error::{FraiseQLError, Result};

/// A running total of estimated operation cost, against
/// `[security.cost_budget] per_request_max`.
///
/// Charged before each read runs, by whoever resolves it. **Whoever holds one decides
/// what the ceiling bounds**, the same rule [`ResponseBudget`] states:
///
/// * a read that *is* the whole request resolves one of its own, so the ceiling bounds that read —
///   which is every direct read that is not part of a fan-out, and is the behaviour this type
///   preserves rather than changes;
/// * a request whose transport issues **several** reads on its behalf lends one budget to all of
///   them, so the ceiling bounds the request, which is what `per_request_max` has always said it
///   does.
///
/// `used` is atomic and [`charge`](Self::charge) takes `&self` for that second case, so
/// sharing a budget is holding it by reference rather than a second type with a second
/// copy of the rule.
///
/// Deliberately **not** `Clone`, for the reason [`ResponseBudget`] is not: a clone is an
/// unshared copy with its own zeroed total, which is exactly the defect above, and it
/// would compile in silence.
#[derive(Debug)]
pub struct CostBudget {
    limit: u64,
    used:  AtomicU64,
}

impl CostBudget {
    /// A budget for a declared ceiling, or `None` when the operator declared none.
    ///
    /// `Option` rather than an unbounded budget keeps "no ceiling configured" a shape
    /// the caller has to handle, instead of a `u64::MAX` that behaves like one until it
    /// overflows.
    #[must_use]
    pub const fn new(limit: Option<u64>) -> Option<Self> {
        match limit {
            Some(limit) => Some(Self {
                limit,
                used: AtomicU64::new(0),
            }),
            None => None,
        }
    }

    /// Cost charged so far.
    #[must_use]
    pub fn used(&self) -> u64 {
        self.used.load(Ordering::Relaxed)
    }

    /// The ceiling this budget enforces.
    #[must_use]
    pub const fn limit(&self) -> u64 {
        self.limit
    }

    /// Add `cost` to the running total, refusing once it crosses the ceiling.
    ///
    /// The total is updated before the comparison, so the `cost` reported in the error
    /// is the figure that crossed the line rather than the last one under it.
    ///
    /// `retry_after_secs` is `None`: a per-request ceiling is permanent for the request
    /// as issued, which is what makes it a `400` rather than the `429` a spent rolling
    /// window earns.
    ///
    /// # Errors
    ///
    /// [`FraiseQLError::CostExceeded`] once the accumulated total exceeds the ceiling.
    pub fn charge(&self, cost: u64) -> Result<()> {
        // `fetch_add` returns the previous total, so the figure compared — and reported —
        // is the one this charge produced. `Relaxed` is the whole ordering requirement:
        // the reads sharing a budget are sequential, so there is never contention, and the
        // atomic is here to allow `&self` across a `Send` future rather than to
        // synchronise anything.
        let used = self.used.fetch_add(cost, Ordering::Relaxed).saturating_add(cost);
        if used > self.limit {
            return Err(FraiseQLError::CostExceeded {
                message:          format!(
                    "operation cost {used} exceeds the schema-wide per-request maximum of {} \
                     ([security.cost_budget] per_request_max)",
                    self.limit
                ),
                cost:             used,
                limit:            self.limit,
                retry_after_secs: None,
            });
        }
        Ok(())
    }
}

/// A budget outside the engine that a request's operation cost is also charged to: a
/// tenant's cost budgets, which the server keeps.
///
/// Lent with a [`RequestBudget`] ([`RequestBudget::with_meter`]) and charged at the same
/// site, with the same figure, as `[security.cost_budget] per_request_max`: the cost the
/// engine scores for each read, flat or composed, before its statement is sent. A
/// request whose reads are charged one by one is charged as each resolves, so one refused
/// partway keeps what its earlier reads were charged.
pub trait CostMeter: std::fmt::Debug + Send + Sync {
    /// Charge `cost`, refusing when the budget behind the meter is spent.
    ///
    /// # Errors
    ///
    /// [`FraiseQLError::CostExceeded`] when the budget refuses the charge.
    fn charge(&self, cost: u64) -> Result<()>;
}

/// Everything **one request** is allowed to spend, held by the transport that answers
/// it and borrowed by each read it issues.
///
/// Built by `Executor::request_budget` so the ceilings are read from the compiled
/// configuration in the one place that owns them, and a transport cannot supply a
/// budget with ceilings of its own choosing.
///
/// Not `Clone`, because neither member is, and for the same reason.
#[derive(Debug)]
pub struct RequestBudget {
    bytes: Option<ResponseBudget>,
    cost:  Option<CostBudget>,
    meter: Option<Arc<dyn CostMeter>>,
}

impl RequestBudget {
    /// The allowances for one request, from the two compiled ceilings.
    ///
    /// Either may be absent, independently: an operator declares `[validation]
    /// max_response_bytes` and `[security.cost_budget] per_request_max` separately, and
    /// a budget holding neither is the shape a deployment that declared neither gets.
    #[must_use]
    pub const fn new(max_response_bytes: Option<u64>, max_operation_cost: Option<u64>) -> Self {
        Self {
            bytes: ResponseBudget::new(max_response_bytes),
            cost:  CostBudget::new(max_operation_cost),
            meter: None,
        }
    }

    /// The same allowances, with each cost charge also made to `meter`; `None` leaves the
    /// budget as it is.
    #[must_use]
    pub fn with_meter(mut self, meter: Option<Arc<dyn CostMeter>>) -> Self {
        self.meter = meter;
        self
    }

    /// The response-bytes allowance, or `None` when no ceiling is configured.
    #[must_use]
    pub const fn bytes(&self) -> Option<&ResponseBudget> {
        self.bytes.as_ref()
    }

    /// The operation-cost allowance, or `None` when no ceiling is configured.
    #[must_use]
    pub const fn cost(&self) -> Option<&CostBudget> {
        self.cost.as_ref()
    }

    /// Whether a cost charge goes anywhere: a ceiling is configured or a meter is lent.
    #[must_use]
    pub const fn charges_cost(&self) -> bool {
        self.cost.is_some() || self.meter.is_some()
    }

    /// Charge `cost` to the per-request ceiling, then to the meter. The ceiling refuses
    /// first, so a read over it charges the meter nothing.
    ///
    /// # Errors
    ///
    /// [`FraiseQLError::CostExceeded`] from whichever refuses.
    pub fn charge_cost(&self, cost: u64) -> Result<()> {
        if let Some(budget) = &self.cost {
            budget.charge(cost)?;
        }
        if let Some(meter) = &self.meter {
            meter.charge(cost)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
