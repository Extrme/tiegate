//! Publish-only MQTT 5 client with a persistent buffer. It subscribes to
//! nothing.
#![forbid(unsafe_code)]

mod buffer;
mod encoding;
mod link;
mod publisher;
mod record;
mod recorder;
mod routes;

pub use gw_core::topic;

pub use buffer::{Buffer, BufferError, Discarded, Kind, Record, Stored};
pub use encoding::{Encoding, Json, Message};
pub use link::{Closed, Delivery, Error, Link, Receipt, Rumqtt, Settings};
pub use publisher::{Options, Publisher, retire};
pub use routes::Routes;
