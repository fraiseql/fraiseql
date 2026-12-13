//! Field introspection helpers.
//!
//! Converts `FieldDefinition`, `FieldType`, and validation rules from the compiled
//! schema into their `__Field`, `__InputValue`, and related introspection types.

use super::{
    super::{
        CompiledSchema, FieldDefinition, FieldType, LOCALIZED_INPUT_TYPE,
        LOCALIZED_STRING_INPUT_TYPE, LOCALIZED_STRING_TYPE, TRANSLATIONS_SUFFIX,
    },
    types::{
        IntrospectionField, IntrospectionInputValue, IntrospectionType,
        IntrospectionValidationRule, TypeKind,
    },
};

// =============================================================================
// Field and type-reference helpers (used by IntrospectionBuilder)
// =============================================================================

/// Build `__Field` introspection from `FieldDefinition`.
pub(super) fn build_field(field: &FieldDefinition) -> IntrospectionField {
    IntrospectionField {
        name:               field.output_name().to_string(),
        description:        field.description.clone(),
        // #1513: a localized field takes `locale:`; no other field has arguments.
        args:               if field.localized {
            vec![locale_argument()]
        } else {
            vec![]
        },
        field_type:         field_type_to_introspection(
            &field.field_type,
            field.published_nullable(),
        ),
        is_deprecated:      field.is_deprecated(),
        deprecation_reason: field.deprecation_reason().map(ToString::to_string),
    }
}

/// A localized field's translations sibling (#1513): `<field>Translations:
/// [LocalizedString!]!`, every allowed label of the field.
pub(super) fn build_translations_field(field: &FieldDefinition) -> IntrospectionField {
    let element = non_null(type_ref_with_kind(LOCALIZED_STRING_TYPE, TypeKind::Object));
    IntrospectionField {
        name:               format!("{}{TRANSLATIONS_SUFFIX}", field.output_name()),
        description:        Some(format!(
            "Every allowed locale's label of `{}`, in the order of the allowed locales.",
            field.output_name()
        )),
        args:               vec![],
        field_type:         non_null(IntrospectionType {
            kind:               TypeKind::List,
            name:               None,
            description:        None,
            fields:             None,
            interfaces:         None,
            possible_types:     None,
            enum_values:        None,
            input_fields:       None,
            of_type:            Some(Box::new(element)),
            specified_by_u_r_l: None,
        }),
        is_deprecated:      field.is_deprecated(),
        deprecation_reason: field.deprecation_reason().map(ToString::to_string),
    }
}

/// `LocalizedString { locale: String! value: String! }`, the element of every translations
/// sibling (#1513).
pub(super) fn build_localized_string_type() -> IntrospectionType {
    let field = |name: &str, description: &str| IntrospectionField {
        name:               name.to_string(),
        description:        Some(description.to_string()),
        args:               vec![],
        field_type:         non_null(type_ref("String")),
        is_deprecated:      false,
        deprecation_reason: None,
    };
    IntrospectionType {
        kind:               TypeKind::Object,
        name:               Some(LOCALIZED_STRING_TYPE.to_string()),
        description:        Some("One locale's label of a localized field.".to_string()),
        fields:             Some(vec![
            field("locale", "The locale tag."),
            field("value", "The label in that locale."),
        ]),
        interfaces:         Some(vec![]),
        possible_types:     None,
        enum_values:        None,
        input_fields:       None,
        of_type:            None,
        specified_by_u_r_l: None,
    }
}

/// `LocalizedInput` and `LocalizedStringInput`, the input types of localized arguments and
/// input fields (#1513).
pub(super) fn build_localized_input_types() -> [IntrospectionType; 2] {
    let value =
        |name: &str, description: &str, input_type: IntrospectionType| IntrospectionInputValue {
            name: name.to_string(),
            description: Some(description.to_string()),
            input_type,
            default_value: None,
            is_deprecated: false,
            deprecation_reason: None,
            validation_rules: vec![],
        };
    let input_object =
        |name: &str, description: &str, fields: Vec<IntrospectionInputValue>| IntrospectionType {
            kind:               TypeKind::InputObject,
            name:               Some(name.to_string()),
            description:        Some(description.to_string()),
            fields:             None,
            interfaces:         None,
            possible_types:     None,
            enum_values:        None,
            input_fields:       Some(fields),
            of_type:            None,
            specified_by_u_r_l: None,
        };
    let list_of_translations = IntrospectionType {
        kind:               TypeKind::List,
        name:               None,
        description:        None,
        fields:             None,
        interfaces:         None,
        possible_types:     None,
        enum_values:        None,
        input_fields:       None,
        of_type:            Some(Box::new(non_null(type_ref_with_kind(
            LOCALIZED_STRING_INPUT_TYPE,
            TypeKind::InputObject,
        )))),
        specified_by_u_r_l: None,
    };
    [
        input_object(
            LOCALIZED_INPUT_TYPE,
            "A localized value: exactly one of `value` (the request locale's label) and \
             `translations`.",
            vec![
                value("value", "The request locale's label.", type_ref("String")),
                value("translations", "Labels by locale.", list_of_translations),
            ],
        ),
        input_object(
            LOCALIZED_STRING_INPUT_TYPE,
            "One locale's label; a null value removes it.",
            vec![
                value("locale", "An allowed locale.", non_null(type_ref("String"))),
                value("value", "The label, or null to remove it.", type_ref("String")),
            ],
        ),
    ]
}

