use proptest::prelude::*;
use tase2_ber::{BitString, Reader, Tag, Writer};
use tase2_mms::data::{BinaryTime, Data, Float};

fn encode(data: &Data) -> Vec<u8> {
    let mut writer = Writer::new();
    data.encode(&mut writer);
    writer.into_bytes()
}

fn decode(bytes: &[u8]) -> Data {
    let mut reader = Reader::new(bytes);
    let value = reader.read().unwrap();
    reader.finish().unwrap();
    Data::decode(&value).unwrap()
}

fn unknown(number: u32, content: &[u8]) -> Data {
    Data::Unknown {
        tag: Tag::context(number),
        content: content.to_vec(),
    }
}

fn two_bits(first: bool, second: bool) -> BitString<'static> {
    let mut bits = BitString::zeros(2);
    bits.set(0, first);
    bits.set(1, second);
    bits
}

#[test]
fn every_type_has_the_expected_bytes() {
    let cases: Vec<(Data, &[u8])> = vec![
        (Data::Boolean(true), &[0x83, 0x01, 0xff]),
        (
            Data::BitString(BitString::from_byte(0b1010_0000)),
            &[0x84, 0x02, 0x00, 0xa0],
        ),
        // Two bits, such as the state of a switch.
        (
            Data::BitString(two_bits(true, false)),
            &[0x84, 0x02, 0x06, 0x80],
        ),
        (
            Data::GeneralizedTime("2026".into()),
            &[0x8b, 0x04, 0x32, 0x30, 0x32, 0x36],
        ),
        (Data::Integer(-2), &[0x85, 0x01, 0xfe]),
        (Data::Integer(200), &[0x85, 0x02, 0x00, 0xc8]),
        (Data::Unsigned(200), &[0x86, 0x02, 0x00, 0xc8]),
        (
            Data::Float(Float::Single(1.5)),
            &[0x87, 0x05, 0x08, 0x3f, 0xc0, 0x00, 0x00],
        ),
        (
            Data::Float(Float::Double(-2.0)),
            &[0x87, 0x09, 0x0b, 0xc0, 0, 0, 0, 0, 0, 0, 0],
        ),
        (Data::OctetString(vec![1, 2]), &[0x89, 0x02, 0x01, 0x02]),
        (Data::VisibleString("ab".into()), &[0x8a, 0x02, 0x61, 0x62]),
        (
            Data::BinaryTime(BinaryTime {
                milliseconds_of_day: 1000,
                day: None,
            }),
            &[0x8c, 0x04, 0, 0, 0x03, 0xe8],
        ),
        (
            Data::BinaryTime(BinaryTime {
                milliseconds_of_day: 1000,
                day: Some(2),
            }),
            &[0x8c, 0x06, 0, 0, 0x03, 0xe8, 0, 2],
        ),
        (
            Data::Structure(vec![
                Data::Array(vec![Data::Integer(1), Data::Integer(2)]),
                Data::Boolean(false),
            ]),
            &[
                0xa2, 0x0b, 0xa1, 0x06, 0x85, 0x01, 0x01, 0x85, 0x01, 0x02, 0x83, 0x01, 0x00,
            ],
        ),
    ];
    for (data, bytes) in cases {
        assert_eq!(encode(&data), bytes, "{data:?}");
        assert_eq!(decode(bytes), data);
        assert!(data.unknown_types().is_empty());
    }
}

#[test]
fn integers_of_other_lengths_are_read() {
    // Longer than needed.
    assert_eq!(decode(&[0x85, 0x03, 0x00, 0x00, 0x07]), Data::Integer(7));
    assert_eq!(decode(&[0x85, 0x02, 0xff, 0xff]), Data::Integer(-1));
    // Longer than 64 bits, but only by sign bytes.
    let mut seven = vec![0x85, 0x0a];
    seven.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 7]);
    assert_eq!(decode(&seven), Data::Integer(7));
    let mut minus_one = vec![0x85, 0x0a];
    minus_one.extend_from_slice(&[0xff; 10]);
    assert_eq!(decode(&minus_one), Data::Integer(-1));
    // An unsigned value without its leading zero, and with two of them.
    assert_eq!(decode(&[0x86, 0x01, 0xc8]), Data::Unsigned(200));
    assert_eq!(decode(&[0x86, 0x03, 0x00, 0x00, 0xc8]), Data::Unsigned(200));
}

