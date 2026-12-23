//! The Presentation layer in normal mode (ITU-T X.226): connection setup with
//! context negotiation, and the envelope around every message.

use tase2_ber::{BerError, Oid, Reader, Tag, Tlv, Writer};

use crate::{Layer, OsiError};

/// Result "acceptance" of a proposed context.
pub const RESULT_ACCEPTANCE: i64 = 0;
/// Result "provider rejection" of a proposed context.
pub const RESULT_PROVIDER_REJECTION: i64 = 2;

/// The most contexts one side may propose.
const MAX_CONTEXTS: usize = 16;
/// Longest presentation selector we accept.
const MAX_SELECTOR: usize = 16;

const MODE_SELECTOR: Tag = Tag::context(0).constructed();
const NORMAL_MODE: Tag = Tag::context(2).constructed();
const MODE_VALUE: Tag = Tag::context(0);
const NORMAL_MODE_VALUE: i64 = 1;
const CALLING_SELECTOR: Tag = Tag::context(1);
const CALLED_SELECTOR: Tag = Tag::context(2);
const RESPONDING_SELECTOR: Tag = Tag::context(3);
const DEFINITION_LIST: Tag = Tag::context(4).constructed();
const RESULT_LIST: Tag = Tag::context(5).constructed();
const PROVIDER_REASON: Tag = Tag::context(10);
const FULLY_ENCODED_DATA: Tag = Tag::application(1).constructed();
const SINGLE_ASN1_TYPE: Tag = Tag::context(0).constructed();
const OCTET_ALIGNED: Tag = Tag::context(1);
const RESULT: Tag = Tag::context(0);
const RESULT_TRANSFER_SYNTAX: Tag = Tag::context(1);
const USER_ABORT: Tag = Tag::context(0).constructed();

/// The transfer syntax of both contexts: BER, `2.1.1`.
pub fn ber_transfer_syntax() -> Oid {
    oid(&[2, 1, 1])
}

/// The abstract syntax of the ACSE context.
pub fn acse_abstract_syntax() -> Oid {
    oid(&[2, 2, 1, 0, 1])
}

/// The abstract syntax of the MMS context.
pub fn mms_abstract_syntax() -> Oid {
    oid(&[1, 0, 9506, 2, 1])
}

fn oid(arcs: &[u32]) -> Oid {
    // The constants above are valid identifiers.
    Oid::new(arcs).unwrap_or_else(|_| unreachable!("constant object identifier"))
}

/// One message inside a presentation context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pdv {
    pub context: i64,
    pub data: Vec<u8>,
}

/// A proposed context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextProposal {
    pub id: i64,
    pub abstract_syntax: Oid,
    pub transfer_syntaxes: Vec<Oid>,
}

/// Connect presentation PDU.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Connect {
    pub calling_selector: Option<Vec<u8>>,
    pub called_selector: Option<Vec<u8>>,
    pub contexts: Vec<ContextProposal>,
    pub user_data: Vec<Pdv>,
}

/// Connect accept presentation PDU.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Accept {
    pub responding_selector: Option<Vec<u8>>,
    /// One result per proposed context, in the order of the proposal.
    pub results: Vec<i64>,
    pub user_data: Vec<Pdv>,
}

/// Connect reject presentation PDU.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Reject {
    pub provider_reason: Option<i64>,
    pub results: Vec<i64>,
    pub user_data: Vec<Pdv>,
}

/// What the provider reason of a rejection means.
pub fn provider_reason(reason: i64) -> &'static str {
    match reason {
        0 => "reason not specified",
        1 => "temporary congestion",
        2 => "local limit exceeded",
        3 => "called presentation address unknown",
        4 => "protocol version not supported",
        5 => "default context not supported",
        6 => "user data not readable",
        7 => "no presentation service access point available",
        _ => "unknown reason",
    }
}

fn error(error: BerError) -> OsiError {
    OsiError::protocol(Layer::Presentation, error.to_string())
}

