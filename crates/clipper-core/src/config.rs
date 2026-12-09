use std::fs;
use std::path::{Path, PathBuf};

use directories::{BaseDirs, UserDirs};
use serde::{Deserialize, Serialize};

use crate::error::{ClipperError, Result};

pub const MIN_BUFFER_SECONDS: u32 = 5;
pub const MAX_BUFFER_SECONDS: u32 = 300;
pub const MIN_FPS: u32 = 15;
pub const MAX_FPS: u32 = 120;
pub const MIN_VIDEO_BITRATE_KBPS: u32 = 1_000;
pub const MAX_VIDEO_BITRATE_KBPS: u32 = 50_000;
pub const MIN_RAM_LIMIT_MB: usize = 32;
pub const MAX_RAM_LIMIT_MB: usize = 1_024;

/// Preferred video encoder family selected by the user or detected automatically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum EncoderPreference {
    #[default]
    Auto,
    Nvenc,
    Amf,
    Qsv,
    Cpu,
}

/// Persistent user configuration stored as UTF-8 TOML.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub buffer_seconds: u32,
    pub fps: u32,
    pub video_bitrate_kbps: u32,
    pub encoder_preference: EncoderPreference,
    pub monitor_index: usize,
    pub hotkey: String,
    pub clips_dir: PathBuf,
    pub record_system_audio: bool,
    pub record_mic: bool,
    pub mic_device_name: Option<String>,
    pub play_sound_on_save: bool,
    pub ram_limit_mb: usize,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            buffer_seconds: 30,
            fps: 60,
            video_bitrate_kbps: 12_000,
            encoder_preference: EncoderPreference::Auto,
            monitor_index: 0,
            hotkey: "Alt+F10".to_string(),
            clips_dir: default_clips_dir(),
            record_system_audio: true,
            record_mic: false,
            mic_device_name: None,
            play_sound_on_save: true,
            ram_limit_mb: 160,
        }
    }
}

/// Returns `%USERPROFILE%\Videos\RustClip` on Windows (or the user's Videos folder elsewhere).
pub fn default_clips_dir() -> PathBuf {
    if let Some(user_dirs) = UserDirs::new() {
        if let Some(video_dir) = user_dirs.video_dir() {
            return video_dir.join("RustClip");
        }
        return user_dirs.home_dir().join("Videos").join("RustClip");
    }
    PathBuf::from("RustClip")
}

/// Returns `%APPDATA%\RustClip` on Windows (or the platform config dir elsewhere).
pub fn default_config_dir() -> Result<PathBuf> {
    let base_dirs = BaseDirs::new()
        .ok_or_else(|| ClipperError::Environment("could not resolve base user directories".into()))?;
    Ok(base_dirs.config_dir().join("RustClip"))
}

/// Returns `%APPDATA%\RustClip\config.toml` on Windows.
pub fn default_config_path() -> Result<PathBuf> {
    Ok(default_config_dir()?.join("config.toml"))
}

/// Returns `%LOCALAPPDATA%\RustClip\logs` on Windows (or the local data dir elsewhere).
pub fn default_logs_dir() -> Result<PathBuf> {
    let base_dirs = BaseDirs::new()
        .ok_or_else(|| ClipperError::Environment("could not resolve base user directories".into()))?;
    Ok(base_dirs.data_local_dir().join("RustClip").join("logs"))
}

fn validate_range<T: PartialOrd + std::fmt::Display>(
    field: &'static str,
    value: T,
    min: T,
    max: T,
) -> Result<()> {
    if value < min || value > max {
        return Err(ClipperError::ConfigValidation {
            field,
            message: format!("must be in {min}..={max}, got {value}"),
        });
    }
    Ok(())
}

