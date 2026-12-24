use proptest::prelude::*;
use tase2_ber::{Reader, Writer};

use super::*;

/// The value in the bytes of one MMS value.
fn read(kind: PointKind, bytes: &[u8], layout: Layout) -> Result<PointData, PointError> {
    let data = Data::decode(&Reader::new(bytes).read().unwrap()).unwrap();
    decode(kind, &data, layout)
}

fn state(bytes: &[u8]) -> Result<PointData, PointError> {
    read(PointKind::State, bytes, Layout::default())
}

fn real(bytes: &[u8]) -> Result<PointData, PointError> {
    read(PointKind::Real, bytes, Layout::default())
}

fn at(seconds: u64, millis: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(seconds * 1000 + millis)
}

/// 0x6553f100 seconds after 1970.
const SECONDS: u64 = 1_700_000_000;

#[test]
fn every_validity_and_origin_is_read_from_its_bits() {
    use Source::{Calculated, Entered, Estimated, Telemetered};
    use Validity::{Held, NotValid, Suspect, Valid};
    let table = [
        (0x00, Valid, Telemetered),
        (0x04, Valid, Calculated),
        (0x08, Valid, Entered),
        (0x0c, Valid, Estimated),
        (0x10, Held, Telemetered),
        (0x14, Held, Calculated),
        (0x18, Held, Entered),
        (0x1c, Held, Estimated),
        (0x20, Suspect, Telemetered),
        (0x24, Suspect, Calculated),
        (0x28, Suspect, Entered),
        (0x2c, Suspect, Estimated),
        (0x30, NotValid, Telemetered),
        (0x34, NotValid, Calculated),
        (0x38, NotValid, Entered),
        (0x3c, NotValid, Estimated),
    ];
    for (byte, validity, source) in table {
        let expected = Flags {
            validity,
            source,
            normal_value: false,
            time_invalid: false,
        };
        // A state point, whose state is 2.
        let got = state(&[0x84, 0x02, 0x00, byte | 0x80]).unwrap();
        assert_eq!(got.value, Number::State(2), "{byte:02x}");
        assert_eq!(got.flags, Some(expected), "{byte:02x}");
        // The same byte beside a real value of 1.5.
        let structure = [
            0xa2, 0x0b, 0x87, 0x05, 0x08, 0x3f, 0xc0, 0x00, 0x00, 0x84, 0x02, 0x00, byte,
        ];
        let got = real(&structure).unwrap();
        assert_eq!(got.value, Number::Real(1.5), "{byte:02x}");
        assert_eq!(got.flags, Some(expected), "{byte:02x}");
        assert_eq!(expected.to_byte(0), byte);
    }
}

#[test]
fn the_last_two_bits_and_the_state_are_told_apart() {
    for (byte, normal_value, time_invalid) in
        [(0x01, false, true), (0x02, true, false), (0x03, true, true)]
    {
        let got = state(&[0x84, 0x02, 0x00, byte]).unwrap();
        let flags = got.flags.unwrap();
        assert_eq!(
            (got.value, flags.normal_value, flags.time_invalid),
            (Number::State(0), normal_value, time_invalid)
        );
    }
    for (byte, number) in [(0x00, 0), (0x40, 1), (0x80, 2), (0xc0, 3)] {
        let got = state(&[0x84, 0x02, 0x00, byte]).unwrap();
        assert_eq!(got.value, Number::State(number));
        assert_eq!(got.flags, Some(Flags::default()));
    }
}

#[test]
fn a_bare_value_has_no_quality_and_no_time() {
    let got = real(&[0x87, 0x05, 0x08, 0x42, 0x48, 0x00, 0x00]).unwrap();
    let expected = PointData {
        value: Number::Real(50.0),
        flags: None,
        time: None,
        counter: None,
    };
    assert_eq!(got, expected);
    let got = read(PointKind::Discrete, &[0x85, 0x01, 0xfd], Layout::default()).unwrap();
    assert_eq!(got.value, Number::Discrete(-3));
}