/// Checks the peer's answer to the contexts we proposed. Every one of them has
/// to be accepted; the error names the first that is not.
pub fn check_results(proposed: &[ContextProposal], results: &[i64]) -> Result<(), OsiError> {
    if results.len() != proposed.len() {
        return Err(OsiError::protocol(
            Layer::Presentation,
            format!(
                "the peer answered {} of {} proposed contexts",
                results.len(),
                proposed.len()
            ),
        ));
    }
    for (context, result) in proposed.iter().zip(results) {
        if *result != RESULT_ACCEPTANCE {
            let name = if context.abstract_syntax == acse_abstract_syntax() {
                "ACSE".to_owned()
            } else if context.abstract_syntax == mms_abstract_syntax() {
                "MMS".to_owned()
            } else {
                context.abstract_syntax.to_string()
            };
            return Err(OsiError::Refused {
                layer: Layer::Presentation,
                reason: format!("the peer rejected the {name} context"),
            });
        }
    }
    Ok(())
}

/// Encodes the envelope that carries messages after the connection is set up,
/// and the user data of the setup itself.
pub fn encode_data(pdvs: &[Pdv]) -> Vec<u8> {
    let mut writer = Writer::new();
    write_data(&mut writer, pdvs);
    writer.into_bytes()
}

const DATA_DEPTH: u8 = 64;

pub fn decode_data(message: &[u8]) -> Result<Vec<Pdv>, OsiError> {
    // The message of the application is inside. With lengths left open it is
    // walked through here, so its own nesting counts too, such as that of the
    // description of a type.
    let mut reader = Reader::with_max_depth(message, DATA_DEPTH);
    let data = reader.expect(FULLY_ENCODED_DATA).map_err(error)?;
    reader.finish().map_err(error)?;
    read_data(&data).map_err(error)
}

fn write_data(writer: &mut Writer, pdvs: &[Pdv]) {
    writer.constructed(FULLY_ENCODED_DATA, |writer| {
        for pdv in pdvs {
            writer.constructed(Tag::SEQUENCE, |writer| {
                writer.integer(Tag::INTEGER, pdv.context);
                writer.constructed(SINGLE_ASN1_TYPE, |writer| writer.raw(&pdv.data));
            });
        }
    });
}

fn read_data(data: &Tlv<'_>) -> Result<Vec<Pdv>, BerError> {
    let mut lists = data.children()?;
    let mut pdvs = Vec::new();
    while !lists.is_empty() {
        let mut fields = lists.expect(Tag::SEQUENCE)?.children()?;
        check_transfer_syntax(fields.optional(Tag::OID)?)?;
        let context = fields.expect(Tag::INTEGER)?.as_i64()?;
        // Both forms carry the same encoded message.
        let value = fields.read()?;
        if value.tag != SINGLE_ASN1_TYPE && value.tag != OCTET_ALIGNED {
            return Err(BerError::InvalidValue("presentation data value"));
        }
        if pdvs.len() >= MAX_CONTEXTS {
            return Err(BerError::InvalidValue("list of presentation data values"));
        }
        pdvs.push(Pdv {
            context,
            data: value.value().to_vec(),
        });
    }
    Ok(pdvs)
}

/// We only ever offer BER, so a peer that names a transfer syntax has to name
/// that one.
fn check_transfer_syntax(named: Option<Tlv<'_>>) -> Result<(), BerError> {
    match named {
        Some(syntax) if syntax.as_oid()? != ber_transfer_syntax() => Err(BerError::InvalidValue(
            "transfer syntax that was not offered",
        )),
        _ => Ok(()),
    }
}

/// The parameters of a connect or accept in normal mode, the only mode we
/// speak.
fn normal_mode(message: &[u8]) -> Result<Reader<'_>, BerError> {
    let mut outer = Reader::new(message);
    let mut fields = outer.expect(Tag::SET)?.children()?;
    outer.finish()?;
    let mut parameters = None;
    while !fields.is_empty() {
        let field = fields.read()?;
        if field.tag == MODE_SELECTOR {
            let mode = field.children()?.expect(MODE_VALUE)?.as_i64()?;
            if mode != NORMAL_MODE_VALUE {
                return Err(BerError::InvalidValue("presentation mode"));
            }
        } else if field.tag == NORMAL_MODE {
            parameters = Some(field.children()?);
        }
    }
    parameters.ok_or(BerError::Missing(NORMAL_MODE))
}

