//! gRPC request handler — translates protobuf requests into engine reads and
//! encodes the resulting rows back to protobuf.
//!
//! The handler accepts a decoded [`prost_reflect::DynamicMessage`], lifts its
//! filter and pagination fields into the argument map the engine takes, and calls
//! [`execute_grpc_read`] — which resolves through the same chokepoint every other
//! read uses (#1351). It then maps the returned [`ColumnValue`] rows into a
//! protobuf response message.
//!
//! It used to compose a `WHERE` clause itself and call the adapter's row query
//! directly. That made gRPC a second read implementation, and the gates it did not
//! reach were the ones every other transport had.

use std::collections::HashMap;

use fraiseql_core::{
    db::{
        dialect::RowViewColumnType,
        types::{ColumnSpec, ColumnValue},
    },
    schema::{CompiledSchema, FieldType, TypeDefinition},
    security::SecurityContext,
};
use fraiseql_error::FraiseQLError;
use prost_reflect::{
    DynamicMessage, FieldDescriptor, Kind, MessageDescriptor, ReflectMessage, Value,
};
use tracing::{debug, warn};

/// Maximum number of rows returned by a single gRPC query (safety limit).
const MAX_GRPC_RESULT_ROWS: u32 = 10_000;

/// Default row limit when the client does not specify one.
const DEFAULT_GRPC_LIMIT: u32 = 100;

// ---------------------------------------------------------------------------
// RPC operation metadata
// ---------------------------------------------------------------------------

/// Distinguishes query RPCs (row-shaped view reads) from mutation RPCs
/// (database function calls).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum RpcKind {
    /// A read query against a row-shaped view (`vr_*`).
    Query {
        /// Row-shaped view name (e.g., `"vr_user"`).

        /// Whether this RPC returns a list.
        returns_list:   bool,
        /// Column specs for the row-shaped view.
        columns:        Vec<ColumnSpec>,
        /// Inner row message descriptor (the repeated element for list queries,
        /// or the single message for get queries).
        row_descriptor: MessageDescriptor,
    },
    /// A server-streaming query against a row-shaped view (`vr_*`).
    ///
    /// Used for list queries when the descriptor marks the RPC as
    /// `server_streaming`. Rows are fetched in batches and streamed
    /// individually as gRPC frames.
    ServerStream {
        /// Row-shaped view name (e.g., `"vr_user"`).

        /// Column specs for the row-shaped view.
        columns:        Vec<ColumnSpec>,
        /// Row message descriptor (the entity type, e.g., `User`).
        row_descriptor: MessageDescriptor,
    },
    /// A mutation that calls a database function through the engine's write path.
    Mutation {
        /// SQL function name (e.g., `"fn_create_user"`).
        function_name: String,
    },
}

/// Metadata for a single gRPC RPC method, resolved at startup.
#[derive(Debug, Clone)]
pub struct RpcOperation {
    /// Operation name in the compiled schema (query or mutation name).
    pub operation_name:      String,
    /// GraphQL type name (e.g., `"User"`).
    pub type_name:           String,
    /// What kind of RPC this is (query or mutation).
    pub kind:                RpcKind,
    /// Response message descriptor for encoding results.
    pub response_descriptor: MessageDescriptor,
}

/// Maps gRPC method names (e.g., `"/fraiseql.v1.FraiseQLService/ListUsers"`)
/// to their resolved operation metadata.
pub type RpcDispatchTable = HashMap<String, RpcOperation>;

// ---------------------------------------------------------------------------
// Field type mapping
// ---------------------------------------------------------------------------

/// Map a GraphQL [`FieldType`] to a [`RowViewColumnType`] for column extraction.
///
/// Returns `None` for non-scalar types (Object, List, Interface, Union) that
/// cannot be directly represented as a single database column.
#[must_use]
pub const fn field_type_to_column_type(ft: &FieldType) -> Option<RowViewColumnType> {
    match ft {
        // Enums map to text (their string representation). A `Time` and a `LocalDateTime`
        // are read as the text their column holds, and held to their scalar's format by
        // `serve_temporal_values`. An `ID` is a string: a UUID, an integer's text, any text
        // the schema serves, as `serve_ids` serves it.
        FieldType::String
        | FieldType::Scalar(_)
        | FieldType::Time
        | FieldType::LocalDateTime
        | FieldType::Id
        | FieldType::Enum(_) => Some(RowViewColumnType::Text),
        FieldType::Decimal => Some(RowViewColumnType::Decimal),
        FieldType::Int => Some(RowViewColumnType::Int32),
        FieldType::BigInt => Some(RowViewColumnType::Int64),
        FieldType::Float => Some(RowViewColumnType::Float64),
        FieldType::Boolean => Some(RowViewColumnType::Boolean),
        FieldType::Uuid => Some(RowViewColumnType::Uuid),
        FieldType::DateTime => Some(RowViewColumnType::Timestamptz),
        FieldType::Date => Some(RowViewColumnType::Date),
        FieldType::Json => Some(RowViewColumnType::Json),
        // Types with no columnar representation: List, Object, Interface,
        // Union, Vector, BitVector — the vector kinds are searched, not
        // projected into the columnar view.
        _ => None,
    }
}

/// Build [`ColumnSpec`] list from a type definition's scalar fields.
#[must_use]
pub fn column_specs_from_type(type_def: &TypeDefinition) -> Vec<ColumnSpec> {
    type_def
        .fields
        .iter()
        .filter_map(|f| {
            field_type_to_column_type(&f.field_type).map(|ct| ColumnSpec {
                name:        f.name.to_string(),
                column_type: ct,
            })
        })
        .collect()
}

/// Which of `columns` the schema publishes non-null on `type_def` (#1522), positionally.
#[must_use]
pub fn non_null_columns(columns: &[ColumnSpec], type_def: &TypeDefinition) -> Vec<bool> {
    columns
        .iter()
        .map(|c| {
            type_def
                .fields
                .iter()
                .find(|f| f.name.as_str() == c.name)
                .is_some_and(|f| !f.published_nullable())
        })
        .collect()
}

