use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use crate::audio::{AudioTrackKind, AudioTrackStream};
use crate::config::AppConfig;
use crate::encoder::VideoEncoder;
use crate::error::{ClipperError, Result};
use crate::ffmpeg::{command_no_window, FfmpegPaths};
use crate::platform::{
    default_capture_backend, default_process_guard, CaptureBackend, ProcessGuard,
};
use crate::ring_buffer::{BufferStats, TsRingBuffer};

const STDOUT_READ_BUFFER_BYTES: usize = 64 * 1024;
const MAX_STDERR_LINES: usize = 30;
const STABLE_RUN_RESET_SECS: u64 = 10;
const GRACEFUL_STOP_TIMEOUT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(50);
const VIDEO_STALL_TIMEOUT: Duration = Duration::from_secs(5);

/// Describes one raw `f32le` 48 kHz stereo audio pipe passed as an FFmpeg input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioPipeInput {
    pub label: &'static str,
    pub pipe_path: String,
}

/// Returns the exponential reconnect delay (`0.5s -> 1s -> 2s -> 5s`) after an unexpected `ffmpeg` exit.
pub fn backoff_delay_for_attempt(attempt: usize) -> Duration {
    match attempt {
        0 => Duration::from_millis(500),
        1 => Duration::from_secs(1),
        2 => Duration::from_secs(2),
        _ => Duration::from_secs(5),
    }
}

/// Builds the FFmpeg CLI arguments for continuous MPEG-TS capture (video + 0..2 audio tracks) into `pipe:1`.
pub fn build_recorder_ffmpeg_args(
    config: &AppConfig,
    encoder: VideoEncoder,
    backend: &dyn CaptureBackend,
    audio_inputs: &[AudioPipeInput],
) -> Vec<String> {
    let mut args = vec![
        "-hide_banner".to_string(),
        "-loglevel".to_string(),
        "warning".to_string(),
    ];

    // Input 0: video capture
    args.extend(backend.build_ffmpeg_video_input(config.monitor_index, config.fps, encoder));

    // Inputs 1..N: raw 48 kHz stereo f32le pipes (system loopback and/or microphone)
    for audio in audio_inputs {
        args.extend([
            "-f".to_string(),
            "f32le".to_string(),
            "-ar".to_string(),
            "48000".to_string(),
            "-ac".to_string(),
            "2".to_string(),
            "-thread_queue_size".to_string(),
            "1024".to_string(),
            "-i".to_string(),
            audio.pipe_path.clone(),
        ]);
    }

    // Explicit stream mapping so all audio tracks stay separated in the container.
    args.extend(["-map".to_string(), "0:v".to_string()]);
    for idx in 0..audio_inputs.len() {
        args.extend(["-map".to_string(), format!("{}:a", idx + 1)]);
    }

    args.extend(backend.build_ffmpeg_video_filters(encoder));
    args.extend(encoder.build_encoding_args(config.video_bitrate_kbps, config.fps));
    args.extend([
        "-bsf:v".to_string(),
        "dump_extra=freq=keyframe".to_string(),
    ]);

    if !audio_inputs.is_empty() {
        args.extend([
            "-c:a".to_string(),
            "aac".to_string(),
            "-b:a".to_string(),
            "192k".to_string(),
            "-shortest".to_string(),
        ]);
    }

    args.extend([
        "-f".to_string(),
        "mpegts".to_string(),
        "-mpegts_flags".to_string(),
        "+resend_headers".to_string(),
        "-flush_packets".to_string(),
        "1".to_string(),
        "pipe:1".to_string(),
    ]);
    args
}

struct SharedState {
    ring: Mutex<TsRingBuffer>,
    stderr_lines: Mutex<VecDeque<String>>,
    stop_requested: AtomicBool,
    stop_signal: (Mutex<bool>, Condvar),
}

