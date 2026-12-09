use std::path::Path;

use eframe::egui::{self, Color32, FontData, FontDefinitions, FontFamily, Rounding, Stroke, Visuals};

pub const BG_PRIMARY: Color32 = Color32::from_rgb(0x11, 0x12, 0x16);
pub const BG_SURFACE: Color32 = Color32::from_rgb(0x18, 0x1A, 0x20);
pub const BG_CARD: Color32 = Color32::from_rgb(0x1F, 0x22, 0x2A);
pub const BG_CARD_SELECTED: Color32 = Color32::from_rgb(0x27, 0x2B, 0x38);
pub const BORDER_SUBTLE: Color32 = Color32::from_rgb(0x2E, 0x32, 0x3D);
pub const ACCENT: Color32 = Color32::from_rgb(0x58, 0x65, 0xF2);
pub const ACCENT_GREEN: Color32 = Color32::from_rgb(0x22, 0xC5, 0x5E);
pub const ACCENT_AMBER: Color32 = Color32::from_rgb(0xF5, 0x9E, 0x0B);
pub const ACCENT_RED: Color32 = Color32::from_rgb(0xEF, 0x44, 0x44);
pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(0xF3, 0xF4, 0xF6);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(0x9C, 0xA3, 0xAF);

/// Applies a clean modern dark theme (Zed / Raycast / Discord inspired) to `egui`.
pub fn apply_dark_theme(ctx: &egui::Context) {
    let mut visuals = Visuals::dark();
    visuals.window_fill = BG_PRIMARY;
    visuals.panel_fill = BG_SURFACE;
    visuals.faint_bg_color = BG_CARD;
    visuals.extreme_bg_color = BG_PRIMARY;
    visuals.selection.bg_fill = ACCENT;
    visuals.selection.stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);

    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.noninteractive.rounding = Rounding::same(6.0);

    visuals.widgets.inactive.bg_fill = BG_CARD;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.inactive.rounding = Rounding::same(6.0);

    visuals.widgets.hovered.bg_fill = BG_CARD_SELECTED;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.hovered.rounding = Rounding::same(6.0);

    visuals.widgets.active.bg_fill = ACCENT;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.active.rounding = Rounding::same(6.0);

    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(8.0, 8.0);
    style.spacing.button_padding = egui::vec2(10.0, 6.0);
    style.spacing.window_margin = egui::Margin::same(12.0);
    ctx.set_style(style);
}

/// Loads a Cyrillic-capable OS font (Segoe UI / Arial on Windows; Ubuntu/Noto/DejaVu on Linux).
pub fn install_cyrillic_font(ctx: &egui::Context) {
    let candidates: &[&str] = if cfg!(windows) {
        &[
            r"C:\Windows\Fonts\segoeui.ttf",
            r"C:\Windows\Fonts\arial.ttf",
            r"C:\Windows\Fonts\tahoma.ttf",
        ]
    } else {
        &[
            "/usr/share/fonts/truetype/ubuntu/Ubuntu-R.ttf",
            "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
        ]
    };

    for path_str in candidates {
        let path = Path::new(path_str);
        if let Ok(bytes) = std::fs::read(path) {
            let mut fonts = FontDefinitions::default();
            fonts
                .font_data
                .insert("rustclip_cyrillic".to_owned(), FontData::from_owned(bytes));
            fonts
                .families
                .entry(FontFamily::Proportional)
                .or_default()
                .insert(0, "rustclip_cyrillic".to_owned());
            fonts
                .families
                .entry(FontFamily::Monospace)
                .or_default()
                .push("rustclip_cyrillic".to_owned());

            #[cfg(windows)]
            if let Ok(sym_bytes) = std::fs::read(r"C:\Windows\Fonts\seguisym.ttf") {
                fonts
                    .font_data
                    .insert("rustclip_symbols".to_owned(), FontData::from_owned(sym_bytes));
                fonts
                    .families
                    .entry(FontFamily::Proportional)
                    .or_default()
                    .insert(1, "rustclip_symbols".to_owned());
                fonts
                    .families
                    .entry(FontFamily::Monospace)
                    .or_default()
                    .push("rustclip_symbols".to_owned());
            }

            ctx.set_fonts(fonts);
            tracing::info!(font = %path.display(), "loaded Cyrillic UI font");
            return;
        }
    }

    tracing::warn!("no system Cyrillic TTF font found; falling back to default egui fonts");
}
