//! Every kind of message against its schema.
#![forbid(unsafe_code)]

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gw_core::image::{Availability, PointState};
use gw_core::point::{Cause, Origin, PointId, PointUpdate, Quality, State, Validity, Value};
use gw_core::status::{ConnectionState, Status};
use gw_mqtt::{Encoding, Json, Message};
use jsonschema::Validator;
use proptest::prelude::*;
use serde_json::{Value as JsonValue, json};

fn schema(text: &str) -> Validator {
    jsonschema::validator_for(&serde_json::from_str(text).unwrap()).unwrap()
}

/// The payload, once it has passed the schema.
fn checked(schema: &Validator, message: &Message) -> JsonValue {
    let payload: JsonValue = serde_json::from_slice(&message.payload).unwrap();
    let errors: Vec<_> = schema
        .iter_errors(&payload)
        .map(|error| error.to_string())
        .collect();
    assert!(errors.is_empty(), "{payload}: {errors:?}");
    payload
}

fn points() -> Validator {
    schema(include_str!("../schema/point.schema.json"))
}

fn statuses() -> Validator {
    schema(include_str!("../schema/status.schema.json"))
}

fn at(millis: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(millis)
}

fn state(availability: Availability, last: Option<PointUpdate>) -> PointState {
    PointState {
        point: PointId::new("centre", "D", "frequency"),
        availability,
        since: at(1_700_000_002_000),
        last,
    }
}

fn update(value: Value) -> PointUpdate {
    PointUpdate {
        point: PointId::new("centre", "D", "frequency"),
        value,
        quality: Quality {
            validity: Validity::Valid,
            origin: Origin::Telemetered,
            normal_value: false,
            time_valid: true,
        },
        source_time: Some(at(1_700_000_000_000)),
        received_at: at(1_700_000_001_120),
        cause: Cause::Change,
    }
}

#[test]
fn a_current_value_is_written_with_all_there_is_to_say() {
    let current = state(Availability::Current, Some(update(Value::Real(49.98))));
    let message = Json.point(&current, 18_231, false).unwrap();
    assert_eq!(message.topic, "tase2/v1/centre/D/frequency");
    let expected = json!({
        "v": 49.98,
        "q": "VALID",
        "src": "TELEMETERED",
        "ts": "2023-11-14T22:13:20.000Z",
        "tq": "VALID",
        "nv": false,
        "rx": "2023-11-14T22:13:21.120Z",
        "av": "CURRENT",
        "since": "2023-11-14T22:13:22.000Z",
        "seq": 18231,
        "hist": false,
    });
    // As text, so that the number is not rounded on the way.
    let payload = checked(&points(), &message);
    assert_eq!(payload.to_string(), expected.to_string());
}

#[test]
fn what_json_has_no_number_for_is_named() {
    let schema = points();
    let cases = [
        (f32::NAN, "NaN"),
        (f32::INFINITY, "Infinity"),
        (f32::NEG_INFINITY, "-Infinity"),
    ];
    for (value, word) in cases {
        let current = state(Availability::Current, Some(update(Value::Real(value))));
        let payload = checked(&schema, &Json.point(&current, 1, false).unwrap());
        assert_eq!(payload["v"], word);
        assert_eq!(payload["q"], "VALID");
    }
}

#[test]
fn a_missing_partner_time_stays_empty() {
    let mut untimed = update(Value::State(State::new(2).unwrap()));
    untimed.source_time = None;
    untimed.quality.time_valid = false;
    let current = state(Availability::Current, Some(untimed));
    let payload = checked(&points(), &Json.point(&current, 1, false).unwrap());
    assert_eq!(
        (&payload["v"], &payload["ts"], &payload["tq"]),
        (&json!(2), &JsonValue::Null, &json!("INVALID"))
    );
}

