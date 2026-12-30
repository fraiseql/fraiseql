//! Shared test fixtures for executor tests.
//!
//! All items here are `pub` so they can be used by:
//! - `executor::tests` (via `use super::test_support::*`)
//! - `executor::runners::mutation::tests` (via `use crate::runtime::executor::test_support::*`)
//! - `executor::runners::query::tests` (via `use crate::runtime::executor::test_support::*`)

#![allow(clippy::unwrap_used)] // Reason: test support code, panics are acceptable

use std::collections::HashMap;

use async_trait::async_trait;
use indexmap::IndexMap;

use crate::{
    backend::{
        BatchRowGate, MutationRowGate, RelayCursor, RelayPageResult, WriteRequest, Writer,
        traits::{DatabaseAdapter, RelayDatabaseAdapter},
        types::{DatabaseType, JsonbValue, PoolMetrics, sql_hints::OrderByClause},
        where_clause::WhereClause,
    },
    error::Result,
    schema::{AutoParams, CompiledSchema, CursorType, QueryDefinition},
};

/// A batch over a double's [`Writer::execute_write`], call by call, each put to the gate
/// under its index.
///
/// Only for doubles: they hold no transaction for a batch to share, so this is their
/// `execute_writes` minus atomicity, which `crates/fraiseql-core/tests/atomic_batch_pg.rs`
/// proves on PostgreSQL. A real adapter must never answer a batch this way (#1574).
#[allow(clippy::disallowed_methods)] // Reason: a test double's batch, below the engine
pub async fn each_write<W: Writer + ?Sized>(
    writer: &W,
    requests: &[WriteRequest<'_>],
    gate: BatchRowGate<'_>,
) -> Result<Vec<Vec<HashMap<String, serde_json::Value>>>> {
    let mut answers = Vec::with_capacity(requests.len());
    for (index, request) in requests.iter().enumerate() {
        answers.push(writer.execute_write(request, &|rows| gate(index, rows)).await?);
    }
    Ok(answers)
}

/// The source a projected read named: a relation (`args: None`) or a function and
/// the arguments bound to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedSource {
    pub view: String,
    pub args: Option<Vec<serde_json::Value>>,
}

/// Capturing mock that records the WHERE clause and limit/offset it receives.
/// Used to verify parameter threading from executor to adapter.
pub struct CapturingMockAdapter {
    pub mock_results:              Vec<JsonbValue>,
    /// Rows the parameterized-aggregate path returns — the shape the federation
    /// `_entities` resolver reads. Empty by default, which is what every caller
    /// asserting only *whether* the resolver ran wants; set it with
    /// [`with_aggregate_rows`](Self::with_aggregate_rows) to assert on the values
    /// that come back (field masking, projection).
    pub mock_aggregate_rows:       Vec<std::collections::HashMap<String, serde_json::Value>>,
    pub captured_where:            std::sync::Mutex<Option<WhereClause>>,
    pub captured_limit:            std::sync::Mutex<Option<u32>>,
    pub captured_offset:           std::sync::Mutex<Option<u32>>,
    /// Whether the last relay page was asked for forward (`first`) or backward (`last`).
    pub captured_relay_forward:    std::sync::Mutex<Option<bool>>,
    /// The routing the last projected read asked for (#1597).
    pub captured_routing:          std::sync::Mutex<Option<crate::backend::types::ReadRouting>>,
    /// The ORDER BY the last read resolved to.
    ///
    /// `execute_with_projection` used to drop its `order_by` on the floor and
    /// call `execute_where_query` with `None`, so the mock could not have
    /// witnessed an ordering even if something had recorded it — a test
    /// asserting on the sort would have been green against an engine that
    /// emitted none (#1284).
    pub captured_order_by:         std::sync::Mutex<Option<Vec<OrderByClause>>>,
    pub captured_aggregate_sql:    std::sync::Mutex<Option<String>>,
    pub captured_aggregate_params: std::sync::Mutex<Option<Vec<serde_json::Value>>>,
    /// Rows the row-shaped read returns (#1351).
    pub mock_row_results:          Vec<Vec<crate::backend::types::ColumnValue>>,
    /// What the last row-shaped read asked the adapter for.
    pub captured_row_read:         std::sync::Mutex<Option<CapturedRowRead>>,
    /// The composed read (`?select=` embedding) handed to the adapter, answered with
    /// `mock_results` — which a composed-read test therefore fills with composed rows.
    pub captured_composed:         std::sync::Mutex<Option<crate::backend::ComposedLevel>>,
    /// The projection hint the last projected read carried.
    pub captured_projection:       std::sync::Mutex<Option<crate::schema::SqlProjectionHint>>,
    /// The source the last projected read named, with its function arguments.
    pub captured_source:           std::sync::Mutex<Option<CapturedSource>>,
    /// Whether the last projected read was handed a `Decimal` shape to parse its rows with.
    pub captured_decimals:         std::sync::Mutex<Option<bool>>,
    /// What `supports_composed_reads` answers; `true` unless built
    /// [`without_composed_reads`](Self::without_composed_reads).
    pub composes_reads:            bool,
    /// The address of the projection hint each projected read carried, in call order.
    pub projection_addresses:      std::sync::Mutex<Vec<usize>>,
    /// Holds each projected read until this many are in flight, when set by
    /// [`with_rendezvous`](Self::with_rendezvous).
    pub rendezvous:                Option<tokio::sync::Barrier>,
    /// The read-your-writes principal each read ran in the scope of, in call order.
    pub pin_principals:            std::sync::Mutex<Vec<Option<u64>>>,
    /// The session variables each projected read carried, in call order.
    pub projected_session_vars:    std::sync::Mutex<Vec<Vec<(String, String)>>>,
    /// A projected read naming one `id` in its filter answers only the rows holding it,
    /// when set by [`answering_by_id`](Self::answering_by_id).
    pub answers_by_id:             bool,
}

