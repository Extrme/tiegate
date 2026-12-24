//! Read-only OPC UA server over the points of the gateway.
//!
//! A client finds below the Objects folder one folder for each partner, in it
//! one for each domain, and in that one variable for each point, with its
//! property `Quality`. A partner whose status is shown also has a folder
//! `Status`. The library behind it, `async-opcua`, does not show in this
//! interface.
#![forbid(unsafe_code)]

mod diagnostics;
mod nodes;
mod server;
mod users;
mod values;

pub use nodes::{NAMESPACE, identifier};
pub use server::{Error, Server, Settings, check_user_certificates};
