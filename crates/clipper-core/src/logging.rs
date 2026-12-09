use std::fs;
use std::path::Path;

use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{fmt, EnvFilter};

use crate::config::default_logs_dir;
use crate::error::{ClipperError, Result};

/// Keeps the non-blocking log writer alive for the lifetime of the application.
pub struct LogGuard {
    _file_guard: WorkerGuard,
}

/// Initializes dual console + daily rotating file logging in `%LOCALAPPDATA%\RustClip\logs`.
pub fn init_logging(app_name: &str) -> Result<LogGuard> {
    let logs_dir = default_logs_dir()?;
    init_logging_in_dir(&logs_dir, app_name)
}

/// Initializes dual console + daily rotating file logging inside `logs_dir`.
pub fn init_logging_in_dir(logs_dir: &Path, app_name: &str) -> Result<LogGuard> {
    fs::create_dir_all(logs_dir).map_err(|source| ClipperError::Io {
        path: logs_dir.to_path_buf(),
        source,
    })?;

    let file_appender = tracing_appender::rolling::daily(logs_dir, "rustclip.log");
    let (non_blocking, file_guard) = tracing_appender::non_blocking(file_appender);

    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    let console_layer = fmt::layer().with_target(true);
    let file_layer = fmt::layer()
        .with_ansi(false)
        .with_target(true)
        .with_writer(non_blocking);

    tracing_subscriber::registry()
        .with(env_filter)
        .with(console_layer)
        .with(file_layer)
        .try_init()
        .map_err(|err| ClipperError::Platform(format!("failed to initialize logger: {err}")))?;

    tracing::info!(app = app_name, logs_dir = %logs_dir.display(), "logging initialized");

    Ok(LogGuard {
        _file_guard: file_guard,
    })
}
