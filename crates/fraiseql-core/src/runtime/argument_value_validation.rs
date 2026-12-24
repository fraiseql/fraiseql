//! Argument-**value** validation for a root field — GraphQL § 5.6.1 (*Values of
//! Correct Type*), § 5.8.5 (*All Variable Usages Are Allowed*) and § 6.1.2
//! (*`CoerceVariableValues`*).
//!
//! Its sibling next door ([`super::argument_validation`]) checks argument
//! *names*; this one checks that the value written against a name has that
//! name's type. Before it, nothing did — on the literal path and the variable
//! path alike — and the consequence was not a lenient server but a **wrong
//! answer**:
//!
//! ```graphql
//! { products(limit: "2") { sku } }     # 12 rows, exit 0, no `errors` array
//! ```
//!
//! `limit` and `offset` are read out of the merged argument map with
//! `as_u64()`. A `String`, a `Bool`, a `Float`, a negative number or one past
//! `u32` all answer `None` there, and `None` means *no clause was emitted* — so
//! a request that explicitly asked to be bounded came back unbounded (#1197).
//! Every other argument instead reached PostgreSQL, which answered with a
//! `Database` error whose message can carry a **stored value** back to an
//! unauthenticated caller.
//!
//! The read sites fail closed on their own now
//! ([`crate::runtime::coerce_pagination_arg`]); this
//! module is what turns "the engine refused to paginate" into a diagnostic that
//! names the argument, the type it declares, and the type the document wrote.
//!
//! # What this adjudicates, and what it deliberately does not
//!
//! Following [`crate::graphql::validate_selection_set`] and § 5.4.1's module:
//! **reject what the document positively contradicts, pass everything it cannot
//! adjudicate.** A mismatch is reported only when *both* sides are one of the
//! built-in scalars in [`Scalar`] — the ten whose value space is a property of
//! the spec rather than of a project's own scalar wiring.
//!
//! Outside that set, execution is unchanged:
//!
//! * **Custom scalars, input objects, lists and vectors.** A project may back any of these with any
//!   JSON shape, so a disagreement here is not evidence of a client mistake.
//! * **Nested input-object fields**, for the scalar check above. Only the value written *at* the
//!   argument is adjudicated here; a built-in scalar under an input object or a list, a `where:`
//!   operand among them, is held to the same rule by [`validate_resolved_arguments`], on the
//!   arguments a read is answered from, whichever transport carried them.
//!
//! # Enums are the exception, and were wrongly inside the exclusion (#1362)
//!
//! Enums sat in that first bullet until #1362, and the bullet's own rationale is
//! what makes it wrong for them. A custom scalar's value space *is* a project's
//! choice — `Email` can be backed by anything the project's SQL accepts. An
//! enum's is not: [`EnumDefinition::values`] enumerates it, exhaustively, in the
//! compiled schema, and introspection publishes the same list. So a value that
//! is not one of those members is not an undecidable disagreement; it is
//! positively contradicted by the schema, which is exactly the standard the
//! paragraph above sets.
//!
//! Nothing checked it. `find_enum` had three callers — the § 5.8.2 *name* check,
//! a `SortDirection` presence test and introspection's kind resolution — and
//! every consumer of `EnumDefinition::values` was a generator (the client
//! emitters, the OpenAPI schema), never a validator. `BANANA`, `"pending"` and
//! `42` all reached the resolver, on the literal path and the variable path
//! alike, against an argument the schema says has three members.
//!
//! Enum membership is therefore adjudicated, and **nested input-object fields
//! are walked for it** — unlike the scalar check, which stops at the argument.
//! It has to: the shape the defect was reported against is an enum *inside* an
//! input object, and a `where:` predicate reaches its enums the same way.
//!
//! [`EnumDefinition::values`]: crate::schema::EnumDefinition::values
//! * **Nullability.** An explicit `null` is accepted for every argument, including a non-null one.
//!   That is § 5.6.1's other half; it changes which *documents* are valid rather than which
//!   *answers* are correct, so it is not folded in here.
//! * **Mutations** are adjudicated in full, from the mutation chokepoint rather than from here —
//!   see [`validate_mutation_argument_values`]. A write's input object is a record the function
//!   binds field by field, so a built-in scalar inside one is as positively declared as one at the
//!   argument, and a key the input type does not declare is refused (#1528).
//!
//! # Variable *values* are the half a spec-shaped fix would miss
//!
//! § 5.8.5 compares a variable's **declared type** against the argument's, which
//! catches `query($n: String!) { products(limit: $n) }`. It says nothing about
//! `query($n: Int!)` supplied with `{"n": "2"}` — the declaration is impeccable
//! and the *value* is wrong. That document returned the whole table too, so
//! [`validate_variable_values`] checks supplied values against their own
//! declarations (§ 6.1.2), including the case where a non-null variable is not
//! supplied at all: that also dropped its argument and widened the result.

use fraiseql_db::types::temporal::Temporal;
use serde_json::Value;

use crate::{
    error::{FraiseQLError, Result},
    graphql::{
        types::{Arguments, VariableDefinition},
        value_json,
    },
    schema::{ArgumentDefinition, CompiledSchema, EnumDefinition, FieldType, InputFieldDefinition},
    validation::{ValidationRule, field_rules},
};

