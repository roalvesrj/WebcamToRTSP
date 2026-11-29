//! Persistent configuration.
//!
//! The file is intentionally human-editable. Tokens are stored next to the
//! camera entry so URLs stay stable across restarts; the file is written with
//! owner-only permissions on Unix.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::camera::CameraDescriptor;
use crate::error::ConfigError;
use crate::fsutil::atomic_write_private;
use crate::token::StreamToken;

/// Result of registering a discovered camera.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpsertOutcome {
    /// Configuration key of the camera.
    pub id: String,
    /// Whether the stored document changed and needs to be saved.
    pub changed: bool,
}

/// Configuration schema version understood by this build.
pub const CONFIG_VERSION: u32 = 1;

/// Default plain RTSP port.
pub const DEFAULT_RTSP_PORT: u16 = 7440;
/// Default RTSPS port, matching the UniFi Protect convention.
pub const DEFAULT_RTSPS_PORT: u16 = 7441;
/// Default loopback dashboard port.
pub const DEFAULT_DASHBOARD_PORT: u16 = 8787;

/// Root configuration document.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Schema version; future migrations use this field.
    pub version: u32,
    /// Listener settings shared by all cameras.
    pub server: ServerConfig,
    /// Cameras keyed by their stable id.
    pub cameras: BTreeMap<String, CameraConfig>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            server: ServerConfig::default(),
            cameras: BTreeMap::new(),
        }
    }
}

/// Network and transport settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    /// Address the RTSP servers bind to.
    pub bind: IpAddr,
    /// Plain RTSP port.
    pub rtsp_port: u16,
    /// RTSPS port.
    pub rtsps_port: u16,
    /// Loopback HTTP dashboard port. Bound to 127.0.0.1 only.
    pub dashboard_port: u16,
    /// Address printed in URLs. When absent, the first non-loopback IPv4
    /// address is used.
    pub advertise: Option<IpAddr>,
    /// Offer SRTP (SDES) on RTSPS sessions and add `?enableSrtp` to URLs.
    pub srtp: bool,
    /// Start the RTSPS listener with a generated self-signed certificate.
    pub tls: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            rtsp_port: DEFAULT_RTSP_PORT,
            rtsps_port: DEFAULT_RTSPS_PORT,
            dashboard_port: DEFAULT_DASHBOARD_PORT,
            advertise: None,
            srtp: true,
            tls: true,
        }
    }
}

/// Video pipeline settings for one camera.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoConfig {
    /// Requested width in pixels (must be even).
    pub width: u32,
    /// Requested height in pixels (must be even).
    pub height: u32,
    /// Requested frame rate.
    pub fps: u32,
    /// Target bitrate in kbit/s.
    pub bitrate_kbps: u32,
    /// Keyframe interval in seconds.
    pub gop_seconds: u32,
    /// Codec strategy.
    pub codec: VideoCodec,
}

impl Default for VideoConfig {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            fps: 30,
            bitrate_kbps: 2500,
            gop_seconds: 2,
            codec: VideoCodec::Auto,
        }
    }
}

/// How the video track is produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodec {
    /// Pass through native H.264 when the camera offers it, otherwise encode.
    Auto,
    /// Always decode/convert and encode H.264.
    H264,
    /// Require native H.264 from the camera; fail when unavailable.
    Copy,
}

/// Audio pipeline settings for one camera.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    /// Whether an audio track is published.
    pub enabled: bool,
    /// Input device name. `None` selects the camera's own microphone when it
    /// can be matched by name; it deliberately does not fall back to the
    /// system default. Use `"default"` to opt into the desktop microphone.
    pub device: Option<String>,
    /// Audio codec.
    pub codec: AudioCodec,
    /// Target bitrate in kbit/s. Reserved: PCMU is fixed at 64 kbit/s.
    pub bitrate_kbps: u32,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            device: None,
            codec: AudioCodec::Pcmu,
            bitrate_kbps: 64,
        }
    }
}

