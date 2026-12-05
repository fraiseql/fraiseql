//! What a long delivery of one read is charged after its first batch.
//!
//! A REST export and a gRPC server stream read one statement and deliver its rows as they
//! arrive. Each is charged at admission as the read of one page, and the score of a page
//! stops growing at the page ceiling (×100), so a delivery of a million rows was charged
//! what one of a hundred is. A delivery is now charged as paging through the same rows
//! would be: in batches of the transport's configured size, each priced as a page of that
//! size. The first batch is the page admission charged; each later one is charged to the
//! request's budget, and its tenant meter, before its first row is delivered, and a final
//! partial batch is charged in full, as a short last page is.
//!
//! The boundaries are counted in delivered rows, never in the groups a transport writes,
//! whose size depends on how fast the database answers: the same delivery is charged the
//! same whatever the network did.

use std::{pin::Pin, sync::Arc};

use fraiseql_core::{error::Result, security::RequestBudget};
use futures::{Stream, StreamExt as _};

/// A boxed stream of a delivery's rows, each a row or the error that ends it.
pub type Rows<T> = Pin<Box<dyn Stream<Item = Result<T>> + Send>>;

/// `rows`, charging `batch_cost` to `budget` before the first row of each batch of
/// `batch_size` rows after the first.
///
/// A charge the budget refuses is the stream's last item, in place of the row it would
/// have paid for: the rows before it are delivered, and no row after it is read.
pub fn charged_per_batch<T: Send + 'static>(
    rows: Rows<T>,
    batch_size: u64,
    batch_cost: u64,
    budget: Arc<RequestBudget>,
) -> Rows<T> {
    let batch_size = batch_size.max(1);
    Box::pin(rows.scan((0_u64, false), move |(delivered, refused), row| {
        if *refused {
            return futures::future::ready(None);
        }
        let row = match row {
            Ok(row) if *delivered > 0 && *delivered % batch_size == 0 => {
                budget.charge_cost(batch_cost).map(|()| row)
            },
            row => row,
        };
        match &row {
            Ok(_) => *delivered += 1,
            Err(fraiseql_core::error::FraiseQLError::CostExceeded { .. }) => *refused = true,
            Err(_) => {},
        }
        futures::future::ready(Some(row))
    }))
}

#[cfg(test)]
#[path = "stream_cost_tests.rs"]
mod tests;
