use std::path::Path;
use std::process::Child;
use std::sync::Arc;

use crate::encoder::VideoEncoder;
use crate::error::Result;

#[cfg(windows)]
pub mod windows;

/// Metadata describing an audio capture device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDeviceInfo {
    pub name: String,
    pub is_default: bool,
}

/// Metadata describing a physical or virtual display monitor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorInfo {
    pub index: usize,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_rate_hz: u32,
    pub is_primary: bool,
}

/// Guards child processes so no orphan processes remain if the parent exits or crashes.
pub trait ProcessGuard: Send + Sync {
    /// Registers a spawned child process with the OS lifecycle guard.
    fn attach(&self, child: &Child) -> Result<()>;
}

/// No-op process guard placeholder for non-Windows platforms in v1.0.
#[cfg(not(windows))]
#[derive(Debug, Default)]
pub struct NoopProcessGuard;

#[cfg(not(windows))]
impl ProcessGuard for NoopProcessGuard {
    fn attach(&self, _child: &Child) -> Result<()> {
        Ok(())
    }
}

/// Creates the default OS [`ProcessGuard`].
pub fn default_process_guard() -> Result<Box<dyn ProcessGuard>> {
    #[cfg(windows)]
    {
        Ok(Box::new(windows::WinJobObject::new()?))
    }
    #[cfg(not(windows))]
    {
        Ok(Box::new(NoopProcessGuard))
    }
}

/// Abstracts screen capture setup and display enumeration per OS (DXGI on Windows, etc.).
pub trait CaptureBackend: Send + Sync {
    /// Human-readable backend identifier (e.g. `"dxgi-ddagrab"`).
    fn backend_name(&self) -> &'static str;

    /// Returns metadata for available monitors/displays.
    fn list_monitors(&self) -> Result<Vec<MonitorInfo>>;

    /// Builds FFmpeg input options and `-i <source>` arguments for capturing `monitor_index` at `fps`.
    fn build_ffmpeg_video_input(
        &self,
        monitor_index: usize,
        fps: u32,
        encoder: VideoEncoder,
    ) -> Vec<String>;

    /// Builds FFmpeg output video filter arguments (e.g. `-vf hwdownload,...`) placed after all `-i` inputs.
    fn build_ffmpeg_video_filters(&self, _encoder: VideoEncoder) -> Vec<String> {
        Vec::new()
    }
}

/// Fallback capture backend for non-Windows OSes in v1.0 (until ScreenCaptureKit / PipeWire are added).
#[cfg(not(windows))]
#[derive(Debug, Default)]
pub struct UnsupportedCaptureBackend;

#[cfg(not(windows))]
impl CaptureBackend for UnsupportedCaptureBackend {
    fn backend_name(&self) -> &'static str {
        "unsupported"
    }

    fn list_monitors(&self) -> Result<Vec<MonitorInfo>> {
        Err(crate::error::ClipperError::PlatformUnsupported(
            "CaptureBackend (v1.0 supports Windows DXGI ddagrab only)",
        ))
    }

    fn build_ffmpeg_video_input(
        &self,
        _monitor_index: usize,
        _fps: u32,
        _encoder: VideoEncoder,
    ) -> Vec<String> {
        Vec::new()
    }
}

/// Returns the default OS capture backend.
pub fn default_capture_backend() -> Box<dyn CaptureBackend> {
    #[cfg(windows)]
    {
        Box::new(windows::WindowsCaptureBackend)
    }
    #[cfg(not(windows))]
    {
        Box::new(UnsupportedCaptureBackend)
    }
}

/// Abstracts system loopback and microphone device discovery per OS (WASAPI on Windows).
pub trait AudioBackend: Send + Sync {
    /// Lists available microphone / input devices.
    fn list_input_devices(&self) -> Result<Vec<AudioDeviceInfo>>;

    /// Lists available loopback / output devices.
    fn list_loopback_devices(&self) -> Result<Vec<AudioDeviceInfo>>;
}

/// Fallback audio backend for non-Windows OSes in v1.0.
#[cfg(not(windows))]
#[derive(Debug, Default)]
pub struct UnsupportedAudioBackend;

#[cfg(not(windows))]
impl AudioBackend for UnsupportedAudioBackend {
    fn list_input_devices(&self) -> Result<Vec<AudioDeviceInfo>> {
        Err(crate::error::ClipperError::PlatformUnsupported(
            "AudioBackend (v1.0 supports Windows WASAPI only)",
        ))
    }

