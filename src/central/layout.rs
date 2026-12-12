// SPDX-License-Identifier: GPL-3.0-only

//! What the user arranges: which icons the bar shows and when, the order of
//! the popup's sections, which of them are folded, and the main monitor.

use std::collections::{HashMap, HashSet};

use cosmic::cosmic_config::{Config, ConfigGet, ConfigSet};

use crate::central::{texts::texts, tiles::Tile};

fn config() -> Option<Config> {
    Config::new(crate::central::APP_ID, 1).ok()
}

fn get<T: serde::de::DeserializeOwned>(key: &str) -> Option<T> {
    config()?.get::<T>(key).ok()
}

fn set<T: serde::Serialize>(key: &str, value: T) {
    // Never overwrite the user's real ~/.config/cosmic during `cargo test`.
    if cfg!(test) {
        return;
    }
    if let Some(Err(err)) = config().map(|c| c.set(key, value)) {
        tracing::warn!("cannot save {key}: {err}");
    }
}

/// When an icon shows on the bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Show {
    Always,
    /// Only while it's on: a tile switched on, a new notification, an app at
    /// the camera.
    Active,
    Never,
}

impl Show {
    fn id(self) -> &'static str {
        match self {
            Show::Always => "always",
            Show::Active => "active",
            Show::Never => "never",
        }
    }

    fn from_id(id: &str) -> Option<Show> {
        [Show::Always, Show::Active, Show::Never]
            .into_iter()
            .find(|s| s.id() == id)
    }

    pub fn name(self) -> &'static str {
        let t = texts();
        match self {
            Show::Always => t.always,
            Show::Active => t.when_active,
            Show::Never => t.never,
        }
    }
}

/// Something with an icon on the bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BarItem {
    Privacy,
    Notifications,
    Tile(Tile),
    Network,
    Volume,
    Peripherals,
    Battery,
    /// The time over the date, at the bar's end.
    Clock,
}

impl BarItem {
    pub fn id(self) -> String {
        match self {
            BarItem::Privacy => "privacy".into(),
            BarItem::Notifications => "notifications".into(),
            BarItem::Tile(tile) => tile.id().into(),
            BarItem::Network => "network".into(),
            BarItem::Volume => "volume".into(),
            BarItem::Peripherals => "peripherals".into(),
            BarItem::Battery => "battery".into(),
            BarItem::Clock => "clock".into(),
        }
    }

    pub fn from_id(id: &str) -> Option<BarItem> {
        match id {
            "privacy" => Some(BarItem::Privacy),
            "notifications" => Some(BarItem::Notifications),
            "network" => Some(BarItem::Network),
            "volume" => Some(BarItem::Volume),
            "peripherals" => Some(BarItem::Peripherals),
            "battery" => Some(BarItem::Battery),
            "clock" => Some(BarItem::Clock),
            other => Tile::ALL
                .into_iter()
                .find(|tile| tile.id() == other)
                .map(BarItem::Tile),
        }
    }

    pub fn name(self) -> &'static str {
        let t = texts();
        match self {
            BarItem::Privacy => t.privacy,
            BarItem::Notifications => crate::central::i18n::strings().notifications,
            BarItem::Tile(tile) => tile.name(),
            BarItem::Network => t.network,
            BarItem::Volume => crate::central::i18n::strings().volume,
            BarItem::Peripherals => t.peripherals,
            BarItem::Battery => crate::central::i18n::strings().battery,
            BarItem::Clock => t.clock,
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            BarItem::Privacy => "camera-web-symbolic",
            BarItem::Notifications => "notification-symbolic",
            BarItem::Tile(tile) => tile.icon(),
            BarItem::Network => "network-wired-symbolic",
            BarItem::Volume => "audio-volume-high-symbolic",
            BarItem::Peripherals => "input-mouse-symbolic",
            BarItem::Battery => "battery-good-symbolic",
            BarItem::Clock => "preferences-system-time-symbolic",
        }
    }

    /// The choices that make sense for it: the network is always there or
    /// never, a tile can show while it's off too.
    pub fn choices(self) -> &'static [Show] {
        match self {
            BarItem::Privacy => &[Show::Active, Show::Never],
            BarItem::Network
            | BarItem::Volume
            | BarItem::Peripherals
            | BarItem::Battery
            | BarItem::Clock => {
                &[Show::Always, Show::Never]
            }
            BarItem::Notifications | BarItem::Tile(_) => &[Show::Always, Show::Active, Show::Never],
        }
    }
}

/// When each icon shows, as picked; the rest as by default.
#[derive(Clone, Debug, Default)]
pub struct PanelIcons {
    picked: HashMap<String, Show>,
    /// User-chosen order of system bar icons (by `BarItem::id`).
    order: Vec<String>,
    /// The old switch, "show the tiles that are on": off hides them all.
    tiles_hidden: bool,
}

