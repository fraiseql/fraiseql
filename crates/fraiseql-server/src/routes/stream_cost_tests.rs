//! The batch boundaries a delivery is charged at.

#![allow(clippy::unwrap_used)] // Reason: test code

use std::sync::Mutex;

use fraiseql_core::{error::FraiseQLError, security::CostMeter};

use super::*;

/// Every charge, refusing the `refuse_at`th (counting from 1).
#[derive(Debug, Default)]
struct Meter {
    charges:   Mutex<Vec<u64>>,
    refuse_at: Option<usize>,
}

impl CostMeter for Meter {
    fn charge(&self, cost: u64) -> Result<()> {
        let mut charges = self.charges.lock().unwrap();
        charges.push(cost);
        if Some(charges.len()) == self.refuse_at {
            return Err(FraiseQLError::CostExceeded {
                message: "spent".to_string(),
                cost,
                limit: 0,
                retry_after_secs: Some(7),
            });
        }
        Ok(())
    }
}

async fn deliver(rows: usize, meter: &Arc<Meter>) -> Vec<Result<usize>> {
    let budget = Arc::new(RequestBudget::new(None, None).with_meter(Some(Arc::clone(meter) as _)));
    let source: Rows<usize> = Box::pin(futures::stream::iter((0..rows).map(Ok)));
    charged_per_batch(source, 3, 10, budget).collect().await
}

#[tokio::test]
async fn each_batch_after_the_first_is_charged_once_and_a_partial_one_in_full() {
    let meter = Arc::new(Meter::default());

    let rows = deliver(7, &meter).await;

    assert_eq!(rows.len(), 7);
    assert!(rows.iter().all(Result::is_ok));
    assert_eq!(*meter.charges.lock().unwrap(), [10, 10], "rows 3 and 6 open a batch");
}

#[tokio::test]
async fn a_delivery_of_one_batch_is_charged_nothing_more() {
    let meter = Arc::new(Meter::default());

    assert_eq!(deliver(3, &meter).await.len(), 3);
    assert!(meter.charges.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_refused_charge_ends_the_delivery_after_the_rows_it_paid_for() {
    let meter = Arc::new(Meter {
        refuse_at: Some(2),
        ..Meter::default()
    });

    let rows = deliver(10, &meter).await;

    assert_eq!(rows.len(), 7, "six rows, then the refusal: {rows:?}");
    assert!(rows[..6].iter().all(Result::is_ok));
    assert!(matches!(
        rows[6],
        Err(FraiseQLError::CostExceeded {
            retry_after_secs: Some(7),
            ..
        })
    ));
}
