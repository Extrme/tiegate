//! Reading and writing variables, and asking what type one has.

use std::fmt;

use tase2_ber::{Class, Reader, Tag, Tlv, Writer};

use crate::connection::Handle;
use crate::data::Data;
use crate::pdu::Service;
use crate::{MmsError, RejectReason};

pub(crate) const READ: u32 = 4;
pub(crate) const WRITE: u32 = 5;
pub(crate) const GET_VARIABLE_ACCESS_ATTRIBUTES: u32 = 6;

/// Room a request needs besides its variables.
const REQUEST_OVERHEAD: usize = 32;

/// After this many variables refused one by one, with nothing read, a read
/// fails as a whole.
const GIVE_UP_AFTER: usize = 3;

/// How deeply the encoding of a type may be nested. One level of structure
/// takes several levels of encoding.
const TYPE_DEPTH: u8 = 48;

/// The name of a variable or of a named variable list.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ObjectName {
    /// Known to the whole server (VMD).
    Vmd(String),
    /// Known in one domain.
    Domain { domain: String, item: String },
    /// Known to one association only.
    Association(String),
}

impl ObjectName {
    pub fn domain(domain: impl Into<String>, item: impl Into<String>) -> Self {
        ObjectName::Domain {
            domain: domain.into(),
            item: item.into(),
        }
    }

    pub(crate) fn encode(&self, writer: &mut Writer) {
        match self {
            ObjectName::Vmd(item) => writer.string(Tag::context(0), item),
            ObjectName::Domain { domain, item } => {
                writer.constructed(Tag::context(1).constructed(), |writer| {
                    writer.string(Tag::VISIBLE_STRING, domain);
                    writer.string(Tag::VISIBLE_STRING, item);
                });
            }
            ObjectName::Association(item) => writer.string(Tag::context(2), item),
        }
    }

    pub(crate) fn decode(value: &Tlv<'_>) -> Result<Self, MmsError> {
        let unexpected = || MmsError::Protocol(format!("no object name, but {}", value.tag));
        if value.tag.class != Class::Context {
            return Err(unexpected());
        }
        match (value.tag.number, value.tag.constructed) {
            (0, false) => Ok(ObjectName::Vmd(value.as_str()?.to_owned())),
            (1, true) => {
                let mut fields = value.children()?;
                let domain = fields.expect(Tag::VISIBLE_STRING)?.as_str()?.to_owned();
                let item = fields.expect(Tag::VISIBLE_STRING)?.as_str()?.to_owned();
                Ok(ObjectName::Domain { domain, item })
            }
            (2, false) => Ok(ObjectName::Association(value.as_str()?.to_owned())),
            _ => Err(unexpected()),
        }
    }

    /// Reads the one name inside `value`, which wraps it.
    pub(crate) fn decode_wrapped(value: &Tlv<'_>) -> Result<Self, MmsError> {
        let mut inner = value.children()?;
        let name = Self::decode(&inner.read()?)?;
        inner.finish()?;
        Ok(name)
    }
}

impl fmt::Display for ObjectName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ObjectName::Vmd(item) => f.write_str(item),
            ObjectName::Domain { domain, item } => write!(f, "{domain}/{item}"),
            ObjectName::Association(item) => write!(f, "@{item}"),
        }
    }
}

/// Which variables a request or report is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Variables {
    /// Named one by one.
    Each(Vec<ObjectName>),
    /// The members of a named variable list.
    List(ObjectName),
}

/// One entry of a list of variables.
pub(crate) fn encode_member(writer: &mut Writer, name: &ObjectName) {
    writer.constructed(Tag::SEQUENCE, |writer| {
        writer.constructed(Tag::context(0).constructed(), |writer| name.encode(writer));
    });
}

pub(crate) fn decode_member(value: &Tlv<'_>) -> Result<ObjectName, MmsError> {
    let mut fields = value.children()?;
    let specification = fields.expect(Tag::context(0).constructed())?;
    // Alternate access, which picks parts of the variable, could follow. We do
    // not read it, and a list made by someone else may have it: read over, it
    // would pass for the whole variable.
    fields.finish()?;
    ObjectName::decode_wrapped(&specification)
}

