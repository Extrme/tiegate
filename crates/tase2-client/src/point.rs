//! The values of TASE.2 indication points (IEC 60870-6-802), as MMS carries
//! them: a value alone, or a structure that adds quality, a time stamp and a
//! change counter.
//!
//! The members of a structure are told apart by their MMS types. In a discrete
//! point with a time stamp two members have the same type; which comes first is
//! a setting of the partner ([`Layout`]).
//!
//! The types do not say what kind a point is either: a discrete point with
//! quality and a state point with a time stamp are both an integer beside a bit
//! string. A point listed as the wrong kind can so be read as a plausible but
//! wrong value.
//!
//! **Unverified:** the types have not yet been checked against an independent
//! TASE.2 peer (T-53).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tase2_ber::BitString;
use tase2_mms::data::{Data, Float};

/// What a point is, as the point list says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointKind {
    Real,
    Discrete,
    State,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Number {
    Real(f32),
    Discrete(i32),
    /// The two bits of a state point, 0 to 3.
    State(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Validity {
    Valid,
    Held,
    Suspect,
    NotValid,
}

/// Where the partner has a value from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Telemetered,
    Calculated,
    Entered,
    Estimated,
}

const VALIDITIES: [Validity; 4] = [
    Validity::Valid,
    Validity::Held,
    Validity::Suspect,
    Validity::NotValid,
];
const SOURCES: [Source; 4] = [
    Source::Telemetered,
    Source::Calculated,
    Source::Entered,
    Source::Estimated,
];

/// The quality of a value. In the byte that carries it, bit 0 is the most
/// significant: bits 2 and 3 are the validity, 4 and 5 the source, 6 the
/// normal value and 7 the quality of the time stamp. Bits 0 and 1 hold the
/// value of a state point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Flags {
    pub validity: Validity,
    pub source: Source,
    /// What it means is agreed with the partner.
    pub normal_value: bool,
    /// The partner does not vouch for its time stamp.
    pub time_invalid: bool,
}

impl Default for Flags {
    fn default() -> Self {
        Self {
            validity: Validity::Valid,
            source: Source::Telemetered,
            normal_value: false,
            time_invalid: false,
        }
    }
}

/// The entry of a list of four that a pair of bits picks.
fn pick<T: Copy>(list: [T; 4], bits: u8) -> T {
    let [first, second, third, fourth] = list;
    match bits & 3 {
        0 => first,
        1 => second,
        2 => third,
        _ => fourth,
    }
}

fn place<T: PartialEq>(list: [T; 4], item: &T) -> u8 {
    let place = list.iter().position(|other| other == item);
    place
        .and_then(|place| u8::try_from(place).ok())
        .unwrap_or(3)
}

impl Flags {
    pub fn from_byte(byte: u8) -> Self {
        Self {
            validity: pick(VALIDITIES, byte >> 4),
            source: pick(SOURCES, byte >> 2),
            normal_value: byte & 0b10 != 0,
            time_invalid: byte & 0b01 != 0,
        }
    }

    /// The byte, with `state` in its first two bits.
    pub fn to_byte(self, state: u8) -> u8 {
        (state & 3) << 6
            | place(VALIDITIES, &self.validity) << 4
            | place(SOURCES, &self.source) << 2
            | u8::from(self.normal_value) << 1
            | u8::from(self.time_invalid)
    }
}

/// What one value of a point carries.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PointData {
    pub value: Number,
    /// `None` for a type without quality.
    pub flags: Option<Flags>,
    /// The partner's time, as sent; also one it does not vouch for.
    pub time: Option<SystemTime>,
    /// The change counter.
    pub counter: Option<u32>,
}

/// What the types do not tell, settled with the partner.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Layout {
    /// In a discrete point with a time stamp of whole seconds, the time comes
    /// before the value.
    pub discrete_time_first: bool,
}

/// The value is not one of a point of this kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PointError {
    #[error("there is no value of the point's kind in it")]
    NoValue,
    #[error("it has a member that does not belong to a point, or one twice")]
    Member,
}

const MILLIS: u32 = 1_000;

/// Seconds since 1970, which have 32 bits, and milliseconds, if they are a
/// time.
fn time(seconds: i64, millis: i64) -> Option<SystemTime> {
    let seconds = u32::try_from(seconds).ok()?;
    let millis = u32::try_from(millis)
        .ok()
        .filter(|millis| *millis < MILLIS)?;
    let since = Duration::from_secs(seconds.into()) + Duration::from_millis(millis.into());
    UNIX_EPOCH.checked_add(since)
}

fn integer(data: &Data) -> Option<i64> {
    match data {
        Data::Integer(value) => Some(*value),
        Data::Unsigned(value) => i64::try_from(*value).ok(),
        _ => None,
    }
}

/// The byte of a bit string of eight bits.
fn byte(bits: &BitString<'_>) -> Option<u8> {
    (bits.len() == 8).then(|| bits.first_byte())
}

/// Sets `slot`, which must be empty.
fn once<T>(slot: &mut Option<T>, value: T) -> Result<(), PointError> {
    match slot.replace(value) {
        None => Ok(()),
        Some(_) => Err(PointError::Member),
    }
}

/// The members of a structure, sorted out.
#[derive(Default)]
struct Members {
    real: Option<f32>,
    bits: Option<u8>,
    /// Integers in the order they came: at most a value and a time.
    integers: [Option<i64>; 2],
    /// A time stamp with milliseconds; `None` inside for one that is no time.
    extended: Option<Option<SystemTime>>,
    counter: Option<u32>,
}

