#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use fraiseql_error::FraiseQLError;

use super::rps_gate_check;
use crate::auth::rate_limiting::{AuthRateLimitConfig, KeyedRateLimiter};

const fn one_second_window(max: u32) -> AuthRateLimitConfig {
    AuthRateLimitConfig {
        enabled:      true,
        max_requests: max,
        window_secs:  1,
    }
}

#[test]
fn admits_up_to_limit_then_rejects_within_window() {
    // Frozen clock → every call lands in the same one-second window.
    let now = Arc::new(AtomicU64::new(1_000));
    let clock = move || now.load(Ordering::Relaxed);
    let limiter = KeyedRateLimiter::with_clock(one_second_window(2), clock);

    // 2 req/s configured → the first two are admitted...
    assert!(rps_gate_check(&limiter, "acme", 2).is_ok());
    assert!(rps_gate_check(&limiter, "acme", 2).is_ok());
    // ...the third in the same second is rejected as RateLimited.
    assert!(matches!(
        rps_gate_check(&limiter, "acme", 2),
        Err(FraiseQLError::RateLimited { .. })
    ));
}

#[test]
fn window_resets_on_next_second() {
    let now = Arc::new(AtomicU64::new(1_000));
    let clock = {
        let n = now.clone();
        move || n.load(Ordering::Relaxed)
    };
    let limiter = KeyedRateLimiter::with_clock(one_second_window(1), clock);

    assert!(rps_gate_check(&limiter, "acme", 1).is_ok());
    assert!(rps_gate_check(&limiter, "acme", 1).is_err()); // window exhausted

    now.store(1_001, Ordering::Relaxed); // advance one second
    assert!(rps_gate_check(&limiter, "acme", 1).is_ok(), "window must reset");
}
