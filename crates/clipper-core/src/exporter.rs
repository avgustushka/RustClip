use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use crate::capture_probe::probe_media_streams;
use crate::clip_inspect::trim_lossless;
use crate::clip_saver::{generate_thumbnail, thumbnail_path_for_clip};
use crate::encoder::VideoEncoder;
use crate::error::{ClipperError, Result};
use crate::ffmpeg::{command_no_window, FfmpegPaths};

const DISCORD_TARGET_MB: f64 = 9.5;
const DISCORD_HARD_CEILING_BYTES: u64 = (9.8 * 1024.0 * 1024.0) as u64;
const TELEGRAM_TARGET_MB: f64 = 24.0;
const TELEGRAM_HARD_CEILING_BYTES: u64 = (24.8 * 1024.0 * 1024.0) as u64;

/// Target export profile selected by the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportPreset {
    OriginalLossless,
    Discord10MB,
    Telegram25MB,
    Gif15Fps,
}

impl ExportPreset {
    /// Human-readable Russian label for UI display.
    pub fn label(self) -> &'static str {
        match self {
            Self::OriginalLossless => "Оригинал (без потерь)",
            Self::Discord10MB => "Discord (≤ 9.5 МБ)",
            Self::Telegram25MB => "Telegram (≤ 24 МБ)",
            Self::Gif15Fps => "GIF (15 FPS)",
        }
    }
}

/// Calculated bitrate, resolution, and estimated file size before/after export.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExportPlan {
    pub preset: ExportPreset,
    pub duration_secs: f64,
    pub target_mb: Option<f64>,
    pub video_kbps: u32,
    pub audio_kbps: u32,
    pub scale_height: Option<u32>,
    pub estimated_size_mb: f64,
}

/// Parameters controlling clip export and compression.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExportOptions {
    pub preset: ExportPreset,
    pub start_secs: f64,
    pub end_secs: f64,
    pub keep_track_1: bool,
    pub keep_track_2: bool,
    pub two_pass_cpu: bool,
    pub encoder: VideoEncoder,
}

/// Result of a completed export operation.
#[derive(Debug, Clone, PartialEq)]
pub struct ExportResult {
    pub output_path: PathBuf,
    pub size_bytes: u64,
    pub plan: ExportPlan,
    pub retried_for_size: bool,
}

/// Computes target video/audio bitrates and smart downscaling (`720p`/`480p`) for `preset` and `duration_secs`.
pub fn compute_export_plan(
    preset: ExportPreset,
    duration_secs: f64,
    has_audio: bool,
) -> ExportPlan {
    let t = duration_secs.max(1.0);
    match preset {
        ExportPreset::OriginalLossless => ExportPlan {
            preset,
            duration_secs: t,
            target_mb: None,
            video_kbps: 0,
            audio_kbps: 0,
            scale_height: None,
            estimated_size_mb: 0.0,
        },
        ExportPreset::Gif15Fps => ExportPlan {
            preset,
            duration_secs: t,
            target_mb: None,
            video_kbps: 0,
            audio_kbps: 0,
            scale_height: Some(720),
            estimated_size_mb: (t * 0.45).max(0.2),
        },
        ExportPreset::Discord10MB | ExportPreset::Telegram25MB => {
            let target_mb = if preset == ExportPreset::Discord10MB {
                DISCORD_TARGET_MB
            } else {
                TELEGRAM_TARGET_MB
            };

            let audio_kbps: u32 = if !has_audio {
                0
            } else if preset == ExportPreset::Discord10MB {
                if t > 45.0 { 64 } else { 96 }
            } else if t > 60.0 {
                96
            } else {
                128
            };

            let total_kbps = (target_mb * 8192.0) / t;
            let raw_video = (total_kbps - f64::from(audio_kbps)) * 0.92;
            let video_kbps = raw_video.max(120.0).round() as u32;
            let scale_height = smart_downscale_height(video_kbps);
            let estimated_size_mb =
                ((f64::from(video_kbps + audio_kbps) * t) / 8192.0).min(target_mb);

            ExportPlan {
                preset,
                duration_secs: t,
                target_mb: Some(target_mb),
                video_kbps,
                audio_kbps,
                scale_height,
                estimated_size_mb,
            }
        }
    }
}