    fn list_loopback_devices(&self) -> Result<Vec<AudioDeviceInfo>> {
        Err(crate::error::ClipperError::PlatformUnsupported(
            "AudioBackend (v1.0 supports Windows WASAPI only)",
        ))
    }
}

/// Returns the default OS [`AudioBackend`].
pub fn default_audio_backend() -> Box<dyn AudioBackend> {
    #[cfg(windows)]
    {
        Box::new(windows::WasapiAudioBackend)
    }
    #[cfg(not(windows))]
    {
        Box::new(UnsupportedAudioBackend)
    }
}

/// Abstracts an OS inter-process byte stream used to feed raw PCM audio into FFmpeg.
pub trait AudioPipe: Send + Sync {
    /// Returns the input path/URI passed to FFmpeg `-i`.
    fn ffmpeg_input_path(&self) -> String;

    /// Blocks until the FFmpeg client connects or `cancel()` is invoked.
    /// Returns `Ok(true)` if connected, `Ok(false)` if cancelled.
    fn wait_for_client(&self) -> Result<bool>;

    /// Writes all `data` bytes to the connected pipe client.
    /// Returns `Ok(false)` if cancelled or the client disconnected (`BrokenPipe`).
    fn write_all(&self, data: &[u8]) -> Result<bool>;

    /// Wakes any blocked `wait_for_client` / `write_all` call so shutdown never deadlocks.
    fn cancel(&self);

    /// Closes the underlying OS pipe resources.
    fn close(&self);
}

/// Creates a platform-specific [`AudioPipe`] for streaming raw PCM audio into FFmpeg.
pub fn create_audio_pipe(channel_tag: &str) -> Result<Arc<dyn AudioPipe>> {
    #[cfg(windows)]
    {
        Ok(Arc::new(windows::WindowsNamedPipe::create(channel_tag)?))
    }
    #[cfg(not(windows))]
    {
        let _ = channel_tag;
        Err(crate::error::ClipperError::PlatformUnsupported(
            "AudioPipe (v1.0 supports Windows Named Pipes only)",
        ))
    }
}

/// Abstracts OS clipboard integration (e.g. copying exported clip files/paths).
pub trait ClipboardBackend: Send + Sync {
    /// Places a file reference (such as an exported `.mp4`) onto the OS clipboard.
    fn copy_file_to_clipboard(&self, path: &Path) -> Result<()>;
}

/// Fallback clipboard backend for non-Windows OSes in v1.0.
#[cfg(not(windows))]
#[derive(Debug, Default)]
pub struct UnsupportedClipboardBackend;

#[cfg(not(windows))]
impl ClipboardBackend for UnsupportedClipboardBackend {
    fn copy_file_to_clipboard(&self, _path: &Path) -> Result<()> {
        Err(crate::error::ClipperError::PlatformUnsupported(
            "ClipboardBackend (v1.0 supports Windows CF_HDROP only)",
        ))
    }
}

/// Returns the default OS [`ClipboardBackend`].
pub fn default_clipboard_backend() -> Box<dyn ClipboardBackend> {
    #[cfg(windows)]
    {
        Box::new(windows::WindowsClipboardBackend)
    }
    #[cfg(not(windows))]
    {
        Box::new(UnsupportedClipboardBackend)
    }
}

/// Abstracts OS login autostart registration.
pub trait AutostartBackend: Send + Sync {
    /// Returns whether autostart is currently enabled for the given executable.
    fn is_enabled(&self, app_name: &str) -> Result<bool>;

    /// Enables or disables autostart for `executable_path`.
    fn set_enabled(&self, app_name: &str, executable_path: &Path, enabled: bool) -> Result<()>;
}

/// Fallback autostart backend for non-Windows OSes in v1.0.
#[cfg(not(windows))]
#[derive(Debug, Default)]
pub struct UnsupportedAutostartBackend;

#[cfg(not(windows))]
impl AutostartBackend for UnsupportedAutostartBackend {
    fn is_enabled(&self, _app_name: &str) -> Result<bool> {
        Ok(false)
    }

