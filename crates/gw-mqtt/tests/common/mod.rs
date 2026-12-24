//! What the tests of the publisher share.
#![allow(dead_code)] // Each test file uses its part.

use std::time::{Duration, SystemTime};

use gw_core::point::{Cause, Origin, PointId, PointUpdate, Quality, State, Validity, Value};
use gw_mqtt::Message;
use jsonschema::Validator;
use serde_json::Value as JsonValue;

/// The payload, once it has passed the schema its topic asks for.
pub fn checked(message: &Message) -> JsonValue {
    let text = if message.topic.ends_with("/$status") {
        include_str!("../../schema/status.schema.json")
    } else {
        include_str!("../../schema/point.schema.json")
    };
    let schema: Validator =
        jsonschema::validator_for(&serde_json::from_str(text).unwrap()).unwrap();
    let payload: JsonValue = serde_json::from_slice(&message.payload).unwrap();
    let errors: Vec<_> = schema
        .iter_errors(&payload)
        .map(|error| error.to_string())
        .collect();
    assert!(errors.is_empty(), "{payload}: {errors:?}");
    payload
}

pub fn point(name: &str) -> PointId {
    PointId::new("centre", "D", name)
}

pub fn update(name: &str, value: f32) -> PointUpdate {
    PointUpdate {
        point: point(name),
        value: Value::Real(value),
        quality: Quality {
            validity: Validity::Valid,
            origin: Origin::Telemetered,
            normal_value: false,
            time_valid: true,
        },
        source_time: Some(SystemTime::now() - Duration::from_secs(1)),
        received_at: SystemTime::now(),
        cause: Cause::Change,
    }
}

/// The change of a state point.
pub fn switch(name: &str, bits: u8) -> PointUpdate {
    PointUpdate {
        value: Value::State(State::new(bits).unwrap()),
        ..update(name, 0.0)
    }
}
