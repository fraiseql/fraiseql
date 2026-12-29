//! The response JSON of a `float4` and a `float8` cell.
//!
//! Each cell is built in PostgreSQL's binary form (the IEEE 754 bits, big-endian), so every
//! case is decoded as the driver hands it over, with no server. The values are those
//! `to_jsonb` writes; `postgres_adapter_pg.rs` checks them against `to_jsonb` itself.

#![allow(clippy::unwrap_used)] // Reason: test code, a failed decode is a test failure

use serde_json::{Value, json};
use tokio_postgres::types::Type;

use super::decode_value;

fn float8(v: f64) -> Value {
    decode_value(&Type::FLOAT8, &v.to_be_bytes()).unwrap()
}

fn float4(v: f32) -> Value {
    decode_value(&Type::FLOAT4, &v.to_be_bytes()).unwrap()
}

#[test]
fn a_float8_nan_or_infinity_is_its_text_never_null() {
    assert_eq!(float8(f64::NAN), json!("NaN"));
    assert_eq!(float8(f64::INFINITY), json!("Infinity"));
    assert_eq!(float8(f64::NEG_INFINITY), json!("-Infinity"));
}

#[test]
fn a_float8_zero_has_no_sign() {
    assert_eq!(float8(0.0), json!(0));
    assert_eq!(float8(-0.0), json!(0));
}

#[test]
fn a_whole_float8_is_a_json_integer() {
    assert_eq!(float8(47.0), json!(47));
    assert_eq!(float8(-3.0), json!(-3));
}

#[test]
fn a_fractional_float8_keeps_its_shortest_digits() {
    assert_eq!(float8(1.1), json!(1.1));
    assert_eq!(float8(-2.5), json!(-2.5));
    assert_eq!(float8(1.0 / 3.0), json!(1.0 / 3.0));
    assert_eq!(float8(f64::MAX), json!(f64::MAX));
    assert_eq!(float8(f64::from_bits(1)), json!(f64::from_bits(1)));
}

#[test]
fn a_float4_reads_as_before() {
    assert_eq!(float4(f32::NAN), json!("NaN"));
    assert_eq!(float4(f32::INFINITY), json!("Infinity"));
    assert_eq!(float4(f32::NEG_INFINITY), json!("-Infinity"));
    assert_eq!(float4(-0.0), json!(0));
    assert_eq!(float4(47.0), json!(47));
    assert_eq!(float4(1.1), json!(1.1));
}
