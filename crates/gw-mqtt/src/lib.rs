//! Publish-only MQTT 5 client with a persistent buffer. It subscribes to
//! nothing.
#![forbid(unsafe_code)]

mod encoding;
mod link;
mod publisher;
pub mod topic;

pub use encoding::{Encoding, Json, Message};
pub use link::{Closed, Delivery, Error, Link, Receipt, Rumqtt, Settings};
pub use publisher::{Publisher, Sequence};
