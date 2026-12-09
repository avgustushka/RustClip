use std::f32::consts::FRAC_1_SQRT_2;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use ringbuf::traits::{Consumer, Observer};
#[cfg(any(windows, test))]
use ringbuf::traits::Split;
use ringbuf::HeapCons;
#[cfg(any(windows, test))]
use ringbuf::HeapRb;

use crate::error::{ClipperError, Result};
use crate::platform::{create_audio_pipe, AudioPipe};

/// Target sample rate exchanged with FFmpeg over the audio pipe.
pub const TARGET_SAMPLE_RATE: u32 = 48_000;
/// Target channel count exchanged with FFmpeg (stereo).
pub const TARGET_CHANNELS: usize = 2;
/// Feeder interval in milliseconds (`10 ms` -> `480` stereo frames).
pub const FEEDER_TICK_MS: u64 = 10;
/// Stereo frames emitted per feeder tick (`48000 * 0.01 = 480`).
pub const FRAMES_PER_TICK: usize = 480;
/// Interleaved `f32` samples emitted per feeder tick (`480 * 2 = 960`).
pub const SAMPLES_PER_TICK: usize = FRAMES_PER_TICK * TARGET_CHANNELS;
/// Capacity of the lock-free `ringbuf` (~2 seconds of 48 kHz stereo `f32` audio).
pub const RINGBUF_CAPACITY_SAMPLES: usize = TARGET_SAMPLE_RATE as usize * TARGET_CHANNELS * 2;
/// Maximum queued lag before trimming oldest samples (~150 ms).
const MAX_QUEUED_SAMPLES: usize = SAMPLES_PER_TICK * 15;
const TRIM_TARGET_SAMPLES: usize = SAMPLES_PER_TICK * 2;

/// Selects which logical audio track a stream captures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioTrackKind {
    SystemLoopback,
    Microphone,
}

impl AudioTrackKind {
    /// Short identifier used in thread/pipe names and logs.
    pub fn pipe_tag(self) -> &'static str {
        match self {
            Self::SystemLoopback => "sys",
            Self::Microphone => "mic",
        }
    }
}

/// Remixes one interleaved multi-channel `f32` frame into stereo `[left, right]`.
///
/// Channel layouts follow standard Windows/WASAPI ordering:
/// - 1ch: Mono -> `[m, m]`
/// - 2ch: Stereo -> `[L, R]`
/// - 3ch: L, R, LFE/C -> `[L + 0.5*X, R + 0.5*X]`
/// - 4ch: FL, FR, RL, RR -> `[0.7*FL + 0.5*RL, 0.7*FR + 0.5*RR]`
/// - 6ch (5.1): FL, FR, FC, LFE, RL, RR -> ITU-R BS.775 coefficients
/// - 8ch (7.1): FL, FR, FC, LFE, RL, RR, SL, SR
pub fn remix_frame_to_stereo(frame: &[f32]) -> [f32; 2] {
    match frame.len() {
        0 => [0.0, 0.0],
        1 => [frame[0], frame[0]],
        2 => [frame[0], frame[1]],
        3 => [
            (frame[0] + 0.5 * frame[2]).clamp(-1.0, 1.0),
            (frame[1] + 0.5 * frame[2]).clamp(-1.0, 1.0),
        ],
        4 => [
            (frame[0] * 0.707 + frame[2] * 0.5).clamp(-1.0, 1.0),
            (frame[1] * 0.707 + frame[3] * 0.5).clamp(-1.0, 1.0),
        ],
        6 => {
            let (fl, fr, fc, _lfe, rl, rr) =
                (frame[0], frame[1], frame[2], frame[3], frame[4], frame[5]);
            let left = fl + FRAC_1_SQRT_2 * fc + FRAC_1_SQRT_2 * rl;
            let right = fr + FRAC_1_SQRT_2 * fc + FRAC_1_SQRT_2 * rr;
            [left.clamp(-1.0, 1.0), right.clamp(-1.0, 1.0)]
        }
        8 => {
            let (fl, fr, fc, _lfe, rl, rr, sl, sr) = (
                frame[0], frame[1], frame[2], frame[3], frame[4], frame[5], frame[6], frame[7],
            );
            let left = fl + FRAC_1_SQRT_2 * fc + 0.5 * rl + 0.5 * sl;
            let right = fr + FRAC_1_SQRT_2 * fc + 0.5 * rr + 0.5 * sr;
            [left.clamp(-1.0, 1.0), right.clamp(-1.0, 1.0)]
        }
        n => {
            let mut left = 0.0f32;
            let mut right = 0.0f32;
            let mut l_cnt = 0.0f32;
            let mut r_cnt = 0.0f32;
            for (idx, &sample) in frame.iter().take(n).enumerate() {
                if idx % 2 == 0 {
                    left += sample;
                    l_cnt += 1.0;
                } else {
                    right += sample;
                    r_cnt += 1.0;
                }
            }
            let l = if l_cnt > 0.0 { left / l_cnt } else { 0.0 };
            let r = if r_cnt > 0.0 { right / r_cnt } else { l };
            [l.clamp(-1.0, 1.0), r.clamp(-1.0, 1.0)]
        }
    }
}

