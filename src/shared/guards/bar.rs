// SPDX-License-Identifier: GPL-3.0-only

//! The taskbar.

use super::over;

/// (file, how many hand-made style lines it may have). Only goes down: the
/// task that converts a file lowers its number.
const STYLE_LITERALS: &[(&str, usize)] = &[
    ("bar/app.rs", 0),
    ("bar/view.rs", 0),
    ("bar/dnd.rs", 0),
    ("bar/overflow.rs", 0),
];

#[test]
fn no_file_has_more_hand_made_style_than_it_had() {
    assert_eq!(over(STYLE_LITERALS), Vec::<String>::new());
}

/// The applet draws what the shell sends and says what the user did; it never reads the disk,
/// opens a bus connection, reads a config or talks to the compositor itself.
#[test]
fn the_bar_applet_touches_no_disk_bus_or_compositor() {
    for src in [
        include_str!("../../bar/app.rs"),
        include_str!("../../bar/view.rs"),
        include_str!("../../bar/dnd.rs"),
        include_str!("../../bar/overflow.rs"),
    ] {
        for banned in [
            "std::fs::",
            "Config::new(",
            "Connection::session(",
            "connect_to_env(",
            "fde::Iter::new(",
        ] {
            assert!(!src.contains(banned), "{banned}");
        }
    }
}
