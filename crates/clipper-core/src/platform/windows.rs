use std::ffi::OsStr;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::ptr::{copy_nonoverlapping, null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use cpal::traits::{DeviceTrait, HostTrait};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, GlobalFree, BOOL, ERROR_ALREADY_EXISTS, ERROR_BROKEN_PIPE,
    ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_PIPE_CONNECTED, ERROR_SUCCESS,
    HANDLE, HGLOBAL, INVALID_HANDLE_VALUE, LPARAM, RECT, TRUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW, DEVMODEW, ENUM_CURRENT_SETTINGS,
    HDC, HMONITOR, MONITORINFOEXW,
};
use windows_sys::Win32::Storage::FileSystem::{
    WriteFile, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_OUTBOUND,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
    PIPE_WAIT,
};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
    RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE,
    REG_SZ,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, OpenEventW, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
    EVENT_MODIFY_STATE, INFINITE,
};
use windows_sys::Win32::UI::Shell::DROPFILES;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE,
};

use crate::encoder::VideoEncoder;
use crate::error::{ClipperError, Result};
use crate::platform::{
    AudioBackend, AudioDeviceInfo, AudioPipe, AutostartBackend, CaptureBackend, ClipboardBackend,
    ConfigReloadSignal, MonitorInfo, ProcessGuard, RELOAD_CONFIG_EVENT_NAME,
};

const MONITORINFOF_PRIMARY_FLAG: u32 = 1;

/// Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) lifecycle guard.
///
/// Guarantees that attached child processes (`ffmpeg.exe`) terminate immediately
/// if `clipper-daemon` exits, panics, or is killed via Task Manager.
#[derive(Debug)]
pub struct WinJobObject {
    handle: HANDLE,
}

// Job Object handles can be shared across threads for AssignProcessToJobObject.
unsafe impl Send for WinJobObject {}
unsafe impl Sync for WinJobObject {}

impl WinJobObject {
    /// Creates an anonymous Windows Job Object configured to kill attached children on handle close.
    pub fn new() -> Result<Self> {
        let handle = unsafe { CreateJobObjectW(null(), null()) };
        if handle.is_null() {
            return Err(ClipperError::Platform(format!(
                "CreateJobObjectW failed: {}",
                std::io::Error::last_os_error()
            )));
        }

        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

        let ok = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION as *const _,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };

        if ok == 0 {
            let err = std::io::Error::last_os_error();
            unsafe {
                CloseHandle(handle);
            }
            return Err(ClipperError::Platform(format!(
                "SetInformationJobObject(KILL_ON_JOB_CLOSE) failed: {err}"
            )));
        }

        Ok(Self { handle })
    }
}

impl Drop for WinJobObject {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
            self.handle = null_mut();
        }
    }
}

impl ProcessGuard for WinJobObject {
    fn attach(&self, child: &Child) -> Result<()> {
        let process_handle = child.as_raw_handle() as HANDLE;
        let ok = unsafe { AssignProcessToJobObject(self.handle, process_handle) };
        if ok == 0 {
            return Err(ClipperError::Platform(format!(
                "AssignProcessToJobObject(pid={}) failed: {}",
                child.id(),
                std::io::Error::last_os_error()
            )));
        }
        Ok(())
    }
}

/// Windows DXGI Desktop Duplication (`ddagrab`) capture backend.
///
/// Uses only official public Win32 GDI enumeration and FFmpeg's `ddagrab` filter
/// (no DLL injection, no DirectX/Vulkan hooks, and no yellow WGC border on Win 10).
#[derive(Debug, Default)]
pub struct WindowsCaptureBackend;

