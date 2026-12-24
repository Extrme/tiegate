//! What the process image says about a point, as OPC UA values: the value with
//! its status code and source time, and the partner's quality in words.

use std::time::{Duration, UNIX_EPOCH};

use gw_core::image::{Availability, PointState};
use gw_core::point::{Origin, PointUpdate, Timestamp, Validity, Value};
use opcua::types::{DataValue, DateTime, StatusCode, Variant};

/// How far a partner's clock may be ahead of ours before its times are left
/// out: the library would hold back what follows such a time (docs/opcua.md).
const AHEAD: Duration = Duration::from_secs(1);

pub(crate) fn data_value(
    value: Variant,
    status: StatusCode,
    source_time: Option<DateTime>,
    now: DateTime,
) -> DataValue {
    DataValue {
        value: Some(value),
        status: Some(status),
        source_timestamp: source_time,
        source_picoseconds: None,
        server_timestamp: Some(now),
        server_picoseconds: None,
    }
}

fn status(state: &PointState) -> StatusCode {
    match (state.availability, &state.last) {
        (Availability::Disconnected, _) => StatusCode::BadNoCommunication,
        (Availability::NotAtPartner, _) => StatusCode::BadConfigurationError,
        (Availability::NoValue, _) => StatusCode::BadDataUnavailable,
        (Availability::Current, Some(update)) => {
            match (update.quality.validity, update.quality.origin) {
                (Validity::Valid, Origin::Telemetered | Origin::Calculated) => StatusCode::Good,
                (Validity::Valid, Origin::Entered) => StatusCode::GoodLocalOverride,
                (Validity::Valid, Origin::Estimated) | (Validity::Suspect, _) => {
                    StatusCode::Uncertain
                }
                (Validity::Held, _) => StatusCode::UncertainLastUsableValue,
                (Validity::NotValid, _) => StatusCode::Bad,
            }
        }
        (Availability::Waiting, _) | (Availability::Current, None) => {
            StatusCode::BadWaitingForInitialData
        }
    }
}

/// Judged by the time of receipt, so that it stays the same for a value.
fn ahead(update: &PointUpdate) -> bool {
    let limit = update.received_at + AHEAD;
    update.source_time.is_some_and(|time| time > limit)
}

/// The value of a point. A value that stands has the partner's time, if it
/// gave one. That a value no longer stands is our own finding, and has the time
/// we made it: with the old time a historian would file it in the place of the
/// good value, and with none the library may report an older value after it
/// (docs/opcua.md).
pub(crate) fn value(state: &PointState, now: DateTime) -> DataValue {
    let value = state
        .last
        .as_ref()
        .map_or(Variant::Empty, |update| match update.value {
            Value::Real(value) => Variant::Float(value),
            Value::Discrete(value) => Variant::Int32(value),
            Value::State(state) => Variant::Byte(state.bits()),
        });
    let source_time = match state.availability {
        Availability::Current => state
            .last
            .as_ref()
            .filter(|update| !ahead(update))
            .and_then(|update| update.source_time),
        Availability::Disconnected | Availability::NotAtPartner | Availability::NoValue => {
            Some(state.since)
        }
        Availability::Waiting => None,
    };
    data_value(value, status(state), source_time.map(date_time), now)
}

/// The quality the partner gave with the last value: validity and origin, then
/// what else there is to say. A status code alone does not tell them apart.
/// Once the value no longer stands, the words stay and the status says why.
pub(crate) fn quality(state: &PointState, now: DateTime) -> DataValue {
    let Some(update) = &state.last else {
        let waiting = StatusCode::BadWaitingForInitialData;
        return data_value(Variant::Empty, waiting, None, now);
    };
    let validity = match update.quality.validity {
        Validity::Valid => "VALID",
        Validity::Held => "HELD",
        Validity::Suspect => "SUSPECT",
        Validity::NotValid => "NOTVALID",
    };
    let origin = match update.quality.origin {
        Origin::Telemetered => "TELEMETERED",
        Origin::Calculated => "CALCULATED",
        Origin::Entered => "ENTERED",
        Origin::Estimated => "ESTIMATED",
    };
    let mut words = format!("{validity}, {origin}");
    let flags = [
        (update.quality.normal_value, ", NORMAL_VALUE"),
        (!update.quality.time_valid, ", TIME_INVALID"),
        (ahead(update), ", TIME_AHEAD"),
    ];
    for (_, flag) in flags.iter().filter(|(set, _)| *set) {
        words.push_str(flag);
    }
    let stands = match state.availability {
        Availability::Disconnected | Availability::NotAtPartner | Availability::NoValue => {
            status(state)
        }
        Availability::Current | Availability::Waiting => StatusCode::Good,
    };
    data_value(Variant::from(words), stands, None, now)
}

/// OPC UA counts in 100 ns from 1601; this is 1970.
const UNIX_EPOCH_TICKS: i64 = 116_444_736_000_000_000;
/// The end of the year 9999.
const LAST_TICKS: i64 = 2_650_467_743_990_000_000;

pub(crate) fn date_time(time: Timestamp) -> DateTime {
    let ticks = |span: Duration| i64::try_from(span.as_nanos() / 100).unwrap_or(i64::MAX);
    let ticks = match time.duration_since(UNIX_EPOCH) {
        Ok(after) => UNIX_EPOCH_TICKS.saturating_add(ticks(after)),
        Err(before) => UNIX_EPOCH_TICKS.saturating_sub(ticks(before.duration())),
    };
    DateTime::from(ticks.clamp(0, LAST_TICKS))
}
