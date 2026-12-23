//! Read-only OPC UA server over the points of the gateway.
//!
//! A client finds below the Objects folder one folder for each partner, in it
//! one for each domain, and in that one variable for each point. The library
//! behind it, `async-opcua`, does not show in this interface.
#![forbid(unsafe_code)]

mod nodes;
mod server;

pub use nodes::{NAMESPACE, identifier};
pub use server::{Error, Server, Settings};