fn smart_downscale_height(video_kbps: u32) -> Option<u32> {
    if video_kbps < 700 {
        Some(480)
    } else if video_kbps < 1_500 {
        Some(720)
    } else {
        None
    }
}

/// Parses one line of `ffmpeg -progress pipe:1` output and returns normalized progress in `0.0..=1.0`.
pub fn parse_ffmpeg_progress_line(line: &str, duration_secs: f64) -> Option<f32> {
    let trimmed = line.trim();
    if trimmed == "progress=end" {
        return Some(1.0);
    }
    if let Some(raw_us) = trimmed.strip_prefix("out_time_us=") {
        if let Ok(us) = raw_us.parse::<i64>() {
            if us >= 0 && duration_secs > 0.0 {
                let secs = us as f64 / 1_000_000.0;
                return Some((secs / duration_secs).clamp(0.0, 0.99) as f32);
            }
        }
    }
    None
}

/// Generates a non-colliding output file path tailored to `preset`.
pub fn unique_export_path(input: &Path, preset: ExportPreset) -> PathBuf {
    let parent = input.parent().unwrap_or_else(|| Path::new("."));
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("clip");

    let (suffix, ext) = match preset {
        ExportPreset::OriginalLossless => ("_trimmed", "mp4"),
        ExportPreset::Discord10MB => ("_discord", "mp4"),
        ExportPreset::Telegram25MB => ("_telegram", "mp4"),
        ExportPreset::Gif15Fps => ("", "gif"),
    };

    let primary = parent.join(format!("{stem}{suffix}.{ext}"));
    if !primary.exists() {
        return primary;
    }

    let mut idx = 1usize;
    loop {
        let candidate = parent.join(format!("{stem}{suffix}_{idx}.{ext}"));
        if !candidate.exists() {
            return candidate;
        }
        idx += 1;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectedAudioMode {
    None,
    Single(usize),
    MixBoth,
}

fn resolve_audio_mode(
    audio_track_count: usize,
    keep_track_1: bool,
    keep_track_2: bool,
) -> SelectedAudioMode {
    let use_t1 = audio_track_count >= 1 && keep_track_1;
    let use_t2 = audio_track_count >= 2 && keep_track_2;
    match (use_t1, use_t2) {
        (true, true) => SelectedAudioMode::MixBoth,
        (true, false) => SelectedAudioMode::Single(0),
        (false, true) => SelectedAudioMode::Single(1),
        (false, false) => SelectedAudioMode::None,
    }
}

/// Exports `[opts.start_secs, opts.end_secs]` of `input` into `output` according to `opts.preset`,
/// reporting normalized progress `0.0..=1.0` to `on_progress`.
pub fn export_clip<F>(
    input: &Path,
    output: &Path,
    opts: &ExportOptions,
    paths: &FfmpegPaths,
    mut on_progress: F,
) -> Result<ExportResult>
where
    F: FnMut(f32),
{
    if opts.end_secs <= opts.start_secs + 0.1 {
        return Err(ClipperError::ConfigValidation {
            field: "trim_range",
            message: "export range must be at least 0.1s".to_string(),
        });
    }

    if let Some(parent) = output.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|source| ClipperError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let clip_duration = (opts.end_secs - opts.start_secs).max(0.1);
    on_progress(0.0);

    if opts.preset == ExportPreset::OriginalLossless {
        trim_lossless(
            input,
            output,
            opts.start_secs,
            opts.end_secs,
            opts.keep_track_1,
            opts.keep_track_2,
            paths,
        )?;
        let size_bytes = fs::metadata(output)
            .map_err(|source| ClipperError::Io {
                path: output.to_path_buf(),
                source,
            })?
            .len();
        on_progress(1.0);
        return Ok(ExportResult {
            output_path: output.to_path_buf(),
            size_bytes,
            plan: compute_export_plan(ExportPreset::OriginalLossless, clip_duration, false),
            retried_for_size: false,
        });
    }

    if opts.preset == ExportPreset::Gif15Fps {
        let args = build_gif_args(input, output, opts.start_secs, opts.end_secs);
        run_ffmpeg_with_progress(paths, &args, clip_duration, &mut on_progress)?;
        let size_bytes = fs::metadata(output)
            .map_err(|source| ClipperError::Io {
                path: output.to_path_buf(),
                source,
            })?
            .len();
        on_progress(1.0);
        return Ok(ExportResult {
            output_path: output.to_path_buf(),
            size_bytes,
            plan: compute_export_plan(ExportPreset::Gif15Fps, clip_duration, false),
            retried_for_size: false,
        });
    }

    let summary = probe_media_streams(paths, input)?;
    let audio_mode = resolve_audio_mode(
        summary.audio_streams.len(),
        opts.keep_track_1,
        opts.keep_track_2,
    );
    let has_audio = audio_mode != SelectedAudioMode::None;

    let mut plan = compute_export_plan(opts.preset, clip_duration, has_audio);

    run_transcode_pass(
        input,
        output,
        opts,
        &plan,
        audio_mode,
        clip_duration,
        paths,
        &mut on_progress,
    )?;

    let mut size_bytes = fs::metadata(output)
        .map_err(|source| ClipperError::Io {
            path: output.to_path_buf(),
            source,
        })?
        .len();

    let ceiling = match opts.preset {
        ExportPreset::Discord10MB => Some(DISCORD_HARD_CEILING_BYTES),
        ExportPreset::Telegram25MB => Some(TELEGRAM_HARD_CEILING_BYTES),
        _ => None,
    };

    let mut retried_for_size = false;
    if let Some(max_bytes) = ceiling {
        if size_bytes > max_bytes {
            tracing::warn!(
                size_bytes,
                max_bytes,
                video_kbps = plan.video_kbps,
                "exported file exceeded target ceiling; retrying with 0.85x bitrate"
            );
            retried_for_size = true;
            plan.video_kbps = ((plan.video_kbps as u64 * 85) / 100).max(100) as u32;
            plan.scale_height = smart_downscale_height(plan.video_kbps);

            run_transcode_pass(
                input,
                output,
                opts,
                &plan,
                audio_mode,
                clip_duration,
                paths,
                &mut on_progress,
            )?;

            size_bytes = fs::metadata(output)
                .map_err(|source| ClipperError::Io {
                    path: output.to_path_buf(),
                    source,
                })?
                .len();
        }
    }

    let thumb = thumbnail_path_for_clip(output);
    let _ = generate_thumbnail(paths, output, &thumb);
    on_progress(1.0);

    Ok(ExportResult {
        output_path: output.to_path_buf(),
        size_bytes,
        plan,
        retried_for_size,
    })
}

fn build_gif_args(input: &Path, output: &Path, start_secs: f64, end_secs: f64) -> Vec<OsString> {
    vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-progress".into(),
        "pipe:1".into(),
        "-nostats".into(),
        "-ss".into(),
        format!("{start_secs:.3}").into(),
        "-to".into(),
        format!("{end_secs:.3}").into(),
        "-i".into(),
        input.as_os_str().to_os_string(),
        "-filter_complex".into(),
        "fps=15,scale='min(720,iw)':-1:flags=lanczos,split[s0][s1];[s0]palettegen[p];[s1][p]paletteuse".into(),
        output.as_os_str().to_os_string(),
    ]
}

#[allow(clippy::too_many_arguments)]
fn run_transcode_pass<F>(
    input: &Path,
    output: &Path,
    opts: &ExportOptions,
    plan: &ExportPlan,
    audio_mode: SelectedAudioMode,
    clip_duration: f64,
    paths: &FfmpegPaths,
    on_progress: &mut F,
) -> Result<()>
where
    F: FnMut(f32),
{
    if opts.two_pass_cpu {
        let passlog_dir = std::env::temp_dir().join(format!("rustclip_2pass_{}", std::process::id()));
        let _ = fs::create_dir_all(&passlog_dir);
        let passlog_prefix = passlog_dir.join("ffmpeg2pass");

        let pass1_args = build_transcode_args(
            input,
            None,
            opts,
            plan,
            SelectedAudioMode::None,
            VideoEncoder::CpuLibx264,
            Some((1, &passlog_prefix)),
        );
        let pass1_res = run_ffmpeg_with_progress(paths, &pass1_args, clip_duration, &mut |p| {
            on_progress(p * 0.5);
        });
        if let Err(err) = pass1_res {
            let _ = fs::remove_dir_all(&passlog_dir);
            return Err(err);
        }

        let pass2_args = build_transcode_args(
            input,
            Some(output),
            opts,
            plan,
            audio_mode,
            VideoEncoder::CpuLibx264,
            Some((2, &passlog_prefix)),
        );
        let pass2_res = run_ffmpeg_with_progress(paths, &pass2_args, clip_duration, &mut |p| {
            on_progress(0.5 + p * 0.5);
        });
        let _ = fs::remove_dir_all(&passlog_dir);
        pass2_res
    } else {
        let args = build_transcode_args(
            input,
            Some(output),
            opts,
            plan,
            audio_mode,
            opts.encoder,
            None,
        );
        run_ffmpeg_with_progress(paths, &args, clip_duration, on_progress)
    }
}

fn build_transcode_args(
    input: &Path,
    output: Option<&Path>,
    opts: &ExportOptions,
    plan: &ExportPlan,
    audio_mode: SelectedAudioMode,
    encoder: VideoEncoder,
    two_pass: Option<(u8, &Path)>,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-progress".into(),
        "pipe:1".into(),
        "-nostats".into(),
        "-ss".into(),
        format!("{:.3}", opts.start_secs).into(),
        "-to".into(),
        format!("{:.3}", opts.end_secs).into(),
        "-i".into(),
        input.as_os_str().to_os_string(),
    ];

    match (audio_mode, plan.scale_height) {
        (SelectedAudioMode::MixBoth, Some(h)) => {
            args.push("-filter_complex".into());
            args.push(
                format!(
                    "[0:v:0]scale=-2:{h}[vout];[0:a:0][0:a:1]amix=inputs=2:duration=longest:normalize=0[aout]"
                )
                .into(),
            );
            args.extend(["-map".into(), "[vout]".into(), "-map".into(), "[aout]".into()]);
        }
        (SelectedAudioMode::MixBoth, None) => {
            args.push("-filter_complex".into());
            args.push("[0:a:0][0:a:1]amix=inputs=2:duration=longest:normalize=0[aout]".into());
            args.extend(["-map".into(), "0:v:0".into(), "-map".into(), "[aout]".into()]);
        }
        (SelectedAudioMode::Single(idx), Some(h)) => {
            args.extend(["-vf".into(), format!("scale=-2:{h}").into()]);
            args.extend([
                "-map".into(),
                "0:v:0".into(),
                "-map".into(),
                format!("0:a:{idx}").into(),
            ]);
        }
        (SelectedAudioMode::Single(idx), None) => {
            args.extend([
                "-map".into(),
                "0:v:0".into(),
                "-map".into(),
                format!("0:a:{idx}").into(),
            ]);
        }
        (SelectedAudioMode::None, Some(h)) => {
            args.extend(["-vf".into(), format!("scale=-2:{h}").into()]);
            args.extend(["-map".into(), "0:v:0".into(), "-an".into()]);
        }
        (SelectedAudioMode::None, None) => {
            args.extend(["-map".into(), "0:v:0".into(), "-an".into()]);
        }
    }

    let v_kbps = plan.video_kbps;
    let buf_kbps = v_kbps.saturating_mul(2);
    match encoder {
        VideoEncoder::Nvenc => {
            args.extend([
                "-c:v".into(),
                "h264_nvenc".into(),
                "-preset".into(),
                "p5".into(),
                "-rc".into(),
                "cbr".into(),
                "-b:v".into(),
                format!("{v_kbps}k").into(),
                "-maxrate".into(),
                format!("{v_kbps}k").into(),
                "-bufsize".into(),
                format!("{buf_kbps}k").into(),
                "-pix_fmt".into(),
                "nv12".into(),
            ]);
        }
        VideoEncoder::Amf => {
            args.extend([
                "-c:v".into(),
                "h264_amf".into(),
                "-quality".into(),
                "quality".into(),
                "-rc".into(),
                "cbr".into(),
                "-b:v".into(),
                format!("{v_kbps}k").into(),
                "-maxrate".into(),
                format!("{v_kbps}k").into(),
                "-bufsize".into(),
                format!("{buf_kbps}k").into(),
                "-bf".into(),
                "0".into(),
                "-pix_fmt".into(),
                "nv12".into(),
            ]);
        }
        VideoEncoder::Qsv => {
            args.extend([
                "-c:v".into(),
                "h264_qsv".into(),
                "-preset".into(),
                "medium".into(),
                "-b:v".into(),
                format!("{v_kbps}k").into(),
                "-maxrate".into(),
                format!("{v_kbps}k").into(),
                "-bufsize".into(),
                format!("{buf_kbps}k").into(),
                "-pix_fmt".into(),
                "nv12".into(),
            ]);
        }
        VideoEncoder::CpuLibx264 => {
            args.extend([
                "-c:v".into(),
                "libx264".into(),
                "-preset".into(),
                "medium".into(),
                "-b:v".into(),
                format!("{v_kbps}k").into(),
                "-maxrate".into(),
                format!("{v_kbps}k").into(),
                "-bufsize".into(),
                format!("{buf_kbps}k").into(),
                "-pix_fmt".into(),
                "yuv420p".into(),
            ]);
        }
    }

    if let Some((pass_num, passlog_prefix)) = two_pass {
        args.extend([
            "-pass".into(),
            pass_num.to_string().into(),
            "-passlogfile".into(),
            passlog_prefix.as_os_str().to_os_string(),
        ]);
    }

    if audio_mode != SelectedAudioMode::None && plan.audio_kbps > 0 && output.is_some() {
        args.extend([
            "-c:a".into(),
            "aac".into(),
            "-ac".into(),
            "2".into(),
            "-b:a".into(),
            format!("{}k", plan.audio_kbps).into(),
        ]);
    }

    if let Some(out_path) = output {
        args.extend([
            "-movflags".into(),
            "+faststart".into(),
            out_path.as_os_str().to_os_string(),
        ]);
    } else {
        let null_sink = if cfg!(windows) { "NUL" } else { "/dev/null" };
        args.extend(["-f".into(), "mp4".into(), null_sink.into()]);
    }

    args
}

