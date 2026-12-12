// SPDX-License-Identifier: GPL-3.0-only

//! The taskbar's popups (previews and context menus). They already take their look from the
//! tokens, so the table starts empty; the guard is here for the task that converts their host.

use super::over;

/// (file, how many hand-made style lines it may have). Only goes down: the
/// task that converts a file lowers its number.
const STYLE_LITERALS: &[(&str, usize)] = &[];

#[test]
fn no_file_has_more_hand_made_style_than_it_had() {
    assert_eq!(over(STYLE_LITERALS), Vec::<String>::new());
}

/// The popups used to open a Wayland connection of their own to list windows and capture them.
/// The shell's single window list does that now: no file of the popups may connect again.
#[test]
fn the_popups_have_no_wayland_connection_of_their_own() {
    use std::path::Path;

    let popups = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/bar/popups");
    // Kept in pieces so that this very file does not carry the pattern.
    let connect = concat!("connect_to", "_env(");
    for file in ["host.rs", "view.rs", "cmd.rs"] {
        // A file that is not there (yet) cannot connect.
        if let Ok(text) = std::fs::read_to_string(popups.join(file)) {
            assert!(!text.contains(connect), "popups/{file} opens a connection");
        }
    }
    let module = std::fs::read_to_string(popups.join("mod.rs")).expect("popups/mod.rs is readable");
    assert!(
        !module.lines().any(|line| line.trim() == "mod wayland;"),
        "popups/mod.rs still includes the wayland worker"
    );
    assert!(
        !popups.join("wayland.rs").exists(),
        "popups/wayland.rs is still there"
    );
}
