use serde::{Deserialize, Serialize};

use crate::config::EncoderPreference;
use crate::error::{ClipperError, Result};
use crate::ffmpeg::{command_no_window, FfmpegPaths};

/// Supported H.264 video encoders (extensible for macOS/Linux backends later).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoEncoder {
    Nvenc,
    Amf,
    Qsv,
    CpuLibx264,
}

impl VideoEncoder {
    /// Returns the FFmpeg `-c:v` encoder name.
    pub fn ffmpeg_name(self) -> &'static str {
        match self {
            Self::Nvenc => "h264_nvenc",
            Self::Amf => "h264_amf",
            Self::Qsv => "h264_qsv",
            Self::CpuLibx264 => "libx264",
        }
    }

    /// Returns a human-readable description for logs and UI.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Nvenc => "NVIDIA NVENC (h264_nvenc)",
            Self::Amf => "AMD AMF (h264_amf)",
            Self::Qsv => "Intel QuickSync (h264_qsv)",
            Self::CpuLibx264 => "CPU Software (libx264)",
        }
    }

    /// Returns the pixel format expected by this encoder.
    pub fn target_pixel_format(self) -> &'static str {
        match self {
            Self::CpuLibx264 => "yuv420p",
            Self::Nvenc | Self::Amf | Self::Qsv => "nv12",
        }
    }

    /// Builds encoder-specific FFmpeg output flags with a 2-second keyframe interval (`-g fps*2`).
    pub fn build_encoding_args(self, video_bitrate_kbps: u32, fps: u32) -> Vec<String> {
        let gop = fps.saturating_mul(2).to_string();
        let bitrate = format!("{video_bitrate_kbps}k");
        let maxrate_kbps = ((u64::from(video_bitrate_kbps) * 5) / 4) as u32;
        let maxrate = format!("{maxrate_kbps}k");
        let bufsize = format!("{}k", video_bitrate_kbps.saturating_mul(2));

        match self {
            Self::Nvenc => vec![
                "-c:v".into(),
                "h264_nvenc".into(),
                "-preset".into(),
                "p4".into(),
                "-tune".into(),
                "ll".into(),
                "-rc".into(),
                "vbr".into(),
                "-b:v".into(),
                bitrate,
                "-maxrate".into(),
                maxrate,
                "-bufsize".into(),
                bufsize,
                "-g".into(),
                gop,
                "-pix_fmt".into(),
                "nv12".into(),
            ],
            Self::Amf => vec![
                "-c:v".into(),
                "h264_amf".into(),
                "-quality".into(),
                "balanced".into(),
                "-rc".into(),
                "vbr_peak".into(),
                "-b:v".into(),
                bitrate,
                "-maxrate".into(),
                maxrate,
                "-bufsize".into(),
                bufsize,
                "-g".into(),
                gop.clone(),
                "-bf".into(),
                "0".into(),
                "-forced_idr".into(),
                "1".into(),
                "-header_spacing".into(),
                gop,
                "-pix_fmt".into(),
                "nv12".into(),
            ],
            Self::Qsv => vec![
                "-c:v".into(),
                "h264_qsv".into(),
                "-preset".into(),
                "veryfast".into(),
                "-b:v".into(),
                bitrate,
                "-g".into(),
                gop,
                "-pix_fmt".into(),
                "nv12".into(),
            ],
            Self::CpuLibx264 => vec![
                "-c:v".into(),
                "libx264".into(),
                "-preset".into(),
                "ultrafast".into(),
                "-tune".into(),
                "zerolatency".into(),
                "-b:v".into(),
                bitrate,
                "-g".into(),
                gop,
                "-pix_fmt".into(),
                "yuv420p".into(),
            ],
        }
    }

    /// Builds a short 1-frame synthetic `ffmpeg` command to verify real driver initialization.
    pub fn build_probe_args(self) -> Vec<String> {
        let mut args = vec![
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-f".into(),
            "lavfi".into(),
            "-i".into(),
            "color=c=black:s=1280x720:d=0.1".into(),
            "-frames:v".into(),
            "1".into(),
        ];
        args.extend(self.build_encoding_args(4_000, 30));
        args.extend(["-f".into(), "null".into(), "-".into()]);
        args
    }
}

/// Returns the ordered list of encoders to test for the given preference.
pub fn candidate_order(pref: EncoderPreference) -> [VideoEncoder; 4] {
    match pref {
        EncoderPreference::Auto | EncoderPreference::Nvenc => [
            VideoEncoder::Nvenc,
            VideoEncoder::Amf,
            VideoEncoder::Qsv,
            VideoEncoder::CpuLibx264,
        ],
        EncoderPreference::Amf => [
            VideoEncoder::Amf,
            VideoEncoder::Nvenc,
            VideoEncoder::Qsv,
            VideoEncoder::CpuLibx264,
        ],
        EncoderPreference::Qsv => [
            VideoEncoder::Qsv,
            VideoEncoder::Nvenc,
            VideoEncoder::Amf,
            VideoEncoder::CpuLibx264,
        ],
        EncoderPreference::Cpu => [
            VideoEncoder::CpuLibx264,
            VideoEncoder::Nvenc,
            VideoEncoder::Amf,
            VideoEncoder::Qsv,
        ],
    }
}

