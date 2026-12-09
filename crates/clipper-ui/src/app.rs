use std::path::PathBuf;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, TimeZone};
use clipper_core::clip_inspect::ClipMetadata;
use clipper_core::config::{AppConfig, EncoderPreference};
use clipper_core::encoder::VideoEncoder;
use clipper_core::exporter::{compute_export_plan, ExportOptions, ExportPreset};
use clipper_core::ffmpeg::FfmpegPaths;
use clipper_core::hotkey::{HotkeyCode, HotkeyModifiers, ParsedHotkey};
use clipper_core::platform::{
    check_daemon_status, default_autostart_backend, default_clipboard_backend,
    open_file_in_default_player, open_folder_in_file_manager, signal_daemon_config_reload,
    AudioDeviceInfo, DaemonStatus, MonitorInfo,
};
use eframe::egui::{self, Key, RichText, Rounding, TextureHandle, TextureOptions, Vec2};

use crate::theme::{
    apply_dark_theme, install_cyrillic_font, ACCENT, ACCENT_AMBER, ACCENT_GREEN, ACCENT_RED,
    BG_CARD, BG_CARD_SELECTED, BG_PRIMARY, BORDER_SUBTLE, TEXT_MUTED, TEXT_PRIMARY,
};
use crate::timeline::{show_timeline, DragTarget};
use crate::worker::{BackgroundWorker, UiResult, UiTask};

const PREVIEW_DEBOUNCE: Duration = Duration::from_millis(120);
const AUTOSTART_APP_NAME: &str = "RustClip";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Clips,
    Settings,
}

pub struct RustClipApp {
    config: AppConfig,
    draft_config: AppConfig,
    draft_clips_dir_str: String,
    autostart_enabled: bool,
    ffmpeg_error: Option<String>,
    worker: Option<BackgroundWorker>,
    tab: ActiveTab,
    daemon_status: DaemonStatus,
    last_daemon_check: Instant,

    monitors: Vec<MonitorInfo>,
    mic_devices: Vec<AudioDeviceInfo>,
    detected_encoder: VideoEncoder,

    clips: Vec<ClipMetadata>,
    is_scanning: bool,
    search_query: String,
    selected_path: Option<PathBuf>,

    // Per-clip trimmer state
    in_secs: f64,
    out_secs: f64,
    playhead_secs: f64,
    keep_track_1: bool,
    keep_track_2: bool,
    replace_original: bool,
    active_drag: Option<DragTarget>,

    // Export state
    export_preset: ExportPreset,
    two_pass_cpu: bool,
    copy_after_export: bool,
    is_exporting: bool,
    export_progress: f32,

    // GPU textures for filmstrip & preview
    filmstrip_textures: Vec<TextureHandle>,
    waveform: Vec<f32>,
    preview_texture: Option<TextureHandle>,
    loading_timeline: bool,
    loading_preview: bool,
    is_trimming: bool,

    // Debounced scrub preview
    pending_scrub: Option<(PathBuf, f64, Instant)>,
    preview_seq: u64,

    // Inline rename & delete confirmation
    renaming_path: Option<PathBuf>,
    rename_input: String,
    confirm_delete_path: Option<PathBuf>,

    // Interactive press-to-bind hotkey capture
    capturing_hotkey: bool,
    pending_hotkey: Option<String>,

    status_banner: Option<(String, bool)>,
}