/// The arguments a row-shaped read reached the adapter with (#1351).
///
/// Records the **lowered** call — the `Option<&str>` pair the column-shaped
/// adapter methods take — because that is where a gate that did not run becomes
/// visible: an uncapped limit, an absent RLS predicate, or a column the caller
/// may not read are all arguments, not return values.
#[derive(Debug, Clone)]
pub struct CapturedRowRead {
    pub view:         String,
    /// Column names, in the order the read projected them.
    pub columns:      Vec<String>,
    pub where_clause: Option<WhereClause>,
    pub order_by:     Option<String>,
    pub limit:        Option<u32>,
    pub offset:       Option<u32>,
    pub session_vars: Vec<(String, String)>,
}

impl CapturingMockAdapter {
    pub fn new(mock_results: Vec<JsonbValue>) -> Self {
        Self {
            mock_results,
            mock_aggregate_rows: Vec::new(),
            captured_where: std::sync::Mutex::new(None),
            captured_limit: std::sync::Mutex::new(None),
            captured_offset: std::sync::Mutex::new(None),
            captured_relay_forward: std::sync::Mutex::new(None),
            captured_routing: std::sync::Mutex::new(None),
            captured_order_by: std::sync::Mutex::new(None),
            captured_aggregate_sql: std::sync::Mutex::new(None),
            captured_aggregate_params: std::sync::Mutex::new(None),
            mock_row_results: Vec::new(),
            captured_row_read: std::sync::Mutex::new(None),
            captured_composed: std::sync::Mutex::new(None),
            captured_projection: std::sync::Mutex::new(None),
            captured_source: std::sync::Mutex::new(None),
            captured_decimals: std::sync::Mutex::new(None),
            composes_reads: true,
            projection_addresses: std::sync::Mutex::new(Vec::new()),
            rendezvous: None,
            pin_principals: std::sync::Mutex::new(Vec::new()),
            projected_session_vars: std::sync::Mutex::new(Vec::new()),
            answers_by_id: false,
        }
    }

    /// The same double, answering a projected read whose filter names one `id` with the
    /// rows holding that `id` only: a store of rows read one by one.
    #[must_use]
    pub const fn answering_by_id(mut self) -> Self {
        self.answers_by_id = true;
        self
    }

    /// The same double, holding each projected read until `reads` of them are in flight
    /// at once, so whatever each carries is alive at the same time.
    #[must_use]
    pub fn with_rendezvous(mut self, reads: usize) -> Self {
        self.rendezvous = Some(tokio::sync::Barrier::new(reads));
        self
    }

    /// The same double, claiming no composed-read capability — an adapter like the wire
    /// backend, which serves plain reads and cannot compose.
    #[must_use]
    pub fn without_composed_reads(mut self) -> Self {
        self.composes_reads = false;
        self
    }