/// `inner`, wrapped in `NON_NULL`.
fn non_null(inner: IntrospectionType) -> IntrospectionType {
    wrap(TypeKind::NonNull, inner)
}

/// A localized field's `locale: String` argument (#1513).
fn locale_argument() -> IntrospectionInputValue {
    IntrospectionInputValue {
        name:               crate::runtime::LOCALE_ARGUMENT.to_string(),
        description:        Some(
            "Read this field in another allowed locale than the request's.".to_string(),
        ),
        input_type:         type_ref("String"),
        default_value:      None,
        is_deprecated:      false,
        deprecation_reason: None,
        validation_rules:   vec![],
    }
}

/// Convert a `FieldType` to its introspection type, wrapping it in `NON_NULL` when not
/// `nullable`, with each list level's items as the type declares them (`[T]` or `[T!]`, at
/// any depth, #1586).
///
/// The one rendering for every position: an output field, an argument (#1614: arguments
/// used to publish every item nullable, so a client was told it may send `[null]` to a
/// `[T!]` argument) and the SDL, which is rendered from this model. It is what responses are
/// completed against (#1522) and what argument values are adjudicated against.
pub(super) fn field_type_to_introspection(
    field_type: &FieldType,
    nullable: bool,
) -> IntrospectionType {
    let inner = match field_type {
        FieldType::Int => type_ref("Int"),
        FieldType::BigInt => type_ref("BigInt"),
        FieldType::Float => type_ref("Float"),
        // A bit vector's value IS its text form (`0`/`1` characters), and a
        // sparse vector's is `{1:0.5}/1000`, so both introspect as the scalar a
        // client actually receives (#959).
        FieldType::String | FieldType::BitVector | FieldType::SparseVector => type_ref("String"),
        FieldType::Boolean => type_ref("Boolean"),
        FieldType::Id => type_ref("ID"),
        FieldType::DateTime => type_ref("DateTime"),
        FieldType::LocalDateTime => type_ref("LocalDateTime"),
        FieldType::Date => type_ref("Date"),
        FieldType::Time => type_ref("Time"),
        FieldType::Uuid => type_ref("UUID"),
        // JSON and the dense float vectors are both exposed as JSON
        FieldType::Json | FieldType::Vector | FieldType::HalfVector => type_ref("JSON"),
        FieldType::Decimal => type_ref("Decimal"),
        FieldType::Scalar(name) => type_ref(name), // Rich/custom scalars
        FieldType::Object(name) => type_ref_with_kind(name, TypeKind::Object),
        FieldType::Enum(name) => type_ref_with_kind(name, TypeKind::Enum),
        FieldType::Input(name) => type_ref_with_kind(name, TypeKind::InputObject),
        FieldType::Interface(name) => type_ref_with_kind(name, TypeKind::Interface),
        FieldType::Union(name) => type_ref_with_kind(name, TypeKind::Union),
        FieldType::List {
            item,
            nullable_items,
        } => wrap(TypeKind::List, field_type_to_introspection(item, *nullable_items)),
    };

    if nullable { inner } else { non_null(inner) }
}

/// A `LIST` or `NON_NULL` wrapper around `of_type`.
fn wrap(kind: TypeKind, of_type: IntrospectionType) -> IntrospectionType {
    IntrospectionType {
        kind,
        name: None,
        description: None,
        fields: None,
        interfaces: None,
        possible_types: None,
        enum_values: None,
        input_fields: None,
        of_type: Some(Box::new(of_type)),
        specified_by_u_r_l: None,
    }
}

/// Create a named type reference node with `TypeKind::Scalar`.
///
/// Used for built-in and custom scalar types. For composite types (Object,
/// Enum, `InputObject`, Interface, Union) use [`type_ref_with_kind`] instead.
pub fn type_ref(name: &str) -> IntrospectionType {
    type_ref_with_kind(name, TypeKind::Scalar)
}