#[test]
fn time_stamps_of_both_precisions_and_the_change_counter_are_read() {
    // { 1.5, seconds, flags, counter 7 }
    let seconds = [
        0xa2, 0x14, 0x87, 0x05, 0x08, 0x3f, 0xc0, 0x00, 0x00, 0x85, 0x04, 0x65, 0x53, 0xf1, 0x00,
        0x84, 0x02, 0x00, 0x00, 0x86, 0x01, 0x07,
    ];
    let got = real(&seconds).unwrap();
    assert_eq!((got.time, got.counter), (Some(at(SECONDS, 0)), Some(7)));
    // { { seconds, 250 ms }, state 1 }
    let millis = [
        0xa2, 0x10, 0xa2, 0x0a, 0x85, 0x04, 0x65, 0x53, 0xf1, 0x00, 0x85, 0x02, 0x00, 0xfa, 0x84,
        0x02, 0x00, 0x40,
    ];
    let got = state(&millis).unwrap();
    assert_eq!(
        (got.value, got.time),
        (Number::State(1), Some(at(SECONDS, 250)))
    );
}

#[test]
fn the_partner_settles_where_the_time_of_a_discrete_point_is() {
    // Two integers: 5 and 0x6553f100.
    let value_first = [
        0xa2, 0x09, 0x85, 0x01, 0x05, 0x85, 0x04, 0x65, 0x53, 0xf1, 0x00,
    ];
    let time_first = [
        0xa2, 0x09, 0x85, 0x04, 0x65, 0x53, 0xf1, 0x00, 0x85, 0x01, 0x05,
    ];
    let other_way = Layout {
        discrete_time_first: true,
    };
    for (bytes, layout) in [(value_first, Layout::default()), (time_first, other_way)] {
        let got = read(PointKind::Discrete, &bytes, layout).unwrap();
        assert_eq!(got.value, Number::Discrete(5));
        assert_eq!(got.time, Some(at(SECONDS, 0)));
    }
}

#[test]
fn a_time_that_is_none_is_one_not_vouched_for() {
    // 1000 ms, and seconds before 1970.
    for extended in [
        [0x85, 0x01, 0x01, 0x85, 0x02, 0x03, 0xe8],
        [0x85, 0x01, 0xff, 0x85, 0x02, 0x00, 0x01],
    ] {
        let mut bytes = vec![0xa2, 0x0d, 0xa2, 0x07];
        bytes.extend_from_slice(&extended);
        // State 1, NOTVALID, ESTIMATED: the quality stays as sent.
        bytes.extend_from_slice(&[0x84, 0x02, 0x00, 0x7c]);
        let got = state(&bytes).unwrap();
        assert_eq!((got.value, got.time), (Number::State(1), None));
        let expected = Flags {
            validity: Validity::NotValid,
            source: Source::Estimated,
            normal_value: false,
            time_invalid: true,
        };
        assert_eq!(got.flags, Some(expected));
    }
}

#[test]
fn a_time_that_is_none_invents_no_quality() {
    let data = Data::Structure(vec![
        Data::Float(Float::Single(1.5)),
        Data::Structure(vec![Data::Integer(1), Data::Integer(1_000)]),
    ]);
    let got = decode(PointKind::Real, &data, Layout::default()).unwrap();
    assert_eq!((got.time, got.flags), (None, None));
}

#[test]
fn seconds_have_thirty_two_bits() {
    let stamped = |seconds| {
        let data = Data::Structure(vec![
            Data::Float(Float::Single(1.5)),
            Data::Integer(seconds),
            Data::BitString(BitString::from_byte(0)),
        ]);
        decode(PointKind::Real, &data, Layout::default()).unwrap()
    };
    let last = i64::from(u32::MAX);
    assert_eq!(stamped(last).time, Some(at(u64::from(u32::MAX), 0)));
    let past = stamped(last + 1);
    assert_eq!(past.time, None);
    assert!(past.flags.unwrap().time_invalid);
}

#[test]
fn a_time_tagged_state_point_is_written_time_first() {
    let point = PointData {
        value: Number::State(1),
        flags: Some(Flags::default()),
        time: Some(at(SECONDS, 0)),
        counter: Some(7),
    };
    let expected = Data::Structure(vec![
        Data::Integer(1_700_000_000),
        Data::BitString(BitString::from_byte(0x40)),
        Data::Unsigned(7),
    ]);
    assert_eq!(
        encode(&point, TimeForm::Seconds, Layout::default()),
        expected
    );
}

