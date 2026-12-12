// SPDX-License-Identifier: GPL-3.0-only

//! The shell's design tokens: the one place where a radius, a shadow, a
//! colour made by hand or a spring is written as a number. Every surface of
//! the shell takes its look from here, so one change lands everywhere.
//!
//! The values are the ones the surfaces had before this module existed: no
//! pixel changed when they were gathered. A token is named by its role, and
//! two roles that happen to share a value keep two names, so changing one
//! does not move the other.

// Many tokens have no caller yet: the Tasks that convert the surfaces to the
// design system (bar, menu, switcher, central) start using them one by one.
#![allow(dead_code)]

use std::time::Duration;

use cosmic::iced::{Color, Shadow, Vector};

// ---- Radii -------------------------------------------------------------

/// A thin indicator: the running-app bar, the accent line, a slider track.
pub const RADIUS_INDICATOR: f32 = 2.0;
/// A progress track and the bars of a gauge.
pub const RADIUS_TRACK: f32 = 3.0;
/// A hovered or selected row, a small chip, a bar of a chart.
pub const RADIUS_ROW: f32 = 4.0;
/// The little pip of a toast.
pub const RADIUS_PIP: f32 = 4.5;
/// A small button.
pub const RADIUS_BUTTON: f32 = 6.0;
/// A menu item, a caption, a field inside a floating surface.
pub const RADIUS_ITEM: f32 = 8.0;
/// A preview card's picture and its frame.
pub const CARD_RADIUS: f32 = 10.0;
/// A round chip: a calendar day, a legend tag.
pub const RADIUS_CHIP: f32 = 11.0;
/// Standard corner radius for floating menus and popups.
pub const POPUP_RADIUS: f32 = 12.0;
/// A page indicator and a notification's default corner.
pub const RADIUS_TILE: f32 = 16.0;
/// The Start menu's search field.
pub const RADIUS_FIELD: f32 = 18.0;
/// A pill button of the control centre.
pub const RADIUS_PILL_BUTTON: f32 = 20.0;
/// A toast card.
pub const RADIUS_TOAST: f32 = 21.0;
/// Any radius large enough to make a capsule or a circle.
pub const RADIUS_PILL: f32 = 999.0;

/// Standard border width for crisp hairline edges on floating cards.
pub const HAIRLINE_WIDTH: f32 = 1.0;

// ---- Timing ------------------------------------------------------------

/// Short compositor focus-settling window after opening a layer surface.
/// Long enough to ignore the initial focus handoff from the panel, short enough
/// that quick intentional clicks outside always register immediately.
pub const FOCUS_SETTLING: Duration = Duration::from_millis(150);

/// Spring (stiffness, damping) of a preview card's lift under the pointer.
pub const SPRING_SNAPPY: (f32, f32) = (680.0, 52.0);
/// Spring of a surface fading in (a preview, a context menu).
pub const SPRING_FADE_IN: (f32, f32) = (720.0, 54.0);
/// Spring of a surface fading out: faster than it came in.
pub const SPRING_FADE_OUT: (f32, f32) = (1200.0, 70.0);
/// Spring of the Start menu opening.
pub const SPRING_OPEN: (f32, f32) = (920.0, 60.0);
/// Spring of the Start menu closing.
pub const SPRING_CLOSE: (f32, f32) = (1400.0, 75.0);

// ---- Shadows -----------------------------------------------------------

/// Soft elevation shadow for floating menus and panels.
pub fn popup_shadow() -> Shadow {
    Shadow {
        color: Color::from_rgba(0.0, 0.0, 0.0, 0.36),
        offset: Vector::new(0.0, 6.0),
        blur_radius: 16.0,
    }
}

/// Slightly tighter shadow for compact context menus (Win+X, taskbar menus).
pub fn menu_shadow() -> Shadow {
    Shadow {
        color: Color::from_rgba(0.0, 0.0, 0.0, 0.34),
        offset: Vector::new(0.0, 4.0),
        blur_radius: 14.0,
    }
}

/// The card of a window preview in the Start menu.
pub fn card_shadow() -> Shadow {
    Shadow {
        color: Color::from_rgba(0.0, 0.0, 0.0, 0.4),
        offset: Vector::new(0.0, 4.0),
        blur_radius: 16.0,
    }
}