impl Variables {
    pub(crate) fn encode(&self, writer: &mut Writer) {
        match self {
            Variables::Each(names) => {
                writer.constructed(Tag::context(0).constructed(), |writer| {
                    for name in names {
                        encode_member(writer, name);
                    }
                });
            }
            Variables::List(name) => {
                writer.constructed(Tag::context(1).constructed(), |writer| name.encode(writer));
            }
        }
    }

    pub(crate) fn decode(value: &Tlv<'_>) -> Result<Self, MmsError> {
        if value.tag == Tag::context(0).constructed() {
            let mut members = value.children()?;
            let mut names = Vec::new();
            while !members.is_empty() {
                names.push(decode_member(&members.expect(Tag::SEQUENCE)?)?);
            }
            Ok(Variables::Each(names))
        } else if value.tag == Tag::context(1).constructed() {
            Ok(Variables::List(ObjectName::decode_wrapped(value)?))
        } else {
            Err(MmsError::Protocol(format!(
                "no list of variables, but {}",
                value.tag
            )))
        }
    }
}

/// Why the peer did not give or take one variable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataAccessError(pub i64);

impl DataAccessError {
    pub const TEMPORARILY_UNAVAILABLE: DataAccessError = DataAccessError(2);
    pub const ACCESS_DENIED: DataAccessError = DataAccessError(3);
    pub const UNDEFINED: DataAccessError = DataAccessError(4);
    pub const NON_EXISTENT: DataAccessError = DataAccessError(10);
    /// Our own, never sent: the peer refused the request for this variable.
    pub const REFUSED: DataAccessError = DataAccessError(-1);

    fn describe(self) -> &'static str {
        match self.0 {
            0 => "object invalidated",
            1 => "hardware fault",
            2 => "temporarily unavailable",
            3 => "access denied",
            4 => "object undefined",
            5 => "invalid address",
            6 => "type unsupported",
            7 => "type inconsistent",
            8 => "attribute inconsistent",
            9 => "access unsupported",
            10 => "object does not exist",
            11 => "value invalid",
            -1 => "request refused",
            _ => "unknown error",
        }
    }
}

impl fmt::Display for DataAccessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (data access error {})", self.describe(), self.0)
    }
}

/// What became of one variable of a read.
pub type AccessResult = Result<Data, DataAccessError>;

/// What became of one variable of a write.
pub type WriteResult = Result<(), DataAccessError>;

pub fn read_request(variables: &Variables) -> Service {
    Service::constructed(READ, |writer| {
        writer.constructed(Tag::context(1).constructed(), |writer| {
            variables.encode(writer);
        });
    })
}

/// Reads all results that are left in `reader`.
pub(crate) fn access_results(mut reader: Reader<'_>) -> Result<Vec<AccessResult>, MmsError> {
    let mut results = Vec::new();
    while !reader.is_empty() {
        let value = reader.read()?;
        results.push(if value.tag == Tag::context(0) {
            Err(DataAccessError(value.as_i64()?))
        } else {
            Ok(Data::decode(&value)?)
        });
    }
    Ok(results)
}

pub fn parse_read_request(service: &Service) -> Result<Variables, MmsError> {
    let mut fields = service.parameters()?;
    fields.optional(Tag::context(0))?;
    let specification = fields.expect(Tag::context(1).constructed())?;
    Variables::decode(&specification.children()?.read()?)
}

pub(crate) fn encode_access_result(writer: &mut Writer, result: &AccessResult) {
    match result {
        Ok(data) => data.encode(writer),
        Err(error) => writer.integer(Tag::context(0), error.0),
    }
}

pub fn read_response(results: &[AccessResult]) -> Service {
    Service::constructed(READ, |writer| {
        writer.constructed(Tag::context(1).constructed(), |writer| {
            for result in results {
                encode_access_result(writer, result);
            }
        });
    })
}

pub fn parse_read_response(service: &Service) -> Result<Vec<AccessResult>, MmsError> {
    let mut fields = service.parameters()?;
    // The peer may repeat what was asked for.
    fields.optional(Tag::context(0).constructed())?;
    let results = fields.expect(Tag::context(1).constructed())?;
    access_results(results.children()?)
}

pub fn write_request(variables: &Variables, values: &[Data]) -> Service {
    Service::constructed(WRITE, |writer| {
        variables.encode(writer);
        writer.constructed(Tag::context(0).constructed(), |writer| {
            for value in values {
                value.encode(writer);
            }
        });
    })
}

