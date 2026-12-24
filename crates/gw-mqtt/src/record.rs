//! How the state of a point is written to the buffer. The file is our own, but
//! may be damaged: reading it gives an error, never a panic.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gw_core::image::{Availability, PointState};
use gw_core::point::{
    Cause, Origin, PointId, PointUpdate, Quality, State, Timestamp, Validity, Value,
};
use serde::{Deserialize, Serialize};

/// Farther from 1970 than this, in seconds, is no time: some 17,000 years,
/// which every system can hold. Without a limit of our own, what is refused
/// would depend on the system.
const FARTHEST: u64 = 1 << 39;

/// Seconds and nanoseconds since 1970, the seconds negative before it.
#[derive(Serialize, Deserialize)]
struct Time(i64, u32);

impl Time {
    fn of(time: Timestamp) -> Self {
        let seconds = |span: Duration| i64::try_from(span.as_secs()).unwrap_or(i64::MAX);
        match time.duration_since(UNIX_EPOCH) {
            Ok(after) => Time(seconds(after), after.subsec_nanos()),
            Err(before) => {
                let before = before.duration();
                match before.subsec_nanos() {
                    0 => Time(-seconds(before), 0),
                    nanos => Time(-seconds(before) - 1, 1_000_000_000 - nanos),
                }
            }
        }
    }

    fn get(self) -> Option<SystemTime> {
        let Time(seconds, nanos) = self;
        if nanos >= 1_000_000_000 || seconds.unsigned_abs() > FARTHEST {
            return None;
        }
        let span = Duration::from_secs(seconds.unsigned_abs());
        let whole = if seconds < 0 {
            UNIX_EPOCH.checked_sub(span)?
        } else {
            UNIX_EPOCH.checked_add(span)?
        };
        whole.checked_add(Duration::from_nanos(nanos.into()))
    }
}

#[derive(Serialize, Deserialize)]
enum StoredValue {
    /// The bits of the number, which JSON cannot always hold as one.
    Real(u32),
    Discrete(i32),
    State(u8),
}

#[derive(Serialize, Deserialize)]
struct Last {
    value: StoredValue,
    validity: u8,
    origin: u8,
    normal_value: bool,
    time_valid: bool,
    source_time: Option<Time>,
    received_at: Time,
    cause: u8,
}

#[derive(Serialize, Deserialize)]
struct Stored {
    partner: String,
    domain: String,
    name: String,
    availability: u8,
    since: Time,
    last: Option<Last>,
}

// The place in this list is what is written to disk: add at the end only.
const AVAILABILITIES: [Availability; 5] = [
    Availability::Waiting,
    Availability::Current,
    Availability::Disconnected,
    Availability::NotAtPartner,
    Availability::NoValue,
];
const VALIDITIES: [Validity; 4] = [
    Validity::Valid,
    Validity::Held,
    Validity::Suspect,
    Validity::NotValid,
];
const ORIGINS: [Origin; 4] = [
    Origin::Telemetered,
    Origin::Calculated,
    Origin::Entered,
    Origin::Estimated,
];
const CAUSES: [Cause; 4] = [
    Cause::Read,
    Cause::Interval,
    Cause::Integrity,
    Cause::Change,
];

/// The place of `item` in a list that names every variant.
fn number<T: PartialEq>(list: &[T], item: &T) -> u8 {
    let place = list.iter().position(|other| other == item);
    place
        .and_then(|place| u8::try_from(place).ok())
        .unwrap_or(u8::MAX)
}

fn item<T: Copy>(list: &[T], number: u8) -> Option<T> {
    list.get(usize::from(number)).copied()
}

pub(crate) fn write(state: &PointState) -> Vec<u8> {
    let last = state.last.as_ref().map(|update| Last {
        value: match update.value {
            Value::Real(value) => StoredValue::Real(value.to_bits()),
            Value::Discrete(value) => StoredValue::Discrete(value),
            Value::State(state) => StoredValue::State(state.bits()),
        },
        validity: number(&VALIDITIES, &update.quality.validity),
        origin: number(&ORIGINS, &update.quality.origin),
        normal_value: update.quality.normal_value,
        time_valid: update.quality.time_valid,
        source_time: update.source_time.map(Time::of),
        received_at: Time::of(update.received_at),
        cause: number(&CAUSES, &update.cause),
    });
    let stored = Stored {
        partner: state.point.partner().to_owned(),
        domain: state.point.domain().to_owned(),
        name: state.point.name().to_owned(),
        availability: number(&AVAILABILITIES, &state.availability),
        since: Time::of(state.since),
        last,
    };
    // Nothing in it can fail to be written.
    serde_json::to_vec(&stored).unwrap_or_default()
}

