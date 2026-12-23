//! Encoding of the transport protocol data units of class 0 (ITU-T X.224).
//!
//! Every unit starts with a length indicator (the number of header bytes that
//! follow it) and a code.

use crate::{Layer, OsiError};

const CONNECT_REQUEST: u8 = 0xe0;
const CONNECT_CONFIRM: u8 = 0xd0;
const DISCONNECT_REQUEST: u8 = 0x80;
const DATA: u8 = 0xf0;
const ERROR: u8 = 0x70;
const END_OF_TSDU: u8 = 0x80;

const PARAM_TPDU_SIZE: u8 = 0xc0;
const PARAM_CALLING_TSAP: u8 = 0xc1;
const PARAM_CALLED_TSAP: u8 = 0xc2;
const PARAM_ALTERNATIVE_CLASSES: u8 = 0xc7;

/// Bytes a data unit needs in front of its data.
pub(crate) const DATA_HEADER_LEN: usize = 3;
/// TPDU sizes are powers of two. X.224 allows class 0 up to 2048; stacks that
/// run over RFC 1006 commonly propose more, so we go up to 8192. A partner
/// profile can lower it.
pub(crate) const MIN_TPDU_SIZE: usize = 128;
pub(crate) const MAX_TPDU_SIZE: usize = 8192;
/// Longest TSAP identifier we accept or send.
pub(crate) const MAX_TSAP_LEN: usize = 32;
/// There are only five classes.
const MAX_ALTERNATIVE_CLASSES: usize = 5;

/// The largest size we can negotiate that does not exceed `size`.
pub(crate) fn usable_size(size: usize) -> usize {
    1 << size.clamp(MIN_TPDU_SIZE, MAX_TPDU_SIZE).ilog2()
}

/// Connection request or confirm.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConnectTpdu {
    pub destination_ref: u16,
    pub source_ref: u16,
    pub class_option: u8,
    /// Proposed or selected size of a TPDU in bytes.
    pub tpdu_size: Option<usize>,
    pub calling_tsap: Option<Vec<u8>>,
    pub called_tsap: Option<Vec<u8>>,
    /// Further classes the caller would accept, encoded like `class_option`.
    pub alternative_classes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tpdu<'a> {
    ConnectRequest(ConnectTpdu),
    ConnectConfirm(ConnectTpdu),
    /// `destination_ref` is the reference the peer chose for the connection.
    DisconnectRequest {
        destination_ref: u16,
        reason: u8,
    },
    Data {
        last: bool,
        data: &'a [u8],
    },
    Error {
        cause: u8,
    },
}

fn invalid(detail: &str) -> OsiError {
    OsiError::protocol(Layer::Cotp, detail)
}