impl AppConfig {
    /// Validates all numeric bounds and required string/path fields.
    pub fn validate(&self) -> Result<()> {
        validate_range(
            "buffer_seconds",
            self.buffer_seconds,
            MIN_BUFFER_SECONDS,
            MAX_BUFFER_SECONDS,
        )?;
        validate_range("fps", self.fps, MIN_FPS, MAX_FPS)?;
        validate_range(
            "video_bitrate_kbps",
            self.video_bitrate_kbps,
            MIN_VIDEO_BITRATE_KBPS,
            MAX_VIDEO_BITRATE_KBPS,
        )?;
        validate_range(
            "ram_limit_mb",
            self.ram_limit_mb,
            MIN_RAM_LIMIT_MB,
            MAX_RAM_LIMIT_MB,
        )?;

        if self.hotkey.trim().is_empty() {
            return Err(ClipperError::ConfigValidation {
                field: "hotkey",
                message: "cannot be empty".to_string(),
            });
        }

        if self.clips_dir.as_os_str().is_empty() {
            return Err(ClipperError::ConfigValidation {
                field: "clips_dir",
                message: "cannot be empty".to_string(),
            });
        }

        Ok(())
    }

    /// Loads config from the default OS location, creating a default TOML file if missing.
    pub fn load_or_create_default() -> Result<Self> {
        let path = default_config_path()?;
        Self::load_or_create_at(&path)
    }