impl SharedState {
    fn new(buffer_seconds: u32, max_ram_bytes: usize) -> Self {
        Self {
            ring: Mutex::new(TsRingBuffer::new(buffer_seconds, max_ram_bytes)),
            stderr_lines: Mutex::new(VecDeque::with_capacity(MAX_STDERR_LINES)),
            stop_requested: AtomicBool::new(false),
            stop_signal: (Mutex::new(false), Condvar::new()),
        }
    }

    fn is_stopped(&self) -> bool {
        self.stop_requested.load(Ordering::Acquire)
    }

    fn request_stop(&self) {
        self.stop_requested.store(true, Ordering::Release);
        let (lock, cvar) = &self.stop_signal;
        let mut stopped = lock.lock();
        *stopped = true;
        cvar.notify_all();
    }

    fn wait_stop_or_timeout(&self, duration: Duration) -> bool {
        let (lock, cvar) = &self.stop_signal;
        let mut stopped = lock.lock();
        if *stopped {
            return true;
        }
        let _ = cvar.wait_for(&mut stopped, duration);
        *stopped
    }

    fn push_stderr_line(&self, line: String) {
        let mut lines = self.stderr_lines.lock();
        if lines.len() >= MAX_STDERR_LINES {
            lines.pop_front();
        }
        lines.push_back(line);
    }

    fn recent_stderr(&self) -> Vec<String> {
        self.stderr_lines.lock().iter().cloned().collect()
    }

    fn clear_stderr(&self) {
        self.stderr_lines.lock().clear();
    }
}

/// Background capture engine streaming MPEG-TS packets from `ffmpeg` into an in-memory [`TsRingBuffer`].
pub struct RecorderEngine {
    shared: Arc<SharedState>,
    supervisor_handle: Option<JoinHandle<()>>,
}

impl RecorderEngine {
    /// Starts recording using the platform default [`CaptureBackend`] and [`ProcessGuard`].
    pub fn start(config: AppConfig, paths: FfmpegPaths, encoder: VideoEncoder) -> Result<Self> {
        let backend: Arc<dyn CaptureBackend> = Arc::from(default_capture_backend());
        let guard: Arc<dyn ProcessGuard> = Arc::from(default_process_guard()?);
        Self::start_with_backend(config, paths, encoder, backend, guard)
    }

    /// Starts recording with an explicit [`CaptureBackend`] and [`ProcessGuard`] (useful for tests).
    pub fn start_with_backend(
        config: AppConfig,
        paths: FfmpegPaths,
        encoder: VideoEncoder,
        backend: Arc<dyn CaptureBackend>,
        process_guard: Arc<dyn ProcessGuard>,
    ) -> Result<Self> {
        config.validate()?;
        let max_ram_bytes = config.ram_limit_mb.saturating_mul(1024 * 1024);
        let shared = Arc::new(SharedState::new(config.buffer_seconds, max_ram_bytes));
        let shared_worker = Arc::clone(&shared);

        let supervisor_handle = thread::Builder::new()
            .name("rustclip-recorder".to_string())
            .spawn(move || {
                run_supervisor_loop(config, paths, encoder, backend, process_guard, shared_worker);
            })
            .map_err(|err| ClipperError::Platform(format!("failed to spawn recorder thread: {err}")))?;

        Ok(Self {
            shared,
            supervisor_handle: Some(supervisor_handle),
        })
    }

    /// Copies the current in-memory ring buffer snapshot starting from the earliest keyframe chunk.
    pub fn snapshot(&self) -> Vec<u8> {
        self.shared.ring.lock().snapshot()
    }

    /// Returns current in-memory buffer statistics.
    pub fn stats(&self) -> BufferStats {
        self.shared.ring.lock().stats()
    }

    /// Returns up to the last 30 lines emitted by `ffmpeg` stderr.
    pub fn recent_stderr_lines(&self) -> Vec<String> {
        self.shared.recent_stderr()
    }

