#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code.

use super::{COST_WINDOW_SECS, CostWindow};

/// The fixed window admits charges up to the budget, rejects the
/// overspending charge without applying it, and reports the time to reset.
#[test]
fn admits_to_budget_then_rejects_without_charging() {
    let w = CostWindow::new(1_000);
    assert!(w.try_charge(1_000, 600).is_ok());
    assert!(w.try_charge(1_010, 400).is_ok());
    // Overspend rejected with the remaining window time…
    assert_eq!(w.try_charge(1_030, 1), Err(30));
    // …and NOT charged: a charge that still fits is admitted after.
    assert!(w.try_charge(1_030, 0).is_ok());
}

/// The window resets `COST_WINDOW_SECS` after its first charge, not on a
/// sliding basis.
#[test]
fn window_resets_after_sixty_seconds() {
    let w = CostWindow::new(100);
    assert!(w.try_charge(1_000, 100).is_ok());
    assert_eq!(w.try_charge(1_059, 1), Err(1), "still inside the window");
    assert!(
        w.try_charge(1_000 + COST_WINDOW_SECS, 100).is_ok(),
        "a fresh window admits a full budget"
    );
}
