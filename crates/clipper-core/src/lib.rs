pub mod audio;
pub mod capture_probe;
pub mod clip_inspect;
pub mod clip_saver;
pub mod config;
pub mod encoder;
pub mod error;
pub mod exporter;
pub mod ffmpeg;
pub mod hotkey;
pub mod logging;
pub mod platform;
pub mod recorder;
pub mod ring_buffer;

pub use audio::{AudioTrackKind, AudioTrackStream};
pub use capture_probe::{
    probe_media_streams, AudioStreamInfo, MediaProbeSummary, ProbeStreamInfo, SelfTestReport,
};
pub use clip_inspect::{
    extract_filmstrip, extract_preview_frame, extract_waveform, scan_clips_dir, trim_lossless,
    trim_replace_with_backup, unique_trimmed_path, ClipMetadata, TrimOptions,
};
pub use clip_saver::{save_snapshot_to_mp4, SavedClip};
pub use config::{AppConfig, EncoderPreference};
pub use encoder::VideoEncoder;
pub use error::{ClipperError, Result};
pub use exporter::{
    compute_export_plan, export_clip, unique_export_path, ExportOptions, ExportPlan, ExportPreset,
    ExportResult,
};
pub use ffmpeg::FfmpegPaths;
pub use hotkey::{HotkeyCode, HotkeyModifiers, ParsedHotkey};
pub use platform::MonitorInfo;
pub use recorder::{remux_mpegts_to_mp4, AudioPipeInput, RecorderEngine};
pub use ring_buffer::{BufferStats, TsChunk, TsRingBuffer};
