//! Private file helpers shared by the configuration and TLS writers.
//!
//! Secrets (capability tokens and the TLS private key) live in these files.
//! Writes are atomic, never follow an existing symlink, and are restricted to
//! the owner on Unix even when a stale temporary file already exists.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::Path;

use crate::error::ConfigError;

/// Atomically replaces `path` with `bytes` using a private temporary file.
///
/// The temporary file is created with `create_new` (so a symlink or a leftover
/// file cannot be reused), gets owner-only permissions on Unix, is flushed to
/// disk and then renamed over the destination.
///
/// # Errors
///
/// Returns [`ConfigError::Io`] when the directory cannot be created, the
/// temporary file cannot be written or the rename fails.
pub fn atomic_write_private(path: &Path, bytes: &[u8]) -> Result<(), ConfigError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|source| ConfigError::io(parent, source))?;

    let file_name = path
        .file_name()
        .map_or_else(|| "file".into(), |name| name.to_string_lossy());
    let mut last_error = None;

    for _ in 0..8 {
        let temporary = parent.join(format!(".{file_name}.{}.tmp", unique_suffix()));
        match write_new_private(&temporary, bytes) {
            Ok(()) => {
                return match fs::rename(&temporary, path) {
                    Ok(()) => {
                        sync_directory(parent);
                        Ok(())
                    }
                    Err(source) => {
                        let _ = fs::remove_file(&temporary);
                        Err(ConfigError::io(path, source))
                    }
                };
            }
            Err(ConfigError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::AlreadyExists =>
            {
                last_error = Some(ConfigError::io(&temporary, source));
            }
            Err(error) => return Err(error),
        }
    }

    Err(last_error.unwrap_or_else(|| {
        ConfigError::Invalid("could not create a unique temporary file".to_owned())
    }))
}

fn write_new_private(path: &Path, bytes: &[u8]) -> Result<(), ConfigError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }

    let mut file = options
        .open(path)
        .map_err(|source| ConfigError::io(path, source))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        // `mode` only applies on creation; force it in case a filesystem or an
        // inherited ACL widened the permissions.
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    }

    file.write_all(bytes)
        .map_err(|source| ConfigError::io(path, source))?;
    file.sync_all()
        .map_err(|source| ConfigError::io(path, source))
}

#[cfg(unix)]
fn sync_directory(directory: &Path) {
    // Best effort: makes the rename durable across a crash.
    if let Ok(handle) = fs::File::open(directory) {
        let _ = handle.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_directory(_directory: &Path) {}

fn unique_suffix() -> String {
    let mut bytes = [0_u8; 8];
    if getrandom::fill(&mut bytes).is_ok() {
        return format!("{:016x}", u64::from_le_bytes(bytes));
    }

    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos() as u64);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{nanos:016x}{counter:04x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("webcam2rtsp-fsutil-{}-{name}", std::process::id()))
    }

    #[test]
    fn writes_and_replaces_atomically() {
        let dir = temp_dir("replace");
        let path = dir.join("config.toml");
        atomic_write_private(&path, b"first").expect("write");
        atomic_write_private(&path, b"second").expect("replace");
        assert_eq!(std::fs::read(&path).expect("read"), b"second");
        let leftovers = std::fs::read_dir(&dir)
            .expect("dir")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftovers, 0, "temporary files must be renamed away");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stale_temporary_files_are_not_reused() {
        let dir = temp_dir("stale");
        std::fs::create_dir_all(&dir).expect("dir");
        let target = dir.join("victim");
        std::fs::write(&target, b"original").expect("victim");
        // A leftover temp file with a predictable name must never be the one we
        // write to; the implementation generates a fresh random name.
        std::fs::write(dir.join(".config.toml.00000000.tmp"), b"stale").expect("stale");
        let path = dir.join("config.toml");
        atomic_write_private(&path, b"secret").expect("write");
        assert_eq!(std::fs::read(&target).expect("victim"), b"original");
        assert_eq!(std::fs::read(&path).expect("config"), b"secret");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn replaces_a_symlink_without_following_it() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir("symlink");
        std::fs::create_dir_all(&dir).expect("dir");
        let victim = dir.join("victim");
        std::fs::write(&victim, b"original").expect("victim");
        let path = dir.join("config.toml");
        symlink(&victim, &path).expect("symlink");

        atomic_write_private(&path, b"secret").expect("write");
        assert_eq!(std::fs::read(&victim).expect("victim"), b"original");
        assert_eq!(std::fs::read(&path).expect("config"), b"secret");
        assert!(
            !std::fs::symlink_metadata(&path)
                .expect("metadata")
                .file_type()
                .is_symlink()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn restricts_permissions() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = temp_dir("mode");
        let path = dir.join("config.toml");
        atomic_write_private(&path, b"secret").expect("write");
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(dir);
    }
}
