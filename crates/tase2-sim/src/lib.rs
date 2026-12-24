//! A simulated TASE.2 partner, for tests and load runs. It holds the points of a
//! point list, lets a client set up data sets and transfer sets, and reports
//! what a script changes.
//!
//! It speaks through the same protocol crates as the client, so a green test
//! against it can hide an error both have in common. It never replaces a test
//! against an independent peer (T-53).
//!
//! It does what our client asks for and no more: no control, no information
//! messages, one domain's worth of TASE.2 objects.
#![forbid(unsafe_code)]

mod faults;
mod model;
mod server;

pub use faults::Faults;
pub use model::Description;
pub use server::Simulator;
