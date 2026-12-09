#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod icon;
mod sound;
mod tray_runtime;

use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use clipper_core::capture_probe::{probe_media_streams, run_self_test};
use clipper_core::config::{default_config_path, AppConfig};
use clipper_core::encoder::probe_best_encoder;
use clipper_core::ffmpeg::FfmpegPaths;
use clipper_core::logging::init_logging;
use clipper_core::platform::{show_notification, SingleInstanceGuard, DAEMON_MUTEX_NAME};
use clipper_core::recorder::{remux_mpegts_to_mp4, RecorderEngine};

struct CliFlags {
    self_test: bool,
    keep_test: bool,
    buffer_test_secs: Option<u64>,
}

fn parse_cli_flags() -> anyhow::Result<CliFlags> {
    let mut self_test = false;
    let mut keep_test = false;
    let mut buffer_test_secs = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--self-test" => self_test = true,
            "--keep-test" => keep_test = true,
            "--buffer-test" => {
                let val = args
                    .next()
                    .context("--buffer-test requires <seconds> argument (e.g. --buffer-test 15)")?;
                let secs: u64 = val
                    .parse()
                    .with_context(|| format!("invalid seconds value `{val}` for --buffer-test"))?;
                if secs == 0 {
                    bail!("--buffer-test seconds must be >= 1");
                }
                buffer_test_secs = Some(secs);
            }
            other => bail!(
                "unknown flag `{other}` (supported: --self-test, --keep-test, --buffer-test <seconds>)"
            ),
        }
    }

    Ok(CliFlags {
        self_test,
        keep_test,
        buffer_test_secs,
    })
}

fn run_self_test_mode(config: &AppConfig, keep_test: bool) -> anyhow::Result<()> {
    let paths = FfmpegPaths::discover().context("failed to locate ffmpeg/ffprobe")?;
    tracing::info!(
        ffmpeg = %paths.ffmpeg.display(),
        ffprobe = %paths.ffprobe.display(),
        "discovered FFmpeg binaries"
    );

    let report = run_self_test(config, &paths, keep_test).context("self-test failed")?;

    tracing::info!(
        backend = %report.backend_name,
        encoder = report.selected_encoder.display_name(),
        monitors = report.monitors.len(),
        codec = %report.stream_info.codec_name,
        width = report.stream_info.width,
        height = report.stream_info.height,
        fps = %report.stream_info.r_frame_rate,
        duration_secs = report.stream_info.duration_secs,
        kept_file = ?report.saved_test_file,
        "self-test passed"
    );

    println!("=== RustClip Self-Test Report ===");
    println!("Backend : {}", report.backend_name);
    println!("Encoder : {}", report.selected_encoder.display_name());
    println!("Monitors:");
    for m in &report.monitors {
        println!(
            "  [{}] {} - {}x{} @ {} Hz{}",
            m.index,
            m.name,
            m.width,
            m.height,
            m.refresh_rate_hz,
            if m.is_primary { " (primary)" } else { "" }
        );
    }
    println!(
        "FFprobe : codec={}, {}x{}, r_frame_rate={}, duration={:.2}s",
        report.stream_info.codec_name,
        report.stream_info.width,
        report.stream_info.height,
        report.stream_info.r_frame_rate,
        report.stream_info.duration_secs
    );
    if let Some(path) = &report.saved_test_file {
        println!("Saved   : {}", path.display());
    }

    Ok(())
}

