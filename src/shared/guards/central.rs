// SPDX-License-Identifier: GPL-3.0-only

//! The control centre.

use super::over;

/// (file, how many hand-made style lines it may have). Only goes down: the
/// task that converts a file lowers its number.
const STYLE_LITERALS: &[(&str, usize)] = &[
    ("central/app.rs", 0),
    ("central/calendar.rs", 0),
    ("central/pages.rs", 7),
    ("central/widgets.rs", 5),
    ("central/monitor/chart.rs", 1),
    ("central/monitor/dots.rs", 1),
    ("central/monitor/panels.rs", 0),
    // Frozen on purpose: the weather colours are the climate illustration,
    // not the style of a surface.
    ("central/monitor/weather/scene.rs", 1),
    ("central/monitor/weather/view.rs", 8),
    ("central/notifications/config.rs", 3),
    ("central/notifications/toast.rs", 4),
];

#[test]
fn no_file_has_more_hand_made_style_than_it_had() {
    assert_eq!(over(STYLE_LITERALS), Vec::<String>::new());
}

/// A colour as its four channels, to compare without writing it by hand.
fn rgba(c: cosmic::iced::Color) -> (f32, f32, f32, f32) {
    (c.r, c.g, c.b, c.a)
}

/// A shadow as colour, offset and blur.
fn shadow(s: cosmic::iced::Shadow) -> ((f32, f32, f32, f32), (f32, f32), f32) {
    (rgba(s.color), (s.offset.x, s.offset.y), s.blur_radius)
}

#[test]
fn the_central_tokens_keep_the_values_the_literals_had() {
    use crate::shared::design::tokens::*;

    // Radii the central used to write by hand.
    assert_eq!(RADIUS_CHIP, 11.0);
    assert_eq!(RADIUS_INDICATOR, 2.0);
    assert_eq!(RADIUS_PILL_BUTTON, 20.0);
    assert_eq!(RADIUS_TILE, 16.0);
    assert_eq!(RADIUS_ROW, 4.0);
    assert_eq!(CARD_RADIUS, 10.0);
    assert_eq!(RADIUS_ITEM, 8.0);
    assert_eq!(RADIUS_PIP, 4.5);
    assert_eq!(RADIUS_TOAST, 21.0);

    // Power profiles.
    assert_eq!(rgba(PROFILE_SAVER), (0.30, 0.82, 0.50, 1.0));
    assert_eq!(rgba(PROFILE_PERFORMANCE), (0.95, 0.35, 0.35, 1.0));
    assert_eq!(rgba(PROFILE_BALANCED), (0.96, 0.78, 0.25, 1.0));

    // Ink.
    assert_eq!(rgba(INK_LIGHT), (0.97, 0.97, 0.97, 1.0));
    assert_eq!(rgba(INK_DARK), (0.08, 0.08, 0.08, 1.0));

    // Monitor dots.
    assert_eq!(rgba(DOT_UNLIT_DARK), (1.0, 1.0, 1.0, 0.22));
    assert_eq!(rgba(DOT_UNLIT_LIGHT), (0.0, 0.0, 0.0, 0.18));

    // Toast tones and pip.
    assert_eq!(rgba(TONE_WARNING), (0.98, 0.72, 0.22, 1.0));
    assert_eq!(rgba(TONE_CRITICAL), (0.95, 0.32, 0.34, 1.0));
    assert_eq!(rgba(PIP_UNLIT), (1.0, 1.0, 1.0, 0.18));

    // Shadows.
    assert_eq!(shadow(flyout_shadow()), ((0.0, 0.0, 0.0, 0.35), (0.0, 6.0), 24.0));
    assert_eq!(shadow(toast_shadow()), ((0.0, 0.0, 0.0, 0.45), (0.0, 8.0), 16.0));
}
