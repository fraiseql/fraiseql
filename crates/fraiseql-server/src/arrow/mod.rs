//! Arrow Flight adapter layer for `fraiseql-server`.
//!
//! This module is a **thin adapter** (~270 lines) that bridges fraiseql-core's
//! database adapters to the [`fraiseql_arrow`] crate's trait interfaces and manages
//! the Flight gRPC server lifecycle (port 50051, graceful shutdown).
//!
//! # Architecture
//!
//! Arrow Flight support uses a library/consumer split:
//!
//! - [`fraiseql_arrow`] (the `fraiseql-arrow` crate) — full Arrow Flight gRPC implementation,
//!   database-agnostic via `ArrowDatabaseAdapter` and `QueryExecutor` traits
//! - This module (`fraiseql-server/src/arrow`) — thin adapter layer that bridges `fraiseql-core`
//!   adapters to the `fraiseql-arrow` traits
//!
//! The Flight gRPC server binds on port 50051 alongside the HTTP server (port 3000).
//! Enable with `--features arrow`.
//!
//! # Relationship to `fraiseql-arrow`
//!
//! This module does **not** re-implement the Arrow Flight protocol. All Flight logic
//! (authentication, streaming, caching, JSON↔Arrow conversion) lives in the
//! [`fraiseql_arrow`] library crate. This module provides:
//!
//! - [`FlightDatabaseAdapter`]: Wraps fraiseql-core adapters (Postgres, Wire) to implement
//!   `fraiseql_arrow::ArrowDatabaseAdapter`
//! - [`FlightParts`]: what the server builds its `FraiseQLFlightService` from when Flight starts
//!
//! # Usage
//!
//! This module is only available when the `arrow` feature is enabled.

#[cfg(feature = "arrow")]
pub mod database_adapter;
#[cfg(feature = "arrow")]
#[cfg(feature = "arrow")]
pub mod policy_seam;
#[cfg(all(test, feature = "arrow"))]
mod policy_seam_tests;

#[cfg(test)]
mod tests;

#[cfg(feature = "arrow")]
use std::sync::Arc;

#[cfg(feature = "arrow")]
pub use database_adapter::FlightDatabaseAdapter;
#[cfg(feature = "arrow")]
#[cfg(feature = "arrow")]
use fraiseql_arrow::FraiseQLFlightService;
#[cfg(feature = "arrow")]
use fraiseql_core::db::postgres::PostgresAdapter;
#[cfg(feature = "arrow")]
pub use policy_seam::PolicyGatedExecutor;

/// What the server builds its Arrow Flight service from when Flight starts: the database
/// it reads, the key its session tokens are signed with, the operator's
/// `flight_upload_tables` and `flight_views`.
///
/// The service itself is built by [`into_service`](Self::into_service), with the admission
/// a session's user runs through, which exists only once the server's state does. Every
/// other enforcement the server attaches (the policy seam, the revocation check, the
/// refusal record, the rate limit) is attached at the same point.
#[cfg(feature = "arrow")]
pub struct FlightParts {
    adapter:       Arc<dyn fraiseql_arrow::ArrowDatabaseAdapter>,
    secret:        fraiseql_arrow::FlightSessionSecret,
    upload_tables: Vec<String>,
    views:         Vec<String>,
}

#[cfg(feature = "arrow")]
impl std::fmt::Debug for FlightParts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlightParts")
            .field("upload_tables", &self.upload_tables)
            .field("views", &self.views)
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "arrow")]
impl FlightParts {
    /// The parts of a Flight service reading `adapter`, its sessions signed with `secret`.
    ///
    /// `upload_tables` is the operator's `flight_upload_tables` allow-list (#953). An empty
    /// list leaves `Upload` **disabled**, which is the default and the only safe one: the
    /// target table is named by the client and the write skips the mutation pipeline.
    ///
    /// `views` is the operator's `flight_views`: every Flight-authenticated principal can
    /// read a registered view **whole**, as the `OptimizedView` path applies no row policy,
    /// field gate or authorizer (#716).
    #[must_use]
    pub fn new(
        adapter: Arc<dyn fraiseql_arrow::ArrowDatabaseAdapter>,
        secret: fraiseql_arrow::FlightSessionSecret,
        upload_tables: Vec<String>,
        views: Vec<String>,
    ) -> Self {
        Self {
            adapter,
            secret,
            upload_tables,
            views,
        }
    }

