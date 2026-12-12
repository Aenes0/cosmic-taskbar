// SPDX-License-Identifier: GPL-3.0-only

//! The taskbar, ready to draw: what the applet of one output shows, built by the shell from the
//! window list, the app index, the pinned apps and the badges. The applet only draws it.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::bar::popups::proto::MenuAction;
use crate::shell::{apps, badges, icons, windows};

/// One window of an item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BarWin {
    pub id: String,
    pub title: String,
    pub active: bool,
    pub minimized: bool,
    /// The window in front on this bar's screen: active, on an active workspace, and on this
    /// output (an output the shell does not know does not filter by screen). The applet's
    /// accent line goes only under the app with a focused window.
    pub focused: bool,
}

/// One button of the taskbar: a pinned app (running or not) or a running app.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BarItem {
    /// Stable for the life of the shell (see [`Ids`]).
    pub id: u32,
    /// The desktop entry id, or the window's app_id when there is no entry.
    pub app_id: String,
    /// The app_id of the item's first window, or the pinned id when it has none.
    pub original_app_id: String,
    pub name: String,
    pub icon_name: String,
    /// The pre-rasterized icon; `build` leaves it `None` and the shell fills it in.
    pub icon: Option<icons::IconRef>,
    pub pinned: bool,
    pub windows: Vec<BarWin>,
    pub count: Option<i64>,
    pub progress: Option<f64>,
    pub urgent: bool,
    pub exec: Option<String>,
    pub terminal: bool,
    pub actions: Vec<MenuAction>,
    /// The item's desktop file (what the applet hands over when the icon is dragged); `None`
    /// when the app has no desktop entry.
    pub path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct BarState {
    pub items: Vec<BarItem>,
}

/// The same app keeps the same id for the life of the shell (the applet's animations hang on it).
#[derive(Default)]
pub struct Ids {
    next: u32,
    by_app: HashMap<String, u32>,
}

impl Ids {
    pub fn of(&mut self, app_id: &str) -> u32 {
        if let Some(id) = self.by_app.get(app_id) {
            return *id;
        }
        let id = self.next;
        self.next += 1;
        self.by_app.insert(app_id.to_owned(), id);
        id
    }
}

/// Which windows a bar shows: the bar's `ToplevelFilter` config, `None` meaning `All`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Filter {
    All,
    ActiveWorkspace,
    ConfiguredOutput,
}

/// An item while it is being put together.
struct Slot<'a> {
    key: &'a str,
    entry: Option<&'a apps::AppEntry>,
    original_app_id: String,
    pinned: bool,
    windows: Vec<BarWin>,
}

/// Whether the bar of `output` shows `win` (the rule of `is_on_current_monitor_and_workspace`):
/// a window with no workspace counts as being on the active one, and an output the shell does not
/// know does not filter by screen.
fn shown(win: &windows::Win, snapshot: &windows::Snapshot, output: &str, filter: Filter) -> bool {
    let on_active_workspace = win.workspaces.is_empty() || win.on_active_workspace;
    match filter {
        Filter::All => true,
        Filter::ActiveWorkspace => on_active_workspace,
        Filter::ConfiguredOutput => {
            let known = snapshot.outputs.iter().any(|out| out.id.name == output);
            let on_output = !known || win.outputs.iter().any(|name| name == output);
            on_output && on_active_workspace
        }
    }
}

