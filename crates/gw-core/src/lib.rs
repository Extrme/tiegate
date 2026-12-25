//! The core of the gateway: what a point is, the process image both outputs
//! read, what feeds it, and the status of each partner connection. It knows
//! neither OPC UA nor MQTT.
#![forbid(unsafe_code)]

pub mod clock;
pub mod config;
pub mod exchange;
pub mod feed;
pub mod image;
pub mod point;
pub mod status;
pub mod synthetic;
pub mod topic;
