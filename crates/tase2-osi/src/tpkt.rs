//! TPKT framing (RFC 1006): a four byte header in front of every packet.
//!
//! ```text
//! version (3) | reserved | length, 16 bit, header included
//! ```

use bytes::{Buf, BufMut, Bytes, BytesMut};
use tokio_util::codec::{Decoder, Encoder};

const VERSION: u8 = 3;
const HEADER_LEN: usize = 4;

/// The largest frame the 16 bit length field can describe.
pub const MAX_FRAME_LEN: usize = u16::MAX as usize;

#[derive(Debug, thiserror::Error)]
pub enum TpktError {
    #[error("TPKT version {0}, expected 3 (is the peer speaking ISO on TCP on this port?)")]
    Version(u8),
    #[error("TPKT length {0} is smaller than its own header")]
    TooShort(usize),
    #[error("TPKT frame of {length} bytes exceeds the limit of {limit}")]
    TooLong { length: usize, limit: usize },
    #[error("connection closed inside a TPKT frame")]
    Truncated,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Splits a byte stream into TPKT payloads and frames outgoing payloads.
#[derive(Debug, Clone, Copy)]
pub struct TpktCodec {
    max_frame: usize,
}

impl TpktCodec {
    /// A codec that refuses frames longer than `max_frame`, header included.
    pub fn new(max_frame: usize) -> Self {
        Self {
            max_frame: max_frame.clamp(HEADER_LEN, MAX_FRAME_LEN),
        }
    }
}

impl Default for TpktCodec {
    fn default() -> Self {
        Self::new(MAX_FRAME_LEN)
    }
}

impl Decoder for TpktCodec {
    type Item = Bytes;
    type Error = TpktError;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Bytes>, TpktError> {
        let Some(&[version, _reserved, high, low]) = src.first_chunk::<HEADER_LEN>() else {
            return Ok(None);
        };
        if version != VERSION {
            return Err(TpktError::Version(version));
        }
        let length = usize::from(u16::from_be_bytes([high, low]));
        if length < HEADER_LEN {
            return Err(TpktError::TooShort(length));
        }
        if length > self.max_frame {
            return Err(TpktError::TooLong {
                length,
                limit: self.max_frame,
            });
        }
        if src.len() < length {
            // `BytesMut::reserve` may round up to far more than asked for, so
            // the buffer for the announced frame is allocated here, exactly.
            if src.capacity() < length {
                let mut exact = BytesMut::with_capacity(length);
                exact.extend_from_slice(src);
                *src = exact;
            }
            return Ok(None);
        }
        let mut frame = src.split_to(length);
        frame.advance(HEADER_LEN);
        Ok(Some(frame.freeze()))
    }

    fn decode_eof(&mut self, src: &mut BytesMut) -> Result<Option<Bytes>, TpktError> {
        match self.decode(src)? {
            Some(frame) => Ok(Some(frame)),
            None if src.is_empty() => Ok(None),
            None => Err(TpktError::Truncated),
        }
    }
}

impl<'a> Encoder<&'a [u8]> for TpktCodec {
    type Error = TpktError;

    fn encode(&mut self, payload: &'a [u8], dst: &mut BytesMut) -> Result<(), TpktError> {
        let length = payload.len().saturating_add(HEADER_LEN);
        let wire = u16::try_from(length)
            .ok()
            .filter(|_| length <= self.max_frame)
            .ok_or(TpktError::TooLong {
                length,
                limit: self.max_frame,
            })?;
        dst.reserve(length);
        dst.put_u8(VERSION);
        dst.put_u8(0);
        dst.put_u16(wire);
        dst.put_slice(payload);
        Ok(())
    }
}
