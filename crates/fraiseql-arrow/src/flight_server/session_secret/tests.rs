#![allow(clippy::unwrap_used)] // Reason: test code, a panic is the failure report

use super::{FlightSessionSecret, MissingFlightSessionSecret};

#[test]
fn an_empty_secret_is_no_secret() {
    assert!(FlightSessionSecret::new("").is_none(), "empty is refused");
    assert_eq!(FlightSessionSecret::new("k").unwrap().expose(), "k");
}

#[test]
fn the_secret_is_not_printed() {
    let secret = FlightSessionSecret::new("do-not-print").unwrap();
    assert!(!format!("{secret:?}").contains("do-not-print"), "{secret:?}");
}

#[test]
fn a_missing_secret_names_the_variable() {
    for missing in [
        MissingFlightSessionSecret::Unset,
        MissingFlightSessionSecret::Empty,
    ] {
        assert!(missing.to_string().contains("FLIGHT_SESSION_SECRET"), "{missing}");
    }
}

#[test]
fn a_service_given_an_empty_secret_has_none() {
    let service = || {
        crate::FraiseQLFlightService::new(std::sync::Arc::new(
            fraiseql_core::security::ClaimsAdmission,
        ))
    };
    assert!(!service().with_session_secret("").has_session_secret(), "empty is no secret");
    assert!(service().with_session_secret("k").has_session_secret());
}