/// Stateful linear-interpolation resampler + channel remapper targeting `48000 Hz` stereo `f32`.
#[derive(Debug, Clone)]
pub struct StereoResampler {
    src_rate: u32,
    src_channels: usize,
    step: f64,
    phase: f64,
    prev_frame: [f32; 2],
    has_prev: bool,
}

impl StereoResampler {
    /// Creates a new resampler from `(src_rate, src_channels)` to `48000 Hz` stereo.
    pub fn new(src_rate: u32, src_channels: usize) -> Self {
        let safe_rate = src_rate.max(1);
        let safe_channels = src_channels.max(1);
        Self {
            src_rate: safe_rate,
            src_channels: safe_channels,
            step: f64::from(safe_rate) / f64::from(TARGET_SAMPLE_RATE),
            phase: 0.0,
            prev_frame: [0.0, 0.0],
            has_prev: false,
        }
    }

    /// Processes an interleaved `f32` input buffer and appends `48000 Hz` stereo samples into `out`.
    pub fn process_interleaved(&mut self, input: &[f32], out: &mut Vec<f32>) {
        let frame_count = input.len() / self.src_channels;
        if frame_count == 0 {
            return;
        }

        if self.src_rate == TARGET_SAMPLE_RATE {
            out.reserve(frame_count * TARGET_CHANNELS);
            for frame in input.chunks_exact(self.src_channels) {
                let stereo = remix_frame_to_stereo(frame);
                out.push(stereo[0]);
                out.push(stereo[1]);
                self.prev_frame = stereo;
                self.has_prev = true;
            }
            return;
        }

        // Convert incoming frames into stereo once, then linearly interpolate across chunk boundaries.
        let mut stereo_frames: Vec<[f32; 2]> = Vec::with_capacity(frame_count);
        for frame in input.chunks_exact(self.src_channels) {
            stereo_frames.push(remix_frame_to_stereo(frame));
        }

        if !self.has_prev {
            self.prev_frame = stereo_frames[0];
            self.has_prev = true;
        }

        let estimated_out = ((frame_count as f64) / self.step).ceil() as usize + 2;
        out.reserve(estimated_out * TARGET_CHANNELS);

        // Position -1.0 corresponds to `self.prev_frame`; positions 0..frame_count-1 index `stereo_frames`.
        let mut pos = self.phase - 1.0;
        let max_pos = (frame_count as f64) - 1.0;
        while pos <= max_pos {
            let idx0 = pos.floor() as isize;
            let frac = (pos - idx0 as f64) as f32;

            let f0 = if idx0 < 0 {
                self.prev_frame
            } else {
                stereo_frames[idx0 as usize]
            };
            let idx1 = idx0 + 1;
            let f1 = if idx1 < 0 {
                self.prev_frame
            } else if (idx1 as usize) < frame_count {
                stereo_frames[idx1 as usize]
            } else {
                stereo_frames[frame_count - 1]
            };

            out.push(f0[0] + (f1[0] - f0[0]) * frac);
            out.push(f0[1] + (f1[1] - f0[1]) * frac);
            pos += self.step;
        }

        // Carry fractional phase relative to the next chunk's start (`frame_count - 1` becomes `-1`).
        self.phase = pos - max_pos;
        self.prev_frame = stereo_frames[frame_count - 1];
    }
}

/// Converts raw integer/float samples into normalized `f32` in `[-1.0, 1.0]`.
#[inline]
pub fn i16_to_f32(s: i16) -> f32 {
    f32::from(s) / 32768.0
}