fn run_buffer_test_mode(config: &AppConfig, duration_secs: u64) -> anyhow::Result<()> {
    let paths = FfmpegPaths::discover().context("failed to locate ffmpeg/ffprobe")?;
    let encoder = probe_best_encoder(&paths, config.encoder_preference)
        .context("failed to probe working video encoder")?;

    println!("=== RustClip Buffer Test ({duration_secs}s) ===");
    println!("Encoder: {}", encoder.display_name());

    let mut engine = RecorderEngine::start(config.clone(), paths.clone(), encoder)
        .context("failed to start RecorderEngine")?;

    let deadline = Instant::now() + Duration::from_secs(duration_secs);
    let mut elapsed_step = 0u64;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        thread::sleep(remaining.min(Duration::from_secs(2)));
        elapsed_step = (elapsed_step + 2).min(duration_secs);

        let stats = engine.stats();
        println!(
            "[{elapsed_step:>3}s] RAM: {:.2} MB ({} bytes) | Buffer: {:.2}s | Packets: {} | Keyframe chunks: {}",
            stats.total_mb,
            stats.total_bytes,
            stats.duration_secs,
            stats.packet_count,
            stats.keyframe_chunks
        );
    }

    let snapshot = engine.snapshot();
    let final_stats = engine.stats();
    engine.stop();

    println!(
        "Snapshot captured: {:.2} MB ({} bytes), chunks={}, keyframes={}",
        snapshot.len() as f64 / (1024.0 * 1024.0),
        snapshot.len(),
        final_stats.chunk_count,
        final_stats.keyframe_chunks
    );

    if snapshot.is_empty() {
        let recent = engine.recent_stderr_lines();
        bail!(
            "buffer snapshot is empty after {duration_secs}s (recent ffmpeg stderr: {:?})",
            recent
        );
    }

    let out_path = PathBuf::from("test_buffer.mp4");
    remux_mpegts_to_mp4(&paths, &snapshot, &out_path)
        .context("failed to remux ring buffer snapshot to test_buffer.mp4")?;

    let file_bytes = std::fs::metadata(&out_path)
        .map(|m| m.len())
        .unwrap_or_default();
    let media = probe_media_streams(&paths, &out_path)
        .context("failed to probe tracks in test_buffer.mp4")?;

    println!(
        "Saved {} ({:.2} MB). Recorder stopped cleanly.",
        out_path.display(),
        file_bytes as f64 / (1024.0 * 1024.0)
    );
    println!(
        "Video   : codec={}, {}x{}, r_frame_rate={}, duration={:.2}s",
        media.video.codec_name,
        media.video.width,
        media.video.height,
        media.video.r_frame_rate,
        media.video.duration_secs
    );
    println!(
        "Audio   : {} track(s) (expected system={}, mic={})",
        media.audio_streams.len(),
        config.record_system_audio,
        config.record_mic
    );
    for (idx, track) in media.audio_streams.iter().enumerate() {
        println!(
            "  Audio #{idx}: codec={}, {} Hz, {} ch",
            track.codec_name, track.sample_rate, track.channels
        );
    }

    Ok(())
}

fn main() -> anyhow::Result<()> {
    let flags = parse_cli_flags()?;
    let _log_guard = init_logging("clipper-daemon").context("failed to initialize logging")?;

    let config_path = default_config_path().context("failed to resolve config path")?;
    let config = AppConfig::load_or_create_default().context("failed to load configuration")?;
    config
        .ensure_clips_dir()
        .context("failed to create clips directory")?;

    tracing::info!(
        config_path = %config_path.display(),
        ?config,
        "clipper-daemon initialized"
    );

    if flags.self_test {
        run_self_test_mode(&config, flags.keep_test)?;
    }

    if let Some(secs) = flags.buffer_test_secs {
        run_buffer_test_mode(&config, secs)?;
    }

    if !flags.self_test && flags.buffer_test_secs.is_none() {
        let Some(_instance_guard) = SingleInstanceGuard::acquire(DAEMON_MUTEX_NAME)
            .context("failed to acquire single-instance mutex")?
        else {
            tracing::warn!("clipper-daemon is already running; exiting duplicate instance");
            show_notification("RustClip", "RustClip уже запущен в системном трее.");
            return Ok(());
        };
        tray_runtime::run_daemon(config)?;
    }

    Ok(())
}
