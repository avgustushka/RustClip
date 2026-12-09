use eframe::egui::{self, Color32, Pos2, Rect, Rounding, Sense, Stroke, TextureHandle, Vec2};

use crate::theme::{ACCENT, ACCENT_AMBER, ACCENT_GREEN, BG_PRIMARY, BORDER_SUBTLE, TEXT_PRIMARY};

const MIN_TRIM_GAP_SECS: f64 = 0.25;
const TIMELINE_HEIGHT: f32 = 88.0;
const HANDLE_PADDING_X: f32 = 16.0;
const HANDLE_HIT_RADIUS: f32 = 18.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragTarget {
    In,
    Out,
    Playhead,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct TimelineInteraction {
    pub scrub_timestamp: Option<f64>,
    pub drag_finished: bool,
}

/// Interactive timeline rendering filmstrip frames, audio waveform bars, dimmed out-of-range regions,
/// and draggable `In`, `Out`, and playhead handles.
#[allow(clippy::too_many_arguments)]
pub fn show_timeline(
    ui: &mut egui::Ui,
    duration_secs: f64,
    in_secs: &mut f64,
    out_secs: &mut f64,
    playhead_secs: &mut f64,
    filmstrip: &[TextureHandle],
    waveform: &[f32],
    active_drag: &mut Option<DragTarget>,
) -> TimelineInteraction {
    let mut interaction = TimelineInteraction::default();
    let safe_dur = duration_secs.max(0.5);

    let desired_size = Vec2::new(ui.available_width().max(240.0), TIMELINE_HEIGHT);
    let (outer_rect, response) = ui.allocate_exact_size(desired_size, Sense::click_and_drag());
    let track_rect = Rect::from_min_max(
        Pos2::new(outer_rect.left() + HANDLE_PADDING_X, outer_rect.top()),
        Pos2::new(
            (outer_rect.right() - HANDLE_PADDING_X).max(outer_rect.left() + HANDLE_PADDING_X + 1.0),
            outer_rect.bottom(),
        ),
    );

    let painter = ui.painter_at(outer_rect);
    painter.rect_filled(track_rect, Rounding::same(6.0), BG_PRIMARY);

    // 1. Filmstrip background frames
    if !filmstrip.is_empty() {
        let count = filmstrip.len() as f32;
        let frame_w = track_rect.width() / count;
        for (idx, tex) in filmstrip.iter().enumerate() {
            let x0 = track_rect.left() + idx as f32 * frame_w;
            let frame_rect = Rect::from_min_max(
                Pos2::new(x0, track_rect.top() + 2.0),
                Pos2::new(x0 + frame_w, track_rect.bottom() - 2.0),
            );
            painter.image(
                tex.id(),
                frame_rect,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::from_rgba_unmultiplied(255, 255, 255, 195),
            );
        }
    }

    // 2. Audio waveform overlay
    if !waveform.is_empty() {
        let bar_w = (track_rect.width() / waveform.len() as f32).max(1.5);
        let center_y = track_rect.center().y;
        let max_half_h = (track_rect.height() * 0.36).max(6.0);
        for (idx, &amp) in waveform.iter().enumerate() {
            let norm = amp.clamp(0.02, 1.0);
            let x = track_rect.left() + idx as f32 * (track_rect.width() / waveform.len() as f32);
            let half_h = norm * max_half_h;
            let bar_rect = Rect::from_min_max(
                Pos2::new(x, center_y - half_h),
                Pos2::new((x + bar_w * 0.72).min(track_rect.right()), center_y + half_h),
            );
            painter.rect_filled(
                bar_rect,
                Rounding::same(1.0),
                Color32::from_rgba_unmultiplied(0x58, 0x65, 0xF2, 150),
            );
        }
    }

    let time_to_x = |t: f64| -> f32 {
        let frac = (t / safe_dur).clamp(0.0, 1.0) as f32;
        track_rect.left() + frac * track_rect.width()
    };
    let x_to_time = |x: f32| -> f64 {
        let frac = ((x - track_rect.left()) / track_rect.width().max(1.0)).clamp(0.0, 1.0);
        f64::from(frac) * safe_dur
    };

    // 3. Dimmed trimmed-out areas
    let in_x = time_to_x(*in_secs);
    let out_x = time_to_x(*out_secs);
    let dim_color = Color32::from_rgba_unmultiplied(10, 10, 14, 175);
    if in_x > track_rect.left() {
        painter.rect_filled(
            Rect::from_min_max(track_rect.min, Pos2::new(in_x, track_rect.bottom())),
            Rounding::ZERO,
            dim_color,
        );
    }
    if out_x < track_rect.right() {
        painter.rect_filled(
            Rect::from_min_max(Pos2::new(out_x, track_rect.top()), track_rect.max),
            Rounding::ZERO,
            dim_color,
        );
    }

    // Active range border
    painter.rect_stroke(
        Rect::from_min_max(Pos2::new(in_x, track_rect.top()), Pos2::new(out_x, track_rect.bottom())),
        Rounding::same(2.0),
        Stroke::new(2.0_f32, ACCENT),
    );
    painter.rect_stroke(track_rect, Rounding::same(6.0), Stroke::new(1.0_f32, BORDER_SUBTLE));

    // 4. Handle drag interaction
    if response.drag_started() {
        if let Some(pos) = response.interact_pointer_pos() {
            let d_in = (pos.x - in_x).abs();
            let d_out = (pos.x - out_x).abs();
            if d_in <= HANDLE_HIT_RADIUS && d_in <= d_out {
                *active_drag = Some(DragTarget::In);
            } else if d_out <= HANDLE_HIT_RADIUS {
                *active_drag = Some(DragTarget::Out);
            } else {
                *active_drag = Some(DragTarget::Playhead);
            }
        }
    }

    if response.hovered() {
        if let Some(pos) = response.hover_pos() {
            if (pos.x - in_x).abs() <= HANDLE_HIT_RADIUS || (pos.x - out_x).abs() <= HANDLE_HIT_RADIUS {
                ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
            }
        }
    }
    if matches!(*active_drag, Some(DragTarget::In | DragTarget::Out)) {
        ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
    }

    if response.dragged() || response.clicked() {
        if let Some(pos) = response.interact_pointer_pos() {
            let target_t = x_to_time(pos.x);
            let drag = active_drag.unwrap_or(DragTarget::Playhead);
            match drag {
                DragTarget::In => {
                    let clamped = target_t.min(*out_secs - MIN_TRIM_GAP_SECS).max(0.0);
                    *in_secs = clamped;
                    *playhead_secs = clamped;
                    interaction.scrub_timestamp = Some(clamped);
                }
                DragTarget::Out => {
                    let clamped = target_t.max(*in_secs + MIN_TRIM_GAP_SECS).min(safe_dur);
                    *out_secs = clamped;
                    *playhead_secs = clamped;
                    interaction.scrub_timestamp = Some(clamped);
                }
                DragTarget::Playhead => {
                    let clamped = target_t.clamp(0.0, safe_dur);
                    *playhead_secs = clamped;
                    interaction.scrub_timestamp = Some(clamped);
                }
            }
        }
    }

    if response.drag_stopped() {
        *active_drag = None;
        interaction.drag_finished = true;
    }

    // 5. Draw markers: Playhead, In (green), Out (amber)
    let play_x = time_to_x(*playhead_secs);
    painter.line_segment(
        [Pos2::new(play_x, track_rect.top()), Pos2::new(play_x, track_rect.bottom())],
        Stroke::new(1.5_f32, TEXT_PRIMARY),
    );

    draw_handle(&painter, in_x, track_rect, ACCENT_GREEN, "IN");
    draw_handle(&painter, out_x, track_rect, ACCENT_AMBER, "OUT");

    interaction
}

fn draw_handle(painter: &egui::Painter, x: f32, rect: Rect, color: Color32, label: &str) {
    painter.line_segment(
        [Pos2::new(x, rect.top()), Pos2::new(x, rect.bottom())],
        Stroke::new(3.0_f32, color),
    );
    let badge = Rect::from_center_size(Pos2::new(x, rect.top() + 10.0), Vec2::new(28.0, 16.0));
    painter.rect_filled(badge, Rounding::same(3.0), color);
    painter.text(
        badge.center(),
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::proportional(10.0),
        Color32::BLACK,
    );
}
