//! Tests for the hook-read meter scope.

use super::*;

#[derive(Debug)]
struct Free;

impl CostMeter for Free {
    fn charge(&self, _cost: u64) -> crate::error::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn each_scope_reads_as_itself() {
    assert_eq!(request_read_scope(), RequestReadScope::Absent);
    let metered = RequestReadMeter::from_meter(Some(Arc::new(Free)));
    assert_eq!(
        with_request_read_meter(metered, async { request_read_scope() }).await,
        RequestReadScope::Metered
    );
    let unmetered = RequestReadMeter::from_meter(None);
    assert_eq!(
        with_request_read_meter(unmetered, async { request_read_scope() }).await,
        RequestReadScope::Unmetered
    );
}
