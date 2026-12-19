//! Official Rust SDK for Claveso.
#![deny(missing_docs)]

pub mod client;
pub mod connect;
pub mod error;

pub use claveso_protocol as protocol;
pub use client::{Client, ClientBuilder, Cover, PlaybackOptions, TrackStream};
pub use connect::{Connect, ConnectState, ConnectStatus};
pub use error::SdkError;
