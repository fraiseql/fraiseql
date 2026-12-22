#![allow(clippy::unwrap_used)] // Reason: test/bench code, panics are acceptable
//! Failure-injecting database adapter for error path testing.
//!
//! Provides a configurable `DatabaseAdapter` implementation that can simulate
//! database failures, timeouts, and connection pool errors on demand.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use async_trait::async_trait;
use fraiseql_core::{
    db::{
        DatabaseAdapter, DatabaseType, RelayCursor, RelayDatabaseAdapter, WhereClause,
        WriteRequest, Writer,
        traits::{BatchRowGate, MutationRowGate, RelayPageResult},
        types::{ColumnSpec, ColumnValue, JsonbValue, OrderByClause, PoolMetrics},
    },
    error::{FraiseQLError, Result},
    schema::SqlProjectionHint,
};

/// Configuration for failure injection.
///
/// Controls when and how the `FailingAdapter` produces errors.
#[derive(Debug, Clone, Default)]
pub struct FailConfig {
    /// Fail on the Nth query (0-indexed).
    pub fail_on_query:     Option<u64>,
    /// Return a `Timeout` error with this duration in milliseconds.
    pub timeout_ms:        Option<u64>,
    /// Return this specific error on failure.
    pub error:             Option<FailError>,
    /// Make `health_check` return an error.
    pub fail_health_check: bool,
}

/// Serializable error specification for failure injection.
///
/// We can't clone `FraiseQLError` directly, so we use this enum
/// to specify which error variant to produce.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum FailError {
    /// Database error with message and optional SQL state.
    Database {
        /// Error message.
        message:   String,
        /// SQL state code.
        sql_state: Option<String>,
    },
    /// Connection pool error.
    ConnectionPool {
        /// Error message.
        message: String,
    },
    /// Timeout error.
    Timeout {
        /// Timeout duration in milliseconds.
        timeout_ms: u64,
    },
    /// Cancelled error.
    Cancelled {
        /// Query identifier.
        query_id: String,
        /// Reason for cancellation.
        reason:   String,
    },
    /// Internal error.
    Internal {
        /// Error message.
        message: String,
    },
}

impl FailError {
    fn into_error(self) -> FraiseQLError {
        match self {
            Self::Database { message, sql_state } => FraiseQLError::Database {
                message,
                sql_state,
                constraint: None,
            },
            Self::ConnectionPool { message } => FraiseQLError::ConnectionPool { message },
            Self::Timeout { timeout_ms } => FraiseQLError::Timeout {
                timeout_ms,
                query: None,
            },
            Self::Cancelled { query_id, reason } => FraiseQLError::Cancelled { query_id, reason },
            Self::Internal { message } => FraiseQLError::internal(message),
        }
    }
}

/// A `DatabaseAdapter` that can be configured to fail on demand.
///
/// Supports canned responses per view and configurable failure injection
/// for testing error paths.
///
/// All fields are `Arc`-wrapped, so cloning is cheap and shares state.
#[derive(Clone)]
pub struct FailingAdapter {
    /// Canned responses per view name.
    responses:          Arc<Mutex<HashMap<String, Vec<JsonbValue>>>>,
    /// Canned row-shaped responses per view name (for gRPC transport).
    row_responses:      Arc<Mutex<HashMap<String, Vec<Vec<ColumnValue>>>>>,
    /// Canned function call responses per function name.
    function_responses: Arc<Mutex<HashMap<String, Vec<HashMap<String, serde_json::Value>>>>>,
    /// Failure injection configuration.
    fail_config:        Arc<Mutex<FailConfig>>,
    /// Query counter (increments on every query attempt).
    query_count:        Arc<AtomicU64>,
    /// Log of all query view names for assertion.
    query_log:          Arc<Mutex<Vec<String>>>,
    /// Log of WHERE clauses passed to row queries.
    where_clause_log:   Arc<Mutex<Vec<Option<String>>>>,
    /// A row stream that fails after this many rows, with this error.
    stream_failure:     Arc<Mutex<Option<(usize, FailError)>>>,
    /// Projection reads answered as text, counted; `None` when the adapter answers only
    /// with `Value`s.
    text_reads:         Option<Arc<AtomicU64>>,
    /// The scalar keys the last projection read answered as text was handed.
    text_scalar_keys:   Arc<Mutex<Option<Vec<(Vec<u8>, fraiseql_core::db::traits::ScalarKind)>>>>,
    /// Projection reads never finish.
    stalls_reads:       bool,
    /// A projected read whose filter names one `id` answers only the canned rows holding it.
    answers_by_id:      bool,
    /// A projected read answers the page its `offset` and `limit` select.
    pages:              bool,
}

