use std::borrow::Cow;
use std::fmt;

use crate::{BerError, Result};

/// A BER bit string.
///
/// Bit 0 is the **most significant** bit of the first byte.
#[derive(Clone, PartialEq, Eq)]
pub struct BitString<'a> {
    unused: u8,
    bytes: Cow<'a, [u8]>,
}

impl<'a> BitString<'a> {
    /// Wraps the bytes of a received bit string.
    ///
    /// BER lets the sender put anything into the unused bits of the last byte.
    /// They are cleared here, so that equal strings compare equal.
    pub fn borrowed(unused: u8, bytes: &'a [u8]) -> Result<Self> {
        if unused > 7 || (bytes.is_empty() && unused != 0) {
            return Err(BerError::InvalidValue("bit string"));
        }
        let padding = !(0xff_u8 << unused);
        let mut bytes = Cow::Borrowed(bytes);
        if bytes.last().is_some_and(|last| last & padding != 0)
            && let Some(last) = bytes.to_mut().last_mut()
        {
            *last &= !padding;
        }
        Ok(Self { unused, bytes })
    }

    /// A string of `len` cleared bits.
    pub fn zeros(len: usize) -> BitString<'static> {
        let bytes = len.div_ceil(8);
        let unused = bytes.saturating_mul(8).saturating_sub(len) as u8;
        BitString {
            unused,
            bytes: Cow::Owned(vec![0; bytes]),
        }
    }

    /// Exactly the eight bits of `byte`, bit 0 being its most significant bit.
    pub fn from_byte(byte: u8) -> BitString<'static> {
        BitString {
            unused: 0,
            bytes: Cow::Owned(vec![byte]),
        }
    }

    /// The number of bits.
    pub fn len(&self) -> usize {
        self.bytes
            .len()
            .saturating_mul(8)
            .saturating_sub(usize::from(self.unused))
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The value of bit `index`. Bits past the end read as `false`.
    pub fn get(&self, index: usize) -> bool {
        index < self.len()
            && self
                .bytes
                .get(index / 8)
                .is_some_and(|byte| byte & (0x80 >> (index % 8)) != 0)
    }

    /// Sets bit `index`. Positions past the end are ignored.
    pub fn set(&mut self, index: usize, value: bool) {
        if index >= self.len() {
            return;
        }
        let mask = 0x80_u8 >> (index % 8);
        if let Some(byte) = self.bytes.to_mut().get_mut(index / 8) {
            if value {
                *byte |= mask;
            } else {
                *byte &= !mask;
            }
        }
    }

    /// The first byte, or 0 for an empty string.
    pub fn first_byte(&self) -> u8 {
        self.bytes.first().copied().unwrap_or(0)
    }

    pub fn unused_bits(&self) -> u8 {
        self.unused
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn into_owned(self) -> BitString<'static> {
        BitString {
            unused: self.unused,
            bytes: Cow::Owned(self.bytes.into_owned()),
        }
    }
}

impl fmt::Debug for BitString<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BitString(")?;
        for index in 0..self.len() {
            f.write_str(if self.get(index) { "1" } else { "0" })?;
        }
        f.write_str(")")
    }
}