pub fn parse_write_request(service: &Service) -> Result<(Variables, Vec<Data>), MmsError> {
    let mut fields = service.parameters()?;
    let variables = Variables::decode(&fields.read()?)?;
    let values = fields.expect(Tag::context(0).constructed())?;
    Ok((variables, Data::decode_list(values.children()?)?))
}

pub fn write_response(results: &[WriteResult]) -> Service {
    Service::constructed(WRITE, |writer| {
        for result in results {
            match result {
                Ok(()) => writer.null(Tag::context(1)),
                Err(error) => writer.integer(Tag::context(0), error.0),
            }
        }
    })
}

pub fn parse_write_response(service: &Service) -> Result<Vec<WriteResult>, MmsError> {
    let mut reader = service.parameters()?;
    let mut results = Vec::new();
    while !reader.is_empty() {
        let value = reader.read()?;
        results.push(if value.tag == Tag::context(0) {
            Err(DataAccessError(value.as_i64()?))
        } else if value.tag == Tag::context(1) {
            value.as_null()?;
            Ok(())
        } else {
            return Err(MmsError::Protocol(format!(
                "no result of a write, but {}",
                value.tag
            )));
        });
    }
    Ok(results)
}

/// The type of a variable, as the peer describes it. Sizes of strings are
/// negative where they are upper limits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeSpec {
    /// A type that has a name of its own.
    Named(ObjectName),
    Array {
        count: u32,
        element: Box<TypeSpec>,
    },
    /// The names and types of the components.
    Structure(Vec<(Option<String>, TypeSpec)>),
    Boolean,
    BitString(i32),
    /// The number of bits.
    Integer(u8),
    Unsigned(u8),
    Float {
        width: u8,
        exponent: u8,
    },
    OctetString(i32),
    VisibleString(i32),
    GeneralizedTime,
    /// Whether the date is included.
    BinaryTime(bool),
    MmsString(i32),
    /// A type we have no use for.
    Other(Tag),
}

impl TypeSpec {
    fn encode(&self, writer: &mut Writer) {
        let wrapped = |writer: &mut Writer, number: u32, of: &TypeSpec| {
            writer.constructed(Tag::context(number).constructed(), |writer| {
                of.encode(writer)
            });
        };
        match self {
            TypeSpec::Named(name) => {
                writer.constructed(Tag::context(0).constructed(), |writer| name.encode(writer));
            }
            TypeSpec::Array { count, element } => {
                writer.constructed(Tag::context(1).constructed(), |writer| {
                    writer.unsigned(Tag::context(1), (*count).into());
                    wrapped(writer, 2, element);
                });
            }
            TypeSpec::Structure(components) => {
                writer.constructed(Tag::context(2).constructed(), |writer| {
                    writer.constructed(Tag::context(1).constructed(), |writer| {
                        for (name, of) in components {
                            writer.constructed(Tag::SEQUENCE, |writer| {
                                if let Some(name) = name {
                                    writer.string(Tag::context(0), name);
                                }
                                wrapped(writer, 1, of);
                            });
                        }
                    });
                });
            }
            TypeSpec::Boolean => writer.null(Tag::context(3)),
            TypeSpec::BitString(size) => writer.integer(Tag::context(4), (*size).into()),
            TypeSpec::Integer(bits) => writer.unsigned(Tag::context(5), (*bits).into()),
            TypeSpec::Unsigned(bits) => writer.unsigned(Tag::context(6), (*bits).into()),
            TypeSpec::Float { width, exponent } => {
                writer.constructed(Tag::context(7).constructed(), |writer| {
                    writer.unsigned(Tag::INTEGER, (*width).into());
                    writer.unsigned(Tag::INTEGER, (*exponent).into());
                });
            }
            TypeSpec::OctetString(size) => writer.integer(Tag::context(9), (*size).into()),
            TypeSpec::VisibleString(size) => writer.integer(Tag::context(10), (*size).into()),
            TypeSpec::GeneralizedTime => writer.null(Tag::context(11)),
            TypeSpec::BinaryTime(dated) => writer.boolean(Tag::context(12), *dated),
            TypeSpec::MmsString(size) => writer.integer(Tag::context(16), (*size).into()),
            TypeSpec::Other(tag) => writer.null(*tag),
        }
    }