    /// Loads config from `path`, writing and returning `AppConfig::default()` if the file does not exist.
    pub fn load_or_create_at(path: &Path) -> Result<Self> {
        if !path.exists() {
            let cfg = Self::default();
            cfg.save_to(path)?;
            return Ok(cfg);
        }

        let raw = fs::read_to_string(path).map_err(|source| ClipperError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let cfg: Self = toml::from_str(&raw)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Saves config to the default OS location.
    pub fn save(&self) -> Result<()> {
        let path = default_config_path()?;
        self.save_to(&path)
    }

    /// Validates and writes config as pretty UTF-8 TOML to `path`, creating parent directories as needed.
    pub fn save_to(&self, path: &Path) -> Result<()> {
        self.validate()?;

        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent).map_err(|source| ClipperError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }

        let serialized = toml::to_string_pretty(self)?;
        fs::write(path, serialized.as_bytes()).map_err(|source| ClipperError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Ok(())
    }

    /// Creates `clips_dir` if it does not already exist.
    pub fn ensure_clips_dir(&self) -> Result<()> {
        fs::create_dir_all(&self.clips_dir).map_err(|source| ClipperError::Io {
            path: self.clips_dir.clone(),
            source,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn default_config_is_valid_and_matches_spec() {
        let cfg = AppConfig::default();
        assert_eq!(cfg.buffer_seconds, 30);
        assert_eq!(cfg.fps, 60);
        assert_eq!(cfg.video_bitrate_kbps, 12_000);
        assert_eq!(cfg.encoder_preference, EncoderPreference::Auto);
        assert_eq!(cfg.monitor_index, 0);
        assert_eq!(cfg.hotkey, "Alt+F10");
        assert!(cfg.clips_dir.ends_with("RustClip"));
        assert!(cfg.record_system_audio);
        assert!(!cfg.record_mic);
        assert_eq!(cfg.mic_device_name, None);
        assert!(cfg.play_sound_on_save);
        assert_eq!(cfg.ram_limit_mb, 160);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn toml_roundtrip_preserves_cyrillic_and_spaces() {
        let cfg = AppConfig {
            buffer_seconds: 45,
            fps: 120,
            video_bitrate_kbps: 24_000,
            encoder_preference: EncoderPreference::Amf,
            monitor_index: 1,
            hotkey: "Ctrl+Shift+F9".to_string(),
            clips_dir: PathBuf::from(r"C:\Users\Иван Петров\Видео\Мои Клипы"),
            record_system_audio: true,
            record_mic: true,
            mic_device_name: Some("Микрофон (USB Audio)".to_string()),
            play_sound_on_save: false,
            ram_limit_mb: 256,
        };

        let toml_str = toml::to_string_pretty(&cfg).expect("serialize");
        let parsed: AppConfig = toml::from_str(&toml_str).expect("deserialize");
        assert_eq!(parsed, cfg);
        assert!(parsed.validate().is_ok());
    }

    #[test]
    fn partial_toml_fills_missing_fields_with_defaults() {
        let raw = r#"
buffer_seconds = 60
encoder_preference = "nvenc"
"#;
        let parsed: AppConfig = toml::from_str(raw).expect("parse partial");
        let defaults = AppConfig::default();
        assert_eq!(parsed.buffer_seconds, 60);
        assert_eq!(parsed.encoder_preference, EncoderPreference::Nvenc);
        assert_eq!(parsed.fps, defaults.fps);
        assert_eq!(parsed.hotkey, defaults.hotkey);
        assert_eq!(parsed.clips_dir, defaults.clips_dir);
    }

    #[test]
    fn validation_checks_numeric_boundaries() {
        let mut cfg = AppConfig::default();

        // buffer_seconds: 5..=300
        for valid in [5, 300] {
            cfg.buffer_seconds = valid;
            assert!(cfg.validate().is_ok(), "buffer_seconds={valid}");
        }
        for invalid in [4, 301] {
            cfg.buffer_seconds = invalid;
            assert!(matches!(
                cfg.validate(),
                Err(ClipperError::ConfigValidation {
                    field: "buffer_seconds",
                    ..
                })
            ));
        }
        cfg.buffer_seconds = 30;

        // fps: 15..=120
        for valid in [15, 120] {
            cfg.fps = valid;
            assert!(cfg.validate().is_ok(), "fps={valid}");
        }
        for invalid in [14, 121] {
            cfg.fps = invalid;
            assert!(matches!(
                cfg.validate(),
                Err(ClipperError::ConfigValidation { field: "fps", .. })
            ));
        }
        cfg.fps = 60;

        // video_bitrate_kbps: 1000..=50000
        for valid in [1_000, 50_000] {
            cfg.video_bitrate_kbps = valid;
            assert!(cfg.validate().is_ok(), "bitrate={valid}");
        }
        for invalid in [999, 50_001] {
            cfg.video_bitrate_kbps = invalid;
            assert!(matches!(
                cfg.validate(),
                Err(ClipperError::ConfigValidation {
                    field: "video_bitrate_kbps",
                    ..
                })
            ));
        }
        cfg.video_bitrate_kbps = 12_000;

        // ram_limit_mb: 32..=1024
        for valid in [32, 1_024] {
            cfg.ram_limit_mb = valid;
            assert!(cfg.validate().is_ok(), "ram_limit_mb={valid}");
        }
        for invalid in [31, 1_025] {
            cfg.ram_limit_mb = invalid;
            assert!(matches!(
                cfg.validate(),
                Err(ClipperError::ConfigValidation {
                    field: "ram_limit_mb",
                    ..
                })
            ));
        }
    }

    #[test]
    fn validation_rejects_empty_hotkey_and_clips_dir() {
        let mut cfg = AppConfig {
            hotkey: "   ".to_string(),
            ..AppConfig::default()
        };
        assert!(matches!(
            cfg.validate(),
            Err(ClipperError::ConfigValidation {
                field: "hotkey",
                ..
            })
        ));

        cfg.hotkey = "Alt+F10".to_string();
        cfg.clips_dir = PathBuf::new();
        assert!(matches!(
            cfg.validate(),
            Err(ClipperError::ConfigValidation {
                field: "clips_dir",
                ..
            })
        ));
    }

    #[test]
    fn load_or_create_at_creates_and_reloads_with_cyrillic_path() {
        let tmp = TempDir::new().expect("tempdir");
        let cfg_path = tmp
            .path()
            .join("Папка с пробелами")
            .join("RustClip")
            .join("config.toml");

        let created = AppConfig::load_or_create_at(&cfg_path).expect("create default");
        assert!(cfg_path.exists());
        assert_eq!(created, AppConfig::default());

        let reloaded = AppConfig::load_or_create_at(&cfg_path).expect("reload");
        assert_eq!(reloaded, created);
    }

    #[test]
    fn load_or_create_at_rejects_invalid_toml_values() {
        let tmp = TempDir::new().expect("tempdir");
        let cfg_path = tmp.path().join("config.toml");
        fs::write(&cfg_path, "fps = 240\n").expect("write invalid config");

        let err = AppConfig::load_or_create_at(&cfg_path).expect_err("must fail validation");
        assert!(matches!(
            err,
            ClipperError::ConfigValidation { field: "fps", .. }
        ));
    }
}
