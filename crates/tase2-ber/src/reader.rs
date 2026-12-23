use crate::{BerError, BitString, Class, Oid, Result, Tag};

/// How many constructed values may be nested by default.
pub const DEFAULT_MAX_DEPTH: u8 = 16;

/// Reads the BER values of one level, one after the other.
#[derive(Debug, Clone)]
pub struct Reader<'a> {
    input: &'a [u8],
    depth: u8,
    max_depth: u8,
}

/// One value: its tag and its content.
#[derive(Debug, Clone, Copy)]
pub struct Tlv<'a> {
    pub tag: Tag,
    value: &'a [u8],
    raw: &'a [u8],
    depth: u8,
    max_depth: u8,
}

impl<'a> Reader<'a> {
    pub fn new(input: &'a [u8]) -> Self {
        Self::with_max_depth(input, DEFAULT_MAX_DEPTH)
    }

    pub fn with_max_depth(input: &'a [u8], max_depth: u8) -> Self {
        Self {
            input,
            depth: 0,
            max_depth,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.input.is_empty()
    }

    /// The bytes that have not been read yet.
    pub fn remaining(&self) -> &'a [u8] {
        self.input
    }

    /// The tag of the next value, or `None` at the end.
    pub fn peek_tag(&self) -> Result<Option<Tag>> {
        if self.input.is_empty() {
            return Ok(None);
        }
        parse_tag(self.input).map(|(tag, _)| Some(tag))
    }

    /// Reads the next value, whatever its tag is.
    pub fn read(&mut self) -> Result<Tlv<'a>> {
        let (header, rest) = split_first_value(self.input, self.depth, self.max_depth)?;
        let used = self.input.len().saturating_sub(rest.len());
        let raw = self.input.get(..used).ok_or(BerError::Truncated)?;
        self.input = rest;
        Ok(Tlv {
            tag: header.tag,
            value: header.value,
            raw,
            depth: self.depth,
            max_depth: self.max_depth,
        })
    }

    /// Reads the next value and checks its tag.
    pub fn expect(&mut self, tag: Tag) -> Result<Tlv<'a>> {
        if self.input.is_empty() {
            return Err(BerError::Missing(tag));
        }
        let value = self.read()?;
        if value.tag != tag {
            return Err(BerError::UnexpectedTag {
                expected: tag,
                found: value.tag,
            });
        }
        Ok(value)
    }

    /// Reads the next value only if it has this tag.
    pub fn optional(&mut self, tag: Tag) -> Result<Option<Tlv<'a>>> {
        match self.peek_tag()? {
            Some(found) if found == tag => self.read().map(Some),
            _ => Ok(None),
        }
    }

    /// Fails if anything is left to read.
    pub fn finish(&self) -> Result<()> {
        if self.input.is_empty() {
            Ok(())
        } else {
            Err(BerError::TrailingData)
        }
    }
}

impl<'a> Tlv<'a> {
    /// The content octets.
    pub fn value(&self) -> &'a [u8] {
        self.value
    }

    /// The complete encoding, including tag and length.
    pub fn raw(&self) -> &'a [u8] {
        self.raw
    }

    /// A reader for the values inside this constructed value.
    pub fn children(&self) -> Result<Reader<'a>> {
        if !self.tag.constructed {
            return Err(BerError::InvalidValue("constructed value"));
        }
        Ok(Reader {
            input: self.value,
            depth: deeper(self.depth, self.max_depth)?,
            max_depth: self.max_depth,
        })
    }

    fn primitive(&self) -> Result<&'a [u8]> {
        if self.tag.constructed {
            Err(BerError::InvalidValue("primitive value"))
        } else {
            Ok(self.value)
        }
    }

    pub fn as_bool(&self) -> Result<bool> {
        match self.primitive()? {
            [byte] => Ok(*byte != 0),
            _ => Err(BerError::InvalidValue("boolean")),
        }
    }

    pub fn as_null(&self) -> Result<()> {
        if self.primitive()?.is_empty() {
            Ok(())
        } else {
            Err(BerError::InvalidValue("null"))
        }
    }

    pub fn as_i64(&self) -> Result<i64> {
        let bytes = self.primitive()?;
        let first = *bytes.first().ok_or(BerError::InvalidValue("integer"))?;
        if bytes.len() > 8 {
            return Err(BerError::OutOfRange("integer"));
        }
        let start: i64 = if first & 0x80 == 0 { 0 } else { -1 };
        Ok(bytes
            .iter()
            .fold(start, |acc, byte| (acc << 8) | i64::from(*byte)))
    }

    /// A non-negative integer of up to 64 bits.
    pub fn as_u64(&self) -> Result<u64> {
        let bytes = self.primitive()?;
        let digits = match bytes {
            [] => return Err(BerError::InvalidValue("integer")),
            [first, ..] if first & 0x80 != 0 => {
                return Err(BerError::OutOfRange("unsigned integer"));
            }
            [0, rest @ ..] => rest,
            _ => bytes,
        };
        if digits.len() > 8 {
            return Err(BerError::OutOfRange("unsigned integer"));
        }
        Ok(digits
            .iter()
            .fold(0, |acc, byte| (acc << 8) | u64::from(*byte)))
    }

    pub fn as_i32(&self) -> Result<i32> {
        i32::try_from(self.as_i64()?).map_err(|_| BerError::OutOfRange("integer"))
    }

    pub fn as_u32(&self) -> Result<u32> {
        u32::try_from(self.as_u64()?).map_err(|_| BerError::OutOfRange("unsigned integer"))
    }

    pub fn as_bit_string(&self) -> Result<BitString<'a>> {
        match self.primitive()? {
            [unused, bytes @ ..] => BitString::borrowed(*unused, bytes),
            [] => Err(BerError::InvalidValue("bit string")),
        }
    }

    pub fn as_oid(&self) -> Result<Oid> {
        Oid::decode(self.primitive()?)
    }

    /// The content of a character string.
    pub fn as_str(&self) -> Result<&'a str> {
        std::str::from_utf8(self.primitive()?).map_err(|_| BerError::InvalidValue("string"))
    }

    pub fn as_bytes(&self) -> Result<&'a [u8]> {
        self.primitive()
    }
}

