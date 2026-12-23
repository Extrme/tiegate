//! The core of the gateway: what a point is, the process image both outputs
//! read, and what feeds it. It knows neither OPC UA nor MQTT.
#![forbid(unsafe_code)]

pub mod config;
pub mod image;
pub mod point;
pub mod synthetic;
