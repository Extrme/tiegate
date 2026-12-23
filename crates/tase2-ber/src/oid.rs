use std::fmt;
use std::str::FromStr;

use crate::{BerError, Result};

/// The most arcs an object identifier may have.
const MAX_ARCS: usize = 32;

/// An object identifier such as `1.0.9506.2.3`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Oid(Vec<u32>);

impl Oid {
    pub fn new(arcs: &[u32]) -> Result<Self> {
        let valid = match arcs {
            [first, second, ..] => {
                *first <= 2 && (*first == 2 || *second < 40) && second.checked_add(80).is_some()
            }
            _ => false,
        };
        if !valid || arcs.len() > MAX_ARCS {
            return Err(BerError::InvalidValue("object identifier"));
        }
        Ok(Self(arcs.to_vec()))
    }

    pub fn arcs(&self) -> &[u32] {
        &self.0
    }

    pub(crate) fn decode(content: &[u8]) -> Result<Self> {
        let invalid = BerError::InvalidValue("object identifier");
        let mut arcs = Vec::new();
        let mut value: u32 = 0;
        let mut open = false;
        for byte in content {
            if value > u32::MAX >> 7 {
                return Err(BerError::OutOfRange("object identifier arc"));
            }
            value = (value << 7) | u32::from(byte & 0x7f);
            open = byte & 0x80 != 0;
            if open {
                continue;
            }
            if arcs.len() >= MAX_ARCS {
                return Err(invalid);
            }
            if arcs.is_empty() {
                let first = (value / 40).min(2);
                arcs.push(first);
                arcs.push(value.saturating_sub(first.saturating_mul(40)));
            } else {
                arcs.push(value);
            }
            value = 0;
        }
        if open || arcs.is_empty() {
            return Err(invalid);
        }
        Ok(Self(arcs))
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let mut arcs = self.0.iter().copied();
        let first = arcs.next().unwrap_or(0);
        let second = arcs.next().unwrap_or(0);
        push_base128(&mut out, first.saturating_mul(40).saturating_add(second));
        for arc in arcs {
            push_base128(&mut out, arc);
        }
        out
    }
}

fn push_base128(out: &mut Vec<u8>, value: u32) {
    let mut shift = 28;
    while shift > 0 && value >> shift == 0 {
        shift = u32::saturating_sub(shift, 7);
    }
    loop {
        let digit = ((value >> shift) & 0x7f) as u8;
        if shift == 0 {
            out.push(digit);
            return;
        }
        out.push(digit | 0x80);
        shift = shift.saturating_sub(7);
    }
}

impl FromStr for Oid {
    type Err = BerError;

    fn from_str(text: &str) -> Result<Self> {
        let arcs = text
            .split('.')
            .map(|part| part.parse::<u32>())
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|_| BerError::InvalidValue("object identifier"))?;
        Oid::new(&arcs)
    }
}

impl fmt::Display for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, arc) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_str(".")?;
            }
            write!(f, "{arc}")?;
        }
        Ok(())
    }
}
