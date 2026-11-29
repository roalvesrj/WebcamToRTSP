#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]
//! Platform-neutral domain logic for WebcamToRTSP.
//!
//! This crate intentionally knows nothing about window systems, cameras or
//! sockets. It contains the pieces that must behave identically on Windows and
//! Linux: configuration persistence, stream tokens and the public stream URLs.

#![warn(missing_docs)]

pub mod camera;
pub mod config;
pub mod control;
pub mod error;
pub mod fsutil;
pub mod h264;
pub mod paths;
pub mod slug;
pub mod token;
pub mod url;

pub use camera::{Backend, CameraDescriptor};
pub use config::{AudioCodec, CameraConfig, Config, ServerConfig, VideoCodec, VideoConfig};
pub use control::{ControlDesc, ControlGroup, ControlKind, ControlValue, MenuEntry};
pub use error::ConfigError;
pub use token::StreamToken;
pub use url::StreamEndpoints;
