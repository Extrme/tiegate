//! The outer form of every MMS message. The parameters of a service stay
//! encoded here; the module of the service reads them.

use tase2_ber::{Class, Reader, Tag, Tlv, Writer};

use crate::initiate::Initiate;
use crate::{MmsError, RejectReason, ServiceError};

pub(crate) const CONFIRMED_REQUEST: u32 = 0;
const CONFIRMED_RESPONSE: u32 = 1;
const CONFIRMED_ERROR: u32 = 2;
const UNCONFIRMED: u32 = 3;
pub(crate) const REJECT: u32 = 4;
const CANCEL_REQUEST: u32 = 5;
const INITIATE_REQUEST: u32 = 8;
const INITIATE_RESPONSE: u32 = 9;
const INITIATE_ERROR: u32 = 10;
const CONCLUDE_REQUEST: u32 = 11;
const CONCLUDE_RESPONSE: u32 = 12;
const CONCLUDE_ERROR: u32 = 13;

/// How deeply a whole message may be nested. The services keep tighter limits
/// for what is inside them.
pub(crate) const MESSAGE_DEPTH: u8 = 64;

/// A service and its parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    /// Which service: the tag number of its choice.
    pub number: u32,
    pub constructed: bool,
    /// The content octets.
    pub content: Vec<u8>,
}

impl Service {
    /// A service whose parameters `content` writes as a sequence of values.
    pub fn constructed(number: u32, content: impl FnOnce(&mut Writer)) -> Self {
        let mut writer = Writer::new();
        content(&mut writer);
        Self {
            number,
            constructed: true,
            content: writer.into_bytes(),
        }
    }

    /// A service whose parameter is a single primitive value.
    pub fn primitive(number: u32, content: Vec<u8>) -> Self {
        Self {
            number,
            constructed: false,
            content,
        }
    }