#[inline]
pub fn u16_to_f32(s: u16) -> f32 {
    (f32::from(s) - 32768.0) / 32768.0
}

#[inline]
pub fn i8_to_f32(s: i8) -> f32 {
    f32::from(s) / 128.0
}

#[inline]
pub fn i32_to_f32(s: i32) -> f32 {
    (s as f64 / 2_147_483_648.0) as f32
}

type SharedConsumer = Arc<Mutex<Option<HeapCons<f32>>>>;

/// Background audio track capture + monotonic silence-padded feeder into FFmpeg's [`AudioPipe`].
pub struct AudioTrackStream {
    pipe: Arc<dyn AudioPipe>,
    stop_flag: Arc<AtomicBool>,
    feeder_handle: Option<JoinHandle<()>>,
    capture_handle: Option<JoinHandle<()>>,
}

impl AudioTrackStream {
    /// Starts capturing `kind` (system loopback or microphone) into a newly created OS [`AudioPipe`].
    pub fn start(kind: AudioTrackKind, device_name: Option<String>) -> Result<Self> {
        let pipe = create_audio_pipe(kind.pipe_tag())?;
        let active_consumer: SharedConsumer = Arc::new(Mutex::new(None));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let feeder_handle = spawn_silence_padded_feeder(
            kind,
            Arc::clone(&pipe),
            Arc::clone(&active_consumer),
            Arc::clone(&stop_flag),
        )?;

        let capture_handle = spawn_os_capture_supervisor(
            kind,
            device_name,
            active_consumer,
            Arc::clone(&stop_flag),
        )?;

        Ok(Self {
            pipe,
            stop_flag,
            feeder_handle: Some(feeder_handle),
            capture_handle,
        })
    }

    /// Starts only the silence-padded feeder thread against a custom [`AudioPipe`] and consumer (for tests).
    pub fn start_with_pipe(
        kind: AudioTrackKind,
        pipe: Arc<dyn AudioPipe>,
        active_consumer: SharedConsumer,
    ) -> Result<Self> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let feeder_handle = spawn_silence_padded_feeder(
            kind,
            Arc::clone(&pipe),
            active_consumer,
            Arc::clone(&stop_flag),
        )?;

        Ok(Self {
            pipe,
            stop_flag,
            feeder_handle: Some(feeder_handle),
            capture_handle: None,
        })
    }

    /// Returns the FFmpeg `-i` input path for this audio pipe.
    pub fn pipe_path(&self) -> String {
        self.pipe.ffmpeg_input_path()
    }

    /// Signals stop, wakes any blocked pipe I/O, and joins feeder + capture threads cleanly.
    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        self.pipe.cancel();
        if let Some(handle) = self.capture_handle.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.feeder_handle.take() {
            let _ = handle.join();
        }
        self.pipe.close();
    }
}

impl Drop for AudioTrackStream {
    fn drop(&mut self) {
        self.stop();
    }
}

fn spawn_silence_padded_feeder(
    kind: AudioTrackKind,
    pipe: Arc<dyn AudioPipe>,
    active_consumer: SharedConsumer,
    stop_flag: Arc<AtomicBool>,
) -> Result<JoinHandle<()>> {
    thread::Builder::new()
        .name(format!("rustclip-audio-feeder-{}", kind.pipe_tag()))
        .spawn(move || {
            run_silence_padded_feeder(kind, pipe, active_consumer, stop_flag);
        })
        .map_err(|err| ClipperError::Platform(format!("failed to spawn audio feeder: {err}")))
}