    /// Gracefully stops `ffmpeg` (`'q'` via stdin, up to 2s timeout, then force kill) and joins worker threads.
    pub fn stop(&mut self) {
        self.shared.request_stop();
        if let Some(handle) = self.supervisor_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for RecorderEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

fn start_configured_audio_tracks(config: &AppConfig) -> Vec<(AudioPipeInput, AudioTrackStream)> {
    let mut tracks = Vec::new();

    if config.record_system_audio {
        match AudioTrackStream::start(AudioTrackKind::SystemLoopback, None) {
            Ok(stream) => {
                let pipe_path = stream.pipe_path();
                tracks.push((
                    AudioPipeInput {
                        label: "system",
                        pipe_path,
                    },
                    stream,
                ));
            }
            Err(ClipperError::PlatformUnsupported(msg)) => {
                tracing::warn!(detail = msg, "system loopback audio skipped on this platform");
            }
            Err(err) => {
                tracing::error!(error = %err, "failed to initialize system loopback audio pipe");
            }
        }
    }

    if config.record_mic {
        match AudioTrackStream::start(AudioTrackKind::Microphone, config.mic_device_name.clone()) {
            Ok(stream) => {
                let pipe_path = stream.pipe_path();
                tracks.push((
                    AudioPipeInput {
                        label: "mic",
                        pipe_path,
                    },
                    stream,
                ));
            }
            Err(ClipperError::PlatformUnsupported(msg)) => {
                tracing::warn!(detail = msg, "microphone audio skipped on this platform");
            }
            Err(err) => {
                tracing::error!(error = %err, "failed to initialize microphone audio pipe");
            }
        }
    }

    tracks
}

fn run_supervisor_loop(
    config: AppConfig,
    paths: FfmpegPaths,
    encoder: VideoEncoder,
    backend: Arc<dyn CaptureBackend>,
    process_guard: Arc<dyn ProcessGuard>,
    shared: Arc<SharedState>,
) {
    let mut attempt: usize = 0;

    while !shared.is_stopped() {
        let started_at = Instant::now();
        shared.clear_stderr();
        shared.ring.lock().clear();
        let active_audio = start_configured_audio_tracks(&config);
        let audio_inputs: Vec<AudioPipeInput> =
            active_audio.iter().map(|(inp, _)| inp.clone()).collect();
        let mut audio_streams: Vec<AudioTrackStream> =
            active_audio.into_iter().map(|(_, s)| s).collect();

        let args = build_recorder_ffmpeg_args(&config, encoder, backend.as_ref(), &audio_inputs);

        tracing::info!(
            backend = backend.backend_name(),
            encoder = encoder.ffmpeg_name(),
            audio_tracks = audio_inputs.len(),
            attempt,
            "starting ffmpeg ring-buffer capture"
        );

        let mut child = match command_no_window(&paths.ffmpeg)
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(err) => {
                tracing::error!(error = %err, "failed to spawn ffmpeg capture process");
                for stream in &mut audio_streams {
                    stream.stop();
                }
                let delay = backoff_delay_for_attempt(attempt);
                attempt = attempt.saturating_add(1);
                if shared.wait_stop_or_timeout(delay) {
                    break;
                }
                continue;
            }
        };

        if let Err(err) = process_guard.attach(&child) {
            tracing::error!(error = %err, "failed to attach ffmpeg child to ProcessGuard; terminating child");
            let _ = child.kill();
            let _ = child.wait();
            for stream in &mut audio_streams {
                stream.stop();
            }
            let delay = backoff_delay_for_attempt(attempt);
            attempt = attempt.saturating_add(1);
            if shared.wait_stop_or_timeout(delay) {
                break;
            }
            continue;
        }

        let mut stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let stdout_handle = stdout.map(|out| {
            let shared_out = Arc::clone(&shared);
            thread::Builder::new()
                .name("rustclip-stdout".to_string())
                .spawn(move || read_stdout_loop(out, &shared_out))
                .ok()
        });
        let stderr_handle = stderr.map(|err_stream| {
            let shared_err = Arc::clone(&shared);
            thread::Builder::new()
                .name("rustclip-stderr".to_string())
                .spawn(move || read_stderr_loop(err_stream, &shared_err))
                .ok()
        });

        let exit_status = loop {
            if shared.is_stopped() {
                terminate_child_gracefully(&mut child, &mut stdin, &mut audio_streams);
                break None;
            }

            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {
                    if started_at.elapsed() >= VIDEO_STALL_TIMEOUT {
                        let last_video = shared.ring.lock().last_video_at();
                        if last_video
                            .map(|t| t.elapsed() >= VIDEO_STALL_TIMEOUT)
                            .unwrap_or(true)
                        {
                            tracing::warn!(
                                uptime_secs = started_at.elapsed().as_secs_f64(),
                                "video stream stalled (no video packets for >=5s; likely resolution change or DXGI reset); restarting ffmpeg"
                            );
                            terminate_child_gracefully(&mut child, &mut stdin, &mut audio_streams);
                            break None;
                        }
                    }
                    if shared.wait_stop_or_timeout(POLL_INTERVAL) {
                        terminate_child_gracefully(&mut child, &mut stdin, &mut audio_streams);
                        break None;
                    }
                }
                Err(err) => {
                    tracing::error!(error = %err, "error polling ffmpeg child status");
                    terminate_child_gracefully(&mut child, &mut stdin, &mut audio_streams);
                    break None;
                }
            }
        };

        drop(stdin);
        for stream in &mut audio_streams {
            stream.stop();
        }
        if let Some(Some(handle)) = stdout_handle {
            let _ = handle.join();
        }
        if let Some(Some(handle)) = stderr_handle {
            let _ = handle.join();
        }

        if shared.is_stopped() {
            tracing::info!("recorder stopped cleanly");
            break;
        }

        let elapsed = started_at.elapsed();
        if elapsed >= Duration::from_secs(STABLE_RUN_RESET_SECS) {
            attempt = 0;
        }

        let recent = shared.recent_stderr();
        tracing::warn!(
            ?exit_status,
            uptime_secs = elapsed.as_secs_f64(),
            recent_stderr = ?recent,
            "ffmpeg capture exited unexpectedly; scheduling restart"
        );

        let delay = backoff_delay_for_attempt(attempt);
        attempt = attempt.saturating_add(1);
        tracing::info!(
            delay_ms = delay.as_millis(),
            "waiting before restarting capture"
        );
        if shared.wait_stop_or_timeout(delay) {
            break;
        }
    }
}