    /// Rows for the parameterized-aggregate path (the federation `_entities` read).
    ///
    /// Each row is a flat column→value map, exactly what
    /// `DatabaseEntityResolver::project_results` matches against a representation's
    /// key fields.
    ///
    /// Its only caller is the `entities_authz` test module, which is
    /// `#[cfg(feature = "federation")]` — so in a build without that feature the method
    /// genuinely has no caller and `-D dead-code` is right to say so. Allowed there and
    /// **only** there, rather than with a blanket `#[allow(dead_code)]`, so the lint still
    /// fires if the federation-enabled caller ever disappears.
    #[cfg_attr(not(feature = "federation"), allow(dead_code))]
    #[must_use]
    pub fn with_aggregate_rows(
        mut self,
        rows: Vec<std::collections::HashMap<String, serde_json::Value>>,
    ) -> Self {
        self.mock_aggregate_rows = rows;
        self
    }

    pub fn captured_where(&self) -> Option<WhereClause> {
        self.captured_where.lock().unwrap().clone()
    }

    pub fn captured_limit(&self) -> Option<u32> {
        *self.captured_limit.lock().unwrap()
    }

    pub fn captured_offset(&self) -> Option<u32> {
        *self.captured_offset.lock().unwrap()
    }

    pub fn captured_relay_forward(&self) -> Option<bool> {
        *self.captured_relay_forward.lock().unwrap()
    }

    pub fn captured_order_by(&self) -> Option<Vec<OrderByClause>> {
        self.captured_order_by.lock().unwrap().clone()
    }

    pub fn captured_aggregate_sql(&self) -> Option<String> {
        self.captured_aggregate_sql.lock().unwrap().clone()
    }

    #[allow(dead_code)] // Reason: available for future aggregate RLS param verification tests
    pub fn captured_aggregate_params(&self) -> Option<Vec<serde_json::Value>> {
        self.captured_aggregate_params.lock().unwrap().clone()
    }

    /// Rows for the row-shaped read (#1351).
    #[must_use]
    pub fn with_row_results(mut self, rows: Vec<Vec<crate::backend::types::ColumnValue>>) -> Self {
        self.mock_row_results = rows;
        self
    }

    /// What the last row-shaped read asked for, or `None` if none reached the
    /// adapter — which is the assertion a gate that refuses before dispatch needs.
    pub fn captured_row_read(&self) -> Option<CapturedRowRead> {
        self.captured_row_read.lock().unwrap().clone()
    }

    pub fn captured_composed(&self) -> Option<crate::backend::ComposedLevel> {
        self.captured_composed.lock().unwrap().clone()
    }

    pub fn captured_source(&self) -> Option<CapturedSource> {
        self.captured_source.lock().unwrap().clone()
    }

    /// Whether the last projected read was handed a `Decimal` shape; `None` before one.
    pub fn captured_decimals(&self) -> Option<bool> {
        *self.captured_decimals.lock().unwrap()
    }
}

// Reason: DatabaseAdapter is defined with #[async_trait]; all implementations must match
// async_trait: dyn-dispatch required; remove when RTN + Send is stable (RFC 3425)
#[async_trait]
impl DatabaseAdapter for CapturingMockAdapter {
    // A test double: the session variables a read carries are accepted (#1115).
    fn applies_session_variables(&self) -> bool {
        true
    }

    async fn execute_with_projection(
        &self,
        view: &str,
        projection: Option<&crate::schema::SqlProjectionHint>,
        where_clause: Option<&WhereClause>,
        limit: Option<u32>,
        offset: Option<u32>,
        order_by: Option<&[OrderByClause]>,
    ) -> Result<Vec<JsonbValue>> {
        *self.captured_projection.lock().unwrap() = projection.cloned();
        if let Some(hint) = projection {
            self.projection_addresses
                .lock()
                .unwrap()
                .push(std::ptr::from_ref(hint) as usize);
        }
        if let Some(rendezvous) = &self.rendezvous {
            rendezvous.wait().await;
        }
        self.execute_where_query(view, where_clause, limit, offset, order_by).await
    }

    async fn execute_where_query(
        &self,
        _view: &str,
        where_clause: Option<&WhereClause>,
        limit: Option<u32>,
        offset: Option<u32>,
        order_by: Option<&[OrderByClause]>,
    ) -> Result<Vec<JsonbValue>> {
        self.pin_principals
            .lock()
            .unwrap()
            .push(fraiseql_db::scoped_write_pin_principal());
        *self.captured_where.lock().unwrap() = where_clause.cloned();
        *self.captured_limit.lock().unwrap() = limit;
        *self.captured_offset.lock().unwrap() = offset;
        *self.captured_order_by.lock().unwrap() = order_by.map(<[OrderByClause]>::to_vec);
        Ok(self.mock_results.clone())
    }