/// Pure, no I/O: pinned apps first, in their order, with or without windows; then running apps
/// not pinned, in the order their first window appeared. Windows are filtered for `output` as
/// `bar/app.rs::is_on_current_monitor_and_workspace` does today. `icon` is always `None` (the
/// shell fills it in with `icons::ensure` and republishes); `icon_px` is for that step.
#[allow(clippy::too_many_arguments)]
pub fn build(
    snapshot: &windows::Snapshot,
    apps: &apps::AppIndex,
    pinned_bar: &[String],
    badges: &badges::Badges,
    output: &str,
    filter: Filter,
    _icon_px: u16,
    ids: &mut Ids,
) -> BarState {
    // The rule of `currently_active_toplevel`: in front, on an active workspace, on this output
    // (an output the shell does not know does not filter by screen, as in `shown`).
    let output_known = snapshot.outputs.iter().any(|out| out.id.name == output);
    let mut slots: Vec<Slot> = Vec::new();
    let mut position: HashMap<&str, usize> = HashMap::new();

    for fav in pinned_bar {
        let entry = apps.by_id(fav).or_else(|| apps.for_window(fav));
        let key = entry.map_or(fav.as_str(), |e| e.id.as_str());
        if position.contains_key(key) {
            continue;
        }
        position.insert(key, slots.len());
        slots.push(Slot {
            key,
            entry,
            original_app_id: fav.clone(),
            pinned: true,
            windows: Vec::new(),
        });
    }

    for win in &snapshot.windows {
        if !shown(win, snapshot, output, filter) {
            continue;
        }
        let entry = apps.for_window(&win.app_id);
        let key = entry.map_or(win.app_id.as_str(), |e| e.id.as_str());
        let at = *position.entry(key).or_insert_with(|| {
            slots.push(Slot {
                key,
                entry,
                original_app_id: win.app_id.clone(),
                pinned: false,
                windows: Vec::new(),
            });
            slots.len() - 1
        });
        let slot = &mut slots[at];
        if slot.windows.is_empty() {
            slot.original_app_id = win.app_id.clone();
        }
        slot.windows.push(BarWin {
            id: win.id.clone(),
            title: win.title.clone(),
            active: win.active,
            minimized: win.minimized,
            focused: win.active
                && win.on_active_workspace
                && (!output_known || win.outputs.iter().any(|name| name == output)),
        });
    }

    let items = slots
        .into_iter()
        .map(|slot| {
            let badge = badges.get(slot.key);
            BarItem {
                id: ids.of(slot.key),
                app_id: slot.key.to_owned(),
                original_app_id: slot.original_app_id,
                name: slot
                    .entry
                    .map_or_else(|| slot.key.to_owned(), |e| e.name.clone()),
                icon_name: slot
                    .entry
                    .map_or_else(|| slot.key.to_owned(), |e| e.icon.clone()),
                icon: None,
                pinned: slot.pinned,
                windows: slot.windows,
                count: badge.count,
                progress: badge.progress,
                urgent: badge.urgent,
                exec: slot.entry.and_then(|e| e.exec.clone()),
                terminal: slot.entry.is_some_and(|e| e.terminal),
                actions: slot.entry.map(|e| e.actions.clone()).unwrap_or_default(),
                path: slot.entry.map(|e| e.path.clone()),
            }
        })
        .collect();
    BarState { items }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::outputs;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn entry(id: &str, name: &str) -> apps::AppEntry {
        apps::AppEntry {
            id: id.to_owned(),
            name: name.to_owned(),
            icon: format!("{id}-icon"),
            exec: Some(format!("{id} %U")),
            terminal: false,
            actions: vec![MenuAction {
                name: "New window".to_owned(),
                exec: format!("{id} --new"),
                icon: None,
            }],
            wm_class: None,
            path: PathBuf::from(format!("/usr/share/applications/{id}.desktop")),
            prefers_discrete_gpu: false,
        }
    }

    fn index() -> apps::AppIndex {
        apps::AppIndex {
            rev: 1,
            entries: Arc::new(vec![
                entry("files", "Files"),
                entry("browser", "Browser"),
                entry("editor", "Editor"),
            ]),
        }
    }

    fn win(id: &str, app_id: &str, output: &str, active_workspace: bool) -> windows::Win {
        windows::Win {
            id: id.to_owned(),
            app_id: app_id.to_owned(),
            title: format!("title of {id}"),
            active: false,
            minimized: false,
            outputs: vec![output.to_owned()],
            workspaces: vec![if active_workspace { "1" } else { "2" }.to_owned()],
            on_active_workspace: active_workspace,
        }
    }

    fn snapshot(wins: Vec<windows::Win>) -> windows::Snapshot {
        windows::Snapshot {
            rev: 1,
            windows: wins,
            outputs: vec![
                windows::Out {
                    id: outputs::identity("DP-1", "", "", None),
                    logical_size: Some((1920, 1080)),
                },
                windows::Out {
                    id: outputs::identity("DP-2", "", "", None),
                    logical_size: Some((1920, 1080)),
                },
            ],
            tiling: None,
        }
    }

    fn pinned(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| (*s).to_owned()).collect()
    }

    fn run(
        snap: &windows::Snapshot,
        pins: &[String],
        output: &str,
        filter: Filter,
        ids: &mut Ids,
    ) -> BarState {
        build(
            snap,
            &index(),
            pins,
            &badges::Badges::default(),
            output,
            filter,
            32,
            ids,
        )
    }

    fn app_ids(state: &BarState) -> Vec<&str> {
        state.items.iter().map(|i| i.app_id.as_str()).collect()
    }

    #[test]
    fn pinned_apps_come_first_in_their_order_even_without_windows() {
        let snap = snapshot(vec![win("w1", "editor", "DP-1", true)]);
        let state = run(
            &snap,
            &pinned(&["browser", "files"]),
            "DP-1",
            Filter::All,
            &mut Ids::default(),
        );
        assert_eq!(app_ids(&state), ["browser", "files", "editor"]);
        assert!(state.items[0].pinned && state.items[1].pinned);
        assert!(state.items[0].windows.is_empty());
        assert!(!state.items[2].pinned);
    }

    #[test]
    fn a_running_app_that_is_not_pinned_comes_after_in_order_of_appearance() {
        let snap = snapshot(vec![
            win("w1", "editor", "DP-1", true),
            win("w2", "browser", "DP-1", true),
            win("w3", "editor", "DP-1", true),
        ]);
        let state = run(
            &snap,
            &pinned(&["files"]),
            "DP-1",
            Filter::All,
            &mut Ids::default(),
        );
        assert_eq!(app_ids(&state), ["files", "editor", "browser"]);
        assert_eq!(state.items[1].windows.len(), 2);
    }

    #[test]
    fn a_pinned_app_with_windows_is_one_item_not_two() {
        let snap = snapshot(vec![
            win("w1", "browser", "DP-1", true),
            win("w2", "browser", "DP-1", true),
        ]);
        let state = run(
            &snap,
            &pinned(&["browser"]),
            "DP-1",
            Filter::All,
            &mut Ids::default(),
        );
        assert_eq!(app_ids(&state), ["browser"]);
        assert!(state.items[0].pinned);
        let ids: Vec<&str> = state.items[0]
            .windows
            .iter()
            .map(|w| w.id.as_str())
            .collect();
        assert_eq!(ids, ["w1", "w2"]);
        assert_eq!(state.items[0].original_app_id, "browser");
    }

    #[test]
    fn windows_of_another_screen_are_left_out_only_when_the_filter_says_so() {
        let snap = snapshot(vec![
            win("w1", "browser", "DP-1", true),
            win("w2", "editor", "DP-2", true),
        ]);
        let configured = run(
            &snap,
            &[],
            "DP-1",
            Filter::ConfiguredOutput,
            &mut Ids::default(),
        );
        assert_eq!(app_ids(&configured), ["browser"]);
        let all = run(&snap, &[], "DP-1", Filter::All, &mut Ids::default());
        assert_eq!(app_ids(&all), ["browser", "editor"]);
        // An output the shell does not know filters nothing by screen (the bar's `map_or(true, ..)`).
        let unknown = run(
            &snap,
            &[],
            "HDMI-A-9",
            Filter::ConfiguredOutput,
            &mut Ids::default(),
        );
        assert_eq!(app_ids(&unknown), ["browser", "editor"]);
    }

    #[test]
    fn windows_of_an_inactive_workspace_are_left_out_under_active_workspace() {
        let snap = snapshot(vec![
            win("w1", "browser", "DP-1", true),
            win("w2", "editor", "DP-1", false),
        ]);
        let state = run(
            &snap,
            &[],
            "DP-1",
            Filter::ActiveWorkspace,
            &mut Ids::default(),
        );
        assert_eq!(app_ids(&state), ["browser"]);
        let all = run(&snap, &[], "DP-1", Filter::All, &mut Ids::default());
        assert_eq!(app_ids(&all), ["browser", "editor"]);
    }

    #[test]
    fn a_window_whose_app_id_changes_moves_to_the_other_item() {
        let mut ids = Ids::default();
        let before = snapshot(vec![win("w1", "browser", "DP-1", true)]);
        let state = run(
            &before,
            &pinned(&["browser", "editor"]),
            "DP-1",
            Filter::All,
            &mut ids,
        );
        assert_eq!(state.items[0].windows.len(), 1);
        assert!(state.items[1].windows.is_empty());

        let after = snapshot(vec![win("w1", "editor", "DP-1", true)]);
        let state = run(
            &after,
            &pinned(&["browser", "editor"]),
            "DP-1",
            Filter::All,
            &mut ids,
        );
        assert!(state.items[0].windows.is_empty());
        assert_eq!(state.items[1].windows[0].id, "w1");
    }

    #[test]
    fn an_app_without_desktop_entry_still_has_an_item() {
        let snap = snapshot(vec![win("w1", "mystery-app", "DP-1", true)]);
        let state = run(
            &snap,
            &pinned(&["ghost"]),
            "DP-1",
            Filter::All,
            &mut Ids::default(),
        );
        assert_eq!(app_ids(&state), ["ghost", "mystery-app"]);
        for item in &state.items {
            assert_eq!(item.name, item.app_id);
            assert_eq!(item.icon_name, item.app_id);
            assert!(item.exec.is_none() && item.actions.is_empty() && item.icon.is_none());
        }
        assert!(state.items[0].pinned && state.items[0].windows.is_empty());
        assert_eq!(state.items[1].windows.len(), 1);
    }

    #[test]
    fn the_same_app_keeps_its_id_across_builds() {
        let mut ids = Ids::default();
        let first = run(
            &snapshot(vec![win("w1", "editor", "DP-1", true)]),
            &pinned(&["files"]),
            "DP-1",
            Filter::All,
            &mut ids,
        );
        let second = run(
            &snapshot(vec![
                win("w2", "browser", "DP-1", true),
                win("w1", "editor", "DP-1", true),
            ]),
            &pinned(&["files"]),
            "DP-1",
            Filter::All,
            &mut ids,
        );
        let id_of = |state: &BarState, app: &str| {
            state.items.iter().find(|i| i.app_id == app).map(|i| i.id)
        };
        assert_eq!(id_of(&first, "editor"), id_of(&second, "editor"));
        assert_eq!(id_of(&first, "files"), id_of(&second, "files"));
        assert_ne!(id_of(&second, "browser"), id_of(&second, "editor"));
        assert!(id_of(&second, "browser").is_some());
    }

    #[test]
    fn badges_reach_their_item() {
        let mut badges = badges::Badges::default();
        badges.update(badges::BadgeUpdate::for_test("browser", 7, 0.5, true));
        let snap = snapshot(vec![win("w1", "browser", "DP-1", true)]);
        let state = build(
            &snap,
            &index(),
            &pinned(&["files"]),
            &badges,
            "DP-1",
            Filter::All,
            32,
            &mut Ids::default(),
        );
        let browser = state.items.iter().find(|i| i.app_id == "browser").unwrap();
        assert_eq!(browser.count, Some(7));
        assert_eq!(browser.progress, Some(0.5));
        assert!(browser.urgent);
        let files = state.items.iter().find(|i| i.app_id == "files").unwrap();
        assert_eq!(
            (files.count, files.progress, files.urgent),
            (None, None, false)
        );
    }

    #[test]
    fn focused_is_only_the_active_window_on_this_screen_and_its_active_workspace() {
        let mut active_here = win("w1", "browser", "DP-1", true);
        active_here.active = true;
        let mut active_elsewhere = win("w2", "editor", "DP-2", true);
        active_elsewhere.active = true;
        let mut active_other_workspace = win("w3", "files", "DP-1", false);
        active_other_workspace.active = true;
        let inactive_here = win("w4", "browser", "DP-1", true);
        let snap = snapshot(vec![
            active_here,
            active_elsewhere,
            active_other_workspace,
            inactive_here,
        ]);
        let state = run(&snap, &[], "DP-1", Filter::All, &mut Ids::default());
        let focused = |id: &str| {
            state
                .items
                .iter()
                .flat_map(|item| item.windows.iter())
                .find(|w| w.id == id)
                .map(|w| w.focused)
        };
        assert_eq!(focused("w1"), Some(true), "active here");
        assert_eq!(focused("w2"), Some(false), "active, but on another output");
        assert_eq!(focused("w3"), Some(false), "active, but on an inactive workspace");
        assert_eq!(focused("w4"), Some(false), "on this screen but not active");

        // An output the shell does not know does not filter by screen (as `shown` does).
        let unknown = run(&snap, &[], "HDMI-A-9", Filter::All, &mut Ids::default());
        let focused_unknown: Vec<&str> = unknown
            .items
            .iter()
            .flat_map(|item| item.windows.iter())
            .filter(|w| w.focused)
            .map(|w| w.id.as_str())
            .collect();
        assert_eq!(focused_unknown, ["w1", "w2"]);
    }

    #[test]
    fn an_item_carries_its_desktop_file() {
        let snap = snapshot(vec![win("w1", "mystery-app", "DP-1", true)]);
        let state = run(
            &snap,
            &pinned(&["browser"]),
            "DP-1",
            Filter::All,
            &mut Ids::default(),
        );
        let browser = state.items.iter().find(|i| i.app_id == "browser").unwrap();
        assert_eq!(
            browser.path,
            Some(PathBuf::from("/usr/share/applications/browser.desktop"))
        );
        let mystery = state
            .items
            .iter()
            .find(|i| i.app_id == "mystery-app")
            .unwrap();
        assert_eq!(mystery.path, None);
    }

    #[test]
    fn a_state_survives_the_feed() {
        let mut snap_win = win("w1", "browser", "DP-1", true);
        snap_win.active = true;
        let snap = snapshot(vec![snap_win]);
        let state = run(
            &snap,
            &pinned(&["files"]),
            "DP-1",
            Filter::All,
            &mut Ids::default(),
        );
        assert!(state.items[1].windows[0].active);
        let json = serde_json::to_string(&state).unwrap();
        let back: BarState = serde_json::from_str(&json).unwrap();
        assert_eq!(back, state);
    }
}