    /// The parts of the server's Flight service over its PostgreSQL adapter.
    #[must_use]
    pub fn over_postgres(
        adapter: Arc<PostgresAdapter>,
        secret: fraiseql_arrow::FlightSessionSecret,
        upload_tables: Vec<String>,
        views: Vec<String>,
    ) -> Self {
        Self::new(Arc::new(FlightDatabaseAdapter::from_arc(adapter)), secret, upload_tables, views)
    }

    /// Whether an `Upload` allow-list was given.
    #[must_use]
    pub const fn uploads(&self) -> bool {
        !self.upload_tables.is_empty()
    }

    /// The Flight service, its sessions' users admitted by `admission`, serving exactly the
    /// declared views.
    ///
    /// **No `QueryExecutor` is attached here**: the server attaches [`PolicyGatedExecutor`]
    /// when Flight starts, so the Flight GraphQL paths run through tenant resolution, the
    /// suspended-tenant gate, per-tenant quotas and trusted documents like every other
    /// transport (#954). Do **not** attach a bare executor instead.
    ///
    /// The library pre-fills its `OptimizedView` registry with demo names; the service
    /// serves none of them, only the declared views, each typed by sampling one row. A
    /// declared view with no row is not served until restart (logged).
    ///
    /// # Errors
    ///
    /// [`fraiseql_arrow::ArrowFlightError::UnservableView`], naming the first declared view
    /// that cannot be read or whose row cannot be typed.
    pub async fn into_service(
        self,
        admission: Arc<dyn fraiseql_core::security::CallerAdmission>,
    ) -> fraiseql_arrow::Result<FraiseQLFlightService> {
        let service = FraiseQLFlightService::new_with_db(self.adapter, admission)
            .with_flight_session_secret(self.secret);
        service.schema_registry().clear();
        let service = apply_upload_allow_list(service, &self.upload_tables);
        let served = service.preload_views(&self.views).await?;
        if !served.is_empty() {
            tracing::warn!(
                views = ?served,
                "Arrow Flight OptimizedView serves these views WHOLE to every Flight principal: \
                 no row policy, field gate or authorizer applies on that path"
            );
        }
        Ok(service)
    }
}

/// Apply the operator's Upload allow-list, leaving `Upload` disabled when empty.
///
/// An empty list must stay `None` on the service, not `Some(∅)`: both refuse every
/// table, but only `None` reports "Upload is disabled" rather than "not permitted
/// for this table", and that is the message that tells an operator they configured
/// nothing.
#[cfg(feature = "arrow")]
fn apply_upload_allow_list(
    service: FraiseQLFlightService,
    upload_tables: &[String],
) -> FraiseQLFlightService {
    if upload_tables.is_empty() {
        service
    } else {
        service.with_upload_tables(upload_tables.iter().cloned())
    }
}

/// Flight parts for the crate's tests: a database that refuses every read, sessions signed
/// with `secret`, no upload and no declared view. Read by the in-crate suites that serve
/// Flight, which build with `auth` or `observers`.
#[cfg(all(test, feature = "arrow", any(feature = "auth", feature = "observers")))]
pub(crate) fn test_parts(secret: &str) -> FlightParts {
    struct NoDatabase;

    #[async_trait::async_trait]
    impl fraiseql_arrow::ArrowDatabaseAdapter for NoDatabase {
        async fn execute_described_query(
            &self,
            _sql: &str,
        ) -> fraiseql_arrow::db::DatabaseResult<fraiseql_arrow::db::DescribedRows> {
            Err(fraiseql_arrow::db::DatabaseError::new("a test service reads no database"))
        }
    }

    FlightParts::new(
        Arc::new(NoDatabase),
        fraiseql_arrow::FlightSessionSecret::new(secret).expect("a non-empty test secret"),
        Vec::new(),
        Vec::new(),
    )
}
