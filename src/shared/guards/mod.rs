// SPDX-License-Identifier: GPL-3.0-only

//! Ratchets on how the shell's surfaces are styled. Each area has a table of
//! its files and how many hand-made style lines each may keep; the number only
//! goes down: the task that converts a file to the design system lowers it.

mod bar;
mod central;
mod corner;
mod menu;
mod popups;
mod switcher;
mod ui_io;

use std::path::Path;

/// The start of a colour made by hand, kept in pieces so that this file does
/// not match its own pattern.
const COLOUR_START: &str = concat!("Color::", "from_rgb");

/// Lines of `src` that fix a radius, a shadow blur or a colour by hand: a
/// radius or a blur radius followed by a digit, or a colour made with the
/// `from_rgb` family of `Color`.
pub fn style_literals(src: &str) -> usize {
    src.lines().filter(|line| has_literal(line)).count()
}

fn has_literal(line: &str) -> bool {
    const FIELD: &str = "radius: ";
    line.contains(COLOUR_START)
        || line
            .match_indices(FIELD)
            .any(|(at, _)| line[at + FIELD.len()..].starts_with(|c: char| c.is_ascii_digit()))
}

/// Reads each file (a path under `src/`, from the crate's manifest directory)
/// and names the ones that have more such lines than their number, or that
/// cannot be read.
pub fn over(table: &[(&str, usize)]) -> Vec<String> {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    table
        .iter()
        .filter_map(|(file, may)| match std::fs::read_to_string(src.join(file)) {
            Ok(text) => {
                let has = style_literals(&text);
                (has > *may).then(|| format!("{file}: {has} lines, may have {may}"))
            }
            Err(e) => Some(format!("{file}: cannot be read ({e})")),
        })
        .collect()
}

/// Every Rust file under `dir`, as a full path.
fn rust_files(dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path.to_string_lossy().into_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_literal_radius_shadow_or_colour_is_counted() {
        // Built in pieces so that this very file does not carry the patterns.
        let sample = concat!(
            "rad", "ius: 8.0.into(),\n",
            "blur_rad", "ius: 16.0,\n",
            "Color::", "from_rgba(0.0, 0.0, 0.0, 0.4)\n",
            "rad", "ius: R,",
        );
        assert_eq!(style_literals(sample), 3);
    }

    #[test]
    fn among_the_shared_files_only_the_tokens_have_numbers() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files = Vec::new();
        rust_files(&root.join("src/shared"), &mut files);
        let prefix = format!("{}/", root.join("src").display());
        let table: Vec<(String, usize)> = files
            .iter()
            .filter_map(|f| f.strip_prefix(&prefix))
            .filter(|f| *f != "shared/design/tokens.rs")
            .map(|f| (f.to_string(), 0))
            .collect();
        assert!(table.len() > 10, "found only {} shared files", table.len());
        let table: Vec<(&str, usize)> = table.iter().map(|(f, n)| (f.as_str(), *n)).collect();
        assert_eq!(over(&table), Vec::<String>::new());
    }

    #[test]
    fn the_menu_launches_only_through_the_one_launcher() {
        for src in [
            include_str!("../../start/menu/launch.rs"),
            include_str!("../../start/tools.rs"),
            include_str!("../../start/menu/application.rs"),
        ] {
            assert!(!src.contains("Command::new("));
        }
    }

    #[test]
    fn the_panels_never_end_the_process() {
        assert_eq!(
            include_str!("../../central/panels/mod.rs")
                .matches("process::exit(")
                .count(),
            0
        );
    }

    #[test]
    fn the_switcher_never_ends_the_process() {
        assert_eq!(
            include_str!("../../switcher/mod.rs")
                .matches("process::exit(")
                .count(),
            0
        );
    }

    #[test]
    fn the_old_paths_still_name_the_same_tokens() {
        use crate::shared::{design, tokens};
        assert_eq!(tokens::POPUP_RADIUS, design::tokens::POPUP_RADIUS);
        assert_eq!(design::tokens::POPUP_RADIUS, 12.0);
        assert_eq!(tokens::HAIRLINE_WIDTH, design::tokens::HAIRLINE_WIDTH);
        assert_eq!(
            crate::shared::preview_card::RADIUS,
            design::tokens::CARD_RADIUS
        );
    }
}