impl RustClipApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        config: AppConfig,
        ffmpeg_res: Result<FfmpegPaths, String>,
    ) -> Self {
        egui_extras::install_image_loaders(&cc.egui_ctx);
        apply_dark_theme(&cc.egui_ctx);
        install_cyrillic_font(&cc.egui_ctx);

        let autostart_enabled = default_autostart_backend()
            .is_enabled(AUTOSTART_APP_NAME)
            .unwrap_or(false);

        let (worker, ffmpeg_error, is_scanning) = match ffmpeg_res {
            Ok(paths) => match BackgroundWorker::spawn(cc.egui_ctx.clone(), paths) {
                Ok(w) => {
                    w.send(UiTask::ScanClips {
                        clips_dir: config.clips_dir.clone(),
                    });
                    w.send(UiTask::ProbeHardware {
                        preference: config.encoder_preference,
                    });
                    (Some(w), None, true)
                }
                Err(err) => {
                    tracing::error!(error = %err, "failed to start background worker");
                    (None, Some(err), false)
                }
            },
            Err(err) => (None, Some(err), false),
        };

        let draft_clips_dir_str = config.clips_dir.to_string_lossy().into_owned();

        Self {
            draft_config: config.clone(),
            config,
            draft_clips_dir_str,
            autostart_enabled,
            ffmpeg_error,
            worker,
            tab: ActiveTab::Clips,
            daemon_status: check_daemon_status(),
            last_daemon_check: Instant::now(),
            monitors: Vec::new(),
            mic_devices: Vec::new(),
            detected_encoder: VideoEncoder::CpuLibx264,
            clips: Vec::new(),
            is_scanning,
            search_query: String::new(),
            selected_path: None,
            in_secs: 0.0,
            out_secs: 30.0,
            playhead_secs: 0.0,
            keep_track_1: true,
            keep_track_2: true,
            replace_original: false,
            active_drag: None,
            export_preset: ExportPreset::Discord10MB,
            two_pass_cpu: false,
            copy_after_export: true,
            is_exporting: false,
            export_progress: 0.0,
            filmstrip_textures: Vec::new(),
            waveform: Vec::new(),
            preview_texture: None,
            loading_timeline: false,
            loading_preview: false,
            is_trimming: false,
            pending_scrub: None,
            preview_seq: 0,
            renaming_path: None,
            rename_input: String::new(),
            confirm_delete_path: None,
            capturing_hotkey: false,
            pending_hotkey: None,
            status_banner: None,
        }
    }

    fn selected_clip(&self) -> Option<&ClipMetadata> {
        let sel = self.selected_path.as_ref()?;
        self.clips.iter().find(|c| &c.path == sel)
    }

    fn select_clip(&mut self, clip: ClipMetadata) {
        self.selected_path = Some(clip.path.clone());
        self.in_secs = 0.0;
        self.out_secs = clip.duration_secs.max(0.5);
        self.playhead_secs = 0.0;
        self.keep_track_1 = true;
        self.keep_track_2 = clip.audio_track_count >= 2;
        self.filmstrip_textures.clear();
        self.waveform.clear();
        self.preview_texture = None;
        self.pending_scrub = None;

        if let Some(worker) = &self.worker {
            self.loading_timeline = true;
            self.loading_preview = true;
            worker.send(UiTask::LoadClipDetails {
                clip_path: clip.path,
                duration_secs: clip.duration_secs,
            });
        }
    }

    fn request_preview_at(&mut self, clip_path: PathBuf, ts: f64, immediate: bool) {
        if immediate {
            self.pending_scrub = None;
            self.dispatch_preview(clip_path, ts);
        } else {
            self.pending_scrub = Some((clip_path, ts, Instant::now()));
        }
    }

    fn dispatch_preview(&mut self, clip_path: PathBuf, ts: f64) {
        if let Some(worker) = &self.worker {
            self.preview_seq = self.preview_seq.wrapping_add(1);
            self.loading_preview = true;
            worker.send(UiTask::ExtractPreview {
                clip_path,
                timestamp_secs: ts,
                request_seq: self.preview_seq,
            });
        }
    }

    fn trigger_rescan(&mut self) {
        if let Some(worker) = &self.worker {
            self.is_scanning = true;
            worker.send(UiTask::ScanClips {
                clips_dir: self.config.clips_dir.clone(),
            });
        }
    }

    fn poll_worker(&mut self, ctx: &egui::Context) {
        let mut results = Vec::new();
        if let Some(worker) = &self.worker {
            while let Some(res) = worker.try_recv() {
                results.push(res);
            }
        }

        for res in results {
            match res {
                UiResult::ClipsScanned(Ok(clips)) => {
                    self.is_scanning = false;
                    self.clips = clips;
                    let still_exists = self
                        .selected_path
                        .as_ref()
                        .map(|p| self.clips.iter().any(|c| &c.path == p))
                        .unwrap_or(false);
                    if !still_exists {
                        if let Some(first) = self.clips.first().cloned() {
                            self.select_clip(first);
                        } else {
                            self.selected_path = None;
                            self.filmstrip_textures.clear();
                            self.waveform.clear();
                            self.preview_texture = None;
                        }
                    }
                }
                UiResult::ClipsScanned(Err(err)) => {
                    self.is_scanning = false;
                    self.status_banner = Some((format!("Ошибка сканирования клипов: {err}"), true));
                }
                UiResult::ClipDetailsLoaded {
                    clip_path,
                    filmstrip,
                    waveform,
                    initial_preview,
                    generated_thumb,
                } => {
                    if let Some(thumb) = generated_thumb {
                        if let Some(c) = self.clips.iter_mut().find(|c| c.path == clip_path) {
                            c.thumb_path = Some(thumb);
                        }
                    }
                    if self.selected_path.as_ref() == Some(&clip_path) {
                        self.loading_timeline = false;
                        self.loading_preview = false;
                        self.waveform = waveform;
                        self.filmstrip_textures = filmstrip
                            .into_iter()
                            .enumerate()
                            .map(|(idx, img)| {
                                ctx.load_texture(
                                    format!("strip_{}_{idx}", clip_path.display()),
                                    img,
                                    TextureOptions::LINEAR,
                                )
                            })
                            .collect();
                        if let Some(img) = initial_preview {
                            self.preview_texture = Some(ctx.load_texture(
                                "rustclip_preview",
                                img,
                                TextureOptions::LINEAR,
                            ));
                        }
                    }
                }
                UiResult::PreviewFrameLoaded {
                    clip_path,
                    request_seq,
                    image,
                } => {
                    if self.selected_path.as_ref() == Some(&clip_path) {
                        if request_seq == self.preview_seq {
                            self.loading_preview = false;
                        }
                        if let Ok(img) = image {
                            self.preview_texture = Some(ctx.load_texture(
                                "rustclip_preview",
                                img,
                                TextureOptions::LINEAR,
                            ));
                        }
                    }
                }
                UiResult::TrimFinished(Ok(out_path)) => {
                    self.is_trimming = false;
                    let name = out_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("clip.mp4");
                    self.status_banner = Some((format!("Готово! Сохранено: {name}"), false));
                    self.selected_path = Some(out_path);
                    self.trigger_rescan();
                }
                UiResult::TrimFinished(Err(err)) => {
                    self.is_trimming = false;
                    self.status_banner = Some((format!("Ошибка обрезки: {err}"), true));
                }
                UiResult::ExportProgress(p) => {
                    self.export_progress = p.clamp(0.0, 1.0);
                }
                UiResult::ExportFinished {
                    result,
                    copied_to_clipboard,
                } => {
                    self.is_exporting = false;
                    self.export_progress = 1.0;
                    match result {
                        Ok(exported) => {
                            let name = exported
                                .output_path
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("export");
                            let mb = exported.size_bytes as f64 / (1024.0 * 1024.0);
                            let mut msg = format!("Экспорт завершён: {name} ({mb:.2} МБ)");
                            if exported.retried_for_size {
                                msg.push_str(" [автоподстройка битрейта]");
                            }
                            if let Some(copy_res) = copied_to_clipboard {
                                match copy_res {
                                    Ok(()) => msg.push_str(" • Скопировано в буфер (Ctrl+V)!"),
                                    Err(err) => msg.push_str(&format!(" • Буфер недоступен: {err}")),
                                }
                            }
                            self.status_banner = Some((msg, false));
                            if exported
                                .output_path
                                .extension()
                                .and_then(|e| e.to_str())
                                .map(|e| e.eq_ignore_ascii_case("mp4"))
                                .unwrap_or(false)
                            {
                                self.trigger_rescan();
                            }
                        }
                        Err(err) => {
                            self.status_banner = Some((format!("Ошибка экспорта: {err}"), true));
                        }
                    }
                }
                UiResult::HardwareProbed {
                    monitors,
                    mic_devices,
                    detected_encoder,
                } => {
                    self.monitors = monitors;
                    self.mic_devices = mic_devices;
                    if let Some(enc) = detected_encoder {
                        self.detected_encoder = enc;
                    }
                }
            }
        }
    }

    fn flush_debounced_scrub(&mut self) {
        if let Some((path, ts, when)) = self.pending_scrub.clone() {
            if when.elapsed() >= PREVIEW_DEBOUNCE {
                self.pending_scrub = None;
                self.dispatch_preview(path, ts);
            }
        }
    }
}

