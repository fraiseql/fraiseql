//! Federation support modules for Apollo Federation v2.
//!
//! This module provides observability and circuit breaking for federated GraphQL
//! queries.

pub mod circuit_breaker;

#[cfg(test)]
mod tests;

pub use circuit_breaker::FederationCircuitBreakerManager;
use serde::{Deserialize, Serialize};

/// Subgraph health status snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubgraphHealthStatus {
    /// Subgraph name
    pub name: String,

    /// Is subgraph available
    pub available: bool,

    /// Request latency in milliseconds
    pub latency_ms: f64,

    /// Last check timestamp
    pub last_check: String,

    /// Error count in last 60 seconds
    pub error_count_last_60s: u32,

    /// Error rate percentage (0-100)
    pub error_rate_percent: f64,
}