impl FailingAdapter {
    /// Create a new `FailingAdapter` with no canned responses and no failures.
    #[must_use]
    pub fn new() -> Self {
        Self {
            responses:          Arc::new(Mutex::new(HashMap::new())),
            row_responses:      Arc::new(Mutex::new(HashMap::new())),
            function_responses: Arc::new(Mutex::new(HashMap::new())),
            fail_config:        Arc::new(Mutex::new(FailConfig::default())),
            query_count:        Arc::new(AtomicU64::new(0)),
            query_log:          Arc::new(Mutex::new(Vec::new())),
            where_clause_log:   Arc::new(Mutex::new(Vec::new())),
            stream_failure:     Arc::new(Mutex::new(None)),
            text_reads:         None,
            text_scalar_keys:   Arc::new(Mutex::new(None)),
            stalls_reads:       false,
            answers_by_id:      false,
            pages:              false,
        }
    }

    /// Answer a projected read with the page of the canned rows its `offset` and `limit`
    /// select, as a database would: a delivery read page by page sees each page once.
    #[must_use]
    pub const fn paging(mut self) -> Self {
        self.pages = true;
        self
    }

    /// Answer a projected read whose filter names one `id` with the canned rows holding that
    /// `id` only: a store of rows read one by one, as a subscriber reads an event's row.
    #[must_use]
    pub const fn answering_by_id(mut self) -> Self {
        self.answers_by_id = true;
        self
    }

    /// Make a streamed row read fail after delivering `rows` rows, the way a driver
    /// error part-way through a cursor arrives: after the call returned `Ok`.
    ///
    /// # Panics
    ///
    /// Panics if the internal mutex is poisoned.
    #[must_use]
    pub fn fail_stream_after(self, rows: usize, err: FailError) -> Self {
        *self.stream_failure.lock().unwrap() = Some((rows, err));
        self
    }

    /// Set a canned response for a specific view.
    ///
    /// # Panics
    ///
    /// Panics if the internal responses mutex is poisoned.
    #[must_use]
    pub fn with_response(self, view: &str, data: Vec<JsonbValue>) -> Self {
        self.responses.lock().unwrap().insert(view.to_string(), data);
        self
    }

    /// Set a canned row-shaped response for a specific view (gRPC transport).
    ///
    /// # Panics
    ///
    /// Panics if the internal row responses mutex is poisoned.
    #[must_use]
    pub fn with_row_response(self, view: &str, data: Vec<Vec<ColumnValue>>) -> Self {
        self.row_responses.lock().unwrap().insert(view.to_string(), data);
        self
    }

    /// Set a canned response for a specific function call.
    ///
    /// # Panics
    ///
    /// Panics if the internal function responses mutex is poisoned.
    #[must_use]
    pub fn with_function_response(
        self,
        function_name: &str,
        data: Vec<HashMap<String, serde_json::Value>>,
    ) -> Self {
        self.function_responses.lock().unwrap().insert(function_name.to_string(), data);
        self
    }

    /// Configure failure on the Nth query (0-indexed).
    ///
    /// # Panics
    ///
    /// Panics if the internal config mutex is poisoned.
    #[must_use]
    pub fn fail_on_query(self, n: u64) -> Self {
        self.fail_config.lock().unwrap().fail_on_query = Some(n);
        self
    }

    /// Make every projection read wait forever: a read its caller must time out.
    #[must_use]
    pub const fn stalling_reads(mut self) -> Self {
        self.stalls_reads = true;
        self
    }

    /// Configure timeout error response.
    ///
    /// # Panics
    ///
    /// Panics if the internal config mutex is poisoned.
    #[must_use]
    pub fn fail_with_timeout(self, ms: u64) -> Self {
        self.fail_config.lock().unwrap().timeout_ms = Some(ms);
        self
    }

    /// Configure a specific error to return on failure.
    ///
    /// # Panics
    ///
    /// Panics if the internal config mutex is poisoned.
    #[must_use]
    pub fn fail_with_error(self, err: FailError) -> Self {
        self.fail_config.lock().unwrap().error = Some(err);
        self
    }

    /// Configure health check to fail.
    ///
    /// # Panics
    ///
    /// Panics if the internal config mutex is poisoned.
    #[must_use]
    pub fn fail_health_check(self) -> Self {
        self.fail_config.lock().unwrap().fail_health_check = true;
        self
    }