    fn set_enabled(&self, _app_name: &str, _executable_path: &Path, _enabled: bool) -> Result<()> {
        Err(crate::error::ClipperError::PlatformUnsupported(
            "AutostartBackend (v1.0 supports Windows Registry Run only)",
        ))
    }
}

/// Returns the default OS [`AutostartBackend`].
pub fn default_autostart_backend() -> Box<dyn AutostartBackend> {
    #[cfg(windows)]
    {
        Box::new(windows::WindowsAutostartBackend)
    }
    #[cfg(not(windows))]
    {
        Box::new(UnsupportedAutostartBackend)
    }
}

/// Name of the Windows Named Event used by `clipper-ui` to ask `clipper-daemon` to reload `config.toml`.
pub const RELOAD_CONFIG_EVENT_NAME: &str = r"Local\RustClipReloadConfig";

/// Cross-process signal allowing the UI to notify the running daemon to reload configuration.
pub trait ConfigReloadSignal: Send + Sync {
    /// Non-blocking check returning `true` if a reload signal was received.
    fn poll_reload_requested(&self) -> bool;

    /// Triggers the reload signal.
    fn signal_reload(&self) -> Result<()>;
}

/// Signals an already-running `clipper-daemon` instance to reload `config.toml`.
pub fn signal_daemon_config_reload() -> Result<()> {
    #[cfg(windows)]
    {
        windows::signal_config_reload_event()
    }
    #[cfg(not(windows))]
    {
        Err(crate::error::ClipperError::PlatformUnsupported(
            "ConfigReloadSignal (v1.0 supports Windows Named Events only)",
        ))
    }
}

/// Opens `path` in the OS file manager (Explorer on Windows).
pub fn open_folder_in_file_manager(path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        windows::open_folder_in_explorer(path)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Err(crate::error::ClipperError::PlatformUnsupported(
            "open_folder_in_file_manager (v1.0 targets Windows Explorer)",
        ))
    }
}

/// Displays a non-focus-stealing OS notification (Windows Toast on Windows).
pub fn show_notification(title: &str, body: &str) {
    #[cfg(windows)]
    {
        windows::show_toast_notification(title, body);
    }
    #[cfg(not(windows))]
    {
        tracing::info!(title, body, "notification");
    }
}

/// Lightweight status of the background `clipper-daemon` process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DaemonStatus {
    pub running: bool,
}

/// Checks whether `clipper-daemon` is currently active using an anti-cheat-safe OS signal check.
pub fn check_daemon_status() -> DaemonStatus {
    #[cfg(windows)]
    {
        DaemonStatus {
            running: windows::is_daemon_reload_event_present(),
        }
    }
    #[cfg(not(windows))]
    {
        DaemonStatus { running: false }
    }
}

/// Named Mutex protecting single-instance execution of `clipper-daemon`.
pub const DAEMON_MUTEX_NAME: &str = r"Local\RustClipDaemonMutex";
/// Named Mutex protecting single-instance execution of `clipper-ui`.
pub const UI_MUTEX_NAME: &str = r"Local\RustClipUiMutex";

/// Holds a process-lifetime OS single-instance lock (Named Mutex on Windows).
pub struct SingleInstanceGuard {
    #[cfg(windows)]
    _inner: windows::WinNamedMutex,
}

impl SingleInstanceGuard {
    /// Attempts to acquire the named single-instance lock.
    ///
    /// Returns `Ok(Some(guard))` if this process is the first instance, or `Ok(None)` if
    /// another instance is already running.
    pub fn acquire(name: &str) -> Result<Option<Self>> {
        #[cfg(windows)]
        {
            Ok(windows::WinNamedMutex::try_acquire(name)?.map(|inner| Self { _inner: inner }))
        }
        #[cfg(not(windows))]
        {
            let _ = name;
            Ok(Some(Self {}))
        }
    }
}

/// Attempts to bring an already-open window matching `title` to the foreground on Windows.
pub fn focus_existing_window_by_title(title: &str) -> bool {
    #[cfg(windows)]
    {
        windows::focus_window_by_title(title)
    }
    #[cfg(not(windows))]
    {
        let _ = title;
        false
    }
}

/// Opens a clip file in the OS default media player.
pub fn open_file_in_default_player(path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        windows::open_folder_in_explorer(path)
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("xdg-open")
            .arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|source| crate::error::ClipperError::Io {
                path: path.to_path_buf(),
                source,
            })
    }
}
