//! Association control (ITU-T X.227): opening, releasing and aborting an
//! association.

use tase2_ber::{BerError, Oid, Reader, Tag, Tlv, Writer};

use crate::{Layer, OsiError};

const AARQ: Tag = Tag::application(0).constructed();
const AARE: Tag = Tag::application(1).constructed();
const RLRQ: Tag = Tag::application(2).constructed();
const RLRE: Tag = Tag::application(3).constructed();
const ABRT: Tag = Tag::application(4).constructed();

const CONTEXT_NAME: Tag = Tag::context(1).constructed();
const CALLED_AP_TITLE: Tag = Tag::context(2).constructed();
const CALLED_AE_QUALIFIER: Tag = Tag::context(3).constructed();
const RESULT: Tag = Tag::context(2).constructed();
const DIAGNOSTIC: Tag = Tag::context(3).constructed();
const RESPONDING_AP_TITLE: Tag = Tag::context(4).constructed();
const RESPONDING_AE_QUALIFIER: Tag = Tag::context(5).constructed();
const CALLING_AP_TITLE: Tag = Tag::context(6).constructed();
const CALLING_AE_QUALIFIER: Tag = Tag::context(7).constructed();
const USER_INFORMATION: Tag = Tag::context(30).constructed();
const SINGLE_ASN1_TYPE: Tag = Tag::context(0).constructed();
const OCTET_ALIGNED: Tag = Tag::context(1);
const SOURCE_SERVICE_USER: Tag = Tag::context(1).constructed();
const SOURCE_SERVICE_PROVIDER: Tag = Tag::context(2).constructed();
const REASON: Tag = Tag::context(0);
const ABORT_SOURCE: Tag = Tag::context(0);

/// The application context of MMS, `1.0.9506.2.3`.
pub fn mms_application_context() -> Oid {
    Oid::new(&[1, 0, 9506, 2, 3]).unwrap_or_else(|_| unreachable!("constant object identifier"))
}

/// How an application entity is named.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Naming {
    pub ap_title: Option<Oid>,
    pub ae_qualifier: Option<i64>,
}

/// The message of the layer above, with the presentation context it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserInformation {
    pub context: i64,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Aarq {
    pub application_context: Oid,
    pub calling: Naming,
    pub called: Naming,
    pub user_information: Option<UserInformation>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Aare {
    pub application_context: Oid,
    /// 0 accepted, 1 rejected permanently, 2 rejected for now.
    pub result: i64,
    pub diagnostic: Diagnostic,
    pub responding: Naming,
    pub user_information: Option<UserInformation>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Diagnostic {
    /// From the application at the other end.
    User(i64),
    /// From its ACSE implementation.
    Provider(i64),
}

impl Diagnostic {
    pub const NONE: Diagnostic = Diagnostic::User(0);
    pub const CALLING_AP_TITLE_NOT_RECOGNIZED: Diagnostic = Diagnostic::User(3);
    pub const CALLING_AE_QUALIFIER_NOT_RECOGNIZED: Diagnostic = Diagnostic::User(5);
    pub const CALLED_AP_TITLE_NOT_RECOGNIZED: Diagnostic = Diagnostic::User(7);
    pub const CALLED_AE_QUALIFIER_NOT_RECOGNIZED: Diagnostic = Diagnostic::User(9);
    pub const CONTEXT_NOT_SUPPORTED: Diagnostic = Diagnostic::User(2);

    pub fn describe(self) -> &'static str {
        match self {
            Diagnostic::User(0) => "no diagnostic",
            Diagnostic::User(1) => "no reason given",
            Diagnostic::User(2) => "application context name not supported",
            Diagnostic::User(3) => "calling AP title not recognized",
            Diagnostic::User(4) => "calling AP invocation identifier not recognized",
            Diagnostic::User(5) => "calling AE qualifier not recognized",
            Diagnostic::User(6) => "calling AE invocation identifier not recognized",
            Diagnostic::User(7) => "called AP title not recognized",
            Diagnostic::User(8) => "called AP invocation identifier not recognized",
            Diagnostic::User(9) => "called AE qualifier not recognized",
            Diagnostic::User(10) => "called AE invocation identifier not recognized",
            Diagnostic::User(11) => "authentication mechanism name not recognized",
            Diagnostic::User(12) => "authentication mechanism name required",
            Diagnostic::User(13) => "authentication failure",
            Diagnostic::User(14) => "authentication required",
            Diagnostic::Provider(1) => "no reason given by the provider",
            Diagnostic::Provider(2) => "no common ACSE version",
            _ => "unknown diagnostic",
        }
    }
}

/// An association control PDU. The release reason 0 is "normal".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Apdu {
    Associate(Aarq),
    AssociateResult(Aare),
    ReleaseRequest { reason: i64 },
    ReleaseResponse { reason: i64 },
    Abort { source: i64 },
}