fn write_mode(writer: &mut Writer) {
    writer.constructed(MODE_SELECTOR, |writer| {
        writer.integer(MODE_VALUE, NORMAL_MODE_VALUE);
    });
}

impl Connect {
    pub fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::new();
        writer.constructed(Tag::SET, |writer| {
            write_mode(writer);
            writer.constructed(NORMAL_MODE, |writer| {
                if let Some(selector) = &self.calling_selector {
                    writer.primitive(CALLING_SELECTOR, selector);
                }
                if let Some(selector) = &self.called_selector {
                    writer.primitive(CALLED_SELECTOR, selector);
                }
                writer.constructed(DEFINITION_LIST, |writer| {
                    for context in &self.contexts {
                        writer.constructed(Tag::SEQUENCE, |writer| {
                            writer.integer(Tag::INTEGER, context.id);
                            writer.oid(Tag::OID, &context.abstract_syntax);
                            writer.constructed(Tag::SEQUENCE, |writer| {
                                for syntax in &context.transfer_syntaxes {
                                    writer.oid(Tag::OID, syntax);
                                }
                            });
                        });
                    }
                });
                write_data(writer, &self.user_data);
            });
        });
        writer.into_bytes()
    }

    pub fn decode(message: &[u8]) -> Result<Self, OsiError> {
        Self::read(message).map_err(error)
    }

    fn read(message: &[u8]) -> Result<Self, BerError> {
        let mut connect = Connect::default();
        let mut parameters = normal_mode(message)?;
        while !parameters.is_empty() {
            let parameter = parameters.read()?;
            match parameter.tag {
                CALLING_SELECTOR => connect.calling_selector = Some(selector(&parameter)?),
                CALLED_SELECTOR => connect.called_selector = Some(selector(&parameter)?),
                DEFINITION_LIST => connect.contexts = read_proposals(&parameter)?,
                FULLY_ENCODED_DATA => connect.user_data = read_data(&parameter)?,
                _ => {}
            }
        }
        Ok(connect)
    }
}

fn selector(value: &Tlv<'_>) -> Result<Vec<u8>, BerError> {
    let bytes = value.as_bytes()?;
    if bytes.len() > MAX_SELECTOR {
        return Err(BerError::InvalidValue("presentation selector"));
    }
    Ok(bytes.to_vec())
}

fn read_proposals(list: &Tlv<'_>) -> Result<Vec<ContextProposal>, BerError> {
    let mut entries = list.children()?;
    let mut contexts = Vec::new();
    while !entries.is_empty() {
        let mut fields = entries.expect(Tag::SEQUENCE)?.children()?;
        let id = fields.expect(Tag::INTEGER)?.as_i64()?;
        let abstract_syntax = fields.expect(Tag::OID)?.as_oid()?;
        let mut syntaxes = fields.expect(Tag::SEQUENCE)?.children()?;
        let mut transfer_syntaxes = Vec::new();
        while !syntaxes.is_empty() {
            if transfer_syntaxes.len() >= MAX_CONTEXTS {
                return Err(BerError::InvalidValue("list of transfer syntaxes"));
            }
            transfer_syntaxes.push(syntaxes.expect(Tag::OID)?.as_oid()?);
        }
        if contexts.len() >= MAX_CONTEXTS {
            return Err(BerError::InvalidValue("list of presentation contexts"));
        }
        if contexts
            .iter()
            .any(|other: &ContextProposal| other.id == id)
        {
            return Err(BerError::InvalidValue("context number that is used twice"));
        }
        contexts.push(ContextProposal {
            id,
            abstract_syntax,
            transfer_syntaxes,
        });
    }
    Ok(contexts)
}

fn write_results(writer: &mut Writer, results: &[i64]) {
    writer.constructed(RESULT_LIST, |writer| {
        for result in results {
            writer.constructed(Tag::SEQUENCE, |writer| {
                writer.integer(RESULT, *result);
                // The reason of a rejection is optional and left out: we do
                // not tell the causes apart.
                if *result == RESULT_ACCEPTANCE {
                    writer.oid(RESULT_TRANSFER_SYNTAX, &ber_transfer_syntax());
                }
            });
        }
    });
}

