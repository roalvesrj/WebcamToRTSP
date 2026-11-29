#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]
//! Native camera capture and encoding.
//!
//! The public API is platform-neutral. Media Foundation is used on Windows and
//! V4L2 on Linux; H.264 encoding is done by OpenH264 on both platforms.

#![warn(missing_docs)]

#[cfg(windows)]
#[path = "windows_controls.rs"]
mod windows_controls;

pub mod audio;
mod capture;
mod encoder;
mod error;
mod frame;

pub use webcam2rtsp_core::h264;

pub use audio::{AudioPacket, AudioSource, PCMU_SAMPLE_RATE, linear_to_ulaw, list_input_devices};
pub use capture::{CameraOptions, VideoSource, enumerate_cameras, open_camera};
pub use encoder::{EncodedVideoFrame, OpenH264Encoder, VideoEncoder};
pub use error::MediaError;
pub use frame::{FrameFormat, I420Frame, VideoFrame};
