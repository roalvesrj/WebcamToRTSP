//! Errors produced by the RTSP server and its helpers.

/// Failure while binding, accepting or serving RTSP.
#[derive(Debug, thiserror::Error)]
pub enum RtspError {
    /// Socket bind or accept failure.
    #[error("network error: {0}")]
    Io(#[from] std::io::Error),

    /// TLS configuration failure.
    #[error("tls error: {0}")]
    Tls(String),

    /// A stream token is already registered.
    #[error("a stream with this token is already registered")]
    DuplicateToken,

    /// No stream matched the requested token.
    #[error("stream not found")]
    NotFound,

    /// A request was malformed or unsupported.
    #[error("bad request: {0}")]
    BadRequest(String),

    /// SRTP/request handling failure.
    #[error("internal error: {0}")]
    Internal(String),
}
