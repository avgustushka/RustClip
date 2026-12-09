use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use clipper_core::clip_inspect::{
    extract_filmstrip, extract_preview_frame, extract_waveform, scan_clips_dir, trim_lossless,
    trim_replace_with_backup, unique_trimmed_path, ClipMetadata,
};
use clipper_core::clip_saver::{generate_thumbnail, thumbnail_path_for_clip};
use clipper_core::config::EncoderPreference;
use clipper_core::encoder::{probe_best_encoder, VideoEncoder};
use clipper_core::exporter::{export_clip, unique_export_path, ExportOptions, ExportResult};
use clipper_core::ffmpeg::FfmpegPaths;
use clipper_core::platform::{
    default_audio_backend, default_capture_backend, default_clipboard_backend, AudioDeviceInfo,
    MonitorInfo,
};
use eframe::egui::{self, ColorImage};

/// Tasks dispatched from the `egui` UI thread to the background FFmpeg worker.
pub enum UiTask {
    ScanClips {
        clips_dir: PathBuf,
    },
    LoadClipDetails {
        clip_path: PathBuf,
        duration_secs: f64,
    },
    ExtractPreview {
        clip_path: PathBuf,
        timestamp_secs: f64,
        request_seq: u64,
    },
    TrimClip {
        input: PathBuf,
        start_secs: f64,
        end_secs: f64,
        keep_track_1: bool,
        keep_track_2: bool,
        replace_original: bool,
    },
    ExportClip {
        input: PathBuf,
        options: ExportOptions,
        copy_to_clipboard: bool,
    },
    ProbeHardware {
        preference: EncoderPreference,
    },
}

/// Results returned by the background FFmpeg worker to the UI thread.
pub enum UiResult {
    ClipsScanned(Result<Vec<ClipMetadata>, String>),
    ClipDetailsLoaded {
        clip_path: PathBuf,
        filmstrip: Vec<ColorImage>,
        waveform: Vec<f32>,
        initial_preview: Option<ColorImage>,
        generated_thumb: Option<PathBuf>,
    },
    PreviewFrameLoaded {
        clip_path: PathBuf,
        request_seq: u64,
        image: Result<ColorImage, String>,
    },
    TrimFinished(Result<PathBuf, String>),
    ExportProgress(f32),
    ExportFinished {
        result: Result<ExportResult, String>,
        copied_to_clipboard: Option<Result<(), String>>,
    },
    HardwareProbed {
        monitors: Vec<MonitorInfo>,
        mic_devices: Vec<AudioDeviceInfo>,
        detected_encoder: Option<VideoEncoder>,
    },
}

/// Owns the channels connecting the UI thread to the background FFmpeg worker thread.
pub struct BackgroundWorker {
    tx: Sender<UiTask>,
    rx: Receiver<UiResult>,
}

impl BackgroundWorker {
    pub fn spawn(ctx: egui::Context, paths: FfmpegPaths) -> Result<Self, String> {
        let (task_tx, task_rx) = mpsc::channel::<UiTask>();
        let (res_tx, res_rx) = mpsc::channel::<UiResult>();

        thread::Builder::new()
            .name("rustclip-ui-worker".to_string())
            .spawn(move || {
                run_worker_loop(ctx, paths, task_rx, res_tx);
            })
            .map_err(|err| format!("failed to spawn rustclip-ui background worker: {err}"))?;

        Ok(Self {
            tx: task_tx,
            rx: res_rx,
        })
    }

    pub fn send(&self, task: UiTask) {
        let _ = self.tx.send(task);
    }

    pub fn try_recv(&self) -> Option<UiResult> {
        self.rx.try_recv().ok()
    }
}

fn decode_image_bytes(bytes: &[u8]) -> Result<ColorImage, String> {
    let dyn_img = image::load_from_memory(bytes).map_err(|e| format!("image decode error: {e}"))?;
    let rgba = dyn_img.to_rgba8();
    let size = [rgba.width() as usize, rgba.height() as usize];
    Ok(ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()))
}

fn run_worker_loop(
    ctx: egui::Context,
    paths: FfmpegPaths,
    task_rx: Receiver<UiTask>,
    res_tx: Sender<UiResult>,
) {
    while let Ok(task) = task_rx.recv() {
        let mut current = task;
        while let UiTask::ExtractPreview { .. } = current {
            match task_rx.try_recv() {
                Ok(next @ UiTask::ExtractPreview { .. }) => current = next,
                Ok(other) => {
                    handle_single_task(&ctx, &paths, current, &res_tx);
                    ctx.request_repaint();
                    current = other;
                    break;
                }
                Err(_) => break,
            }
        }

        handle_single_task(&ctx, &paths, current, &res_tx);
        ctx.request_repaint();
    }
}