/// The depth one level further in. Compares before adding, so that a limit of
/// `u8::MAX` is still a limit.
fn deeper(depth: u8, max_depth: u8) -> Result<u8> {
    if depth >= max_depth {
        return Err(BerError::TooDeep(max_depth));
    }
    Ok(depth.saturating_add(1))
}

struct Header<'a> {
    tag: Tag,
    value: &'a [u8],
}

/// Splits `input` into its first value and what follows.
fn split_first_value(input: &[u8], depth: u8, max_depth: u8) -> Result<(Header<'_>, &[u8])> {
    let (tag, after_tag) = parse_tag(input)?;
    if tag.class == Class::Universal && tag.number == 0 {
        return Err(BerError::InvalidValue("end-of-contents marker"));
    }
    let (length, content) = parse_length(after_tag)?;
    match length {
        Some(length) => {
            let (value, rest) =
                content
                    .split_at_checked(length)
                    .ok_or(BerError::LengthOverrun {
                        length: length as u64,
                        remaining: content.len(),
                    })?;
            Ok((Header { tag, value }, rest))
        }
        None => {
            // Indefinite length: only for constructed values, and it ends at
            // the first end-of-contents marker of this level.
            if !tag.constructed {
                return Err(BerError::BadLength);
            }
            let inner_depth = deeper(depth, max_depth)?;
            let mut rest = content;
            loop {
                if let Some(after) = rest.strip_prefix(&[0, 0]) {
                    let used = content.len().saturating_sub(rest.len());
                    let value = content.get(..used).ok_or(BerError::Truncated)?;
                    return Ok((Header { tag, value }, after));
                }
                if rest.is_empty() {
                    return Err(BerError::Truncated);
                }
                rest = split_first_value(rest, inner_depth, max_depth)?.1;
            }
        }
    }
}

fn parse_tag(input: &[u8]) -> Result<(Tag, &[u8])> {
    let (&first, mut rest) = input.split_first().ok_or(BerError::Truncated)?;
    let class = match first >> 6 {
        0 => Class::Universal,
        1 => Class::Application,
        2 => Class::Context,
        _ => Class::Private,
    };
    let constructed = first & 0x20 != 0;
    let mut number = u32::from(first & 0x1f);
    if number == 0x1f {
        number = 0;
        loop {
            let (&byte, after) = rest.split_first().ok_or(BerError::Truncated)?;
            rest = after;
            if number > u32::MAX >> 7 {
                return Err(BerError::TagTooLarge);
            }
            number = (number << 7) | u32::from(byte & 0x7f);
            if byte & 0x80 == 0 {
                break;
            }
        }
    }
    let tag = Tag {
        class,
        constructed,
        number,
    };
    Ok((tag, rest))
}

/// Returns the length, or `None` for the indefinite form.
fn parse_length(input: &[u8]) -> Result<(Option<usize>, &[u8])> {
    let (&first, rest) = input.split_first().ok_or(BerError::Truncated)?;
    if first & 0x80 == 0 {
        return Ok((Some(usize::from(first)), rest));
    }
    let count = usize::from(first & 0x7f);
    if count == 0 {
        return Ok((None, rest));
    }
    if count > 4 {
        return Err(BerError::BadLength);
    }
    let (digits, rest) = rest.split_at_checked(count).ok_or(BerError::Truncated)?;
    let length = digits
        .iter()
        .fold(0_u64, |acc, byte| (acc << 8) | u64::from(*byte));
    let length = usize::try_from(length).map_err(|_| BerError::BadLength)?;
    Ok((Some(length), rest))
}