fn read_stdout_loop<R: Read>(mut reader: R, shared: &SharedState) {
    let mut buf = vec![0u8; STDOUT_READ_BUFFER_BYTES];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let mut ring = shared.ring.lock();
                ring.push_bytes(&buf[..n]);
            }
            Err(err) => {
                if !shared.is_stopped() {
                    tracing::debug!(error = %err, "ffmpeg stdout read ended with error");
                }
                break;
            }
        }
    }
}

fn read_stderr_loop<R: Read>(reader: R, shared: &SharedState) {
    let buf_reader = BufReader::new(reader);
    for line in buf_reader.lines() {
        match line {
            Ok(text) => {
                if !text.trim().is_empty() {
                    tracing::debug!(target: "ffmpeg_stderr", "{text}");
                    shared.push_stderr_line(text);
                }
            }
            Err(_) => break,
        }
    }
}

fn terminate_child_gracefully(
    child: &mut Child,
    stdin: &mut Option<ChildStdin>,
    audio_streams: &mut [AudioTrackStream],
) {
    if let Some(mut child_stdin) = stdin.take() {
        let _ = child_stdin.write_all(b"q\n");
        let _ = child_stdin.flush();
        drop(child_stdin);
    }

    // Cancel & close audio pipes so FFmpeg's audio demuxers observe EOF instead of blocking.
    for stream in audio_streams {
        stream.stop();
    }

    let deadline = Instant::now() + GRACEFUL_STOP_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(25));
            }
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        }
    }
}

