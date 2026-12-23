use crate::{BitString, Class, Oid, Tag};

/// Builds a BER encoding with definite lengths.
#[derive(Debug, Default, Clone)]
pub struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Appends bytes that are already encoded.
    pub fn raw(&mut self, encoded: &[u8]) {
        self.buf.extend_from_slice(encoded);
    }

    /// A value whose content is given as bytes.
    pub fn primitive(&mut self, tag: Tag, content: &[u8]) {
        self.identifier(tag);
        push_length(&mut self.buf, content.len());
        self.buf.extend_from_slice(content);
    }

    /// A constructed value whose content `content` writes.
    pub fn constructed(&mut self, tag: Tag, content: impl FnOnce(&mut Writer)) {
        self.identifier(tag.constructed());
        let start = self.buf.len();
        content(self);
        let mut length = Vec::with_capacity(5);
        push_length(&mut length, self.buf.len().saturating_sub(start));
        self.buf.splice(start..start, length);
    }

    pub fn boolean(&mut self, tag: Tag, value: bool) {
        self.primitive(tag, &[if value { 0xff } else { 0 }]);
    }

    pub fn null(&mut self, tag: Tag) {
        self.primitive(tag, &[]);
    }

    pub fn integer(&mut self, tag: Tag, value: i64) {
        self.signed(tag, i128::from(value));
    }

    pub fn unsigned(&mut self, tag: Tag, value: u64) {
        self.signed(tag, i128::from(value));
    }

    pub fn bit_string(&mut self, tag: Tag, bits: &BitString<'_>) {
        self.identifier(tag);
        push_length(&mut self.buf, bits.bytes().len().saturating_add(1));
        self.buf.push(bits.unused_bits());
        self.buf.extend_from_slice(bits.bytes());
    }

    pub fn oid(&mut self, tag: Tag, oid: &Oid) {
        self.primitive(tag, &oid.encode());
    }

    pub fn string(&mut self, tag: Tag, value: &str) {
        self.primitive(tag, value.as_bytes());
    }

    /// Two's complement with as few bytes as possible.
    fn signed(&mut self, tag: Tag, value: i128) {
        let bytes = value.to_be_bytes();
        let mut content: &[u8] = &bytes;
        while let [first, second, ..] = content {
            let redundant =
                (*first == 0x00 && second & 0x80 == 0) || (*first == 0xff && second & 0x80 != 0);
            if !redundant {
                break;
            }
            content = content.get(1..).unwrap_or_default();
        }
        self.primitive(tag, content);
    }

    fn identifier(&mut self, tag: Tag) {
        let class = match tag.class {
            Class::Universal => 0x00,
            Class::Application => 0x40,
            Class::Context => 0x80,
            Class::Private => 0xc0,
        };
        let form = if tag.constructed { 0x20 } else { 0 };
        if tag.number < 0x1f {
            self.buf.push(class | form | tag.number as u8);
            return;
        }
        self.buf.push(class | form | 0x1f);
        let mut shift: u32 = 28;
        while shift > 0 && tag.number >> shift == 0 {
            shift = shift.saturating_sub(7);
        }
        while shift > 0 {
            self.buf.push(((tag.number >> shift) & 0x7f) as u8 | 0x80);
            shift = shift.saturating_sub(7);
        }
        self.buf.push((tag.number & 0x7f) as u8);
    }
}

fn push_length(out: &mut Vec<u8>, length: usize) {
    if length < 0x80 {
        out.push(length as u8);
        return;
    }
    let bytes = length.to_be_bytes();
    let skip = bytes.iter().take_while(|byte| **byte == 0).count();
    let digits = bytes.get(skip..).unwrap_or_default();
    out.push(0x80 | digits.len() as u8);
    out.extend_from_slice(digits);
}
