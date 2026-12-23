//! The Session layer: the kernel and duplex units of protocol version 2
//! (ITU-T X.225).
//!
//! A session PDU is an identifier, a length indicator and parameters. Each
//! parameter is again code, length, value.

use crate::{Layer, OsiError};

const SI_GIVE_TOKENS_OR_DATA: u8 = 0x01;
const SI_FINISH: u8 = 0x09;
const SI_DISCONNECT: u8 = 0x0a;
const SI_REFUSE: u8 = 0x0c;
const SI_CONNECT: u8 = 0x0d;
const SI_ACCEPT: u8 = 0x0e;
const SI_ABORT: u8 = 0x19;
const SI_ABORT_ACCEPT: u8 = 0x1a;

const PGI_CONNECT_ACCEPT_ITEM: u8 = 5;
const PI_TRANSPORT_DISCONNECT: u8 = 17;
const PI_PROTOCOL_OPTIONS: u8 = 19;
const PI_USER_REQUIREMENTS: u8 = 20;
const PI_VERSION: u8 = 22;
const PI_REASON: u8 = 50;
const PI_CALLING_SELECTOR: u8 = 51;
const PI_CALLED_SELECTOR: u8 = 52;
const PGI_USER_DATA: u8 = 193;
const PGI_EXTENDED_USER_DATA: u8 = 194;

const VERSION_2: u8 = 2;
const DUPLEX: [u8; 2] = [0, 2];
/// Longest user data a connect carries in the plain user data parameter.
const SHORT_USER_DATA: usize = 512;
/// Longest session selector.
const MAX_SELECTOR: usize = 16;
/// A length indicator has at most two bytes.
const MAX_LENGTH: usize = 0xffff;

/// What every data message starts with: give tokens, then data transfer.
const DATA_PREFIX: [u8; 4] = [SI_GIVE_TOKENS_OR_DATA, 0, SI_GIVE_TOKENS_OR_DATA, 0];

/// Connect and accept carry the same parameters.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionConnect {
    pub calling_selector: Option<Vec<u8>>,
    /// In an accept this is the responding selector.
    pub called_selector: Option<Vec<u8>>,
    pub user_data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Spdu {
    Connect(SessionConnect),
    Accept(SessionConnect),
    Refuse {
        /// See [`refusal_reason`].
        reason: u8,
        user_data: Vec<u8>,
    },
    Data(Vec<u8>),
    Finish {
        user_data: Vec<u8>,
    },
    Disconnect {
        user_data: Vec<u8>,
    },
    Abort {
        /// Why the transport connection is given up, see [`abort_reason`].
        flags: u8,
        user_data: Vec<u8>,
    },
    AbortAccept,
}

/// Abort flags: the transport connection is released because the user aborts.
pub const ABORT_BY_USER: u8 = 0x03;
/// Abort flags: the transport connection is released after a protocol error.
pub const ABORT_PROTOCOL_ERROR: u8 = 0x05;

/// What the reason code of a refusal means.
pub fn refusal_reason(code: u8) -> &'static str {
    match code {
        0 => "rejected by the called user, no reason given",
        1 => "called user is congested",
        2 => "rejected by the called user, see the layer above",
        129 => "session selector unknown",
        130 => "no user attached to the session selector",
        131 => "congestion at connect",
        132 => "protocol version not supported",
        133 => "rejected by the session provider, no reason given",
        134 => "implementation restriction",
        _ => "unknown reason",
    }
}

/// What the flags of an abort mean.
pub fn abort_reason(flags: u8) -> &'static str {
    if flags & 0x02 != 0 {
        "aborted by the user"
    } else if flags & 0x04 != 0 {
        "protocol error"
    } else {
        "no reason given"
    }
}

fn invalid(detail: &str) -> OsiError {
    OsiError::protocol(Layer::Session, detail)
}

fn push_parameter(out: &mut Vec<u8>, code: u8, value: &[u8]) -> Result<(), OsiError> {
    out.push(code);
    push_value(out, value)
}