    fn supports_composed_reads(&self) -> bool {
        self.composes_reads
    }

    async fn execute_with_projection_arc_with_session(
        &self,
        request: &crate::backend::ProjectionRequest<'_>,
        session_vars: &[(&str, &str)],
        routing: crate::backend::types::ReadRouting,
    ) -> Result<std::sync::Arc<Vec<JsonbValue>>> {
        self.projected_session_vars
            .lock()
            .unwrap()
            .push(session_vars.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect());
        if self.answers_by_id {
            if let Some(id) = request.where_clause.and_then(named_id) {
                *self.captured_where.lock().unwrap() = request.where_clause.cloned();
                let rows = self.mock_results.iter().filter(|row| row.as_value()["id"] == *id);
                return Ok(std::sync::Arc::new(rows.cloned().collect()));
            }
        }
        *self.captured_routing.lock().unwrap() = Some(routing);
        *self.captured_decimals.lock().unwrap() = Some(request.decimals.is_some());
        *self.captured_source.lock().unwrap() = Some(CapturedSource {
            view: request.view.to_string(),
            args: request.source_args.map(<[serde_json::Value]>::to_vec),
        });
        // The trait's default refuses a function source; this double answers it as it
        // answers a relation, so a test sees what the executor asked for.
        self.execute_with_projection(
            request.view,
            request.projection,
            request.where_clause,
            request.limit,
            request.offset,
            request.order_by,
        )
        .await
        .map(std::sync::Arc::new)
    }

    async fn execute_composed_with_session(
        &self,
        read: &crate::backend::ComposedLevel,
        _session_vars: &[(&str, &str)],
        _routing: crate::backend::types::ReadRouting,
    ) -> Result<std::sync::Arc<Vec<JsonbValue>>> {
        *self.captured_composed.lock().unwrap() = Some(read.clone());
        Ok(std::sync::Arc::new(self.mock_results.clone()))
    }

    async fn health_check(&self) -> Result<()> {
        Ok(())
    }

    fn database_type(&self) -> DatabaseType {
        DatabaseType::PostgreSQL
    }

    fn pool_metrics(&self) -> PoolMetrics {
        PoolMetrics {
            total_connections:  1,
            active_connections: 0,
            idle_connections:   1,
            waiting_requests:   0,
        }
    }

    async fn execute_raw_query(
        &self,
        _sql: &str,
    ) -> Result<Vec<std::collections::HashMap<String, serde_json::Value>>> {
        Ok(vec![])
    }

    /// Records the row-shaped read (#1351).
    ///
    /// Both arms are recorded, and the session variables distinguish them: an
    /// engine that called the session-free method would be witnessed here with an
    /// empty `session_vars`, so a test asserting the variables travelled fails
    /// rather than passing against a read that silently dropped them.
    async fn execute_row_query(
        &self,
        view_name: &str,
        columns: &[crate::backend::types::ColumnSpec],
        where_clause: Option<&WhereClause>,
        order_by: Option<&str>,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<Vec<Vec<crate::backend::types::ColumnValue>>> {
        *self.captured_row_read.lock().unwrap() = Some(CapturedRowRead {
            view: view_name.to_string(),
            columns: columns.iter().map(|c| c.name.clone()).collect(),
            where_clause: where_clause.cloned(),
            order_by: order_by.map(str::to_string),
            limit,
            offset,
            session_vars: Vec::new(),
        });
        Ok(self.mock_row_results.clone())
    }

    async fn execute_row_query_with_session(
        &self,
        view_name: &str,
        columns: &[crate::backend::types::ColumnSpec],
        where_clause: Option<&WhereClause>,
        order_by: Option<&str>,
        limit: Option<u32>,
        offset: Option<u32>,
        session_vars: &[(&str, &str)],
    ) -> Result<Vec<Vec<crate::backend::types::ColumnValue>>> {
        *self.captured_row_read.lock().unwrap() = Some(CapturedRowRead {
            view: view_name.to_string(),
            columns: columns.iter().map(|c| c.name.clone()).collect(),
            where_clause: where_clause.cloned(),
            order_by: order_by.map(str::to_string),
            limit,
            offset,
            session_vars: session_vars
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
        });
        Ok(self.mock_row_results.clone())
    }

    async fn execute_parameterized_aggregate(
        &self,
        sql: &str,
        params: &[serde_json::Value],
    ) -> Result<Vec<std::collections::HashMap<String, serde_json::Value>>> {
        *self.captured_aggregate_sql.lock().unwrap() = Some(sql.to_string());
        *self.captured_aggregate_params.lock().unwrap() = Some(params.to_vec());
        Ok(self.mock_aggregate_rows.clone())
    }

    async fn execute_parameterized_aggregate_with_session(
        &self,
        sql: &str,
        params: &[serde_json::Value],
        _session_vars: &[(&str, &str)],
        _routing: crate::backend::types::ReadRouting,
    ) -> Result<Vec<std::collections::HashMap<String, serde_json::Value>>> {
        // Delegate so SQL/params capture stays identical to the non-session path.
        self.execute_parameterized_aggregate(sql, params).await
    }
}

// Writes answer no rows; they are put to the gate, as the PostgreSQL adapter puts the
// function's rows to it before its transaction ends.
// async_trait: dyn-dispatch required; remove when RTN + Send is stable (RFC 3425)
#[async_trait]
impl Writer for CapturingMockAdapter {
    async fn execute_write(
        &self,
        _request: &WriteRequest<'_>,
        gate: MutationRowGate<'_>,
    ) -> Result<Vec<std::collections::HashMap<String, serde_json::Value>>> {
        let rows = Vec::new();
        gate(&rows)?;
        Ok(rows)
    }