fn run_ffmpeg_with_progress<F>(
    paths: &FfmpegPaths,
    args: &[OsString],
    duration_secs: f64,
    on_progress: &mut F,
) -> Result<()>
where
    F: FnMut(f32),
{
    let mut child = command_no_window(&paths.ffmpeg)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| ClipperError::ExternalCommand {
            program: paths.ffmpeg.display().to_string(),
            message: format!("failed to spawn export ffmpeg: {err}"),
        })?;

    let stderr_handle = child.stderr.take().map(|err| {
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = std::io::Read::read_to_string(&mut BufReader::new(err), &mut s);
            s
        })
    });

    if let Some(stdout) = child.stdout.take() {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(std::result::Result::ok) {
            if let Some(p) = parse_ffmpeg_progress_line(&line, duration_secs) {
                on_progress(p);
            }
        }
    }

    let status = child.wait().map_err(|err| ClipperError::ExternalCommand {
        program: paths.ffmpeg.display().to_string(),
        message: format!("export wait failed: {err}"),
    })?;

    let stderr_text = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    if !status.success() {
        let detail = stderr_text.trim();
        return Err(ClipperError::ExternalCommand {
            program: paths.ffmpeg.display().to_string(),
            message: if detail.is_empty() {
                format!("export exited with status {status}")
            } else {
                detail.to_string()
            },
        });
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn computes_discord_bitrate_and_smart_downscale_across_durations() {
        // 10s clip -> high bitrate, no downscale, 96k audio
        let p10 = compute_export_plan(ExportPreset::Discord10MB, 10.0, true);
        assert_eq!(p10.audio_kbps, 96);
        assert!(p10.video_kbps > 6_500);
        assert_eq!(p10.scale_height, None);

        // 30s clip -> ~2500k total -> > 1500k video, no downscale
        let p30 = compute_export_plan(ExportPreset::Discord10MB, 30.0, true);
        assert_eq!(p30.audio_kbps, 96);
        assert!(p30.video_kbps > 2_000 && p30.video_kbps < 2_500);
        assert_eq!(p30.scale_height, None);

        // 60s clip -> 64k audio, video < 1500 -> smart downscale to 720p
        let p60 = compute_export_plan(ExportPreset::Discord10MB, 60.0, true);
        assert_eq!(p60.audio_kbps, 64);
        assert!(p60.video_kbps < 1_500 && p60.video_kbps >= 700);
        assert_eq!(p60.scale_height, Some(720));

        // 120s clip -> video < 700 -> smart downscale to 480p
        let p120 = compute_export_plan(ExportPreset::Discord10MB, 120.0, true);
        assert_eq!(p120.audio_kbps, 64);
        assert!(p120.video_kbps < 700);
        assert_eq!(p120.scale_height, Some(480));

        // Muted clip -> 0 audio kbps
        let muted = compute_export_plan(ExportPreset::Discord10MB, 30.0, false);
        assert_eq!(muted.audio_kbps, 0);
        assert!(muted.video_kbps > p30.video_kbps);
    }

    #[test]
    fn parses_ffmpeg_progress_lines() {
        assert_eq!(parse_ffmpeg_progress_line("out_time_us=5000000", 10.0), Some(0.5));
        assert_eq!(parse_ffmpeg_progress_line("progress=end", 10.0), Some(1.0));
        assert_eq!(parse_ffmpeg_progress_line("bitrate=1200kbits/s", 10.0), None);
    }

    #[test]
    fn live_discord_export_mixes_dual_audio_and_fits_under_limit() {
        let Ok(paths) = FfmpegPaths::discover() else {
            return;
        };

        let tmp = TempDir::new().expect("tempdir");
        let input = tmp.path().join("source.mp4");
        let status = command_no_window(&paths.ffmpeg)
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=640x360:rate=30:duration=4",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=4",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=880:sample_rate=48000:duration=4",
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-map",
                "2:a",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-ac",
                "2",
                "-b:a",
                "128k",
            ])
            .arg(&input)
            .status()
            .expect("create dual-track source");
        assert!(status.success());

        let out_discord = unique_export_path(&input, ExportPreset::Discord10MB);
        let mut seen_progress = Vec::new();
        let res = export_clip(
            &input,
            &out_discord,
            &ExportOptions {
                preset: ExportPreset::Discord10MB,
                start_secs: 0.5,
                end_secs: 3.5,
                keep_track_1: true,
                keep_track_2: true,
                two_pass_cpu: false,
                encoder: VideoEncoder::CpuLibx264,
            },
            &paths,
            |p| seen_progress.push(p),
        )
        .expect("discord export");

        assert!(res.size_bytes <= DISCORD_HARD_CEILING_BYTES);
        assert_eq!(seen_progress.last().copied(), Some(1.0));

        let probed = probe_media_streams(&paths, &out_discord).expect("probe discord output");
        assert_eq!(probed.video.codec_name, "h264");
        // Both tracks mixed into 1 stereo track for Discord/Telegram compatibility
        assert_eq!(probed.audio_streams.len(), 1);
        assert_eq!(probed.audio_streams[0].channels, 2);

        // Also test GIF 15fps export
        let out_gif = unique_export_path(&input, ExportPreset::Gif15Fps);
        let gif_res = export_clip(
            &input,
            &out_gif,
            &ExportOptions {
                preset: ExportPreset::Gif15Fps,
                start_secs: 0.0,
                end_secs: 1.5,
                keep_track_1: false,
                keep_track_2: false,
                two_pass_cpu: false,
                encoder: VideoEncoder::CpuLibx264,
            },
            &paths,
            |_| {},
        )
        .expect("gif export");
        assert!(gif_res.size_bytes > 100);
        let header = fs::read(&out_gif).expect("read gif");
        assert_eq!(&header[..3], b"GIF");
    }
}