impl eframe::App for RustClipApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_worker(ctx);
        self.flush_debounced_scrub();

        if self.last_daemon_check.elapsed() >= Duration::from_secs(2) {
            self.daemon_status = check_daemon_status();
            self.last_daemon_check = Instant::now();
        }

        if self.pending_scrub.is_some() {
            ctx.request_repaint_after(Duration::from_millis(30));
        }

        egui::TopBottomPanel::top("top_bar")
            .frame(
                egui::Frame::none()
                    .fill(BG_PRIMARY)
                    .inner_margin(egui::Margin::symmetric(14.0, 10.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("RustClip")
                            .size(18.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.add_space(12.0);
                    ui.selectable_value(&mut self.tab, ActiveTab::Clips, "Клипы");
                    ui.selectable_value(&mut self.tab, ActiveTab::Settings, "Настройки");

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let (status_text, status_color) = if self.daemon_status.running {
                            (
                                format!("Демон активен (буфер до {} МБ)", self.config.ram_limit_mb),
                                ACCENT_GREEN,
                            )
                        } else {
                            (
                                format!(
                                    "Демон не запущен (лимит {} МБ)",
                                    self.config.ram_limit_mb
                                ),
                                TEXT_MUTED,
                            )
                        };
                        ui.label(RichText::new(status_text).color(status_color).size(12.5));
                        ui.label(RichText::new("●").color(status_color).size(12.0));
                    });
                });
            });

        if let Some(err) = &self.ffmpeg_error {
            egui::TopBottomPanel::top("ffmpeg_err").show(ctx, |ui| {
                ui.colored_label(ACCENT_RED, err);
            });
        }

        if let Some((msg, is_err)) = self.status_banner.clone() {
            egui::TopBottomPanel::bottom("status_banner").show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let color = if is_err { ACCENT_RED } else { ACCENT_GREEN };
                    ui.colored_label(color, msg);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Скрыть").clicked() {
                            self.status_banner = None;
                        }
                    });
                });
            });
        }

        match self.tab {
            ActiveTab::Clips => {
                self.capturing_hotkey = false;
                self.pending_hotkey = None;
                self.show_clips_tab(ctx);
            }
            ActiveTab::Settings => self.show_settings_tab(ctx),
        }

        self.show_delete_confirmation_modal(ctx);
    }
}

