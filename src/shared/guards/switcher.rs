// SPDX-License-Identifier: GPL-3.0-only

//! The window switcher.

use std::path::Path;

use super::over;

/// (file, how many hand-made style lines it may have). Only goes down: the
/// task that converts a file lowers its number.
const STYLE_LITERALS: &[(&str, usize)] = &[
    ("switcher/mod.rs", 0),
    ("switcher/view.rs", 0),
    ("switcher/icons.rs", 0),
    ("switcher/state.rs", 0),
    ("switcher/service.rs", 0),
];

#[test]
fn no_file_has_more_hand_made_style_than_it_had() {
    assert_eq!(over(STYLE_LITERALS), Vec::<String>::new());
}

/// What a Wayland connection of a process's own is made of, kept in pieces so that this file
/// does not match its own patterns.
const CONNECTION_MARKS: [&str; 4] = [
    concat!("connect_to", "_env("),
    concat!("from", "_socket("),
    concat!("registry_queue", "_init("),
    concat!("X_PRIVILEGED", "_WAYLAND_SOCKET"),
];

#[test]
fn the_switcher_has_no_wayland_connection_of_its_own() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/switcher");
    let mut found = Vec::new();
    for file in ["mod.rs", "view.rs", "icons.rs", "state.rs", "service.rs"] {
        let text = std::fs::read_to_string(dir.join(file))
            .unwrap_or_else(|e| panic!("switcher/{file} cannot be read ({e})"));
        for mark in CONNECTION_MARKS {
            if text.contains(mark) {
                found.push(format!("switcher/{file} has {mark}"));
            }
        }
    }
    assert_eq!(found, Vec::<String>::new());
    assert!(
        !dir.join("wayland.rs").exists(),
        "switcher/wayland.rs is the switcher's own connection and must not exist"
    );
}
