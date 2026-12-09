use clipper_core::config::AppConfig;

#[cfg(windows)]
mod windows_impl {
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    use anyhow::Context;
    use clipper_core::clip_saver::save_snapshot_to_mp4;
    use clipper_core::config::AppConfig;
    use clipper_core::encoder::{probe_best_encoder, VideoEncoder};
    use clipper_core::ffmpeg::FfmpegPaths;
    use clipper_core::hotkey::{HotkeyCode, ParsedHotkey};
    use clipper_core::platform::windows::WinConfigReloadEvent;
    use clipper_core::platform::{
        open_folder_in_file_manager, show_notification, ConfigReloadSignal,
    };
    use clipper_core::recorder::RecorderEngine;
    use global_hotkey::hotkey::{Code, HotKey, Modifiers};
    use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, TrayIcon, TrayIconBuilder};
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MsgWaitForMultipleObjects, PeekMessageW, TranslateMessage, MSG,
        PM_REMOVE, QS_ALLINPUT, WM_QUIT,
    };

    use crate::icon::{build_tray_icon_rgba, TrayIconState};
    use crate::sound::play_save_chime_async;

    const SAVE_COOLDOWN: Duration = Duration::from_millis(1500);
    const EVENT_WAIT_TIMEOUT_MS: u32 = 100;

    enum SaveWorkerMessage {
        Save {
            ts_bytes: Vec<u8>,
            clips_dir: PathBuf,
        },
        Shutdown,
    }

    pub fn run(mut config: AppConfig) -> anyhow::Result<()> {
        let paths = FfmpegPaths::discover().context("failed to locate ffmpeg/ffprobe")?;
        let mut encoder = probe_best_encoder(&paths, config.encoder_preference)
            .context("failed to probe working video encoder")?;

        let reload_event = WinConfigReloadEvent::create_or_open()
            .context("failed to create config reload named event")?;

        let hotkey_manager =
            GlobalHotKeyManager::new().context("failed to initialize GlobalHotKeyManager")?;
        let mut active_hotkey = register_hotkey_from_config(&hotkey_manager, &config.hotkey)?;

        let mut is_paused = false;
        let mut recorder = Some(
            RecorderEngine::start(config.clone(), paths.clone(), encoder)
                .context("failed to start RecorderEngine")?,
        );

        let (save_tx, save_rx) = mpsc::channel::<SaveWorkerMessage>();
        let paths_worker = paths.clone();
        let save_worker_handle = thread::Builder::new()
            .name("rustclip-save-worker".to_string())
            .spawn(move || run_save_worker(save_rx, paths_worker))
            .context("failed to spawn save worker thread")?;

        let save_item = MenuItem::new(format!("Сохранить клип ({})", config.hotkey), true, None);
        let pause_item = MenuItem::new("Пауза буфера", true, None);
        let gallery_item = MenuItem::new("Открыть галерею (RustClip UI)", true, None);
        let folder_item = MenuItem::new("Открыть папку с клипами", true, None);
        let reload_item = MenuItem::new("Перезагрузить конфиг", true, None);
        let exit_item = MenuItem::new("Выход", true, None);

        let menu = Menu::new();
        menu.append(&save_item)?;
        menu.append(&pause_item)?;
        menu.append(&gallery_item)?;
        menu.append(&folder_item)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&reload_item)?;
        menu.append(&exit_item)?;

        let tray_icon = build_tray_icon(TrayIconState::Recording, &menu, &config.hotkey)?;

        let hotkey_rx = GlobalHotKeyEvent::receiver();
        let menu_rx = MenuEvent::receiver();
        let mut last_save_trigger: Option<Instant> = None;

        tracing::info!(
            hotkey = %config.hotkey,
            encoder = encoder.ffmpeg_name(),
            clips_dir = %config.clips_dir.display(),
            "RustClip daemon running in system tray"
        );

        'event_loop: loop {
            // Drain Win32 messages first so RegisterHotKey and tray-icon shell events stay responsive.
            let mut msg: MSG = unsafe { std::mem::zeroed() };
            while unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
                if msg.message == WM_QUIT {
                    break 'event_loop;
                }
                unsafe {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }

            // Process hotkey presses (RegisterHotKey) with 1.5s debounce cooldown.
            while let Ok(ev) = hotkey_rx.try_recv() {
                if ev.id == active_hotkey.id() && ev.state == HotKeyState::Pressed {
                    trigger_clip_save(
                        &recorder,
                        &config,
                        &save_tx,
                        &mut last_save_trigger,
                        is_paused,
                    );
                }
            }

            // Process tray menu actions.
            while let Ok(ev) = menu_rx.try_recv() {
                if ev.id == save_item.id() {
                    trigger_clip_save(
                        &recorder,
                        &config,
                        &save_tx,
                        &mut last_save_trigger,
                        is_paused,
                    );
                } else if ev.id == pause_item.id() {
                    is_paused = !is_paused;
                    if is_paused {
                        if let Some(mut rec) = recorder.take() {
                            rec.stop();
                        }
                        pause_item.set_text("Возобновить буфер");
                        update_tray_state(&tray_icon, TrayIconState::Paused, &config.hotkey);
                        tracing::info!("ring buffer paused by user");
                    } else {
                        match RecorderEngine::start(config.clone(), paths.clone(), encoder) {
                            Ok(rec) => {
                                recorder = Some(rec);
                                pause_item.set_text("Пауза буфера");
                                update_tray_state(
                                    &tray_icon,
                                    TrayIconState::Recording,
                                    &config.hotkey,
                                );
                                tracing::info!("ring buffer resumed by user");
                            }
                            Err(err) => {
                                is_paused = true;
                                tracing::error!(error = %err, "failed to resume RecorderEngine");
                                show_notification("RustClip — ошибка", &err.to_string());
                            }
                        }
                    }
                } else if ev.id == gallery_item.id() {
                    launch_ui_gallery();
                } else if ev.id == folder_item.id() {
                    if let Err(err) = open_folder_in_file_manager(&config.clips_dir) {
                        tracing::error!(error = %err, "failed to open clips folder");
                        show_notification("RustClip", &format!("Не удалось открыть папку: {err}"));
                    }
                } else if ev.id == reload_item.id() {
                    reload_configuration(
                        &mut config,
                        &paths,
                        &mut encoder,
                        &mut recorder,
                        is_paused,
                        &hotkey_manager,
                        &mut active_hotkey,
                        &save_item,
                        &tray_icon,
                    );
                } else if ev.id == exit_item.id() {
                    tracing::info!("exit selected from tray menu");
                    break 'event_loop;
                }
            }

            // Check cross-process config reload event signaled by clipper-ui.
            if reload_event.poll_reload_requested() {
                tracing::info!("received Local\\RustClipReloadConfig signal");
                reload_configuration(
                    &mut config,
                    &paths,
                    &mut encoder,
                    &mut recorder,
                    is_paused,
                    &hotkey_manager,
                    &mut active_hotkey,
                    &save_item,
                    &tray_icon,
                );
            }

            // Sleep until a Win32 message arrives, reload event fires, or 100ms elapses (0% idle CPU).
            let handles = [reload_event.raw_handle()];
            let _wait = unsafe {
                MsgWaitForMultipleObjects(
                    1,
                    handles.as_ptr(),
                    0,
                    EVENT_WAIT_TIMEOUT_MS,
                    QS_ALLINPUT,
                )
            };
            if _wait == WAIT_OBJECT_0 {
                reload_configuration(
                    &mut config,
                    &paths,
                    &mut encoder,
                    &mut recorder,
                    is_paused,
                    &hotkey_manager,
                    &mut active_hotkey,
                    &save_item,
                    &tray_icon,
                );
            }
        }

        let _ = hotkey_manager.unregister(active_hotkey);
        if let Some(mut rec) = recorder.take() {
            rec.stop();
        }
        let _ = save_tx.send(SaveWorkerMessage::Shutdown);
        let _ = save_worker_handle.join();
        drop(tray_icon);
        Ok(())
    }

    fn trigger_clip_save(
        recorder: &Option<RecorderEngine>,
        config: &AppConfig,
        save_tx: &mpsc::Sender<SaveWorkerMessage>,
        last_trigger: &mut Option<Instant>,
        is_paused: bool,
    ) {
        if is_paused {
            show_notification("RustClip", "Запись на паузе — возобновите буфер в трее.");
            return;
        }

        let now = Instant::now();
        if let Some(prev) = last_trigger {
            if now.duration_since(*prev) < SAVE_COOLDOWN {
                tracing::debug!("ignoring duplicate save trigger within cooldown window");
                return;
            }
        }
        *last_trigger = Some(now);

        let Some(rec) = recorder.as_ref() else {
            return;
        };

        let snapshot = rec.snapshot();
        if snapshot.is_empty() {
            tracing::warn!("ring buffer snapshot is empty; skipping save");
            show_notification("RustClip", "Буфер ещё пуст — подождите пару секунд.");
            return;
        }

        if config.play_sound_on_save {
            play_save_chime_async();
        }

        if let Err(err) = save_tx.send(SaveWorkerMessage::Save {
            ts_bytes: snapshot,
            clips_dir: config.clips_dir.clone(),
        }) {
            tracing::error!(error = %err, "failed to dispatch snapshot to save worker");
        }
    }

    fn run_save_worker(rx: mpsc::Receiver<SaveWorkerMessage>, paths: FfmpegPaths) {
        while let Ok(msg) = rx.recv() {
            match msg {
                SaveWorkerMessage::Save {
                    ts_bytes,
                    clips_dir,
                } => match save_snapshot_to_mp4(ts_bytes, &paths, &clips_dir) {
                    Ok(saved) => {
                        let name = saved
                            .path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("clip.mp4");
                        let size_mb = saved.size_bytes as f64 / (1024.0 * 1024.0);
                        tracing::info!(
                            path = %saved.path.display(),
                            thumb = ?saved.thumb_path,
                            duration_secs = saved.duration_secs,
                            size_bytes = saved.size_bytes,
                            "clip saved from RAM ring buffer"
                        );
                        show_notification(
                            "Клип сохранён",
                            &format!("{name} ({:.1}с, {:.1} МБ)", saved.duration_secs, size_mb),
                        );
                    }
                    Err(err) => {
                        tracing::error!(error = %err, "failed to save clip from snapshot");
                        show_notification("RustClip — ошибка сохранения", &err.to_string());
                    }
                },
                SaveWorkerMessage::Shutdown => break,
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn reload_configuration(
        config: &mut AppConfig,
        paths: &FfmpegPaths,
        encoder: &mut VideoEncoder,
        recorder: &mut Option<RecorderEngine>,
        is_paused: bool,
        hotkey_manager: &GlobalHotKeyManager,
        active_hotkey: &mut HotKey,
        save_item: &MenuItem,
        tray_icon: &TrayIcon,
    ) {
        let new_cfg = match AppConfig::load_or_create_default() {
            Ok(cfg) => cfg,
            Err(err) => {
                tracing::error!(error = %err, "failed to reload config.toml");
                show_notification("RustClip — ошибка конфига", &err.to_string());
                return;
            }
        };
        if let Err(err) = new_cfg.ensure_clips_dir() {
            tracing::error!(error = %err, "failed to ensure new clips_dir");
        }

        if new_cfg.hotkey != config.hotkey {
            match register_hotkey_from_config(hotkey_manager, &new_cfg.hotkey) {
                Ok(new_hk) => {
                    let _ = hotkey_manager.unregister(*active_hotkey);
                    *active_hotkey = new_hk;
                    save_item.set_text(format!("Сохранить клип ({})", new_cfg.hotkey));
                    let state = if is_paused {
                        TrayIconState::Paused
                    } else {
                        TrayIconState::Recording
                    };
                    update_tray_state(tray_icon, state, &new_cfg.hotkey);
                }
                Err(err) => {
                    tracing::error!(hotkey = %new_cfg.hotkey, error = %err, "failed to re-register hotkey");
                    show_notification("RustClip — ошибка хоткея", &err.to_string());
                }
            }
        }

        let needs_recorder_restart = new_cfg.buffer_seconds != config.buffer_seconds
            || new_cfg.fps != config.fps
            || new_cfg.video_bitrate_kbps != config.video_bitrate_kbps
            || new_cfg.encoder_preference != config.encoder_preference
            || new_cfg.monitor_index != config.monitor_index
            || new_cfg.record_system_audio != config.record_system_audio
            || new_cfg.record_mic != config.record_mic
            || new_cfg.mic_device_name != config.mic_device_name
            || new_cfg.ram_limit_mb != config.ram_limit_mb;

        if needs_recorder_restart {
            if let Ok(new_enc) = probe_best_encoder(paths, new_cfg.encoder_preference) {
                *encoder = new_enc;
            }
            if !is_paused {
                if let Some(mut old_rec) = recorder.take() {
                    old_rec.stop();
                }
                match RecorderEngine::start(new_cfg.clone(), paths.clone(), *encoder) {
                    Ok(new_rec) => *recorder = Some(new_rec),
                    Err(err) => {
                        tracing::error!(error = %err, "failed to restart RecorderEngine after reload");
                        show_notification("RustClip — ошибка записи", &err.to_string());
                    }
                }
            }
        }

        *config = new_cfg;
        tracing::info!("configuration reloaded cleanly");
    }

    fn launch_ui_gallery() {
        let ui_path = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.join("clipper-ui.exe")));

        let Some(ui_exe) = ui_path else {
            tracing::warn!("could not resolve clipper-ui.exe path");
            show_notification("RustClip", "Не удалось определить путь к clipper-ui.exe");
            return;
        };

        if !ui_exe.is_file() {
            tracing::warn!(path = %ui_exe.display(), "clipper-ui.exe not found next to clipper-daemon.exe");
            show_notification(
                "RustClip",
                &format!("Галерея ещё не собрана: не найден {}", ui_exe.display()),
            );
            return;
        }

        if let Err(err) = std::process::Command::new(&ui_exe).spawn() {
            tracing::error!(path = %ui_exe.display(), error = %err, "failed to launch clipper-ui.exe");
            show_notification("RustClip", &format!("Не удалось запустить галерею: {err}"));
        }
    }

    fn build_tray_icon(
        state: TrayIconState,
        menu: &Menu,
        hotkey: &str,
    ) -> anyhow::Result<TrayIcon> {
        let (rgba, w, h) = build_tray_icon_rgba(state);
        let icon = Icon::from_rgba(rgba, w, h).context("failed to build tray RGBA icon")?;
        let tooltip = format_tooltip(state, hotkey);
        TrayIconBuilder::new()
            .with_menu(Box::new(menu.clone()))
            .with_tooltip(tooltip)
            .with_icon(icon)
            .build()
            .context("failed to build Windows tray icon")
    }

    fn update_tray_state(tray_icon: &TrayIcon, state: TrayIconState, hotkey: &str) {
        let (rgba, w, h) = build_tray_icon_rgba(state);
        if let Ok(icon) = Icon::from_rgba(rgba, w, h) {
            let _ = tray_icon.set_icon(Some(icon));
        }
        let _ = tray_icon.set_tooltip(Some(format_tooltip(state, hotkey)));
    }

    fn format_tooltip(state: TrayIconState, hotkey: &str) -> String {
        match state {
            TrayIconState::Recording => format!("RustClip — запись буфера ({hotkey})"),
            TrayIconState::Paused => "RustClip — буфер на паузе".to_string(),
        }
    }

    fn register_hotkey_from_config(
        manager: &GlobalHotKeyManager,
        hotkey_str: &str,
    ) -> anyhow::Result<HotKey> {
        let parsed = ParsedHotkey::parse(hotkey_str)?;
        let hk = to_global_hotkey(parsed);
        manager
            .register(hk)
            .with_context(|| format!("RegisterHotKey failed for `{hotkey_str}`"))?;
        Ok(hk)
    }

    fn to_global_hotkey(parsed: ParsedHotkey) -> HotKey {
        let mut mods = Modifiers::empty();
        if parsed.modifiers.ctrl {
            mods |= Modifiers::CONTROL;
        }
        if parsed.modifiers.alt {
            mods |= Modifiers::ALT;
        }
        if parsed.modifiers.shift {
            mods |= Modifiers::SHIFT;
        }
        if parsed.modifiers.meta {
            mods |= Modifiers::SUPER;
        }
        let mods_opt = if mods.is_empty() { None } else { Some(mods) };
        HotKey::new(mods_opt, to_global_code(parsed.code))
    }

    fn to_global_code(code: HotkeyCode) -> Code {
        match code {
            HotkeyCode::F1 => Code::F1,
            HotkeyCode::F2 => Code::F2,
            HotkeyCode::F3 => Code::F3,
            HotkeyCode::F4 => Code::F4,
            HotkeyCode::F5 => Code::F5,
            HotkeyCode::F6 => Code::F6,
            HotkeyCode::F7 => Code::F7,
            HotkeyCode::F8 => Code::F8,
            HotkeyCode::F9 => Code::F9,
            HotkeyCode::F10 => Code::F10,
            HotkeyCode::F11 => Code::F11,
            HotkeyCode::F12 => Code::F12,
            HotkeyCode::Insert => Code::Insert,
            HotkeyCode::Home => Code::Home,
            HotkeyCode::End => Code::End,
            HotkeyCode::PageUp => Code::PageUp,
            HotkeyCode::PageDown => Code::PageDown,
            HotkeyCode::Pause => Code::Pause,
            HotkeyCode::ScrollLock => Code::ScrollLock,
            HotkeyCode::PrintScreen => Code::PrintScreen,
            HotkeyCode::Digit(d) => match d {
                0 => Code::Digit0,
                1 => Code::Digit1,
                2 => Code::Digit2,
                3 => Code::Digit3,
                4 => Code::Digit4,
                5 => Code::Digit5,
                6 => Code::Digit6,
                7 => Code::Digit7,
                8 => Code::Digit8,
                _ => Code::Digit9,
            },
            HotkeyCode::Letter(c) => match c {
                'A' => Code::KeyA,
                'B' => Code::KeyB,
                'C' => Code::KeyC,
                'D' => Code::KeyD,
                'E' => Code::KeyE,
                'F' => Code::KeyF,
                'G' => Code::KeyG,
                'H' => Code::KeyH,
                'I' => Code::KeyI,
                'J' => Code::KeyJ,
                'K' => Code::KeyK,
                'L' => Code::KeyL,
                'M' => Code::KeyM,
                'N' => Code::KeyN,
                'O' => Code::KeyO,
                'P' => Code::KeyP,
                'Q' => Code::KeyQ,
                'R' => Code::KeyR,
                'S' => Code::KeyS,
                'T' => Code::KeyT,
                'U' => Code::KeyU,
                'V' => Code::KeyV,
                'W' => Code::KeyW,
                'X' => Code::KeyX,
                'Y' => Code::KeyY,
                _ => Code::KeyZ,
            },
        }
    }
}

/// Runs the background system-tray + global-hotkey daemon loop.
pub fn run_daemon(config: AppConfig) -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        windows_impl::run(config)
    }
    #[cfg(not(windows))]
    {
        tracing::info!(
            hotkey = %config.hotkey,
            clips_dir = %config.clips_dir.display(),
            "interactive tray + RegisterHotKey daemon targets Windows 10/11 in v1.0; use --self-test or --buffer-test on Linux"
        );
        Ok(())
    }
}