/// For each of `columns`, positionally, the enum its field is typed as (#1580).
///
/// Such a column's stored value is served as its member's name, as GraphQL completion
/// serves it, and a value that is no member's refuses the row.
#[must_use]
pub fn enum_columns(
    columns: &[ColumnSpec],
    type_def: &TypeDefinition,
    schema: &CompiledSchema,
) -> Vec<Option<fraiseql_core::schema::EnumDefinition>> {
    columns
        .iter()
        .map(|c| {
            let field = type_def.fields.iter().find(|f| f.name.as_str() == c.name)?;
            let FieldType::Enum(name) = &field.field_type else {
                return None;
            };
            schema.find_enum(name).cloned()
        })
        .collect()
}

/// Serve each stored enum value of `row` as its member's name (#1580), in place.
///
/// A value that is no member's is refused (GraphQL § 3.9, worded as completion words it).
/// Protobuf carries no per-field error, so the row is refused, as a missing non-null is.
///
/// # Errors
///
/// The message naming the stored value, the field and how the enum's members are stored.
pub fn serve_enum_members(
    row: &mut [ColumnValue],
    enums: &[Option<fraiseql_core::schema::EnumDefinition>],
    columns: &[ColumnSpec],
    type_name: &str,
) -> Result<(), String> {
    for ((value, def), column) in row.iter_mut().zip(enums).zip(columns) {
        if let (ColumnValue::Text(stored), Some(def)) = (&mut *value, def) {
            let Some(member) = def.member_stored_as_text(stored) else {
                let field = format!("{type_name}.{}", column.name);
                return Err(def.not_a_member_message(&field));
            };
            *stored = member.to_string();
        }
    }
    Ok(())
}

/// For each of `columns`, positionally, its field's type when that is a temporal scalar.
///
/// A `DateTime`, `LocalDateTime`, `Date` or `Time`, whose stored value
/// [`serve_temporal_values`] holds to the scalar's format.
#[must_use]
pub fn temporal_columns(
    columns: &[ColumnSpec],
    type_def: &TypeDefinition,
) -> Vec<Option<FieldType>> {
    columns
        .iter()
        .map(|c| {
            let field = type_def.fields.iter().find(|f| f.name.as_str() == c.name)?;
            matches!(
                field.field_type,
                FieldType::DateTime | FieldType::LocalDateTime | FieldType::Date | FieldType::Time
            )
            .then(|| field.field_type.clone())
        })
        .collect()
}

/// Refuse `row` when a temporal column holds a value outside its scalar's format.
///
/// The rule and its words are completion's: GraphQL and REST refuse the same stored
/// values, naming the field and the stored value's kind, never the value. A value is served
/// as stored or refused, never rewritten: a `DateTime` without an offset is not read in any
/// zone. Protobuf carries no per-field error, so the row is refused, as a missing non-null
/// is.
///
/// # Errors
///
/// [`FraiseQLError::Internal`] carrying completion's message for the first such column.
pub fn serve_temporal_values(
    row: &[ColumnValue],
    temporals: &[Option<FieldType>],
    columns: &[ColumnSpec],
    type_name: &str,
) -> Result<(), FraiseQLError> {
    for ((value, field_type), column) in row.iter().zip(temporals).zip(columns) {
        let Some(field_type) = field_type else {
            continue;
        };
        let label = format!("{type_name}.{}", column.name);
        if let Some(message) =
            fraiseql_core::runtime::temporal_refusal(&label, field_type, &stored_json(value))
        {
            return Err(FraiseQLError::internal(message));
        }
    }
    Ok(())
}

/// For each of `columns`, positionally, whether its field is an `ID`, whose stored value
/// [`serve_ids`] serves as GraphQL serves it.
#[must_use]
pub fn id_columns(columns: &[ColumnSpec], type_def: &TypeDefinition) -> Vec<bool> {
    columns
        .iter()
        .map(|c| {
            type_def
                .fields
                .iter()
                .find(|f| f.name.as_str() == c.name)
                .is_some_and(|f| matches!(f.field_type, FieldType::Id))
        })
        .collect()
}

/// Serve each `ID` column of `row` as GraphQL completion serves it, in place: a string as
/// stored, an integer as its decimal text.
///
/// Any other kind is refused in completion's words, naming the field and the kind, never
/// the value. Protobuf carries no per-field error, so the row is refused.
///
/// # Errors
///
/// [`FraiseQLError::Internal`] carrying completion's message for the first such column.
pub fn serve_ids(
    row: &mut [ColumnValue],
    ids: &[bool],
    columns: &[ColumnSpec],
    type_name: &str,
) -> Result<(), FraiseQLError> {
    for ((value, id), column) in row.iter_mut().zip(ids).zip(columns) {
        if !*id {
            continue;
        }
        let label = format!("{type_name}.{}", column.name);
        match fraiseql_core::runtime::id_value(&label, &stored_json(value)) {
            Ok(None) => {},
            Ok(Some(text)) => *value = ColumnValue::Text(text),
            Err(message) => return Err(FraiseQLError::internal(message)),
        }
    }
    Ok(())
}

/// A column value as the JSON the row was decoded from, for completion's rules.
fn stored_json(value: &ColumnValue) -> serde_json::Value {
    match value {
        ColumnValue::Null => serde_json::Value::Null,
        ColumnValue::Boolean(b) => serde_json::Value::Bool(*b),
        ColumnValue::Int32(n) => serde_json::json!(n),
        ColumnValue::Int64(n) => serde_json::json!(n),
        ColumnValue::Float64(f) => serde_json::json!(f),
        ColumnValue::Json(text) => {
            serde_json::from_str(text).unwrap_or_else(|_| serde_json::Value::String(text.clone()))
        },
        ColumnValue::Text(s)
        | ColumnValue::Uuid(s)
        | ColumnValue::Timestamptz(s)
        | ColumnValue::Date(s)
        | ColumnValue::Decimal(s) => serde_json::Value::String(s.clone()),
    }
}