impl CaptureBackend for WindowsCaptureBackend {
    fn backend_name(&self) -> &'static str {
        "dxgi-ddagrab"
    }

    fn list_monitors(&self) -> Result<Vec<MonitorInfo>> {
        let mut monitors: Vec<MonitorInfo> = Vec::new();
        let lparam = (&mut monitors as *mut Vec<MonitorInfo>) as LPARAM;

        let ok = unsafe { EnumDisplayMonitors(null_mut(), null(), Some(enum_monitor_proc), lparam) };
        if ok == 0 {
            return Err(ClipperError::Platform(
                "EnumDisplayMonitors failed".to_string(),
            ));
        }

        for (idx, monitor) in monitors.iter_mut().enumerate() {
            monitor.index = idx;
        }

        if monitors.is_empty() {
            return Err(ClipperError::Platform(
                "no active display monitors found".to_string(),
            ));
        }

        Ok(monitors)
    }

    fn build_ffmpeg_video_input(
        &self,
        monitor_index: usize,
        fps: u32,
        _encoder: VideoEncoder,
    ) -> Vec<String> {
        vec![
            "-f".to_string(),
            "lavfi".to_string(),
            "-i".to_string(),
            format!("ddagrab=output_idx={monitor_index}:framerate={fps}:output_fmt=bgra:draw_mouse=1"),
        ]
    }

    fn build_ffmpeg_video_filters(&self, encoder: VideoEncoder) -> Vec<String> {
        let pix_fmt = encoder.target_pixel_format();
        vec![
            "-vf".to_string(),
            format!("hwdownload,format=bgra,format={pix_fmt}"),
        ]
    }
}

unsafe extern "system" fn enum_monitor_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let monitors = unsafe { &mut *(lparam as *mut Vec<MonitorInfo>) };

    let mut info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;

    let got_info = unsafe { GetMonitorInfoW(hmonitor, &mut info as *mut MONITORINFOEXW as *mut _) };
    if got_info == 0 {
        return TRUE;
    }

    let rect = info.monitorInfo.rcMonitor;
    let rect_width = rect.right.saturating_sub(rect.left).max(0) as u32;
    let rect_height = rect.bottom.saturating_sub(rect.top).max(0) as u32;
    let is_primary = (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY_FLAG) != 0;

    let name_len = info
        .szDevice
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(info.szDevice.len());
    let name = String::from_utf16_lossy(&info.szDevice[..name_len]);

    let mut devmode: DEVMODEW = unsafe { std::mem::zeroed() };
    devmode.dmSize = size_of::<DEVMODEW>() as u16;
    let got_mode = unsafe {
        EnumDisplaySettingsW(info.szDevice.as_ptr(), ENUM_CURRENT_SETTINGS, &mut devmode)
    };

    let (width, height, refresh_rate_hz) = if got_mode != 0 {
        let w = if devmode.dmPelsWidth > 0 {
            devmode.dmPelsWidth
        } else {
            rect_width
        };
        let h = if devmode.dmPelsHeight > 0 {
            devmode.dmPelsHeight
        } else {
            rect_height
        };
        (w, h, devmode.dmDisplayFrequency)
    } else {
        (rect_width, rect_height, 0)
    };

    monitors.push(MonitorInfo {
        index: monitors.len(),
        name,
        width,
        height,
        refresh_rate_hz,
        is_primary,
    });

    TRUE
}

static PIPE_COUNTER: AtomicU64 = AtomicU64::new(1);
const NAMED_PIPE_BUFFER_BYTES: u32 = 256 * 1024;

struct ScopedEvent(HANDLE);