/// The big panel of the window switcher.
pub fn panel_shadow() -> Shadow {
    Shadow {
        color: Color::from_rgba(0.0, 0.0, 0.0, 0.45),
        offset: Vector::new(0.0, 12.0),
        blur_radius: 32.0,
    }
}

/// The flyouts of the control centre.
pub fn flyout_shadow() -> Shadow {
    Shadow {
        color: Color::from_rgba(0.0, 0.0, 0.0, 0.35),
        offset: Vector::new(0.0, 6.0),
        blur_radius: 24.0,
    }
}

/// A notification toast.
pub fn toast_shadow() -> Shadow {
    Shadow {
        color: Color::from_rgba(0.0, 0.0, 0.0, 0.45),
        offset: Vector::new(0.0, 8.0),
        blur_radius: 16.0,
    }
}

// ---- Colours -----------------------------------------------------------

/// Dims what is behind a switcher.
pub const SCRIM_LIGHT: Color = Color::from_rgba(0.0, 0.0, 0.0, 0.24);
/// Dims the Start menu behind an open folder.
pub const SCRIM_HEAVY: Color = Color::from_rgba(0.0, 0.0, 0.0, 0.45);

/// A destructive action at rest, hovered and pressed.
pub const DANGER: Color = Color::from_rgb(0.80, 0.18, 0.18);
pub const DANGER_HOVER: Color = Color::from_rgb(0.70, 0.14, 0.14);
pub const DANGER_PRESSED: Color = Color::from_rgb(0.60, 0.11, 0.11);
/// The discreet gray of a drop target that is not hot.
pub const NEUTRAL_WASH: Color = Color::from_rgba(0.5, 0.5, 0.5, 0.18);

/// A toast's warning and critical tones.
pub const TONE_WARNING: Color = Color::from_rgb(0.98, 0.72, 0.22);
pub const TONE_CRITICAL: Color = Color::from_rgb(0.95, 0.32, 0.34);
/// A toast's pip that is not lit.
pub const PIP_UNLIT: Color = Color::from_rgba(1.0, 1.0, 1.0, 0.18);

/// The power profiles' colours.
pub const PROFILE_SAVER: Color = Color::from_rgb(0.30, 0.82, 0.50);
pub const PROFILE_PERFORMANCE: Color = Color::from_rgb(0.95, 0.35, 0.35);
pub const PROFILE_BALANCED: Color = Color::from_rgb(0.96, 0.78, 0.25);

/// The ink that reads on a light and on a dark surface.
pub const INK_DARK: Color = Color::from_rgb(0.08, 0.08, 0.08);
pub const INK_LIGHT: Color = Color::from_rgb(0.97, 0.97, 0.97);

/// A dot of the monitor's grid that is not lit, on a dark and a light theme.
pub const DOT_UNLIT_DARK: Color = Color::from_rgba(1.0, 1.0, 1.0, 0.22);
pub const DOT_UNLIT_LIGHT: Color = Color::from_rgba(0.0, 0.0, 0.0, 0.18);

/// The weather card's chance of rain: a light blue that still reads on the sky.
pub const RAIN_BLUE: Color = Color::from_rgb(0.80, 0.91, 1.0);
/// The cold and warm ends of the weather card's temperature bar.
pub const TEMP_COLD: Color = Color::from_rgb8(0x7C, 0xC4, 0xFF);
pub const TEMP_WARM: Color = Color::from_rgb8(0xFF, 0xB3, 0x47);

/// Windows 11's own colours for the Start menu, one set per theme. The menu
/// takes only its accent from the theme; everything else is written here.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MenuInk {
    /// The menu's background.
    pub bg: Color,
    /// A popup over the menu (a context menu, an open folder).
    pub popup: Color,
    /// A hairline edge.
    pub border: Color,
    /// A row under the pointer.
    pub hover: Color,
    /// A selected row.
    pub selected: Color,
    /// A card, and a row being pressed.
    pub card: Color,
    /// An open folder's wash.
    pub folder: Color,
    /// Primary text and icons.
    pub text: Color,
    /// Secondary text.
    pub dim: Color,
    /// The footer strip.
    pub footer: Color,
    /// The search field.
    pub field: Color,
}

