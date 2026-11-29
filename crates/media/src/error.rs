//! Errors produced by capture and encoding.

/// Failures from camera capture or H.264 encoding.
#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    /// The requested camera is not present.
    #[error("camera not found: {0}")]
    NotFound(String),

    /// The backend does not support a requested operation or format.
    #[error("unsupported: {0}")]
    Unsupported(String),

    /// The operating system rejected an operation.
    #[error("device error: {0}")]
    Device(String),

    /// The encoder rejected a frame.
    #[error("encoder error: {0}")]
    Encoder(String),

    /// A control id is unknown or not settable.
    #[error("invalid control: {0}")]
    Control(String),

    /// A frame is malformed for its declared format.
    #[error("invalid frame: {0}")]
    InvalidFrame(String),

    /// Filesystem or pipe failure.
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
}

/// Convenience result alias.
pub type Result<T, E = MediaError> = std::result::Result<T, E>;