    async fn execute_writes(
        &self,
        requests: &[WriteRequest<'_>],
        gate: BatchRowGate<'_>,
    ) -> Result<Vec<Vec<std::collections::HashMap<String, serde_json::Value>>>> {
        each_write(self, requests, gate).await
    }
}

/// Mock database adapter for testing.
///
/// Supports both uniform mode (same results for every view) and per-view mode
/// (`with_view()` builder) so tests can verify correct query routing.
pub struct MockAdapter {
    /// Default results returned for any view that has no specific override.
    pub mock_results:        Vec<JsonbValue>,
    /// Per-view result overrides. When present, `execute_where_query` returns
    /// these instead of `mock_results`, enabling routing-correctness tests.
    pub view_responses:      std::collections::HashMap<String, Vec<JsonbValue>>,
    /// Every statement that reached `execute_raw_query`, in order.
    ///
    /// Recorded so a test asserting that something was *refused* can witness that
    /// nothing ran, rather than inferring it from the returned error — an error and
    /// an executed statement are not mutually exclusive.
    pub captured_raw_sql:    std::sync::Mutex<Vec<String>>,
    /// For every read served, the heap address of the first row's `name` string in the rows
    /// handed over. A test compares it with the response's to tell a value moved into the
    /// response from one cloned into it (#1556).
    pub served_name_buffers: std::sync::Mutex<Vec<usize>>,
    /// Views whose read fails with a database error carrying the given text. An aggregate
    /// statement naming one of them fails the same way.
    pub failing_views:       std::collections::HashMap<String, String>,
    /// Rows every aggregate statement answers.
    pub aggregate_rows:      Vec<std::collections::HashMap<String, serde_json::Value>>,
    /// Every aggregate statement that reached the adapter, in order.
    pub aggregate_sql:       std::sync::Mutex<Vec<String>>,
}

impl MockAdapter {
    /// Uniform mode: all views return the same results.
    pub fn new(mock_results: Vec<JsonbValue>) -> Self {
        Self {
            mock_results,
            view_responses: std::collections::HashMap::new(),
            captured_raw_sql: std::sync::Mutex::new(Vec::new()),
            served_name_buffers: std::sync::Mutex::new(Vec::new()),
            failing_views: std::collections::HashMap::new(),
            aggregate_rows: Vec::new(),
            aggregate_sql: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Every aggregate statement answers `rows`.
    #[must_use]
    pub fn with_aggregate_rows(mut self, rows: Vec<serde_json::Value>) -> Self {
        self.aggregate_rows = rows
            .into_iter()
            .map(|row| serde_json::from_value(row).expect("an aggregate row is an object"))
            .collect();
        self
    }

    /// The aggregate statements that reached the adapter, in order.
    pub fn aggregate_statements(&self) -> Vec<String> {
        self.aggregate_sql.lock().unwrap().clone()
    }

    /// A read of `view` fails with a database error whose text is `message`.
    pub fn with_failing_view(mut self, view: &str, message: &str) -> Self {
        self.failing_views.insert(view.to_string(), message.to_string());
        self
    }

    /// The statements `execute_raw_query` saw, in order.
    pub fn raw_sql(&self) -> Vec<String> {
        self.captured_raw_sql.lock().unwrap().clone()
    }

    /// Per-view mode builder: register a specific result set for a named view.
    pub fn with_view(mut self, view: &str, results: Vec<JsonbValue>) -> Self {
        self.view_responses.insert(view.to_string(), results);
        self
    }
}

// Reason: DatabaseAdapter is defined with #[async_trait]; all implementations must match
// its transformed method signatures to satisfy the trait contract
// async_trait: dyn-dispatch required; remove when RTN + Send is stable (RFC 3425)
#[async_trait]
impl DatabaseAdapter for MockAdapter {
    // A test double: the session variables a read carries are accepted (#1115).
    fn applies_session_variables(&self) -> bool {
        true
    }

    async fn execute_with_projection(
        &self,
        view: &str,
        _projection: Option<&crate::schema::SqlProjectionHint>,
        where_clause: Option<&WhereClause>,
        limit: Option<u32>,
        _offset: Option<u32>,
        _order_by: Option<&[OrderByClause]>,
    ) -> Result<Vec<JsonbValue>> {
        // Fall back to standard query for tests
        self.execute_where_query(view, where_clause, limit, None, None).await
    }

    async fn execute_where_query(
        &self,
        view: &str,
        _where_clause: Option<&WhereClause>,
        _limit: Option<u32>,
        _offset: Option<u32>,
        _order_by: Option<&[OrderByClause]>,
    ) -> Result<Vec<JsonbValue>> {
        if let Some(message) = self.failing_views.get(view) {
            return Err(crate::error::FraiseQLError::database(message.clone()));
        }
        // Return per-view override if registered, otherwise fall back to uniform results.
        let rows = self.view_responses.get(view).unwrap_or(&self.mock_results).clone();
        if let Some(name) = rows.first().and_then(|row| row.as_value()["name"].as_str()) {
            self.served_name_buffers.lock().unwrap().push(name.as_ptr() as usize);
        }
        Ok(rows)
    }

    async fn health_check(&self) -> Result<()> {
        Ok(())
    }

    fn database_type(&self) -> DatabaseType {
        DatabaseType::PostgreSQL
    }

    fn pool_metrics(&self) -> PoolMetrics {
        PoolMetrics {
            total_connections:  1,
            active_connections: 0,
            idle_connections:   1,
            waiting_requests:   0,
        }
    }

    async fn execute_raw_query(
        &self,
        sql: &str,
    ) -> Result<Vec<std::collections::HashMap<String, serde_json::Value>>> {
        self.captured_raw_sql.lock().unwrap().push(sql.to_string());
        Ok(vec![])
    }

    async fn execute_parameterized_aggregate(
        &self,
        sql: &str,
        _params: &[serde_json::Value],
    ) -> Result<Vec<std::collections::HashMap<String, serde_json::Value>>> {
        self.aggregate_sql.lock().unwrap().push(sql.to_string());
        if let Some(message) = self
            .failing_views
            .iter()
            .find(|(view, _)| sql.contains(view.as_str()))
            .map(|(_, m)| m)
        {
            return Err(crate::error::FraiseQLError::database(message.clone()));
        }
        Ok(self.aggregate_rows.clone())
    }
}

// Writes answer no rows; they are put to the gate, as the PostgreSQL adapter puts the
// function's rows to it before its transaction ends.
// async_trait: dyn-dispatch required; remove when RTN + Send is stable (RFC 3425)
#[async_trait]
impl Writer for MockAdapter {
    async fn execute_write(
        &self,
        _request: &WriteRequest<'_>,
        gate: MutationRowGate<'_>,
    ) -> Result<Vec<std::collections::HashMap<String, serde_json::Value>>> {
        let rows = Vec::new();
        gate(&rows)?;
        Ok(rows)
    }

    async fn execute_writes(
        &self,
        requests: &[WriteRequest<'_>],
        gate: BatchRowGate<'_>,
    ) -> Result<Vec<Vec<std::collections::HashMap<String, serde_json::Value>>>> {
        each_write(self, requests, gate).await
    }
}

/// Relay dispatch over the mock, so a test can build a relay-capable executor.
///
/// Returns an empty page: the tests that need this are about whether relay dispatch
/// is *present*, not about what it pages over.
impl RelayDatabaseAdapter for MockAdapter {
    fn execute_relay_page<'a>(
        &'a self,
        _view: &'a str,
        _cursor_column: &'a str,
        _after: Option<RelayCursor>,
        _before: Option<RelayCursor>,
        _limit: u32,
        _forward: bool,
        _where_clause: Option<&'a WhereClause>,
        _order_by: Option<&'a [OrderByClause]>,
        _include_total_count: bool,
    ) -> impl std::future::Future<Output = Result<RelayPageResult>> + Send + 'a {
        std::future::ready(Ok(RelayPageResult::new(Vec::new(), None)))
    }
}

/// Relay dispatch over the capturing mock: the page's predicate, its row count and its
/// direction are recorded where every other read's are, so a test can see what a connection
/// was scoped by and how much it asked for. The page itself is empty.
impl RelayDatabaseAdapter for CapturingMockAdapter {
    fn execute_relay_page<'a>(
        &'a self,
        _view: &'a str,
        _cursor_column: &'a str,
        _after: Option<RelayCursor>,
        _before: Option<RelayCursor>,
        limit: u32,
        forward: bool,
        where_clause: Option<&'a WhereClause>,
        _order_by: Option<&'a [OrderByClause]>,
        _include_total_count: bool,
    ) -> impl std::future::Future<Output = Result<RelayPageResult>> + Send + 'a {
        // Recorded when the page is requested; the executor awaits it at once.
        *self.captured_where.lock().unwrap() = where_clause.cloned();
        *self.captured_limit.lock().unwrap() = Some(limit);
        *self.captured_relay_forward.lock().unwrap() = Some(forward);
        std::future::ready(Ok(RelayPageResult::new(Vec::new(), None)))
    }
}

/// Read-only adapter: not a `Writer`, so an executor over it is built read-only and refuses
/// every mutation.
pub struct ReadOnlyMockAdapter;

// Reason: DatabaseAdapter is defined with #[async_trait]; all implementations must match
// its transformed method signatures to satisfy the trait contract
// async_trait: dyn-dispatch required; remove when RTN + Send is stable (RFC 3425)
#[async_trait]
impl DatabaseAdapter for ReadOnlyMockAdapter {
    // A test double: the session variables a read carries are accepted (#1115).
    fn applies_session_variables(&self) -> bool {
        true
    }

