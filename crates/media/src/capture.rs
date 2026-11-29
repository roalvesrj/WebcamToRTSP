//! Platform-independent capture interface.

use webcam2rtsp_core::{CameraDescriptor, ControlDesc, ControlValue};

use crate::error::Result;
use crate::frame::{FrameFormat, VideoFrame};

/// Requested capture parameters. Backends negotiate the closest supported
/// format and report the actual geometry through [`VideoSource`].
#[derive(Debug, Clone)]
pub struct CameraOptions {
    /// Desired width in pixels.
    pub width: u32,
    /// Desired height in pixels.
    pub height: u32,
    /// Desired frame rate.
    pub fps: u32,
    /// Ask the backend for native H.264 passthrough when available.
    pub prefer_native_h264: bool,
}

impl Default for CameraOptions {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            fps: 30,
            prefer_native_h264: false,
        }
    }
}

/// A camera opened for capture.
///
/// Implementations are used from a dedicated blocking thread, never from the
/// async runtime.
pub trait VideoSource {
    /// Descriptor this source was opened from.
    fn descriptor(&self) -> &CameraDescriptor;

    /// Format of frames returned by [`VideoSource::read_frame`].
    fn format(&self) -> FrameFormat;

    /// Negotiated frame size.
    fn size(&self) -> (u32, u32);

    /// Negotiated frame rate, when the backend knows it.
    fn frame_rate(&self) -> u32 {
        30
    }

    /// Blocks until the next frame is available.
    ///
    /// Returns `Ok(None)` at end of stream. A camera that was unplugged
    /// normally yields an error.
    ///
    /// # Errors
    ///
    /// Returns a [`crate::error::MediaError`] when the device or conversion
    /// fails.
    fn read_frame(&mut self) -> Result<Option<VideoFrame>>;

    /// Enumerates controls advertised by the device.
    ///
    /// # Errors
    ///
    /// Backend-specific failures are reported as [`crate::error::MediaError`].
    fn controls(&mut self) -> Result<Vec<ControlDesc>>;

    /// Applies a control value.
    ///
    /// # Errors
    ///
    /// Returns [`crate::error::MediaError::Control`] for unknown ids or values
    /// rejected by the device.
    fn set_control(&mut self, id: &str, value: ControlValue) -> Result<()>;
}

/// Lists cameras currently attached to the machine.
///
/// # Errors
///
/// Returns a backend-specific error when enumeration fails.
pub fn enumerate_cameras() -> Result<Vec<CameraDescriptor>> {
    platform::enumerate_cameras()
}

/// Opens a camera for capture.
///
/// # Errors
///
/// Returns [`crate::error::MediaError::NotFound`] when the device disappeared,
/// or a backend-specific error when it cannot be opened.
pub fn open_camera(
    descriptor: &CameraDescriptor,
    options: &CameraOptions,
) -> Result<Box<dyn VideoSource>> {
    platform::open_camera(descriptor, options)
}

#[cfg(windows)]
use windows_impl as platform;

#[cfg(target_os = "linux")]
use linux_impl as platform;

#[cfg(windows)]
#[path = "windows.rs"]
mod windows_impl;

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod linux_impl;

#[cfg(not(any(windows, target_os = "linux")))]
compile_error!("webcam2rtsp supports Windows and Linux only");