/// Create a named type reference node with the given `TypeKind`.
///
/// Introspection clients (`GraphiQL`, code-generators) rely on the `kind`
/// field to distinguish Object from Enum from `InputObject` etc. Hardcoding
/// `Scalar` for every named type breaks tooling that reads `__schema`.
pub fn type_ref_with_kind(name: &str, kind: TypeKind) -> IntrospectionType {
    IntrospectionType {
        kind,
        name: Some(name.to_string()),
        description: None,
        fields: None,
        interfaces: None,
        possible_types: None,
        enum_values: None,
        input_fields: None,
        of_type: None,
        specified_by_u_r_l: None,
    }
}

/// Convert a `ValidationRule` to its introspection representation.
///
/// A pattern is published as the regex the server matches with, anchored at both ends, so
/// a client checking with it accepts and refuses what the server does.
pub(super) fn build_validation_rule(
    rule: &crate::validation::rules::ValidationRule,
) -> IntrospectionValidationRule {
    use crate::validation::{field_rules::kind, rules::ValidationRule};

    let bare = IntrospectionValidationRule {
        rule_type:       kind(rule).to_string(),
        pattern:         None,
        pattern_message: None,
        min:             None,
        max:             None,
        allowed_values:  None,
        algorithm:       None,
        field_reference: None,
        operator:        None,
        field_list:      None,
        rules:           None,
        description:     None,
    };
    let length = |bound: Option<usize>| bound.map(|v| i64::try_from(v).unwrap_or(i64::MAX));
    let described = |text: &str| Some(text.to_string());

    match rule {
        ValidationRule::Required => IntrospectionValidationRule {
            description: described("Field is required"),
            ..bare
        },
        ValidationRule::Pattern { pattern, message } => IntrospectionValidationRule {
            pattern: Some(pattern.regex().as_str().to_string()),
            pattern_message: message.clone(),
            description: message.clone(),
            ..bare
        },
        ValidationRule::Length { min, max } => IntrospectionValidationRule {
            min: length(*min),
            max: length(*max),
            ..bare
        },
        ValidationRule::Range { min, max } => IntrospectionValidationRule {
            min: *min,
            max: *max,
            ..bare
        },
        ValidationRule::Enum { values } => IntrospectionValidationRule {
            allowed_values: Some(values.clone()),
            ..bare
        },
        ValidationRule::Checksum { algorithm } => IntrospectionValidationRule {
            algorithm: Some(algorithm.clone()),
            ..bare
        },
        ValidationRule::CrossField { field, operator } => IntrospectionValidationRule {
            field_reference: Some(field.clone()),
            operator: Some(operator.clone()),
            ..bare
        },
        ValidationRule::Conditional { .. } => IntrospectionValidationRule {
            description: described("Conditional validation"),
            ..bare
        },
        ValidationRule::All(rules) => IntrospectionValidationRule {
            rules: Some(rules.iter().map(build_validation_rule).collect()),
            description: described("All rules must pass"),
            ..bare
        },
        ValidationRule::Any(rules) => IntrospectionValidationRule {
            rules: Some(rules.iter().map(build_validation_rule).collect()),
            description: described("At least one rule must pass"),
            ..bare
        },
        ValidationRule::OneOf { fields } | ValidationRule::AnyOf { fields } => {
            IntrospectionValidationRule {
                field_list: Some(fields.clone()),
                ..bare
            }
        },
        ValidationRule::ConditionalRequired { .. } | ValidationRule::RequiredIfAbsent { .. } => {
            bare
        },
        ValidationRule::Email => IntrospectionValidationRule {
            description: described("Must be a valid email address"),
            ..bare
        },
        ValidationRule::Phone => IntrospectionValidationRule {
            description: described("Must be an E.164 phone number"),
            ..bare
        },
    }
}

/// The type reference an argument publishes.
pub fn arg_type_ref(arg: &super::super::ArgumentDefinition) -> IntrospectionType {
    // #1513: a localized argument takes `LocalizedInput`.
    if arg.localized {
        field_type_to_introspection(
            &FieldType::Input(LOCALIZED_INPUT_TYPE.to_string()),
            arg.nullable,
        )
    } else {
        field_type_to_introspection(&arg.arg_type, arg.nullable)
    }
}

/// Build `__InputValue` for a query/mutation/subscription argument.
pub(super) fn build_arg_input_value(
    arg: &super::super::ArgumentDefinition,
    schema: &CompiledSchema,
) -> IntrospectionInputValue {
    IntrospectionInputValue {
        name:               arg.name.clone(),
        description:        arg.description.clone(),
        input_type:         arg_type_ref(arg),
        default_value:      super::type_resolver::published_default(
            super::default_literal::argument_default(arg, schema),
            "argument",
            &arg.name,
        ),
        is_deprecated:      arg.is_deprecated(),
        deprecation_reason: arg.deprecation_reason().map(ToString::to_string),
        validation_rules:   vec![],
    }
}
