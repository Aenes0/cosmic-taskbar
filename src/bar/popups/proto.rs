// SPDX-License-Identifier: GPL-3.0-only

//! Types and pure layout helpers shared between the panel taskbar applet and the
//! popups of the shell. There is no socket here any more: the wire protocol lives
//! in `shell::proto`.

use cosmic::applet::cosmic_panel_config::PanelAnchor;
use serde::{Deserialize, Serialize};

/// Panel edge in serializable form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AnchorEdge {
    Bottom,
    Top,
    Left,
    Right,
}

impl From<PanelAnchor> for AnchorEdge {
    fn from(anchor: PanelAnchor) -> Self {
        match anchor {
            PanelAnchor::Bottom => Self::Bottom,
            PanelAnchor::Top => Self::Top,
            PanelAnchor::Left => Self::Left,
            PanelAnchor::Right => Self::Right,
        }
    }
}

impl AnchorEdge {
    pub fn is_horizontal(self) -> bool {
        matches!(self, Self::Bottom | Self::Top)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MenuAction {
    pub name: String,
    pub exec: String,
    pub icon: Option<String>,
}

/// Default width of the right-click menu in logical px.
pub const MENU_WIDTH: f32 = 264.0;
/// Maximum box size of one preview thumbnail card.
pub const PREVIEW_MAX_W: f32 = 300.0;
pub const PREVIEW_MAX_H: f32 = 150.0;
pub const PREVIEW_SPACING: f32 = 8.0;
pub const PREVIEW_PADDING: f32 = 8.0;

/// Estimated major-axis size of a preview popup for centering over `icon_center`.
pub fn estimate_preview_major(window_count: usize, horizontal: bool) -> f32 {
    let n = window_count.clamp(1, 6) as f32;
    let card = if horizontal { 240.0 } else { PREVIEW_MAX_H };
    n * card + (n - 1.0).max(0.0) * PREVIEW_SPACING + 2.0 * PREVIEW_PADDING
}

/// Clamps the leading margin (left for horizontal, top for vertical) so a
/// popup of `popup_size` centered on `icon_center` stays within `[pad, screen - popup - pad]`.
pub fn clamp_margin(icon_center: f32, popup_size: f32, screen_size: f32, pad: f32) -> i32 {
    let ideal = icon_center - popup_size / 2.0;
    if screen_size <= 0.0 {
        return ideal.max(pad).round() as i32;
    }
    let max_pos = (screen_size - popup_size - pad).max(pad);
    ideal.clamp(pad, max_pos).round() as i32
}

/// Computes the icon's center coordinate along the panel's major axis in screen coordinates.
pub fn icon_center_on_screen(
    icon_pos_in_bar: f32,
    icon_len: f32,
    bar_total_len: f32,
    prefix_len: f32,
    screen_len: f32,
) -> f32 {
    let group_len = prefix_len + bar_total_len;
    let group_start = ((screen_len - group_len) / 2.0).max(0.0);
    group_start + prefix_len + icon_pos_in_bar + icon_len / 2.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_margin_centers_and_stays_inside_screen() {
        assert_eq!(clamp_margin(960.0, 264.0, 1920.0, 8.0), 828);
        assert_eq!(clamp_margin(40.0, 264.0, 1920.0, 8.0), 8);
        assert_eq!(clamp_margin(1900.0, 264.0, 1920.0, 8.0), 1648);
    }

    #[test]
    fn icon_center_on_screen_accounts_for_center_group_and_prefix() {
        // Screen 1920, prefix 80 (Start + Workspaces), taskbar 400 -> group 480, start 720.
        // Taskbar starts at 800; icon at x=100, w=48 -> center at 924.
        let center = icon_center_on_screen(100.0, 48.0, 400.0, 80.0, 1920.0);
        assert!((center - 924.0).abs() < 0.01, "center={center}");
    }
}