/// Appends a length indicator and the value.
fn push_value(out: &mut Vec<u8>, value: &[u8]) -> Result<(), OsiError> {
    match u8::try_from(value.len()) {
        Ok(short) if short < 255 => out.push(short),
        _ => {
            let long = u16::try_from(value.len()).map_err(|_| OsiError::TooLarge {
                layer: Layer::Session,
                limit: MAX_LENGTH,
            })?;
            out.push(255);
            out.extend_from_slice(&long.to_be_bytes());
        }
    }
    out.extend_from_slice(value);
    Ok(())
}

fn push_user_data(out: &mut Vec<u8>, code: u8, user_data: &[u8]) -> Result<(), OsiError> {
    if user_data.is_empty() {
        return Ok(());
    }
    push_parameter(out, code, user_data)
}

impl Spdu {
    /// Fails only if the user data is too long for a length indicator. Data
    /// messages have none, so they can be of any size.
    pub fn encode(&self) -> Result<Vec<u8>, OsiError> {
        let mut parameters = Vec::new();
        let p = &mut parameters;
        let identifier = match self {
            Spdu::Data(user_data) => {
                let mut out = DATA_PREFIX.to_vec();
                out.extend_from_slice(user_data);
                return Ok(out);
            }
            Spdu::Connect(connect) | Spdu::Accept(connect) => {
                let item = [PI_PROTOCOL_OPTIONS, 1, 0, PI_VERSION, 1, VERSION_2];
                push_parameter(p, PGI_CONNECT_ACCEPT_ITEM, &item)?;
                push_parameter(p, PI_USER_REQUIREMENTS, &DUPLEX)?;
                if let Some(selector) = &connect.calling_selector {
                    push_parameter(p, PI_CALLING_SELECTOR, selector)?;
                }
                if let Some(selector) = &connect.called_selector {
                    push_parameter(p, PI_CALLED_SELECTOR, selector)?;
                }
                let is_connect = matches!(self, Spdu::Connect(_));
                // Only a connect has a parameter for longer user data.
                let code = if is_connect && connect.user_data.len() > SHORT_USER_DATA {
                    PGI_EXTENDED_USER_DATA
                } else {
                    PGI_USER_DATA
                };
                push_user_data(p, code, &connect.user_data)?;
                if is_connect { SI_CONNECT } else { SI_ACCEPT }
            }
            Spdu::Refuse { reason, user_data } => {
                push_parameter(p, PI_TRANSPORT_DISCONNECT, &[1])?;
                push_parameter(p, PI_USER_REQUIREMENTS, &DUPLEX)?;
                push_parameter(p, PI_VERSION, &[VERSION_2])?;
                let mut value = vec![*reason];
                value.extend_from_slice(user_data);
                push_parameter(p, PI_REASON, &value)?;
                SI_REFUSE
            }
            Spdu::Finish { user_data } => {
                push_parameter(p, PI_TRANSPORT_DISCONNECT, &[1])?;
                push_user_data(p, PGI_USER_DATA, user_data)?;
                SI_FINISH
            }
            Spdu::Disconnect { user_data } => {
                push_user_data(p, PGI_USER_DATA, user_data)?;
                SI_DISCONNECT
            }
            Spdu::Abort { flags, user_data } => {
                push_parameter(p, PI_TRANSPORT_DISCONNECT, &[*flags])?;
                push_user_data(p, PGI_USER_DATA, user_data)?;
                SI_ABORT
            }
            Spdu::AbortAccept => SI_ABORT_ACCEPT,
        };
        let mut out = vec![identifier];
        push_value(&mut out, &parameters)?;
        Ok(out)
    }