impl Members {
    fn add(&mut self, member: &Data) -> Result<(), PointError> {
        match member {
            Data::Float(Float::Single(value)) => once(&mut self.real, *value),
            Data::BitString(bits) => once(&mut self.bits, byte(bits).ok_or(PointError::Member)?),
            Data::Integer(value) => {
                let [first, second] = &mut self.integers;
                let slot = if first.is_none() { first } else { second };
                once(slot, *value)
            }
            Data::Unsigned(value) => {
                let counter = u32::try_from(*value).map_err(|_| PointError::Member)?;
                once(&mut self.counter, counter)
            }
            Data::Structure(parts) => {
                let [seconds, millis] = parts.as_slice() else {
                    return Err(PointError::Member);
                };
                let (Some(seconds), Some(millis)) = (integer(seconds), integer(millis)) else {
                    return Err(PointError::Member);
                };
                once(&mut self.extended, time(seconds, millis))
            }
            _ => Err(PointError::Member),
        }
    }

    fn into_point(self, kind: PointKind, layout: Layout) -> Result<PointData, PointError> {
        let [first, second] = self.integers;
        // For a discrete point, one integer is the value and a second one the
        // time; with an extended time there is only the value.
        let (value, seconds) = match kind {
            PointKind::Discrete => match second {
                Some(_) if layout.discrete_time_first => (second, first),
                _ => (first, second),
            },
            PointKind::Real | PointKind::State => {
                if second.is_some() {
                    return Err(PointError::Member);
                }
                (None, first)
            }
        };
        let flags = self.bits.map(Flags::from_byte);
        let number = match kind {
            PointKind::Real => Number::Real(self.real.ok_or(PointError::NoValue)?),
            PointKind::Discrete => {
                let value = value.ok_or(PointError::NoValue)?;
                Number::Discrete(i32::try_from(value).map_err(|_| PointError::Member)?)
            }
            PointKind::State => Number::State(self.bits.ok_or(PointError::NoValue)? >> 6),
        };
        let spare = match kind {
            PointKind::Real => false,
            PointKind::Discrete | PointKind::State => self.real.is_some(),
        };
        if spare || (seconds.is_some() && self.extended.is_some()) {
            return Err(PointError::Member);
        }
        let stamp = match (self.extended, seconds) {
            (Some(extended), _) => Some(extended),
            (None, Some(seconds)) => Some(time(seconds, 0)),
            (None, None) => None,
        };
        // A time stamp that is no time is one the partner cannot vouch for.
        // Without quality there is nothing to say it in, and none is made up:
        // the point then has no time.
        let flags = match stamp {
            Some(None) => flags.map(|flags| Flags {
                time_invalid: true,
                ..flags
            }),
            _ => flags,
        };
        Ok(PointData {
            value: number,
            flags,
            time: stamp.flatten(),
            counter: self.counter,
        })
    }
}

/// Reads the value of a point of `kind`.
pub fn decode(kind: PointKind, data: &Data, layout: Layout) -> Result<PointData, PointError> {
    let mut members = Members::default();
    match data {
        Data::Structure(parts) => {
            for part in parts {
                members.add(part)?;
            }
        }
        // A value alone.
        Data::Integer(value) if kind == PointKind::Discrete => {
            members.integers = [Some(*value), None];
        }
        Data::Float(_) if kind == PointKind::Real => members.add(data)?,
        Data::BitString(_) if kind == PointKind::State => members.add(data)?,
        _ => return Err(PointError::NoValue),
    }
    members.into_point(kind, layout)
}

/// Which of the types of a point is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeForm {
    None,
    Seconds,
    Milliseconds,
}

/// The value as MMS carries it, for a simulated partner and for tests. Quality
/// is written when the point has flags, the change counter when it has one. A
/// state point always carries its flags.
pub fn encode(point: &PointData, time_form: TimeForm, layout: Layout) -> Data {
    let flags = point.flags.unwrap_or_default();
    let value = match point.value {
        Number::Real(value) => Data::Float(Float::Single(value)),
        Number::Discrete(value) => Data::Integer(value.into()),
        Number::State(state) => Data::BitString(BitString::from_byte(flags.to_byte(state))),
    };
    let since = point
        .time
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok());
    let seconds = |since: Duration| Data::Integer(i64::try_from(since.as_secs()).unwrap_or(0));
    let stamp = match (time_form, since) {
        (TimeForm::None, _) | (_, None) => None,
        (TimeForm::Seconds, Some(since)) => Some(seconds(since)),
        (TimeForm::Milliseconds, Some(since)) => Some(Data::Structure(vec![
            seconds(since),
            Data::Integer(since.subsec_millis().into()),
        ])),
    };
    let quality = match point.value {
        Number::State(_) => None,
        _ => point
            .flags
            .map(|flags| Data::BitString(BitString::from_byte(flags.to_byte(0)))),
    };
    let counter = point.counter.map(|counter| Data::Unsigned(counter.into()));
    if stamp.is_none() && quality.is_none() && counter.is_none() {
        return value;
    }
    let mut parts = vec![value];
    if let Some(stamp) = stamp {
        let first = match point.value {
            // The value of a state point is its quality byte, which follows
            // the time.
            Number::State(_) => true,
            Number::Discrete(_) => layout.discrete_time_first && time_form == TimeForm::Seconds,
            Number::Real(_) => false,
        };
        parts.insert(usize::from(!first), stamp);
    }
    parts.extend(quality);
    parts.extend(counter);
    Data::Structure(parts)
}

#[cfg(test)]
mod tests;
