//! TASE.2 client and the read-only command line tool.
//!
//! Everything here reads data from the partner's network, so every decoder
//! returns an error instead of panicking.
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

pub mod check;
pub mod data_sets;
pub mod point;
pub mod reports;
pub mod session;
pub mod tls;
pub mod transfer_sets;
pub mod transport;