fn run_silence_padded_feeder(
    kind: AudioTrackKind,
    pipe: Arc<dyn AudioPipe>,
    active_consumer: SharedConsumer,
    stop_flag: Arc<AtomicBool>,
) {
    match pipe.wait_for_client() {
        Ok(true) => {}
        Ok(false) => return,
        Err(err) => {
            tracing::warn!(track = kind.pipe_tag(), error = %err, "audio pipe wait_for_client failed");
            return;
        }
    }

    let tick = Duration::from_millis(FEEDER_TICK_MS);
    let mut next_tick = Instant::now();
    let mut samples = [0.0f32; SAMPLES_PER_TICK];
    let mut bytes = [0u8; SAMPLES_PER_TICK * 4];

    while !stop_flag.load(Ordering::Acquire) {
        samples.fill(0.0);

        {
            let mut guard = active_consumer.lock();
            if let Some(cons) = guard.as_mut() {
                let avail = cons.occupied_len();
                if avail > MAX_QUEUED_SAMPLES {
                    // Keep the newest ~20ms so device hiccups never accumulate multi-second audio lag.
                    let to_skip = avail - TRIM_TARGET_SAMPLES;
                    let _ = cons.skip(to_skip);
                }
                let _read = cons.pop_slice(&mut samples);
            }
        }

        for (idx, &sample) in samples.iter().enumerate() {
            let le = sample.to_le_bytes();
            let base = idx * 4;
            bytes[base..base + 4].copy_from_slice(&le);
        }

        match pipe.write_all(&bytes) {
            Ok(true) => {}
            Ok(false) => break,
            Err(err) => {
                if !stop_flag.load(Ordering::Acquire) {
                    tracing::warn!(track = kind.pipe_tag(), error = %err, "audio pipe write failed");
                }
                break;
            }
        }

        next_tick += tick;
        let now = Instant::now();
        if next_tick > now {
            thread::sleep(next_tick - now);
        } else if now.duration_since(next_tick) > Duration::from_millis(200) {
            // Re-anchor after a large OS scheduling pause without bursting stale ticks.
            next_tick = now;
        }
    }
}

#[cfg(windows)]
fn spawn_os_capture_supervisor(
    kind: AudioTrackKind,
    device_name: Option<String>,
    active_consumer: SharedConsumer,
    stop_flag: Arc<AtomicBool>,
) -> Result<Option<JoinHandle<()>>> {
    let handle = thread::Builder::new()
        .name(format!("rustclip-wasapi-{}", kind.pipe_tag()))
        .spawn(move || {
            windows_wasapi::run_capture_supervisor(kind, device_name, active_consumer, stop_flag);
        })
        .map_err(|err| ClipperError::Platform(format!("failed to spawn WASAPI thread: {err}")))?;
    Ok(Some(handle))
}

#[cfg(not(windows))]
fn spawn_os_capture_supervisor(
    _kind: AudioTrackKind,
    _device_name: Option<String>,
    _active_consumer: SharedConsumer,
    _stop_flag: Arc<AtomicBool>,
) -> Result<Option<JoinHandle<()>>> {
    Ok(None)
}

#[cfg(windows)]
mod windows_wasapi {
    use super::*;
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{Device, SampleFormat, Stream, StreamConfig};
    use ringbuf::traits::Producer;
    use ringbuf::HeapProd;

    const RECONNECT_POLL_INTERVAL: Duration = Duration::from_secs(2);
    const STOP_CHECK_STEP: Duration = Duration::from_millis(100);

    struct ActiveWasapiSession {
        device_name: String,
        _stream: Stream,
        error_flag: Arc<AtomicBool>,
    }

    pub(super) fn run_capture_supervisor(
        kind: AudioTrackKind,
        preferred_mic_name: Option<String>,
        active_consumer: SharedConsumer,
        stop_flag: Arc<AtomicBool>,
    ) {
        let mut session: Option<ActiveWasapiSession> = None;

        while !stop_flag.load(Ordering::Acquire) {
            let needs_reconnect = match &session {
                None => true,
                Some(active) => {
                    if active.error_flag.load(Ordering::Acquire) {
                        tracing::warn!(
                            track = kind.pipe_tag(),
                            device = %active.device_name,
                            "WASAPI stream reported error; reconnecting"
                        );
                        true
                    } else if kind == AudioTrackKind::SystemLoopback {
                        let host = cpal::default_host();
                        let current_default = host
                            .default_output_device()
                            .and_then(|d| d.name().ok());
                        match current_default {
                            Some(name) if name != active.device_name => {
                                tracing::info!(
                                    old = %active.device_name,
                                    new = %name,
                                    "default audio output device changed; switching loopback"
                                );
                                true
                            }
                            _ => false,
                        }
                    } else {
                        false
                    }
                }
            };

            if needs_reconnect {
                session = None;
                *active_consumer.lock() = None;

                match open_wasapi_session(kind, preferred_mic_name.as_deref(), &active_consumer) {
                    Ok(new_session) => {
                        tracing::info!(
                            track = kind.pipe_tag(),
                            device = %new_session.device_name,
                            "WASAPI capture stream started"
                        );
                        session = Some(new_session);
                    }
                    Err(err) => {
                        tracing::warn!(
                            track = kind.pipe_tag(),
                            error = %err,
                            "WASAPI device unavailable; continuing with silence until retry"
                        );
                    }
                }
            }

            // Sleep up to 2s in 100ms increments so stop() returns promptly.
            let mut waited = Duration::ZERO;
            while waited < RECONNECT_POLL_INTERVAL && !stop_flag.load(Ordering::Acquire) {
                thread::sleep(STOP_CHECK_STEP);
                waited += STOP_CHECK_STEP;
            }
        }

        drop(session);
        *active_consumer.lock() = None;
    }

