//! The key Flight session tokens are signed with.

use std::fmt;

/// The environment variable a server reads its [`FlightSessionSecret`] from.
pub const FLIGHT_SESSION_SECRET: &str = "FLIGHT_SESSION_SECRET";

/// How to make a [`FlightSessionSecret`], for an operator who has none.
pub const GENERATE_A_SECRET: &str = "Generate one with: openssl rand -hex 32";

/// The HMAC key Flight session tokens are signed and checked with. Never empty: an empty
/// key would sign every session token with a key anyone has.
#[derive(Clone)]
pub struct FlightSessionSecret(String);

/// Why there is no [`FlightSessionSecret`] in the environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingFlightSessionSecret {
    /// `FLIGHT_SESSION_SECRET` is not set.
    Unset,
    /// `FLIGHT_SESSION_SECRET` is set to the empty string.
    Empty,
}

impl FlightSessionSecret {
    /// `secret`, or `None` when it is empty.
    #[must_use]
    pub fn new(secret: impl Into<String>) -> Option<Self> {
        let secret = secret.into();
        (!secret.is_empty()).then_some(Self(secret))
    }

    /// The secret `FLIGHT_SESSION_SECRET` holds.
    ///
    /// # Errors
    ///
    /// [`MissingFlightSessionSecret`] when the variable is unset or empty (or not valid
    /// Unicode, which reads as unset).
    pub fn from_env() -> Result<Self, MissingFlightSessionSecret> {
        let value =
            std::env::var(FLIGHT_SESSION_SECRET).map_err(|_| MissingFlightSessionSecret::Unset)?;
        Self::new(value).ok_or(MissingFlightSessionSecret::Empty)
    }

    /// The key, to sign and check session tokens with.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for FlightSessionSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FlightSessionSecret(..)")
    }
}

impl fmt::Display for MissingFlightSessionSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unset => write!(f, "{FLIGHT_SESSION_SECRET} is not set"),
            Self::Empty => write!(f, "{FLIGHT_SESSION_SECRET} is set but empty"),
        }
    }
}

impl std::error::Error for MissingFlightSessionSecret {}

#[cfg(test)]
mod tests;