/// The refusal for a row holding `NULL` in a column the schema publishes non-null, or
/// `None` for a complete row (#1522).
///
/// Protobuf 3 has no `null`: an unset scalar reads as its default (`""`, `0`), so a
/// missing `name: String!` would reach the client as an empty name, indistinguishable from
/// one. The RPC is refused instead, naming the field.
#[must_use]
pub fn incomplete_row(
    row: &[ColumnValue],
    columns: &[ColumnSpec],
    non_null: &[bool],
    type_name: &str,
) -> Option<FraiseQLError> {
    row.iter()
        .zip(columns)
        .zip(non_null)
        .find(|((value, _), required)| **required && matches!(value, ColumnValue::Null))
        .map(|((_, column), _)| FraiseQLError::Internal {
            message: format!(
                "Cannot return null for non-nullable field {type_name}.{}: the stored value is \
                 missing.",
                column.name
            ),
            source:  None,
        })
}

// ---------------------------------------------------------------------------
// Filter extraction — protobuf message → WhereClause
// ---------------------------------------------------------------------------

/// Convert a protobuf [`Value`] to a [`serde_json::Value`] for WHERE clause
/// parameter binding.
pub(crate) fn proto_value_to_json(value: &Value) -> serde_json::Value {
    match value {
        Value::Bool(b) => serde_json::Value::Bool(*b),
        Value::I32(n) | Value::EnumNumber(n) => serde_json::json!(*n),
        Value::I64(n) => serde_json::json!(*n),
        Value::U32(n) => serde_json::json!(*n),
        Value::U64(n) => serde_json::json!(*n),
        Value::F32(f) => serde_json::json!(*f),
        Value::F64(f) => serde_json::json!(*f),
        Value::String(s) => serde_json::Value::String(s.clone()),
        Value::Bytes(b) => serde_json::Value::String(base64_encode(b)),
        Value::List(items) => {
            serde_json::Value::Array(items.iter().map(proto_value_to_json).collect())
        },
        Value::Map(entries) => {
            let obj: serde_json::Map<std::string::String, serde_json::Value> = entries
                .iter()
                .map(|(k, v)| (map_key_to_string(k), proto_value_to_json(v)))
                .collect();
            serde_json::Value::Object(obj)
        },
        Value::Message(inner) => dynamic_message_to_json(inner),
    }
}

/// Recursively recase every object key of a gRPC mutation arg to canonical
/// `snake_case` with the engine's acronym-aware
/// [`to_snake_case`](fraiseql_core::utils::to_snake_case), recursing into nested
/// objects and arrays; scalar values are returned untouched.
///
/// Applied to each arg in [`execute_grpc_mutation`] only under
/// [`NamingConvention::CamelCase`](fraiseql_core::schema::NamingConvention), so a
/// nested `input` message reaches the SQL function as `snake_case` (#456). Shares
/// `to_snake_case` with the read path, so writes round-trip exactly as reads
/// (`s3Key` → `s3_key`, `dns1Id` → `dns_1_id`).
pub(crate) fn recase_keys_to_snake(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.into_iter()
                .map(|(k, v)| (fraiseql_core::utils::to_snake_case(&k), recase_keys_to_snake(v)))
                .collect(),
        ),
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(recase_keys_to_snake).collect())
        },
        other => other,
    }
}

/// Encode bytes as base64 for JSON serialization.
fn base64_encode(bytes: &prost::bytes::Bytes) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Convert a protobuf map key to a string.
fn map_key_to_string(key: &prost_reflect::MapKey) -> String {
    match key {
        prost_reflect::MapKey::Bool(b) => b.to_string(),
        prost_reflect::MapKey::I32(n) => n.to_string(),
        prost_reflect::MapKey::I64(n) => n.to_string(),
        prost_reflect::MapKey::U32(n) => n.to_string(),
        prost_reflect::MapKey::U64(n) => n.to_string(),
        prost_reflect::MapKey::String(s) => s.clone(),
    }
}

/// Convert a dynamic protobuf message to a JSON value.
fn dynamic_message_to_json(msg: &DynamicMessage) -> serde_json::Value {
    // Use prost-reflect's serde serialization.
    serde_json::to_value(msg).unwrap_or(serde_json::Value::Null)
}

// ---------------------------------------------------------------------------
// Pagination extraction
// ---------------------------------------------------------------------------

/// Extract limit from the request message (capped at `MAX_GRPC_RESULT_ROWS`).
#[must_use]
pub fn extract_limit(msg: &DynamicMessage) -> u32 {
    for field_desc in msg.descriptor().fields() {
        if field_desc.name() == "limit" && msg.has_field(&field_desc) {
            let val = msg.get_field(&field_desc);
            if let Value::I32(n) = val.as_ref() {
                let n = u32::try_from(*n).unwrap_or(DEFAULT_GRPC_LIMIT);
                return n.min(MAX_GRPC_RESULT_ROWS);
            }
            if let Value::U32(n) = val.as_ref() {
                return (*n).min(MAX_GRPC_RESULT_ROWS);
            }
        }
    }
    DEFAULT_GRPC_LIMIT
}

