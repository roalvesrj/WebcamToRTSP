//! Logging setup: console plus a daily rolling file with retention.

use anyhow::{Context as _, Result};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;
use tracing_subscriber::{EnvFilter, fmt};

/// Number of daily files kept on disk.
const MAX_LOG_FILES: usize = 14;

/// Keeps the non-blocking file writer alive for the lifetime of the process.
pub struct LogGuard {
    _worker: Option<WorkerGuard>,
}

/// Initializes tracing.
///
/// # Errors
///
/// Returns an error when the log directory cannot be resolved or the global
/// subscriber was already installed.
pub fn init(to_file: bool) -> Result<LogGuard> {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,webcam2rtsp_core=info"));

    if !to_file {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_target(false)
            .init();
        return Ok(LogGuard { _worker: None });
    }

    let dir = webcam2rtsp_core::paths::log_dir()?;
    let file_appender = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix("webcam2rtsp.log")
        .max_log_files(MAX_LOG_FILES)
        .build(&dir)
        .context("could not create the rolling log appender")?;
    let (writer, guard) = tracing_appender::non_blocking(file_appender);

    tracing_subscriber::registry()
        .with(filter)
        .with(fmt::layer().with_target(false).with_writer(std::io::stdout))
        .with(
            fmt::layer()
                .with_target(false)
                .with_ansi(false)
                .with_writer(writer),
        )
        .try_init()
        .map_err(|error| anyhow::anyhow!("could not install the logger: {error}"))?;

    Ok(LogGuard {
        _worker: Some(guard),
    })
}