    fn open_wasapi_session(
        kind: AudioTrackKind,
        preferred_mic_name: Option<&str>,
        active_consumer: &SharedConsumer,
    ) -> std::result::Result<ActiveWasapiSession, String> {
        let host = cpal::default_host();

        let (device, supported_config): (Device, StreamConfig) = match kind {
            AudioTrackKind::SystemLoopback => {
                let dev = host
                    .default_output_device()
                    .ok_or_else(|| "no default output device for WASAPI loopback".to_string())?;
                let cfg = dev
                    .default_output_config()
                    .map_err(|e| format!("default_output_config failed: {e}"))?;
                (dev, cfg.into())
            }
            AudioTrackKind::Microphone => {
                let dev = select_input_device(&host, preferred_mic_name)
                    .ok_or_else(|| "no matching microphone input device found".to_string())?;
                let cfg = dev
                    .default_input_config()
                    .map_err(|e| format!("default_input_config failed: {e}"))?;
                (dev, cfg.into())
            }
        };

        let sample_format = match kind {
            AudioTrackKind::SystemLoopback => device
                .default_output_config()
                .map_err(|e| format!("default_output_config failed: {e}"))?
                .sample_format(),
            AudioTrackKind::Microphone => device
                .default_input_config()
                .map_err(|e| format!("default_input_config failed: {e}"))?
                .sample_format(),
        };

        let device_name = device.name().unwrap_or_else(|_| "Unknown WASAPI device".into());
        let src_rate = supported_config.sample_rate.0;
        let src_channels = usize::from(supported_config.channels);

        let rb = HeapRb::<f32>::new(RINGBUF_CAPACITY_SAMPLES);
        let (prod, cons) = rb.split();
        *active_consumer.lock() = Some(cons);

        let error_flag = Arc::new(AtomicBool::new(false));
        let err_flag_cb = Arc::clone(&error_flag);
        let err_cb = move |err: cpal::StreamError| {
            tracing::warn!(track = kind.pipe_tag(), error = %err, "WASAPI stream error callback");
            err_flag_cb.store(true, Ordering::Release);
        };

        let stream = build_typed_input_stream(
            &device,
            &supported_config,
            sample_format,
            src_rate,
            src_channels,
            prod,
            err_cb,
        )?;

        stream
            .play()
            .map_err(|e| format!("WASAPI stream.play() failed: {e}"))?;

        Ok(ActiveWasapiSession {
            device_name,
            _stream: stream,
            error_flag,
        })
    }

    fn select_input_device(host: &cpal::Host, preferred_name: Option<&str>) -> Option<Device> {
        if let Some(target) = preferred_name.map(str::trim).filter(|s| !s.is_empty()) {
            if let Ok(mut devices) = host.input_devices() {
                if let Some(found) = devices.find(|d| {
                    d.name()
                        .map(|n| n.eq_ignore_ascii_case(target) || n.contains(target))
                        .unwrap_or(false)
                }) {
                    return Some(found);
                }
            }
        }
        host.default_input_device()
    }

