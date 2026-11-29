//! Camera identity as seen by the application, independent of the OS backend.

use serde::{Deserialize, Serialize};

use crate::slug::slugify_limited;

/// Maximum length of the human-readable part of a camera id.
const MAX_SLUG_LEN: usize = 32;

/// Capture backend that produced a [`CameraDescriptor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    /// Windows Media Foundation.
    MediaFoundation,
    /// Linux Video4Linux2.
    V4l2,
}

impl Backend {
    /// Human-readable backend name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MediaFoundation => "mediafoundation",
            Self::V4l2 => "v4l2",
        }
    }
}

/// A camera found on the system.
///
/// `id` is stable across restarts and is used as the configuration key.
/// `identity` is the platform-provided stable identifier (device instance path,
/// USB serial, or sysfs path) used to derive the id. `path` is the value passed
/// back to the backend when opening the device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CameraDescriptor {
    /// Stable, URL- and TOML-friendly identifier, e.g. `ugreen-camera-2k-1a2b3c4d5e6f7a8b`.
    pub id: String,
    /// Friendly name reported by the device.
    pub name: String,
    /// Platform identifier used to derive [`Self::id`].
    pub identity: String,
    /// Backend-specific device path.
    pub path: String,
    /// Backend that owns [`Self::path`].
    pub backend: Backend,
}

impl CameraDescriptor {
    /// Creates a descriptor, deriving its stable id from the name and identity.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        identity: impl Into<String>,
        path: impl Into<String>,
        backend: Backend,
    ) -> Self {
        let name = name.into();
        let identity = identity.into();
        let id = stable_id(&name, &identity);
        Self {
            id,
            name,
            identity,
            path: path.into(),
            backend,
        }
    }

    /// Recomputes the id; useful after loading a descriptor from disk.
    #[must_use]
    pub fn with_recomputed_id(mut self) -> Self {
        self.id = stable_id(&self.name, &self.identity);
        self
    }
}

/// Builds a stable, readable id from a display name and a long device identity.
///
/// The full 64-bit FNV-1a digest is used. Only new cameras get this key format;
/// entries already present in a configuration file keep the key they were saved
/// under, because cameras are matched by `identity`.
#[must_use]
pub fn stable_id(name: &str, identity: &str) -> String {
    let slug = slugify_limited(name, MAX_SLUG_LEN, "camera");
    let suffix = fnv1a64(identity.as_bytes());
    format!("{slug}-{suffix:016x}")
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_is_readable_and_stable() {
        let id = stable_id("UGREEN Camera 2K", r"\\?\usb#vid_1bcf&pid_2c99#123");
        assert!(id.starts_with("ugreen-camera-2k-"));
        assert_eq!(id.len(), "ugreen-camera-2k-".len() + 16);
        assert_eq!(
            id,
            stable_id("UGREEN Camera 2K", r"\\?\usb#vid_1bcf&pid_2c99#123")
        );
    }

    #[test]
    fn different_devices_get_different_ids() {
        assert_ne!(
            stable_id("Camera", "/dev/video0"),
            stable_id("Camera", "/dev/video2")
        );
    }

    #[test]
    fn slug_handles_accents_and_symbols() {
        assert!(stable_id("Câmera USB (frontal)", "x").starts_with("c-mera-usb-frontal-"));
    }

    #[test]
    fn empty_name_falls_back_to_camera() {
        assert!(stable_id("", "x").starts_with("camera-"));
    }

    #[test]
    fn slug_is_never_empty_or_too_long() {
        let id = stable_id("a---b", "x");
        assert!(id.starts_with("a-b-"));
        let long = stable_id(&"x".repeat(100), "y");
        assert_eq!(long.len(), MAX_SLUG_LEN + 1 + 16);
    }
}
