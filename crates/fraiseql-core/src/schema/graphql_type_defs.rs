//! GraphQL named type definitions: object types, enums, input objects, interfaces, and unions.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use super::{
    domain_types::{SqlSource, TypeName},
    field_type::{DeprecationInfo, FieldDefinition},
    security_config::InjectedParamSource,
};
pub use crate::types::SqlProjectionHint;
use crate::validation::ValidationRule;

// =============================================================================
// Object Type Definitions
// =============================================================================

/// A GraphQL type definition compiled from `@fraiseql.type`.
///
/// This represents a complete object type with its fields and database binding.
///
/// # Example
///
/// ```
/// use fraiseql_core::schema::{TypeDefinition, FieldDefinition, FieldType};
///
/// let user_type = TypeDefinition {
///     name: "User".into(),
///     sql_source: "v_user".into(),
///     jsonb_column: "data".to_string(),
///     fields: vec![
///         FieldDefinition::new("id", FieldType::Id),
///         FieldDefinition::new("email", FieldType::String),
///     ],
///     description: Some("A user in the system".to_string()),
///     sql_projection_hint: None,
///     implements: vec![],
///     requires_role: None,
///     inject_params: Default::default(),
///     is_error: false,
///     relay: false,
///     internal: false,
///     embedded: false,
///     relationships: Vec::new(),
///     subscription_policy: None,
/// };
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TypeDefinition {
    /// GraphQL type name (e.g., "User").
    pub name: TypeName,

    /// SQL source table/view (e.g., `v_user`).
    pub sql_source: SqlSource,

    /// JSONB column name (e.g., "data").
    #[serde(default = "default_jsonb_column")]
    pub jsonb_column: String,

    /// Field definitions.
    #[serde(default)]
    pub fields: Vec<FieldDefinition>,

    /// Optional description (from docstring).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    /// SQL projection hint for PostgreSQL optimization.
    /// Generated at compile time to reduce payload size for large JSONB objects.
    /// Example: `jsonb_build_object('id', data->>'id', 'email', data->>'email')`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sql_projection_hint: Option<SqlProjectionHint>,

    /// Interfaces this type implements.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub implements: Vec<String>,

    /// Role required to see this type in introspection and access its queries.
    ///
    /// When set, only users with this role can see the type in the GraphQL schema
    /// and execute queries returning this type. Users without the role see neither
    /// the type nor its associated queries — preventing role enumeration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_role: Option<String>,

    /// Tenant/owner scoping declared on the type itself (#1142).
    ///
    /// Keys are SQL column names, values say where to source the runtime value —
    /// the same shape as
    /// [`QueryDefinition::inject_params`](super::compiled::QueryDefinition::inject_params).
    ///
    /// This exists for the read that has **no backing query to carry the declaration**: a
    /// federation entity reachable only through `_entities`, whose relation rides on the
    /// type-level `sql_source` (#507). Before this field, such a type could declare
    /// `requires_role` (honoured, #1030) but had nowhere to declare tenant scoping, so its
    /// author's tenancy annotation silently covered nothing on that path.
    ///
    /// Both `_entities` consumers read it as a fallback behind the backing query, mirroring
    /// the relation fallback in
    /// `CompiledSchema::entity_sources()` (feature `federation`): the deny gate refuses an
    /// anonymous caller for a scoped type, and the per-row filter composes the equality
    /// predicate. The declaration holds wherever a level of the type is read, embedded,
    /// returned by a write, filtered through or delivered by a subscription
    /// ([`type_scope`](super::CompiledSchema::type_scope)), and a query that returns the
    /// type under another scope is refused at load
    /// ([`type_inject_violations`](super::CompiledSchema::type_inject_violations)).
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub inject_params: IndexMap<String, InjectedParamSource>,

    /// Whether this type is a mutation error type (tagged with `@fraiseql.error`).
    ///
    /// Error types are populated from `mutation_response.metadata` JSONB rather than
    /// the `entity` field.  Both scalar primitives and nested objects are supported.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,

    /// Whether this type implements the Relay Node interface.
    ///
    /// When `true`, the compiler auto-generates:
    /// - `implements: ["Node"]` in the type definition
    /// - A global `node(id: ID!)` query entry routing to this type
    /// - `XxxConnection` and `XxxEdge` wrapper types
    ///
    /// The global `id` field is the public UUID (`id` column).
    /// Cursor-based pagination uses `pk_{snake_case(name)}` (BIGINT) for keyset ordering.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub relay: bool,

    /// Whether this is a framework-synthesized bookkeeping projection rather than a
    /// client-cache node.
    ///
    /// Set to `true` only by internal schema-injection passes for the read-only
    /// projections they synthesize — today, `inject_changelog`'s `EntityChangeLog` and
    /// `TransportCheckpoint` views over the observer change-log tables. Plain
    /// `schema.json` authors never set it; the serde default keeps it `false` for every
    /// authored type.
    ///
    /// What it exempts: cascade entity classification (`is_queryable_entity`).
    /// Framework projections are the change-capture *mechanism*, not captured
    /// entities — the runtime cascade collector never projects them into a payload — so
    /// they must not have `id: ID!` enforced on them nor auto-implement `CascadeNode`.
    /// Serialized (not skipped) so the distinction survives into the compiled schema that
    /// the server and cli commands re-load.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub internal: bool,

    /// Author-declared embedded value object (#687): a type with no independent
    /// identity, always nested under a parent entity.
    ///
    /// Set from `@fraiseql.type(embedded=True)`. Unlike [`Self::internal`] — which
    /// framework injection passes set on projections they synthesize — this one carries
    /// the *author's* declaration, so it is threaded verbatim from the intermediate
    /// schema rather than reconstructed by the compiler.
    ///
    /// What it exempts: cascade entity classification (`is_queryable_entity`). A value
    /// object is delivered as part of its parent's payload, never as a cache node of its
    /// own, so it must not have `id: ID!` enforced on it nor auto-implement
    /// `CascadeNode`. An embedded type emits no `sql_source`; this flag is the
    /// source-independent guard, so a hand-authored `embedded` + non-empty-source
    /// contradiction still resolves as embedded.
    ///
    /// The serde default keeps pre-#687 schemas strict: a type must opt in.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub embedded: bool,

    /// Relationships to other types (used by REST resource embedding).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relationships: Vec<super::config_types::Relationship>,

    /// Row-level visibility policy for subscription delivery (#596).
    ///
    /// When set, a subscription whose events carry this type's after-images derives a
    /// server-owned owner condition from the connection's enriched identity at subscribe
    /// time (see [`SubscriptionPolicy`](super::SubscriptionPolicy)). Fail-closed:
    /// declaring the policy but being unable to resolve the identity refuses the
    /// subscription rather than delivering every row. `None` keeps today's behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription_policy: Option<super::SubscriptionPolicy>,
}

