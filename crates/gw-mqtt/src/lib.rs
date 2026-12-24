//! Publish-only MQTT 5 client with a persistent buffer.
#![forbid(unsafe_code)]

mod encoding;
pub mod topic;

pub use encoding::{Encoding, Json, Message};