    /// Reset failure config and query count.
    ///
    /// # Panics
    ///
    /// Panics if any internal mutex is poisoned.
    pub fn reset(&self) {
        *self.fail_config.lock().unwrap() = FailConfig::default();
        self.query_count.store(0, Ordering::SeqCst);
        self.query_log.lock().unwrap().clear();
        self.where_clause_log.lock().unwrap().clear();
    }

    /// Get all recorded query view names.
    ///
    /// # Panics
    ///
    /// Panics if the internal query log mutex is poisoned.
    #[must_use]
    pub fn recorded_queries(&self) -> Vec<String> {
        self.query_log.lock().unwrap().clone()
    }

    /// Get all recorded WHERE clauses from row queries, each as its `Debug` text: the
    /// fields and the values a predicate compares, which a row read binds rather than
    /// writes into its SQL.
    ///
    /// # Panics
    ///
    /// Panics if the internal where clause log mutex is poisoned.
    #[must_use]
    pub fn recorded_where_clauses(&self) -> Vec<Option<String>> {
        self.where_clause_log.lock().unwrap().clone()
    }

    /// Answer projection reads as text too, as the PostgreSQL adapter does: each canned
    /// row serialized, the way the database would send it.
    #[must_use]
    pub fn answering_as_text(mut self) -> Self {
        self.text_reads = Some(Arc::new(AtomicU64::new(0)));
        self
    }

    /// How many projection reads were answered as text.
    #[must_use]
    pub fn text_reads(&self) -> u64 {
        self.text_reads.as_ref().map_or(0, |n| n.load(Ordering::SeqCst))
    }

    /// The scalar keys the last projection read answered as text was handed
    /// ([`ProjectionRequest::scalar_keys`](fraiseql_core::db::traits::ProjectionRequest::scalar_keys)),
    /// `None` when it named none.
    #[must_use]
    pub fn text_read_scalar_keys(
        &self,
    ) -> Option<Vec<(Vec<u8>, fraiseql_core::db::traits::ScalarKind)>> {
        self.text_scalar_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Get the current query count.
    #[must_use]
    pub fn query_count(&self) -> u64 {
        self.query_count.load(Ordering::SeqCst)
    }

    /// Replace the canned response for `view` after construction: the row as a later write
    /// leaves it, for every clone of this adapter.
    ///
    /// # Panics
    ///
    /// Panics if the internal responses mutex is poisoned.
    pub fn set_response(&self, view: &str, data: Vec<JsonbValue>) {
        self.responses.lock().unwrap().insert(view.to_string(), data);
    }

    /// Re-configure failure on the Nth query after construction.
    ///
    /// # Panics
    ///
    /// Panics if the internal config mutex is poisoned.
    pub fn set_fail_on_query(&self, n: u64) {
        self.fail_config.lock().unwrap().fail_on_query = Some(n);
    }

    /// Re-configure timeout error after construction.
    ///
    /// # Panics
    ///
    /// Panics if the internal config mutex is poisoned.
    pub fn set_fail_with_timeout(&self, ms: u64) {
        self.fail_config.lock().unwrap().timeout_ms = Some(ms);
    }

    /// Re-configure a specific error after construction.
    ///
    /// # Panics
    ///
    /// Panics if the internal config mutex is poisoned.
    pub fn set_fail_with_error(&self, err: FailError) {
        self.fail_config.lock().unwrap().error = Some(err);
    }

    /// What the SQL function `function_name` returns: the configured rows, or none, after
    /// the failure check. Shared by the ungated and the commit-gated write.
    fn function_rows(
        &self,
        function_name: &str,
    ) -> Result<Vec<HashMap<String, serde_json::Value>>> {
        self.check_failure(function_name)?;
        let responses = self.function_responses.lock().unwrap();
        Ok(responses.get(function_name).cloned().unwrap_or_default())
    }

    /// Check if the current query should fail, returning the error if so.
    fn check_failure(&self, view: &str) -> Result<()> {
        let current = self.query_count.fetch_add(1, Ordering::SeqCst);
        self.query_log.lock().unwrap().push(view.to_string());

        let config = self.fail_config.lock().unwrap();

        // Check fail_on_query
        if let Some(n) = config.fail_on_query {
            if current == n {
                // Determine which error to return
                if let Some(ref err) = config.error {
                    return Err(err.clone().into_error());
                }
                if let Some(ms) = config.timeout_ms {
                    return Err(FraiseQLError::Timeout {
                        timeout_ms: ms,
                        query:      Some(view.to_string()),
                    });
                }
                return Err(FraiseQLError::Database {
                    message:    format!("injected failure on query {current}"),
                    sql_state:  None,
                    constraint: None,
                });
            }
            return Ok(());
        }

        // Global failure modes (apply to every query)
        if let Some(ref err) = config.error {
            return Err(err.clone().into_error());
        }
        if let Some(ms) = config.timeout_ms {
            return Err(FraiseQLError::Timeout {
                timeout_ms: ms,
                query:      Some(view.to_string()),
            });
        }

        Ok(())
    }

    /// Get canned response for a view, or empty vec.
    fn get_response(&self, view: &str) -> Vec<JsonbValue> {
        self.responses.lock().unwrap().get(view).cloned().unwrap_or_default()
    }
}

/// The `id` a filter names, alone or in a conjunction.
fn named_id(clause: &WhereClause) -> Option<&serde_json::Value> {
    match clause {
        WhereClause::Field {
            path,
            operator: fraiseql_core::db::WhereOperator::Eq,
            value,
        } if path.len() == 1 && path[0] == "id" => Some(value),
        WhereClause::And(clauses) => clauses.iter().find_map(named_id),
        _ => None,
    }
}

impl Default for FailingAdapter {
    fn default() -> Self {
        Self::new()
    }
}

// Reason: DatabaseAdapter is defined with #[async_trait]; all implementations must match
// its transformed method signatures to satisfy the trait contract
// async_trait: dyn-dispatch required; remove when RTN + Send is stable (RFC 3425)
#[async_trait]
impl DatabaseAdapter for FailingAdapter {
    async fn execute_where_query(
        &self,
        view: &str,
        _where_clause: Option<&WhereClause>,
        _limit: Option<u32>,
        _offset: Option<u32>,
        _order_by: Option<&[OrderByClause]>,
    ) -> Result<Vec<JsonbValue>> {
        self.check_failure(view)?;
        Ok(self.get_response(view))
    }

