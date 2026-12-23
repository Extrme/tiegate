//! Initiate: what both sides can do, and the limits they agree on.

use tase2_ber::{BitString, Reader, Tag, Writer};

use crate::MmsError;

/// Positions in the list of supported services, for those TieGate uses.
pub mod service {
    pub const GET_NAME_LIST: usize = 1;
    pub const IDENTIFY: usize = 2;
    pub const READ: usize = 4;
    pub const WRITE: usize = 5;
    pub const GET_VARIABLE_ACCESS_ATTRIBUTES: usize = 6;
    pub const DEFINE_NAMED_VARIABLE_LIST: usize = 11;
    pub const GET_NAMED_VARIABLE_LIST_ATTRIBUTES: usize = 12;
    pub const DELETE_NAMED_VARIABLE_LIST: usize = 13;
    pub const INFORMATION_REPORT: usize = 79;
    pub const CONCLUDE: usize = 83;
    /// How many positions the list has.
    pub const COUNT: usize = 85;
}

/// Positions in the list of parameter support options, for those TieGate uses.
pub mod parameter {
    pub const ARRAYS: usize = 0;
    pub const STRUCTURES: usize = 1;
    pub const NAMED_VARIABLES: usize = 2;
    pub const ALTERNATE_ACCESS: usize = 3;
    pub const VARIABLE_LISTS: usize = 7;
    /// How many positions the list has.
    pub const COUNT: usize = 11;
}

/// TieGate never asks for, and never takes, messages larger than this.
pub const LARGEST_MESSAGE: usize = 64 * 1024;

/// The MMS protocol version.
const VERSION: u16 = 1;
const PARAMETERS: [usize; 5] = [
    parameter::ARRAYS,
    parameter::STRUCTURES,
    parameter::NAMED_VARIABLES,
    parameter::ALTERNATE_ACCESS,
    parameter::VARIABLE_LISTS,
];
/// A peer that cannot take messages of this size is of no use to us.
const SMALLEST_MESSAGE: i64 = 1024;

const LOCAL_DETAIL: Tag = Tag::context(0);
const OUTSTANDING_CALLING: Tag = Tag::context(1);
const OUTSTANDING_CALLED: Tag = Tag::context(2);
const NESTING_LEVEL: Tag = Tag::context(3);
const DETAIL: Tag = Tag::context(4).constructed();
const VERSION_NUMBER: Tag = Tag::context(0);
const PARAMETER_CBB: Tag = Tag::context(1);
const SERVICES: Tag = Tag::context(2);

/// The limits we want. Values outside what we work with are brought back into
/// range: see [`LARGEST_MESSAGE`], and the numbers have to fit their fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Largest MMS message.
    pub max_message: usize,
    /// Requests that may wait for an answer at the same time, per direction.
    pub max_outstanding: u16,
    /// How deeply data may be nested.
    pub nesting: u8,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_message: LARGEST_MESSAGE,
            max_outstanding: 5,
            nesting: 10,
        }
    }
}

impl Limits {
    pub(crate) fn capped(&self) -> Limits {
        Limits {
            max_message: self.max_message.min(LARGEST_MESSAGE),
            max_outstanding: self.max_outstanding.min(i16::MAX.unsigned_abs()),
            nesting: self.nesting.min(i8::MAX.unsigned_abs()),
        }
    }
}

/// The limits both sides agreed on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Negotiated {
    pub max_message: usize,
    /// Requests of ours that may wait for an answer at the same time.
    pub max_outstanding: u16,
    /// The same for requests of the peer.
    pub max_outstanding_peer: u16,
    pub nesting: u8,
    /// What both sides support, see [`parameter`].
    pub parameters: BitString<'static>,
    /// The services the peer says it offers, see [`service`].
    pub peer_services: BitString<'static>,
}

/// The content of an initiate request or response, which look alike.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Initiate {
    pub max_message: Option<i64>,
    pub max_outstanding_calling: u16,
    pub max_outstanding_called: u16,
    pub nesting: Option<u8>,
    pub version: u16,
    pub parameters: BitString<'static>,
    pub services: BitString<'static>,
}

fn bits(length: usize, set: &[usize]) -> BitString<'static> {
    let mut bits = BitString::zeros(length);
    for &position in set {
        bits.set(position, true);
    }
    bits
}

fn offered(max_message: i64, calling: u16, called: u16, nesting: u8) -> Initiate {
    use service::*;
    Initiate {
        max_message: Some(max_message),
        max_outstanding_calling: calling,
        max_outstanding_called: called,
        nesting: Some(nesting),
        version: VERSION,
        parameters: bits(parameter::COUNT, &PARAMETERS),
        services: bits(
            COUNT,
            &[
                GET_NAME_LIST,
                IDENTIFY,
                READ,
                WRITE,
                GET_VARIABLE_ACCESS_ATTRIBUTES,
                DEFINE_NAMED_VARIABLE_LIST,
                GET_NAMED_VARIABLE_LIST_ATTRIBUTES,
                DELETE_NAMED_VARIABLE_LIST,
                INFORMATION_REPORT,
                CONCLUDE,
            ],
        ),
    }
}

fn size(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// The parameter options both lists name.
fn common(ours: &BitString<'_>, theirs: &BitString<'_>) -> BitString<'static> {
    let mut common = BitString::zeros(parameter::COUNT);
    for position in 0..parameter::COUNT {
        common.set(position, ours.get(position) && theirs.get(position));
    }
    common
}