fn read_results(list: &Tlv<'_>) -> Result<Vec<i64>, BerError> {
    let mut entries = list.children()?;
    let mut results = Vec::new();
    while !entries.is_empty() {
        let mut fields = entries.expect(Tag::SEQUENCE)?.children()?;
        if results.len() >= MAX_CONTEXTS {
            return Err(BerError::InvalidValue("list of context results"));
        }
        results.push(fields.expect(RESULT)?.as_i64()?);
        check_transfer_syntax(fields.optional(RESULT_TRANSFER_SYNTAX)?)?;
    }
    Ok(results)
}

impl Accept {
    pub fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::new();
        writer.constructed(Tag::SET, |writer| {
            write_mode(writer);
            writer.constructed(NORMAL_MODE, |writer| {
                if let Some(selector) = &self.responding_selector {
                    writer.primitive(RESPONDING_SELECTOR, selector);
                }
                write_results(writer, &self.results);
                write_data(writer, &self.user_data);
            });
        });
        writer.into_bytes()
    }

    pub fn decode(message: &[u8]) -> Result<Self, OsiError> {
        Self::read(message).map_err(error)
    }

    fn read(message: &[u8]) -> Result<Self, BerError> {
        let mut accept = Accept::default();
        let mut parameters = normal_mode(message)?;
        while !parameters.is_empty() {
            let parameter = parameters.read()?;
            match parameter.tag {
                RESPONDING_SELECTOR => {
                    accept.responding_selector = Some(selector(&parameter)?);
                }
                RESULT_LIST => accept.results = read_results(&parameter)?,
                FULLY_ENCODED_DATA => accept.user_data = read_data(&parameter)?,
                _ => {}
            }
        }
        Ok(accept)
    }
}

impl Reject {
    pub fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::new();
        writer.constructed(Tag::SEQUENCE, |writer| {
            if !self.results.is_empty() {
                write_results(writer, &self.results);
            }
            if let Some(reason) = self.provider_reason {
                writer.integer(PROVIDER_REASON, reason);
            }
            if !self.user_data.is_empty() {
                write_data(writer, &self.user_data);
            }
        });
        writer.into_bytes()
    }

    pub fn decode(message: &[u8]) -> Result<Self, OsiError> {
        Self::read(message).map_err(error)
    }

    fn read(message: &[u8]) -> Result<Self, BerError> {
        let mut reject = Reject::default();
        let mut outer = Reader::new(message);
        let mut fields = outer.expect(Tag::SEQUENCE)?.children()?;
        while !fields.is_empty() {
            let field = fields.read()?;
            match field.tag {
                RESULT_LIST => reject.results = read_results(&field)?,
                PROVIDER_REASON => reject.provider_reason = Some(field.as_i64()?),
                FULLY_ENCODED_DATA => reject.user_data = read_data(&field)?,
                _ => {}
            }
        }
        outer.finish()?;
        Ok(reject)
    }
}

/// A user abort that carries the abort of the layer above.
pub fn encode_user_abort(pdvs: &[Pdv]) -> Vec<u8> {
    let mut writer = Writer::new();
    writer.constructed(USER_ABORT, |writer| write_data(writer, pdvs));
    writer.into_bytes()
}

/// The user data of an abort, empty if the abort came from the provider or
/// carries none.
pub fn decode_abort(message: &[u8]) -> Result<Vec<Pdv>, OsiError> {
    let mut reader = Reader::new(message);
    let abort = reader.read().map_err(error)?;
    if abort.tag != USER_ABORT {
        return Ok(Vec::new());
    }
    let mut fields = abort.children().map_err(error)?;
    while !fields.is_empty() {
        let field = fields.read().map_err(error)?;
        if field.tag == FULLY_ENCODED_DATA {
            return read_data(&field).map_err(error);
        }
    }
    Ok(Vec::new())
}