/// A built-in scalar whose value space this module is willing to adjudicate.
///
/// Membership is the whole leniency policy: a type that maps to `None` on both
/// constructors below is passed through untouched, because a project can back
/// it with any JSON shape and a disagreement would not be evidence of a client
/// mistake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Scalar {
    Int,
    BigInt,
    Float,
    String,
    Boolean,
    Id,
    Uuid,
    DateTime,
    LocalDateTime,
    Date,
    Time,
    Decimal,
}

impl Scalar {
    /// The scalar an argument's compiled type adjudicates as, or `None` for
    /// everything this module leaves alone.
    pub(super) const fn from_field_type(field_type: &FieldType) -> Option<Self> {
        match field_type {
            FieldType::Int => Some(Self::Int),
            FieldType::BigInt => Some(Self::BigInt),
            FieldType::Float => Some(Self::Float),
            FieldType::String => Some(Self::String),
            FieldType::Boolean => Some(Self::Boolean),
            FieldType::Id => Some(Self::Id),
            FieldType::Uuid => Some(Self::Uuid),
            FieldType::DateTime => Some(Self::DateTime),
            FieldType::LocalDateTime => Some(Self::LocalDateTime),
            FieldType::Date => Some(Self::Date),
            FieldType::Time => Some(Self::Time),
            FieldType::Decimal => Some(Self::Decimal),
            _ => None,
        }
    }

    /// The scalar a *declared variable type name* adjudicates as.
    ///
    /// A name outside this set is a project's own scalar, an enum or an input
    /// object, and is not adjudicated — see the module header.
    pub(super) fn from_type_name(name: &str) -> Option<Self> {
        match name {
            "Int" => Some(Self::Int),
            "BigInt" => Some(Self::BigInt),
            "Float" => Some(Self::Float),
            "String" => Some(Self::String),
            "Boolean" => Some(Self::Boolean),
            "ID" => Some(Self::Id),
            "UUID" => Some(Self::Uuid),
            "DateTime" => Some(Self::DateTime),
            "LocalDateTime" => Some(Self::LocalDateTime),
            "Date" => Some(Self::Date),
            "Time" => Some(Self::Time),
            "Decimal" => Some(Self::Decimal),
            _ => None,
        }
    }

