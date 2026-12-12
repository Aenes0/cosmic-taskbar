// SPDX-License-Identifier: GPL-3.0-only

//! The Start menu.

use std::path::Path;

use super::{over, rust_files};

/// (file, how many hand-made style lines it may have). Only goes down: the
/// task that converts a file lowers its number. The Start menu is converted: every file is at 0.
const STYLE_LITERALS: &[(&str, usize)] = &[
    ("start/menu/drag_glue.rs", 0),
    ("start/menu/group_ui.rs", 0),
    ("start/menu/pages.rs", 0),
    ("start/menu/popup.rs", 0),
    ("start/menu/preview_card.rs", 0),
    ("start/menu/search.rs", 0),
    ("start/menu/start_button.rs", 0),
    ("start/menu/style.rs", 0),
    ("start/menu/tiles.rs", 0),
    ("start/menu/uninstall_ui.rs", 0),
];

#[test]
fn no_file_has_more_hand_made_style_than_it_had() {
    assert_eq!(over(STYLE_LITERALS), Vec::<String>::new());
}

/// Every `.rs` under `src/start/menu`, with its text.
fn menu_sources() -> Vec<(String, String)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/start/menu");
    let mut files = Vec::new();
    rust_files(&dir, &mut files);
    assert!(files.len() > 20, "found only {} menu files", files.len());
    files
        .into_iter()
        .map(|file| {
            let text = std::fs::read_to_string(&file).unwrap_or_else(|e| panic!("{file}: {e}"));
            (file, text)
        })
        .collect()
}

#[test]
fn the_menu_reads_windows_apps_and_pins_from_the_shell() {
    // Built in pieces so that this very file does not carry the patterns.
    let forbidden = [
        concat!("connect_to", "_env("),
        concat!("fde::Iter", "::new("),
        concat!("Config::new(\"com.system76.", "CosmicAppList\""),
    ];
    let mut found = Vec::new();
    for (file, text) in menu_sources() {
        for pattern in forbidden {
            if text.contains(pattern) {
                found.push(format!("{file}: {pattern}"));
            }
        }
    }
    assert_eq!(found, Vec::<String>::new());
}
