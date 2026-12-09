use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::config::AppConfig;
use crate::encoder::{probe_best_encoder, VideoEncoder};
use crate::error::{ClipperError, Result};
use crate::ffmpeg::{command_no_window, FfmpegPaths};
use crate::platform::{default_capture_backend, CaptureBackend, MonitorInfo};

/// Validated video stream metadata parsed from `ffprobe`.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeStreamInfo {
    pub codec_name: String,
    pub width: u32,
    pub height: u32,
    pub r_frame_rate: String,
    pub duration_secs: f64,
}

/// Validated audio stream metadata parsed from `ffprobe`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioStreamInfo {
    pub codec_name: String,
    pub sample_rate: u32,
    pub channels: u32,
}

/// Complete video + multi-track audio summary parsed from `ffprobe`.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaProbeSummary {
    pub video: ProbeStreamInfo,
    pub audio_streams: Vec<AudioStreamInfo>,
}

/// Complete report produced by [`run_self_test`].
#[derive(Debug, Clone)]
pub struct SelfTestReport {
    pub backend_name: String,
    pub monitors: Vec<MonitorInfo>,
    pub selected_encoder: VideoEncoder,
    pub stream_info: ProbeStreamInfo,
    pub saved_test_file: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
struct FfprobeJson {
    #[serde(default)]
    streams: Vec<FfprobeStreamJson>,
    format: Option<FfprobeFormatJson>,
}

#[derive(Debug, Deserialize)]
struct FfprobeStreamJson {
    codec_type: Option<String>,
    codec_name: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    r_frame_rate: Option<String>,
    sample_rate: Option<String>,
    channels: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct FfprobeFormatJson {
    duration: Option<String>,
}

/// Parses and validates `ffprobe -of json` output for a ~3-second test recording.
pub fn parse_ffprobe_json(json_text: &str) -> Result<ProbeStreamInfo> {
    let parsed: FfprobeJson = serde_json::from_str(json_text)
        .map_err(|err| ClipperError::ProbeValidation(format!("invalid ffprobe JSON: {err}")))?;

    let stream = parsed
        .streams
        .into_iter()
        .next()
        .ok_or_else(|| ClipperError::ProbeValidation("no video streams in ffprobe output".into()))?;

    let codec_name = stream
        .codec_name
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| ClipperError::ProbeValidation("missing codec_name in ffprobe output".into()))?;
    let width = stream.width.unwrap_or(0);
    let height = stream.height.unwrap_or(0);
    if width == 0 || height == 0 {
        return Err(ClipperError::ProbeValidation(format!(
            "invalid video dimensions {width}x{height}"
        )));
    }

    let r_frame_rate = stream.r_frame_rate.unwrap_or_else(|| "0/0".to_string());
    let duration_raw = parsed
        .format
        .and_then(|f| f.duration)
        .ok_or_else(|| ClipperError::ProbeValidation("missing format.duration in ffprobe output".into()))?;
    let duration_secs: f64 = duration_raw.parse().map_err(|err| {
        ClipperError::ProbeValidation(format!("invalid duration `{duration_raw}`: {err}"))
    })?;

    if !(1.5..=6.0).contains(&duration_secs) {
        return Err(ClipperError::ProbeValidation(format!(
            "expected ~3s self-test clip, got {duration_secs:.2}s"
        )));
    }

