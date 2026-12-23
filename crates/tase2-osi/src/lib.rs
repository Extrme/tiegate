//! The OSI layers below MMS: TPKT, COTP, Session, Presentation and ACSE.
//!
//! Everything here reads data from the partner's network, so every decoder
//! limits lengths before it allocates and returns an error instead of panicking.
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

pub mod acse;
mod advice;
pub mod association;
pub mod capture;
pub mod cotp;
mod error;
pub mod presentation;
pub mod session;
pub mod tpkt;

pub use error::{Layer, OsiError};