impl PanelIcons {
    pub fn load() -> PanelIcons {
        let picked = get::<HashMap<String, String>>("panel_icons")
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(id, show)| Some((id, Show::from_id(&show)?)))
            .collect();
        let order = get::<Vec<String>>("panel_icons_order").unwrap_or_default();
        PanelIcons {
            picked,
            order,
            tiles_hidden: crate::central::services::HIDE_ACTIVE.get(),
        }
    }

    /// From what another process resolved (the shell's feed): every item's choice and the order,
    /// with nothing read or written.
    pub(crate) fn from_resolved(shows: Vec<(BarItem, Show)>, order: Vec<String>) -> PanelIcons {
        PanelIcons {
            picked: shows.into_iter().map(|(item, show)| (item.id(), show)).collect(),
            order,
            tiles_hidden: false,
        }
    }

    pub fn get(&self, item: BarItem) -> Show {
        if let Some(show) = self.picked.get(&item.id()) {
            return *show;
        }
        match item {
            BarItem::Privacy => Show::Active,
            BarItem::Notifications => Show::Always,
            BarItem::Tile(_) if self.tiles_hidden => Show::Never,
            BarItem::Tile(_) => Show::Active,
            _ => Show::Always,
        }
    }

    pub fn set(&mut self, item: BarItem, show: Show) {
        self.picked.insert(item.id(), show);
        let saved: HashMap<&str, &str> = self
            .picked
            .iter()
            .map(|(id, show)| (id.as_str(), show.id()))
            .collect();
        set("panel_icons", saved);
    }

    /// Returns `items` in the user's saved order, appending any new/unlisted
    /// items at the end in their default order.
    pub fn ordered(&self, items: &[BarItem]) -> Vec<BarItem> {
        let mut result = Vec::with_capacity(items.len());
        for id in &self.order {
            if let Some(&item) = items.iter().find(|item| item.id() == *id)
                && !result.contains(&item)
            {
                result.push(item);
            }
        }
        for &item in items {
            if !result.contains(&item) {
                result.push(item);
            }
        }
        result
    }

    /// Moves `item` one step up (earlier) or down (later) among `items` and
    /// persists the new order.
    pub fn move_item(&mut self, item: BarItem, up: bool, items: &[BarItem]) {
        let mut current: Vec<String> = self.ordered(items).into_iter().map(BarItem::id).collect();
        let target = item.id();
        let Some(pos) = current.iter().position(|id| *id == target) else {
            return;
        };
        let swap_with = if up {
            if pos == 0 {
                return;
            }
            pos - 1
        } else {
            if pos + 1 >= current.len() {
                return;
            }
            pos + 1
        };
        current.swap(pos, swap_with);
        // Preserve any saved IDs not currently present (e.g. battery on desktop).
        for id in &self.order {
            if !current.contains(id) {
                current.push(id.clone());
            }
        }
        self.order = current;
        set("panel_icons_order", &self.order);
    }

    /// Moves `from` to the slot currently occupied by `to` among `items` and
    /// persists the new order (for drag-and-drop reordering).
    pub fn move_to(&mut self, from: BarItem, to: BarItem, items: &[BarItem]) {
        if from == to {
            return;
        }
        let mut current: Vec<String> = self.ordered(items).into_iter().map(BarItem::id).collect();
        let from_id = from.id();
        let to_id = to.id();
        let (Some(from_pos), Some(to_pos)) = (
            current.iter().position(|id| *id == from_id),
            current.iter().position(|id| *id == to_id),
        ) else {
            return;
        };
        let moved = current.remove(from_pos);
        current.insert(to_pos, moved);
        for id in &self.order {
            if !current.contains(id) {
                current.push(id.clone());
            }
        }
        self.order = current;
        set("panel_icons_order", &self.order);
    }
}

/// A part of the popup under the grid, that folds away.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Section {
    Notifications,
    /// What's playing: folded, a line of it.
    Media,
    /// The month: folded, today only.
    Calendar,
    /// What was copied; folded at first, being long.
    Clipboard,
}

impl Section {
    pub const ALL: [Section; 4] =
        [Section::Notifications, Section::Media, Section::Calendar, Section::Clipboard];

    fn id(self) -> &'static str {
        match self {
            Section::Notifications => "notifications",
            Section::Media => "media",
            Section::Calendar => "calendar",
            Section::Clipboard => "clipboard",
        }
    }

    fn from_id(id: &str) -> Option<Section> {
        Self::ALL.into_iter().find(|s| s.id() == id)
    }

    pub fn icon(self) -> &'static str {
        match self {
            Section::Notifications => "notification-symbolic",
            Section::Media => "audio-x-generic-symbolic",
            Section::Calendar => "x-office-calendar-symbolic",
            Section::Clipboard => "edit-paste-symbolic",
        }
    }

    /// Folded until opened.
    fn folded_at_first(self) -> bool {
        matches!(self, Section::Clipboard)
    }
}