/// Audio codecs supported on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioCodec {
    /// G.711 µ-law at 8 kHz, the most widely supported RTSP audio codec.
    Pcmu,
}

/// Per-camera configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CameraConfig {
    /// Friendly name shown in the tray and dashboard.
    pub name: String,
    /// Platform identity used to re-match the device after a restart.
    pub identity: String,
    /// Whether the camera is published.
    pub enabled: bool,
    /// Capability token embedded in the URL.
    pub token: StreamToken,
    /// Video settings.
    #[serde(default)]
    pub video: VideoConfig,
    /// Audio settings.
    #[serde(default)]
    pub audio: AudioConfig,
    /// Last applied control values, keyed by [`crate::control::ControlDesc::id`].
    #[serde(default)]
    pub controls: BTreeMap<String, i64>,
}

impl CameraConfig {
    /// Creates a configuration entry with a fresh token.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Invalid`] if the OS random number generator fails.
    pub fn from_descriptor(descriptor: &CameraDescriptor) -> Result<Self, ConfigError> {
        let token =
            StreamToken::generate().map_err(|error| ConfigError::Invalid(error.to_string()))?;
        Ok(Self {
            name: descriptor.name.clone(),
            identity: descriptor.identity.clone(),
            enabled: true,
            token,
            video: VideoConfig::default(),
            audio: AudioConfig::default(),
            controls: BTreeMap::new(),
        })
    }
}