    Ok(ProbeStreamInfo {
        codec_name,
        width,
        height,
        r_frame_rate,
        duration_secs,
    })
}

/// Runs `ffprobe` on `file_path` and validates its video stream and duration.
pub fn probe_media_file(paths: &FfmpegPaths, file_path: &Path) -> Result<ProbeStreamInfo> {
    let output = command_no_window(&paths.ffprobe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_name,width,height,r_frame_rate",
            "-show_entries",
            "format=duration",
            "-of",
            "json",
        ])
        .arg(file_path)
        .output()
        .map_err(|err| ClipperError::ExternalCommand {
            program: paths.ffprobe.display().to_string(),
            message: err.to_string(),
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(ClipperError::ExternalCommand {
            program: paths.ffprobe.display().to_string(),
            message: if stderr.is_empty() {
                format!("exit status {}", output.status)
            } else {
                stderr
            },
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_ffprobe_json(&stdout)
}

/// Parses `ffprobe -of json` output containing video and optional multiple audio tracks.
pub fn parse_media_streams_json(json_text: &str) -> Result<MediaProbeSummary> {
    let parsed: FfprobeJson = serde_json::from_str(json_text)
        .map_err(|err| ClipperError::ProbeValidation(format!("invalid ffprobe JSON: {err}")))?;

    let duration_raw = parsed
        .format
        .and_then(|f| f.duration)
        .ok_or_else(|| ClipperError::ProbeValidation("missing format.duration in ffprobe output".into()))?;
    let duration_secs: f64 = duration_raw.parse().map_err(|err| {
        ClipperError::ProbeValidation(format!("invalid duration `{duration_raw}`: {err}"))
    })?;
    if duration_secs <= 0.0 {
        return Err(ClipperError::ProbeValidation(format!(
            "expected positive media duration, got {duration_secs:.2}s"
        )));
    }

    let mut video: Option<ProbeStreamInfo> = None;
    let mut audio_streams = Vec::new();

    for stream in parsed.streams {
        match stream.codec_type.as_deref() {
            Some("video") if video.is_none() => {
                let codec_name = stream
                    .codec_name
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| ClipperError::ProbeValidation("missing video codec_name".into()))?;
                let width = stream.width.unwrap_or(0);
                let height = stream.height.unwrap_or(0);
                if width == 0 || height == 0 {
                    return Err(ClipperError::ProbeValidation(format!(
                        "invalid video dimensions {width}x{height}"
                    )));
                }
                video = Some(ProbeStreamInfo {
                    codec_name,
                    width,
                    height,
                    r_frame_rate: stream.r_frame_rate.unwrap_or_else(|| "0/0".to_string()),
                    duration_secs,
                });
            }
            Some("audio") => {
                let codec_name = stream.codec_name.unwrap_or_else(|| "unknown".to_string());
                let sample_rate = stream
                    .sample_rate
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(0);
                let channels = stream.channels.unwrap_or(0);
                audio_streams.push(AudioStreamInfo {
                    codec_name,
                    sample_rate,
                    channels,
                });
            }
            _ => {}
        }
    }

    let video = video.ok_or_else(|| {
        ClipperError::ProbeValidation("no video stream found in ffprobe output".into())
    })?;

    Ok(MediaProbeSummary {
        video,
        audio_streams,
    })
}

/// Runs `ffprobe` on `file_path` and returns video + all audio stream metadata.
pub fn probe_media_streams(paths: &FfmpegPaths, file_path: &Path) -> Result<MediaProbeSummary> {
    let output = command_no_window(&paths.ffprobe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,codec_name,width,height,r_frame_rate,sample_rate,channels",
            "-show_entries",
            "format=duration",
            "-of",
            "json",
        ])
        .arg(file_path)
        .output()
        .map_err(|err| ClipperError::ExternalCommand {
            program: paths.ffprobe.display().to_string(),
            message: err.to_string(),
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(ClipperError::ExternalCommand {
            program: paths.ffprobe.display().to_string(),
            message: if stderr.is_empty() {
                format!("exit status {}", output.status)
            } else {
                stderr
            },
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_media_streams_json(&stdout)
}

/// Runs a 3-second capture + encode + `ffprobe` validation test using the default OS `CaptureBackend`.
pub fn run_self_test(
    config: &AppConfig,
    paths: &FfmpegPaths,
    keep_test: bool,
) -> Result<SelfTestReport> {
    let backend = default_capture_backend();
    run_self_test_with_backend(config, paths, backend.as_ref(), keep_test)
}

/// Runs a 3-second capture + encode + `ffprobe` validation test against a specific `CaptureBackend`.
pub fn run_self_test_with_backend(
    config: &AppConfig,
    paths: &FfmpegPaths,
    backend: &dyn CaptureBackend,
    keep_test: bool,
) -> Result<SelfTestReport> {
    let selected_encoder = probe_best_encoder(paths, config.encoder_preference)?;
    let monitors = backend.list_monitors()?;

    let test_dir = std::env::temp_dir().join("rustclip_self_test");
    fs::create_dir_all(&test_dir).map_err(|source| ClipperError::Io {
        path: test_dir.clone(),
        source,
    })?;
    let test_file = test_dir.join("self_test.mp4");

    let mut args = vec!["-y".to_string(), "-hide_banner".to_string(), "-loglevel".to_string(), "error".to_string()];
    args.extend(backend.build_ffmpeg_video_input(
        config.monitor_index,
        config.fps,
        selected_encoder,
    ));
    args.extend(["-t".to_string(), "3".to_string()]);
    args.extend(backend.build_ffmpeg_video_filters(selected_encoder));
    args.extend(selected_encoder.build_encoding_args(config.video_bitrate_kbps, config.fps));
    args.extend(["-movflags".to_string(), "+faststart".to_string()]);

    tracing::info!(
        backend = backend.backend_name(),
        encoder = selected_encoder.ffmpeg_name(),
        output = %test_file.display(),
        "recording 3-second self-test clip"
    );

    let output = command_no_window(&paths.ffmpeg)
        .args(&args)
        .arg(&test_file)
        .output()
        .map_err(|err| ClipperError::ExternalCommand {
            program: paths.ffmpeg.display().to_string(),
            message: err.to_string(),
        })?;

    if !output.status.success() {
        let _ = fs::remove_file(&test_file);
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(ClipperError::ExternalCommand {
            program: paths.ffmpeg.display().to_string(),
            message: if stderr.is_empty() {
                format!("exit status {}", output.status)
            } else {
                stderr
            },
        });
    }

    let probe_result = probe_media_file(paths, &test_file);
    if !keep_test {
        let _ = fs::remove_file(&test_file);
    }

    let stream_info = probe_result?;
    Ok(SelfTestReport {
        backend_name: backend.backend_name().to_string(),
        monitors,
        selected_encoder,
        stream_info,
        saved_test_file: if keep_test { Some(test_file) } else { None },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct SyntheticLavfiBackend;

    impl CaptureBackend for SyntheticLavfiBackend {
        fn backend_name(&self) -> &'static str {
            "synthetic-lavfi-test"
        }

        fn list_monitors(&self) -> Result<Vec<MonitorInfo>> {
            Ok(vec![MonitorInfo {
                index: 0,
                name: "Synthetic 640x360".to_string(),
                width: 640,
                height: 360,
                refresh_rate_hz: 30,
                is_primary: true,
            }])
        }

        fn build_ffmpeg_video_input(
            &self,
            _monitor_index: usize,
            fps: u32,
            _encoder: VideoEncoder,
        ) -> Vec<String> {
            vec![
                "-f".to_string(),
                "lavfi".to_string(),
                "-i".to_string(),
                format!("testsrc2=size=640x360:rate={fps}"),
            ]
        }
    }

    #[test]
    fn parse_ffprobe_json_accepts_valid_stream() {
        let json = r#"{
            "streams": [{
                "codec_name": "h264",
                "width": 1920,
                "height": 1080,
                "r_frame_rate": "60/1"
            }],
            "format": { "duration": "3.000000" }
        }"#;

        let info = parse_ffprobe_json(json).expect("valid ffprobe json");
        assert_eq!(info.codec_name, "h264");
        assert_eq!(info.width, 1920);
        assert_eq!(info.height, 1080);
        assert_eq!(info.r_frame_rate, "60/1");
        assert!((info.duration_secs - 3.0).abs() < 0.01);
    }

    #[test]
    fn parse_ffprobe_json_rejects_zero_dimensions_or_bad_duration() {
        let zero_dim = r#"{
            "streams": [{ "codec_name": "h264", "width": 0, "height": 1080 }],
            "format": { "duration": "3.0" }
        }"#;
        assert!(matches!(
            parse_ffprobe_json(zero_dim),
            Err(ClipperError::ProbeValidation(_))
        ));

        let short_dur = r#"{
            "streams": [{ "codec_name": "h264", "width": 1280, "height": 720 }],
            "format": { "duration": "0.2" }
        }"#;
        assert!(matches!(
            parse_ffprobe_json(short_dur),
            Err(ClipperError::ProbeValidation(_))
        ));
    }

    #[test]
    fn live_synthetic_self_test_produces_valid_h264_mp4_and_cleans_up() {
        let Ok(paths) = FfmpegPaths::discover() else {
            // Skip gracefully if running in an environment without ffmpeg installed.
            return;
        };

        let cfg = AppConfig {
            fps: 30,
            video_bitrate_kbps: 2_000,
            encoder_preference: crate::config::EncoderPreference::Cpu,
            ..AppConfig::default()
        };

        let report = run_self_test_with_backend(&cfg, &paths, &SyntheticLavfiBackend, false)
            .expect("synthetic self-test must pass");

        assert_eq!(report.stream_info.codec_name, "h264");
        assert_eq!(report.stream_info.width, 640);
        assert_eq!(report.stream_info.height, 360);
        assert!(report.saved_test_file.is_none());
        assert!(!std::env::temp_dir()
            .join("rustclip_self_test")
            .join("self_test.mp4")
            .exists());
    }
}