impl RustClipApp {
    fn show_clips_tab(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("clips_sidebar")
            .default_width(320.0)
            .min_width(260.0)
            .max_width(420.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.search_query)
                            .hint_text("Поиск по имени...")
                            .desired_width(ui.available_width() - 88.0),
                    );
                    if ui.button("Обновить").clicked() {
                        self.trigger_rescan();
                    }
                });

                if self.is_scanning {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(RichText::new("Сканирование папки...").color(TEXT_MUTED));
                    });
                }

                ui.separator();

                let query_lower = self.search_query.trim().to_lowercase();
                let filtered: Vec<ClipMetadata> = self
                    .clips
                    .iter()
                    .filter(|c| {
                        query_lower.is_empty() || c.file_name.to_lowercase().contains(&query_lower)
                    })
                    .cloned()
                    .collect();

                if filtered.is_empty() && !self.is_scanning {
                    ui.add_space(16.0);
                    let hotkey_display = format_hotkey_display(&self.config.hotkey);
                    ui.label(
                        RichText::new(format!(
                            "Клипы не найдены.\nНажмите {hotkey_display} во время игры или проверьте папку клипов."
                        ))
                        .color(TEXT_MUTED),
                    );
                    if ui.button("Открыть папку клипов").clicked() {
                        let _ = open_folder_in_file_manager(&self.config.clips_dir);
                    }
                    return;
                }

                egui::ScrollArea::vertical().show(ui, |ui| {
                    for clip in filtered {
                        self.show_clip_card(ui, &clip);
                        ui.add_space(4.0);
                    }
                });
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            let Some(clip) = self.selected_clip().cloned() else {
                ui.centered_and_justified(|ui| {
                    ui.label(
                        RichText::new("Выберите клип слева для предпросмотра и обрезки")
                            .size(16.0)
                            .color(TEXT_MUTED),
                    );
                });
                return;
            };

            egui::ScrollArea::vertical().show(ui, |ui| {
                egui::Frame::none()
                    .inner_margin(egui::Margin {
                        left: 0.0,
                        right: 18.0,
                        top: 0.0,
                        bottom: 8.0,
                    })
                    .show(ui, |ui| {
                        self.show_trimmer_panel(ctx, ui, &clip);
                    });
            });
        });
    }

    fn show_clip_card(&mut self, ui: &mut egui::Ui, clip: &ClipMetadata) {
        let is_selected = self.selected_path.as_ref() == Some(&clip.path);
        let fill = if is_selected {
            BG_CARD_SELECTED
        } else {
            BG_CARD
        };
        let stroke = if is_selected {
            egui::Stroke::new(1.5_f32, ACCENT)
        } else {
            egui::Stroke::new(1.0_f32, BORDER_SUBTLE)
        };

        egui::Frame::none()
            .fill(fill)
            .stroke(stroke)
            .rounding(Rounding::same(8.0))
            .inner_margin(8.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let thumb_size = Vec2::new(88.0, 50.0);
                    if let Some(thumb) = &clip.thumb_path {
                        let uri = format!("file://{}", thumb.display());
                        ui.add(
                            egui::Image::new(uri)
                                .fit_to_exact_size(thumb_size)
                                .rounding(Rounding::same(4.0)),
                        );
                    } else {
                        let (rect, _) = ui.allocate_exact_size(thumb_size, egui::Sense::hover());
                        ui.painter()
                            .rect_filled(rect, Rounding::same(4.0), BG_PRIMARY);
                    }

                    ui.vertical(|ui| {
                        let is_renaming = self.renaming_path.as_ref() == Some(&clip.path);
                        if is_renaming {
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.rename_input)
                                        .desired_width(140.0),
                                );
                                if ui.small_button("ОК").clicked() {
                                    self.apply_rename(clip);
                                }
                                if ui.small_button("Отм").clicked() {
                                    self.renaming_path = None;
                                }
                            });
                        } else {
                            let label_btn = ui.add(
                                egui::Button::new(
                                    RichText::new(&clip.file_name)
                                        .strong()
                                        .color(TEXT_PRIMARY),
                                )
                                .frame(false),
                            );
                            if label_btn.clicked() {
                                self.select_clip(clip.clone());
                            }
                        }

                        let size_mb = clip.size_bytes as f64 / (1024.0 * 1024.0);
                        let date_str = format_unix_timestamp(clip.modified_unix_secs);
                        ui.label(
                            RichText::new(format!(
                                "{}  •  {:.1} МБ  •  {}",
                                format_duration_mm_ss(clip.duration_secs),
                                size_mb,
                                date_str
                            ))
                            .size(11.5)
                            .color(TEXT_MUTED),
                        );

                        ui.horizontal(|ui| {
                            if ui.small_button("Выбрать").clicked() {
                                self.select_clip(clip.clone());
                            }
                            if ui.small_button("Переименовать").clicked() {
                                self.renaming_path = Some(clip.path.clone());
                                self.rename_input = clip
                                    .path
                                    .file_stem()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("")
                                    .to_string();
                            }
                            if ui
                                .small_button(RichText::new("Удалить").color(ACCENT_RED))
                                .clicked()
                            {
                                self.confirm_delete_path = Some(clip.path.clone());
                            }
                        });
                    });
                });
            });
    }

    fn show_trimmer_panel(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, clip: &ClipMetadata) {
        if !ctx.wants_keyboard_input() && ctx.input(|i| i.key_pressed(Key::Space)) {
            let _ = open_file_in_default_player(&clip.path);
        }

        ui.horizontal(|ui| {
            ui.label(RichText::new(&clip.file_name).size(17.0).strong());
            ui.label(
                RichText::new(format!(
                    "({}x{}, {} аудиодорожек)",
                    clip.width, clip.height, clip.audio_track_count
                ))
                .color(TEXT_MUTED),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Открыть в плеере (Пробел)").clicked() {
                    if let Err(err) = open_file_in_default_player(&clip.path) {
                        self.status_banner =
                            Some((format!("Не удалось открыть плеер: {err}"), true));
                    }
                }
            });
        });

        ui.add_space(6.0);

        let preview_h = 260.0;
        let preview_size = Vec2::new(ui.available_width(), preview_h);
        egui::Frame::none()
            .fill(BG_PRIMARY)
            .stroke(egui::Stroke::new(1.0_f32, BORDER_SUBTLE))
            .rounding(Rounding::same(8.0))
            .show(ui, |ui| {
                ui.allocate_ui_with_layout(
                    preview_size,
                    egui::Layout::centered_and_justified(egui::Direction::TopDown),
                    |ui| {
                        if let Some(tex) = &self.preview_texture {
                            ui.add(
                                egui::Image::new((tex.id(), tex.size_vec2()))
                                    .max_size(preview_size - Vec2::splat(12.0))
                                    .rounding(Rounding::same(6.0)),
                            );
                        } else if self.loading_preview || self.loading_timeline {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label("Загрузка кадра превью...");
                            });
                        } else {
                            ui.label(RichText::new("Нет кадра превью").color(TEXT_MUTED));
                        }
                    },
                );
            });

        ui.add_space(6.0);

        ui.horizontal(|ui| {
            if ui.button("◀ -1с").clicked() {
                self.playhead_secs = (self.playhead_secs - 1.0).max(0.0);
                self.request_preview_at(clip.path.clone(), self.playhead_secs, true);
            }
            if ui.button("+1с ▶").clicked() {
                self.playhead_secs = (self.playhead_secs + 1.0).min(clip.duration_secs);
                self.request_preview_at(clip.path.clone(), self.playhead_secs, true);
            }
            if ui.button("К началу (In)").clicked() {
                self.playhead_secs = self.in_secs;
                self.request_preview_at(clip.path.clone(), self.playhead_secs, true);
            }
            if ui.button("К концу (Out)").clicked() {
                self.playhead_secs = self.out_secs;
                self.request_preview_at(clip.path.clone(), self.playhead_secs, true);
            }
            if self.loading_timeline || self.loading_preview {
                ui.spinner();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new(format!(
                        "Позиция: {} / {}",
                        format_timecode(self.playhead_secs),
                        format_timecode(clip.duration_secs)
                    ))
                    .monospace()
                    .color(TEXT_MUTED),
                );
            });
        });

        let interaction = show_timeline(
            ui,
            clip.duration_secs,
            &mut self.in_secs,
            &mut self.out_secs,
            &mut self.playhead_secs,
            &self.filmstrip_textures,
            &self.waveform,
            &mut self.active_drag,
        );

        if let Some(ts) = interaction.scrub_timestamp {
            self.request_preview_at(clip.path.clone(), ts, false);
        }
        if interaction.drag_finished {
            self.request_preview_at(clip.path.clone(), self.playhead_secs, true);
        }

        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("In (Начало): {}", format_timecode(self.in_secs)))
                    .monospace()
                    .color(ACCENT_GREEN),
            );
            ui.add_space(16.0);
            ui.label(
                RichText::new(format!("Out (Конец): {}", format_timecode(self.out_secs)))
                    .monospace()
                    .color(ACCENT_AMBER),
            );
            ui.add_space(16.0);
            let selected_dur = (self.out_secs - self.in_secs).max(0.0);
            ui.label(
                RichText::new(format!("Фрагмент: {}", format_timecode(selected_dur)))
                    .monospace()
                    .strong(),
            );
        });

        ui.separator();

        // Audio track toggles & lossless quick trim
        ui.horizontal(|ui| {
            if clip.audio_track_count >= 1 {
                ui.checkbox(&mut self.keep_track_1, "Звук игры (дорожка 1)");
            }
            if clip.audio_track_count >= 2 {
                ui.checkbox(&mut self.keep_track_2, "Микрофон (дорожка 2)");
            }
            ui.checkbox(&mut self.replace_original, "Заменить оригинал (с .bak)");
        });

        ui.horizontal(|ui| {
            let trim_btn = ui.add_enabled(
                !self.is_trimming && !self.is_exporting && self.worker.is_some(),
                egui::Button::new("Обрезать без потери качества (мгновенно)"),
            );
            if trim_btn.clicked() {
                if let Some(worker) = &self.worker {
                    self.is_trimming = true;
                    worker.send(UiTask::TrimClip {
                        input: clip.path.clone(),
                        start_secs: self.in_secs,
                        end_secs: self.out_secs,
                        keep_track_1: self.keep_track_1,
                        keep_track_2: self.keep_track_2,
                        replace_original: self.replace_original,
                    });
                }
            }
            if ui.button("Копировать исходник в Ctrl+V").clicked() {
                match default_clipboard_backend().copy_file_to_clipboard(&clip.path) {
                    Ok(()) => {
                        self.status_banner = Some((
                            "Исходный клип скопирован — жми Ctrl+V в Discord / Telegram!".to_string(),
                            false,
                        ));
                    }
                    Err(err) => {
                        self.status_banner =
                            Some((format!("Ошибка копирования в буфер: {err}"), true));
                    }
                }
            }
            if self.is_trimming {
                ui.spinner();
                ui.label("Обрезка (-c copy)...");
            }
        });

        ui.add_space(8.0);

        // Export & Share card (Discord <= 9.5 MB, Telegram <= 24 MB, GIF, Ctrl+V)
        egui::Frame::none()
            .fill(BG_CARD)
            .stroke(egui::Stroke::new(1.0_f32, BORDER_SUBTLE))
            .rounding(Rounding::same(8.0))
            .inner_margin(10.0)
            .show(ui, |ui| {
                ui.label(RichText::new("Экспорт и отправка").size(15.0).strong());
                ui.add_space(4.0);

                ui.horizontal(|ui| {
                    for preset in [
                        ExportPreset::OriginalLossless,
                        ExportPreset::Discord10MB,
                        ExportPreset::Telegram25MB,
                        ExportPreset::Gif15Fps,
                    ] {
                        ui.selectable_value(&mut self.export_preset, preset, preset.label());
                    }
                });

                let frag_dur = (self.out_secs - self.in_secs).max(0.5);
                let has_audio = (clip.audio_track_count >= 1 && self.keep_track_1)
                    || (clip.audio_track_count >= 2 && self.keep_track_2);
                let plan = compute_export_plan(self.export_preset, frag_dur, has_audio);

                match self.export_preset {
                    ExportPreset::OriginalLossless => {
                        ui.label(
                            RichText::new("Режим: мгновенная обрезка (-c copy) без перекодирования.")
                                .color(TEXT_MUTED),
                        );
                    }
                    ExportPreset::Gif15Fps => {
                        ui.label(
                            RichText::new(format!(
                                "GIF 15 FPS (ширина до 720px, палитра) • ориентир: ~{:.1} МБ",
                                plan.estimated_size_mb
                            ))
                            .color(TEXT_MUTED),
                        );
                    }
                    ExportPreset::Discord10MB | ExportPreset::Telegram25MB => {
                        let scale_desc = plan
                            .scale_height
                            .map(|h| format!("авто-масштаб {h}p"))
                            .unwrap_or_else(|| "исходное разрешение".to_string());
                        let enc_name = if self.two_pass_cpu {
                            "2-pass CPU (libx264)"
                        } else {
                            self.detected_encoder.display_name()
                        };
                        ui.label(
                            RichText::new(format!(
                                "Расчёт: видео {} кбит/с + аудио {} кбит/с ({}) • ~{:.2} МБ • энкодер: {}",
                                plan.video_kbps,
                                plan.audio_kbps,
                                scale_desc,
                                plan.estimated_size_mb,
                                enc_name
                            ))
                            .color(TEXT_MUTED),
                        );
                        ui.checkbox(&mut self.two_pass_cpu, "Точный 2-проходный экспорт (CPU)");
                    }
                }

                ui.checkbox(
                    &mut self.copy_after_export,
                    "Сразу скопировать файл в буфер обмена (Ctrl+V)",
                );

                ui.horizontal(|ui| {
                    let export_btn = ui.add_enabled(
                        !self.is_exporting && !self.is_trimming && self.worker.is_some(),
                        egui::Button::new(
                            RichText::new("Экспортировать")
                                .strong()
                                .color(TEXT_PRIMARY),
                        )
                        .fill(ACCENT),
                    );
                    if export_btn.clicked() {
                        if let Some(worker) = &self.worker {
                            self.is_exporting = true;
                            self.export_progress = 0.0;
                            worker.send(UiTask::ExportClip {
                                input: clip.path.clone(),
                                options: ExportOptions {
                                    preset: self.export_preset,
                                    start_secs: self.in_secs,
                                    end_secs: self.out_secs,
                                    keep_track_1: self.keep_track_1,
                                    keep_track_2: self.keep_track_2,
                                    two_pass_cpu: self.two_pass_cpu,
                                    encoder: self.detected_encoder,
                                },
                                copy_to_clipboard: self.copy_after_export,
                            });
                        }
                    }

                    if self.is_exporting {
                        ui.add(
                            egui::ProgressBar::new(self.export_progress)
                                .desired_width(240.0)
                                .show_percentage(),
                        );
                    }
                });
            });
    }

    fn show_settings_tab(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.heading("Настройки RustClip");
                ui.add_space(8.0);

                egui::Grid::new("settings_grid")
                    .num_columns(2)
                    .spacing([18.0, 10.0])
                    .show(ui, |ui| {
                        ui.label("Длительность буфера (сек):");
                        ui.add(egui::Slider::new(&mut self.draft_config.buffer_seconds, 10..=180));
                        ui.end_row();

                        ui.label("Частота кадров (FPS):");
                        ui.horizontal(|ui| {
                            ui.selectable_value(&mut self.draft_config.fps, 30, "30 FPS");
                            ui.selectable_value(&mut self.draft_config.fps, 60, "60 FPS");
                            ui.selectable_value(&mut self.draft_config.fps, 120, "120 FPS");
                        });
                        ui.end_row();

                        ui.label("Битрейт записи (кбит/с):");
                        ui.add(egui::Slider::new(
                            &mut self.draft_config.video_bitrate_kbps,
                            2_000..=30_000,
                        ));
                        ui.end_row();

                        ui.label("Лимит ОЗУ буфера (МБ):");
                        ui.add(egui::Slider::new(&mut self.draft_config.ram_limit_mb, 64..=512));
                        ui.end_row();

                        ui.label("Энкодер видео:");
                        egui::ComboBox::from_id_salt("encoder_combo")
                            .selected_text(encoder_pref_label(self.draft_config.encoder_preference))
                            .show_ui(ui, |ui| {
                                for pref in [
                                    EncoderPreference::Auto,
                                    EncoderPreference::Nvenc,
                                    EncoderPreference::Amf,
                                    EncoderPreference::Qsv,
                                    EncoderPreference::Cpu,
                                ] {
                                    ui.selectable_value(
                                        &mut self.draft_config.encoder_preference,
                                        pref,
                                        encoder_pref_label(pref),
                                    );
                                }
                            });
                        ui.end_row();

                        ui.label("Монитор для захвата:");
                        if self.monitors.is_empty() {
                            ui.add(
                                egui::DragValue::new(&mut self.draft_config.monitor_index)
                                    .range(0..=8),
                            );
                        } else {
                            let selected_label = self
                                .monitors
                                .iter()
                                .find(|m| m.index == self.draft_config.monitor_index)
                                .map(|m| {
                                    format!(
                                        "[{}] {} ({}x{} @ {}Hz)",
                                        m.index, m.name, m.width, m.height, m.refresh_rate_hz
                                    )
                                })
                                .unwrap_or_else(|| {
                                    format!("Монитор #{}", self.draft_config.monitor_index)
                                });
                            egui::ComboBox::from_id_salt("monitor_combo")
                                .selected_text(selected_label)
                                .show_ui(ui, |ui| {
                                    for m in &self.monitors {
                                        ui.selectable_value(
                                            &mut self.draft_config.monitor_index,
                                            m.index,
                                            format!(
                                                "[{}] {} ({}x{} @ {}Hz){}",
                                                m.index,
                                                m.name,
                                                m.width,
                                                m.height,
                                                m.refresh_rate_hz,
                                                if m.is_primary { " (основной)" } else { "" }
                                            ),
                                        );
                                    }
                                });
                        }
                        ui.end_row();

                        ui.label("Глобальный хоткей:");
                        self.show_hotkey_binder_row(ctx, ui);
                        ui.end_row();

                        ui.label("Папка клипов:");
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.draft_clips_dir_str)
                                    .desired_width(340.0),
                            );
                            if ui.button("Открыть").clicked() {
                                let _ = open_folder_in_file_manager(&PathBuf::from(
                                    &self.draft_clips_dir_str,
                                ));
                            }
                        });
                        ui.end_row();

                        ui.label("Звук игры (WASAPI Loopback):");
                        ui.checkbox(
                            &mut self.draft_config.record_system_audio,
                            "Записывать системный звук",
                        );
                        ui.end_row();

                        ui.label("Микрофон (дорожка 2):");
                        ui.checkbox(&mut self.draft_config.record_mic, "Записывать микрофон");
                        ui.end_row();

                        ui.label("Устройство микрофона:");
                        let current_mic_label = self
                            .draft_config
                            .mic_device_name
                            .clone()
                            .unwrap_or_else(|| "По умолчанию (системный)".to_string());
                        egui::ComboBox::from_id_salt("mic_combo")
                            .selected_text(current_mic_label)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut self.draft_config.mic_device_name,
                                    None,
                                    "По умолчанию (системный)",
                                );
                                for dev in &self.mic_devices {
                                    let label = if dev.is_default {
                                        format!("{} (по умолчанию)", dev.name)
                                    } else {
                                        dev.name.clone()
                                    };
                                    ui.selectable_value(
                                        &mut self.draft_config.mic_device_name,
                                        Some(dev.name.clone()),
                                        label,
                                    );
                                }
                            });
                        ui.end_row();

                        ui.label("Звук сохранения:");
                        ui.checkbox(
                            &mut self.draft_config.play_sound_on_save,
                            "Воспроизводить мягкий сигнал при сохранении",
                        );
                        ui.end_row();

                        ui.label("Автозапуск с Windows:");
                        ui.checkbox(
                            &mut self.autostart_enabled,
                            "Запускать clipper-daemon при входе в систему",
                        );
                        ui.end_row();
                    });

                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("Сохранить и применить")
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            )
                            .fill(ACCENT),
                        )
                        .clicked()
                    {
                        self.save_and_apply_settings();
                    }

                    if ui.button("Сбросить изменения").clicked() {
                        self.draft_config = self.config.clone();
                        self.draft_clips_dir_str =
                            self.config.clips_dir.to_string_lossy().into_owned();
                        self.capturing_hotkey = false;
                        self.pending_hotkey = None;
                    }
                });
            });
        });
    }

    fn show_hotkey_binder_row(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        if self.capturing_hotkey {
            let mut cancel_requested = false;
            let mut captured_combo: Option<String> = None;
            let held_modifiers = ctx.input(|i| {
                for ev in &i.events {
                    if let egui::Event::Key {
                        key,
                        physical_key,
                        pressed: true,
                        repeat: false,
                        modifiers,
                    } = ev
                    {
                        if *key == Key::Escape {
                            cancel_requested = true;
                            break;
                        }
                        let target_key = physical_key.unwrap_or(*key);
                        if let Some(code) = egui_key_to_hotkey_code(target_key) {
                            let parsed = ParsedHotkey {
                                modifiers: HotkeyModifiers {
                                    ctrl: modifiers.ctrl,
                                    alt: modifiers.alt,
                                    shift: modifiers.shift,
                                    meta: false,
                                },
                                code,
                            };
                            captured_combo = Some(parsed.to_display_string());
                        }
                    }
                }
                i.modifiers
            });

            if cancel_requested {
                self.capturing_hotkey = false;
                self.pending_hotkey = None;
            } else if let Some(combo) = captured_combo {
                self.pending_hotkey = Some(combo);
            }

            ui.horizontal(|ui| {
                let (box_text, box_color) = if let Some(combo) = &self.pending_hotkey {
                    (combo.clone(), TEXT_PRIMARY)
                } else {
                    let preview = format_held_modifiers_preview(held_modifiers);
                    if preview.is_empty() {
                        ("Нажмите клавиши...".to_string(), ACCENT_AMBER)
                    } else {
                        (format!("{preview}+..."), ACCENT_AMBER)
                    }
                };

                egui::Frame::none()
                    .fill(BG_PRIMARY)
                    .stroke(egui::Stroke::new(1.5_f32, ACCENT))
                    .rounding(Rounding::same(6.0))
                    .inner_margin(egui::Margin::symmetric(12.0, 5.0))
                    .show(ui, |ui| {
                        ui.label(RichText::new(box_text).monospace().strong().color(box_color));
                    });

                let accept_btn = ui.add_enabled(
                    self.pending_hotkey.is_some(),
                    egui::Button::new(
                        RichText::new("Принять")
                            .strong()
                            .color(TEXT_PRIMARY),
                    )
                    .fill(ACCENT),
                );
                if accept_btn.clicked() {
                    if let Some(combo) = self.pending_hotkey.clone() {
                        self.apply_captured_hotkey(combo);
                    }
                }

                if ui.button("Отмена").clicked() {
                    self.capturing_hotkey = false;
                    self.pending_hotkey = None;
                }
            });
        } else {
            ui.horizontal(|ui| {
                let display_hk = format_hotkey_display(&self.draft_config.hotkey);
                let keycap_btn = ui.add(
                    egui::Button::new(
                        RichText::new(display_hk)
                            .monospace()
                            .strong()
                            .color(TEXT_PRIMARY),
                    )
                    .fill(BG_PRIMARY)
                    .stroke(egui::Stroke::new(1.0_f32, BORDER_SUBTLE))
                    .min_size(Vec2::new(120.0, 28.0)),
                );
                if keycap_btn.clicked() || ui.button("Изменить").clicked() {
                    self.capturing_hotkey = true;
                    self.pending_hotkey = None;
                }

                match ParsedHotkey::parse(&self.draft_config.hotkey) {
                    Ok(_) => {
                        ui.label(RichText::new("Активен").color(ACCENT_GREEN));
                    }
                    Err(err) => {
                        ui.label(RichText::new(err.to_string()).color(ACCENT_RED));
                    }
                }
            });
        }
    }

    fn apply_captured_hotkey(&mut self, combo: String) {
        if let Err(err) = ParsedHotkey::parse(&combo) {
            self.status_banner = Some((format!("Ошибка в хоткее: {err}"), true));
            return;
        }

        let mut updated_cfg = self.config.clone();
        updated_cfg.hotkey = combo.clone();
        if let Err(err) = updated_cfg.validate() {
            self.status_banner = Some((format!("Ошибка настроек: {err}"), true));
            return;
        }
        if let Err(err) = updated_cfg.save() {
            self.status_banner = Some((format!("Не удалось сохранить config.toml: {err}"), true));
            return;
        }

        let reload_res = signal_daemon_config_reload();
        self.config.hotkey = combo.clone();
        self.draft_config.hotkey = combo.clone();
        self.capturing_hotkey = false;
        self.pending_hotkey = None;

        let mut msg = format!("Хоткей обновлён: {combo}");
        match reload_res {
            Ok(()) => msg.push_str(" • Демон обновлён."),
            Err(_) => msg.push_str(" • Демон не запущен (применится при старте)."),
        }
        self.status_banner = Some((msg, false));
    }

    fn save_and_apply_settings(&mut self) {
        let mut new_cfg = self.draft_config.clone();
        new_cfg.clips_dir = PathBuf::from(self.draft_clips_dir_str.trim());

        if let Err(err) = ParsedHotkey::parse(&new_cfg.hotkey) {
            self.status_banner = Some((format!("Ошибка в хоткее: {err}"), true));
            return;
        }
        if let Err(err) = new_cfg.validate() {
            self.status_banner = Some((format!("Ошибка настроек: {err}"), true));
            return;
        }
        if let Err(err) = new_cfg.ensure_clips_dir() {
            self.status_banner = Some((format!("Не удалось создать папку клипов: {err}"), true));
            return;
        }
        if let Err(err) = new_cfg.save() {
            self.status_banner = Some((format!("Не удалось сохранить config.toml: {err}"), true));
            return;
        }

        let daemon_exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|dir| dir.join("clipper-daemon.exe")))
            .unwrap_or_else(|| PathBuf::from("clipper-daemon.exe"));
        let autostart_res = default_autostart_backend().set_enabled(
            AUTOSTART_APP_NAME,
            &daemon_exe,
            self.autostart_enabled,
        );

        let reload_res = signal_daemon_config_reload();
        let clips_dir_changed = new_cfg.clips_dir != self.config.clips_dir;

        if let Some(worker) = &self.worker {
            worker.send(UiTask::ProbeHardware {
                preference: new_cfg.encoder_preference,
            });
        }

        self.config = new_cfg.clone();
        self.draft_config = new_cfg;
        self.capturing_hotkey = false;
        self.pending_hotkey = None;

        if clips_dir_changed {
            self.trigger_rescan();
        }

        let mut msg = "Настройки сохранены в config.toml".to_string();
        match reload_res {
            Ok(()) => msg.push_str(" • Демон обновлён."),
            Err(_) => msg.push_str(" • Демон сейчас не запущен (применится при старте)."),
        }
        if let Err(err) = autostart_res {
            if self.autostart_enabled {
                msg.push_str(&format!(" • Автозапуск: {err}"));
            }
        }
        self.status_banner = Some((msg, false));
    }

    fn apply_rename(&mut self, clip: &ClipMetadata) {
        let new_stem = self.rename_input.trim();
        if new_stem.is_empty() {
            self.status_banner = Some(("Имя файла не может быть пустым".to_string(), true));
            return;
        }
        let Some(parent) = clip.path.parent() else {
            return;
        };
        let new_path = parent.join(format!("{new_stem}.mp4"));
        if new_path.exists() {
            self.status_banner = Some(("Файл с таким именем уже существует".to_string(), true));
            return;
        }

        if let Err(err) = std::fs::rename(&clip.path, &new_path) {
            self.status_banner = Some((format!("Не удалось переименовать: {err}"), true));
            return;
        }

        if let Some(old_thumb) = &clip.thumb_path {
            let new_thumb = clipper_core::clip_saver::thumbnail_path_for_clip(&new_path);
            let _ = std::fs::rename(old_thumb, new_thumb);
        }

        self.renaming_path = None;
        self.selected_path = Some(new_path);
        self.trigger_rescan();
    }

    fn show_delete_confirmation_modal(&mut self, ctx: &egui::Context) {
        let Some(target) = self.confirm_delete_path.clone() else {
            return;
        };

        let name = target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("clip.mp4")
            .to_string();

        egui::Window::new("Удалить клип?")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.label(format!("Удалить файл `{name}` безвозвратно?"));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui
                        .button(RichText::new("Удалить").color(ACCENT_RED))
                        .clicked()
                    {
                        match std::fs::remove_file(&target) {
                            Ok(()) => {
                                let thumb =
                                    clipper_core::clip_saver::thumbnail_path_for_clip(&target);
                                let _ = std::fs::remove_file(thumb);
                                if self.selected_path.as_ref() == Some(&target) {
                                    self.selected_path = None;
                                }
                                self.status_banner = Some((format!("Удалён: {name}"), false));
                                self.trigger_rescan();
                            }
                            Err(err) => {
                                self.status_banner =
                                    Some((format!("Ошибка удаления: {err}"), true));
                            }
                        }
                        self.confirm_delete_path = None;
                    }
                    if ui.button("Отмена").clicked() {
                        self.confirm_delete_path = None;
                    }
                });
            });
    }
}

