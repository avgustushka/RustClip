use std::env;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::{ClipperError, Result};

#[cfg(windows)]
pub const FFMPEG_BIN_NAME: &str = "ffmpeg.exe";
#[cfg(not(windows))]
pub const FFMPEG_BIN_NAME: &str = "ffmpeg";

#[cfg(windows)]
pub const FFPROBE_BIN_NAME: &str = "ffprobe.exe";
#[cfg(not(windows))]
pub const FFPROBE_BIN_NAME: &str = "ffprobe";

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Resolved paths to the `ffmpeg` and `ffprobe` executables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfmpegPaths {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
}

impl FfmpegPaths {
    /// Discovers `ffmpeg` and `ffprobe` by checking the executable directory first, then `PATH`.
    pub fn discover() -> Result<Self> {
        let exe_dir = env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf));
        let path_var = env::var_os("PATH");
        Self::discover_with_dirs(exe_dir.as_deref(), path_var.as_deref())
    }

    /// Discovers `ffmpeg` and `ffprobe` using explicit search directories (useful for tests).
    pub fn discover_with_dirs(exe_dir: Option<&Path>, path_var: Option<&OsStr>) -> Result<Self> {
        let mut search_dirs = Vec::new();
        if let Some(dir) = exe_dir {
            search_dirs.push(dir.to_path_buf());
        }
        if let Some(path_os) = path_var {
            search_dirs.extend(env::split_paths(path_os));
        }

        let ffmpeg = find_binary_in_dirs(FFMPEG_BIN_NAME, &search_dirs)?;
        let ffprobe = find_binary_in_dirs(FFPROBE_BIN_NAME, &search_dirs)?;

        Ok(Self { ffmpeg, ffprobe })
    }
}

fn find_binary_in_dirs(binary_name: &str, dirs: &[PathBuf]) -> Result<PathBuf> {
    for dir in dirs {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(binary_name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }

    let searched = if dirs.is_empty() {
        "<no directories available>".to_string()
    } else {
        dirs.iter()
            .map(|d| d.display().to_string())
            .collect::<Vec<_>>()
            .join("; ")
    };

    Err(ClipperError::FfmpegNotFound {
        binary: binary_name.to_string(),
        searched,
    })
}

/// Builds a `std::process::Command` that suppresses console window flashes on Windows.
pub fn command_no_window(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let _ = &mut cmd;
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn discover_prefers_exe_dir_over_path_and_handles_cyrillic_and_spaces() {
        let tmp = TempDir::new().expect("tempdir");
        let exe_dir = tmp.path().join("Папка программы with spaces");
        let path_dir = tmp.path().join("System Bin Folder");
        fs::create_dir_all(&exe_dir).expect("mkdir exe_dir");
        fs::create_dir_all(&path_dir).expect("mkdir path_dir");

        let exe_ffmpeg = exe_dir.join(FFMPEG_BIN_NAME);
        let exe_ffprobe = exe_dir.join(FFPROBE_BIN_NAME);
        let path_ffmpeg = path_dir.join(FFMPEG_BIN_NAME);
        let path_ffprobe = path_dir.join(FFPROBE_BIN_NAME);

        fs::write(&exe_ffmpeg, b"").expect("write exe ffmpeg");
        fs::write(&exe_ffprobe, b"").expect("write exe ffprobe");
        fs::write(&path_ffmpeg, b"").expect("write path ffmpeg");
        fs::write(&path_ffprobe, b"").expect("write path ffprobe");

        let joined_path = env::join_paths([&path_dir]).expect("join paths");
        let found = FfmpegPaths::discover_with_dirs(Some(&exe_dir), Some(joined_path.as_os_str()))
            .expect("should resolve from exe_dir");

        assert_eq!(found.ffmpeg, exe_ffmpeg);
        assert_eq!(found.ffprobe, exe_ffprobe);
    }

    #[test]
    fn discover_falls_back_to_path_when_exe_dir_missing_binaries() {
        let tmp = TempDir::new().expect("tempdir");
        let exe_dir = tmp.path().join("EmptyExeDir");
        let path_dir = tmp.path().join("FFmpeg Папка Bin");
        fs::create_dir_all(&exe_dir).expect("mkdir exe_dir");
        fs::create_dir_all(&path_dir).expect("mkdir path_dir");

        let path_ffmpeg = path_dir.join(FFMPEG_BIN_NAME);
        let path_ffprobe = path_dir.join(FFPROBE_BIN_NAME);
        fs::write(&path_ffmpeg, b"").expect("write path ffmpeg");
        fs::write(&path_ffprobe, b"").expect("write path ffprobe");

        let joined_path = env::join_paths([&path_dir]).expect("join paths");
        let found = FfmpegPaths::discover_with_dirs(Some(&exe_dir), Some(joined_path.as_os_str()))
            .expect("should fall back to PATH");

        assert_eq!(found.ffmpeg, path_ffmpeg);
        assert_eq!(found.ffprobe, path_ffprobe);
    }

    #[test]
    fn discover_returns_helpful_error_when_missing() {
        let tmp = TempDir::new().expect("tempdir");
        let empty_dir = tmp.path().join("empty");
        fs::create_dir_all(&empty_dir).expect("mkdir");

        let joined_path = env::join_paths([&empty_dir]).expect("join");
        let err = FfmpegPaths::discover_with_dirs(Some(&empty_dir), Some(joined_path.as_os_str()))
            .expect_err("must fail when binaries are absent");

        let msg = err.to_string();
        assert!(msg.contains(FFMPEG_BIN_NAME));
        assert!(msg.contains("PATH"));
        assert!(msg.contains(&empty_dir.display().to_string()));
    }
}