fn error(error: BerError) -> OsiError {
    OsiError::protocol(Layer::Acse, error.to_string())
}

impl Apdu {
    pub fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::new();
        match self {
            Apdu::Associate(request) => writer.constructed(AARQ, |writer| {
                writer.constructed(CONTEXT_NAME, |writer| {
                    writer.oid(Tag::OID, &request.application_context);
                });
                write_naming(
                    writer,
                    &request.called,
                    CALLED_AP_TITLE,
                    CALLED_AE_QUALIFIER,
                );
                write_naming(
                    writer,
                    &request.calling,
                    CALLING_AP_TITLE,
                    CALLING_AE_QUALIFIER,
                );
                write_user_information(writer, request.user_information.as_ref());
            }),
            Apdu::AssociateResult(response) => writer.constructed(AARE, |writer| {
                writer.constructed(CONTEXT_NAME, |writer| {
                    writer.oid(Tag::OID, &response.application_context);
                });
                writer.constructed(RESULT, |writer| {
                    writer.integer(Tag::INTEGER, response.result);
                });
                writer.constructed(DIAGNOSTIC, |writer| {
                    let (tag, code) = match response.diagnostic {
                        Diagnostic::User(code) => (SOURCE_SERVICE_USER, code),
                        Diagnostic::Provider(code) => (SOURCE_SERVICE_PROVIDER, code),
                    };
                    writer.constructed(tag, |writer| writer.integer(Tag::INTEGER, code));
                });
                write_naming(
                    writer,
                    &response.responding,
                    RESPONDING_AP_TITLE,
                    RESPONDING_AE_QUALIFIER,
                );
                write_user_information(writer, response.user_information.as_ref());
            }),
            Apdu::ReleaseRequest { reason } => {
                writer.constructed(RLRQ, |writer| writer.integer(REASON, *reason));
            }
            Apdu::ReleaseResponse { reason } => {
                writer.constructed(RLRE, |writer| writer.integer(REASON, *reason));
            }
            Apdu::Abort { source } => {
                writer.constructed(ABRT, |writer| writer.integer(ABORT_SOURCE, *source));
            }
        }
        writer.into_bytes()
    }

    pub fn decode(message: &[u8]) -> Result<Self, OsiError> {
        Self::read(message).map_err(error)
    }

    fn read(message: &[u8]) -> Result<Self, BerError> {
        let mut outer = Reader::new(message);
        let apdu = outer.read()?;
        outer.finish()?;
        let mut fields = apdu.children()?;
        match apdu.tag {
            AARQ => {
                let mut application_context = None;
                let mut calling = Naming::default();
                let mut called = Naming::default();
                let mut user_information = None;
                while !fields.is_empty() {
                    let field = fields.read()?;
                    match field.tag {
                        CONTEXT_NAME => application_context = Some(explicit(&field)?.as_oid()?),
                        CALLED_AP_TITLE => called.ap_title = ap_title(&field)?,
                        CALLED_AE_QUALIFIER => called.ae_qualifier = ae_qualifier(&field)?,
                        CALLING_AP_TITLE => calling.ap_title = ap_title(&field)?,
                        CALLING_AE_QUALIFIER => calling.ae_qualifier = ae_qualifier(&field)?,
                        USER_INFORMATION => user_information = read_user_information(&field)?,
                        _ => {}
                    }
                }
                Ok(Apdu::Associate(Aarq {
                    application_context: application_context
                        .ok_or(BerError::Missing(CONTEXT_NAME))?,
                    calling,
                    called,
                    user_information,
                }))
            }
            AARE => {
                let mut application_context = None;
                let mut result = None;
                let mut diagnostic = Diagnostic::NONE;
                let mut responding = Naming::default();
                let mut user_information = None;
                while !fields.is_empty() {
                    let field = fields.read()?;
                    match field.tag {
                        CONTEXT_NAME => application_context = Some(explicit(&field)?.as_oid()?),
                        RESULT => result = Some(explicit(&field)?.as_i64()?),
                        DIAGNOSTIC => {
                            let source = explicit(&field)?;
                            let code = explicit(&source)?.as_i64()?;
                            diagnostic = if source.tag == SOURCE_SERVICE_PROVIDER {
                                Diagnostic::Provider(code)
                            } else {
                                Diagnostic::User(code)
                            };
                        }
                        RESPONDING_AP_TITLE => responding.ap_title = ap_title(&field)?,
                        RESPONDING_AE_QUALIFIER => {
                            responding.ae_qualifier = ae_qualifier(&field)?;
                        }
                        USER_INFORMATION => user_information = read_user_information(&field)?,
                        _ => {}
                    }
                }
                Ok(Apdu::AssociateResult(Aare {
                    application_context: application_context
                        .ok_or(BerError::Missing(CONTEXT_NAME))?,
                    result: result.ok_or(BerError::Missing(RESULT))?,
                    diagnostic,
                    responding,
                    user_information,
                }))
            }
            RLRQ | RLRE => {
                let reason = match fields.optional(REASON)? {
                    Some(reason) => reason.as_i64()?,
                    None => 0,
                };
                Ok(if apdu.tag == RLRQ {
                    Apdu::ReleaseRequest { reason }
                } else {
                    Apdu::ReleaseResponse { reason }
                })
            }
            ABRT => {
                let source = match fields.optional(ABORT_SOURCE)? {
                    Some(source) => source.as_i64()?,
                    None => 0,
                };
                Ok(Apdu::Abort { source })
            }
            _ => Err(BerError::InvalidValue("ACSE PDU type")),
        }
    }
}