    async fn execute_with_projection(
        &self,
        view: &str,
        _projection: Option<&crate::schema::SqlProjectionHint>,
        where_clause: Option<&WhereClause>,
        limit: Option<u32>,
        _offset: Option<u32>,
        _order_by: Option<&[OrderByClause]>,
    ) -> Result<Vec<JsonbValue>> {
        self.execute_where_query(view, where_clause, limit, None, None).await
    }

    async fn execute_where_query(
        &self,
        _view: &str,
        _where_clause: Option<&WhereClause>,
        _limit: Option<u32>,
        _offset: Option<u32>,
        _order_by: Option<&[OrderByClause]>,
    ) -> Result<Vec<JsonbValue>> {
        Ok(vec![])
    }

    async fn health_check(&self) -> Result<()> {
        Ok(())
    }

    fn database_type(&self) -> DatabaseType {
        DatabaseType::PostgreSQL
    }

    fn pool_metrics(&self) -> PoolMetrics {
        PoolMetrics {
            total_connections:  1,
            active_connections: 0,
            idle_connections:   1,
            waiting_requests:   0,
        }
    }

    async fn execute_raw_query(
        &self,
        _sql: &str,
    ) -> Result<Vec<std::collections::HashMap<String, serde_json::Value>>> {
        Ok(vec![])
    }