impl Config {
    /// Loads a configuration file.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] when the file exists but cannot be read, parsed
    /// or validated.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::io(path, source))?;
        let config: Self = toml::from_str(&text).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        })?;
        config.validate()?;
        Ok(config)
    }

    /// Loads a configuration file, creating a default one when it is missing.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] when the file cannot be read, parsed, validated
    /// or the new default cannot be written.
    pub fn load_or_create(path: &Path) -> Result<Self, ConfigError> {
        match Self::load(path) {
            Ok(config) => {
                restrict_permissions(path);
                Ok(config)
            }
            Err(ConfigError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                let config = Self::default();
                config.save(path)?;
                Ok(config)
            }
            Err(error) => Err(error),
        }
    }

    /// Serializes and atomically replaces the configuration file.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] when validation or any filesystem operation fails.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        self.validate()?;
        let text = toml::to_string_pretty(self)?;
        atomic_write_private(path, text.as_bytes())
    }

    /// Adds a newly discovered camera.
    ///
    /// Matching happens by device identity, not by name, so renaming a camera
    /// keeps its token and configuration key. Returns the key that should be
    /// used to refer to the camera.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Invalid`] when no token can be generated.
    pub fn upsert_camera(
        &mut self,
        descriptor: &CameraDescriptor,
    ) -> Result<UpsertOutcome, ConfigError> {
        if let Some((id, existing)) = self
            .cameras
            .iter_mut()
            .find(|(_, camera)| camera.identity == descriptor.identity)
        {
            let changed = existing.name != descriptor.name;
            if changed {
                existing.name.clone_from(&descriptor.name);
            }
            return Ok(UpsertOutcome {
                id: id.clone(),
                changed,
            });
        }

        let camera = CameraConfig::from_descriptor(descriptor)?;
        let id = self.unique_key(&descriptor.id);
        self.cameras.insert(id.clone(), camera);
        Ok(UpsertOutcome { id, changed: true })
    }

    /// Returns the configuration key for a device identity, if registered.
    #[must_use]
    pub fn key_for_identity(&self, identity: &str) -> Option<&str> {
        self.cameras
            .iter()
            .find(|(_, camera)| camera.identity == identity)
            .map(|(id, _)| id.as_str())
    }

    fn unique_key(&self, base: &str) -> String {
        if !self.cameras.contains_key(base) {
            return base.to_owned();
        }
        let mut suffix = 2_u32;
        loop {
            let candidate = format!("{base}-{suffix}");
            if !self.cameras.contains_key(&candidate) {
                return candidate;
            }
            suffix += 1;
        }
    }

    /// Checks cross-field invariants.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Invalid`] with a human-readable reason.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.version != CONFIG_VERSION {
            return Err(ConfigError::Invalid(format!(
                "unsupported config version {} (expected {CONFIG_VERSION})",
                self.version
            )));
        }

        let server = &self.server;
        for (name, port) in [
            ("rtsp_port", server.rtsp_port),
            ("rtsps_port", server.rtsps_port),
            ("dashboard_port", server.dashboard_port),
        ] {
            if port == 0 {
                return Err(ConfigError::Invalid(format!("{name} must not be zero")));
            }
        }
        if server.rtsp_port == server.rtsps_port
            || server.rtsp_port == server.dashboard_port
            || server.rtsps_port == server.dashboard_port
        {
            return Err(ConfigError::Invalid(
                "rtsp_port, rtsps_port and dashboard_port must be distinct".to_owned(),
            ));
        }

        let mut tokens = BTreeSet::new();
        let mut identities = BTreeSet::new();
        for (id, camera) in &self.cameras {
            if camera.name.trim().is_empty() {
                return Err(ConfigError::Invalid(format!("camera {id}: name is empty")));
            }
            if camera.identity.trim().is_empty() {
                return Err(ConfigError::Invalid(format!(
                    "camera {id}: identity is empty"
                )));
            }
            if !identities.insert(camera.identity.as_str()) {
                return Err(ConfigError::Invalid(format!(
                    "camera {id}: duplicate identity; two entries point to the same device"
                )));
            }
            if !tokens.insert(camera.token.as_str()) {
                return Err(ConfigError::Invalid(format!(
                    "camera {id}: duplicate token; every camera needs a unique token"
                )));
            }

            let video = &camera.video;
            if video.width == 0
                || video.height == 0
                || !video.width.is_multiple_of(2)
                || !video.height.is_multiple_of(2)
            {
                return Err(ConfigError::Invalid(format!(
                    "camera {id}: width and height must be non-zero even numbers"
                )));
            }
            if video.width > 7680 || video.height > 4320 {
                return Err(ConfigError::Invalid(format!(
                    "camera {id}: resolution above 8K is not supported"
                )));
            }
            if !(1..=120).contains(&video.fps) {
                return Err(ConfigError::Invalid(format!(
                    "camera {id}: fps must be between 1 and 120"
                )));
            }
            if !(100..=50_000).contains(&video.bitrate_kbps) {
                return Err(ConfigError::Invalid(format!(
                    "camera {id}: bitrate_kbps must be between 100 and 50000"
                )));
            }
            if !(1..=10).contains(&video.gop_seconds) {
                return Err(ConfigError::Invalid(format!(
                    "camera {id}: gop_seconds must be between 1 and 10"
                )));
            }
        }

        Ok(())
    }
}