    /// The name this scalar publishes, for error messages.
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Int => "Int",
            Self::BigInt => "BigInt",
            Self::Float => "Float",
            Self::String => "String",
            Self::Boolean => "Boolean",
            Self::Id => "ID",
            Self::Uuid => "UUID",
            Self::DateTime => "DateTime",
            Self::LocalDateTime => "LocalDateTime",
            Self::Date => "Date",
            Self::Time => "Time",
            Self::Decimal => "Decimal",
        }
    }

    /// Why `value` does not belong to this scalar, phrased for the client, or
    /// `None` when it does belong.
    ///
    /// Separate from [`Self::accepts`] so an integer that is merely too large
    /// does not read as "you wrote an Int where an Int was expected" — the
    /// message that first came out of `limit: 99999999999999`.
    fn rejection(self, value: &Value) -> Option<String> {
        if self.accepts(value) {
            return None;
        }
        if self == Self::Int && value.is_i64() {
            return Some(format!("an Int outside the 32-bit range ({}..={})", i32::MIN, i32::MAX));
        }
        if self == Self::BigInt {
            return Some(
                match value {
                    Value::String(_) => {
                        "a String that is not the digits of a signed 64-bit integer"
                    },
                    Value::Number(n) if n.is_f64() => {
                        "a number an f64 had already rounded: write a BigInt's digits as a string"
                    },
                    Value::Number(_) => "an Int outside the signed 64-bit range",
                    _ => return Some(format!("a {} value", json_shape(value))),
                }
                .to_string(),
            );
        }
        if self == Self::Uuid && value.is_string() {
            return Some("a String that is not a UUID".to_string());
        }
        if let (Some(temporal), Some(text)) = (self.temporal(), value.as_str()) {
            let why = temporal.refusal(text).unwrap_or("is not one");
            return Some(format!("a String that {why}"));
        }
        if self == Self::Decimal && value.is_string() {
            return Some("a String that is not the digits of a decimal number".to_string());
        }
        if self == Self::Decimal && value.is_number() {
            return Some(
                "a number an f64 had already rounded: write a Decimal's digits as a string"
                    .to_string(),
            );
        }
        Some(match json_shape(value) {
            shape @ ("a list" | "an object") => shape.to_string(),
            "Int" => "an Int value".to_string(),
            shape => format!("a {shape} value"),
        })
    }

    /// Does `value` belong to this scalar's value space?
    ///
    /// `null` belongs to every one of them: nullability is not adjudicated here
    /// (module header).
    fn accepts(self, value: &Value) -> bool {
        if value.is_null() {
            return true;
        }
        match self {
            // § 3.5.1: Int is 32-bit signed, and a Float literal is not an Int
            // even when its fractional part is zero. The range half is
            // load-bearing rather than pedantic — `limit: 99999999999999`
            // overflowed `u32` at the read site and dropped the clause.
            Self::Int => value.as_i64().is_some_and(|v| i32::try_from(v).is_ok()),
            // Its canonical digits as a string, or a JSON integer in range: what a client
            // holding a native 64-bit integer writes.
            Self::BigInt => crate::runtime::big_int_input(value).is_some(),
            Self::Float => value.is_number(),
            Self::String => value.is_string(),
            // Each value space is fully specified, like a UUID's, and PostgreSQL's cast reads
            // more than it: an offset-less instant in the session zone, a local value with its
            // offset dropped, words such as `now`. Any of those would compare as another value.
            Self::DateTime | Self::LocalDateTime | Self::Date | Self::Time => value
                .as_str()
                .zip(self.temporal())
                .is_some_and(|(text, temporal)| temporal.refusal(text).is_none()),
            // A UUID's value space is fully specified, like an enum's (#1362): a string that
            // does not parse as one is contradicted by the type, not a project's choice. It
            // reached PostgreSQL as a cast error that quotes the value (#1528).
            Self::Uuid => value.as_str().is_some_and(|s| uuid::Uuid::parse_str(s).is_ok()),
            Self::Boolean => value.is_boolean(),
            // § 3.5.5: ID serializes as a String but accepts an integer input.
            Self::Id => value.is_string() || value.as_i64().is_some(),
            // A Decimal travels as a string of its digits. An integer held exactly is an
            // ordinary way to write one; a number with a fraction or an exponent was
            // rounded to an `f64` before anything could read it.
            Self::Decimal => {
                value.as_str().is_some_and(crate::runtime::is_decimal_digits)
                    || value.is_i64()
                    || value.is_u64()
            },
        }
    }

    /// The temporal scalar whose format this one holds its strings to.
    const fn temporal(self) -> Option<Temporal> {
        match self {
            Self::DateTime => Some(Temporal::DateTime),
            Self::LocalDateTime => Some(Temporal::LocalDateTime),
            Self::Date => Some(Temporal::Date),
            Self::Time => Some(Temporal::Time),
            Self::Int
            | Self::BigInt
            | Self::Float
            | Self::String
            | Self::Boolean
            | Self::Id
            | Self::Uuid
            | Self::Decimal => None,
        }
    }

    /// May a variable declared as `self` be used where `location` is expected
    /// (§ 5.8.5)?
    ///
    /// Deliberately wider than the spec's `AreTypesCompatible`, which admits
    /// only identical named types: a client declaring `$id: String!` for a
    /// `UUID` argument is writing the type its code generator produced for a
    /// custom scalar, not making the mistake this rule exists to catch. What is
    /// refused is a declaration whose value space cannot supply the location's
    /// — `String!` at `Int`, which is exactly how the unbounded page arrived.
    pub(super) fn usable_at(self, location: Self) -> bool {
        if self == location {
            return true;
        }
        matches!(
            (self, location),
            (Self::Int, Self::BigInt | Self::Float | Self::Decimal | Self::Id)
                | (Self::BigInt, Self::Decimal)
                | (
                    Self::String,
                    Self::BigInt
                        | Self::Id
                        | Self::Uuid
                        | Self::DateTime
                        | Self::LocalDateTime
                        | Self::Date
                        | Self::Time
                        | Self::Decimal
                )
                | (Self::Id, Self::String | Self::Uuid)
                | (Self::Uuid, Self::String | Self::Id)
                | (
                    Self::BigInt
                        | Self::DateTime
                        | Self::LocalDateTime
                        | Self::Date
                        | Self::Time
                        | Self::Decimal,
                    Self::String
                )
        )
    }
}

/// The scalar a supplied JSON value looks like, for an error message that says
/// what arrived rather than echoing it.
fn json_shape(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "Boolean",
        Value::Number(n) => {
            if n.is_f64() {
                "Float"
            } else {
                "Int"
            }
        },
        Value::String(_) => "String",
        Value::Array(_) => "a list",
        Value::Object(_) => "an object",
    }
}

/// Check the value written at each of `provided` against the type `declared`
/// gives that argument (§ 5.6.1).
///
/// A variable used there is § 5.8.5's, adjudicated against the schema the caller may see by
/// [`validate_variable_usages`](crate::runtime::validate_variable_usages).
///
/// `field_label` names the field the way a client reads a schema —
/// `Query.orders` — and `declared` is the field's published argument list
/// ([`QueryDefinition::graphql_arguments`](crate::schema::QueryDefinition::graphql_arguments)),
/// which is where the auto-wired `limit: Int` and `offset: Int` acquire a type.
/// An argument with no entry there is not adjudicated: the relay cursor window
/// and `nearest` are read by their own runners and are accepted by name alone.
///
/// # Errors
///
/// Returns [`FraiseQLError::Validation`] naming the field, the argument, the
/// type it declares and the type the document wrote. The offending value is
/// **not** quoted back — the shape is what the client needs, and a value in an
/// error message is how #1197's second half returned a stored row to its caller.
pub fn validate_argument_values(
    field_label: &str,
    declared: &[ArgumentDefinition],
    provided: &Arguments,
) -> Result<()> {
    for arg in provided {
        let Some(def) = declared.iter().find(|d| d.name == arg.name) else {
            continue;
        };
        let Some(location) = Scalar::from_field_type(&def.arg_type) else {
            continue;
        };

        // An enum literal is a bare name that JSON has to carry as a string;
        // whether it belongs at a scalar argument is an enum question, not this
        // one.
        if arg.value_type == "enum" {
            continue;
        }

        let value = value_json::decode(&arg.value_json)?;

        if value_json::variable_name(&value).is_some() {
            continue;
        }
        if let Some(reason) = location.rejection(&value) {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "Argument `{}` on {field_label} has type `{}`, but the document wrote {reason}",
                    arg.name,
                    location.name(),
                ),
                path:    Some(arg.name.clone()),
            });
        }
    }
    Ok(())
}

