use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use crate::capture_probe::probe_media_streams;
use crate::clip_saver::{generate_thumbnail, thumbnail_path_for_clip};
use crate::error::{ClipperError, Result};
use crate::ffmpeg::{command_no_window, FfmpegPaths};

/// Cached metadata for a single `.mp4` clip in `clips_dir`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClipMetadata {
    pub path: PathBuf,
    pub file_name: String,
    pub thumb_path: Option<PathBuf>,
    pub size_bytes: u64,
    pub modified_unix_secs: u64,
    pub duration_secs: f64,
    pub width: u32,
    pub height: u32,
    pub audio_track_count: usize,
}

/// Options controlling lossless trimming and audio track selection.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrimOptions {
    pub start_secs: f64,
    pub end_secs: f64,
    pub keep_track_1: bool,
    pub keep_track_2: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct ClipIndexCache {
    entries: HashMap<String, ClipMetadata>,
}

fn file_mtime_unix_secs(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn index_cache_path(clips_dir: &Path) -> PathBuf {
    clips_dir.join(".thumbs").join("index.json")
}

fn load_index_cache(clips_dir: &Path) -> ClipIndexCache {
    let path = index_cache_path(clips_dir);
    let Ok(raw) = fs::read_to_string(path) else {
        return ClipIndexCache::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_index_cache(clips_dir: &Path, cache: &ClipIndexCache) {
    let path = index_cache_path(clips_dir);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(cache) {
        let _ = fs::write(path, json.as_bytes());
    }
}

/// Scans `clips_dir` for `.mp4` clips, reusing `<clips_dir>/.thumbs/index.json` when `(size, mtime)` matches.
///
/// Results are sorted newest-first (`modified_unix_secs` descending, then `file_name` descending).
pub fn scan_clips_dir(clips_dir: &Path, paths: &FfmpegPaths) -> Result<Vec<ClipMetadata>> {
    if !clips_dir.exists() {
        return Ok(Vec::new());
    }

    let old_cache = load_index_cache(clips_dir);
    let mut new_cache = ClipIndexCache::default();
    let mut clips = Vec::new();

    let entries = fs::read_dir(clips_dir).map_err(|source| ClipperError::Io {
        path: clips_dir.to_path_buf(),
        source,
    })?;

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if !ext.eq_ignore_ascii_case("mp4") {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()).map(str::to_string) else {
            continue;
        };
        if file_name.ends_with(".rustclip_tmp.mp4") || file_name.ends_with(".bak.mp4") {
            continue;
        }

        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let size_bytes = meta.len();
        if size_bytes == 0 {
            continue;
        }
        let modified_unix_secs = file_mtime_unix_secs(&meta);

        let expected_thumb = thumbnail_path_for_clip(&path);
        let existing_thumb = expected_thumb.is_file().then_some(expected_thumb);

        let item = match old_cache.entries.get(&file_name) {
            Some(cached)
                if cached.size_bytes == size_bytes
                    && cached.modified_unix_secs == modified_unix_secs
                    && cached.duration_secs > 0.0 =>
            {
                let mut cloned = cached.clone();
                cloned.path = path;
                cloned.thumb_path = existing_thumb.or_else(|| cached.thumb_path.clone().filter(|p| p.is_file()));
                cloned
            }
            _ => match probe_media_streams(paths, &path) {
                Ok(summary) => ClipMetadata {
                    path,
                    file_name: file_name.clone(),
                    thumb_path: existing_thumb,
                    size_bytes,
                    modified_unix_secs,
                    duration_secs: summary.video.duration_secs,
                    width: summary.video.width,
                    height: summary.video.height,
                    audio_track_count: summary.audio_streams.len(),
                },
                Err(err) => {
                    tracing::debug!(file = %file_name, error = %err, "skipping unreadable mp4 during scan");
                    continue;
                }
            },
        };

        new_cache.entries.insert(file_name, item.clone());
        clips.push(item);
    }

    clips.sort_by(|a, b| {
        b.modified_unix_secs
            .cmp(&a.modified_unix_secs)
            .then_with(|| b.file_name.cmp(&a.file_name))
    });

    save_index_cache(clips_dir, &new_cache);
    Ok(clips)
}

/// Generates (or loads from `.thumbs/`) `frame_count` evenly spaced JPEG thumbnails for timeline filmstrip.
pub fn extract_filmstrip(
    paths: &FfmpegPaths,
    clip_path: &Path,
    duration_secs: f64,
    frame_count: usize,
) -> Result<Vec<PathBuf>> {
    let count = frame_count.clamp(2, 24);
    let parent = clip_path.parent().unwrap_or_else(|| Path::new("."));
    let stem = clip_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("clip");
    let mtime = fs::metadata(clip_path)
        .map(|m| file_mtime_unix_secs(&m))
        .unwrap_or(0);

    let strip_dir = parent.join(".thumbs").join(format!("strip_{stem}_{mtime}"));
    fs::create_dir_all(&strip_dir).map_err(|source| ClipperError::Io {
        path: strip_dir.clone(),
        source,
    })?;

    let mut expected_paths = Vec::with_capacity(count);
    for idx in 1..=count {
        expected_paths.push(strip_dir.join(format!("frame_{idx:02}.jpg")));
    }

    if expected_paths.iter().all(|p| p.is_file()) {
        return Ok(expected_paths);
    }

    let safe_dur = duration_secs.max(0.5);
    let fps_expr = (count as f64 / safe_dur).max(0.05);
    let vf_filter = format!("fps={fps_expr:.6},scale=160:-1");
    let out_pattern = strip_dir.join("frame_%02d.jpg");

    let output = command_no_window(&paths.ffmpeg)
        .args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
        .arg(clip_path)
        .args(["-vf", &vf_filter, "-frames:v", &count.to_string(), "-q:v", "6"])
        .arg(&out_pattern)
        .output()
        .map_err(|err| ClipperError::ExternalCommand {
            program: paths.ffmpeg.display().to_string(),
            message: format!("failed to extract filmstrip: {err}"),
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(ClipperError::ExternalCommand {
            program: paths.ffmpeg.display().to_string(),
            message: if stderr.is_empty() {
                format!("filmstrip ffmpeg exited with {}", output.status)
            } else {
                stderr
            },
        });
    }

    let existing: Vec<PathBuf> = expected_paths.into_iter().filter(|p| p.is_file()).collect();
    if existing.is_empty() {
        return Err(ClipperError::ProbeValidation(
            "filmstrip extraction produced zero frames".to_string(),
        ));
    }

    Ok(existing)
}

/// Extracts a single JPEG preview frame at `timestamp_secs` directly into RAM (`pipe:1`).
pub fn extract_preview_frame(
    paths: &FfmpegPaths,
    clip_path: &Path,
    timestamp_secs: f64,
) -> Result<Vec<u8>> {
    let clamped = timestamp_secs.max(0.0);
    let candidates = [clamped, (clamped - 0.35).max(0.0), 0.0];

    for ts in candidates {
        let ts_arg = format!("{ts:.3}");
        let output = command_no_window(&paths.ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-ss",
                &ts_arg,
                "-i",
            ])
            .arg(clip_path)
            .args([
                "-frames:v",
                "1",
                "-vf",
                "scale=960:-1",
                "-f",
                "image2pipe",
                "-vcodec",
                "mjpeg",
                "-q:v",
                "4",
                "pipe:1",
            ])
            .output()
            .map_err(|err| ClipperError::ExternalCommand {
                program: paths.ffmpeg.display().to_string(),
                message: format!("failed to extract preview frame: {err}"),
            })?;

        if output.status.success() && output.stdout.len() > 32 {
            return Ok(output.stdout);
        }
    }

    Err(ClipperError::ProbeValidation(format!(
        "failed to extract preview frame at {clamped:.2}s from {}",
        clip_path.display()
    )))
}

/// Computes normalized (`0.0..=1.0`) audio peak amplitudes across `num_bars` buckets via `ffmpeg`.
///
/// Returns an all-zero vector if the clip has no audio stream.
pub fn extract_waveform(
    paths: &FfmpegPaths,
    clip_path: &Path,
    num_bars: usize,
) -> Result<Vec<f32>> {
    let bars = num_bars.clamp(16, 512);
    let output = command_no_window(&paths.ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(clip_path)
        .args(["-vn", "-ac", "1", "-ar", "8000", "-f", "s16le", "pipe:1"])
        .output()
        .map_err(|err| ClipperError::ExternalCommand {
            program: paths.ffmpeg.display().to_string(),
            message: format!("failed to extract audio waveform: {err}"),
        })?;

    if !output.status.success() || output.stdout.len() < 2 {
        return Ok(vec![0.0; bars]);
    }

    let (sample_chunks, _) = output.stdout.as_chunks::<2>();
    let total_samples = sample_chunks.len();
    if total_samples == 0 {
        return Ok(vec![0.0; bars]);
    }

    let mut peaks = vec![0.0f32; bars];
    for (bar_idx, peak_slot) in peaks.iter_mut().enumerate() {
        let start = (bar_idx * total_samples) / bars;
        let end = (((bar_idx + 1) * total_samples) / bars).max(start + 1).min(total_samples);
        let mut max_abs = 0.0f32;
        for pair in &sample_chunks[start..end] {
            let sample = i16::from_le_bytes(*pair);
            let norm = (f32::from(sample).abs() / 32768.0).min(1.0);
            if norm > max_abs {
                max_abs = norm;
            }
        }
        *peak_slot = max_abs;
    }

    Ok(peaks)
}

/// Builds lossless FFmpeg `-c copy` trimming arguments with per-track audio selection.
pub fn build_trim_lossless_args(
    input: &Path,
    output: &Path,
    opts: &TrimOptions,
    audio_track_count: usize,
) -> Result<Vec<OsString>> {
    if opts.start_secs < 0.0 || !opts.start_secs.is_finite() || !opts.end_secs.is_finite() {
        return Err(ClipperError::ConfigValidation {
            field: "trim_range",
            message: "start and end timestamps must be finite and >= 0".to_string(),
        });
    }
    if opts.end_secs <= opts.start_secs + 0.1 {
        return Err(ClipperError::ConfigValidation {
            field: "trim_range",
            message: format!(
                "trim end ({:.2}s) must be at least 0.1s after start ({:.2}s)",
                opts.end_secs, opts.start_secs
            ),
        });
    }

    let mut args: Vec<OsString> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-ss".into(),
        format!("{:.3}", opts.start_secs).into(),
        "-to".into(),
        format!("{:.3}", opts.end_secs).into(),
        "-i".into(),
        input.as_os_str().to_os_string(),
        "-map".into(),
        "0:v:0".into(),
    ];

    let mut mapped_audio = 0usize;
    if audio_track_count >= 1 && opts.keep_track_1 {
        args.push("-map".into());
        args.push("0:a:0".into());
        mapped_audio += 1;
    }
    if audio_track_count >= 2 && opts.keep_track_2 {
        args.push("-map".into());
        args.push("0:a:1".into());
        mapped_audio += 1;
    }

    if mapped_audio == 0 {
        args.push("-an".into());
    }

    args.extend([
        "-c".into(),
        "copy".into(),
        "-movflags".into(),
        "+faststart".into(),
        output.as_os_str().to_os_string(),
    ]);

    Ok(args)
}

/// Builds a non-colliding `<stem>_trimmed.mp4` path beside `input`.
pub fn unique_trimmed_path(input: &Path) -> PathBuf {
    let parent = input.parent().unwrap_or_else(|| Path::new("."));
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("clip");

    let primary = parent.join(format!("{stem}_trimmed.mp4"));
    if !primary.exists() {
        return primary;
    }

    let mut idx = 1usize;
    loop {
        let candidate = parent.join(format!("{stem}_trimmed_{idx}.mp4"));
        if !candidate.exists() {
            return candidate;
        }
        idx += 1;
    }
}

/// Instantly trims `input` to `output` without re-encoding (`-c copy`), keeping chosen audio tracks.
pub fn trim_lossless(
    input: &Path,
    output: &Path,
    start_sec: f64,
    end_sec: f64,
    keep_track_1: bool,
    keep_track_2: bool,
    paths: &FfmpegPaths,
) -> Result<PathBuf> {
    let summary = probe_media_streams(paths, input)?;
    let opts = TrimOptions {
        start_secs: start_sec,
        end_secs: end_sec,
        keep_track_1,
        keep_track_2,
    };

    let args = build_trim_lossless_args(input, output, &opts, summary.audio_streams.len())?;

    if let Some(parent) = output.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|source| ClipperError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let out = command_no_window(&paths.ffmpeg)
        .args(&args)
        .output()
        .map_err(|err| ClipperError::ExternalCommand {
            program: paths.ffmpeg.display().to_string(),
            message: format!("failed to run lossless trim: {err}"),
        })?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(ClipperError::ExternalCommand {
            program: paths.ffmpeg.display().to_string(),
            message: if stderr.is_empty() {
                format!("trim exited with status {}", out.status)
            } else {
                stderr
            },
        });
    }

    let thumb = thumbnail_path_for_clip(output);
    let _ = generate_thumbnail(paths, output, &thumb);

    Ok(output.to_path_buf())
}

/// Trims `input` into a temporary file, backs up the original as `<stem>.bak.mp4`, and replaces `input`.
pub fn trim_replace_with_backup(
    input: &Path,
    start_sec: f64,
    end_sec: f64,
    keep_track_1: bool,
    keep_track_2: bool,
    paths: &FfmpegPaths,
) -> Result<PathBuf> {
    let parent = input.parent().unwrap_or_else(|| Path::new("."));
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("clip");

    let tmp_out = parent.join(format!("{stem}.rustclip_tmp.mp4"));
    let backup_path = parent.join(format!("{stem}.bak.mp4"));

    trim_lossless(
        input,
        &tmp_out,
        start_sec,
        end_sec,
        keep_track_1,
        keep_track_2,
        paths,
    )?;

    if backup_path.exists() {
        let _ = fs::remove_file(&backup_path);
    }

    fs::rename(input, &backup_path).map_err(|source| ClipperError::Io {
        path: input.to_path_buf(),
        source,
    })?;

    if let Err(source) = fs::rename(&tmp_out, input) {
        // Restore original if replacing failed.
        let _ = fs::rename(&backup_path, input);
        return Err(ClipperError::Io {
            path: input.to_path_buf(),
            source,
        });
    }

    let thumb = thumbnail_path_for_clip(input);
    let _ = generate_thumbnail(paths, input, &thumb);

    Ok(input.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn build_trim_args_handles_audio_track_toggles() {
        let inp = Path::new("clip.mp4");
        let out = Path::new("clip_trimmed.mp4");

        let both = build_trim_lossless_args(
            inp,
            out,
            &TrimOptions {
                start_secs: 2.0,
                end_secs: 10.5,
                keep_track_1: true,
                keep_track_2: true,
            },
            2,
        )
        .expect("both");
        let both_str: Vec<String> = both.iter().map(|s| s.to_string_lossy().into_owned()).collect();
        assert!(both_str.windows(2).any(|w| w == ["-map", "0:v:0"]));
        assert!(both_str.windows(2).any(|w| w == ["-map", "0:a:0"]));
        assert!(both_str.windows(2).any(|w| w == ["-map", "0:a:1"]));
        assert!(!both_str.iter().any(|s| s == "-an"));

        let track1_only = build_trim_lossless_args(
            inp,
            out,
            &TrimOptions {
                start_secs: 0.0,
                end_secs: 5.0,
                keep_track_1: true,
                keep_track_2: false,
            },
            2,
        )
        .expect("track1 only");
        let t1_str: Vec<String> = track1_only
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert!(t1_str.windows(2).any(|w| w == ["-map", "0:a:0"]));
        assert!(!t1_str.windows(2).any(|w| w == ["-map", "0:a:1"]));

        let muted = build_trim_lossless_args(
            inp,
            out,
            &TrimOptions {
                start_secs: 0.0,
                end_secs: 5.0,
                keep_track_1: false,
                keep_track_2: false,
            },
            2,
        )
        .expect("muted");
        let muted_str: Vec<String> = muted
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert!(muted_str.iter().any(|s| s == "-an"));
    }

    #[test]
    fn live_clip_inspect_scan_filmstrip_waveform_and_lossless_trim() {
        let Ok(paths) = FfmpegPaths::discover() else {
            return;
        };

        let tmp = TempDir::new().expect("tempdir");
        let clips_dir = tmp.path().join("Клипы");
        fs::create_dir_all(&clips_dir).expect("mkdir");
        let clip_path = clips_dir.join("Clip_2026-12-09_10-00-00.mp4");

        // Build a 4-second synthetic clip with 2 AAC audio tracks and 1s keyframe cadence.
        let status = command_no_window(&paths.ffmpeg)
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x240:rate=30:duration=4",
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
                "-g",
                "30",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-ac",
                "2",
                "-b:a",
                "128k",
            ])
            .arg(&clip_path)
            .status()
            .expect("generate 4s dual-track test clip");
        assert!(status.success());

        // Scan and verify JSON cache creation.
        let scanned = scan_clips_dir(&clips_dir, &paths).expect("scan_clips_dir");
        assert_eq!(scanned.len(), 1);
        assert_eq!(scanned[0].audio_track_count, 2);
        assert!(index_cache_path(&clips_dir).is_file());

        // Second scan hits cache cleanly.
        let scanned_cached = scan_clips_dir(&clips_dir, &paths).expect("cached scan");
        assert_eq!(scanned_cached, scanned);

        // Extract filmstrip, preview frame, and waveform.
        let strip = extract_filmstrip(&paths, &clip_path, scanned[0].duration_secs, 8)
            .expect("extract filmstrip");
        assert!(!strip.is_empty());

        let preview_jpg =
            extract_preview_frame(&paths, &clip_path, 2.0).expect("extract preview frame");
        assert_eq!(&preview_jpg[..2], &[0xFF, 0xD8]);

        let wave = extract_waveform(&paths, &clip_path, 40).expect("extract waveform");
        assert_eq!(wave.len(), 40);
        assert!(wave.iter().any(|&v| v > 0.05));

        // Lossless trim keeping ONLY track 1.
        let trimmed_path = unique_trimmed_path(&clip_path);
        trim_lossless(&clip_path, &trimmed_path, 1.0, 3.0, true, false, &paths)
            .expect("trim_lossless");

        let trimmed_probe = probe_media_streams(&paths, &trimmed_path).expect("probe trimmed");
        assert_eq!(trimmed_probe.video.codec_name, "h264");
        assert_eq!(trimmed_probe.audio_streams.len(), 1);
        assert!((1.2..=3.2).contains(&trimmed_probe.video.duration_secs));
    }
}