pub(super) fn default_jsonb_column() -> String {
    "data".to_string()
}

impl TypeDefinition {
    /// Create a new type definition.
    #[must_use]
    pub fn new(name: impl Into<String>, sql_source: impl Into<String>) -> Self {
        Self {
            name:                TypeName::new(name),
            sql_source:          SqlSource::new(sql_source),
            jsonb_column:        "data".to_string(),
            fields:              Vec::new(),
            description:         None,
            sql_projection_hint: None,
            implements:          Vec::new(),
            requires_role:       None,
            inject_params:       IndexMap::new(),
            is_error:            false,
            relay:               false,
            internal:            false,
            embedded:            false,
            relationships:       Vec::new(),
            subscription_policy: None,
        }
    }

    /// Set the subscription row-visibility policy (#596).
    #[must_use]
    pub fn with_subscription_policy(mut self, policy: super::SubscriptionPolicy) -> Self {
        self.subscription_policy = Some(policy);
        self
    }

    /// Declare a type-level injected scoping parameter (#1142).
    ///
    /// `column` is the SQL column the predicate is built on; `source` says where the
    /// runtime value comes from. See
    /// [`inject_params`](Self::inject_params) for when this is consulted.
    #[must_use]
    pub fn with_inject_param(
        mut self,
        column: impl Into<String>,
        source: InjectedParamSource,
    ) -> Self {
        self.inject_params.insert(column.into(), source);
        self
    }

    /// Add a field to this type.
    #[must_use]
    pub fn with_field(mut self, field: FieldDefinition) -> Self {
        self.fields.push(field);
        self
    }

    /// Set the JSONB column name.
    #[must_use]
    pub fn with_jsonb_column(mut self, column: impl Into<String>) -> Self {
        self.jsonb_column = column.into();
        self
    }

