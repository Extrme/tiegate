//! BER reader and writer with hard limits (ITU-T X.690).
//!
//! The reader works on a byte slice and copies nothing. It checks every length
//! against the bytes that are left before anything is read or allocated, limits
//! the nesting depth, and returns an error for bad input instead of panicking.
#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(
        clippy::indexing_slicing,
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::arithmetic_side_effects
    )
)]

mod bit_string;
mod error;
mod oid;
mod reader;
mod tag;
mod writer;

pub use bit_string::BitString;
pub use error::{BerError, Result};
pub use oid::Oid;
pub use reader::{DEFAULT_MAX_DEPTH, Reader, Tlv};
pub use tag::{Class, Tag};
pub use writer::Writer;
