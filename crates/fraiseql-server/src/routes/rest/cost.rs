//! What a REST request that is not a plain read is charged, in the units the engine scores
//! reads and GraphQL documents in.
//!
//! A read is scored by the engine as it resolves. A write, an export and an exact count
//! are scored here, before the database is asked, and charged to the request's budget
//! (`[security.cost_budget] per_request_max`, then the tenant's cost budgets when it lends
//! a meter):
//!
//! - **A write** scores as the GraphQL mutation selecting what the write returns
//!   (`fraiseql_core::runtime::mutation_write_cost`). A bulk insert scores that once per item; a
//!   bulk update or delete by filter, once per row it may touch, which is at most its
//!   `max-affected`.
//! - **An export** scores as the read of its rows, over a page of its total. An export with no
//!   total reads the whole table, and scores at the page ceiling (×100): a read with no page scores
//!   ×1, as a GraphQL list with no page argument does, but a read is held to `max_page_size` and an
//!   export is not.
//! - **An exact count** is a second statement beside the read, and scores 1.
//!
//! An export's score is charged before its statement opens, and covers its first batch of
//! `ndjson_batch_size` rows. Each later batch is charged as a page of that many rows before
//! its first row is delivered (`routes::stream_cost`), so a long export is charged as
//! paging through it would be.

use fraiseql_core::{
    graphql::{DirectReadProjection, estimate_direct_read_cost},
    runtime::{Executor, QueryMatch, mutation_write_cost},
};

/// What an exact count beside a read is charged: a statement that projects nothing.
pub(in crate::routes::rest) const COUNT_COST: u64 = 1;

/// A write's score: the score of the GraphQL mutation `mutation_name` selecting every field
/// it returns.
pub(in crate::routes::rest) fn write_cost(executor: &Executor, mutation_name: &str) -> u64 {
    mutation_write_cost(executor.public_schema(), mutation_name)
}

/// An export's score: the read of `query_match`'s projection over a page of `total` rows,
/// or of the page ceiling when it has none.
pub(in crate::routes::rest) fn export_cost(
    executor: &Executor,
    query_match: &QueryMatch,
    total: Option<u64>,
) -> u64 {
    let page = total.map_or(u32::MAX, |total| u32::try_from(total).unwrap_or(u32::MAX));
    score(
        executor,
        &query_match.query_def.name,
        &DirectReadProjection::flat(query_match.fields.len(), Some(page)),
    )
}

/// One batch of an export after its first: the read of `query_match`'s projection over a
/// page of `batch_size` rows, as paging through the export's rows would be charged.
pub(in crate::routes::rest) fn export_batch_cost(
    executor: &Executor,
    query_match: &QueryMatch,
    batch_size: u64,
) -> u64 {
    let page = u32::try_from(batch_size).unwrap_or(u32::MAX);
    score(
        executor,
        &query_match.query_def.name,
        &DirectReadProjection::flat(query_match.fields.len(), Some(page)),
    )
}

fn score(executor: &Executor, operation: &str, projection: &DirectReadProjection) -> u64 {
    let cost = estimate_direct_read_cost(
        operation,
        &executor.public_schema().operation_cost_weights,
        projection,
    );
    u64::try_from(cost).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests;