#[test]
fn a_member_that_does_not_fit_is_refused() {
    let float = || Data::Float(Float::Single(1.0));
    let bits = || Data::BitString(BitString::from_byte(0));
    let integer = || Data::Integer(1);
    let stamp = || Data::Structure(vec![Data::Integer(1), Data::Integer(0)]);
    let decoded = |kind, parts| decode(kind, &Data::Structure(parts), Layout::default());
    let refused = [
        (PointKind::State, vec![bits(), float()]),
        (PointKind::Discrete, vec![integer(), float(), bits()]),
        (PointKind::Real, vec![float(), integer(), stamp()]),
        (PointKind::Discrete, vec![integer(), integer(), stamp()]),
        (PointKind::Discrete, vec![Data::Integer(1 << 31), bits()]),
        (PointKind::Real, vec![float(), Data::Unsigned(1 << 32)]),
        (PointKind::Real, vec![float(), integer(), integer()]),
        (PointKind::State, vec![bits(), integer(), integer()]),
        (
            PointKind::Real,
            vec![float(), Data::BitString(BitString::zeros(9))],
        ),
    ];
    for (kind, parts) in refused {
        let shown = format!("{kind:?} {parts:?}");
        assert_eq!(decoded(kind, parts), Err(PointError::Member), "{shown}");
    }
}

#[test]
fn what_is_no_point_of_the_kind_is_refused() {
    let none = Err(PointError::NoValue);
    let member = Err(PointError::Member);
    // A real value for a state point, and the reverse.
    assert_eq!(state(&[0x87, 0x05, 0x08, 0, 0, 0, 0]), none);
    assert_eq!(real(&[0x84, 0x02, 0x00, 0x00]), none);
    // A structure without the value.
    assert_eq!(real(&[0xa2, 0x04, 0x84, 0x02, 0x00, 0x00]), none);
    // Flags of seven bits.
    assert_eq!(state(&[0x84, 0x02, 0x01, 0x00]), member);
    // Flags twice.
    let twice = [0xa2, 0x08, 0x84, 0x02, 0x00, 0x00, 0x84, 0x02, 0x00, 0x00];
    assert_eq!(state(&twice), member);
    // A boolean among the members.
    assert_eq!(state(&[0xa2, 0x03, 0x83, 0x01, 0xff]), member);
}

fn points() -> impl Strategy<Value = (PointKind, PointData, TimeForm, Layout)> {
    let number = prop_oneof![
        any::<f32>().prop_map(|v| (PointKind::Real, Number::Real(v))),
        any::<i32>().prop_map(|v| (PointKind::Discrete, Number::Discrete(v))),
        (0_u8..4).prop_map(|v| (PointKind::State, Number::State(v))),
    ];
    let flags = any::<u8>().prop_map(Flags::from_byte);
    let time_form = prop::sample::select(vec![
        TimeForm::None,
        TimeForm::Seconds,
        TimeForm::Milliseconds,
    ]);
    (
        number,
        prop::option::of(flags),
        (0..4_000_000_000_u64, 0..1000_u64),
        time_form,
        prop::option::of(any::<u16>()),
        any::<bool>(),
    )
        .prop_map(|((kind, value), flags, time, form, counter, first)| {
            let time = match form {
                TimeForm::None => None,
                TimeForm::Seconds => Some(at(time.0, 0)),
                TimeForm::Milliseconds => Some(at(time.0, time.1)),
            };
            let flags = match kind {
                PointKind::State => Some(flags.unwrap_or_default()),
                _ => flags,
            };
            let point = PointData {
                value,
                flags,
                time,
                counter: counter.map(u32::from),
            };
            let layout = Layout {
                discrete_time_first: first,
            };
            (kind, point, form, layout)
        })
}

proptest! {
    #[test]
    fn what_is_written_is_read_back((kind, point, form, layout) in points()) {
        let mut writer = Writer::new();
        encode(&point, form, layout).encode(&mut writer);
        let got = read(kind, &writer.into_bytes(), layout).unwrap();
        // A NaN is not equal to itself.
        match (got.value, point.value) {
            (Number::Real(a), Number::Real(b)) => prop_assert_eq!(a.to_bits(), b.to_bits()),
            (a, b) => prop_assert_eq!(a, b),
        }
        prop_assert_eq!(got.flags, point.flags);
        prop_assert_eq!(got.time, point.time);
        prop_assert_eq!(got.counter, point.counter);
    }

    #[test]
    fn any_value_is_read_without_a_panic(bytes in prop::collection::vec(any::<u8>(), 0..64)) {
        if let Ok(values) = Data::decode_list(Reader::new(&bytes)) {
            for value in &values {
                for kind in [PointKind::Real, PointKind::Discrete, PointKind::State] {
                    let _ = decode(kind, value, Layout::default());
                }
            }
        }
    }
}
