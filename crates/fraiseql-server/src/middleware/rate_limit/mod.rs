//! Rate limiting middleware for GraphQL requests.
//!
//! Implements request rate limiting with:
//! - Per-IP rate limiting
//! - Per-user rate limiting, on a signature-verified subject (#1171)
//! - Per-path rate limiting (for auth endpoints)
//! - Token bucket algorithm
//! - Configurable burst capacity
//! - X-RateLimit headers

mod config;
mod dispatch;
#[cfg(feature = "auth")]
mod handler_budgets;
mod identity;
mod in_memory;
mod key;
mod middleware_fn;
mod redis;
mod rejected;
mod token_bucket;

pub use config::{
    CheckResult, RateLimitConfig, RateLimitOverrides, RateLimitingSecurityConfig,
    ServerRateLimitingConfig,
};
pub(crate) use config::{
    DEFAULT_FAILED_LOGIN_LOCKOUT_SECS, DEFAULT_FAILED_LOGIN_MAX_ATTEMPTS, RENAMED_SERVER_KEYS,
    renamed_key_note,
};
pub use dispatch::RateLimiter;
#[cfg(feature = "auth")]
pub use handler_budgets::{graphql_validation_error_limiter, mfa_verify_limiter};
pub use identity::VerifiedSubject;
pub use key::build_rate_limit_key;
// gRPC (#1638) and the MFA verify budget key their client by the HTTP rule.
// Arrow Flight keys its client address by it too.
#[cfg(any(feature = "grpc", feature = "auth", feature = "arrow"))]
pub(crate) use middleware_fn::extract_real_ip;
pub use middleware_fn::{ClientAddress, RateLimitExceeded, rate_limit_middleware};
// Re-export redis metrics for use by the metrics endpoint
#[cfg(feature = "redis-rate-limiting")]
pub use redis::{REDIS_RATE_LIMIT_ERRORS, redis_error_count_total};
pub(crate) use rejected::record as record_rejected;
pub use rejected::{RejectedScope, rate_limit_rejected_total};

#[cfg(test)]
#[path = "default_agreement_tests.rs"]
mod default_agreement_tests;
#[cfg(test)]
mod tests;
