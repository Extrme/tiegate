//! Fixed byte sequences, so that reader and writer cannot agree on a mistake.

use tase2_ber::{BerError, BitString, Oid, Reader, Tag, Writer};

fn write(build: impl FnOnce(&mut Writer)) -> Vec<u8> {
    let mut writer = Writer::new();
    build(&mut writer);
    writer.into_bytes()
}

#[test]
fn integers_use_the_shortest_twos_complement() {
    for (value, expected) in [
        (0_i64, vec![0x02, 0x01, 0x00]),
        (127, vec![0x02, 0x01, 0x7f]),
        (128, vec![0x02, 0x02, 0x00, 0x80]),
        (-1, vec![0x02, 0x01, 0xff]),
        (-129, vec![0x02, 0x02, 0xff, 0x7f]),
    ] {
        assert_eq!(write(|w| w.integer(Tag::INTEGER, value)), expected);
        let tlv = Reader::new(&expected).expect(Tag::INTEGER).unwrap();
        assert_eq!(tlv.as_i64(), Ok(value));
    }
}

#[test]
fn the_largest_unsigned_value_needs_nine_bytes() {
    let bytes = write(|w| w.unsigned(Tag::INTEGER, u64::MAX));
    assert_eq!(
        bytes,
        [
            0x02, 0x09, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff
        ]
    );
    let tlv = Reader::new(&bytes).read().unwrap();
    assert_eq!(tlv.as_u64(), Ok(u64::MAX));
    assert_eq!(tlv.as_i64(), Err(BerError::OutOfRange("integer")));
}

#[test]
fn a_negative_value_is_not_an_unsigned_integer() {
    let tlv = Reader::new(&[0x02, 0x01, 0xff]).read().unwrap();
    assert!(tlv.as_u64().is_err());
}

#[test]
fn bit_zero_is_the_most_significant_bit() {
    let mut bits = BitString::zeros(8);
    bits.set(0, true);
    assert_eq!(
        write(|w| w.bit_string(Tag::BIT_STRING, &bits)),
        [0x03, 0x02, 0x00, 0x80]
    );

    let input = [0x03, 0x02, 0x03, 0b0100_0000];
    let decoded = Reader::new(&input).read().unwrap().as_bit_string().unwrap();
    assert_eq!(decoded.len(), 5);
    assert!(!decoded.get(0));
    assert!(decoded.get(1));
    assert!(!decoded.get(7), "bits past the end read as false");
}

#[test]
fn object_identifiers() {
    let mms_context: Oid = "1.0.9506.2.3".parse().unwrap();
    let encoded = [0x06, 0x05, 0x28, 0xca, 0x22, 0x02, 0x03];
    assert_eq!(write(|w| w.oid(Tag::OID, &mms_context)), encoded);
    let decoded = Reader::new(&encoded).read().unwrap().as_oid().unwrap();
    assert_eq!(decoded.to_string(), "1.0.9506.2.3");

    let acse: Oid = "2.2.1.0.1".parse().unwrap();
    assert_eq!(
        write(|w| w.oid(Tag::OID, &acse)),
        [0x06, 0x04, 0x52, 0x01, 0x00, 0x01]
    );
}

#[test]
fn long_lengths() {
    let content = vec![0xab; 200];
    let bytes = write(|w| w.primitive(Tag::OCTET_STRING, &content));
    assert_eq!(bytes[..3], [0x04, 0x81, 0xc8]);
    assert_eq!(Reader::new(&bytes).read().unwrap().value(), content);
}

#[test]
fn nested_values_and_high_tag_numbers() {
    let bytes = write(|w| {
        w.constructed(Tag::context(200), |w| {
            w.integer(Tag::context(0), 5);
        });
    });
    assert_eq!(bytes, [0xbf, 0x81, 0x48, 0x03, 0x80, 0x01, 0x05]);
    let outer = Reader::new(&bytes)
        .expect(Tag::context(200).constructed())
        .unwrap();
    let mut inner = outer.children().unwrap();
    assert_eq!(inner.expect(Tag::context(0)).unwrap().as_i64(), Ok(5));
    inner.finish().unwrap();
}

