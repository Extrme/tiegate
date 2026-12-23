use std::fmt;

use crate::tpkt::TpktError;

/// The protocol layer an error comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layer {
    Tpkt,
    Cotp,
    Session,
    Presentation,
    Acse,
}

impl fmt::Display for Layer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Layer::Tpkt => "TPKT",
            Layer::Cotp => "COTP",
            Layer::Session => "Session",
            Layer::Presentation => "Presentation",
            Layer::Acse => "ACSE",
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum OsiError {
    #[error("layer=TPKT {0}")]
    Tpkt(#[from] TpktError),
    #[error("layer={layer} refused: {reason}")]
    Refused { layer: Layer, reason: String },
    /// Refused by ACSE, with an answer of the layer above attached that says
    /// more.
    #[error("layer=ACSE refused: {reason}")]
    Rejected { reason: String, response: Vec<u8> },
    #[error("layer={layer} protocol error: {detail}")]
    Protocol { layer: Layer, detail: String },
    #[error("layer={layer} aborted: {detail}")]
    Aborted { layer: Layer, detail: String },
    #[error("layer={layer} message exceeds the limit of {limit} bytes")]
    TooLarge { layer: Layer, limit: usize },
    #[error("connection closed by the peer")]
    Closed,
}

impl OsiError {
    pub(crate) fn protocol(layer: Layer, detail: impl Into<String>) -> Self {
        OsiError::Protocol {
            layer,
            detail: detail.into(),
        }
    }
}

impl From<std::io::Error> for OsiError {
    fn from(error: std::io::Error) -> Self {
        OsiError::Tpkt(TpktError::Io(error))
    }
}