    pub fn decode(message: &[u8]) -> Result<Self, OsiError> {
        if let Some(user_data) = message.strip_prefix(&DATA_PREFIX) {
            return Ok(Spdu::Data(user_data.to_vec()));
        }
        let (&identifier, rest) = message.split_first().ok_or_else(|| invalid("empty SPDU"))?;
        let (parameters, rest) = take_value(rest)?;
        if !rest.is_empty() {
            return Err(invalid("data after the SPDU"));
        }
        let fields = Fields::parse(parameters)?;
        match identifier {
            SI_CONNECT | SI_ACCEPT => {
                if fields.version.is_some_and(|bits| bits & VERSION_2 == 0) {
                    return Err(invalid("peer does not offer protocol version 2"));
                }
                let connect = SessionConnect {
                    calling_selector: fields.calling_selector,
                    called_selector: fields.called_selector,
                    user_data: fields.user_data,
                };
                Ok(if identifier == SI_CONNECT {
                    Spdu::Connect(connect)
                } else {
                    Spdu::Accept(connect)
                })
            }
            SI_REFUSE => {
                let mut value = fields.reason.into_iter();
                Ok(Spdu::Refuse {
                    reason: value.next().unwrap_or(0),
                    user_data: value.collect(),
                })
            }
            SI_FINISH => Ok(Spdu::Finish {
                user_data: fields.user_data,
            }),
            SI_DISCONNECT => Ok(Spdu::Disconnect {
                user_data: fields.user_data,
            }),
            SI_ABORT => Ok(Spdu::Abort {
                flags: fields.transport_disconnect.unwrap_or(0),
                user_data: fields.user_data,
            }),
            SI_ABORT_ACCEPT => Ok(Spdu::AbortAccept),
            _ => Err(invalid("SPDU type outside the kernel and duplex units")),
        }
    }
}

/// Splits off a length indicator and the value it announces.
fn take_value(input: &[u8]) -> Result<(&[u8], &[u8]), OsiError> {
    let (length, rest) = match input {
        [255, high, low, rest @ ..] => (usize::from(u16::from_be_bytes([*high, *low])), rest),
        [255, ..] | [] => return Err(invalid("incomplete length indicator")),
        [length, rest @ ..] => (usize::from(*length), rest),
    };
    rest.split_at_checked(length)
        .ok_or_else(|| invalid("length indicator is longer than the data"))
}

#[derive(Default)]
struct Fields {
    version: Option<u8>,
    transport_disconnect: Option<u8>,
    calling_selector: Option<Vec<u8>>,
    called_selector: Option<Vec<u8>>,
    reason: Vec<u8>,
    user_data: Vec<u8>,
}

impl Fields {
    fn parse(mut parameters: &[u8]) -> Result<Self, OsiError> {
        let mut fields = Fields::default();
        while let Some((&code, rest)) = parameters.split_first() {
            let (value, rest) = take_value(rest)?;
            parameters = rest;
            match code {
                // The only group we read. It holds simple parameters, so
                // there is no further nesting.
                PGI_CONNECT_ACCEPT_ITEM => {
                    let mut items = value;
                    while let Some((&code, rest)) = items.split_first() {
                        let (value, rest) = take_value(rest)?;
                        items = rest;
                        if code == PI_VERSION {
                            fields.version = value.first().copied();
                        }
                    }
                }
                PI_VERSION => fields.version = value.first().copied(),
                PI_TRANSPORT_DISCONNECT => fields.transport_disconnect = value.first().copied(),
                PI_CALLING_SELECTOR => fields.calling_selector = Some(selector(value)?),
                PI_CALLED_SELECTOR => fields.called_selector = Some(selector(value)?),
                PI_REASON => fields.reason = value.to_vec(),
                PGI_USER_DATA | PGI_EXTENDED_USER_DATA => fields.user_data = value.to_vec(),
                _ => {}
            }
        }
        Ok(fields)
    }
}

fn selector(value: &[u8]) -> Result<Vec<u8>, OsiError> {
    if value.len() > MAX_SELECTOR {
        return Err(invalid("session selector is too long"));
    }
    Ok(value.to_vec())
}
