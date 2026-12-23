//! The values MMS carries.
//!
//! A value of a type we do not know, or whose content does not fit its type,
//! is kept as raw bytes, so that one odd value does not cost the whole message.
//! Only damaged encoding, or nesting beyond the limit, fails.

use tase2_ber::{BitString, Class, Reader, Tag, Tlv, Writer};

use crate::MmsError;

const ARRAY: u32 = 1;
const STRUCTURE: u32 = 2;
const BOOLEAN: u32 = 3;
const BIT_STRING: u32 = 4;
const INTEGER: u32 = 5;
const UNSIGNED: u32 = 6;
const FLOATING_POINT: u32 = 7;
const OCTET_STRING: u32 = 9;
const VISIBLE_STRING: u32 = 10;
const GENERALIZED_TIME: u32 = 11;
const BINARY_TIME: u32 = 12;

/// Width of the exponent, sent in front of the number, of the two formats.
const SINGLE_EXPONENT: u8 = 8;
const DOUBLE_EXPONENT: u8 = 11;

const MILLISECONDS_PER_DAY: u32 = 24 * 60 * 60 * 1000;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Float {
    Single(f32),
    Double(f64),
}

/// A time of day, with or without its date.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BinaryTime {
    pub milliseconds_of_day: u32,
    /// Days since 1984-01-01, if the peer sent the date.
    pub day: Option<u16>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Data {
    Array(Vec<Data>),
    Structure(Vec<Data>),
    Boolean(bool),
    BitString(BitString<'static>),
    Integer(i64),
    Unsigned(u64),
    Float(Float),
    OctetString(Vec<u8>),
    VisibleString(String),
    GeneralizedTime(String),
    BinaryTime(BinaryTime),
    /// A value we cannot interpret, as it came.
    Unknown {
        tag: Tag,
        content: Vec<u8>,
    },
}

impl Data {
    pub fn encode(&self, writer: &mut Writer) {
        match self {
            Data::Array(items) => encode_list(writer, Tag::context(ARRAY), items),
            Data::Structure(items) => encode_list(writer, Tag::context(STRUCTURE), items),
            Data::Boolean(value) => writer.boolean(Tag::context(BOOLEAN), *value),
            Data::BitString(bits) => writer.bit_string(Tag::context(BIT_STRING), bits),
            Data::Integer(value) => writer.integer(Tag::context(INTEGER), *value),
            Data::Unsigned(value) => writer.unsigned(Tag::context(UNSIGNED), *value),
            Data::Float(value) => {
                let mut content = Vec::with_capacity(9);
                match value {
                    Float::Single(number) => {
                        content.push(SINGLE_EXPONENT);
                        content.extend_from_slice(&number.to_be_bytes());
                    }
                    Float::Double(number) => {
                        content.push(DOUBLE_EXPONENT);
                        content.extend_from_slice(&number.to_be_bytes());
                    }
                }
                writer.primitive(Tag::context(FLOATING_POINT), &content);
            }
            Data::OctetString(bytes) => writer.primitive(Tag::context(OCTET_STRING), bytes),
            Data::VisibleString(text) => writer.string(Tag::context(VISIBLE_STRING), text),
            Data::GeneralizedTime(text) => writer.string(Tag::context(GENERALIZED_TIME), text),
            Data::BinaryTime(time) => {
                let mut content = time.milliseconds_of_day.to_be_bytes().to_vec();
                if let Some(day) = time.day {
                    content.extend_from_slice(&day.to_be_bytes());
                }
                writer.primitive(Tag::context(BINARY_TIME), &content);
            }
            Data::Unknown { tag, content } => {
                if tag.constructed {
                    writer.constructed(*tag, |writer| writer.raw(content));
                } else {
                    writer.primitive(*tag, content);
                }
            }
        }
    }

    /// Reads one value. The nesting limit is that of the reader `value` comes
    /// from.
    pub fn decode(value: &Tlv<'_>) -> Result<Data, MmsError> {
        let unknown = || Data::Unknown {
            tag: value.tag,
            content: value.value().to_vec(),
        };
        if value.tag.class != Class::Context {
            return Ok(unknown());
        }
        if value.tag.constructed {
            return Ok(match value.tag.number {
                ARRAY => Data::Array(Self::decode_list(value.children()?)?),
                STRUCTURE => Data::Structure(Self::decode_list(value.children()?)?),
                _ => unknown(),
            });
        }
        let content = value.value();
        let text = || std::str::from_utf8(content).ok().map(str::to_owned);
        let known = match value.tag.number {
            BOOLEAN => value.as_bool().ok().map(Data::Boolean),
            BIT_STRING => value
                .as_bit_string()
                .ok()
                .map(|bits| Data::BitString(bits.into_owned())),
            INTEGER => signed(content).map(Data::Integer),
            UNSIGNED => unsigned(content).map(Data::Unsigned),
            FLOATING_POINT => float(content).map(Data::Float),
            OCTET_STRING => Some(Data::OctetString(content.to_vec())),
            VISIBLE_STRING => text().map(Data::VisibleString),
            GENERALIZED_TIME => text().map(Data::GeneralizedTime),
            BINARY_TIME => binary_time(content).map(Data::BinaryTime),
            _ => None,
        };
        Ok(known.unwrap_or_else(unknown))
    }

    /// Reads all values that are left in `reader`.
    pub fn decode_list(mut reader: Reader<'_>) -> Result<Vec<Data>, MmsError> {
        let mut items = Vec::new();
        while !reader.is_empty() {
            items.push(Self::decode(&reader.read()?)?);
        }
        Ok(items)
    }

    /// The types of all values in here that could not be interpreted, for the
    /// caller to report.
    pub fn unknown_types(&self) -> Vec<Tag> {
        let mut found = Vec::new();
        self.collect_unknown(&mut found);
        found
    }

    fn collect_unknown(&self, found: &mut Vec<Tag>) {
        match self {
            Data::Array(items) | Data::Structure(items) => {
                for item in items {
                    item.collect_unknown(found);
                }
            }
            Data::Unknown { tag, .. } => found.push(*tag),
            _ => {}
        }
    }
}

fn encode_list(writer: &mut Writer, tag: Tag, items: &[Data]) {
    writer.constructed(tag, |writer| {
        for item in items {
            item.encode(writer);
        }
    });
}

/// A signed integer of any length whose value fits: sign bytes that add nothing
/// are passed over.
fn signed(mut content: &[u8]) -> Option<i64> {
    while let [first @ (0x00 | 0xff), rest @ ..] = content
        && let Some(next) = rest.first()
        && (next & 0x80 != 0) == (*first == 0xff)
    {
        content = rest;
    }
    if content.is_empty() || content.len() > 8 {
        return None;
    }
    let sign = if content.first()? & 0x80 == 0 { 0 } else { -1 };
    Some(
        content
            .iter()
            .fold(sign, |number: i64, byte| (number << 8) | i64::from(*byte)),
    )
}

/// An unsigned integer of any length whose value fits. Peers that leave out the
/// leading zero are taken at their word: the type cannot be negative.
fn unsigned(content: &[u8]) -> Option<u64> {
    if content.is_empty() {
        return None;
    }
    content.iter().try_fold(0_u64, |number, byte| {
        number.checked_mul(256)?.checked_add(u64::from(*byte))
    })
}

fn float(content: &[u8]) -> Option<Float> {
    match content.split_first()? {
        (&SINGLE_EXPONENT, number) => {
            Some(Float::Single(f32::from_be_bytes(number.try_into().ok()?)))
        }
        (&DOUBLE_EXPONENT, number) => {
            Some(Float::Double(f64::from_be_bytes(number.try_into().ok()?)))
        }
        _ => None,
    }
}

fn binary_time(content: &[u8]) -> Option<BinaryTime> {
    let (milliseconds, day) = content.split_first_chunk::<4>()?;
    let day = match day {
        [] => None,
        _ => Some(u16::from_be_bytes(day.try_into().ok()?)),
    };
    let milliseconds_of_day = u32::from_be_bytes(*milliseconds);
    (milliseconds_of_day < MILLISECONDS_PER_DAY).then_some(BinaryTime {
        milliseconds_of_day,
        day,
    })
}
