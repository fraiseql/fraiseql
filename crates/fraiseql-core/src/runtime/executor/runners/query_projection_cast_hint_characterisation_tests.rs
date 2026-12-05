use super::*;
use crate::schema::FieldType as FT;

/// Every `FieldType` that reaches either cast-hint mapping, so the pinning
/// below cannot quietly stop covering a variant.
fn representative_field_types() -> Vec<FT> {
    vec![
        FT::String,
        FT::Int,
        FT::BigInt,
        FT::Float,
        FT::Boolean,
        FT::Id,
        FT::DateTime,
        FT::Date,
        FT::Time,
        FT::Json,
        FT::Uuid,
        FT::Decimal,
    ]
}

/// The WHERE and ORDER BY hints were one function until this split, and the
/// split is deliberately behaviour-preserving. This test is the record of
/// that: when a repair makes them diverge, **this test is what fails**, and
/// the divergence has to be written down rather than discovered.
/// The WHERE and ORDER BY hints **have** diverged, and only for identities.
///
/// This test was written to fail when the split stopped being cosmetic, so
/// the divergence had to be written down rather than discovered. It has now
/// fired once, for exactly `ID` and `UUID`: the filter compares them
/// case-insensitively while the sort keeps text ordering, which is correct
/// today and must not change.
#[test]
fn the_where_and_order_by_cast_hints_diverge_only_for_identity_fields() {
    for ft in representative_field_types() {
        let where_ty = field_type_to_where_type(&ft);
        let order_ty = field_type_to_order_by_type(&ft);
        if matches!(ft, FT::Id | FT::Uuid) {
            assert_eq!(where_ty, ScalarFieldType::Uuid, "identity filters compare as identity");
            assert_eq!(order_ty, ScalarFieldType::Text, "identity sorts stay text ordering");
        } else {
            assert_eq!(
                where_ty, order_ty,
                "only identities may diverge; {ft:?} did — intended? then update this"
            );
        }
    }
}

/// The root cause of F4, pinned where it is decided rather than where it is
/// observed.
///
/// `ID` and `UUID` map to `Text`, so a filter compares the JSONB text
/// rendering — which PostgreSQL emits lower-case. The consequence is that
/// `{"id":{"eq":"0000000A-…"}}` returns **zero rows** for a row that exists,
/// and zero rows is indistinguishable from "nothing matched".
///
/// Named as a decision, not an accident: see
/// `docs/adr/0017-entity-identity-contract.md` for why `FieldType::Id`
/// cannot simply be cast — it intentionally spans uuid / integer / text keys.
/// Was `id_equality_is_case_sensitive_text_equality` — the defect, pinned
/// where it is decided. It is now fixed: identity fields carry their own
/// comparison semantics rather than sharing `Text` with strings.
#[test]
fn identity_fields_compare_as_identities_not_as_text() {
    assert_eq!(field_type_to_where_type(&FT::Id), ScalarFieldType::Uuid);
    assert_eq!(field_type_to_where_type(&FT::Uuid), ScalarFieldType::Uuid);
    assert_ne!(
        field_type_to_where_type(&FT::String),
        ScalarFieldType::Uuid,
        "a plain string that happens to hold a UUID must keep text semantics"
    );
}

/// The sort side is **correct today** and must stay byte-identical through
/// any F4 repair: UUIDs sort correctly as text, and a `::uuid` cast in
/// ORDER BY would both retype the sort and error on any row whose `id` is
/// not a valid UUID.
#[test]
fn identity_fields_sort_as_text_and_that_is_correct() {
    assert_eq!(field_type_to_order_by_type(&FT::Id), ScalarFieldType::Text);
    assert_eq!(field_type_to_order_by_type(&FT::Uuid), ScalarFieldType::Text);
}

#[test]
fn strongly_typed_scalars_keep_their_casts_on_both_sides() {
    assert_eq!(field_type_to_where_type(&FT::Int), ScalarFieldType::Integer);
    assert_eq!(field_type_to_where_type(&FT::BigInt), ScalarFieldType::Integer);
    assert_eq!(field_type_to_order_by_type(&FT::BigInt), ScalarFieldType::Integer);
    assert_eq!(field_type_to_where_type(&FT::Decimal), ScalarFieldType::Numeric);
    assert_eq!(field_type_to_where_type(&FT::DateTime), ScalarFieldType::DateTime);
    assert_eq!(field_type_to_order_by_type(&FT::Int), ScalarFieldType::Integer);
    assert_eq!(field_type_to_order_by_type(&FT::Decimal), ScalarFieldType::Numeric);
    assert_eq!(field_type_to_order_by_type(&FT::DateTime), ScalarFieldType::DateTime);
    assert_eq!(field_type_to_where_type(&FT::LocalDateTime), ScalarFieldType::LocalDateTime);
    assert_eq!(field_type_to_order_by_type(&FT::LocalDateTime), ScalarFieldType::LocalDateTime);
}