/// Check each supplied variable against the type its operation declares, and
/// refuse a non-null variable that carries no value at all (§ 6.1.2).
///
/// This is the half § 5.8.5 cannot reach. `query($n: Int!) { products(limit:
/// $n) }` is a correct *usage* whatever `{"n": "2"}` does to it, and what it
/// did was return the whole table: the value failed `as_u64()` at the read site
/// and the `LIMIT` clause was never emitted. The same happened when `$n` was
/// declared `Int!` and simply not supplied.
///
/// A variable with a **default** and no supplied value is left alone: the
/// default is what applies, and it was written against the same declaration.
/// A *nullable* variable with no value is also left alone, deliberately — that
/// is what lets `limit: $limit` fall back to the query's compiled default
/// instead of forcing `LIMIT NULL`.
///
/// # Errors
///
/// Returns [`FraiseQLError::Validation`] naming the variable and its declared
/// type. As above, the supplied value is described, never quoted.
pub fn validate_variable_values(
    operation_name: Option<&str>,
    variable_defs: &[VariableDefinition],
    values: Option<&Value>,
) -> Result<()> {
    let supplied = values.and_then(Value::as_object);

    for def in variable_defs {
        let value = supplied.and_then(|map| map.get(&def.name));

        let Some(value) = value else {
            if !def.var_type.nullable && def.default_value.is_none() {
                return Err(FraiseQLError::Validation {
                    message: format!(
                        "Variable `${}` is declared `{}!`{} but no value was supplied",
                        def.name,
                        def.var_type.name,
                        operation_label(operation_name)
                    ),
                    path:    Some(def.name.clone()),
                });
            }
            continue;
        };

        if value.is_null() && !def.var_type.nullable {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "Variable `${}` is declared `{}!`{} but was supplied as null",
                    def.name,
                    def.var_type.name,
                    operation_label(operation_name)
                ),
                path:    Some(def.name.clone()),
            });
        }

        // A list declaration carries its items' type, not the value's; § 3.11
        // also lets a bare value stand for a one-element list. Neither is
        // adjudicated here.
        if def.var_type.list {
            continue;
        }
        let Some(declared) = Scalar::from_type_name(&def.var_type.name) else {
            continue;
        };
        if let Some(reason) = declared.rejection(value) {
            return Err(FraiseQLError::Validation {
                message: format!(
                    "Variable `${}` is declared `{}`{} but was supplied {reason}",
                    def.name,
                    def.var_type.name,
                    operation_label(operation_name),
                ),
                path:    Some(def.name.clone()),
            });
        }
    }
    Ok(())
}

// ── Enum membership — § 5.6.1 and § 6.1.2 for the one kind the schema fully
// ── specifies (#1362) ────────────────────────────────────────────────────────

/// How deep the walk follows nested lists and input objects; a value nested deeper is
/// refused, never passed unchecked.
///
/// The recursion is driven by the *value*, which is finite, so this is a stack
/// guard and not a termination argument: a self-referential input object like
/// `OrderWhereInput._and: [OrderWhereInput!]` recurses only as far as the client
/// actually nested. It is `value_json`'s literal-nesting cap, counted the same way, so
/// a literal that parsed is never refused here; a variable or a request body, which
/// that cap never sees, is held to the same depth.
const MAX_WALK_DEPTH: usize = crate::graphql::value_json::MAX_DEPTH;

/// The refusal of a value under `subject` nested past [`MAX_WALK_DEPTH`] at `path`.
fn too_deep(subject: &str, path: &str) -> FraiseQLError {
    FraiseQLError::Validation {
        message: format!(
            "{subject}: the value at `{path}` nests deeper than the {MAX_WALK_DEPTH}-level limit"
        ),
        path:    Some(path.to_string()),
    }
}

/// At most this many members are named in a refusal before it summarises.
const MAX_MEMBERS_LISTED: usize = 12;

