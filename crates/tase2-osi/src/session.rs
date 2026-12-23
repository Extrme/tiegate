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
const PI_ENCLOSURE: u8 = 25;
const PI_PROTOCOL_OPTIONS: u8 = 19;
const PI_USER_REQUIREMENTS: u8 = 20;
const PI_VERSION: u8 = 22;
const PI_REASON: u8 = 50;
const PI_CALLING_SELECTOR: u8 = 51;
const PI_CALLED_SELECTOR: u8 = 52;
const PI_DATA_OVERFLOW: u8 = 60;
const PGI_USER_DATA: u8 = 193;
const PGI_EXTENDED_USER_DATA: u8 = 194;

/// The bit for version 2 in the version number parameter.
const VERSION_2: u8 = 0x02;
/// A peer that does not name a version means version 1.
const VERSION_1: u8 = 0x01;
/// The bit for duplex among the functional units.
const DUPLEX: u16 = 0x0002;
/// Enclosure item: this is the last part of the message.
const ENCLOSURE_END: u8 = 0x02;
/// Refusal reason "protocol version not supported".
const REFUSE_VERSION: u8 = 132;
/// Refusal reason "implementation restriction".
const REFUSE_RESTRICTION: u8 = 134;
/// Longest user data of a connect; longer needs segments we do not support.
const MAX_CONNECT_USER_DATA: usize = 10_240;
/// Longest user data a connect carries in the plain user data parameter.
const SHORT_USER_DATA: usize = 512;
/// Longest session selector.
const MAX_SELECTOR: usize = 16;
/// A length indicator has at most two bytes.
const MAX_LENGTH: usize = 0xffff;

/// What every data message starts with: give tokens, then data transfer.
const DATA_PREFIX: [u8; 4] = [SI_GIVE_TOKENS_OR_DATA, 0, SI_GIVE_TOKENS_OR_DATA, 0];

/// Connect and accept carry the same parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionConnect {
    pub calling_selector: Option<Vec<u8>>,
    /// In an accept this is the responding selector.
    pub called_selector: Option<Vec<u8>>,
    pub user_data: Vec<u8>,
    /// Protocol versions offered or selected, one bit each.
    pub versions: u8,
    /// Functional units offered or selected, one bit each.
    pub requirements: u16,
}

/// Version 2 and duplex, which is all we speak.
impl Default for SessionConnect {
    fn default() -> Self {
        Self {
            calling_selector: None,
            called_selector: None,
            user_data: Vec::new(),
            versions: VERSION_2,
            requirements: DUPLEX,
        }
    }
}

impl SessionConnect {
    /// The reason to refuse this connect or accept with, if we cannot work
    /// with what it offers or selects.
    pub fn unsupported(&self) -> Option<u8> {
        if self.versions & VERSION_2 == 0 {
            Some(REFUSE_VERSION)
        } else if self.requirements & DUPLEX == 0 {
            Some(REFUSE_RESTRICTION)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Spdu {
    Connect(SessionConnect),
    Accept(SessionConnect),
    Refuse {
        /// See [`refusal_reason`]. A peer may refuse without giving one.
        reason: Option<u8>,
        /// Only sent together with a reason.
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
pub fn refusal_reason(code: Option<u8>) -> &'static str {
    let Some(code) = code else {
        return "refused without a reason";
    };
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
    } else if flags & 0x10 != 0 {
        "implementation restriction"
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
    /// Fails if a selector or the user data is too long for the PDU. Data
    /// messages have neither, so they can be of any size.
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
                let item = [PI_PROTOCOL_OPTIONS, 1, 0, PI_VERSION, 1, connect.versions];
                push_parameter(p, PGI_CONNECT_ACCEPT_ITEM, &item)?;
                push_parameter(p, PI_USER_REQUIREMENTS, &connect.requirements.to_be_bytes())?;
                for (code, value) in [
                    (PI_CALLING_SELECTOR, &connect.calling_selector),
                    (PI_CALLED_SELECTOR, &connect.called_selector),
                ] {
                    if let Some(value) = value {
                        push_parameter(p, code, selector(value)?)?;
                    }
                }
                let is_connect = matches!(self, Spdu::Connect(_));
                // Only a connect has a parameter for longer user data.
                let code = if is_connect && connect.user_data.len() > SHORT_USER_DATA {
                    PGI_EXTENDED_USER_DATA
                } else {
                    PGI_USER_DATA
                };
                if is_connect && connect.user_data.len() > MAX_CONNECT_USER_DATA {
                    return Err(OsiError::TooLarge {
                        layer: Layer::Session,
                        limit: MAX_CONNECT_USER_DATA,
                    });
                }
                push_user_data(p, code, &connect.user_data)?;
                if is_connect { SI_CONNECT } else { SI_ACCEPT }
            }
            Spdu::Refuse { reason, user_data } => {
                push_parameter(p, PI_TRANSPORT_DISCONNECT, &[1])?;
                // The functional units only belong to a refusal by the user
                // that carries data.
                if *reason == Some(2) {
                    push_parameter(p, PI_USER_REQUIREMENTS, &DUPLEX.to_be_bytes())?;
                }
                push_parameter(p, PI_VERSION, &[VERSION_2])?;
                if let Some(reason) = reason {
                    let mut value = vec![*reason];
                    value.extend_from_slice(user_data);
                    push_parameter(p, PI_REASON, &value)?;
                }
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
        if fields.segmented {
            return Err(invalid("segmented SPDUs are not supported"));
        }
        match identifier {
            SI_CONNECT | SI_ACCEPT => {
                let connect = SessionConnect {
                    calling_selector: fields.calling_selector,
                    called_selector: fields.called_selector,
                    user_data: fields.user_data,
                    versions: fields.version.unwrap_or(VERSION_1),
                    // Strictly, no parameter means half duplex. Some stacks
                    // leave it out and work duplex, so we allow that.
                    requirements: fields.requirements.unwrap_or(DUPLEX),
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
                    reason: value.next(),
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
    requirements: Option<u16>,
    /// Only a part of the message is in this SPDU.
    segmented: bool,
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
                PI_USER_REQUIREMENTS => {
                    let &[high, low] = value else {
                        return Err(invalid("user requirements have two bytes"));
                    };
                    fields.requirements = Some(u16::from_be_bytes([high, low]));
                }
                PI_ENCLOSURE => {
                    fields.segmented |= value.first().is_some_and(|item| item & ENCLOSURE_END == 0);
                }
                PI_DATA_OVERFLOW => fields.segmented = true,
                PI_CALLING_SELECTOR => fields.calling_selector = Some(selector(value)?.to_vec()),
                PI_CALLED_SELECTOR => fields.called_selector = Some(selector(value)?.to_vec()),
                PI_REASON => fields.reason = value.to_vec(),
                PGI_USER_DATA | PGI_EXTENDED_USER_DATA => fields.user_data = value.to_vec(),
                _ => {}
            }
        }
        Ok(fields)
    }
}

fn selector(value: &[u8]) -> Result<&[u8], OsiError> {
    if value.len() > MAX_SELECTOR {
        return Err(invalid("session selector is too long"));
    }
    Ok(value)
}
