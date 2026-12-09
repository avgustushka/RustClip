#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod theme;
mod timeline;
mod worker;

use anyhow::Context;
use clipper_core::config::{default_config_path, AppConfig};
use clipper_core::ffmpeg::FfmpegPaths;
use clipper_core::logging::init_logging;
use clipper_core::platform::{
    focus_existing_window_by_title, show_notification, SingleInstanceGuard, UI_MUTEX_NAME,
};

use crate::app::RustClipApp;

const WINDOW_TITLE: &str = "RustClip — Галерея и Триммер";

fn main() -> anyhow::Result<()> {
    let _log_guard = init_logging("clipper-ui").context("failed to initialize logging")?;

    let Some(_instance_guard) =
        SingleInstanceGuard::acquire(UI_MUTEX_NAME).context("failed to acquire UI mutex")?
    else {
        tracing::info!("clipper-ui is already open; focusing existing window");
        if !focus_existing_window_by_title(WINDOW_TITLE) {
            show_notification("RustClip", "Окно RustClip уже открыто.");
        }
        return Ok(());
    };

    let config_path = default_config_path().context("failed to resolve config path")?;
    let config = AppConfig::load_or_create_default().context("failed to load configuration")?;
    config
        .ensure_clips_dir()
        .context("failed to create clips directory")?;

    tracing::info!(
        config_path = %config_path.display(),
        clips_dir = %config.clips_dir.display(),
        "starting clipper-ui"
    );

    let ffmpeg_res = FfmpegPaths::discover().map_err(|e| e.to_string());

    let native_options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([1160.0, 740.0])
            .with_min_inner_size([860.0, 560.0])
            .with_title(WINDOW_TITLE),
        ..Default::default()
    };

    eframe::run_native(
        "RustClip",
        native_options,
        Box::new(move |cc| Ok(Box::new(RustClipApp::new(cc, config, ffmpeg_res)))),
    )
    .map_err(|err| anyhow::anyhow!("eframe failed: {err}"))?;

    Ok(())
}