/// The message size to use when the peer names `theirs` and we allow `ours`.
fn message_size(theirs: Option<i64>, ours: usize) -> Result<usize, MmsError> {
    let Some(theirs) = theirs else {
        return Ok(ours);
    };
    if theirs < SMALLEST_MESSAGE {
        return Err(MmsError::Protocol(format!(
            "the peer limits messages to {theirs} bytes, too few to work with"
        )));
    }
    Ok(usize::try_from(theirs).unwrap_or(ours).min(ours))
}

impl Initiate {
    /// Our proposal as the side that starts the association.
    pub fn propose(limits: &Limits) -> Self {
        let limits = limits.capped();
        offered(
            size(limits.max_message),
            limits.max_outstanding,
            limits.max_outstanding,
            limits.nesting,
        )
    }

    /// Our answer to the request of a peer that starts the association, and
    /// what holds from then on.
    pub fn answer(&self, limits: &Limits) -> Result<(Initiate, Negotiated), MmsError> {
        if self.version < VERSION {
            return Err(MmsError::Protocol(format!(
                "the peer proposes MMS version {}",
                self.version
            )));
        }
        let limits = limits.capped();
        let max_message = message_size(self.max_message, limits.max_message)?;
        // We never answer with more than was proposed, even if that is nothing:
        // the peer then only answers us.
        let theirs = self.max_outstanding_calling.min(limits.max_outstanding);
        let ours = self.max_outstanding_called.min(limits.max_outstanding);
        if ours == 0 {
            return Err(MmsError::Protocol(
                "the peer allows us no requests".to_owned(),
            ));
        }
        let nesting = self.nesting.unwrap_or(limits.nesting).min(limits.nesting);
        let mut response = offered(size(max_message), theirs, ours, nesting);
        response.parameters = common(&response.parameters, &self.parameters);
        let negotiated = Negotiated {
            max_message,
            max_outstanding: ours,
            max_outstanding_peer: theirs,
            nesting,
            parameters: response.parameters.clone(),
            peer_services: self.services.clone(),
        };
        Ok((response, negotiated))
    }

    /// What holds after the peer answered our proposal `self`.
    pub fn agree(&self, response: &Initiate, limits: &Limits) -> Result<Negotiated, MmsError> {
        if response.version != VERSION {
            return Err(MmsError::Protocol(format!(
                "the peer answers with MMS version {}",
                response.version
            )));
        }
        let ours = response
            .max_outstanding_calling
            .min(self.max_outstanding_calling);
        if ours == 0 {
            return Err(MmsError::Protocol(
                "the peer allows us no requests".to_owned(),
            ));
        }
        let limits = limits.capped();
        Ok(Negotiated {
            max_message: message_size(response.max_message, limits.max_message)?,
            max_outstanding: ours,
            max_outstanding_peer: response
                .max_outstanding_called
                .min(self.max_outstanding_called),
            nesting: response
                .nesting
                .unwrap_or(limits.nesting)
                .min(limits.nesting),
            parameters: common(&self.parameters, &response.parameters),
            peer_services: response.services.clone(),
        })
    }

    /// Writes the content of the PDU.
    pub(crate) fn encode(&self, writer: &mut Writer) {
        if let Some(max_message) = self.max_message {
            writer.integer(LOCAL_DETAIL, max_message);
        }
        writer.unsigned(OUTSTANDING_CALLING, self.max_outstanding_calling.into());
        writer.unsigned(OUTSTANDING_CALLED, self.max_outstanding_called.into());
        if let Some(nesting) = self.nesting {
            writer.unsigned(NESTING_LEVEL, nesting.into());
        }
        writer.constructed(DETAIL, |writer| {
            writer.unsigned(VERSION_NUMBER, self.version.into());
            writer.bit_string(PARAMETER_CBB, &self.parameters);
            writer.bit_string(SERVICES, &self.services);
        });
    }

    /// Reads the content of the PDU. Fields we do not know are skipped.
    pub(crate) fn decode(mut reader: Reader<'_>) -> Result<Self, MmsError> {
        fn count(value: i64, what: &str) -> Result<u16, MmsError> {
            u16::try_from(value).map_err(|_| MmsError::Protocol(format!("{what} is {value}")))
        }

        let max_message = reader
            .optional(LOCAL_DETAIL)?
            .map(|value| value.as_i64())
            .transpose()?;
        let calling = reader.expect(OUTSTANDING_CALLING)?.as_i64()?;
        let called = reader.expect(OUTSTANDING_CALLED)?.as_i64()?;
        let nesting = reader
            .optional(NESTING_LEVEL)?
            .map(|value| value.as_i64())
            .transpose()?
            // More than 255 levels is more than we will ever use.
            .map(|value| u8::try_from(value).unwrap_or(u8::MAX));
        let mut detail = reader.expect(DETAIL)?.children()?;
        let version = detail.expect(VERSION_NUMBER)?.as_i64()?;
        let parameters = detail.expect(PARAMETER_CBB)?.as_bit_string()?.into_owned();
        let services = detail.expect(SERVICES)?.as_bit_string()?.into_owned();
        Ok(Self {
            max_message,
            max_outstanding_calling: count(calling, "the number of outstanding requests")?,
            max_outstanding_called: count(called, "the number of outstanding requests")?,
            nesting,
            version: count(version, "the version")?,
            parameters,
            services,
        })
    }
}