    async fn execute_with_projection(
        &self,
        view: &str,
        _projection: Option<&SqlProjectionHint>,
        where_clause: Option<&WhereClause>,
        limit: Option<u32>,
        offset: Option<u32>,
        _order_by: Option<&[OrderByClause]>,
    ) -> Result<Vec<JsonbValue>> {
        if self.stalls_reads {
            std::future::pending::<()>().await;
        }
        self.check_failure(view)?;
        let mut rows = self.get_response(view);
        if self.pages {
            rows = rows
                .into_iter()
                .skip(offset.map_or(0, |offset| offset as usize))
                .take(limit.map_or(usize::MAX, |limit| limit as usize))
                .collect();
        }
        match where_clause.and_then(named_id).filter(|_| self.answers_by_id) {
            Some(id) => Ok(rows.into_iter().filter(|row| row.as_value()["id"] == *id).collect()),
            None => Ok(rows),
        }
    }

    async fn execute_with_projection_raw_with_session(
        &self,
        request: &fraiseql_core::db::traits::ProjectionRequest<'_>,
        _session_vars: &[(&str, &str)],
        _routing: fraiseql_core::db::types::ReadRouting,
    ) -> Result<Option<fraiseql_core::db::traits::RawRows>> {
        let Some(reads) = &self.text_reads else {
            return Ok(None);
        };
        self.check_failure(request.view)?;
        reads.fetch_add(1, Ordering::SeqCst);
        *self.text_scalar_keys.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = request
            .scalar_keys
            .map(|keys| keys.iter().map(|&(key, scalar)| (key.to_vec(), scalar)).collect());
        let mut rows = request.raw_rows();
        for row in self.get_response(request.view) {
            rows.push(&serde_json::to_vec(row.as_value()).unwrap_or_default());
        }
        Ok(Some(rows))
    }

    // A test double: it reads canned rows and has no session to scope, so the session
    // variables a read carries are accepted and ignored rather than refused.
    fn applies_session_variables(&self) -> bool {
        true
    }

    fn database_type(&self) -> DatabaseType {
        DatabaseType::PostgreSQL
    }

    async fn health_check(&self) -> Result<()> {
        if self.fail_config.lock().unwrap().fail_health_check {
            return Err(FraiseQLError::Database {
                message:    "health check failed (injected)".to_string(),
                sql_state:  None,
                constraint: None,
            });
        }
        Ok(())
    }