    /// Set the description.
    #[must_use]
    pub fn with_description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }

    /// Find a field by name (JSONB key).
    #[must_use]
    pub fn find_field(&self, name: &str) -> Option<&FieldDefinition> {
        self.fields.iter().find(|f| f.name == name)
    }

    /// The fields stored under `name`'s storage key: those whose `snake_case` form is
    /// `name`'s, so `organizationId` and `organization_id` name one stored value.
    ///
    /// What a reference to a stored value is checked against: a sort key, a fact-table
    /// name, a relay cursor's column. Every field is yielded, since nothing refuses two
    /// declared fields that share a key, and a check that stopped at the first would pass
    /// the other.
    pub fn fields_at_storage_key<'a>(
        &'a self,
        name: &str,
    ) -> impl Iterator<Item = &'a FieldDefinition> + 'a {
        let key = crate::utils::to_snake_case(name);
        self.fields
            .iter()
            .filter(move |f| crate::utils::to_snake_case(f.name.as_str()) == key)
    }

    /// The localized field `name` is the translations sibling of (`nameTranslations` →
    /// `name`, #1513). `None` for any other name. A declared field never collides with a
    /// sibling: the schema is refused at load when one would.
    #[must_use]
    pub fn translations_of(&self, name: &str) -> Option<&FieldDefinition> {
        translations_base(&self.fields, name)
    }

    /// Find the field that publishes the SQL column `column`.
    ///
    /// A relationship's `foreign_key`/`referenced_key` are **column** names
    /// (`fk_author`), while everything the server composes against the published
    /// surface — a `where` predicate, a projected row's keys — speaks the *declared*
    /// name, which under `naming_convention = "camelCase"` is `fkAuthor`. Matching is
    /// therefore on the snake-cased forms of both sides.
    ///
    /// One lookup, used by two callers that must not drift: the REST embedding
    /// executor's `declared_key`, which turns a relationship's column into the
    /// spelling it reads off a row, and
    /// [`relationship_violations`](super::CompiledSchema::relationship_violations),
    /// which refuses at load time a relationship whose join key no field publishes
    /// (#1266). A check that resolved the column differently from the runtime would
    /// pass exactly the schemas the runtime cannot execute.
    #[must_use]
    pub fn field_for_column(&self, column: &str) -> Option<&FieldDefinition> {
        let storage = crate::utils::to_snake_case(column);
        self.fields
            .iter()
            .find(|f| crate::utils::to_snake_case(f.name.as_str()) == storage)
    }

    /// Find a field by its output name (alias if set, otherwise name).
    ///
    /// Useful for resolving field references in GraphQL queries where
    /// aliases may be used.
    #[must_use]
    pub fn find_field_by_output_name(&self, output_name: &str) -> Option<&FieldDefinition> {
        self.fields.iter().find(|f| f.output_name() == output_name)
    }

    /// Set SQL projection hint for optimization.
    #[must_use]
    pub fn with_sql_projection(mut self, hint: SqlProjectionHint) -> Self {
        self.sql_projection_hint = Some(hint);
        self
    }

    /// Check if type has SQL projection hint.
    #[must_use]
    pub const fn has_sql_projection(&self) -> bool {
        self.sql_projection_hint.is_some()
    }

    /// Get the `__typename` value for this type.
    ///
    /// Returns the GraphQL type name, used for type introspection in responses.
    /// Per GraphQL spec §2.7, `__typename` returns the name of the object type.
    #[must_use]
    pub fn typename(&self) -> &str {
        self.name.as_str()
    }

    /// Return fields that are searchable (non-ID text-like fields).
    #[must_use]
    pub fn searchable_fields(&self) -> Vec<&FieldDefinition> {
        self.fields
            .iter()
            .filter(|f| matches!(f.field_type, super::field_type::FieldType::String))
            .collect()
    }

    /// Return writable fields (all fields except auto-generated primary keys).
    #[must_use]
    pub fn writable_fields(&self) -> Vec<&FieldDefinition> {
        self.fields.iter().filter(|f| !f.is_primary_key()).collect()
    }
}

// =============================================================================
// Enum Definitions
// =============================================================================