    fn decode(value: &Tlv<'_>) -> Result<Self, MmsError> {
        let tag = value.tag;
        if tag.class != Class::Context {
            return Err(MmsError::Protocol(format!("no type, but {tag}")));
        }
        let size = |value: &Tlv<'_>| -> Result<u8, MmsError> {
            u8::try_from(value.as_u64()?)
                .map_err(|_| MmsError::Protocol("a number type of impossible size".to_owned()))
        };
        // The one type inside a wrapper.
        let inner = |value: &Tlv<'_>| -> Result<TypeSpec, MmsError> {
            TypeSpec::decode(&value.children()?.read()?)
        };
        Ok(match (tag.number, tag.constructed) {
            (0, true) => TypeSpec::Named(ObjectName::decode_wrapped(value)?),
            (1, true) => {
                let mut fields = value.children()?;
                fields.optional(Tag::context(0))?;
                let count = fields.expect(Tag::context(1))?.as_u32()?;
                let element = inner(&fields.expect(Tag::context(2).constructed())?)?;
                TypeSpec::Array {
                    count,
                    element: Box::new(element),
                }
            }
            (2, true) => {
                let mut fields = value.children()?;
                fields.optional(Tag::context(0))?;
                let mut list = fields.expect(Tag::context(1).constructed())?.children()?;
                let mut components = Vec::new();
                while !list.is_empty() {
                    let mut component = list.expect(Tag::SEQUENCE)?.children()?;
                    let name = component
                        .optional(Tag::context(0))?
                        .map(|name| name.as_str().map(str::to_owned))
                        .transpose()?;
                    let of = inner(&component.expect(Tag::context(1).constructed())?)?;
                    components.push((name, of));
                }
                TypeSpec::Structure(components)
            }
            (3, false) => TypeSpec::Boolean,
            (4, false) => TypeSpec::BitString(value.as_i32()?),
            (5, false) => TypeSpec::Integer(size(value)?),
            (6, false) => TypeSpec::Unsigned(size(value)?),
            (7, true) => {
                let mut fields = value.children()?;
                let width = size(&fields.expect(Tag::INTEGER)?)?;
                let exponent = size(&fields.expect(Tag::INTEGER)?)?;
                TypeSpec::Float { width, exponent }
            }
            (9, false) => TypeSpec::OctetString(value.as_i32()?),
            (10, false) => TypeSpec::VisibleString(value.as_i32()?),
            (11, false) => TypeSpec::GeneralizedTime,
            (12, false) => TypeSpec::BinaryTime(value.as_bool()?),
            (16, false) => TypeSpec::MmsString(value.as_i32()?),
            _ => TypeSpec::Other(tag),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariableAttributes {
    /// Whether the peer lets the variable be removed.
    pub deletable: bool,
    pub type_spec: TypeSpec,
}

pub fn type_request(name: &ObjectName) -> Service {
    Service::constructed(GET_VARIABLE_ACCESS_ATTRIBUTES, |writer| {
        writer.constructed(Tag::context(0).constructed(), |writer| name.encode(writer));
    })
}

pub fn parse_type_request(service: &Service) -> Result<ObjectName, MmsError> {
    let name = service
        .parameters()?
        .expect(Tag::context(0).constructed())?;
    ObjectName::decode_wrapped(&name)
}

pub fn type_response(attributes: &VariableAttributes) -> Service {
    Service::constructed(GET_VARIABLE_ACCESS_ATTRIBUTES, |writer| {
        writer.boolean(Tag::context(0), attributes.deletable);
        writer.constructed(Tag::context(2).constructed(), |writer| {
            attributes.type_spec.encode(writer);
        });
    })
}

pub fn parse_type_response(service: &Service) -> Result<VariableAttributes, MmsError> {
    if !service.constructed {
        return Err(MmsError::Protocol("a type without attributes".to_owned()));
    }
    let mut fields = Reader::with_max_depth(&service.content, TYPE_DEPTH);
    let deletable = fields.expect(Tag::context(0))?.as_bool()?;
    fields.optional(Tag::context(1).constructed())?;
    let description = fields.expect(Tag::context(2).constructed())?;
    let type_spec = TypeSpec::decode(&description.children()?.read()?)?;
    Ok(VariableAttributes {
        deletable,
        type_spec,
    })
}

/// Groups `names` so that each group fits into a request of `room` bytes. A
/// name too long for any group still gets one, and is refused when sent.
fn split(names: &[ObjectName], room: usize) -> Vec<&[ObjectName]> {
    let mut groups = Vec::new();
    let mut rest = names;
    while !rest.is_empty() {
        let mut used = 0;
        let fitting = rest
            .iter()
            .take_while(|name| {
                let mut writer = Writer::new();
                encode_member(&mut writer, name);
                used += writer.len();
                used <= room
            })
            .count();
        let (group, others) = rest.split_at_checked(fitting.max(1)).unwrap_or((rest, &[]));
        groups.push(group);
        rest = others;
    }
    groups
}

/// Whether a smaller request may succeed where this one was refused, such as
/// one whose answer did not fit into a message.
fn halving_may_help(error: &MmsError) -> bool {
    match error {
        MmsError::Service(_) => true,
        MmsError::Rejected(reason) => *reason != RejectReason::UNRECOGNIZED_SERVICE,
        _ => false,
    }
}

/// One result for each variable asked about, or the answer cannot be trusted.
fn matched<T>(results: Vec<T>, wanted: usize) -> Result<Vec<T>, MmsError> {
    if results.len() == wanted {
        Ok(results)
    } else {
        Err(MmsError::Protocol(format!(
            "{} results for {wanted} variables",
            results.len()
        )))
    }
}

impl Handle {
    /// Reads variables, in as many requests as the agreed message size asks
    /// for. There is one result for each name, in order.
    ///
    /// The split goes by the size of the requests; how large an answer will be
    /// is not known beforehand. A request the peer refuses as a whole is halved
    /// and asked again. A single variable it still refuses gets
    /// [`DataAccessError::REFUSED`], so that the others are not lost.
    pub async fn read(&self, names: &[ObjectName]) -> Result<Vec<AccessResult>, MmsError> {
        let room = self.max_message().saturating_sub(REQUEST_OVERHEAD);
        let mut results = Vec::with_capacity(names.len());
        // The next group to ask for is at the end.
        let mut groups = split(names, room);
        groups.reverse();
        let (mut answered, mut refused) = (false, 0);
        while let Some(group) = groups.pop() {
            let request = read_request(&Variables::Each(group.to_vec()));
            match self.request(request).await {
                Ok(answer) => {
                    results.extend(matched(parse_read_response(&answer)?, group.len())?);
                    answered = true;
                }
                Err(error) if halving_may_help(&error) => {
                    if group.len() > 1 {
                        let (first, second) = group.split_at(group.len() / 2);
                        groups.extend([second, first]);
                        continue;
                    }
                    refused += 1;
                    // A peer that gives nothing at all is not asked for every
                    // single variable.
                    if !answered && (refused == GIVE_UP_AFTER || groups.is_empty()) {
                        return Err(error);
                    }
                    results.push(Err(DataAccessError::REFUSED));
                }
                Err(error) => return Err(error),
            }
        }
        Ok(results)
    }

    /// Reads the members of a named variable list.
    pub async fn read_list(&self, list: &ObjectName) -> Result<Vec<AccessResult>, MmsError> {
        let request = read_request(&Variables::List(list.clone()));
        parse_read_response(&self.request(request).await?)
    }

    /// Writes one variable.
    pub async fn write(&self, name: &ObjectName, value: Data) -> Result<WriteResult, MmsError> {
        let mut results = self.write_together(&[(name.clone(), value)]).await?;
        results
            .pop()
            .ok_or_else(|| MmsError::Protocol("a write without a result".to_owned()))
    }

    /// Writes several variables in one request, so that the peer takes them
    /// together. Too many for one message is an error, never a split.
    pub async fn write_together(
        &self,
        values: &[(ObjectName, Data)],
    ) -> Result<Vec<WriteResult>, MmsError> {
        let (names, data): (Vec<_>, Vec<_>) = values.iter().cloned().unzip();
        let request = write_request(&Variables::Each(names), &data);
        let answer = self.request(request).await?;
        matched(parse_write_response(&answer)?, values.len())
    }

    /// Asks what type a variable has.
    pub async fn variable_type(&self, name: &ObjectName) -> Result<VariableAttributes, MmsError> {
        parse_type_response(&self.request(type_request(name)).await?)
    }
}