/// Extract offset from the request message.
#[must_use]
pub fn extract_offset(msg: &DynamicMessage) -> Option<u32> {
    for field_desc in msg.descriptor().fields() {
        if field_desc.name() == "offset" && msg.has_field(&field_desc) {
            let val = msg.get_field(&field_desc);
            if let Value::I32(n) = val.as_ref() {
                return u32::try_from(*n).ok();
            }
            if let Value::U32(n) = val.as_ref() {
                return Some(*n);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Query execution
// ---------------------------------------------------------------------------

/// Build the engine argument map for a gRPC read (#1351).
///
/// The protobuf request carries the client's filter and pagination as top-level
/// message fields. The engine reads them from
/// [`QueryMatch::arguments`](fraiseql_core::runtime::QueryMatch::arguments) in the
/// same shape a GraphQL document or a REST query string produces, so converting
/// here — rather than composing a `WhereClause` directly, as this arm used to —
/// is what lets a gRPC read resolve through the chokepoint every other read uses.
///
/// One consequence is deliberate: a filter on a query compiled with
/// `where_clause = false` is now **refused** rather than applied. The operator
/// turned the client-facing filter surface off; this arm used to apply it anyway.
#[must_use]
pub fn read_arguments(
    msg: &DynamicMessage,
    type_def: &TypeDefinition,
    returns_list: bool,
) -> HashMap<String, serde_json::Value> {
    let mut arguments = HashMap::new();

    let mut filters = serde_json::Map::new();
    for field_desc in msg.descriptor().fields() {
        let field_name = field_desc.name();
        if matches!(field_name, "limit" | "offset" | "order_by") {
            continue;
        }
        if type_def.find_field(field_name).is_none() || !msg.has_field(&field_desc) {
            continue;
        }
        let value = msg.get_field(&field_desc);
        filters.insert(
            field_name.to_string(),
            serde_json::json!({ "eq": proto_value_to_json(&value) }),
        );
    }
    if !filters.is_empty() {
        arguments.insert("where".to_string(), serde_json::Value::Object(filters));
    }

    // A `Get` RPC answers a single row; a `List` RPC answers a page.
    //
    // The requested page travels unclamped. `extract_limit` caps at
    // `MAX_GRPC_RESULT_ROWS`, which is a transport-local number the operator never
    // wrote; the compiled `[validation] max_page_size` is the one they did, and it
    // is the engine's to enforce (#421) — refusing an over-large page rather than
    // silently serving a smaller one than was asked for.
    let limit = if returns_list { extract_limit(msg) } else { 1 };
    arguments.insert("limit".to_string(), serde_json::json!(limit));

    if let Some(offset) = extract_offset(msg) {
        arguments.insert("offset".to_string(), serde_json::json!(offset));
    }
    if let Some((field, direction)) = extract_order_by_pair(msg, type_def) {
        arguments.insert("orderBy".to_string(), order_by_argument(&field, &direction));
    }

    arguments
}

/// The `orderBy` argument that sorts by `field` in `direction`: one `{field, direction}` key.
#[must_use]
pub fn order_by_argument(field: &str, direction: &str) -> serde_json::Value {
    serde_json::json!([{ "field": field, "direction": direction }])
}

/// Extract `order_by` as a `(field, direction)` pair.
///
/// The engine takes the ordering as a `{field, direction}` key and validates the
/// field itself. The removed `extract_order_by` rendered a pre-quoted SQL fragment
/// instead — the shape the old self-built statement needed, and nothing else.
#[must_use]
pub fn extract_order_by_pair(
    msg: &DynamicMessage,
    type_def: &TypeDefinition,
) -> Option<(String, String)> {
    for field_desc in msg.descriptor().fields() {
        if field_desc.name() != "order_by" || !msg.has_field(&field_desc) {
            continue;
        }
        let val = msg.get_field(&field_desc);
        let Value::String(s) = val.as_ref() else {
            continue;
        };
        let mut parts = s.split_whitespace();
        let col_name = parts.next()?;
        if type_def.find_field(col_name).is_none() {
            warn!(column = %col_name, "gRPC order_by references unknown column — ignoring");
            return None;
        }
        let direction = parts
            .next()
            .filter(|d| d.eq_ignore_ascii_case("asc") || d.eq_ignore_ascii_case("desc"))
            .map_or("ASC", |d| {
                if d.eq_ignore_ascii_case("desc") {
                    "DESC"
                } else {
                    "ASC"
                }
            });
        return Some((col_name.to_string(), direction.to_string()));
    }
    None
}

/// Execute a gRPC read through the engine (#1351).
///
/// This arm used to build its own `WHERE` clause and call
/// [`DatabaseAdapter::execute_row_query`](fraiseql_core::db::traits::DatabaseAdapter::execute_row_query)
/// directly, which made gRPC a second read
/// implementation: the operation `Authorizer` (#422), the `requires_role` gate
/// (#1122), the actor allow-list (#966), the field gate (#423) and the compiled
/// page-size ceiling (#421) applied to every transport except this one. #1348
/// fixed the one gate reachable without moving the arm — the configured RLS
/// policy — and filed the rest as this.
///
/// The engine answers the row shape directly, so nothing round-trips through
/// GraphQL-shaped JSON on a transport chosen partly to avoid one.
///
/// Callers must encode with
/// [`RowRead::columns`](fraiseql_core::runtime::RowRead::columns), not with the `columns` passed
/// in: field-level RBAC (#886) can narrow them, and the values are positional.
///
/// # Errors
///
/// `FraiseQLError::Authorization` when the operation, the role gate, the actor
/// gate or a selected gated field is refused; `FraiseQLError::Validation` when an
/// argument does not parse, the page exceeds the compiled ceiling, or a policy has
/// no principal to evaluate for; `FraiseQLError::Database` on read failure.
// Reason: the streaming arm's twin (`build_streaming_body`), which takes the same
// arguments; the two arms stay parallel rather than one grouping them in a struct.
#[allow(clippy::too_many_arguments)]
pub async fn execute_grpc_read(
    executor: &fraiseql_core::runtime::Executor,
    query_name: &str,
    columns: &[ColumnSpec],
    returns_list: bool,
    request_msg: &DynamicMessage,
    type_def: &TypeDefinition,
    security_context: Option<&SecurityContext>,
    budget: &fraiseql_core::security::RequestBudget,
) -> Result<fraiseql_core::runtime::RowRead, FraiseQLError> {
    let query_match = grpc_query_match(
        executor.public_schema(),
        query_name,
        columns,
        returns_list,
        request_msg,
        type_def,
    )?;

    debug!(
        query = %query_name,
        columns = columns.len(),
        user_id = ?security_context.map(|c| &c.user_id),
        "Executing gRPC row read through the engine"
    );

    executor
        .execute_row_read(&query_match, None, security_context, columns, budget)
        .await
}

/// Build the [`QueryMatch`] a gRPC read resolves through.
///
/// The requested field set is the `ColumnSpec` list — there is no selection set
/// on the wire, so the projection *is* the selection. It must travel as one:
/// `QueryMatch::from_operation` puts the fields in `selections[0].nested_fields`,
/// which is where the `#423` gate and the field-RBAC classifier both read them.
/// Handing either an empty slice instead would be the permissive shape — the whole
/// entity, with no field authorization — which is exactly `#886`.
///
/// # Errors
///
/// `FraiseQLError::Validation` if the schema has no such query.
pub(super) fn grpc_query_match(
    schema: &CompiledSchema,
    query_name: &str,
    columns: &[ColumnSpec],
    returns_list: bool,
    request_msg: &DynamicMessage,
    type_def: &TypeDefinition,
) -> Result<fraiseql_core::runtime::QueryMatch, FraiseQLError> {
    let query_def = schema.find_query(query_name).cloned().ok_or_else(|| {
        FraiseQLError::validation(format!("Query '{query_name}' not found in schema"))
    })?;

    let fields: Vec<String> = columns.iter().map(|c| c.name.clone()).collect();
    let arguments = read_arguments(request_msg, type_def, returns_list);

    fraiseql_core::runtime::QueryMatch::from_operation(query_def, fields, arguments, Some(type_def))
        .and_then(|m| m.with_client_arguments(schema))
}

/// Execute a gRPC mutation by calling the database function.
///
/// Maps the mutation's result to a protobuf `MutationResponse`
/// message with `success`, `id`, and `error` fields.
///
/// # Errors
///
/// Returns `FraiseQLError::Database` on function call failure.
pub async fn execute_grpc_mutation(
    executor: &fraiseql_core::runtime::Executor,
    mutation_name: &str,
    request_msg: &DynamicMessage,
    recase_input_keys: bool,
    security_context: Option<&fraiseql_core::security::SecurityContext>,
    budget: &fraiseql_core::security::RequestBudget,
) -> Result<MutationResult, FraiseQLError> {
    // Charged before it runs, as the GraphQL mutation selecting what it returns is scored:
    // a mutation refused here writes nothing.
    budget.charge_cost(fraiseql_core::runtime::mutation_write_cost(
        executor.public_schema(),
        mutation_name,
    ))?;
    // #1330: this used to call `adapter.execute_function_call` directly, which
    // reached the database without passing `execute_mutation_impl` — the single
    // point every other write converges on. `requires_role`, `requires_actor`, the
    // `Authorizer`, selection-set and argument-name validation, the required-argument
    // check, `before:mutation` and the change-log write were all skipped, and
    // `requires_actor`'s own claim that "this chokepoint is why 'every transport' is
    // a fact rather than a claim" was false for exactly as long as that line existed.
    //
    // It also means arguments are bound **by name** now. The old path collected the
    // set fields into a positional `Vec` in protobuf field order and handed it
    // straight to the SQL function, so the binding was correct only while the
    // descriptor's field order matched the schema's argument order — a coincidence
    // nothing enforced, and one a renumbered proto field would break silently.
    let variables = grpc_mutation_variables(
        executor.public_schema(),
        mutation_name,
        request_msg,
        recase_input_keys,
    );

    debug!(
        mutation = %mutation_name,
        arg_count = variables.as_object().map_or(0, serde_json::Map::len),
        "Executing gRPC mutation through the chokepoint"
    );

    // The chokepoint validates the selection set (§ 5.3.1), and gRPC has none:
    // its response shape is the flat protobuf `MutationResponse`, not a GraphQL
    // document. Synthesise one from the mutation's **declared return type**, the
    // same choice REST makes — except built structurally rather than by formatting
    // field names into a string and reparsing them (#1331).
    // The same helper the REST write uses (#1331/#1352). It differs from the local one
    // this replaced in exactly one way that matters: it **never returns an empty set**.
    // The old `unwrap_or_default()` yielded `&[]` for an unknown mutation or a return
    // type with no scalar fields — and an empty selection set is the permissive shape,
    // so `project_entity` returns the whole entity and the #423 field authorizer
    // short-circuits with zero calls.
    let selections =
        fraiseql_core::runtime::mutation_return_selections(executor.public_schema(), mutation_name);

    let execution = executor
        .execute_mutation_as(
            mutation_name,
            Some(&variables),
            security_context,
            fraiseql_core::runtime::WriteSelections::new(&selections)?,
        )
        .await?;

    Ok(mutation_result_from_outcome(&execution.outcome))
}

/// Bind the request message's set fields to the mutation's **declared argument
/// names** (#1330).
///
/// Matched by name rather than by position: a protobuf field carries the
/// `snake_case` spelling of the argument, while a camelCase GraphQL surface declares
/// it in camelCase, so both spellings are accepted for each declared argument. A
/// field the mutation does not declare is dropped here rather than being passed
/// into whatever positional slot it happened to line up with.
fn grpc_mutation_variables(
    schema: &fraiseql_core::schema::CompiledSchema,
    mutation_name: &str,
    request_msg: &DynamicMessage,
    recase_input_keys: bool,
) -> serde_json::Value {
    let declared: Vec<String> = schema
        .find_mutation(mutation_name)
        .map_or_default(|m| m.arguments.iter().map(|a| a.name.clone()).collect());

    let mut out = serde_json::Map::new();
    for field in request_msg.descriptor().fields() {
        if !request_msg.has_field(&field) {
            continue;
        }
        // Object-valued args keep #456's key recasing: a nested `input` message
        // serializes with protobuf JSON names, and the SQL function reads
        // `payload->>'snake_field'`.
        let value = proto_value_to_json(request_msg.get_field(&field).as_ref());
        let value = if recase_input_keys {
            recase_keys_to_snake(value)
        } else {
            value
        };

        let proto_name = field.name();
        let matched = declared.iter().find(|name| {
            name.as_str() == proto_name || fraiseql_core::utils::to_snake_case(name) == proto_name
        });
        match matched {
            Some(name) => {
                out.insert(name.clone(), value);
            },
            // No declared argument answers to this field. Keeping the protobuf
            // spelling lets the chokepoint's own argument validation report it
            // rather than this function silently deciding.
            None => {
                out.insert(proto_name.to_string(), value);
            },
        }
    }
    serde_json::Value::Object(out)
}

/// Flatten the chokepoint's `mutation_response` envelope into the gRPC wire result.
///
/// gRPC's `MutationResponse{success, id, error}` **is** that envelope, which is why
/// this reads the envelope rather than the projection: on success the projection
/// carries the *entity*, whose `id` is the row's rather than the envelope's, and on
/// failure it carries only the error class, not the message a client shows.
///
/// A declined write (`succeeded = false`) is a completed call carrying a refusal,
/// not a transport error — a gRPC error status would tell the client the call
/// failed, which is a different thing and retried differently.
fn mutation_result_from_outcome(
    outcome: &fraiseql_core::runtime::mutation_result::MutationOutcome,
) -> MutationResult {
    use fraiseql_core::runtime::mutation_result::MutationOutcome;

    match outcome {
        MutationOutcome::Success { entity_id, .. } => MutationResult {
            success: true,
            id:      entity_id.clone(),
            error:   None,
        },
        MutationOutcome::Error { message, .. } => MutationResult {
            success: false,
            id:      None,
            error:   Some(message.clone()),
        },
        // `MutationOutcome` is `#[non_exhaustive]`, so this arm is required rather
        // than chosen. It reports **failure**: a variant added upstream is one this
        // build cannot interpret, and answering `success = true` to a write whose
        // outcome is unknown is the one answer that cannot be walked back.
        _ => MutationResult {
            success: false,
            id:      None,
            error:   Some("mutation outcome not recognised by this build".to_string()),
        },
    }
}

/// Result from a gRPC mutation, ready to be encoded as a `MutationResponse`.
#[derive(Debug)]
pub struct MutationResult {
    /// Whether the mutation succeeded.
    pub success: bool,
    /// Optional entity ID returned by the mutation.
    pub id:      Option<String>,
    /// Optional error message (when `success` is false).
    pub error:   Option<String>,
}

/// Encode a [`MutationResult`] into a protobuf response message.
///
/// Expects the response descriptor to have fields: `success` (bool),
/// `id` (optional string), `error` (optional string).
#[must_use]
pub fn encode_mutation_response(
    result: &MutationResult,
    response_desc: &MessageDescriptor,
) -> DynamicMessage {
    let mut msg = DynamicMessage::new(response_desc.clone());

    if let Some(field) = response_desc.get_field_by_name("success") {
        msg.set_field(&field, Value::Bool(result.success));
    }
    if let (Some(field), Some(id)) = (response_desc.get_field_by_name("id"), &result.id) {
        msg.set_field(&field, Value::String(id.clone()));
    }
    if let (Some(field), Some(err)) = (response_desc.get_field_by_name("error"), &result.error) {
        msg.set_field(&field, Value::String(err.clone()));
    }

    msg
}

// ---------------------------------------------------------------------------
// Response encoding — ColumnValue → protobuf DynamicMessage
// ---------------------------------------------------------------------------

/// Encode a single row of [`ColumnValue`]s into a protobuf [`DynamicMessage`].
///
/// Each column is mapped to the corresponding protobuf field by position (the
/// column specs and message fields are aligned by the proto generator).
///
/// # Errors
///
/// Returns [`FraiseQLError::Internal`] when a `Decimal` holds a value its decimal message
/// cannot carry: `NaN`, `Infinity` or `-Infinity`.
pub fn encode_row(
    row: &[ColumnValue],
    columns: &[ColumnSpec],
    row_desc: &MessageDescriptor,
) -> Result<DynamicMessage, FraiseQLError> {
    let mut msg = DynamicMessage::new(row_desc.clone());

    for (col_val, col_spec) in row.iter().zip(columns.iter()) {
        if let Some(field_desc) = row_desc.get_field_by_name(&col_spec.name) {
            let proto_val = match (col_val, field_desc.kind()) {
                (ColumnValue::Decimal(digits), Kind::Message(decimal)) => {
                    Some(decimal_message(&field_desc, &decimal, digits)?)
                },
                _ => column_value_to_proto(col_val),
            };
            if let Some(v) = proto_val {
                msg.try_set_field(&field_desc, v).map_err(|_| uncarried(&field_desc, col_val))?;
            }
            // If proto_val is None (ColumnValue::Null), we leave the field unset
            // which is proto3's default behavior for absent values.
        }
    }

    Ok(msg)
}

/// The refusal of a row holding, at `field`, a value of a kind the field cannot carry (a
/// number at a `string`, a string at an `int32`). It names the field, its declared kind and
/// the value's kind, never the value.
fn uncarried(field: &FieldDescriptor, value: &ColumnValue) -> FraiseQLError {
    let held = match value {
        ColumnValue::Int32(_) | ColumnValue::Int64(_) | ColumnValue::Float64(_) => "a number",
        ColumnValue::Boolean(_) => "a Boolean",
        ColumnValue::Json(_) => "a JSON value",
        ColumnValue::Null => "null",
        ColumnValue::Text(_)
        | ColumnValue::Uuid(_)
        | ColumnValue::Timestamptz(_)
        | ColumnValue::Date(_)
        | ColumnValue::Decimal(_) => "a String",
    };
    FraiseQLError::internal(format!(
        "gRPC: `{}` is declared `{}{}`, and the row holds {held} for it, which it cannot carry.",
        field.full_name(),
        if field.is_list() { "repeated " } else { "" },
        match field.kind() {
            Kind::Message(message) => message.full_name().to_string(),
            other => format!("{other:?}").to_lowercase(),
        },
    ))
}

/// A decimal message (`google.type.Decimal`'s shape) holding `digits` in its `value`.
///
/// # Errors
///
/// Returns [`FraiseQLError::Internal`] naming `field` and the value when `digits` is
/// `NaN`, `Infinity` or `-Infinity`, which a `google.type.Decimal` has no form for.
fn decimal_message(
    field: &FieldDescriptor,
    decimal: &MessageDescriptor,
    digits: &str,
) -> Result<Value, FraiseQLError> {
    if matches!(digits, "NaN" | "Infinity" | "-Infinity") {
        return Err(FraiseQLError::Internal {
            message: format!(
                "Cannot send {} as a decimal message: the stored value is `{digits}`, which a \
                 decimal message has no form for. Declare the field `string` to receive it.",
                field.full_name()
            ),
            source:  None,
        });
    }
    let mut message = DynamicMessage::new(decimal.clone());
    if let Some(value) = decimal.get_field_by_name("value") {
        message.set_field(&value, Value::String(digits.to_owned()));
    }
    Ok(Value::Message(message))
}

/// Whether `field` can carry a `Decimal`'s digits: a `string`, or a message with a `string
/// value` (the `google.type.Decimal` shape). A `double` or an integer would round them.
fn carries_decimal(field: &FieldDescriptor) -> bool {
    if field.is_list() || field.is_map() {
        return false;
    }
    match field.kind() {
        Kind::String => true,
        Kind::Message(message) => message
            .get_field_by_name("value")
            .is_some_and(|value| matches!(value.kind(), Kind::String) && !value.is_list()),
        _ => false,
    }
}

/// Refuse a service whose proto declares a `Decimal` column as a field that cannot carry its
/// digits: the value would be rounded on every response, so the service is not served.
///
/// # Errors
///
/// Returns [`FraiseQLError::Validation`] naming the field and what to declare instead.
fn refuse_narrowed_decimals(
    columns: &[ColumnSpec],
    row_desc: &MessageDescriptor,
) -> Result<(), FraiseQLError> {
    for column in columns.iter().filter(|c| c.column_type == RowViewColumnType::Decimal) {
        let Some(field) = row_desc.get_field_by_name(&column.name) else {
            continue;
        };
        if !carries_decimal(&field) {
            return Err(FraiseQLError::validation(format!(
                "gRPC: `{}` is a Decimal in the schema, and the proto declares it {:?}, which \
                 cannot hold its digits. Declare it `string`, or a decimal message with a \
                 `string value` field (the `google.type.Decimal` shape).",
                field.full_name(),
                field.kind(),
            )));
        }
    }
    Ok(())
}

/// Refuse a service whose proto declares a temporal column (`DateTime`, `LocalDateTime`,
/// `Date`, `Time`) or an `ID` column as anything but a single `string`: its value is served
/// as text (its scalar's format, or the `ID`'s string), which no other field kind carries. A
/// `google.protobuf.Timestamp` is an instant, which a `LocalDateTime`, a `Date` or a `Time` is
/// not; an integer field cannot carry an `ID` that is not one.
///
/// # Errors
///
/// Returns [`FraiseQLError::Validation`] naming the field and what to declare instead.
fn refuse_non_string_columns(
    columns: &[ColumnSpec],
    type_def: &TypeDefinition,
    row_desc: &MessageDescriptor,
) -> Result<(), FraiseQLError> {
    let temporals = temporal_columns(columns, type_def);
    let ids = id_columns(columns, type_def);
    for ((column, temporal), id) in columns.iter().zip(&temporals).zip(&ids) {
        let field_type = match (temporal, id) {
            (Some(field_type), _) => field_type.clone(),
            (None, true) => FieldType::Id,
            (None, false) => continue,
        };
        let Some(field) = row_desc.get_field_by_name(&column.name) else {
            continue;
        };
        if field.is_list() || field.is_map() || !matches!(field.kind(), Kind::String) {
            return Err(FraiseQLError::validation(format!(
                "gRPC: `{}` is a {} in the schema, and the proto declares it `{}{}`, which \
                 cannot carry its text. Declare it `string {}`: the server sends the value \
                 as text.",
                field.full_name(),
                field_type.to_graphql_string(),
                if field.is_list() { "repeated " } else { "" },
                match field.kind() {
                    Kind::Message(message) => message.full_name().to_string(),
                    other => format!("{other:?}").to_lowercase(),
                },
                field.name(),
            )));
        }
    }
    Ok(())
}

/// Convert a [`ColumnValue`] to a protobuf [`Value`].
///
/// Returns `None` for `ColumnValue::Null` (proto3 default absence).
#[must_use]
pub fn column_value_to_proto(col: &ColumnValue) -> Option<Value> {
    match col {
        ColumnValue::Null => None,
        ColumnValue::Text(s) => Some(Value::String(s.clone())),
        ColumnValue::Int32(n) => Some(Value::I32(*n)),
        ColumnValue::Int64(n) => Some(Value::I64(*n)),
        ColumnValue::Float64(f) => Some(Value::F64(*f)),
        ColumnValue::Boolean(b) => Some(Value::Bool(*b)),
        ColumnValue::Uuid(u) => Some(Value::String(u.clone())),
        ColumnValue::Timestamptz(ts) => {
            // Encode as ISO 8601 string. A full implementation would use
            // google.protobuf.Timestamp, but string is simpler for the MVP.
            Some(Value::String(ts.clone()))
        },
        // A Decimal's digits travel as a string; a decimal message is built by `encode_row`.
        ColumnValue::Date(d) | ColumnValue::Decimal(d) => Some(Value::String(d.clone())),
        ColumnValue::Json(v) => Some(Value::String(v.clone())),
    }
}

/// Encode query results into a protobuf response message.
///
/// For list queries, the response contains a `repeated` field named `items`
/// (or the pluralized type name). For get queries, the response fields are
/// the row fields directly.
///
/// # Errors
///
/// Returns the error [`encode_row`] returns for any row.
pub fn encode_response(
    rows: Vec<Vec<ColumnValue>>,
    columns: &[ColumnSpec],
    returns_list: bool,
    row_descriptor: &MessageDescriptor,
    response_descriptor: &MessageDescriptor,
) -> Result<DynamicMessage, FraiseQLError> {
    let mut response = DynamicMessage::new(response_descriptor.clone());

    if returns_list {
        // List response: encode each row as a sub-message in the "items" field.
        let items: Vec<Value> = rows
            .iter()
            .map(|row| encode_row(row, columns, row_descriptor).map(Value::Message))
            .collect::<Result<_, FraiseQLError>>()?;

        // Find the repeated field (first repeated message field in the response).
        for field_desc in response_descriptor.fields() {
            if field_desc.is_list() && field_desc.kind().as_message().is_some() {
                response.set_field(&field_desc, Value::List(items));
                break;
            }
        }
    } else {
        // Get response: the row's fields set directly on the response message, by the same
        // encoder a list's items use.
        if let Some(row) = rows.into_iter().next() {
            response = encode_row(&row, columns, response_descriptor)?;
        }
    }

    Ok(response)
}

// ---------------------------------------------------------------------------
// Dispatch table construction
// ---------------------------------------------------------------------------

/// Build the RPC dispatch table from a compiled schema and a descriptor pool.
///
/// Iterates the schema's queries and mutations, mapping each gRPC method name
/// to its resolved operation metadata.
///
/// Convention: methods starting with `Get` or `List` are queries; all others
/// are matched against mutations.
///
/// # Errors
///
/// Returns an error if the service descriptor is not found in the pool.
pub fn build_dispatch_table(
    schema: &CompiledSchema,
    service_name: &str,
    pool: &prost_reflect::DescriptorPool,
) -> Result<RpcDispatchTable, FraiseQLError> {
    let mut table = HashMap::new();

    // Find the service descriptor.
    let service_desc = pool.get_service_by_name(service_name).ok_or_else(|| {
        FraiseQLError::validation(format!(
            "gRPC service '{service_name}' not found in descriptor pool"
        ))
    })?;

    for method_desc in service_desc.methods() {
        let method_name = method_desc.name().to_string();
        let full_method = format!("/{service_name}/{method_name}");
        let response_desc = method_desc.output();

        // Try query first (Get*/List* prefix).
        if method_name.starts_with("Get") || method_name.starts_with("List") {
            let query_name = grpc_method_to_query_name(&method_name);

            if let Some(query_def) = schema.find_query(&query_name) {
                // #1329: a function-backed query is answered by a function, and this
                // table answers a method by reading `vr_<type.sql_source>` directly —
                // the resolver is never consulted. Registering one would serve the
                // type's rows in place of the function's computed answer: a wrong
                // result that looks like a right one, which is worse than the absent
                // method skipping it produces. gRPC carries the SQL-backed surface, as
                // REST does.
                if query_def.function.is_some() {
                    warn!(
                        method = %method_name,
                        query = %query_name,
                        "gRPC does not carry function-backed queries (#1329) — the method \
                         would read the type's view instead of invoking the function; \
                         skipping"
                    );
                    continue;
                }
                let type_name = &query_def.return_type;
                let Some(type_def) = schema.find_type(type_name) else {
                    warn!(
                        method = %method_name,
                        type_name = %type_name,
                        "gRPC query return type not found in schema — skipping"
                    );
                    continue;
                };

                // No view name here: which object a row read targets is the engine's
                // to decide (#1351). A copy kept in the dispatch table would be a
                // second source of truth, free to drift from the one that runs.
                let columns = column_specs_from_type(type_def);

                // Server-streaming list queries: the descriptor marks
                // the method with `server_streaming = true` and the
                // response type is the entity message directly.
                let is_server_streaming = method_desc.is_server_streaming();

                let kind = if is_server_streaming && query_def.returns_list {
                    refuse_narrowed_decimals(&columns, &response_desc)?;
                    refuse_non_string_columns(&columns, type_def, &response_desc)?;
                    RpcKind::ServerStream {
                        columns,
                        row_descriptor: response_desc.clone(),
                    }
                } else {
                    let row_desc = if query_def.returns_list {
                        response_desc
                            .fields()
                            .find(|f| f.is_list() && f.kind().as_message().is_some())
                            .and_then(|f| f.kind().as_message().cloned())
                            .unwrap_or_else(|| response_desc.clone())
                    } else {
                        response_desc.clone()
                    };
                    refuse_narrowed_decimals(&columns, &row_desc)?;
                    refuse_non_string_columns(&columns, type_def, &row_desc)?;
                    RpcKind::Query {
                        returns_list: query_def.returns_list,
                        columns,
                        row_descriptor: row_desc,
                    }
                };

                table.insert(
                    full_method,
                    RpcOperation {
                        operation_name: query_name,
                        type_name: type_name.clone(),
                        kind,
                        response_descriptor: response_desc,
                    },
                );
                continue;
            }
        }

        // Try mutation: convert PascalCase method name to camelCase mutation name.
        let mutation_name = grpc_method_to_mutation_name(&method_name);
        if let Some(mutation_def) = schema.find_mutation(&mutation_name) {
            let function_name =
                mutation_def.sql_source.clone().unwrap_or_else(|| format!("fn_{mutation_name}"));

            table.insert(
                full_method,
                RpcOperation {
                    operation_name:      mutation_name,
                    type_name:           mutation_def.return_type.clone(),
                    kind:                RpcKind::Mutation { function_name },
                    response_descriptor: response_desc,
                },
            );
            continue;
        }

        debug!(
            method = %method_name,
            "gRPC method has no matching query or mutation — skipping"
        );
    }

    Ok(table)
}

/// Convert a gRPC method name to a schema query name.
///
/// Convention: `"GetUser"` → `"user"`, `"ListUsers"` → `"users"`.
pub(crate) fn grpc_method_to_query_name(method: &str) -> String {
    let name = method
        .strip_prefix("Get")
        .or_else(|| method.strip_prefix("List"))
        .unwrap_or(method);

    // Convert PascalCase to snake_case-ish lowercase.
    let mut result = String::with_capacity(name.len());
    for (i, ch) in name.chars().enumerate() {
        if ch.is_uppercase() && i > 0 {
            result.push('_');
        }
        result.push(ch.to_ascii_lowercase());
    }
    result
}

/// Convert a gRPC method name to a schema mutation name.
///
/// Convention: `"CreateUser"` → `"createUser"` (`PascalCase` → camelCase).
pub(crate) fn grpc_method_to_mutation_name(method: &str) -> String {
    let mut chars = method.chars();
    match chars.next() {
        Some(first) => {
            let mut result = first.to_lowercase().to_string();
            result.extend(chars);
            result
        },
        None => String::new(),
    }
}
