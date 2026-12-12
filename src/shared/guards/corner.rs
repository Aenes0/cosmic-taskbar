// SPDX-License-Identifier: GPL-3.0-only

//! The corner applet. It already takes its look from the tokens, so the table starts empty;
//! the guard is here for the task that converts it.

use super::over;

/// (file, how many hand-made style lines it may have). Only goes down: the
/// task that converts a file lowers its number.
const STYLE_LITERALS: &[(&str, usize)] = &[];

#[test]
fn no_file_has_more_hand_made_style_than_it_had() {
    assert_eq!(over(STYLE_LITERALS), Vec::<String>::new());
}

/// The corner asks the shell for windows and workspaces; it never opens a Wayland connection of
/// its own. The needles are kept in pieces so that this file does not match them.
#[test]
fn the_corner_opens_no_wayland_connection() {
    let needles = [
        concat!("privileged::", "connection("),
        concat!("connect_to_", "env("),
    ];
    for (file, src) in [
        ("show_desktop.rs", include_str!("../../central/show_desktop.rs")),
        ("workspaces.rs", include_str!("../../central/workspaces.rs")),
    ] {
        for needle in needles {
            assert!(!src.contains(needle), "{file} still has `{needle}`");
        }
    }
}