/// Adjudicate the values written at a mutation's arguments, from a **resolved**
/// argument map: enum membership (#1362), built-in scalars at every depth, and the keys
/// of every input object (#1528).
///
/// This is the entry the mutation chokepoint uses, and the reason it takes a map
/// rather than a document's `[GraphQLArgument]`: `execute_mutation_impl` is where
/// every transport that writes converges, and REST, gRPC and MCP arrive there
/// with a JSON payload and no GraphQL document at all. Inline literals are
/// already merged into that same map (#719), so one call covers a literal, a
/// variable and a payload alike.
///
/// `provided` is the map arguments are read out of — the value under each
/// argument's own name. An argument with no entry is not adjudicated; whether it
/// was required is the mutation runner's question, asked a few lines later. A
/// `localized` argument or input field is a locale map by the time this runs, its
/// locales and shape checked by its own strict pass (`localized_input`): its type is not
/// walked, and each label of a localized input field is held to the field's rules.
///
/// Wider than the read path's walk on purpose. A read's input objects are predicates
/// (`where:`) with their own operators and surface; a write's are records whose every
/// field is bound into the function, so a value of the wrong type there is a wrong
/// value in the database (or a cast error quoting it), and an undeclared key is data
/// the function was never written to receive.
///
/// # Errors
///
/// Returns [`FraiseQLError::Validation`] naming the path to the offending field
/// and, as the case may be, the members its enum declares, the scalar type it
/// declares, or that its input type does not declare the key.
pub fn validate_mutation_argument_values(
    schema: &CompiledSchema,
    field_label: &str,
    declared: &[ArgumentDefinition],
    provided: Option<&Value>,
) -> Result<()> {
    let Some(map) = provided.and_then(Value::as_object) else {
        return Ok(());
    };
    for arg in declared.iter().filter(|arg| !arg.localized) {
        let Some(value) = map.get(&arg.name) else {
            continue;
        };
        walk_field_type(schema, Rules::WRITE, field_label, &arg.name, &arg.arg_type, value, 0)?;
    }
    Ok(())
}

/// What a walk adjudicates besides a list's item nullability, which every walk does
/// (#1614).
#[derive(Debug, Clone, Copy)]
struct Rules {
    /// Enum membership.
    enums:    bool,
    /// Built-in scalars under input objects and lists: a `where` operand, a write's field.
    scalars:  bool,
    /// Undeclared input keys.
    write:    bool,
    /// The rules an input field declares: what introspection publishes on the field.
    declared: bool,
    /// The value is a document literal, where a `{"$var": …}` object is a variable
    /// reference: its value is adjudicated against the variable's own declaration
    /// ([`validate_enum_variable_values`]), so the walk leaves it (#1610). Anywhere else
    /// (a variable's value, a resolved map, a REST payload) such an object is data.
    literal:  bool,
}

impl Rules {
    /// The read paths' document literals: enum membership (module header).
    const LITERAL: Self = Self {
        enums:    true,
        scalars:  false,
        write:    false,
        declared: false,
        literal:  true,
    };
    /// The read paths' variable values: enum membership.
    const READ: Self = Self {
        enums:    true,
        scalars:  false,
        write:    false,
        declared: false,
        literal:  false,
    };
    /// A read's **resolved** arguments: item nullability, every built-in scalar under an
    /// input object or a list and every rule an input field declares, however it was
    /// written and whichever transport carried it.
    /// Enum membership is the document and variable walks' question, which can name the
    /// variable a value came from; a resolved value cannot.
    const RESOLVED: Self = Self {
        enums:    false,
        scalars:  true,
        write:    false,
        declared: true,
        literal:  false,
    };
    /// A mutation's arguments: everything (#1528).
    const WRITE: Self = Self {
        enums:    true,
        scalars:  true,
        write:    true,
        declared: true,
        literal:  false,
    };

    /// Whether `value` is a variable reference this walk leaves to the variable's own check.
    fn leaves(self, value: &Value) -> bool {
        self.literal && value_json::variable_name(value).is_some()
    }
}

/// Adjudicate enum membership for the **literals** a document writes at a field's
/// arguments (#1362).
///
/// The read path's counterpart to [`validate_mutation_argument_values`], for enums only. A value
/// that is a variable *reference* is skipped here and adjudicated by
/// [`validate_enum_variable_values`] against its own declaration, so neither
/// check has to resolve the other's half and a reference cannot be mistaken for
/// an object whose single key happens to be the variable marker.
///
/// # Errors
///
/// Returns [`FraiseQLError::Validation`] as above.
pub fn validate_enum_argument_literals(
    schema: &CompiledSchema,
    field_label: &str,
    declared: &[ArgumentDefinition],
    provided: &Arguments,
) -> Result<()> {
    for arg in provided {
        let Some(def) = declared.iter().find(|d| d.name == arg.name) else {
            continue;
        };
        let value = value_json::decode(&arg.value_json)?;
        if value_json::variable_name(&value).is_some() {
            continue;
        }
        walk_field_type(schema, Rules::LITERAL, field_label, &arg.name, &def.arg_type, &value, 0)?;
    }
    Ok(())
}

/// Adjudicate enum membership for supplied variable values against their own
/// declarations — § 6.1.2, for enums (#1362).
///
/// Kept separate from [`validate_variable_values`] rather than folded into it
/// because that function answers a question about built-in scalars and needs no
/// schema; this one cannot be asked without one. They are called together at
/// every site, so the pair is the check.
///
/// # Errors
///
/// Returns [`FraiseQLError::Validation`] naming the variable and the members its
/// enum declares.
pub fn validate_enum_variable_values(
    schema: &CompiledSchema,
    operation_name: Option<&str>,
    variable_defs: &[VariableDefinition],
    values: Option<&Value>,
) -> Result<()> {
    let Some(map) = values.and_then(Value::as_object) else {
        return Ok(());
    };
    for def in variable_defs {
        let Some(value) = map.get(&def.name) else {
            continue;
        };
        let subject = format!("Variable `${}`{}", def.name, operation_label(operation_name));
        walk_type_ref(schema, Rules::READ, &subject, "", &def.var_type.name, value, 0)?;
    }
    Ok(())
}