fn encoder_pref_label(pref: EncoderPreference) -> &'static str {
    match pref {
        EncoderPreference::Auto => "Auto (лучший GPU)",
        EncoderPreference::Nvenc => "NVIDIA NVENC",
        EncoderPreference::Amf => "AMD AMF",
        EncoderPreference::Qsv => "Intel QSV",
        EncoderPreference::Cpu => "CPU (libx264)",
    }
}

fn format_duration_mm_ss(secs: f64) -> String {
    let total = secs.max(0.0).round() as u64;
    let mins = total / 60;
    let rem = total % 60;
    format!("{mins:02}:{rem:02}")
}

fn format_timecode(secs: f64) -> String {
    let clamped = secs.max(0.0);
    let mins = (clamped / 60.0).floor() as u64;
    let rem = clamped - (mins as f64 * 60.0);
    format!("{mins:02}:{rem:05.2}")
}

fn format_hotkey_display(raw: &str) -> String {
    match ParsedHotkey::parse(raw) {
        Ok(parsed) => parsed.to_display_string(),
        Err(_) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                "—".to_string()
            } else {
                trimmed.to_string()
            }
        }
    }
}

fn format_held_modifiers_preview(modifiers: egui::Modifiers) -> String {
    let mut parts = Vec::new();
    if modifiers.ctrl {
        parts.push("Ctrl");
    }
    if modifiers.alt {
        parts.push("Alt");
    }
    if modifiers.shift {
        parts.push("Shift");
    }
    parts.join("+")
}