/// Which of the sections are folded.
#[derive(Clone, Debug, Default)]
pub struct Layout {
    pub folded: HashSet<Section>,
}

impl Layout {
    /// Whether a section shows folded: as picked, else as it comes.
    pub fn is_folded(&self, section: Section) -> bool {
        self.folded.contains(&section) != section.folded_at_first()
    }

    pub fn load() -> Layout {
        let folded = get::<Vec<String>>("folded")
            .unwrap_or_default()
            .iter()
            .filter_map(|id| Section::from_id(id))
            .collect();
        Layout { folded }
    }

    pub fn toggle_fold(&mut self, section: Section) {
        if !self.folded.remove(&section) {
            self.folded.insert(section);
        }
        set("folded", self.folded.iter().map(|s| s.id()).collect::<Vec<_>>());
    }

    /// Folded or open while the popup is, not kept.
    pub fn show(&mut self, section: Section, folded: bool) {
        if folded == section.folded_at_first() {
            self.folded.remove(&section);
        } else {
            self.folded.insert(section);
        }
    }
}

/// Whether the old list of tiles was made a grid, with the sliders and
/// media on it.
pub fn grid_ready() -> bool {
    get::<bool>("grid_ready").unwrap_or(false)
}

pub fn set_grid_ready() {
    set("grid_ready", true);
}

/// Whether the header's actions (screenshot, settings, lock, power) were
/// made icons on the grid.
pub fn actions_ready() -> bool {
    get::<bool>("actions_ready").unwrap_or(false)
}

pub fn set_actions_ready() {
    set("actions_ready", true);
}

/// The monitor whose brightness the main slider sets, by connector.
pub fn primary_display() -> Option<String> {
    get::<String>("primary_display")
}

pub fn set_primary_display(name: &str) {
    set("primary_display", name);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icons_built_from_what_was_resolved_answer_the_same() {
        let shows = vec![
            (BarItem::Network, Show::Never),
            (BarItem::Clock, Show::Always),
            (BarItem::Notifications, Show::Active),
        ];
        let order = vec!["clock".to_owned(), "network".to_owned()];
        let icons = PanelIcons::from_resolved(shows, order);
        assert_eq!(icons.get(BarItem::Network), Show::Never);
        assert_eq!(icons.get(BarItem::Notifications), Show::Active);
        assert_eq!(icons.get(BarItem::Clock), Show::Always);
        let items = [BarItem::Network, BarItem::Volume, BarItem::Clock];
        assert_eq!(icons.ordered(&items), vec![BarItem::Clock, BarItem::Network, BarItem::Volume]);
    }

    #[test]
    fn show_folds_or_opens_for_now_whatever_the_section_starts_as() {
        let mut layout = Layout::default();
        for section in [Section::Calendar, Section::Clipboard] {
            layout.show(section, true);
            assert!(layout.is_folded(section));
            layout.show(section, false);
            assert!(!layout.is_folded(section));
        }
    }

    #[test]
    fn bar_item_id_round_trip() {
        for item in [
            BarItem::Privacy,
            BarItem::Notifications,
            BarItem::Network,
            BarItem::Volume,
            BarItem::Peripherals,
            BarItem::Battery,
            BarItem::Clock,
            BarItem::Tile(Tile::Power),
            BarItem::Tile(Tile::Bluetooth),
        ] {
            assert_eq!(BarItem::from_id(&item.id()), Some(item));
        }
    }

    #[test]
    fn panel_icons_ordered_and_move() {
        let items = [BarItem::Network, BarItem::Volume, BarItem::Notifications];
        let mut icons = PanelIcons::default();
        assert_eq!(icons.ordered(&items), vec![BarItem::Network, BarItem::Volume, BarItem::Notifications]);
        icons.order = vec!["notifications".into(), "network".into()];
        assert_eq!(icons.ordered(&items), vec![BarItem::Notifications, BarItem::Network, BarItem::Volume]);
        icons.move_item(BarItem::Volume, true, &items);
        assert_eq!(icons.ordered(&items), vec![BarItem::Notifications, BarItem::Volume, BarItem::Network]);
        icons.move_item(BarItem::Notifications, true, &items);
        assert_eq!(icons.ordered(&items), vec![BarItem::Notifications, BarItem::Volume, BarItem::Network]);
        icons.move_to(BarItem::Network, BarItem::Notifications, &items);
        assert_eq!(icons.ordered(&items), vec![BarItem::Network, BarItem::Notifications, BarItem::Volume]);
    }
}