/// `None` for bytes that were not written by [`write`].
pub(crate) fn read(bytes: &[u8]) -> Option<PointState> {
    let stored: Stored = serde_json::from_slice(bytes).ok()?;
    let point = PointId::new(&stored.partner, &stored.domain, &stored.name);
    let last = match stored.last {
        None => None,
        Some(last) => Some(PointUpdate {
            point: point.clone(),
            value: match last.value {
                StoredValue::Real(bits) => Value::Real(f32::from_bits(bits)),
                StoredValue::Discrete(value) => Value::Discrete(value),
                StoredValue::State(bits) => Value::State(State::new(bits)?),
            },
            quality: Quality {
                validity: item(&VALIDITIES, last.validity)?,
                origin: item(&ORIGINS, last.origin)?,
                normal_value: last.normal_value,
                time_valid: last.time_valid,
            },
            source_time: match last.source_time {
                Some(time) => Some(time.get()?),
                None => None,
            },
            received_at: last.received_at.get()?,
            cause: item(&CAUSES, last.cause)?,
        }),
    };
    Some(PointState {
        point,
        availability: item(&AVAILABILITIES, stored.availability)?,
        since: stored.since.get()?,
        last,
    })
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn times() -> impl Strategy<Value = SystemTime> {
        (-4_000_000_000_i64..4_000_000_000, 0_u32..1_000_000_000).prop_map(|(seconds, nanos)| {
            // Whole hundreds of nanoseconds, which every system keeps.
            Time(seconds, nanos / 100 * 100).get().unwrap()
        })
    }

    fn states() -> impl Strategy<Value = PointState> {
        let value = prop_oneof![
            any::<u32>().prop_map(|bits| Value::Real(f32::from_bits(bits))),
            any::<i32>().prop_map(Value::Discrete),
            (0_u8..4).prop_map(|bits| Value::State(State::new(bits).unwrap())),
        ];
        let last = (
            value,
            (0_u8..4, 0_u8..4, 0_u8..4, any::<[bool; 2]>()),
            prop::option::of(times()),
            times(),
        );
        (
            any::<(String, String, String)>(),
            0_u8..4,
            times(),
            prop::option::of(last),
        )
            .prop_map(|((partner, domain, name), availability, since, last)| {
                let point = PointId::new(&partner, &domain, &name);
                let last = last.map(|(value, codes, source_time, received_at)| {
                    let (validity, origin, cause, [normal_value, time_valid]) = codes;
                    PointUpdate {
                        point: point.clone(),
                        value,
                        quality: Quality {
                            validity: item(&VALIDITIES, validity).unwrap(),
                            origin: item(&ORIGINS, origin).unwrap(),
                            normal_value,
                            time_valid,
                        },
                        source_time,
                        received_at,
                        cause: item(&CAUSES, cause).unwrap(),
                    }
                });
                PointState {
                    point,
                    availability: item(&AVAILABILITIES, availability).unwrap(),
                    since,
                    last,
                }
            })
    }

    proptest! {
        #[test]
        fn what_is_written_is_read_back(state in states()) {
            let bytes = write(&state);
            let back = read(&bytes).unwrap();
            // As bytes: a NaN is not equal to itself.
            prop_assert_eq!(write(&back), bytes);
            prop_assert_eq!(back.point, state.point);
            prop_assert_eq!(back.since, state.since);
        }

        #[test]
        fn damaged_bytes_are_refused_without_a_panic(
            state in states(),
            at in any::<prop::sample::Index>(),
            byte in any::<u8>(),
        ) {
            let mut bytes = write(&state);
            let place = at.index(bytes.len());
            bytes[place] = byte;
            let _ = read(&bytes);
            let _ = read(&bytes[..place]);
        }
    }

    #[test]
    fn numbers_out_of_range_are_refused() {
        let text = |since: &str, availability: u8, state: u8| {
            format!(
                "{{\"partner\":\"a\",\"domain\":\"d\",\"name\":\"n\",\
                 \"availability\":{availability},\"since\":{since},\
                 \"last\":{{\"value\":{{\"State\":{state}}},\"validity\":0,\
                 \"origin\":0,\"normal_value\":false,\"time_valid\":true,\
                 \"source_time\":null,\"received_at\":[0,0],\"cause\":0}}}}"
            )
        };
        assert!(read(text("[0,0]", 1, 3).as_bytes()).is_some());
        for damaged in [
            text("[0,0]", 5, 3),
            text("[0,0]", 1, 4),
            text("[0,1000000000]", 1, 3),
            text("[9223372036854775807,0]", 1, 3),
            text("[-9223372036854775808,0]", 1, 3),
            // One past the limit, which some systems could still hold.
            text("[549755813889,0]", 1, 3),
            text("[-549755813889,0]", 1, 3),
        ] {
            assert_eq!(read(damaged.as_bytes()), None, "{damaged}");
        }
    }
}
