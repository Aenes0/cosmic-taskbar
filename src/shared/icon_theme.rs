// SPDX-License-Identifier: GPL-3.0-only

//! The icon theme the user chose in COSMIC's appearance settings.
//!
//! libcosmic of the 1.10 epoch set it at startup from `com.system76.CosmicTk`'s `icon_theme` key.
//! The 1.12 epoch reads the icon theme from the colour theme instead, where it is empty on this
//! machine, so every part of the bar fell back to the "Cosmic" icons. This puts the old rule back:
//! the CosmicTk choice, when there is one, is the theme every surface of the program uses.

use cosmic::cosmic_config::{Config, ConfigGet};

const TK_ID: &str = "com.system76.CosmicTk";
const TK_VERSION: u64 = 1;
const KEY: &str = "icon_theme";

/// The theme to use, from what the CosmicTk key holds: a name, or nothing when it is unset or blank.
pub fn pick(saved: Option<String>) -> Option<String> {
    saved.map(|name| name.trim().to_owned()).filter(|name| !name.is_empty())
}

/// Reads the user's icon theme and makes it the program's default. Call once, before any app starts.
pub fn apply_user_choice() {
    let saved = match Config::new(TK_ID, TK_VERSION) {
        Ok(config) => match config.get::<String>(KEY) {
            Ok(name) => Some(name),
            Err(why) => {
                tracing::debug!("icon theme: no {KEY} in {TK_ID}: {why}");
                None
            }
        },
        Err(why) => {
            tracing::warn!("icon theme: cannot open {TK_ID}: {why}");
            None
        }
    };
    if let Some(name) = pick(saved) {
        cosmic::icon_theme::set_default(name);
    }
}

#[cfg(test)]
mod tests {
    use super::pick;

    #[test]
    fn the_saved_theme_is_used_as_it_is() {
        assert_eq!(pick(Some("Breeze-Fino".into())), Some("Breeze-Fino".to_owned()));
    }

    #[test]
    fn blank_or_unset_leaves_the_default() {
        assert_eq!(pick(None), None);
        assert_eq!(pick(Some(String::new())), None);
        assert_eq!(pick(Some("   ".into())), None);
    }

    #[test]
    fn spaces_around_the_name_are_dropped() {
        assert_eq!(pick(Some("  Breeze-Fino \n".into())), Some("Breeze-Fino".to_owned()));
    }
}
