//! Compiler sub-modules for FraiseQL v2.
//!
//! Aggregate functions, aggregation planning, fact tables and window functions, consumed by
//! the runtime executor, and the compile steps a schema built outside the converter runs too
//! ([`relay`]). Schema compilation itself is `fraiseql-cli`'s.

mod aggregate_order_key;
pub mod aggregate_types;
pub mod aggregation;
pub mod fact_table;
pub mod relay;
pub mod time_reduction;
pub mod window_functions;

pub use aggregation::{AggregationPlan, AggregationPlanner, AggregationRequest};
pub use window_functions::{WindowExecutionPlan, WindowFunction, WindowPlanner};

#[cfg(test)]
mod tests;