#[test]
fn what_cannot_be_interpreted_is_kept_and_reported() {
    // An unknown type, a number too wide, a float of another format, an empty
    // boolean and a time of five bytes.
    let nine = [1, 0, 0, 0, 0, 0, 0, 0, 0];
    let cases: Vec<(&[u8], Data)> = vec![
        (&[0x91, 0x01, 0x2a], unknown(17, &[0x2a])),
        (&[0x85, 0x09, 1, 0, 0, 0, 0, 0, 0, 0, 0], unknown(5, &nine)),
        (&[0x87, 0x03, 0x05, 0, 0], unknown(7, &[0x05, 0, 0])),
        (&[0x83, 0x00], unknown(3, &[])),
        (&[0x8c, 0x05, 0, 0, 0, 0, 0], unknown(12, &[0; 5])),
        // A time of day after the day has ended.
        (
            &[0x8c, 0x04, 0xff, 0xff, 0xff, 0xff],
            unknown(12, &[0xff; 4]),
        ),
    ];
    for (bytes, expected) in cases {
        let data = decode(bytes);
        assert_eq!(data, expected);
        assert_eq!(encode(&data), bytes);
        assert_eq!(data.unknown_types().len(), 1);
    }

    // One odd value does not cost its neighbours.
    let data = decode(&[0xa2, 0x06, 0x91, 0x01, 0x2a, 0x83, 0x01, 0x01]);
    assert_eq!(
        data,
        Data::Structure(vec![unknown(17, &[0x2a]), Data::Boolean(true)])
    );
}

/// `depth` structures inside each other.
fn nested(depth: usize) -> Data {
    (0..depth).fold(Data::Boolean(true), |inner, _| Data::Structure(vec![inner]))
}

#[test]
fn nesting_stops_at_the_limit() {
    assert_eq!(decode(&encode(&nested(16))), nested(16));

    let bytes = encode(&nested(17));
    let value = Reader::new(&bytes).read().unwrap();
    assert!(Data::decode(&value).is_err());
}

fn data() -> impl Strategy<Value = Data> {
    let number = prop_oneof![
        prop::num::f32::NORMAL.prop_map(Float::Single),
        prop::num::f64::NORMAL.prop_map(Float::Double),
    ];
    let leaf = prop_oneof![
        any::<bool>().prop_map(Data::Boolean),
        any::<u8>().prop_map(|byte| Data::BitString(BitString::from_byte(byte))),
        any::<i64>().prop_map(Data::Integer),
        any::<u64>().prop_map(Data::Unsigned),
        number.prop_map(Data::Float),
        proptest::collection::vec(any::<u8>(), 0..20).prop_map(Data::OctetString),
        ".{0,20}".prop_map(Data::VisibleString),
        ".{0,20}".prop_map(Data::GeneralizedTime),
        (0..86_400_000_u32, any::<Option<u16>>()).prop_map(|(milliseconds_of_day, day)| {
            Data::BinaryTime(BinaryTime {
                milliseconds_of_day,
                day,
            })
        }),
    ];
    leaf.prop_recursive(5, 40, 5, |inner| {
        prop_oneof![
            proptest::collection::vec(inner.clone(), 0..5).prop_map(Data::Array),
            proptest::collection::vec(inner, 0..5).prop_map(Data::Structure),
        ]
    })
}

proptest! {
    #[test]
    fn every_value_survives_a_round_trip(data in data()) {
        prop_assert_eq!(decode(&encode(&data)), data);
    }

    #[test]
    fn arbitrary_bytes_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..200)) {
        let _ = Data::decode_list(Reader::new(&bytes));
    }
}