fn egui_key_to_hotkey_code(key: Key) -> Option<HotkeyCode> {
    match key {
        Key::F1 => Some(HotkeyCode::F1),
        Key::F2 => Some(HotkeyCode::F2),
        Key::F3 => Some(HotkeyCode::F3),
        Key::F4 => Some(HotkeyCode::F4),
        Key::F5 => Some(HotkeyCode::F5),
        Key::F6 => Some(HotkeyCode::F6),
        Key::F7 => Some(HotkeyCode::F7),
        Key::F8 => Some(HotkeyCode::F8),
        Key::F9 => Some(HotkeyCode::F9),
        Key::F10 => Some(HotkeyCode::F10),
        Key::F11 => Some(HotkeyCode::F11),
        Key::F12 => Some(HotkeyCode::F12),
        Key::A => Some(HotkeyCode::Letter('A')),
        Key::B => Some(HotkeyCode::Letter('B')),
        Key::C => Some(HotkeyCode::Letter('C')),
        Key::D => Some(HotkeyCode::Letter('D')),
        Key::E => Some(HotkeyCode::Letter('E')),
        Key::F => Some(HotkeyCode::Letter('F')),
        Key::G => Some(HotkeyCode::Letter('G')),
        Key::H => Some(HotkeyCode::Letter('H')),
        Key::I => Some(HotkeyCode::Letter('I')),
        Key::J => Some(HotkeyCode::Letter('J')),
        Key::K => Some(HotkeyCode::Letter('K')),
        Key::L => Some(HotkeyCode::Letter('L')),
        Key::M => Some(HotkeyCode::Letter('M')),
        Key::N => Some(HotkeyCode::Letter('N')),
        Key::O => Some(HotkeyCode::Letter('O')),
        Key::P => Some(HotkeyCode::Letter('P')),
        Key::Q => Some(HotkeyCode::Letter('Q')),
        Key::R => Some(HotkeyCode::Letter('R')),
        Key::S => Some(HotkeyCode::Letter('S')),
        Key::T => Some(HotkeyCode::Letter('T')),
        Key::U => Some(HotkeyCode::Letter('U')),
        Key::V => Some(HotkeyCode::Letter('V')),
        Key::W => Some(HotkeyCode::Letter('W')),
        Key::X => Some(HotkeyCode::Letter('X')),
        Key::Y => Some(HotkeyCode::Letter('Y')),
        Key::Z => Some(HotkeyCode::Letter('Z')),
        Key::Num0 => Some(HotkeyCode::Digit(0)),
        Key::Num1 => Some(HotkeyCode::Digit(1)),
        Key::Num2 => Some(HotkeyCode::Digit(2)),
        Key::Num3 => Some(HotkeyCode::Digit(3)),
        Key::Num4 => Some(HotkeyCode::Digit(4)),
        Key::Num5 => Some(HotkeyCode::Digit(5)),
        Key::Num6 => Some(HotkeyCode::Digit(6)),
        Key::Num7 => Some(HotkeyCode::Digit(7)),
        Key::Num8 => Some(HotkeyCode::Digit(8)),
        Key::Num9 => Some(HotkeyCode::Digit(9)),
        Key::Insert => Some(HotkeyCode::Insert),
        Key::Home => Some(HotkeyCode::Home),
        Key::End => Some(HotkeyCode::End),
        Key::PageUp => Some(HotkeyCode::PageUp),
        Key::PageDown => Some(HotkeyCode::PageDown),
        _ => None,
    }
}

fn format_unix_timestamp(unix_secs: u64) -> String {
    let dt: Option<DateTime<Local>> = Local.timestamp_opt(unix_secs as i64, 0).single();
    dt.map(|d| d.format("%d.%m.%Y %H:%M").to_string())
        .unwrap_or_else(|| "—".to_string())
}