/// A GraphQL enum type definition.
///
/// Enums represent a finite set of possible values, useful for
/// categorization fields like status, role, or priority.
///
/// # Example
///
/// ```
/// use fraiseql_core::schema::{EnumDefinition, EnumValueDefinition};
///
/// let status_enum = EnumDefinition {
///     name: "OrderStatus".to_string(),
///     values: vec![
///         EnumValueDefinition::new("PENDING"),
///         EnumValueDefinition::new("PROCESSING"),
///         EnumValueDefinition::new("SHIPPED"),
///         EnumValueDefinition::new("DELIVERED"),
///     ],
///     description: Some("Possible states of an order".to_string()),
/// };
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnumDefinition {
    /// Enum type name (e.g., "`OrderStatus`").
    pub name: String,

    /// Possible values for this enum.
    #[serde(default)]
    pub values: Vec<EnumValueDefinition>,

    /// Description of the enum type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl EnumDefinition {
    /// Create a new enum definition.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name:        name.into(),
            values:      Vec::new(),
            description: None,
        }
    }

    /// Add a value to this enum.
    #[must_use]
    pub fn with_value(mut self, value: EnumValueDefinition) -> Self {
        self.values.push(value);
        self
    }

    /// Add multiple values to this enum.
    #[must_use]
    pub fn with_values(mut self, values: Vec<EnumValueDefinition>) -> Self {
        self.values = values;
        self
    }

    /// Set description.
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Check if a value exists in this enum.
    #[must_use]
    pub fn has_value(&self, name: &str) -> bool {
        self.values.iter().any(|v| v.name == name)
    }

    /// Find a value by name.
    #[must_use]
    pub fn find_value(&self, name: &str) -> Option<&EnumValueDefinition> {
        self.values.iter().find(|v| v.name == name)
    }

    /// Whether a member stores a value other than its name (#1580): only then do names
    /// and stored values need mapping.
    #[must_use]
    pub fn has_stored_values(&self) -> bool {
        self.values.iter().any(EnumValueDefinition::stores_a_value)
    }

    /// The value the member `name` is stored as, as JSON, when `name` is a member.
    #[must_use]
    pub fn stored_value_of(&self, name: &str) -> Option<serde_json::Value> {
        self.find_value(name).map(EnumValueDefinition::stored)
    }

    /// The member stored as `text`, a stored value read as text (`data->>'priority'` reads
    /// the integer `1` as `"1"`), by name, when one is.
    #[must_use]
    pub fn member_stored_as_text(&self, text: &str) -> Option<&str> {
        self.values
            .iter()
            .find(|v| match &v.value {
                None => v.name == text,
                Some(StoredEnumValue::String(s)) => s == text,
                Some(StoredEnumValue::Int(n)) => text.parse::<i64>() == Ok(*n),
            })
            .map(|v| v.name.as_str())
    }

    /// How the members are stored, for a refusal naming them: `LOW = 1, MID = 2`, a member
    /// stored as its name written as its name.
    #[must_use]
    pub fn stored_listing(&self) -> String {
        self.values
            .iter()
            .map(|v| match &v.value {
                Some(stored) if v.stores_a_value() => format!("{} = {stored}", v.name),
                _ => v.name.clone(),
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The refusal of a stored value that is no member's (GraphQL § 3.9 result coercion),
    /// for the field `field` (`Task.priority`): every transport words it so.
    ///
    /// It names the field, never the stored value, which may be any text a row holds.
    #[must_use]
    pub fn not_a_member_message(&self, field: &dyn std::fmt::Display) -> String {
        format!(
            "Enum {} cannot represent the stored value of field {field}: its members are \
             stored as {}.",
            self.name,
            self.stored_listing()
        )
    }
}

/// The value an enum member is stored as when it is not its name (#1580).
///
/// The value the authoring language gives the member, a string (`SHIPPED = "shipped"`) or
/// an integer (`LOW = 1`), serialized as the JSON it is.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(untagged)]
pub enum StoredEnumValue {
    /// An integer value.
    Int(i64),
    /// A string value.
    String(String),
}

impl StoredEnumValue {
    /// The value as JSON: what a `jsonb` column holds for it.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Self::Int(n) => serde_json::Value::from(*n),
            Self::String(s) => serde_json::Value::String(s.clone()),
        }
    }
}

impl<'de> Deserialize<'de> for StoredEnumValue {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        match &value {
            serde_json::Value::String(s) => Ok(Self::String(s.clone())),
            _ => value.as_i64().map(Self::Int).ok_or_else(|| {
                serde::de::Error::custom(format!(
                    "an enum member's value is a string or an integer (`SHIPPED = \"shipped\"`, \
                     `LOW = 1`), not {value}"
                ))
            }),
        }
    }
}