/// Hold a read's **resolved** arguments to their declared types, before any SQL runs.
///
/// Two values are refused: a `null` item at a `[T!]` position (#1614), and a built-in
/// scalar under an input object or a list holding a value of another type.
///
/// Run on the map the read is answered from, after inline literals and variables are merged
/// and nested `$var` references substituted, by both producers of a
/// [`QueryMatch`](crate::runtime::QueryMatch) (the GraphQL matcher, and
/// `QueryMatch::with_client_arguments`, which every other transport takes a client's
/// arguments through) and by a subscription's argument resolution. `argument` looks one up
/// by name. So a value is refused however it was written, and whichever transport carried
/// it: a `nin: [null, …]` reached SQL as `NOT IN (NULL, …)`, which is never true, and
/// answered with no rows, and a `where` operand of another type reached the database's
/// cast, whose error quoted it.
///
/// A scalar is held to the one rule a built-in scalar's value is held to everywhere
/// (`Scalar::rejection`), the rule an argument's literal and a variable's value are held
/// to. A scalar written at the argument itself is that check's, not this walk's.
///
/// `declared` is the field's published argument list
/// ([`QueryDefinition::graphql_arguments`](crate::schema::QueryDefinition::graphql_arguments)),
/// which types `where` with its derived filter input. A localized argument holds a locale
/// map, checked by its own pass.
///
/// Only an argument holding an object or a list is walked: the walk's per-item paths and
/// input-type lookups, and `field_label`, are paid only by a request they could refuse.
///
/// # Errors
///
/// Returns [`FraiseQLError::Validation`] naming the field, the path to the value and, for
/// a scalar, its type and the shape written, never the value.
pub fn validate_resolved_arguments<'a>(
    schema: &CompiledSchema,
    field_label: impl Fn() -> String,
    declared: &[ArgumentDefinition],
    argument: impl Fn(&str) -> Option<&'a Value>,
) -> Result<()> {
    for arg in declared.iter().filter(|arg| !arg.localized) {
        let Some(value) = argument(&arg.name).filter(|value| value.is_object() || value.is_array())
        else {
            continue;
        };
        walk_field_type(
            schema,
            Rules::RESOLVED,
            &field_label(),
            &arg.name,
            &arg.arg_type,
            value,
            0,
        )?;
    }
    Ok(())
}

/// Hold every enum in a fact-table root's request to the enum its published argument type
/// declares, as [`validate_enum_argument_literals`] holds a list root's document.
///
/// A fact-table root is dispatched by its name's suffix, before the matcher's argument
/// passes, and reads one map in which the document's literals and the variables' values are
/// already merged, so the walk cannot name the variable a value came from; it names the
/// path to it, which is what a list root's literal refusal names.
///
/// # Errors
///
/// Returns [`FraiseQLError::Validation`] naming the field, the path, the enum and its
/// members, never the value.
pub fn validate_fact_root_enums<'a>(
    schema: &CompiledSchema,
    field_label: impl Fn() -> String,
    declared: &[ArgumentDefinition],
    argument: impl Fn(&str) -> Option<&'a Value>,
) -> Result<()> {
    for arg in declared {
        let Some(value) = argument(&arg.name) else {
            continue;
        };
        walk_field_type(schema, Rules::READ, &field_label(), &arg.name, &arg.arg_type, value, 0)?;
    }
    Ok(())
}

/// Walk a compiled [`FieldType`] against `value`, adjudicating every enum under it
/// (and, under [`Rules::WRITE`], every built-in scalar and input key).
fn walk_field_type(
    schema: &CompiledSchema,
    rules: Rules,
    subject: &str,
    path: &str,
    declared: &FieldType,
    value: &Value,
    depth: usize,
) -> Result<()> {
    if value.is_null() || rules.leaves(value) {
        return Ok(());
    }
    if depth > MAX_WALK_DEPTH {
        return Err(too_deep(subject, path));
    }
    match declared {
        FieldType::List {
            item,
            nullable_items,
        } => walk_list(subject, path, *nullable_items, value, depth, |v, p, d| {
            walk_field_type(schema, rules, subject, p, item, v, d)
        }),
        FieldType::Enum(name) if rules.enums => {
            check_membership(schema, subject, path, name, value)
        },
        FieldType::Enum(_) => Ok(()),
        // The compiler emits an input-type reference as `Object`, never `Input`
        // (`parse_field_type` has no `Input` variant), so both have to resolve
        // through the input registry — the same pairing `execute_mutation_impl`
        // makes when it decides whether an argument is a structured input.
        FieldType::Object(name) | FieldType::Input(name) => {
            walk_input_object(schema, rules, subject, path, name, value, depth)
        },
        other => match Scalar::from_field_type(other) {
            Some(scalar) if rules.scalars => check_scalar(subject, path, scalar, value),
            _ => Ok(()),
        },
    }
}

