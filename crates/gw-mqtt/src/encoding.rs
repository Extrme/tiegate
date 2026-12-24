//! What is published: a topic and a payload for a point or a connection. The
//! format is behind a trait, so that Sparkplug B can be added as a second one.

use std::time::SystemTime;

use gw_core::image::{Availability, PointState};
use gw_core::point::{Origin, Timestamp, Validity, Value};
use gw_core::status::Status;
use jiff::Timestamp as Utc;
use serde::Serialize;

use crate::topic;

/// One message for the broker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub topic: String,
    pub payload: Vec<u8>,
    /// Whether the broker keeps it for who subscribes later. Not for what is
    /// sent late: it must not stand in place of what is newer.
    pub retain: bool,
}

pub trait Encoding: Send + Sync {
    /// The message for a point as it stands, with the number `seq`; `history`
    /// says that it is sent late. There is one also before a first value: it
    /// takes the place of what the broker may still hold from an earlier run.
    fn point(&self, state: &PointState, seq: u64, history: bool) -> Message;

    /// The message about the connection to a partner.
    fn status(&self, partner: &str, status: &Status) -> Message;

    /// What the broker sends out in place of [`status`](Self::status) when the
    /// gateway is gone.
    fn offline(&self, partner: &str) -> Message;
}

/// JSON, as `schema/point.schema.json` and `schema/status.schema.json` describe
/// it.
#[derive(Debug, Clone, Copy, Default)]
pub struct Json;

/// The value of a point: a number, or what JSON has no number for.
#[derive(Serialize)]
#[serde(untagged)]
enum Number {
    Real(f32),
    Integer(i32),
    Word(&'static str),
}

impl From<Value> for Number {
    fn from(value: Value) -> Self {
        match value {
            Value::Real(value) if value.is_nan() => Number::Word("NaN"),
            Value::Real(value) if value == f32::INFINITY => Number::Word("Infinity"),
            Value::Real(value) if value == f32::NEG_INFINITY => Number::Word("-Infinity"),
            Value::Real(value) => Number::Real(value),
            Value::Discrete(value) => Number::Integer(value),
            Value::State(state) => Number::Integer(state.bits().into()),
        }
    }
}

/// The fields are explained in `docs/mqtt.md`.
#[derive(Serialize)]
struct PointPayload {
    v: Option<Number>,
    q: &'static str,
    src: Option<&'static str>,
    ts: Option<String>,
    tq: Option<&'static str>,
    nv: Option<bool>,
    rx: Option<String>,
    av: &'static str,
    since: Option<String>,
    seq: u64,
    hist: bool,
}

#[derive(Serialize)]
struct StatusPayload<'a> {
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    connection: Option<ConnectionPayload<'a>>,
}

#[derive(Serialize)]
struct ConnectionPayload<'a> {
    last_report: Option<String>,
    table_id: Option<&'a str>,
    failed_connects: u64,
    lost_connections: u64,
    bad_messages: u64,
    time_implausible: bool,
}

/// UTC, to the millisecond. `None` for a time outside of the years that can be
/// written.
fn time(time: Timestamp) -> Option<String> {
    let time: SystemTime = time;
    Utc::try_from(time).ok().map(|time| format!("{time:.3}"))
}

fn message(topic: String, payload: &impl Serialize) -> Message {
    // Nothing in the payloads can fail to be written.
    let payload = serde_json::to_vec(payload).unwrap_or_default();
    Message {
        topic,
        payload,
        retain: true,
    }
}

impl Encoding for Json {
    fn point(&self, state: &PointState, seq: u64, history: bool) -> Message {
        let av = match state.availability {
            Availability::Waiting => "WAITING",
            Availability::Current => "CURRENT",
            Availability::Disconnected => "DISCONNECTED",
            Availability::NotAtPartner => "NOT_AT_PARTNER",
            Availability::NoValue => "NO_VALUE",
        };
        let last = state.last.as_ref();
        let payload = PointPayload {
            v: last.map(|update| update.value.into()),
            q: match state.validity() {
                Validity::Valid => "VALID",
                Validity::Held => "HELD",
                Validity::Suspect => "SUSPECT",
                Validity::NotValid => "NOTVALID",
            },
            src: last.map(|update| match update.quality.origin {
                Origin::Telemetered => "TELEMETERED",
                Origin::Calculated => "CALCULATED",
                Origin::Entered => "ENTERED",
                Origin::Estimated => "ESTIMATED",
            }),
            ts: last.and_then(|update| update.source_time).and_then(time),
            tq: last.map(|update| match update.quality.time_valid {
                true => "VALID",
                false => "INVALID",
            }),
            nv: last.map(|update| update.quality.normal_value),
            rx: last.and_then(|update| time(update.received_at)),
            av,
            since: time(state.since),
            seq,
            hist: history,
        };
        Message {
            retain: !history,
            ..message(topic::value(&state.point), &payload)
        }
    }

    fn status(&self, partner: &str, status: &Status) -> Message {
        let payload = StatusPayload {
            state: status.state.name(),
            connection: Some(ConnectionPayload {
                last_report: status.last_report.and_then(time),
                table_id: status.table_id.as_deref(),
                failed_connects: status.errors.failed_connects,
                lost_connections: status.errors.lost_connections,
                bad_messages: status.errors.bad_messages,
                time_implausible: status.time_implausible,
            }),
        };
        message(topic::status(partner), &payload)
    }

    fn offline(&self, partner: &str) -> Message {
        let payload = StatusPayload {
            state: "OFFLINE",
            connection: None,
        };
        message(topic::status(partner), &payload)
    }
}