fn handle_single_task(
    ctx: &egui::Context,
    paths: &FfmpegPaths,
    task: UiTask,
    res_tx: &Sender<UiResult>,
) {
    match task {
        UiTask::ScanClips { clips_dir } => {
            let result = scan_clips_dir(&clips_dir, paths).map_err(|e| e.to_string());
            let _ = res_tx.send(UiResult::ClipsScanned(result));
        }
        UiTask::LoadClipDetails {
            clip_path,
            duration_secs,
        } => {
            let expected_thumb = thumbnail_path_for_clip(&clip_path);
            let generated_thumb = if !expected_thumb.is_file() {
                generate_thumbnail(paths, &clip_path, &expected_thumb)
                    .ok()
                    .map(|()| expected_thumb)
            } else {
                None
            };

            let strip_paths =
                extract_filmstrip(paths, &clip_path, duration_secs, 12).unwrap_or_default();
            let mut filmstrip = Vec::with_capacity(strip_paths.len());
            for p in strip_paths {
                if let Ok(bytes) = std::fs::read(&p) {
                    if let Ok(img) = decode_image_bytes(&bytes) {
                        filmstrip.push(img);
                    }
                }
            }

            let waveform =
                extract_waveform(paths, &clip_path, 120).unwrap_or_else(|_| vec![0.0; 120]);
            let initial_preview = extract_preview_frame(paths, &clip_path, 0.0)
                .ok()
                .and_then(|bytes| decode_image_bytes(&bytes).ok());

            let _ = res_tx.send(UiResult::ClipDetailsLoaded {
                clip_path,
                filmstrip,
                waveform,
                initial_preview,
                generated_thumb,
            });
        }
        UiTask::ExtractPreview {
            clip_path,
            timestamp_secs,
            request_seq,
        } => {
            let image = extract_preview_frame(paths, &clip_path, timestamp_secs)
                .map_err(|e| e.to_string())
                .and_then(|bytes| decode_image_bytes(&bytes));
            let _ = res_tx.send(UiResult::PreviewFrameLoaded {
                clip_path,
                request_seq,
                image,
            });
        }
        UiTask::TrimClip {
            input,
            start_secs,
            end_secs,
            keep_track_1,
            keep_track_2,
            replace_original,
        } => {
            let result = if replace_original {
                trim_replace_with_backup(
                    &input,
                    start_secs,
                    end_secs,
                    keep_track_1,
                    keep_track_2,
                    paths,
                )
            } else {
                let output = unique_trimmed_path(&input);
                trim_lossless(
                    &input,
                    &output,
                    start_secs,
                    end_secs,
                    keep_track_1,
                    keep_track_2,
                    paths,
                )
            }
            .map_err(|e| e.to_string());

            let _ = res_tx.send(UiResult::TrimFinished(result));
        }
        UiTask::ExportClip {
            input,
            options,
            copy_to_clipboard,
        } => {
            let output = unique_export_path(&input, options.preset);
            let res = export_clip(&input, &output, &options, paths, |progress| {
                let _ = res_tx.send(UiResult::ExportProgress(progress));
                ctx.request_repaint();
            })
            .map_err(|e| e.to_string());

            let copied_to_clipboard = match (&res, copy_to_clipboard) {
                (Ok(exported), true) => {
                    let clip_backend = default_clipboard_backend();
                    Some(
                        clip_backend
                            .copy_file_to_clipboard(&exported.output_path)
                            .map_err(|e| e.to_string()),
                    )
                }
                _ => None,
            };

            let _ = res_tx.send(UiResult::ExportFinished {
                result: res,
                copied_to_clipboard,
            });
        }
        UiTask::ProbeHardware { preference } => {
            let monitors = default_capture_backend().list_monitors().unwrap_or_default();
            let mic_devices = default_audio_backend()
                .list_input_devices()
                .unwrap_or_default();
            let detected_encoder = probe_best_encoder(paths, preference).ok();
            let _ = res_tx.send(UiResult::HardwareProbed {
                monitors,
                mic_devices,
                detected_encoder,
            });
        }
    }
}