impl std::fmt::Display for StoredEnumValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Int(n) => write!(f, "{n}"),
            Self::String(s) => write!(f, "{s:?}"),
        }
    }
}

impl From<&str> for StoredEnumValue {
    fn from(value: &str) -> Self {
        Self::String(value.to_string())
    }
}

impl From<String> for StoredEnumValue {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<i64> for StoredEnumValue {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

/// A single value within a GraphQL enum type.
///
/// # Example
///
/// ```
/// use fraiseql_core::schema::EnumValueDefinition;
///
/// let value = EnumValueDefinition::new("ACTIVE")
///     .with_description("The item is currently active");
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnumValueDefinition {
    /// Value name (e.g., "PENDING").
    pub name: String,

    /// Description of this value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    /// Deprecation information (if this value is deprecated).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deprecation: Option<DeprecationInfo>,

    /// The value the member is stored as, when it is not its name (#1580): what the
    /// authoring language gives the member, a string (`SHIPPED = "shipped"`) or an integer
    /// (`LOW = 1`). A name written in a request (an argument, an input field, a `where:`
    /// operand) reaches SQL as this value, and a stored value is served as the name. `None`
    /// stores the name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<StoredEnumValue>,
}

impl EnumValueDefinition {
    /// Create a new enum value.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name:        name.into(),
            description: None,
            deprecation: None,
            value:       None,
        }
    }

    /// Store this member as `value` rather than its name (#1580): a string or an integer.
    #[must_use]
    pub fn stored_as(mut self, value: impl Into<StoredEnumValue>) -> Self {
        self.value = Some(value.into());
        self
    }

    /// The value this member is stored as, as JSON: its `value`, or its name.
    #[must_use]
    pub fn stored(&self) -> serde_json::Value {
        self.value
            .as_ref()
            .map_or_else(|| serde_json::Value::String(self.name.clone()), StoredEnumValue::to_json)
    }

    /// Whether this member stores a value other than its name.
    #[must_use]
    pub fn stores_a_value(&self) -> bool {
        match &self.value {
            None => false,
            Some(StoredEnumValue::String(s)) => *s != self.name,
            Some(StoredEnumValue::Int(_)) => true,
        }
    }

    /// Set description.
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Mark this value as deprecated.
    #[must_use]
    pub fn deprecated(mut self, reason: Option<String>) -> Self {
        self.deprecation = Some(DeprecationInfo { reason });
        self
    }

    /// Check if this value is deprecated.
    #[must_use]
    pub const fn is_deprecated(&self) -> bool {
        self.deprecation.is_some()
    }
}

// =============================================================================
// Input Object Definitions
// =============================================================================

/// A GraphQL input object type definition.
///
/// Input objects are used for complex query arguments like filters,
/// ordering, and mutation inputs.
///
/// # Example
///
/// ```
/// use fraiseql_core::schema::{InputObjectDefinition, InputFieldDefinition};
///
/// let user_filter = InputObjectDefinition {
///     name: "UserFilter".to_string(),
///     fields: vec![
///         InputFieldDefinition::new("name", "String"),
///         InputFieldDefinition::new("email", "String"),
///         InputFieldDefinition::new("active", "Boolean"),
///     ],
///     description: Some("Filter criteria for users".to_string()),
///     metadata: None,
/// };
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputObjectDefinition {
    /// Input object type name (e.g., "`UserFilter`").
    pub name: String,

    /// Input fields.
    #[serde(default)]
    pub fields: Vec<InputFieldDefinition>,

    /// Description of the input type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    /// Optional metadata for specialized input types (e.g., SQL templates for rich filters).
    /// Used by the compiler and runtime for code generation and query execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
}

