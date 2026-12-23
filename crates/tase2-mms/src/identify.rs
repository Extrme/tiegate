//! Identify: who the other side says it is. It also serves as a sign of life.

use tase2_ber::{Tag, Writer};

use crate::MmsError;
use crate::pdu::Service;

pub const SERVICE: u32 = 2;

/// Longest text taken from a peer; the rest is cut off.
const MAX_TEXT: usize = 255;

const VENDOR: Tag = Tag::context(0);
const MODEL: Tag = Tag::context(1);
const REVISION: Tag = Tag::context(2);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub vendor: String,
    pub model: String,
    pub revision: String,
}

pub fn request() -> Service {
    Service::primitive(SERVICE, Vec::new())
}

impl Identity {
    pub fn response(&self) -> Service {
        Service::constructed(SERVICE, |writer: &mut Writer| {
            writer.string(VENDOR, &self.vendor);
            writer.string(MODEL, &self.model);
            writer.string(REVISION, &self.revision);
        })
    }

    /// Reads the answer to [`request`].
    pub fn from_response(service: &Service) -> Result<Self, MmsError> {
        if service.number != SERVICE {
            return Err(MmsError::Protocol(format!(
                "identify answered with service {}",
                service.number
            )));
        }
        let mut fields = service.parameters()?;
        let mut text = |tag| -> Result<String, MmsError> {
            let bytes = fields.expect(tag)?.as_bytes()?;
            // The text is only shown, so a stray byte must not fail the call.
            Ok(String::from_utf8_lossy(bytes)
                .chars()
                .take(MAX_TEXT)
                .collect())
        };
        Ok(Self {
            vendor: text(VENDOR)?,
            model: text(MODEL)?,
            revision: text(REVISION)?,
        })
    }
}
