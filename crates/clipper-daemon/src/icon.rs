/// Visual state reflected in the system tray icon.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayIconState {
    Recording,
    Paused,
}

#[cfg_attr(not(windows), allow(dead_code))]
pub const TRAY_ICON_SIZE: u32 = 32;

/// Generates a 32x32 RGBA tray icon purely in code (no external `.ico` asset required).
///
/// Renders a dark rounded square badge with a crisp status dot:
/// green (`#22C55E`) when recording, gray (`#9CA3AF`) when paused.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn build_tray_icon_rgba(state: TrayIconState) -> (Vec<u8>, u32, u32) {
    let size = TRAY_ICON_SIZE as usize;
    let mut rgba = vec![0u8; size * size * 4];

    let dot_color: [u8; 3] = match state {
        TrayIconState::Recording => [0x22, 0xC5, 0x5E],
        TrayIconState::Paused => [0x9C, 0xA3, 0xAF],
    };

    let center = (size as f32 - 1.0) / 2.0;
    let badge_half = 13.5f32;
    let badge_radius = 5.0f32;
    let dot_radius = 6.5f32;
    let ring_radius = 9.0f32;

    for y in 0..size {
        for x in 0..size {
            let fx = x as f32;
            let fy = y as f32;
            let dx = (fx - center).abs();
            let dy = (fy - center).abs();

            // Signed distance to a rounded square centered at (center, center).
            let qx = (dx - (badge_half - badge_radius)).max(0.0);
            let qy = (dy - (badge_half - badge_radius)).max(0.0);
            let rounded_dist = (qx * qx + qy * qy).sqrt()
                + (dx - (badge_half - badge_radius))
                    .max(dy - (badge_half - badge_radius))
                    .min(0.0)
                - badge_radius;

            let idx = (y * size + x) * 4;
            if rounded_dist > 0.5 {
                // Transparent outside badge
                continue;
            }

            let badge_alpha = (0.5 - rounded_dist).clamp(0.0, 1.0);
            let dist_center = ((fx - center).powi(2) + (fy - center).powi(2)).sqrt();

            let rgb = if dist_center <= dot_radius {
                dot_color
            } else if (dist_center - ring_radius).abs() <= 1.1 {
                [0x3F, 0x3F, 0x46]
            } else {
                [0x18, 0x18, 0x1B]
            };

            rgba[idx] = rgb[0];
            rgba[idx + 1] = rgb[1];
            rgba[idx + 2] = rgb[2];
            rgba[idx + 3] = (badge_alpha * 255.0).round() as u8;
        }
    }

    (rgba, TRAY_ICON_SIZE, TRAY_ICON_SIZE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_icon_builds_valid_32x32_rgba_for_both_states() {
        let (rec, w1, h1) = build_tray_icon_rgba(TrayIconState::Recording);
        let (paused, w2, h2) = build_tray_icon_rgba(TrayIconState::Paused);

        assert_eq!((w1, h1), (32, 32));
        assert_eq!((w2, h2), (32, 32));
        assert_eq!(rec.len(), 32 * 32 * 4);
        assert_eq!(paused.len(), 32 * 32 * 4);
        assert_ne!(rec, paused);

        // Center pixel (16, 16) must reflect green vs gray status dot.
        let center_idx = (16 * 32 + 16) * 4;
        assert_eq!(&rec[center_idx..center_idx + 4], &[0x22, 0xC5, 0x5E, 0xFF]);
        assert_eq!(
            &paused[center_idx..center_idx + 4],
            &[0x9C, 0xA3, 0xAF, 0xFF]
        );
    }
}
