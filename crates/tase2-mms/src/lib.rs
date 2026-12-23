//! MMS (ISO 9506) as far as TASE.2 needs it, on an association of `tase2-osi`.
//!
//! Everything here reads data from the partner's network, so every decoder
//! limits lengths and nesting and returns an error instead of panicking.
#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(
        clippy::indexing_slicing,
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic
    )
)]

pub mod connection;
pub mod data;
mod error;
pub mod identify;
pub mod initiate;
pub mod link;
pub mod name_list;
pub mod partner;
pub mod pdu;
pub mod report;
pub mod variable;
pub mod variable_list;

pub use error::{MmsError, RejectReason, ServiceError};