impl ScopedEvent {
    fn new_manual_reset() -> Result<Self> {
        let h = unsafe { CreateEventW(null(), TRUE, 0, null()) };
        if h.is_null() {
            return Err(ClipperError::Platform(format!(
                "CreateEventW failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(Self(h))
    }
}

impl Drop for ScopedEvent {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

/// Overlapped Windows Named Pipe (`\\.\pipe\rustclip_<tag>_<pid>_<id>`) for deadlock-free audio streaming into FFmpeg.
#[derive(Debug)]
pub struct WindowsNamedPipe {
    path: String,
    pipe_handle: HANDLE,
    stop_event: HANDLE,
    closed: AtomicBool,
}

unsafe impl Send for WindowsNamedPipe {}
unsafe impl Sync for WindowsNamedPipe {}

impl WindowsNamedPipe {
    /// Creates an outbound overlapped Windows Named Pipe for streaming PCM audio to FFmpeg.
    pub fn create(channel_tag: &str) -> Result<Self> {
        let seq = PIPE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = format!(r"\\.\pipe\rustclip_{channel_tag}_{pid}_{seq}");
        let wide_name: Vec<u16> = OsStr::new(&path).encode_wide().chain(Some(0)).collect();

        let pipe_handle = unsafe {
            CreateNamedPipeW(
                wide_name.as_ptr(),
                PIPE_ACCESS_OUTBOUND | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                NAMED_PIPE_BUFFER_BYTES,
                NAMED_PIPE_BUFFER_BYTES,
                0,
                null(),
            )
        };
        if pipe_handle == INVALID_HANDLE_VALUE || pipe_handle.is_null() {
            return Err(ClipperError::Platform(format!(
                "CreateNamedPipeW({path}) failed: {}",
                std::io::Error::last_os_error()
            )));
        }

        let stop_event = unsafe { CreateEventW(null(), TRUE, 0, null()) };
        if stop_event.is_null() {
            let err = std::io::Error::last_os_error();
            unsafe {
                CloseHandle(pipe_handle);
            }
            return Err(ClipperError::Platform(format!(
                "CreateEventW for NamedPipe failed: {err}"
            )));
        }

        Ok(Self {
            path,
            pipe_handle,
            stop_event,
            closed: AtomicBool::new(false),
        })
    }

    fn wait_overlapped(&self, io_event: HANDLE, overlapped: &mut OVERLAPPED) -> Result<Option<u32>> {
        let handles = [io_event, self.stop_event];
        let wait_res = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
        if wait_res == WAIT_OBJECT_0 {
            let mut transferred: u32 = 0;
            let ok = unsafe { GetOverlappedResult(self.pipe_handle, overlapped, &mut transferred, 0) };
            if ok == 0 {
                let code = unsafe { GetLastError() };
                if code == ERROR_BROKEN_PIPE || code == ERROR_NO_DATA {
                    return Ok(None);
                }
                return Err(ClipperError::Platform(format!(
                    "GetOverlappedResult({}) failed with Win32 error {code}",
                    self.path
                )));
            }
            Ok(Some(transferred))
        } else if wait_res == WAIT_OBJECT_0 + 1 {
            unsafe {
                CancelIoEx(self.pipe_handle, overlapped);
            }
            Ok(None)
        } else {
            unsafe {
                CancelIoEx(self.pipe_handle, overlapped);
            }
            Err(ClipperError::Platform(format!(
                "WaitForMultipleObjects({}) failed: {}",
                self.path,
                std::io::Error::last_os_error()
            )))
        }
    }
}

impl AudioPipe for WindowsNamedPipe {
    fn ffmpeg_input_path(&self) -> String {
        self.path.clone()
    }

    fn wait_for_client(&self) -> Result<bool> {
        if self.closed.load(Ordering::Acquire) {
            return Ok(false);
        }

        let io_event = ScopedEvent::new_manual_reset()?;
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = io_event.0;

        let ok = unsafe { ConnectNamedPipe(self.pipe_handle, &mut overlapped) };
        if ok != 0 {
            return Ok(true);
        }

        let code = unsafe { GetLastError() };
        if code == ERROR_PIPE_CONNECTED {
            return Ok(true);
        }
        if code == ERROR_IO_PENDING {
            return Ok(self.wait_overlapped(io_event.0, &mut overlapped)?.is_some());
        }

        Err(ClipperError::Platform(format!(
            "ConnectNamedPipe({}) failed with Win32 error {code}",
            self.path
        )))
    }

    fn write_all(&self, data: &[u8]) -> Result<bool> {
        let mut offset = 0usize;
        while offset < data.len() {
            if self.closed.load(Ordering::Acquire) {
                return Ok(false);
            }

            let io_event = ScopedEvent::new_manual_reset()?;
            let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
            overlapped.hEvent = io_event.0;

            let slice = &data[offset..];
            let chunk_len = slice.len().min(u32::MAX as usize) as u32;
            let mut written: u32 = 0;

            let ok = unsafe {
                WriteFile(
                    self.pipe_handle,
                    slice.as_ptr(),
                    chunk_len,
                    &mut written,
                    &mut overlapped,
                )
            };

            if ok != 0 {
                if written == 0 {
                    return Ok(false);
                }
                offset += written as usize;
                continue;
            }

            let code = unsafe { GetLastError() };
            if code == ERROR_IO_PENDING {
                match self.wait_overlapped(io_event.0, &mut overlapped)? {
                    Some(n) if n > 0 => offset += n as usize,
                    _ => return Ok(false),
                }
            } else if code == ERROR_BROKEN_PIPE || code == ERROR_NO_DATA {
                return Ok(false);
            } else {
                return Err(ClipperError::Platform(format!(
                    "WriteFile({}) failed with Win32 error {code}",
                    self.path
                )));
            }
        }
        Ok(true)
    }

    fn cancel(&self) {
        self.closed.store(true, Ordering::Release);
        if !self.stop_event.is_null() {
            unsafe {
                SetEvent(self.stop_event);
            }
        }
    }

    fn close(&self) {
        self.cancel();
    }
}

impl Drop for WindowsNamedPipe {
    fn drop(&mut self) {
        self.cancel();
        if !self.pipe_handle.is_null() && self.pipe_handle != INVALID_HANDLE_VALUE {
            unsafe {
                DisconnectNamedPipe(self.pipe_handle);
                CloseHandle(self.pipe_handle);
            }
            self.pipe_handle = null_mut();
        }
        if !self.stop_event.is_null() {
            unsafe {
                CloseHandle(self.stop_event);
            }
            self.stop_event = null_mut();
        }
    }
}

/// Windows WASAPI audio device discovery via `cpal`.
#[derive(Debug, Default)]
pub struct WasapiAudioBackend;

impl AudioBackend for WasapiAudioBackend {
    fn list_input_devices(&self) -> Result<Vec<AudioDeviceInfo>> {
        let host = cpal::default_host();
        let default_name = host
            .default_input_device()
            .and_then(|d| d.name().ok());
        let devices = host
            .input_devices()
            .map_err(|err| ClipperError::Platform(format!("WASAPI input_devices failed: {err}")))?;

        let mut list = Vec::new();
        for dev in devices {
            if let Ok(name) = dev.name() {
                let is_default = default_name.as_deref() == Some(name.as_str());
                list.push(AudioDeviceInfo { name, is_default });
            }
        }
        Ok(list)
    }

    fn list_loopback_devices(&self) -> Result<Vec<AudioDeviceInfo>> {
        let host = cpal::default_host();
        let default_name = host
            .default_output_device()
            .and_then(|d| d.name().ok());
        let devices = host
            .output_devices()
            .map_err(|err| ClipperError::Platform(format!("WASAPI output_devices failed: {err}")))?;

        let mut list = Vec::new();
        for dev in devices {
            if let Ok(name) = dev.name() {
                let is_default = default_name.as_deref() == Some(name.as_str());
                list.push(AudioDeviceInfo { name, is_default });
            }
        }
        Ok(list)
    }
}

const CF_HDROP_FORMAT: u32 = 15;
const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

fn normalize_windows_clip_path(path: &Path) -> Result<PathBuf> {
    let abs = std::fs::canonicalize(path).map_err(|source| ClipperError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let raw = abs.to_string_lossy();
    if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        Ok(PathBuf::from(stripped))
    } else {
        Ok(abs)
    }
}

/// Windows `CF_HDROP` file clipboard backend (allows pasting clips directly via `Ctrl+V`).
#[derive(Debug, Default)]
pub struct WindowsClipboardBackend;

impl ClipboardBackend for WindowsClipboardBackend {
    fn copy_file_to_clipboard(&self, path: &Path) -> Result<()> {
        if !path.is_file() {
            return Err(ClipperError::Platform(format!(
                "file does not exist for clipboard copy: {}",
                path.display()
            )));
        }

        let clean_path = normalize_windows_clip_path(path)?;
        let mut wide: Vec<u16> = clean_path.as_os_str().encode_wide().collect();
        // Double null terminator for DROPFILES file list.
        wide.push(0);
        wide.push(0);

        let drop_size = size_of::<DROPFILES>();
        let wide_bytes = wide.len() * size_of::<u16>();
        let total_bytes = drop_size + wide_bytes;

        let hglobal: HGLOBAL = unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, total_bytes) };
        if hglobal.is_null() {
            return Err(ClipperError::Platform(format!(
                "GlobalAlloc failed: {}",
                std::io::Error::last_os_error()
            )));
        }

        let ptr = unsafe { GlobalLock(hglobal) } as *mut u8;
        if ptr.is_null() {
            let err = std::io::Error::last_os_error();
            unsafe {
                GlobalFree(hglobal);
            }
            return Err(ClipperError::Platform(format!("GlobalLock failed: {err}")));
        }

        let dropfiles = DROPFILES {
            pFiles: drop_size as u32,
            pt: windows_sys::Win32::Foundation::POINT { x: 0, y: 0 },
            fNC: 0,
            fWide: TRUE,
        };
        unsafe {
            copy_nonoverlapping(
                &dropfiles as *const DROPFILES as *const u8,
                ptr,
                drop_size,
            );
            copy_nonoverlapping(wide.as_ptr() as *const u8, ptr.add(drop_size), wide_bytes);
            GlobalUnlock(hglobal);
        }

        if unsafe { OpenClipboard(null_mut()) } == 0 {
            let err = std::io::Error::last_os_error();
            unsafe {
                GlobalFree(hglobal);
            }
            return Err(ClipperError::Platform(format!("OpenClipboard failed: {err}")));
        }

        let set_res = unsafe {
            if EmptyClipboard() == 0 || SetClipboardData(CF_HDROP_FORMAT, hglobal).is_null() {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        };

        unsafe {
            CloseClipboard();
        }

        if let Err(err) = set_res {
            unsafe {
                GlobalFree(hglobal);
            }
            return Err(ClipperError::Platform(format!(
                "SetClipboardData(CF_HDROP) failed: {err}"
            )));
        }

        Ok(())
    }
}

/// Windows Registry (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`) autostart backend.
#[derive(Debug, Default)]
pub struct WindowsAutostartBackend;

impl AutostartBackend for WindowsAutostartBackend {
    fn is_enabled(&self, app_name: &str) -> Result<bool> {
        let subkey_w: Vec<u16> = OsStr::new(RUN_SUBKEY).encode_wide().chain(Some(0)).collect();
        let value_w: Vec<u16> = OsStr::new(app_name).encode_wide().chain(Some(0)).collect();

        let mut hkey: HKEY = null_mut();
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                0,
                KEY_QUERY_VALUE,
                &mut hkey,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(false);
        }
        if status != ERROR_SUCCESS {
            return Err(ClipperError::Platform(format!(
                "RegOpenKeyExW(Run) failed with Win32 code {status}"
            )));
        }

        let mut data_type: u32 = 0;
        let mut data_len: u32 = 0;
        let q_status = unsafe {
            RegQueryValueExW(
                hkey,
                value_w.as_ptr(),
                null(),
                &mut data_type,
                null_mut(),
                &mut data_len,
            )
        };
        unsafe {
            RegCloseKey(hkey);
        }

        match q_status {
            ERROR_SUCCESS => Ok(data_len > 0),
            ERROR_FILE_NOT_FOUND => Ok(false),
            other => Err(ClipperError::Platform(format!(
                "RegQueryValueExW({app_name}) failed with Win32 code {other}"
            ))),
        }
    }

    fn set_enabled(&self, app_name: &str, executable_path: &Path, enabled: bool) -> Result<()> {
        let subkey_w: Vec<u16> = OsStr::new(RUN_SUBKEY).encode_wide().chain(Some(0)).collect();
        let value_w: Vec<u16> = OsStr::new(app_name).encode_wide().chain(Some(0)).collect();

        let mut hkey: HKEY = null_mut();
        let create_status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                0,
                null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                null(),
                &mut hkey,
                null_mut(),
            )
        };
        if create_status != ERROR_SUCCESS {
            return Err(ClipperError::Platform(format!(
                "RegCreateKeyExW(Run) failed with Win32 code {create_status}"
            )));
        }

        let op_status = if enabled {
            let quoted = format!("\"{}\"", executable_path.display());
            let data_w: Vec<u16> = OsStr::new(&quoted).encode_wide().chain(Some(0)).collect();
            let byte_len = (data_w.len() * size_of::<u16>()) as u32;
            unsafe {
                RegSetValueExW(
                    hkey,
                    value_w.as_ptr(),
                    0,
                    REG_SZ,
                    data_w.as_ptr() as *const u8,
                    byte_len,
                )
            }
        } else {
            let del = unsafe { RegDeleteValueW(hkey, value_w.as_ptr()) };
            if del == ERROR_FILE_NOT_FOUND {
                ERROR_SUCCESS
            } else {
                del
            }
        };

        unsafe {
            RegCloseKey(hkey);
        }

        if op_status != ERROR_SUCCESS {
            return Err(ClipperError::Platform(format!(
                "Registry Run update failed with Win32 code {op_status}"
            )));
        }
        Ok(())
    }
}

/// Auto-reset Win32 Named Event (`Local\RustClipReloadConfig`) for cross-process config reload signaling.
#[derive(Debug)]
pub struct WinConfigReloadEvent {
    handle: HANDLE,
}

unsafe impl Send for WinConfigReloadEvent {}
unsafe impl Sync for WinConfigReloadEvent {}

impl WinConfigReloadEvent {
    /// Creates or opens the auto-reset named event in the user session namespace.
    pub fn create_or_open() -> Result<Self> {
        let wide: Vec<u16> = OsStr::new(RELOAD_CONFIG_EVENT_NAME)
            .encode_wide()
            .chain(Some(0))
            .collect();
        let handle = unsafe { CreateEventW(null(), 0, 0, wide.as_ptr()) };
        if handle.is_null() {
            return Err(ClipperError::Platform(format!(
                "CreateEventW({RELOAD_CONFIG_EVENT_NAME}) failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(Self { handle })
    }

    /// Exposes the raw event handle as `isize` for Win32 `MsgWaitForMultipleObjects`.
    pub fn raw_handle(&self) -> HANDLE {
        self.handle
    }
}

impl Drop for WinConfigReloadEvent {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
            self.handle = null_mut();
        }
    }
}

impl ConfigReloadSignal for WinConfigReloadEvent {
    fn poll_reload_requested(&self) -> bool {
        let res = unsafe { WaitForSingleObject(self.handle, 0) };
        res == WAIT_OBJECT_0
    }

    fn signal_reload(&self) -> Result<()> {
        let ok = unsafe { SetEvent(self.handle) };
        if ok == 0 {
            return Err(ClipperError::Platform(format!(
                "SetEvent({RELOAD_CONFIG_EVENT_NAME}) failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(())
    }
}

/// Checks without `OpenProcess` whether `clipper-daemon` has created `Local\RustClipReloadConfig`.
pub fn is_daemon_reload_event_present() -> bool {
    const SYNCHRONIZE_ACCESS: u32 = 0x0010_0000;
    let wide: Vec<u16> = OsStr::new(RELOAD_CONFIG_EVENT_NAME)
        .encode_wide()
        .chain(Some(0))
        .collect();
    let handle = unsafe { OpenEventW(SYNCHRONIZE_ACCESS, 0, wide.as_ptr()) };
    if handle.is_null() {
        false
    } else {
        unsafe {
            CloseHandle(handle);
        }
        true
    }
}

/// Signals an existing `clipper-daemon` instance via `Local\RustClipReloadConfig` if running.
pub fn signal_config_reload_event() -> Result<()> {
    let wide: Vec<u16> = OsStr::new(RELOAD_CONFIG_EVENT_NAME)
        .encode_wide()
        .chain(Some(0))
        .collect();
    let handle = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, wide.as_ptr()) };
    if handle.is_null() {
        let err = std::io::Error::last_os_error();
        return Err(ClipperError::Platform(format!(
            "clipper-daemon reload event not active ({RELOAD_CONFIG_EVENT_NAME}): {err}"
        )));
    }
    let ok = unsafe { SetEvent(handle) };
    let err = std::io::Error::last_os_error();
    unsafe {
        CloseHandle(handle);
    }
    if ok == 0 {
        return Err(ClipperError::Platform(format!(
            "SetEvent({RELOAD_CONFIG_EVENT_NAME}) failed: {err}"
        )));
    }
    Ok(())
}

/// Opens `path` in Windows Explorer.
pub fn open_folder_in_explorer(path: &Path) -> Result<()> {
    std::process::Command::new("explorer.exe")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|source| ClipperError::Io {
            path: path.to_path_buf(),
            source,
        })
}

/// Displays a non-focus-stealing Windows Toast notification with silent audio.
pub fn show_toast_notification(title: &str, body: &str) {
    use tauri_winrt_notification::Toast;

    // PowerShell AppUserModelID works cleanly without MSIX/Start-menu registration in portable builds.
    let res = Toast::new(Toast::POWERSHELL_APP_ID)
        .title(title)
        .text1(body)
        .sound(None)
        .show();

    if let Err(err) = res {
        tracing::debug!(error = %err, title, body, "Windows Toast notification failed");
    }
}

/// Win32 Named Mutex guarding single-instance execution.
#[derive(Debug)]
pub struct WinNamedMutex {
    handle: HANDLE,
}

unsafe impl Send for WinNamedMutex {}
unsafe impl Sync for WinNamedMutex {}

impl WinNamedMutex {
    /// Creates or opens `name`. Returns `Ok(None)` if the mutex already exists.
    pub fn try_acquire(name: &str) -> Result<Option<Self>> {
        let wide: Vec<u16> = OsStr::new(name).encode_wide().chain(Some(0)).collect();
        let handle = unsafe { CreateMutexW(null(), 0, wide.as_ptr()) };
        if handle.is_null() {
            return Err(ClipperError::Platform(format!(
                "CreateMutexW({name}) failed: {}",
                std::io::Error::last_os_error()
            )));
        }

        let last_err = unsafe { GetLastError() };
        if last_err == ERROR_ALREADY_EXISTS {
            unsafe {
                CloseHandle(handle);
            }
            return Ok(None);
        }

        Ok(Some(Self { handle }))
    }
}

impl Drop for WinNamedMutex {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
            self.handle = null_mut();
        }
    }
}

/// Restores and focuses an existing top-level window matching `title`.
pub fn focus_window_by_title(title: &str) -> bool {
    let wide: Vec<u16> = OsStr::new(title).encode_wide().chain(Some(0)).collect();
    let hwnd = unsafe { FindWindowW(null(), wide.as_ptr()) };
    if hwnd.is_null() {
        return false;
    }
    unsafe {
        ShowWindow(hwnd, SW_RESTORE);
        SetForegroundWindow(hwnd) != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_capture_backend_builds_ddagrab_args_for_gpu_and_cpu() {
        let backend = WindowsCaptureBackend;

        let gpu_input = backend.build_ffmpeg_video_input(1, 60, VideoEncoder::Nvenc);
        assert_eq!(
            gpu_input,
            vec![
                "-f",
                "lavfi",
                "-i",
                "ddagrab=output_idx=1:framerate=60:output_fmt=bgra:draw_mouse=1",
            ]
        );
        assert_eq!(
            backend.build_ffmpeg_video_filters(VideoEncoder::Nvenc),
            vec!["-vf", "hwdownload,format=bgra,format=nv12"]
        );

        let cpu_input = backend.build_ffmpeg_video_input(0, 30, VideoEncoder::CpuLibx264);
        assert_eq!(
            cpu_input,
            vec![
                "-f",
                "lavfi",
                "-i",
                "ddagrab=output_idx=0:framerate=30:output_fmt=bgra:draw_mouse=1",
            ]
        );
        assert_eq!(
            backend.build_ffmpeg_video_filters(VideoEncoder::CpuLibx264),
            vec!["-vf", "hwdownload,format=bgra,format=yuv420p"]
        );
    }
}
