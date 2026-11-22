//! Integration tests for FraiseQL core requiring live infrastructure.
//!
//! These tests exercise multi-database query execution, aggregations,
//! relay pagination, and cross-database operations against real database
//! instances provisioned by testcontainers.

#[path = "common/documents.rs"]
mod documents;

mod integration {
    mod aggregation_integration;
    mod fact_table_integration;
    mod relay_integration;
}