    /// The values inside a constructed service.
    pub fn parameters(&self) -> Result<Reader<'_>, MmsError> {
        if self.constructed {
            Ok(Reader::new(&self.content))
        } else {
            Err(MmsError::Protocol(format!(
                "service {} came without parameters",
                self.number
            )))
        }
    }

    fn encode(&self, writer: &mut Writer) {
        let tag = Tag::context(self.number);
        if self.constructed {
            writer.constructed(tag, |writer| writer.raw(&self.content));
        } else {
            writer.primitive(tag, &self.content);
        }
    }

    fn decode(value: &Tlv<'_>) -> Result<Self, MmsError> {
        if value.tag.class != Class::Context {
            return Err(MmsError::Protocol(format!("no service, but {}", value.tag)));
        }
        Ok(Self {
            number: value.tag.number,
            constructed: value.tag.constructed,
            content: value.value().to_vec(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pdu {
    ConfirmedRequest {
        invoke_id: u32,
        /// Whether the request carries modifiers, which we do not support.
        modifiers: bool,
        service: Service,
    },
    ConfirmedResponse {
        invoke_id: u32,
        service: Service,
    },
    ConfirmedError {
        invoke_id: u32,
        error: ServiceError,
    },
    /// A message nobody answers, such as an information report.
    Unconfirmed(Service),
    Reject {
        invoke_id: Option<u32>,
        reason: RejectReason,
    },
    /// The wish to give up the request with this invoke id.
    CancelRequest(u32),
    InitiateRequest(Initiate),
    InitiateResponse(Initiate),
    InitiateError(ServiceError),
    ConcludeRequest,
    ConcludeResponse,
    ConcludeError(ServiceError),
    /// A kind of PDU we do not handle.
    Other(u32),
}

/// The PDU tag of a structured PDU.
fn outer(number: u32) -> Tag {
    Tag::context(number).constructed()
}

fn invoke_id(value: &Tlv<'_>) -> Result<u32, MmsError> {
    Ok(value.as_u32()?)
}

fn write_service_error(writer: &mut Writer, tag: Tag, error: ServiceError) {
    writer.constructed(tag, |writer| {
        writer.constructed(Tag::context(0), |writer| {
            writer.integer(Tag::context(error.class), error.code);
        });
    });
}

/// An alternative of a choice: it has to carry a context tag.
fn choice(value: Tlv<'_>) -> Result<Tlv<'_>, MmsError> {
    if value.tag.class == Class::Context {
        Ok(value)
    } else {
        Err(MmsError::Protocol(format!(
            "no alternative, but {}",
            value.tag
        )))
    }
}

/// Reads the content of a service error.
fn read_service_error(mut reader: Reader<'_>) -> Result<ServiceError, MmsError> {
    let mut class = reader.expect(Tag::context(0).constructed())?.children()?;
    let value = choice(class.read()?)?;
    Ok(ServiceError {
        class: value.tag.number,
        code: value.as_i64()?,
    })
}

impl Pdu {
    /// Whether `message`, readable or not, is an unconfirmed message such as a
    /// report. Only its tag is looked at, so damage further in does not matter.
    pub(crate) fn is_unconfirmed(message: &[u8]) -> bool {
        Reader::new(message).peek_tag().ok().flatten() == Some(outer(UNCONFIRMED))
    }

    /// The invoke id of a response or error whose rest cannot be read.
    pub(crate) fn answered_id(message: &[u8]) -> Option<u32> {
        let pdu = Reader::with_max_depth(message, MESSAGE_DEPTH).read().ok()?;
        let tag = if pdu.tag == outer(CONFIRMED_RESPONSE) {
            Tag::INTEGER
        } else if pdu.tag == outer(CONFIRMED_ERROR) {
            Tag::context(0)
        } else {
            return None;
        };
        invoke_id(&pdu.children().ok()?.expect(tag).ok()?).ok()
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::new();
        match self {
            Pdu::ConfirmedRequest {
                invoke_id, service, ..
            } => writer.constructed(outer(CONFIRMED_REQUEST), |writer| {
                writer.unsigned(Tag::INTEGER, (*invoke_id).into());
                service.encode(writer);
            }),
            Pdu::ConfirmedResponse { invoke_id, service } => {
                writer.constructed(outer(CONFIRMED_RESPONSE), |writer| {
                    writer.unsigned(Tag::INTEGER, (*invoke_id).into());
                    service.encode(writer);
                });
            }
            Pdu::ConfirmedError { invoke_id, error } => {
                writer.constructed(outer(CONFIRMED_ERROR), |writer| {
                    writer.unsigned(Tag::context(0), (*invoke_id).into());
                    write_service_error(writer, outer(2), *error);
                });
            }
            Pdu::Unconfirmed(service) => {
                writer.constructed(outer(UNCONFIRMED), |writer| service.encode(writer));
            }
            Pdu::Reject { invoke_id, reason } => {
                writer.constructed(outer(REJECT), |writer| {
                    if let Some(invoke_id) = invoke_id {
                        writer.unsigned(Tag::context(0), (*invoke_id).into());
                    }
                    writer.integer(Tag::context(reason.kind), reason.code);
                });
            }
            Pdu::CancelRequest(invoke_id) => {
                writer.unsigned(Tag::context(CANCEL_REQUEST), (*invoke_id).into());
            }
            Pdu::InitiateRequest(initiate) => {
                writer.constructed(outer(INITIATE_REQUEST), |writer| initiate.encode(writer));
            }
            Pdu::InitiateResponse(initiate) => {
                writer.constructed(outer(INITIATE_RESPONSE), |writer| initiate.encode(writer));
            }
            Pdu::InitiateError(error) => {
                write_service_error(&mut writer, outer(INITIATE_ERROR), *error);
            }
            Pdu::ConcludeRequest => writer.null(Tag::context(CONCLUDE_REQUEST)),
            Pdu::ConcludeResponse => writer.null(Tag::context(CONCLUDE_RESPONSE)),
            Pdu::ConcludeError(error) => {
                write_service_error(&mut writer, outer(CONCLUDE_ERROR), *error);
            }
            Pdu::Other(number) => writer.null(Tag::context(*number)),
        }
        writer.into_bytes()
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, MmsError> {
        // With lengths left open, reading the PDU walks through everything in
        // it, so the limit has to allow for the deepest service.
        let mut reader = Reader::with_max_depth(bytes, MESSAGE_DEPTH);
        let pdu = reader.read()?;
        reader.finish()?;
        if pdu.tag.class != Class::Context {
            return Err(MmsError::Protocol(format!("no MMS PDU, but {}", pdu.tag)));
        }
        Ok(match pdu.tag.number {
            CONFIRMED_REQUEST => {
                let mut fields = pdu.children()?;
                let invoke_id = invoke_id(&fields.expect(Tag::INTEGER)?)?;
                let modifiers = fields.optional(Tag::SEQUENCE)?.is_some();
                let service = Service::decode(&fields.read()?)?;
                Pdu::ConfirmedRequest {
                    invoke_id,
                    modifiers,
                    service,
                }
            }
            CONFIRMED_RESPONSE => {
                let mut fields = pdu.children()?;
                let invoke_id = invoke_id(&fields.expect(Tag::INTEGER)?)?;
                let service = Service::decode(&fields.read()?)?;
                Pdu::ConfirmedResponse { invoke_id, service }
            }
            CONFIRMED_ERROR => {
                let mut fields = pdu.children()?;
                let invoke_id = invoke_id(&fields.expect(Tag::context(0))?)?;
                // The position of a failing modifier may come in between.
                fields.optional(Tag::context(1))?;
                let error = read_service_error(fields.expect(outer(2))?.children()?)?;
                Pdu::ConfirmedError { invoke_id, error }
            }
            UNCONFIRMED => {
                let mut fields = pdu.children()?;
                Pdu::Unconfirmed(Service::decode(&fields.read()?)?)
            }
            REJECT => {
                let mut fields = pdu.children()?;
                let id = match fields.optional(Tag::context(0))? {
                    Some(value) => Some(invoke_id(&value)?),
                    None => None,
                };
                let reason = choice(fields.read()?)?;
                // Number 0 is the invoke id above, not a reason.
                if reason.tag.number == 0 {
                    return Err(MmsError::Protocol("a reject without a reason".to_owned()));
                }
                Pdu::Reject {
                    invoke_id: id,
                    reason: RejectReason {
                        kind: reason.tag.number,
                        code: reason.as_i64()?,
                    },
                }
            }
            CANCEL_REQUEST => Pdu::CancelRequest(invoke_id(&pdu)?),
            INITIATE_REQUEST => Pdu::InitiateRequest(Initiate::decode(pdu.children()?)?),
            INITIATE_RESPONSE => Pdu::InitiateResponse(Initiate::decode(pdu.children()?)?),
            INITIATE_ERROR => Pdu::InitiateError(read_service_error(pdu.children()?)?),
            CONCLUDE_REQUEST => {
                pdu.as_null()?;
                Pdu::ConcludeRequest
            }
            CONCLUDE_RESPONSE => {
                pdu.as_null()?;
                Pdu::ConcludeResponse
            }
            CONCLUDE_ERROR => Pdu::ConcludeError(read_service_error(pdu.children()?)?),
            number => Pdu::Other(number),
        })
    }
}