/// Best-effort tightening of an existing configuration file.
///
/// Older builds and hand-edited files may be world-readable. The file holds
/// capability tokens, so the daemon path fixes the mode on load even when the
/// document itself does not need to be rewritten.
#[cfg(unix)]
fn restrict_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera::Backend;

    fn temp_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "webcam2rtsp-test-{}-{name}.toml",
            std::process::id()
        ))
    }

    fn descriptor(name: &str, identity: &str) -> CameraDescriptor {
        CameraDescriptor::new(name, identity, "/dev/video0", Backend::V4l2)
    }

    #[test]
    fn default_config_is_valid() {
        Config::default()
            .validate()
            .expect("defaults must be valid");
    }

    #[test]
    fn upsert_keeps_token_and_updates_name() {
        let mut config = Config::default();
        let first = descriptor("Camera", "a");
        let outcome = config.upsert_camera(&first).expect("upsert");
        assert!(outcome.changed);
        let token = config.cameras[&outcome.id].token.clone();

        let renamed = descriptor("Camera (new name)", "a");
        let outcome2 = config.upsert_camera(&renamed).expect("upsert");
        assert_eq!(outcome2.id, outcome.id);
        assert!(outcome2.changed);
        assert_eq!(config.cameras.len(), 1);
        assert_eq!(config.cameras[&outcome.id].token, token);
        assert_eq!(config.cameras[&outcome.id].name, "Camera (new name)");
    }

    #[test]
    fn save_and_load_roundtrip() {
        let path = temp_path("roundtrip");
        let mut config = Config::default();
        let outcome = config
            .upsert_camera(&descriptor("Camera", "a"))
            .expect("upsert");
        config.save(&path).expect("save");
        let loaded = Config::load(&path).expect("load");
        assert_eq!(loaded.cameras.len(), 1);
        assert_eq!(
            loaded.cameras[&outcome.id].token,
            config.cameras[&outcome.id].token
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn load_or_create_writes_default_file() {
        let path = temp_path("create");
        let _ = std::fs::remove_file(&path);
        let config = Config::load_or_create(&path).expect("create");
        assert_eq!(config.version, CONFIG_VERSION);
        assert!(path.exists());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn rejects_odd_dimensions() {
        let mut config = Config::default();
        let outcome = config
            .upsert_camera(&descriptor("Camera", "a"))
            .expect("upsert");
        if let Some(entry) = config.cameras.get_mut(&outcome.id) {
            entry.video.width = 1279;
        }
        assert!(config.validate().is_err());
    }

    #[test]
    fn rejects_duplicate_tokens() {
        let mut config = Config::default();
        let a = config
            .upsert_camera(&descriptor("Camera A", "a"))
            .expect("a");
        let b = config
            .upsert_camera(&descriptor("Camera B", "b"))
            .expect("b");
        let token = config.cameras[&a.id].token.clone();
        config.cameras.get_mut(&b.id).expect("b exists").token = token;
        assert!(config.validate().is_err());
    }

    #[test]
    fn rejects_duplicate_identities() {
        let mut config = Config::default();
        let a = config
            .upsert_camera(&descriptor("Camera A", "a"))
            .expect("a");
        let b = config
            .upsert_camera(&descriptor("Camera B", "b"))
            .expect("b");
        config.cameras.get_mut(&b.id).expect("b exists").identity = "a".to_owned();
        assert!(config.validate().is_err());
        assert!(config.cameras.contains_key(&a.id));
    }

    #[test]
    fn rejects_colliding_ports() {
        let mut config = Config::default();
        config.server.rtsp_port = config.server.rtsps_port;
        assert!(config.validate().is_err());
    }

    #[test]
    fn rejects_unsupported_audio_codecs() {
        let text = "\
version = 1

[cameras.camera]
name = \"Camera\"
identity = \"identity\"
enabled = true
token = \"aaaaaaaa\"

[cameras.camera.audio]
codec = \"opus\"
";
        assert!(toml::from_str::<Config>(text).is_err());
    }

    #[test]
    fn accepts_pcmu() {
        let text = "\
version = 1

[cameras.camera]
name = \"Camera\"
identity = \"identity\"
enabled = true
token = \"aaaaaaaa\"

[cameras.camera.audio]
codec = \"pcmu\"
";
        let config: Config = toml::from_str(text).expect("pcmu must be accepted");
        assert_eq!(config.cameras["camera"].audio.codec, AudioCodec::Pcmu);
    }

    #[cfg(unix)]
    #[test]
    fn load_or_create_tightens_existing_permissions() {
        use std::os::unix::fs::PermissionsExt as _;

        let path = temp_path("permissions");
        let mut config = Config::default();
        config
            .upsert_camera(&descriptor("Camera", "a"))
            .expect("upsert");
        config.save(&path).expect("save");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");

        let loaded = Config::load_or_create(&path).expect("load");
        assert_eq!(loaded.cameras.len(), 1);
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_file(path);
    }
}