impl InputObjectDefinition {
    /// Create a new input object definition.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name:        name.into(),
            fields:      Vec::new(),
            description: None,
            metadata:    None,
        }
    }

    /// Add a field to this input object.
    #[must_use]
    pub fn with_field(mut self, field: InputFieldDefinition) -> Self {
        self.fields.push(field);
        self
    }

    /// Add multiple fields to this input object.
    #[must_use]
    pub fn with_fields(mut self, fields: Vec<InputFieldDefinition>) -> Self {
        self.fields = fields;
        self
    }

    /// Set description.
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Set metadata (for specialized input types like rich filters).
    #[must_use]
    pub fn with_metadata(mut self, metadata: serde_json::Value) -> Self {
        self.metadata = Some(metadata);
        self
    }

    /// Find a field by name.
    #[must_use]
    pub fn find_field(&self, name: &str) -> Option<&InputFieldDefinition> {
        self.fields.iter().find(|f| f.name == name)
    }
}

/// Serde default for [`InputFieldDefinition::nullable`]: input fields are
/// nullable unless explicitly marked otherwise (GraphQL semantics + safe
/// degradation for compiled schemas predating the `nullable` field).
const fn default_input_field_nullable() -> bool {
    true
}

/// A field within a GraphQL input object type.
///
/// # Example
///
/// ```
/// use fraiseql_core::schema::InputFieldDefinition;
///
/// let field = InputFieldDefinition::new("email", "String")
///     .with_description("User's email address")
///     .with_nullable(false); // required
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputFieldDefinition {
    /// Field name.
    pub name: String,

    /// Field type (e.g., `"String!"`, `"[Int]"`, `"UserFilter"`).
    pub field_type: String,

    /// Whether this input field is nullable (optional).
    ///
    /// Drives required-field enforcement: a non-nullable field with no default
    /// must be supplied (and non-null) by the client or the request is rejected
    /// before the database call. Unlike the output [`FieldDefinition::nullable`]
    /// (which defaults to `false`), this defaults to `true` — GraphQL input
    /// fields are nullable unless explicitly marked non-null, and a missing key
    /// degrades safely to "optional" (no enforcement) rather than over-rejecting.
    ///
    /// [`FieldDefinition::nullable`]: super::FieldDefinition::nullable
    #[serde(default = "default_input_field_nullable")]
    pub nullable: bool,

    /// Description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    /// Default value (as JSON string).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<String>,

    /// Deprecation information (if this field is deprecated).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deprecation: Option<DeprecationInfo>,

    /// Validation rules applied to this field (from @validate directives).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub validation_rules: Vec<ValidationRule>,

    /// A localized value (#1513), as for [`ArgumentDefinition::localized`]: coerced to a
    /// locale map before the SQL function runs. The field's type stays `String`.
    ///
    /// [`ArgumentDefinition::localized`]: super::ArgumentDefinition::localized
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub localized: bool,
}

impl InputFieldDefinition {
    /// Create a new input field.
    #[must_use]
    pub fn new(name: impl Into<String>, field_type: impl Into<String>) -> Self {
        Self {
            name:             name.into(),
            field_type:       field_type.into(),
            nullable:         true,
            description:      None,
            default_value:    None,
            deprecation:      None,
            validation_rules: Vec::new(),
            localized:        false,
        }
    }

    /// Set description.
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Set whether this field is nullable (optional). Defaults to `true`.
    #[must_use]
    pub const fn with_nullable(mut self, nullable: bool) -> Self {
        self.nullable = nullable;
        self
    }

    /// Set default value.
    #[must_use]
    pub fn with_default_value(mut self, value: impl Into<String>) -> Self {
        self.default_value = Some(value.into());
        self
    }

    /// Mark this field as deprecated.
    #[must_use]
    pub fn deprecated(mut self, reason: Option<String>) -> Self {
        self.deprecation = Some(DeprecationInfo { reason });
        self
    }

    /// Check if this field is deprecated.
    #[must_use]
    pub const fn is_deprecated(&self) -> bool {
        self.deprecation.is_some()
    }

    /// Check if this field is required (non-nullable without default).
    ///
    /// Driven by [`nullable`](Self::nullable), not the `!` suffix of
    /// [`field_type`](Self::field_type): a filter operator field can have a
    /// non-null type (e.g. `"[String!]!"`) yet be optional, so requiredness is
    /// tracked separately from the type string.
    #[must_use]
    pub const fn is_required(&self) -> bool {
        !self.nullable && self.default_value.is_none()
    }

    /// Add a validation rule to this field.
    #[must_use]
    pub fn with_validation_rule(mut self, rule: ValidationRule) -> Self {
        self.validation_rules.push(rule);
        self
    }

    /// Add multiple validation rules to this field.
    #[must_use]
    pub fn with_validation_rules(mut self, rules: Vec<ValidationRule>) -> Self {
        self.validation_rules.extend(rules);
        self
    }