/// Walk a **written** GraphQL type reference — the form an input field and a
/// variable declaration carry — against `value`.
///
/// Input fields store their type as a string (`"[OrderStatus!]"`), not a
/// [`FieldType`], so the wrappers are peeled here rather than matched.
fn walk_type_ref(
    schema: &CompiledSchema,
    rules: Rules,
    subject: &str,
    path: &str,
    declared: &str,
    value: &Value,
    depth: usize,
) -> Result<()> {
    if rules.leaves(value) {
        return Ok(());
    }
    if depth > MAX_WALK_DEPTH {
        return Err(too_deep(subject, path));
    }
    let declared = declared.trim();
    // `!` before `[`: `[X]!` peels to `[X]` and then to `X`, and `[X!]` to `X!`
    // to `X`. Peeling brackets first would leave a stray `!` on the inner name.
    if let Some(inner) = declared.strip_suffix('!') {
        return walk_type_ref(schema, rules, subject, path, inner, value, depth);
    }
    if let Some(inner) = declared.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        let nullable_items = !inner.trim_end().ends_with('!');
        return walk_list(subject, path, nullable_items, value, depth, |v, p, d| {
            walk_type_ref(schema, rules, subject, p, inner, v, d)
        });
    }
    if value.is_null() {
        return Ok(());
    }
    if schema.find_enum(declared).is_some() {
        if !rules.enums {
            return Ok(());
        }
        return check_membership(schema, subject, path, declared, value);
    }
    if let (true, Some(scalar)) = (rules.scalars, Scalar::from_type_name(declared)) {
        return check_scalar(subject, path, scalar, value);
    }
    walk_input_object(schema, rules, subject, path, declared, value, depth)
}

/// Apply `walk` to each element of a list value, refusing a `null` element of a list whose
/// items are non-null (`[T!]`, § 3.11 input coercion, #1614).
///
/// A value that is not an array is walked as a single element rather than
/// skipped: § 3.11 lets a bare value stand for a one-element list, and that
/// coercion is how `where: {status: {in: PENDING}}` is written in practice. A
/// list declaration must not become a hole an unchecked enum fits through.
fn walk_list(
    subject: &str,
    path: &str,
    nullable_items: bool,
    value: &Value,
    depth: usize,
    mut walk: impl FnMut(&Value, &str, usize) -> Result<()>,
) -> Result<()> {
    match value.as_array() {
        Some(items) => {
            for (index, item) in items.iter().enumerate() {
                let at = format!("{path}[{index}]");
                if item.is_null() && !nullable_items {
                    return Err(FraiseQLError::Validation {
                        message: format!(
                            "{subject} at `{at}` is null, but the list's items are non-null"
                        ),
                        path:    Some(at),
                    });
                }
                walk(item, &at, depth + 1)?;
            }
            Ok(())
        },
        None => walk(value, path, depth + 1),
    }
}

/// Walk the fields of a declared input object, if `name` is one.
///
/// A name that is not a registered input object resolves to nothing and is
/// passed through: a custom scalar, an output object or a type this schema does
/// not declare is not this check's business.
fn walk_input_object(
    schema: &CompiledSchema,
    rules: Rules,
    subject: &str,
    path: &str,
    name: &str,
    value: &Value,
    depth: usize,
) -> Result<()> {
    let (Some(input_type), Some(object)) = (schema.find_input_type(name), value.as_object()) else {
        return Ok(());
    };
    let child_path = |key: &str| {
        if path.is_empty() {
            key.to_string()
        } else {
            format!("{path}.{key}")
        }
    };
    if rules.write {
        // § 5.6.2: every key must name a field the input type declares, under its surface
        // name or its stored one (the two spellings the loop below accepts).
        let declares = |key: &str| {
            input_type
                .fields
                .iter()
                .any(|f| f.name == key || schema.display_name(&f.name) == key)
        };
        if let Some(key) = object.keys().find(|key| !declares(key)) {
            let at = child_path(key);
            return Err(FraiseQLError::Validation {
                message: format!("{subject} at `{at}`: input type `{name}` declares no such field"),
                path:    Some(at),
            });
        }
    }
    for field in &input_type.fields {
        // The client writes the *surface* name, which under `camelCase` differs
        // from the stored one. Both are accepted: `display_name` is what the
        // required-field check (#414) looks the value up by, and the canonical
        // name is what a payload arriving over REST or gRPC carries. Validating
        // only one of the two would leave the other transport's enums unchecked
        // — and a value present under either key is a value that reaches SQL.
        let surface = schema.display_name(&field.name);
        // One field carries one value. Given under both spellings, the value checked here
        // and the value a later step reads would be two separate choices, so the object is
        // refused whatever either holds.
        if surface != field.name
            && object.contains_key(surface.as_str())
            && object.contains_key(&field.name)
        {
            let at = child_path(&surface);
            return Err(FraiseQLError::Validation {
                message: format!(
                    "{subject} at `{at}`: input type `{name}` field `{surface}` is given twice, \
                     also as `{}`",
                    field.name
                ),
                path:    Some(at),
            });
        }
        let value = object
            .get(surface.as_str())
            .or_else(|| (surface != field.name).then(|| object.get(&field.name)).flatten());
        let Some(value) = value else {
            continue;
        };
        let child = child_path(&surface);
        // A localized field holds a locale map by now, its locales and shape checked by
        // its own pass. Each label is a value of the field, held to its rules.
        if rules.write && field.localized {
            if let (true, Some(labels)) = (rules.declared, value.as_object()) {
                for (locale, label) in labels {
                    check_declared(subject, &format!("{child}.{locale}"), field, label)?;
                }
            }
            continue;
        }
        walk_type_ref(schema, rules, subject, &child, &field.field_type, value, depth + 1)?;
        if rules.declared {
            check_declared(subject, &child, field, value)?;
        }
    }
    Ok(())
}

