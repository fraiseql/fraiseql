#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

use arrow::{array::StringArray, datatypes::DataType};

use super::FraiseQLFlightService;

/// A GraphQL `Decimal` travels as a string of its digits, so a `GraphQLQuery` ticket's
/// result carries it as `Utf8` with every digit: typing it from its value is
/// what keeps it exact here.
#[test]
fn a_graphql_decimal_arrives_as_its_digits() {
    let result = serde_json::json!({
        "data": { "orders": [{ "total": "12345678901234567.89" }, { "total": "1.50" }] }
    });
    let batches =
        FraiseQLFlightService::new(std::sync::Arc::new(fraiseql_core::security::ClaimsAdmission))
            .convert_json_to_arrow_batches(&result)
            .unwrap();
    let total = batches[0].column_by_name("total").unwrap();
    assert_eq!(total.data_type(), &DataType::Utf8);
    let total = total.as_any().downcast_ref::<StringArray>().unwrap();
    assert_eq!(total.value(0), "12345678901234567.89");
    assert_eq!(total.value(1), "1.50");
}