    /// Check if this field has validation rules.
    #[must_use]
    pub const fn has_validation_rules(&self) -> bool {
        !self.validation_rules.is_empty()
    }
}

// =============================================================================
// Interface Definitions
// =============================================================================

/// A GraphQL interface type definition.
///
/// Interfaces define a common set of fields that multiple types can implement.
/// They enable polymorphic queries where a field can return any type that
/// implements the interface.
///
/// # Example
///
/// ```
/// use fraiseql_core::schema::{InterfaceDefinition, FieldDefinition, FieldType};
///
/// let node_interface = InterfaceDefinition {
///     name: "Node".to_string(),
///     fields: vec![
///         FieldDefinition::new("id", FieldType::Id),
///     ],
///     description: Some("An object with an ID".to_string()),
/// };
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InterfaceDefinition {
    /// Interface name (e.g., "Node").
    pub name: String,

    /// Fields that implementing types must define.
    #[serde(default)]
    pub fields: Vec<FieldDefinition>,

    /// Description of the interface.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl InterfaceDefinition {
    /// Create a new interface definition.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name:        name.into(),
            fields:      Vec::new(),
            description: None,
        }
    }

    /// Add a field to this interface.
    #[must_use]
    pub fn with_field(mut self, field: FieldDefinition) -> Self {
        self.fields.push(field);
        self
    }

    /// Add multiple fields to this interface.
    #[must_use]
    pub fn with_fields(mut self, fields: Vec<FieldDefinition>) -> Self {
        self.fields = fields;
        self
    }

    /// Set description.
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Find a field by name.
    #[must_use]
    pub fn find_field(&self, name: &str) -> Option<&FieldDefinition> {
        self.fields.iter().find(|f| f.name == name)
    }
}

// =============================================================================
// Union Definitions
// =============================================================================

/// A GraphQL union type definition.
///
/// Unions represent a type that can be one of several possible object types.
/// Unlike interfaces, union member types don't need to share any fields.
/// Per GraphQL spec §3.8, unions are useful for polymorphic returns.
///
/// # Example
///
/// ```
/// use fraiseql_core::schema::UnionDefinition;
///
/// let search_result = UnionDefinition {
///     name: "SearchResult".to_string(),
///     member_types: vec!["User".to_string(), "Post".to_string(), "Comment".to_string()],
///     description: Some("Possible search result types".to_string()),
/// };
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnionDefinition {
    /// Union name (e.g., "`SearchResult`").
    pub name: String,

    /// Member types that this union can represent.
    /// Order is significant for resolution.
    pub member_types: Vec<String>,

    /// Description of the union.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl UnionDefinition {
    /// Create a new union definition.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name:         name.into(),
            member_types: Vec::new(),
            description:  None,
        }
    }

    /// Add a member type to this union.
    #[must_use]
    pub fn with_member(mut self, type_name: impl Into<String>) -> Self {
        self.member_types.push(type_name.into());
        self
    }

    /// Add multiple member types to this union.
    #[must_use]
    pub fn with_members(mut self, members: Vec<String>) -> Self {
        self.member_types = members;
        self
    }

    /// Set description.
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Check if a type is a member of this union.
    #[must_use]
    pub fn contains_type(&self, type_name: &str) -> bool {
        self.member_types.iter().any(|t| t == type_name)
    }
}

/// The localized field among `fields` that `name` is the translations sibling of
/// (`nameTranslations` → `name`, #1513), or `None`.
#[must_use]
pub fn translations_base<'a>(
    fields: &'a [FieldDefinition],
    name: &str,
) -> Option<&'a FieldDefinition> {
    let base = name.strip_suffix(super::TRANSLATIONS_SUFFIX)?;
    fields.iter().find(|f| f.name == base && f.localized)
}

/// The field whose gate a selection of `name` is subject to (#1523).
///
/// The field of that name, or the localized field a translations sibling lists: the sibling
/// reads every label of it, so it is gated by its `requires_scope`, `on_deny` and `authorize`.
#[must_use]
pub fn gated_field<'a>(fields: &'a [FieldDefinition], name: &str) -> Option<&'a FieldDefinition> {
    fields
        .iter()
        .find(|f| f.name == name)
        .or_else(|| translations_base(fields, name))
}