    fn pool_metrics(&self) -> PoolMetrics {
        PoolMetrics {
            total_connections:  10,
            idle_connections:   5,
            active_connections: 3,
            waiting_requests:   0,
        }
    }

    async fn execute_raw_query(
        &self,
        sql: &str,
    ) -> Result<Vec<HashMap<String, serde_json::Value>>> {
        self.check_failure(sql)?;
        Ok(vec![])
    }

    async fn execute_parameterized_aggregate(
        &self,
        sql: &str,
        _params: &[serde_json::Value],
    ) -> Result<Vec<HashMap<String, serde_json::Value>>> {
        self.check_failure(sql)?;
        Ok(vec![])
    }

    async fn execute_row_query(
        &self,
        view_name: &str,
        _columns: &[ColumnSpec],
        where_clause: Option<&WhereClause>,
        _order_by: Option<&str>,
        _limit: Option<u32>,
        _offset: Option<u32>,
    ) -> Result<Vec<Vec<ColumnValue>>> {
        self.check_failure(view_name)?;
        self.where_clause_log
            .lock()
            .unwrap()
            .push(where_clause.map(|c| format!("{c:?}")));
        let responses = self.row_responses.lock().unwrap();
        if let Some(data) = responses.get(view_name) {
            return Ok(data.clone());
        }
        Ok(vec![])
    }

    async fn stream_row_query(
        &self,
        view_name: &str,
        columns: &[ColumnSpec],
        where_clause: Option<&WhereClause>,
        order_by: Option<&str>,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<fraiseql_core::db::traits::ColumnRowStream> {
        let rows = self
            .execute_row_query(view_name, columns, where_clause, order_by, limit, offset)
            .await?;
        let failure = self.stream_failure.lock().unwrap().clone();
        let items: Vec<Result<Vec<ColumnValue>>> = match failure {
            Some((after, err)) => rows
                .into_iter()
                .take(after)
                .map(Ok)
                .chain(std::iter::once(Err(err.into_error())))
                .collect(),
            None => rows.into_iter().map(Ok).collect(),
        };
        Ok(Box::pin(futures::stream::iter(items)))
    }
}

// Every write commits only once it is adjudicated. This adapter has nothing durable to
// roll back, so it puts the configured rows to the gate and returns them — the PostgreSQL
// adapter's contract, minus durability — in either mode.
// async_trait: dyn-dispatch required; remove when RTN + Send is stable (RFC 3425)
#[async_trait]
impl Writer for FailingAdapter {
    async fn execute_write(
        &self,
        request: &WriteRequest<'_>,
        gate: MutationRowGate<'_>,
    ) -> Result<Vec<HashMap<String, serde_json::Value>>> {
        let rows = self.function_rows(request.function)?;
        gate(&rows)?;
        Ok(rows)
    }

    /// Call by call, each put to the gate under its index: with nothing durable, there is
    /// no part of a batch to roll back.
    async fn execute_writes(
        &self,
        requests: &[WriteRequest<'_>],
        gate: BatchRowGate<'_>,
    ) -> Result<Vec<Vec<HashMap<String, serde_json::Value>>>> {
        let mut answers = Vec::with_capacity(requests.len());
        for (index, request) in requests.iter().enumerate() {
            let rows = self.function_rows(request.function)?;
            gate(index, &rows)?;
            answers.push(rows);
        }
        Ok(answers)
    }
}

impl RelayDatabaseAdapter for FailingAdapter {
    // Reason: this adapter exists to fail fast without touching a database; the trait
    // it implements is async because real adapters are.
    #[allow(unknown_lints, clippy::unused_async_trait_impl)]
    async fn execute_relay_page<'a>(
        &'a self,
        view: &'a str,
        _cursor_column: &'a str,
        _after: Option<RelayCursor>,
        _before: Option<RelayCursor>,
        limit: u32,
        _forward: bool,
        _where_clause: Option<&'a WhereClause>,
        _order_by: Option<&'a [fraiseql_core::db::types::sql_hints::OrderByClause]>,
        _include_total_count: bool,
    ) -> Result<RelayPageResult> {
        self.check_failure(view)?;
        let all_rows = self.get_response(view);
        let rows: Vec<JsonbValue> = all_rows.into_iter().take(limit as usize).collect();
        Ok(RelayPageResult::new(rows, None))
    }
}

#[cfg(test)]
mod tests;
