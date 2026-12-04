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
    assert_eq!(hook_read_scope(), HookReadScope::Absent);
    let metered = HookReadMeter::from_meter(Some(Arc::new(Free)));
    assert_eq!(
        with_hook_read_meter(metered, async { hook_read_scope() }).await,
        HookReadScope::Metered
    );
    let unmetered = HookReadMeter::from_meter(None);
    assert_eq!(
        with_hook_read_meter(unmetered, async { hook_read_scope() }).await,
        HookReadScope::Unmetered
    );
}
