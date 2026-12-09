use std::fs;
use std::path::{Path, PathBuf};

use chrono::Local;

use crate::capture_probe::probe_media_streams;
use crate::error::{ClipperError, Result};
use crate::ffmpeg::{command_no_window, FfmpegPaths};
use crate::recorder::remux_mpegts_to_mp4;

/// Metadata about a clip saved from the in-memory ring buffer to disk.
#[derive(Debug, Clone, PartialEq)]
pub struct SavedClip {
    pub path: PathBuf,
    pub thumb_path: Option<PathBuf>,
    pub duration_secs: f64,
    pub size_bytes: u64,
}

/// Builds a non-colliding `.mp4` path inside `clips_dir` (`<stem>.mp4`, `_1.mp4`, `_2.mp4`, ...).
pub fn unique_clip_path(clips_dir: &Path, stem: &str) -> PathBuf {
    let primary = clips_dir.join(format!("{stem}.mp4"));
    if !primary.exists() {
        return primary;
    }

    let mut suffix = 1usize;
    loop {
        let candidate = clips_dir.join(format!("{stem}_{suffix}.mp4"));
        if !candidate.exists() {
            return candidate;
        }
        suffix += 1;
    }
}

/// Returns `<clip_parent>/.thumbs/<clip_stem>.jpg` for a saved `.mp4` clip.
pub fn thumbnail_path_for_clip(clip_path: &Path) -> PathBuf {
    let parent = clip_path.parent().unwrap_or_else(|| Path::new("."));
    let stem = clip_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("clip");
    parent.join(".thumbs").join(format!("{stem}.jpg"))
}

/// Extracts a 480px-wide JPEG thumbnail for `clip_path` into `thumb_path`.
pub fn generate_thumbnail(paths: &FfmpegPaths, clip_path: &Path, thumb_path: &Path) -> Result<()> {
    if let Some(parent) = thumb_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|source| ClipperError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    for seek in ["00:00:01", "00:00:00"] {
        let output = command_no_window(&paths.ffmpeg)
            .args(["-y", "-hide_banner", "-loglevel", "error", "-ss", seek, "-i"])
            .arg(clip_path)
            .args(["-frames:v", "1", "-vf", "scale=480:-1"])
            .arg(thumb_path)
            .output()
            .map_err(|err| ClipperError::ExternalCommand {
                program: paths.ffmpeg.display().to_string(),
                message: format!("failed to spawn ffmpeg for thumbnail: {err}"),
            })?;

        if output.status.success()
            && fs::metadata(thumb_path).map(|m| m.len() > 0).unwrap_or(false)
        {
            return Ok(());
        }
    }

    Err(ClipperError::ProbeValidation(format!(
        "failed to extract thumbnail for {}",
        clip_path.display()
    )))
}

/// Instantly remuxes `ts_bytes` from RAM into `Clip_YYYY-MM-DD_HH-MM-SS.mp4` and extracts a `.thumbs/` preview.
pub fn save_snapshot_to_mp4(
    ts_bytes: Vec<u8>,
    paths: &FfmpegPaths,
    clips_dir: &Path,
) -> Result<SavedClip> {
    fs::create_dir_all(clips_dir).map_err(|source| ClipperError::Io {
        path: clips_dir.to_path_buf(),
        source,
    })?;

    let stem = Local::now().format("Clip_%Y-%m-%d_%H-%M-%S").to_string();
    let clip_path = unique_clip_path(clips_dir, &stem);

    remux_mpegts_to_mp4(paths, &ts_bytes, &clip_path)?;

    let size_bytes = fs::metadata(&clip_path)
        .map_err(|source| ClipperError::Io {
            path: clip_path.clone(),
            source,
        })?
        .len();

    let duration_secs = match probe_media_streams(paths, &clip_path) {
        Ok(summary) => summary.video.duration_secs,
        Err(err) => {
            tracing::warn!(path = %clip_path.display(), error = %err, "ffprobe duration lookup failed after save");
            0.0
        }
    };

    let candidate_thumb = thumbnail_path_for_clip(&clip_path);
    let thumb_path = match generate_thumbnail(paths, &clip_path, &candidate_thumb) {
        Ok(()) => Some(candidate_thumb),
        Err(err) => {
            tracing::warn!(
                clip = %clip_path.display(),
                error = %err,
                "thumbnail generation failed; clip MP4 was saved"
            );
            None
        }
    };

    Ok(SavedClip {
        path: clip_path,
        thumb_path,
        duration_secs,
        size_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn unique_clip_path_appends_numeric_suffix_on_collision() {
        let tmp = TempDir::new().expect("tempdir");
        let dir = tmp.path();

        let p0 = unique_clip_path(dir, "Clip_2026-12-09_12-00-00");
        assert_eq!(p0, dir.join("Clip_2026-12-09_12-00-00.mp4"));
        fs::write(&p0, b"mp4").expect("write p0");

        let p1 = unique_clip_path(dir, "Clip_2026-12-09_12-00-00");
        assert_eq!(p1, dir.join("Clip_2026-12-09_12-00-00_1.mp4"));
        fs::write(&p1, b"mp4").expect("write p1");

        let p2 = unique_clip_path(dir, "Clip_2026-12-09_12-00-00");
        assert_eq!(p2, dir.join("Clip_2026-12-09_12-00-00_2.mp4"));
    }

    #[test]
    fn thumbnail_path_uses_hidden_thumbs_subdir() {
        let clip = PathBuf::from("/tmp/Клипы с пробелами/Clip_2026-12-09_12-00-00.mp4");
        assert_eq!(
            thumbnail_path_for_clip(&clip),
            PathBuf::from("/tmp/Клипы с пробелами/.thumbs/Clip_2026-12-09_12-00-00.jpg")
        );
    }

    #[test]
    fn live_save_snapshot_to_mp4_creates_valid_mp4_and_jpeg_thumbnail() {
        let Ok(paths) = FfmpegPaths::discover() else {
            return;
        };

        let ts_output = command_no_window(&paths.ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=640x360:rate=30:duration=2.5",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-f",
                "mpegts",
                "pipe:1",
            ])
            .output()
            .expect("generate synthetic ts");
        assert!(ts_output.status.success());

        let tmp = TempDir::new().expect("tempdir");
        let clips_dir = tmp.path().join("Клипы RustClip");
        let saved = save_snapshot_to_mp4(ts_output.stdout, &paths, &clips_dir)
            .expect("save_snapshot_to_mp4 must succeed");

        assert!(saved.path.exists());
        assert!(saved.size_bytes > 0);
        assert!(saved.duration_secs >= 1.5);

        let thumb = saved.thumb_path.expect("thumbnail must be created");
        assert!(thumb.exists());
        let jpg_bytes = fs::read(&thumb).expect("read thumbnail");
        assert!(jpg_bytes.len() > 100);
        assert_eq!(&jpg_bytes[..2], &[0xFF, 0xD8], "must be valid JPEG header");
    }
}