#[test]
fn indefinite_length_is_accepted_on_constructed_values() {
    let input = [
        0x30, 0x80, 0x30, 0x80, 0x02, 0x01, 0x05, 0x00, 0x00, 0x00, 0x00, 0x05, 0x00,
    ];
    let mut reader = Reader::new(&input);
    let outer = reader.expect(Tag::SEQUENCE).unwrap();
    let inner = outer.children().unwrap().expect(Tag::SEQUENCE).unwrap();
    let number = inner.children().unwrap().expect(Tag::INTEGER).unwrap();
    assert_eq!(number.as_i64(), Ok(5));
    reader.expect(Tag::NULL).unwrap().as_null().unwrap();

    assert_eq!(
        Reader::new(&[0x04, 0x80, 0x00, 0x00]).read().unwrap_err(),
        BerError::BadLength
    );
    assert_eq!(
        Reader::new(&[0x30, 0x80, 0x02, 0x01, 0x05])
            .read()
            .unwrap_err(),
        BerError::Truncated
    );
}

#[test]
fn bad_input_is_an_error() {
    assert_eq!(Reader::new(&[]).read().unwrap_err(), BerError::Truncated);
    assert_eq!(
        Reader::new(&[0x02]).read().unwrap_err(),
        BerError::Truncated
    );
    assert_eq!(
        Reader::new(&[0x04, 0x05, 0x01]).read().unwrap_err(),
        BerError::LengthOverrun {
            length: 5,
            remaining: 1
        }
    );
    // A length of 4 GiB is rejected from the header alone.
    assert!(matches!(
        Reader::new(&[0x04, 0x84, 0xff, 0xff, 0xff, 0xff]).read(),
        Err(BerError::LengthOverrun { .. })
    ));
    assert_eq!(
        Reader::new(&[0x04, 0x85, 1, 0, 0, 0, 0])
            .read()
            .unwrap_err(),
        BerError::BadLength
    );
    assert!(matches!(
        Reader::new(&[0x05, 0x00]).expect(Tag::INTEGER),
        Err(BerError::UnexpectedTag { .. })
    ));
    assert_eq!(
        Reader::new(&[]).expect(Tag::INTEGER).unwrap_err(),
        BerError::Missing(Tag::INTEGER)
    );
    assert!(
        Reader::new(&[0x1f, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f, 0x00])
            .read()
            .is_err()
    );
}

fn nested(levels: usize) -> Vec<u8> {
    let mut bytes = vec![0x05, 0x00];
    for _ in 0..levels {
        let mut writer = Writer::new();
        writer.constructed(Tag::SEQUENCE, |w| w.raw(&bytes));
        bytes = writer.into_bytes();
    }
    bytes
}

fn descend(mut reader: Reader<'_>) -> Result<(), BerError> {
    while !reader.is_empty() {
        let value = reader.read()?;
        if value.tag.constructed {
            descend(value.children()?)?;
        }
    }
    Ok(())
}

#[test]
fn nesting_is_limited_to_sixteen_levels() {
    assert_eq!(descend(Reader::new(&nested(16))), Ok(()));
    assert_eq!(
        descend(Reader::new(&nested(17))),
        Err(BerError::TooDeep(16))
    );
}

#[test]
fn indefinite_nesting_is_limited_too() {
    let mut input = Vec::new();
    for _ in 0..10_000 {
        input.extend_from_slice(&[0x30, 0x80]);
    }
    assert_eq!(
        Reader::new(&input).read().unwrap_err(),
        BerError::TooDeep(16)
    );
}

#[test]
fn the_largest_limit_is_still_a_limit() {
    let indefinite: Vec<u8> = [0x30, 0x80].repeat(100_000);
    assert_eq!(
        Reader::with_max_depth(&indefinite, u8::MAX)
            .read()
            .unwrap_err(),
        BerError::TooDeep(u8::MAX)
    );

    let definite = nested(usize::from(u8::MAX) + 1);
    let mut value = Reader::with_max_depth(&definite, u8::MAX).read().unwrap();
    let mut levels = 0;
    let error = loop {
        match value.children() {
            Ok(mut children) => value = children.read().unwrap(),
            Err(error) => break error,
        }
        levels += 1;
    };
    assert_eq!((levels, error), (255, BerError::TooDeep(u8::MAX)));
}

#[test]
fn unused_bits_do_not_change_a_bit_string() {
    let clean = BitString::borrowed(3, &[0b0100_0000]).unwrap();
    let padded = BitString::borrowed(3, &[0b0100_0111]).unwrap();
    assert_eq!(clean, padded);
    assert_eq!(padded.first_byte(), 0b0100_0000);
}