/// The Start menu's colours on a dark theme.
pub const MENU_DARK: MenuInk = MenuInk {
    bg: Color::from_rgba8(36, 36, 36, 1.0),
    popup: Color::from_rgba8(44, 44, 44, 1.0),
    border: Color::from_rgba8(255, 255, 255, 0.08),
    hover: Color::from_rgba8(255, 255, 255, 0.06),
    selected: Color::from_rgba8(255, 255, 255, 0.09),
    card: Color::from_rgba8(43, 43, 43, 1.0),
    folder: Color::from_rgba8(255, 255, 255, 0.05),
    text: Color::from_rgba8(255, 255, 255, 1.0),
    dim: Color::from_rgba8(255, 255, 255, 0.6),
    footer: Color::from_rgba8(28, 28, 28, 1.0),
    field: Color::from_rgba8(28, 28, 28, 1.0),
};

/// The Start menu's colours on a light theme.
pub const MENU_LIGHT: MenuInk = MenuInk {
    bg: Color::from_rgba8(243, 243, 243, 1.0),
    popup: Color::from_rgba8(249, 249, 249, 1.0),
    border: Color::from_rgba8(0, 0, 0, 0.09),
    hover: Color::from_rgba8(0, 0, 0, 0.04),
    selected: Color::from_rgba8(0, 0, 0, 0.06),
    card: Color::from_rgba8(250, 250, 250, 1.0),
    folder: Color::from_rgba8(255, 255, 255, 0.75),
    text: Color::from_rgba8(26, 26, 26, 1.0),
    dim: Color::from_rgba8(0, 0, 0, 0.6),
    footer: Color::from_rgba8(236, 236, 236, 1.0),
    field: Color::from_rgba8(255, 255, 255, 1.0),
};

/// Scales a base animation duration by the user's `motion_scale()`.
/// Returns `Duration::ZERO` when reduce-motion is active.
pub fn scaled_duration(base_ms: u64) -> Duration {
    let scale = crate::shared::anim::motion_scale();
    if scale <= 0.0 {
        Duration::ZERO
    } else {
        Duration::from_secs_f32((base_ms as f32 / 1000.0) * scale)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_settling_is_snappy() {
        assert!(FOCUS_SETTLING <= Duration::from_millis(200));
        assert!(FOCUS_SETTLING >= Duration::from_millis(80));
    }

    /// The numbers the menu's palette was written with before it became tokens.
    #[test]
    fn the_menu_palette_keeps_its_values() {
        let c = Color::from_rgba8;
        let dark = MENU_DARK;
        assert_eq!(dark.bg, c(36, 36, 36, 1.0));
        assert_eq!(dark.popup, c(44, 44, 44, 1.0));
        assert_eq!(dark.border, c(255, 255, 255, 0.08));
        assert_eq!(dark.hover, c(255, 255, 255, 0.06));
        assert_eq!(dark.selected, c(255, 255, 255, 0.09));
        assert_eq!(dark.card, c(43, 43, 43, 1.0));
        assert_eq!(dark.folder, c(255, 255, 255, 0.05));
        assert_eq!(dark.text, c(255, 255, 255, 1.0));
        assert_eq!(dark.dim, c(255, 255, 255, 0.6));
        assert_eq!(dark.footer, c(28, 28, 28, 1.0));
        assert_eq!(dark.field, c(28, 28, 28, 1.0));
        let light = MENU_LIGHT;
        assert_eq!(light.bg, c(243, 243, 243, 1.0));
        assert_eq!(light.popup, c(249, 249, 249, 1.0));
        assert_eq!(light.border, c(0, 0, 0, 0.09));
        assert_eq!(light.hover, c(0, 0, 0, 0.04));
        assert_eq!(light.selected, c(0, 0, 0, 0.06));
        assert_eq!(light.card, c(250, 250, 250, 1.0));
        assert_eq!(light.folder, c(255, 255, 255, 0.75));
        assert_eq!(light.text, c(26, 26, 26, 1.0));
        assert_eq!(light.dim, c(0, 0, 0, 0.6));
        assert_eq!(light.footer, c(236, 236, 236, 1.0));
        assert_eq!(light.field, c(255, 255, 255, 1.0));
    }

    #[test]
    fn shadows_have_positive_blur() {
        assert!(popup_shadow().blur_radius > 0.0);
        assert!(menu_shadow().blur_radius > 0.0);
    }
}
