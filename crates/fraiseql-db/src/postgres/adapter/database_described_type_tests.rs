//! What a column is described as, from its PostgreSQL type alone: the decoder table
//! `decode_value` decodes its cells by. `postgres_adapter_pg.rs` checks the same against a
//! server, for every decoded and every refused type it lists.

#![allow(clippy::panic)] // Reason: test code, a wrong description is a test failure

use tokio_postgres::types::Type;

use super::described_type;
use crate::types::{DescribedType, NumericType};

#[test]
fn each_scalar_type_is_described_by_its_decoder() {
    for (ty, expected) in [
        (Type::INT2, DescribedType::Int2),
        (Type::INT4, DescribedType::Int4),
        (Type::INT8, DescribedType::Int8),
        (Type::FLOAT4, DescribedType::Float4),
        (Type::FLOAT8, DescribedType::Float8),
        (Type::BOOL, DescribedType::Bool),
        (Type::JSON, DescribedType::Json),
        (Type::JSONB, DescribedType::Json),
        (Type::TEXT, DescribedType::Text),
        (Type::VARCHAR, DescribedType::Text),
        (Type::UUID, DescribedType::Text),
        (Type::TIMESTAMPTZ, DescribedType::Text),
        (Type::TIMESTAMP, DescribedType::Text),
        (Type::DATE, DescribedType::Text),
        (Type::TIME, DescribedType::Text),
        (Type::TIMETZ, DescribedType::Text),
        (Type::OID, DescribedType::Text),
        (Type::CHAR, DescribedType::Text),
        (Type::INET, DescribedType::Text),
    ] {
        assert_eq!(described_type(&ty, -1), expected, "{ty}");
    }
}

#[test]
fn a_numeric_carries_its_type_modifier() {
    assert_eq!(
        described_type(&Type::NUMERIC, (10 << 16) + 2 + 4),
        DescribedType::Numeric(NumericType::Declared {
            precision: 10,
            scale:     2,
        })
    );
    assert_eq!(
        described_type(&Type::NUMERIC, -1),
        DescribedType::Numeric(NumericType::Unconstrained)
    );
}

#[test]
fn an_array_of_a_decoded_type_is_json() {
    for ty in [
        Type::INT4_ARRAY,
        Type::TEXT_ARRAY,
        Type::JSONB_ARRAY,
        Type::FLOAT8_ARRAY,
    ] {
        assert_eq!(described_type(&ty, -1), DescribedType::Json, "{ty}");
    }
}

#[test]
fn a_type_that_is_not_decoded_is_described_as_undecodable_with_its_name_and_reason() {
    for (ty, name) in [
        (Type::INTERVAL, "interval"),
        (Type::BYTEA, "bytea"),
        (Type::MONEY, "money"),
        (Type::INTERVAL_ARRAY, "interval[]"),
    ] {
        match described_type(&ty, -1) {
            DescribedType::Undecodable { pg_type, reason } => {
                assert_eq!(pg_type, name);
                assert!(reason.contains("cast it in the view"), "{name}: {reason}");
            },
            other => panic!("{name} is described as {other:?}"),
        }
    }
}