/// Hold `value`, written at `field`, to every rule the field declares: the first rule it
/// breaks refuses it, naming the path and the rule's kind, never the value. A list's
/// items are each held to the rules, as a bare value standing for a one-element list is.
fn check_declared(
    subject: &str,
    path: &str,
    field: &InputFieldDefinition,
    value: &Value,
) -> Result<()> {
    if field.validation_rules.is_empty() || value.is_null() {
        return Ok(());
    }
    if let Some(items) = value.as_array() {
        for (index, item) in items.iter().enumerate() {
            check_declared(subject, &format!("{path}[{index}]"), field, item)?;
        }
        return Ok(());
    }
    let Some((rule, kind)) = field_rules::first_broken(&field.validation_rules, value) else {
        return Ok(());
    };
    // A pattern's message is the author's text, published with the rule.
    let because = match rule {
        ValidationRule::Pattern {
            message: Some(message),
            ..
        } => format!(": {message}"),
        _ => String::new(),
    };
    Err(FraiseQLError::Validation {
        message: format!("{subject} at `{path}` breaks the field's `{kind}` rule{because}"),
        path:    Some(path.to_string()),
    })
}

/// Hold one value a transport parsed for `name`, of `field_type`, to its scalar's rule.
///
/// The rule is the one every built-in scalar's value is held to: a GraphQL argument, a
/// variable and a resolved `where` operand. A type that is not a built-in scalar is not
/// adjudicated.
///
/// # Errors
///
/// Returns [`FraiseQLError::Validation`] naming `name`, its type and the shape written,
/// never the value.
pub fn check_scalar_value(name: &str, field_type: &FieldType, value: &Value) -> Result<()> {
    match Scalar::from_field_type(field_type) {
        Some(scalar) => check_scalar("The value", name, scalar, value),
        None => Ok(()),
    }
}

/// A built-in scalar at `path` must hold a value of its type (#1528).
fn check_scalar(subject: &str, path: &str, scalar: Scalar, value: &Value) -> Result<()> {
    match scalar.rejection(value) {
        None => Ok(()),
        // The value is described, never quoted back (#1197).
        Some(reason) => Err(FraiseQLError::Validation {
            message: format!(
                "{subject} at `{path}` has type `{}`, but the request wrote {reason}",
                scalar.name()
            ),
            path:    Some(path.to_string()),
        }),
    }
}

/// The adjudication itself: `value` must name a member of `enum_name`.
fn check_membership(
    schema: &CompiledSchema,
    subject: &str,
    path: &str,
    enum_name: &str,
    value: &Value,
) -> Result<()> {
    let Some(def) = schema.find_enum(enum_name) else {
        return Ok(());
    };
    // A GraphQL enum value is a bare name, which JSON carries as a string —
    // `value_json` encodes a literal `PENDING` and a variable-supplied
    // `"PENDING"` identically, which is what lets one check cover both paths.
    if let Some(written) = value.as_str() {
        if def.values.iter().any(|member| member.name == written) {
            return Ok(());
        }
    }
    let wrote = if value.is_string() {
        "a name that is not one of its members".to_string()
    } else {
        format!("{} , which is not a name at all", json_shape(value))
    };
    let at = if path.is_empty() {
        String::new()
    } else {
        format!(" at `{path}`")
    };
    Err(FraiseQLError::Validation {
        // The offending value is described, never quoted back — the same rule
        // the scalar half follows, and for the same reason (#1197). The members
        // are safe to name: introspection publishes exactly this list.
        message: format!(
            "{subject}{at} has enum type `{enum_name}`, but the document wrote {wrote}. \
             Valid members: {}",
            member_list(def)
        ),
        path:    (!path.is_empty()).then(|| path.to_string()),
    })
}

/// The members of `def`, capped so a large enum does not produce an unreadable
/// error.
fn member_list(def: &EnumDefinition) -> String {
    let total = def.values.len();
    let shown: Vec<&str> =
        def.values.iter().take(MAX_MEMBERS_LISTED).map(|v| v.name.as_str()).collect();
    if total > shown.len() {
        format!("{} (and {} more)", shown.join(", "), total - shown.len())
    } else {
        shown.join(", ")
    }
}

/// The " in operation ..." clause an error message carries, or nothing for an
/// anonymous operation.
fn operation_label(operation_name: Option<&str>) -> String {
    operation_name.map_or_else(String::new, |name| format!(" in operation `{name}`"))
}

#[cfg(test)]
#[path = "argument_value_validation_tests.rs"]
mod argument_value_validation_tests;

#[cfg(test)]
#[path = "argument_value_rules_tests.rs"]
mod argument_value_rules_tests;