#[test]
fn a_value_that_no_longer_stands_is_not_valid_and_stays_readable() {
    let schema = points();
    let last = update(Value::Discrete(-3));
    let lost = state(Availability::Disconnected, Some(last));
    let payload = checked(&schema, &Json.point(&lost, 2, true).unwrap());
    assert_eq!(payload["v"], -3);
    assert_eq!(payload["q"], "NOTVALID");
    assert_eq!(payload["av"], "DISCONNECTED");
    assert_eq!(payload["hist"], true);
    // Also a point that never had a value.
    for availability in [Availability::Disconnected, Availability::NotAtPartner] {
        let never = state(availability, None);
        let payload = checked(&schema, &Json.point(&never, 3, false).unwrap());
        assert_eq!(payload["v"], JsonValue::Null);
        assert_eq!(payload["q"], "NOTVALID");
    }
    assert_eq!(
        Json.point(&state(Availability::Waiting, None), 4, false),
        None
    );
}

#[test]
fn the_status_of_a_connection_and_its_end_are_written() {
    let schema = statuses();
    let status = Status {
        state: ConnectionState::Active,
        last_report: Some(at(1_700_000_000_000)),
        table_id: Some("BT-7".to_owned()),
        ..Status::default()
    };
    let message = Json.status("centre", &status);
    assert_eq!(message.topic, "tase2/v1/centre/$status");
    let payload = checked(&schema, &message);
    assert_eq!(payload["state"], "ACTIVE");
    assert_eq!(payload["connection"]["table_id"], "BT-7");

    let gone = Json.offline("centre");
    assert_eq!(gone.topic, message.topic);
    assert_eq!(checked(&schema, &gone), json!({ "state": "OFFLINE" }));

    use ConnectionState::*;
    for state in [
        Disconnected,
        Connecting,
        CheckingTable,
        TransferSets,
        Sync,
        Active,
        Locked,
    ] {
        let status = Status {
            state,
            ..Status::default()
        };
        checked(&schema, &Json.status("centre", &status));
    }
}

/// Any time a partner or our clock could give, and some they should not.
fn times() -> impl Strategy<Value = SystemTime> {
    let far = 400_000_000_000_u64;
    (0..far, any::<bool>()).prop_map(|(seconds, before)| {
        let span = Duration::from_secs(seconds);
        let time = if before {
            UNIX_EPOCH.checked_sub(span)
        } else {
            UNIX_EPOCH.checked_add(span)
        };
        time.unwrap_or(UNIX_EPOCH)
    })
}

fn updates() -> impl Strategy<Value = PointUpdate> {
    use Origin::{Calculated, Entered, Estimated, Telemetered};
    use Validity::{Held, NotValid, Suspect, Valid};
    let value = prop_oneof![
        any::<f32>().prop_map(Value::Real),
        any::<i32>().prop_map(Value::Discrete),
        (0_u8..4).prop_map(|bits| Value::State(State::new(bits).unwrap())),
    ];
    let quality = (
        prop::sample::select(vec![Valid, Held, Suspect, NotValid]),
        prop::sample::select(vec![Telemetered, Calculated, Entered, Estimated]),
        any::<[bool; 2]>(),
    );
    (value, quality, prop::option::of(times()), times()).prop_map(
        |(value, (validity, origin, [normal_value, time_valid]), source_time, received_at)| {
            PointUpdate {
                quality: Quality {
                    validity,
                    origin,
                    normal_value,
                    time_valid,
                },
                // As the process image holds it.
                source_time: source_time.filter(|_| time_valid),
                received_at,
                ..update(value)
            }
        },
    )
}

proptest! {
    #[test]
    fn every_state_of_a_point_gives_a_valid_message(
        availability in prop::sample::select(vec![
            Availability::Current,
            Availability::Disconnected,
            Availability::NotAtPartner,
        ]),
        last in updates(),
        seq in any::<u64>(),
        history in any::<bool>(),
    ) {
        let message = Json.point(&state(availability, Some(last)), seq, history).unwrap();
        checked(&points(), &message);
    }
}
