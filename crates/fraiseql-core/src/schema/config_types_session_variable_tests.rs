#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

use super::*;

fn every_source() -> [SessionVariableSource; 4] {
    [
        SessionVariableSource::Jwt {
            claim: "sub".to_owned(),
        },
        SessionVariableSource::Header {
            header: "x-region".to_owned(),
        },
        SessionVariableSource::Literal {
            value: "eu".to_owned(),
        },
        SessionVariableSource::Enrichment {
            field: "actor_role".to_owned(),
        },
    ]
}

/// What the compiler writes is what the server reads back, for every source.
#[test]
fn every_source_round_trips_through_the_compiled_json() {
    for source in every_source() {
        let mapping = SessionVariableMapping {
            name: "app.x".to_owned(),
            source,
        };
        let json = serde_json::to_value(&mapping).unwrap();
        let back: SessionVariableMapping = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(back, mapping, "{json}");
    }
}

/// A key beside the ones the compiler writes is refused, not dropped.
#[test]
fn a_key_the_mapping_does_not_write_is_refused() {
    for source in every_source() {
        let mut json = serde_json::to_value(SessionVariableMapping {
            name: "app.x".to_owned(),
            source,
        })
        .unwrap();
        json["not_a_key"] = serde_json::json!(1);
        let refused = serde_json::from_value::<SessionVariableMapping>(json.clone());
        let message = refused.unwrap_err().to_string();
        assert!(message.contains("not_a_key"), "{json}: {message}");
    }
}
