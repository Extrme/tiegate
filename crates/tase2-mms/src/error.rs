use std::fmt;

use tase2_ber::BerError;
use tase2_osi::OsiError;

/// A service error of the peer: which class of problem, and its code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceError {
    pub class: u32,
    pub code: i64,
}

impl ServiceError {
    pub const INITIATE: u32 = 8;

    /// What the class stands for.
    pub fn class_name(self) -> &'static str {
        match self.class {
            0 => "vmd state",
            1 => "application reference",
            2 => "definition",
            3 => "resource",
            4 => "service",
            5 => "service preempted",
            6 => "time resolution",
            7 => "access",
            8 => "initiate",
            9 => "conclude",
            10 => "cancel",
            11 => "file",
            12 => "other",
            _ => "unknown class",
        }
    }
}

impl fmt::Display for ServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} error, code {}", self.class_name(), self.code)
    }
}

/// Why a PDU was rejected: what kind of PDU or fault, and the code for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RejectReason {
    pub kind: u32,
    pub code: i64,
}

impl RejectReason {
    pub const UNRECOGNIZED_SERVICE: RejectReason = RejectReason { kind: 1, code: 1 };
    pub const UNRECOGNIZED_MODIFIER: RejectReason = RejectReason { kind: 1, code: 2 };
    pub const UNKNOWN_PDU_TYPE: RejectReason = RejectReason { kind: 5, code: 0 };
    pub const INVALID_PDU: RejectReason = RejectReason { kind: 5, code: 1 };
    /// A cancel for an invoke id that has nothing running.
    pub const NOTHING_TO_CANCEL: RejectReason = RejectReason { kind: 6, code: 1 };

    fn describe(self) -> &'static str {
        match (self.kind, self.code) {
            (1, 1) => "unrecognized service",
            (1, 2) => "unrecognized modifier",
            (1, 3) => "invalid invoke id",
            (1, 4) => "invalid argument",
            (1, 5) => "invalid modifier",
            (1, 6) => "too many outstanding requests",
            (1, 8) => "request nested too deeply",
            (5, 0) => "unknown PDU type",
            (5, 1) => "invalid PDU",
            (6, 1) => "nothing to cancel",
            _ => "other reason",
        }
    }
}

impl fmt::Display for RejectReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} (reason {}/{})",
            self.describe(),
            self.kind,
            self.code
        )
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MmsError {
    #[error(transparent)]
    Osi(#[from] OsiError),
    #[error("layer=MMS protocol error: {0}")]
    Protocol(String),
    #[error("layer=MMS refused: {0}")]
    Refused(ServiceError),
    #[error("layer=MMS {0}")]
    Service(ServiceError),
    #[error("layer=MMS request rejected: {0}")]
    Rejected(RejectReason),
    #[error("layer=MMS no answer in time")]
    Timeout,
    /// The connection ended while, or before, something waited on it.
    #[error("layer=MMS the connection ended: {0}")]
    Ended(String),
}

impl From<BerError> for MmsError {
    fn from(error: BerError) -> Self {
        MmsError::Protocol(error.to_string())
    }
}