    fn build_typed_input_stream<E>(
        device: &Device,
        config: &StreamConfig,
        sample_format: SampleFormat,
        src_rate: u32,
        src_channels: usize,
        mut prod: HeapProd<f32>,
        err_cb: E,
    ) -> std::result::Result<Stream, String>
    where
        E: FnMut(cpal::StreamError) + Send + 'static,
    {
        let mut resampler = StereoResampler::new(src_rate, src_channels);
        let mut scratch_in: Vec<f32> = Vec::with_capacity(4096);
        let mut scratch_out: Vec<f32> = Vec::with_capacity(4096);

        let stream_res = match sample_format {
            SampleFormat::F32 => device.build_input_stream(
                config,
                move |data: &[f32], _| {
                    scratch_out.clear();
                    resampler.process_interleaved(data, &mut scratch_out);
                    let _ = prod.push_slice(&scratch_out);
                },
                err_cb,
                None,
            ),
            SampleFormat::I16 => device.build_input_stream(
                config,
                move |data: &[i16], _| {
                    scratch_in.clear();
                    scratch_in.extend(data.iter().copied().map(i16_to_f32));
                    scratch_out.clear();
                    resampler.process_interleaved(&scratch_in, &mut scratch_out);
                    let _ = prod.push_slice(&scratch_out);
                },
                err_cb,
                None,
            ),
            SampleFormat::U16 => device.build_input_stream(
                config,
                move |data: &[u16], _| {
                    scratch_in.clear();
                    scratch_in.extend(data.iter().copied().map(u16_to_f32));
                    scratch_out.clear();
                    resampler.process_interleaved(&scratch_in, &mut scratch_out);
                    let _ = prod.push_slice(&scratch_out);
                },
                err_cb,
                None,
            ),
            SampleFormat::I8 => device.build_input_stream(
                config,
                move |data: &[i8], _| {
                    scratch_in.clear();
                    scratch_in.extend(data.iter().copied().map(i8_to_f32));
                    scratch_out.clear();
                    resampler.process_interleaved(&scratch_in, &mut scratch_out);
                    let _ = prod.push_slice(&scratch_out);
                },
                err_cb,
                None,
            ),
            SampleFormat::I32 => device.build_input_stream(
                config,
                move |data: &[i32], _| {
                    scratch_in.clear();
                    scratch_in.extend(data.iter().copied().map(i32_to_f32));
                    scratch_out.clear();
                    resampler.process_interleaved(&scratch_in, &mut scratch_out);
                    let _ = prod.push_slice(&scratch_out);
                },
                err_cb,
                None,
            ),
            other => {
                return Err(format!("unsupported WASAPI sample format: {other:?}"));
            }
        };

        stream_res.map_err(|e| format!("build_input_stream failed: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ringbuf::traits::Producer;
    use std::f64::consts::TAU;

    #[test]
    fn remixes_mono_5_1_and_7_1_to_stereo() {
        assert_eq!(remix_frame_to_stereo(&[0.42]), [0.42, 0.42]);
        assert_eq!(remix_frame_to_stereo(&[0.25, -0.75]), [0.25, -0.75]);

        // 5.1: FL, FR, FC, LFE, RL, RR
        let surround_51 = [0.3, -0.2, 0.4, 0.9, 0.2, -0.1];
        let [l51, r51] = remix_frame_to_stereo(&surround_51);
        let expected_l51 = 0.3 + FRAC_1_SQRT_2 * 0.4 + FRAC_1_SQRT_2 * 0.2;
        let expected_r51 = -0.2 + FRAC_1_SQRT_2 * 0.4 + FRAC_1_SQRT_2 * -0.1;
        assert!((l51 - expected_l51).abs() < 1e-5);
        assert!((r51 - expected_r51).abs() < 1e-5);

        // 7.1: FL, FR, FC, LFE, RL, RR, SL, SR
        let surround_71 = [0.2, 0.1, 0.2, 0.5, 0.2, 0.2, 0.1, 0.3];
        let [l71, r71] = remix_frame_to_stereo(&surround_71);
        let expected_l71 = 0.2 + FRAC_1_SQRT_2 * 0.2 + 0.5 * 0.2 + 0.5 * 0.1;
        let expected_r71 = 0.1 + FRAC_1_SQRT_2 * 0.2 + 0.5 * 0.2 + 0.5 * 0.3;
        assert!((l71 - expected_l71).abs() < 1e-5);
        assert!((r71 - expected_r71).abs() < 1e-5);
    }

    #[test]
    fn resamples_44100_mono_to_48000_stereo_cleanly_across_chunks() {
        let src_rate = 44_100u32;
        let duration_secs = 1.0f64;
        let src_frames = (f64::from(src_rate) * duration_secs) as usize;
        let freq_hz = 440.0f64;

        let mut mono_input = Vec::with_capacity(src_frames);
        for i in 0..src_frames {
            let t = i as f64 / f64::from(src_rate);
            mono_input.push((TAU * freq_hz * t).sin() as f32 * 0.5);
        }

        let mut resampler = StereoResampler::new(src_rate, 1);
        let mut out = Vec::new();
        for chunk in mono_input.chunks(317) {
            resampler.process_interleaved(chunk, &mut out);
        }

        assert_eq!(out.len() % 2, 0);
        let out_frames = out.len() / 2;
        // Expect ~48000 frames (within +/- 5 frames due to boundary filter window)
        assert!(
            (47_990..=48_010).contains(&out_frames),
            "expected ~48000 output frames, got {out_frames}"
        );

        // Verify mono upmix duplicated L == R and stayed smooth without clipping.
        let (pairs, _) = out.as_chunks::<2>();
        for pair in pairs {
            assert!((pair[0] - pair[1]).abs() < 1e-6);
            assert!(pair[0].abs() <= 0.51);
        }
    }

    #[test]
    fn resamples_96000_to_48000_stereo() {
        let mut resampler = StereoResampler::new(96_000, 2);
        let mut input = Vec::with_capacity(9_600 * 2);
        for i in 0..9_600 {
            let v = (i as f32 / 9_600.0) * 2.0 - 1.0;
            input.push(v);
            input.push(-v);
        }

        let mut out = Vec::new();
        resampler.process_interleaved(&input, &mut out);
        let out_frames = out.len() / 2;
        assert!(
            (4_795..=4_805).contains(&out_frames),
            "expected ~4800 output frames, got {out_frames}"
        );
    }

    struct InMemoryTestPipe {
        written: Mutex<Vec<u8>>,
        cancelled: AtomicBool,
    }

    impl InMemoryTestPipe {
        fn new() -> Self {
            Self {
                written: Mutex::new(Vec::new()),
                cancelled: AtomicBool::new(false),
            }
        }

        fn snapshot_f32(&self) -> Vec<f32> {
            let guard = self.written.lock();
            let (chunks, _) = guard.as_chunks::<4>();
            chunks
                .iter()
                .map(|c| f32::from_le_bytes(*c))
                .collect()
        }
    }

    impl AudioPipe for InMemoryTestPipe {
        fn ffmpeg_input_path(&self) -> String {
            "in-memory-test-pipe".to_string()
        }

        fn wait_for_client(&self) -> Result<bool> {
            Ok(!self.cancelled.load(Ordering::Acquire))
        }

        fn write_all(&self, data: &[u8]) -> Result<bool> {
            if self.cancelled.load(Ordering::Acquire) {
                return Ok(false);
            }
            self.written.lock().extend_from_slice(data);
            Ok(true)
        }

        fn cancel(&self) {
            self.cancelled.store(true, Ordering::Release);
        }

        fn close(&self) {
            self.cancel();
        }
    }

    #[test]
    fn silence_padded_feeder_pads_zeroes_then_streams_real_samples() {
        let pipe = Arc::new(InMemoryTestPipe::new());
        let rb = HeapRb::<f32>::new(RINGBUF_CAPACITY_SAMPLES);
        let (mut prod, cons) = rb.split();
        let active_consumer = Arc::new(Mutex::new(Some(cons)));

        let mut stream = AudioTrackStream::start_with_pipe(
            AudioTrackKind::SystemLoopback,
            Arc::clone(&pipe) as Arc<dyn AudioPipe>,
            active_consumer,
        )
        .expect("start test feeder");

        // Let feeder emit a few silence ticks first.
        thread::sleep(Duration::from_millis(55));
        let silence_only = pipe.snapshot_f32();
        assert!(
            silence_only.len() >= SAMPLES_PER_TICK * 2,
            "expected at least 2 ticks of silence"
        );
        assert!(silence_only.iter().all(|&s| s == 0.0));

        // Now push real non-zero audio samples into ringbuf.
        let active_samples = vec![0.25f32; SAMPLES_PER_TICK * 2];
        let pushed = prod.push_slice(&active_samples);
        assert_eq!(pushed, active_samples.len());

        thread::sleep(Duration::from_millis(55));
        stream.stop();

        let all_samples = pipe.snapshot_f32();
        let non_zero_count = all_samples.iter().filter(|&&s| (s - 0.25).abs() < 1e-6).count();
        assert_eq!(non_zero_count, active_samples.len());
    }
}
