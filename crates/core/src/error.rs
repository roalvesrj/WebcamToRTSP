//! Error type shared by configuration loading and persistence.

use std::path::PathBuf;

/// Failures that can happen while reading, validating or writing configuration.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The operating system does not expose a configuration directory.
    #[error("could not determine the user configuration directory")]
    NoConfigDir,

    /// An I/O operation failed.
    #[error("i/o error on {path}: {source}")]
    Io {
        /// File involved in the operation.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },

    /// The TOML document is malformed.
    #[error("invalid TOML in {path}: {source}")]
    Parse {
        /// File being parsed.
        path: PathBuf,
        /// Parser error.
        #[source]
        source: toml::de::Error,
    },

    /// The configuration could not be serialized.
    #[error("could not serialize configuration: {0}")]
    Serialize(#[from] toml::ser::Error),

    /// The configuration is syntactically valid but semantically invalid.
    #[error("invalid configuration: {0}")]
    Invalid(String),
}

impl ConfigError {
    /// Builds an [`ConfigError::Io`] with path context.
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}
