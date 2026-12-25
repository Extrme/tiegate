//! The web interface that configures the TieGate gateway. It is a service of
//! its own: the gateway runs without it, and the two talk only through the
//! files of the configuration and the exchange folder.
#![forbid(unsafe_code)]

pub mod apply;
pub mod draft;
pub mod edit;
pub mod form;
pub mod list;
pub mod pages;
pub mod random;
pub mod schema;
pub mod screens;
pub mod server;
pub mod sessions;
pub mod settings;
pub mod users;
pub mod versions;
