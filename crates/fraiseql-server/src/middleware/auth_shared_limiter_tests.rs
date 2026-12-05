//! #1760: an admin auth state built `with_limiter` draws on the budget it was handed,
//! not one of its own, so every router holding a handle spends the same budget.

use super::{AdminDualAuthState, AdminPrincipalState, BearerAuthState, FailureLimiter};

/// Two failures through the state exhaust the shared budget of two.
fn spends_the_shared_budget(state_limiter: &FailureLimiter, shared: &FailureLimiter) {
    state_limiter.record_failure("198.51.100.7");
    state_limiter.record_failure("198.51.100.7");
    assert!(shared.is_blocked("198.51.100.7"), "the state kept a budget of its own");
}

#[test]
fn bearer_auth_state_draws_on_the_limiter_it_is_handed() {
    let shared = FailureLimiter::new(2);
    let state = BearerAuthState::with_limiter("t".to_owned(), shared.clone());
    spends_the_shared_budget(&state.failure_limiter, &shared);
}

#[test]
fn admin_dual_auth_state_draws_on_the_limiter_it_is_handed() {
    let shared = FailureLimiter::new(2);
    let state = AdminDualAuthState::with_limiter("w".to_owned(), None, shared.clone());
    spends_the_shared_budget(&state.failure_limiter, &shared);
}

#[test]
fn admin_principal_state_draws_on_the_limiter_it_is_handed() {
    let shared = FailureLimiter::new(2);
    let state = AdminPrincipalState::with_limiter("p".to_owned(), None, shared.clone());
    spends_the_shared_budget(&state.failure_limiter, &shared);
}