/// Remuxes an in-memory MPEG-TS snapshot into a seekable `.mp4` file while preserving all video and audio tracks.
pub fn remux_mpegts_to_mp4(
    paths: &FfmpegPaths,
    mpegts_data: &[u8],
    output_path: &Path,
) -> Result<()> {
    if mpegts_data.is_empty() {
        return Err(ClipperError::ProbeValidation(
            "ring buffer snapshot is empty; nothing to remux".to_string(),
        ));
    }

    if let Some(parent) = output_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|source| ClipperError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let mut child = command_no_window(&paths.ffmpeg)
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-fflags",
            "+discardcorrupt",
            "-analyzeduration",
            "10M",
            "-probesize",
            "10M",
            "-i",
            "pipe:0",
            "-map",
            "0:v?",
            "-map",
            "0:a?",
            "-c",
            "copy",
            "-movflags",
            "+faststart",
        ])
        .arg(output_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| ClipperError::ExternalCommand {
            program: paths.ffmpeg.display().to_string(),
            message: format!("failed to spawn remux ffmpeg: {err}"),
        })?;

    let mut stdin = child.stdin.take().ok_or_else(|| ClipperError::ExternalCommand {
        program: paths.ffmpeg.display().to_string(),
        message: "failed to open stdin pipe for remux".to_string(),
    })?;

    let payload = mpegts_data.to_vec();
    let writer_handle = thread::spawn(move || -> std::io::Result<()> {
        stdin.write_all(&payload)?;
        stdin.flush()?;
        drop(stdin);
        Ok(())
    });

    let output = child
        .wait_with_output()
        .map_err(|err| ClipperError::ExternalCommand {
            program: paths.ffmpeg.display().to_string(),
            message: format!("remux wait_with_output failed: {err}"),
        })?;

    let writer_res = writer_handle.join().map_err(|_| ClipperError::ExternalCommand {
        program: paths.ffmpeg.display().to_string(),
        message: "remux stdin writer thread panicked".to_string(),
    })?;

    if !output.status.success() {
        let _ = fs::remove_file(output_path);
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(ClipperError::ExternalCommand {
            program: paths.ffmpeg.display().to_string(),
            message: if stderr.is_empty() {
                format!("remux exited with status {}", output.status)
            } else {
                stderr
            },
        });
    }

    if let Err(err) = writer_res {
        let _ = fs::remove_file(output_path);
        return Err(ClipperError::ExternalCommand {
            program: paths.ffmpeg.display().to_string(),
            message: format!("failed writing MPEG-TS bytes to ffmpeg stdin: {err}"),
        });
    }

    let meta = fs::metadata(output_path).map_err(|source| ClipperError::Io {
        path: output_path.to_path_buf(),
        source,
    })?;
    if meta.len() == 0 {
        let _ = fs::remove_file(output_path);
        return Err(ClipperError::ProbeValidation(
            "remuxed MP4 file is empty".to_string(),
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture_probe::{probe_media_file, probe_media_streams};
    use crate::config::EncoderPreference;
    use crate::platform::MonitorInfo;
    use tempfile::TempDir;

    struct SyntheticLavfiBackend;

    impl CaptureBackend for SyntheticLavfiBackend {
        fn backend_name(&self) -> &'static str {
            "synthetic-lavfi-recorder"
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
                "-re".to_string(),
                "-f".to_string(),
                "lavfi".to_string(),
                "-i".to_string(),
                format!("testsrc2=size=640x360:rate={fps}"),
            ]
        }
    }

    struct TestNoopGuard;

    impl ProcessGuard for TestNoopGuard {
        fn attach(&self, _child: &Child) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn builds_mpegts_stdout_pipeline_args() {
        let cfg = AppConfig {
            fps: 60,
            video_bitrate_kbps: 12_000,
            monitor_index: 1,
            ..AppConfig::default()
        };
        let args =
            build_recorder_ffmpeg_args(&cfg, VideoEncoder::CpuLibx264, &SyntheticLavfiBackend, &[]);
        assert!(args.windows(2).any(|w| w == ["-f", "mpegts"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["-mpegts_flags", "+resend_headers"]));
        assert!(args.windows(2).any(|w| w == ["-flush_packets", "1"]));
        assert!(args.windows(2).any(|w| w == ["-map", "0:v"]));
        assert!(!args.iter().any(|a| a == "-c:a"));
        assert_eq!(args.last().map(String::as_str), Some("pipe:1"));
    }

    #[test]
    fn builds_multi_track_audio_and_video_args() {
        let cfg = AppConfig {
            fps: 60,
            video_bitrate_kbps: 12_000,
            ..AppConfig::default()
        };
        let audio = vec![
            AudioPipeInput {
                label: "system",
                pipe_path: r"\\.\pipe\rustclip_sys_1_1".to_string(),
            },
            AudioPipeInput {
                label: "mic",
                pipe_path: r"\\.\pipe\rustclip_mic_1_2".to_string(),
            },
        ];

        let args = build_recorder_ffmpeg_args(
            &cfg,
            VideoEncoder::Nvenc,
            &SyntheticLavfiBackend,
            &audio,
        );

        assert!(args.windows(2).any(|w| w == ["-i", r"\\.\pipe\rustclip_sys_1_1"]));
        assert!(args.windows(2).any(|w| w == ["-i", r"\\.\pipe\rustclip_mic_1_2"]));
        assert!(args.windows(2).any(|w| w == ["-map", "0:v"]));
        assert!(args.windows(2).any(|w| w == ["-map", "1:a"]));
        assert!(args.windows(2).any(|w| w == ["-map", "2:a"]));
        assert!(args.windows(4).any(|w| w == ["-c:a", "aac", "-b:a", "192k"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["-bsf:v", "dump_extra=freq=keyframe"]));
        assert!(args.iter().any(|a| a == "-shortest"));
    }

    #[test]
    fn remux_removes_empty_output_file_on_failure() {
        let Ok(paths) = FfmpegPaths::discover() else {
            return;
        };

        let tmp = TempDir::new().expect("tempdir");
        let out_mp4 = tmp.path().join("broken.mp4");
        let err = remux_mpegts_to_mp4(&paths, &[0x47; 188 * 4], &out_mp4)
            .expect_err("garbage TS must fail remux");
        assert!(matches!(err, ClipperError::ExternalCommand { .. }));
        assert!(!out_mp4.exists(), "failed remux must not leave a 0-byte file");
    }

    #[test]
    fn video_filters_always_appear_after_all_audio_inputs() {
        struct FilteredBackend;

        impl CaptureBackend for FilteredBackend {
            fn backend_name(&self) -> &'static str {
                "filtered-test"
            }

            fn list_monitors(&self) -> Result<Vec<MonitorInfo>> {
                Ok(Vec::new())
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
                    format!("ddagrab=output_idx={monitor_index}:framerate={fps}"),
                ]
            }

            fn build_ffmpeg_video_filters(&self, encoder: VideoEncoder) -> Vec<String> {
                vec![
                    "-vf".to_string(),
                    format!("hwdownload,format=bgra,format={}", encoder.target_pixel_format()),
                ]
            }
        }

        let cfg = AppConfig::default();
        let audio = vec![
            AudioPipeInput {
                label: "system",
                pipe_path: r"\\.\pipe\rustclip_sys_1_1".to_string(),
            },
            AudioPipeInput {
                label: "mic",
                pipe_path: r"\\.\pipe\rustclip_mic_1_2".to_string(),
            },
        ];

        let args = build_recorder_ffmpeg_args(&cfg, VideoEncoder::Amf, &FilteredBackend, &audio);
        let last_input_idx = args
            .iter()
            .rposition(|a| a == "-i")
            .expect("expected -i inputs");
        let vf_idx = args
            .iter()
            .position(|a| a == "-vf")
            .expect("expected -vf output option");
        assert!(
            vf_idx > last_input_idx,
            "-vf at index {vf_idx} must appear after last -i at index {last_input_idx}: {args:?}"
        );

        #[cfg(windows)]
        {
            let win_args = build_recorder_ffmpeg_args(
                &cfg,
                VideoEncoder::Amf,
                &crate::platform::windows::WindowsCaptureBackend,
                &audio,
            );
            let win_last_i = win_args
                .iter()
                .rposition(|a| a == "-i")
                .expect("expected -i inputs");
            let win_vf = win_args
                .iter()
                .position(|a| a == "-vf")
                .expect("expected -vf output option");
            assert!(win_vf > win_last_i);
        }
    }

    #[test]
    fn backoff_schedule_matches_spec() {
        assert_eq!(backoff_delay_for_attempt(0), Duration::from_millis(500));
        assert_eq!(backoff_delay_for_attempt(1), Duration::from_secs(1));
        assert_eq!(backoff_delay_for_attempt(2), Duration::from_secs(2));
        assert_eq!(backoff_delay_for_attempt(3), Duration::from_secs(5));
        assert_eq!(backoff_delay_for_attempt(10), Duration::from_secs(5));
    }

    #[test]
    fn live_recorder_captures_mpegts_ring_buffer_and_remuxes_to_valid_mp4() {
        let Ok(paths) = FfmpegPaths::discover() else {
            return;
        };

        let cfg = AppConfig {
            buffer_seconds: 15,
            fps: 30,
            video_bitrate_kbps: 1_500,
            encoder_preference: EncoderPreference::Cpu,
            record_system_audio: false,
            record_mic: false,
            ram_limit_mb: 32,
            ..AppConfig::default()
        };

        let mut engine = RecorderEngine::start_with_backend(
            cfg,
            paths.clone(),
            VideoEncoder::CpuLibx264,
            Arc::new(SyntheticLavfiBackend),
            Arc::new(TestNoopGuard),
        )
        .expect("start synthetic recorder");

        // Wait ~3.5 seconds so at least one 2s GOP keyframe and ~3s of video accumulate.
        thread::sleep(Duration::from_millis(3500));

        let stats = engine.stats();
        let snap = engine.snapshot();
        engine.stop();

        assert!(stats.total_bytes > 0, "expected buffered MPEG-TS bytes");
        assert!(stats.packet_count > 0);
        assert!(!snap.is_empty(), "expected non-empty snapshot");
        assert_eq!(snap.len() % 188, 0, "snapshot must be 188-byte aligned");

        let tmp = TempDir::new().expect("tempdir");
        let out_mp4 = tmp.path().join("test_buffer.mp4");
        remux_mpegts_to_mp4(&paths, &snap, &out_mp4).expect("remux to mp4");

        let probed = probe_media_file(&paths, &out_mp4).expect("probe remuxed mp4");
        assert_eq!(probed.codec_name, "h264");
        assert_eq!(probed.width, 640);
        assert_eq!(probed.height, 360);
    }

    #[test]
    fn remux_preserves_video_and_two_audio_tracks() {
        let Ok(paths) = FfmpegPaths::discover() else {
            return;
        };

        // Generate a 2-second MPEG-TS in memory with 1 video + 2 AAC 48kHz stereo tracks.
        let ts_output = command_no_window(&paths.ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x240:rate=30:duration=2",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=2",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=880:sample_rate=48000:duration=2",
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
                "-f",
                "mpegts",
                "pipe:1",
            ])
            .output()
            .expect("run ffmpeg dual audio mpegts generator");
        assert!(ts_output.status.success(), "synthetic dual-track TS failed");

        let tmp = TempDir::new().expect("tempdir");
        let out_mp4 = tmp.path().join("dual_audio.mp4");
        remux_mpegts_to_mp4(&paths, &ts_output.stdout, &out_mp4).expect("remux dual-track MP4");

        let summary = probe_media_streams(&paths, &out_mp4).expect("probe dual-track MP4");
        assert_eq!(summary.video.codec_name, "h264");
        assert_eq!(summary.audio_streams.len(), 2);
        for track in &summary.audio_streams {
            assert_eq!(track.codec_name, "aac");
            assert_eq!(track.sample_rate, 48_000);
            assert_eq!(track.channels, 2);
        }
    }
}
