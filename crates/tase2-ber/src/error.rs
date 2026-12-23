use crate::Tag;

pub type Result<T> = std::result::Result<T, BerError>;

/// Why a byte sequence could not be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BerError {
    #[error("input ends inside a value")]
    Truncated,
    #[error("length {length} is longer than the {remaining} bytes that remain")]
    LengthOverrun { length: u64, remaining: usize },
    #[error("unsupported length encoding")]
    BadLength,
    #[error("tag number is too large")]
    TagTooLarge,
    #[error("nesting is deeper than {0} levels")]
    TooDeep(u8),
    #[error("expected {expected}, found {found}")]
    UnexpectedTag { expected: Tag, found: Tag },
    #[error("expected {0}, found the end of the data")]
    Missing(Tag),
    #[error("unexpected data after the last value")]
    TrailingData,
    #[error("invalid {0}")]
    InvalidValue(&'static str),
    #[error("{0} is out of range")]
    OutOfRange(&'static str),
}