    async fn execute_parameterized_aggregate(
        &self,
        _sql: &str,
        _params: &[serde_json::Value],
    ) -> Result<Vec<std::collections::HashMap<String, serde_json::Value>>> {
        Ok(vec![])
    }
}

/// Make each of `type_names` a Node type as the compiler writes one: a Relay type that
/// implements the declared `Node` interface. The schema then publishes `node(id:)`, and a
/// lookup can name those types and no others.
pub fn declare_node_types(schema: &mut CompiledSchema, type_names: &[&str]) {
    for ty in schema.types.iter_mut().filter(|t| type_names.contains(&t.name.as_str())) {
        ty.relay = true;
        if !ty.implements.iter().any(|i| i == "Node") {
            ty.implements.push("Node".to_string());
        }
    }
    if schema.find_interface("Node").is_none() {
        schema.interfaces.push(
            crate::schema::InterfaceDefinition::new("Node").with_field(
                crate::schema::FieldDefinition::new("id", crate::schema::FieldType::Id),
            ),
        );
    }
}

pub fn test_schema() -> CompiledSchema {
    let mut schema = CompiledSchema::new();
    schema.queries.push(QueryDefinition {
        function: None,

        requires_actor:      Vec::new(),
        returns_count:       false,
        name:                "users".to_string(),
        return_type:         "User".to_string(),
        returns_list:        true,
        nullable:            false,
        arguments:           Vec::new(),
        sql_source:          Some("v_user".to_string()),
        sql_source_kind:     crate::schema::SourceKind::Relation,
        description:         None,
        // The fixtures built on this schema paginate and filter (`users(limit: 100)`),
        // and since #1154 an argument the query does not accept is a validation error
        // rather than a silently dropped one — so the fixture has to declare the
        // auto-wired surface it is exercised through.
        auto_params:         AutoParams::all(),
        deprecation:         None,
        jsonb_column:        "data".to_string(),
        relay:               false,
        relay_cursor_column: None,
        relay_cursor_type:   CursorType::default(),
        inject_params:       IndexMap::default(),
        read_routing:        crate::backend::types::ReadRouting::default(),
        cache_ttl_seconds:   None,
        additional_views:    vec![],
        requires_role:       None,
        expose:              crate::schema::OperationAudience::Public,
        rest_path:           None,
        rest_method:         None,
        rest_stream:         false,
        native_columns:      std::collections::BTreeMap::new(),
        // #1303: what `SchemaConverter::resolve_pagination_order` gives this exact
        // shape — a paginating list query with no authored override — from a compile
        // with no `--database`. Left at `None` this fixture would describe a route
        // the compiler cannot emit, and, worse, the *pre-fix* route: every test built
        // on it would go on asserting the unordered behaviour after the defect was
        // fixed, and the suite would not move when the bug did.
        pagination_order:    Some(crate::schema::PaginationOrder::Identity),
        where_bound:         Vec::new(),
    });
    schema
}

pub fn mock_user_results() -> Vec<JsonbValue> {
    vec![
        JsonbValue::new(serde_json::json!({"id": "1", "name": "Alice"})),
        JsonbValue::new(serde_json::json!({"id": "2", "name": "Bob"})),
    ]
}

/// The `id` a filter requires equal, at its top level or in a conjunction.
fn named_id(clause: &WhereClause) -> Option<&serde_json::Value> {
    match clause {
        WhereClause::Field {
            path,
            operator: fraiseql_db::WhereOperator::Eq,
            value,
        } if path.len() == 1 && path[0] == "id" => Some(value),
        WhereClause::And(clauses) => clauses.iter().find_map(named_id),
        _ => None,
    }
}

/// `document`, a one-root operation written `{ root ... }` with no arguments, with each key
/// of `variables` declared as a `JSON` variable and written as the root's argument of that
/// name: `{ users { id } }` and `{"limit": 3}` give
/// `query($limit: JSON) { users(limit: $limit) { id } }`.
///
/// A root field's arguments are the ones the document writes, so a fixture that means a
/// variable to reach an argument writes it there.
///
/// # Panics
///
/// When `document` is not of that shape, or `variables` is not an object.
#[must_use]
pub fn writing_each_variable(document: &str, variables: &serde_json::Value) -> String {
    let names: Vec<&String> =
        variables.as_object().expect("an object of variables").keys().collect();
    if names.is_empty() {
        return document.to_string();
    }
    let body = document.trim_start().strip_prefix('{').expect("a document `{ root ... }`");
    let body = body.trim_start();
    let end = body.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(body.len());
    let (root, rest) = body.split_at(end);
    assert!(
        !rest.trim_start().starts_with('('),
        "the root writes no arguments yet: {document}"
    );
    let declared: Vec<String> = names.iter().map(|n| format!("${n}: JSON")).collect();
    let written: Vec<String> = names.iter().map(|n| format!("{n}: ${n}")).collect();
    format!("query({}) {{ {root}({}){rest}", declared.join(", "), written.join(", "))
}
