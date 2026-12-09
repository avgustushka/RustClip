use std::path::PathBuf;
use thiserror::Error;

/// Unified error type for `clipper-core` configuration, environment, media, and platform operations.
#[derive(Debug, Error)]
pub enum ClipperError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to parse TOML configuration: {0}")]
    ConfigParse(#[from] toml::de::Error),

    #[error("failed to serialize TOML configuration: {0}")]
    ConfigSerialize(#[from] toml::ser::Error),

    #[error("invalid configuration value for `{field}`: {message}")]
    ConfigValidation {
        field: &'static str,
        message: String,
    },

    #[error("environment directory lookup failed: {0}")]
    Environment(String),

    #[error("platform capability `{0}` is not supported or not initialized yet")]
    PlatformUnsupported(&'static str),

    #[error("platform error: {0}")]
    Platform(String),

    #[error(
        "не найден `{binary}` (искали в: {searched}) / `{binary}` not found (searched: {searched}). \
         Установите FFmpeg (gyan.dev ffmpeg-release-essentials) и добавьте папку bin в PATH или положите ffmpeg.exe и ffprobe.exe рядом с программой."
    )]
    FfmpegNotFound { binary: String, searched: String },

    #[error("no working H.264 video encoder found: {0}")]
    NoWorkingEncoder(String),

    #[error("external command `{program}` failed: {message}")]
    ExternalCommand { program: String, message: String },

    #[error("media probe validation failed: {0}")]
    ProbeValidation(String),
}

pub type Result<T> = std::result::Result<T, ClipperError>;
