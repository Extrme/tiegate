//! How things are written out. Whatever the partner sent goes through [`text`]:
//! it must not be able to steer the terminal.

use jiff::Timestamp;
use tase2_client::point::{Number, PointData, PointKind, Source, Validity};
use tase2_client::reports::Cause;
use tase2_client::session::State;
use tase2_mms::data::{Data, Float};
use tase2_mms::variable::ObjectName;

/// Control characters and the like, which reorder or hide text, are escaped.
pub(crate) fn text(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    for c in text.chars() {
        let plain = c == ' ' || c.is_ascii_graphic() || (!c.is_ascii() && c.is_alphanumeric());
        match plain {
            true => shown.push(c),
            false => shown.extend(c.escape_unicode()),
        }
    }
    shown
}

pub(crate) fn name(name: &ObjectName) -> String {
    match name {
        ObjectName::Vmd(item) | ObjectName::Association(item) => format!("/{}", text(item)),
        ObjectName::Domain { domain, item } => format!("{}/{}", text(domain), text(item)),
    }
}

/// How many bytes of a value are written out.
const BYTES: usize = 64;

fn hex(bytes: &[u8]) -> String {
    let shown = bytes.iter().take(BYTES);
    let mut hex: String = shown.map(|byte| format!("{byte:02x}")).collect();
    if bytes.len() > BYTES {
        hex.push('…');
    }
    hex
}

/// A value as it came. The decoder limits how deep it nests.
pub(crate) fn data(value: &Data) -> String {
    let list = |items: &[Data]| {
        let items: Vec<_> = items.iter().map(data).collect();
        items.join(", ")
    };
    match value {
        Data::Array(items) => format!("array({})", list(items)),
        Data::Structure(items) => format!("structure({})", list(items)),
        Data::Boolean(value) => format!("boolean {value}"),
        Data::BitString(bits) => {
            let bits: String = (0..bits.len().min(BYTES * 8))
                .map(|at| if bits.get(at) { '1' } else { '0' })
                .collect();
            format!("bits {bits}")
        }
        Data::Integer(value) => format!("integer {value}"),
        Data::Unsigned(value) => format!("unsigned {value}"),
        Data::Float(Float::Single(value)) => format!("float {value}"),
        Data::Float(other) => format!("float {other:?}"),
        Data::OctetString(bytes) => format!("octets {}", hex(bytes)),
        Data::VisibleString(value) => format!("string \"{}\"", text(value)),
        Data::GeneralizedTime(value) => format!("time \"{}\"", text(value)),
        Data::BinaryTime(value) => format!("binary time {value:?}"),
        Data::Unknown { tag, content } => format!("unknown {tag:?} {}", hex(content)),
    }
}

pub(crate) fn kind(kind: PointKind) -> &'static str {
    match kind {
        PointKind::Real => "real",
        PointKind::Discrete => "discrete",
        PointKind::State => "state",
    }
}

pub(crate) fn point(point: &PointData) -> String {
    let mut shown = match point.value {
        Number::Real(value) => value.to_string(),
        Number::Discrete(value) => value.to_string(),
        // The two bits; what they mean is in the partner profile.
        Number::State(bits) => format!("state {:02b}", bits & 3),
    };
    match point.flags {
        Some(flags) => {
            let validity = match flags.validity {
                Validity::Valid => "valid",
                Validity::Held => "held",
                Validity::Suspect => "suspect",
                Validity::NotValid => "not valid",
            };
            let source = match flags.source {
                Source::Telemetered => "telemetered",
                Source::Calculated => "calculated",
                Source::Entered => "entered",
                Source::Estimated => "estimated",
            };
            let normal = u8::from(flags.normal_value);
            shown.push_str(&format!(
                ", {validity}, {source}, normal value bit {normal}"
            ));
        }
        None => shown.push_str(", without quality"),
    }
    let vouched = point.flags.is_none_or(|flags| !flags.time_invalid);
    let note = if vouched { "" } else { " (marked invalid)" };
    match point.time.map(Timestamp::try_from) {
        Some(Ok(time)) => shown.push_str(&format!(", time {time}{note}")),
        Some(Err(_)) => shown.push_str(&format!(", time out of range{note}")),
        None if !vouched => shown.push_str(", time marked invalid"),
        None => {}
    }
    if let Some(counter) = point.counter {
        shown.push_str(&format!(", change counter {counter}"));
    }
    shown
}

pub(crate) fn cause(cause: Cause) -> &'static str {
    match cause {
        Cause::Read => "read",
        Cause::Interval => "interval",
        Cause::Integrity => "integrity",
        Cause::Change => "change",
    }
}

pub(crate) fn state(state: State) -> &'static str {
    match state {
        State::Disconnected => "disconnected",
        State::Connecting => "connecting",
        State::CheckingTable => "checking the table",
        State::TransferSets => "setting up transfer sets",
        State::Sync => "reading everything once",
        State::Active => "active",
        State::Locked => "locked",
    }
}

#[cfg(test)]
mod tests {
    use tase2_client::point::Flags;

    use super::*;

    #[test]
    fn what_the_partner_sends_cannot_steer_the_terminal() {
        let hostile = "a\x1b[2J\r\n\u{202e}b";
        let shown = text(hostile);
        assert!(shown.chars().all(|c| c.is_ascii_graphic()), "{shown}");
        assert_eq!(text("U_1 Süd"), "U_1 Süd");
        let value = Data::Structure(vec![Data::VisibleString(hostile.into())]);
        assert!(!data(&value).contains('\x1b'));
    }

    #[test]
    fn a_time_the_partner_does_not_vouch_for_is_said_with_or_without_one() {
        let mut data = PointData {
            value: Number::Real(1.5),
            flags: Some(Flags {
                time_invalid: true,
                ..Flags::default()
            }),
            time: None,
            counter: None,
        };
        assert!(point(&data).contains(", time marked invalid"));
        data.time = Some(std::time::UNIX_EPOCH);
        assert!(point(&data).contains("time 1970-01-01T00:00:00Z (marked invalid)"));
        data.flags = Some(Flags::default());
        assert!(!point(&data).contains("invalid"));
    }
}
