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
    let message = Json.point(&current, 18_231, false);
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
        let payload = checked(&schema, &Json.point(&current, 1, false));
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
    let payload = checked(&points(), &Json.point(&current, 1, false));
    assert_eq!(
        (&payload["v"], &payload["ts"], &payload["tq"]),
        (&json!(2), &JsonValue::Null, &json!("INVALID"))
    );
}

#[test]
fn every_quality_of_the_partner_is_passed_on_as_it_is() {
    let schema = points();
    let validities = [
        (Validity::Valid, "VALID"),
        (Validity::Held, "HELD"),
        (Validity::Suspect, "SUSPECT"),
        (Validity::NotValid, "NOTVALID"),
    ];
    let origins = [
        (Origin::Telemetered, "TELEMETERED"),
        (Origin::Calculated, "CALCULATED"),
        (Origin::Entered, "ENTERED"),
        (Origin::Estimated, "ESTIMATED"),
    ];
    for (validity, q) in validities {
        for (origin, src) in origins {
            for normal_value in [false, true] {
                let mut with = update(Value::Real(1.0));
                with.quality.validity = validity;
                with.quality.origin = origin;
                with.quality.normal_value = normal_value;
                let current = state(Availability::Current, Some(with));
                let payload = checked(&schema, &Json.point(&current, 1, false));
                assert_eq!(
                    (&payload["q"], &payload["src"], &payload["nv"]),
                    (&json!(q), &json!(src), &json!(normal_value))
                );
            }
        }
    }
}

#[test]
fn before_a_first_value_a_point_says_that_it_waits() {
    let waiting = state(Availability::Waiting, None);
    let payload = checked(&points(), &Json.point(&waiting, 4, false));
    let expected = json!({
        "v": null,
        "q": "NOTVALID",
        "src": null,
        "ts": null,
        "tq": null,
        "nv": null,
        "rx": null,
        "av": "WAITING",
        "since": "2023-11-14T22:13:22.000Z",
        "seq": 4,
        "hist": false,
    });
    assert_eq!(payload, expected);
}

#[test]
fn the_schema_refuses_payloads_that_contradict_themselves() {
    let schema = points();
    let current = state(Availability::Current, Some(update(Value::Real(1.0))));
    let good = checked(&schema, &Json.point(&current, 1, false));
    let changes = [
        vec![("tq", JsonValue::Null)],
        vec![("nv", JsonValue::Null)],
        vec![("rx", JsonValue::Null)],
        vec![("src", JsonValue::Null)],
        vec![("v", JsonValue::Null)],
        vec![("av", json!("WAITING")), ("q", json!("NOTVALID"))],
        vec![("av", json!("DISCONNECTED"))],
    ];
    for change in changes {
        let mut payload = good.clone();
        for (field, value) in &change {
            payload[*field] = value.clone();
        }
        assert!(!schema.is_valid(&payload), "{change:?}");
    }
}

#[test]
fn a_value_that_no_longer_stands_is_not_valid_and_stays_readable() {
    let schema = points();
    let last = update(Value::Discrete(-3));
    let lost = state(Availability::Disconnected, Some(last));
    let payload = checked(&schema, &Json.point(&lost, 2, true));
    assert_eq!(payload["v"], -3);
    assert_eq!(payload["q"], "NOTVALID");
    assert_eq!(payload["av"], "DISCONNECTED");
    assert_eq!(payload["hist"], true);
    // Also a point that never had a value.
    for availability in [Availability::Disconnected, Availability::NotAtPartner] {
        let never = state(availability, None);
        let payload = checked(&schema, &Json.point(&never, 3, false));
        assert_eq!(payload["v"], JsonValue::Null);
        assert_eq!(payload["q"], "NOTVALID");
    }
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
    let expected = json!({
        "state": "ACTIVE",
        "connection": {
            "last_report": "2023-11-14T22:13:20.000Z",
            "table_id": "BT-7",
            "failed_connects": 0,
            "lost_connections": 0,
            "bad_messages": 0,
            "time_implausible": false,
        },
    });
    assert_eq!(payload, expected);

    let mut troubled = status.clone();
    troubled.errors.failed_connects = 1;
    troubled.errors.lost_connections = 2;
    troubled.errors.bad_messages = 3;
    troubled.time_implausible = true;
    let payload = checked(&schema, &Json.status("centre", &troubled));
    let connection = &payload["connection"];
    assert_eq!(connection["time_implausible"], json!(true));
    assert_eq!(
        (
            &connection["failed_connects"],
            &connection["lost_connections"],
            &connection["bad_messages"]
        ),
        (&json!(1), &json!(2), &json!(3))
    );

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
    // Our own clock is not outside of the years that can be written.
    let received = (0..200_000_000_000_u64).prop_map(at);
    (value, quality, prop::option::of(times()), received).prop_map(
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
        let message = Json.point(&state(availability, Some(last)), seq, history);
        checked(&points(), &message);
    }
}