fn probe_single_encoder(paths: &FfmpegPaths, encoder: VideoEncoder) -> std::result::Result<(), String> {
    let args = encoder.build_probe_args();
    let output = command_no_window(&paths.ffmpeg)
        .args(&args)
        .output()
        .map_err(|err| format!("failed to launch ffmpeg: {err}"))?;

    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let detail = if stderr.is_empty() {
            format!("exit status {}", output.status)
        } else {
            stderr
        };
        Err(detail)
    }
}

/// Probes encoders in priority order and returns the first encoder that initializes cleanly.
pub fn probe_best_encoder(paths: &FfmpegPaths, pref: EncoderPreference) -> Result<VideoEncoder> {
    let candidates = candidate_order(pref);
    let mut failures = Vec::new();

    for (idx, &encoder) in candidates.iter().enumerate() {
        match probe_single_encoder(paths, encoder) {
            Ok(()) => {
                if idx > 0 && pref != EncoderPreference::Auto {
                    tracing::warn!(
                        preferred = ?pref,
                        selected = encoder.ffmpeg_name(),
                        "preferred encoder failed probe; falling back to working encoder"
                    );
                } else {
                    tracing::info!(
                        selected = encoder.ffmpeg_name(),
                        display = encoder.display_name(),
                        "selected video encoder"
                    );
                }
                return Ok(encoder);
            }
            Err(reason) => {
                if idx == 0 && pref != EncoderPreference::Auto {
                    tracing::warn!(
                        encoder = encoder.ffmpeg_name(),
                        reason = %reason,
                        "preferred encoder is unavailable on this system, trying fallback"
                    );
                } else {
                    tracing::debug!(
                        encoder = encoder.ffmpeg_name(),
                        reason = %reason,
                        "encoder probe failed"
                    );
                }
                failures.push(format!("{}: {reason}", encoder.ffmpeg_name()));
            }
        }
    }

    Err(ClipperError::NoWorkingEncoder(failures.join(" | ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_exact_args_for_all_four_encoders() {
        assert_eq!(
            VideoEncoder::Nvenc.build_encoding_args(12_000, 60),
            vec![
                "-c:v", "h264_nvenc",
                "-preset", "p4",
                "-tune", "ll",
                "-rc", "vbr",
                "-b:v", "12000k",
                "-maxrate", "15000k",
                "-bufsize", "24000k",
                "-g", "120",
                "-pix_fmt", "nv12",
            ]
        );

        assert_eq!(
            VideoEncoder::Amf.build_encoding_args(12_000, 60),
            vec![
                "-c:v", "h264_amf",
                "-quality", "balanced",
                "-rc", "vbr_peak",
                "-b:v", "12000k",
                "-maxrate", "15000k",
                "-bufsize", "24000k",
                "-g", "120",
                "-bf", "0",
                "-forced_idr", "1",
                "-header_spacing", "120",
                "-pix_fmt", "nv12",
            ]
        );

        assert_eq!(
            VideoEncoder::Qsv.build_encoding_args(8_000, 30),
            vec![
                "-c:v", "h264_qsv",
                "-preset", "veryfast",
                "-b:v", "8000k",
                "-g", "60",
                "-pix_fmt", "nv12",
            ]
        );

        assert_eq!(
            VideoEncoder::CpuLibx264.build_encoding_args(10_000, 60),
            vec![
                "-c:v", "libx264",
                "-preset", "ultrafast",
                "-tune", "zerolatency",
                "-b:v", "10000k",
                "-g", "120",
                "-pix_fmt", "yuv420p",
            ]
        );
    }

    #[test]
    fn probe_args_include_synthetic_one_frame_null_output() {
        let args = VideoEncoder::CpuLibx264.build_probe_args();
        assert!(args.windows(2).any(|w| w == ["-f", "lavfi"]));
        assert!(args.windows(2).any(|w| w == ["-frames:v", "1"]));
        assert!(args.windows(2).any(|w| w == ["-f", "null"]));
        assert_eq!(args.last().map(String::as_str), Some("-"));
    }

    #[test]
    fn candidate_order_respects_preference_and_always_has_fallback() {
        assert_eq!(
            candidate_order(EncoderPreference::Auto),
            [
                VideoEncoder::Nvenc,
                VideoEncoder::Amf,
                VideoEncoder::Qsv,
                VideoEncoder::CpuLibx264,
            ]
        );
        assert_eq!(candidate_order(EncoderPreference::Amf)[0], VideoEncoder::Amf);
        assert_eq!(candidate_order(EncoderPreference::Qsv)[0], VideoEncoder::Qsv);
        assert_eq!(
            candidate_order(EncoderPreference::Cpu)[0],
            VideoEncoder::CpuLibx264
        );
    }
}