impl<'a> Tpdu<'a> {
    pub fn decode(packet: &'a [u8]) -> Result<Self, OsiError> {
        let (&length, rest) = packet.split_first().ok_or_else(|| invalid("empty TPDU"))?;
        let (header, data) = rest
            .split_at_checked(usize::from(length))
            .ok_or_else(|| invalid("length indicator is longer than the TPDU"))?;
        let (&code, header) = header
            .split_first()
            .ok_or_else(|| invalid("TPDU without a code"))?;
        match code & 0xf0 {
            CONNECT_REQUEST => ConnectTpdu::decode(header).map(Tpdu::ConnectRequest),
            CONNECT_CONFIRM => ConnectTpdu::decode(header).map(Tpdu::ConnectConfirm),
            DISCONNECT_REQUEST => match header {
                [d0, d1, _, _, reason, ..] => Ok(Tpdu::DisconnectRequest {
                    destination_ref: u16::from_be_bytes([*d0, *d1]),
                    reason: *reason,
                }),
                _ => Err(invalid("short disconnect request")),
            },
            DATA if code == DATA => match header {
                [sequence] => Ok(Tpdu::Data {
                    last: sequence & END_OF_TSDU != 0,
                    data,
                }),
                _ => Err(invalid("data TPDU header of class 0 has three bytes")),
            },
            ERROR if code == ERROR => match header {
                [_, _, cause, ..] => Ok(Tpdu::Error { cause: *cause }),
                _ => Err(invalid("short error TPDU")),
            },
            _ => Err(invalid("TPDU code is not part of class 0")),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        match self {
            Tpdu::ConnectRequest(connect) => connect.encode(CONNECT_REQUEST),
            Tpdu::ConnectConfirm(connect) => connect.encode(CONNECT_CONFIRM),
            Tpdu::DisconnectRequest {
                destination_ref,
                reason,
            } => {
                let [high, low] = destination_ref.to_be_bytes();
                // The source reference of a refusal is zero.
                vec![6, DISCONNECT_REQUEST, high, low, 0, 0, *reason]
            }
            Tpdu::Data { last, data } => {
                let mut out = Vec::with_capacity(data.len().saturating_add(DATA_HEADER_LEN));
                out.extend_from_slice(&[2, DATA, if *last { END_OF_TSDU } else { 0 }]);
                out.extend_from_slice(data);
                out
            }
            Tpdu::Error { cause } => vec![4, ERROR, 0, 0, *cause],
        }
    }
}

impl ConnectTpdu {
    fn decode(header: &[u8]) -> Result<Self, OsiError> {
        let [d0, d1, s0, s1, class_option, parameters @ ..] = header else {
            return Err(invalid("short connect TPDU"));
        };
        let mut connect = ConnectTpdu {
            destination_ref: u16::from_be_bytes([*d0, *d1]),
            source_ref: u16::from_be_bytes([*s0, *s1]),
            class_option: *class_option,
            ..ConnectTpdu::default()
        };
        let mut rest = parameters;
        while let [code, length, tail @ ..] = rest {
            let (value, after) = tail
                .split_at_checked(usize::from(*length))
                .ok_or_else(|| invalid("parameter is longer than the header"))?;
            rest = after;
            match *code {
                PARAM_TPDU_SIZE => {
                    let [exponent @ 7..=13] = value else {
                        return Err(invalid("TPDU size parameter out of range"));
                    };
                    connect.tpdu_size = Some(1_usize << *exponent);
                }
                PARAM_CALLING_TSAP => connect.calling_tsap = Some(tsap(value)?),
                PARAM_CALLED_TSAP => connect.called_tsap = Some(tsap(value)?),
                PARAM_ALTERNATIVE_CLASSES => {
                    if value.len() > MAX_ALTERNATIVE_CLASSES {
                        return Err(invalid("too many alternative classes"));
                    }
                    connect.alternative_classes = value.to_vec();
                }
                // Other options do not matter for class 0.
                _ => {}
            }
        }
        if !rest.is_empty() {
            return Err(invalid("incomplete parameter"));
        }
        Ok(connect)
    }

    fn encode(&self, code: u8) -> Vec<u8> {
        let mut header = vec![code];
        header.extend_from_slice(&self.destination_ref.to_be_bytes());
        header.extend_from_slice(&self.source_ref.to_be_bytes());
        header.push(self.class_option);
        if let Some(size) = self.tpdu_size {
            let size = size.clamp(MIN_TPDU_SIZE, MAX_TPDU_SIZE);
            header.extend_from_slice(&[PARAM_TPDU_SIZE, 1, size.ilog2() as u8]);
        }
        for (code, value) in [
            (PARAM_CALLING_TSAP, &self.calling_tsap),
            (PARAM_CALLED_TSAP, &self.called_tsap),
        ] {
            if let Some(value) = value {
                let value = value.get(..MAX_TSAP_LEN).unwrap_or(value);
                header.extend_from_slice(&[code, value.len() as u8]);
                header.extend_from_slice(value);
            }
        }
        if !self.alternative_classes.is_empty() {
            let classes = self
                .alternative_classes
                .get(..MAX_ALTERNATIVE_CLASSES)
                .unwrap_or(&self.alternative_classes);
            header.extend_from_slice(&[PARAM_ALTERNATIVE_CLASSES, classes.len() as u8]);
            header.extend_from_slice(classes);
        }
        // At most 6 + 3 + 2 * 34 + 7 bytes, so it fits the length indicator.
        let mut out = vec![header.len() as u8];
        out.append(&mut header);
        out
    }
}

fn tsap(value: &[u8]) -> Result<Vec<u8>, OsiError> {
    if value.len() > MAX_TSAP_LEN {
        return Err(invalid("TSAP identifier is too long"));
    }
    Ok(value.to_vec())
}
