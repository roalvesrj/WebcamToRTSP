//! Well-known application paths for configuration, certificates and logs.

use std::path::PathBuf;

use crate::error::ConfigError;

/// Environment variable that overrides the data directory (useful for tests and
/// portable installs).
pub const DATA_DIR_ENV: &str = "WEBCAM2RTSP_DATA_DIR";

/// Returns the application data directory, creating it when needed.
///
/// Defaults to `%APPDATA%\webcam2rtsp` on Windows and
/// `$XDG_CONFIG_HOME/webcam2rtsp` (or `~/.config/webcam2rtsp`) on Linux.
///
/// # Errors
///
/// Returns [`ConfigError`] when the directory cannot be determined or created.
pub fn data_dir() -> Result<PathBuf, ConfigError> {
    let base = dirs::config_dir()
        .ok_or(ConfigError::NoConfigDir)?
        .join("webcam2rtsp");
    let dir = resolve_override(std::env::var_os(DATA_DIR_ENV), &base);
    ensure_dir(&dir)?;
    Ok(dir)
}

/// Path of the TOML configuration file.
///
/// # Errors
///
/// Returns [`ConfigError`] when the data directory is unavailable.
pub fn config_file() -> Result<PathBuf, ConfigError> {
    Ok(data_dir()?.join("config.toml"))
}

/// Directory holding the generated TLS certificate and key.
///
/// # Errors
///
/// Returns [`ConfigError`] when the directory cannot be created.
pub fn tls_dir() -> Result<PathBuf, ConfigError> {
    let dir = data_dir()?.join("tls");
    ensure_dir(&dir)?;
    Ok(dir)
}

/// Directory holding rolling log files.
///
/// # Errors
///
/// Returns [`ConfigError`] when the directory cannot be created.
pub fn log_dir() -> Result<PathBuf, ConfigError> {
    let dir = data_dir()?.join("logs");
    ensure_dir(&dir)?;
    Ok(dir)
}

fn ensure_dir(dir: &PathBuf) -> Result<(), ConfigError> {
    std::fs::create_dir_all(dir).map_err(|source| ConfigError::io(dir, source))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        // Configuration, tokens, TLS keys and logs live here; keep other local
        // users out even if the directory already existed with wider modes.
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|source| ConfigError::io(dir, source))?;
    }
    Ok(())
}

fn resolve_override(
    override_value: Option<std::ffi::OsString>,
    fallback: &std::path::Path,
) -> PathBuf {
    match override_value {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => fallback.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn empty_override_uses_fallback() {
        let fallback = PathBuf::from("fallback");
        assert_eq!(resolve_override(None, &fallback), fallback);
        assert_eq!(resolve_override(Some(OsString::new()), &fallback), fallback);
    }

    #[test]
    fn override_wins() {
        let fallback = PathBuf::from("fallback");
        assert_eq!(
            resolve_override(Some(OsString::from("custom")), &fallback),
            PathBuf::from("custom")
        );
    }
}