/// The value inside an explicit tag.
fn explicit<'a>(field: &Tlv<'a>) -> Result<Tlv<'a>, BerError> {
    field.children()?.read()
}

/// Only the object identifier form is used; a directory name is ignored.
fn ap_title(field: &Tlv<'_>) -> Result<Option<Oid>, BerError> {
    let value = explicit(field)?;
    if value.tag == Tag::OID {
        value.as_oid().map(Some)
    } else {
        Ok(None)
    }
}

fn ae_qualifier(field: &Tlv<'_>) -> Result<Option<i64>, BerError> {
    let value = explicit(field)?;
    if value.tag == Tag::INTEGER {
        value.as_i64().map(Some)
    } else {
        Ok(None)
    }
}

fn write_naming(writer: &mut Writer, naming: &Naming, title_tag: Tag, qualifier_tag: Tag) {
    if let Some(title) = &naming.ap_title {
        writer.constructed(title_tag, |writer| writer.oid(Tag::OID, title));
    }
    if let Some(qualifier) = naming.ae_qualifier {
        writer.constructed(qualifier_tag, |writer| {
            writer.integer(Tag::INTEGER, qualifier);
        });
    }
}

/// User information is a list of EXTERNAL values: the context identifier and
/// the message as a single ASN.1 type.
fn write_user_information(writer: &mut Writer, information: Option<&UserInformation>) {
    let Some(information) = information else {
        return;
    };
    writer.constructed(USER_INFORMATION, |writer| {
        writer.constructed(Tag::EXTERNAL, |writer| {
            writer.integer(Tag::INTEGER, information.context);
            writer.constructed(SINGLE_ASN1_TYPE, |writer| writer.raw(&information.data));
        });
    });
}

fn read_user_information(field: &Tlv<'_>) -> Result<Option<UserInformation>, BerError> {
    let mut list = field.children()?;
    if list.is_empty() {
        return Ok(None);
    }
    let mut external = list.expect(Tag::EXTERNAL)?.children()?;
    // The transfer syntax may be named; there is only one.
    external.optional(Tag::OID)?;
    let context = external.expect(Tag::INTEGER)?.as_i64()?;
    // Both forms carry the same encoded message.
    let value = external.read()?;
    if value.tag != SINGLE_ASN1_TYPE && value.tag != OCTET_ALIGNED {
        return Err(BerError::InvalidValue("user information"));
    }
    Ok(Some(UserInformation {
        context,
        data: value.value().to_vec(),
    }))
}
