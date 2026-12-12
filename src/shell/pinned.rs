// SPDX-License-Identifier: GPL-3.0-only

//! Pinned apps with a single owner.
//!
//! There are two lists, "Pin to the taskbar" (`bar`) and "Pin to Start" (`menu`). They stay distinct
//! (the menu keeps many more entries, some of them `group:…`), but the shell is the only reader and
//! writer of both keys, and keeps them in sync with the files in real time:
//!
//! - the bar's: `com.system76.CosmicAppList` v1, key `favorites`;
//! - the menu's: `io.github.Aenes0.CosmicStart.Menu` v1, key `pinned`.
//!
//! Menu entries are opaque text here: they are never filtered or interpreted.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use cosmic::cosmic_config::{Config, ConfigGet, ConfigSet};

use crate::shell::supervisor::Stop;

/// The bar's config (the dock's app tray keeps its favorites there).
const BAR_ID: &str = "com.system76.CosmicAppList";
const BAR_KEY: &str = "favorites";
/// The menu's config.
const MENU_ID: &str = "io.github.Aenes0.CosmicStart.Menu";
const MENU_KEY: &str = "pinned";
const CONFIG_VERSION: u64 = 1;

/// How long the service waits for an edit before it looks at the stop flag and at the watchers.
const POLL: Duration = Duration::from_millis(250);
/// While a config directory cannot be watched (it does not exist yet), the keys are read again this often.
const UNWATCHED_REREAD: Duration = Duration::from_secs(5);

/// What the menu pins the first time, after the bar's favorites. Same list, same order as
/// `start/menu/load.rs::load_pinned` (that module is private to the menu).
const MENU_DEFAULTS: [&str; 5] = [
    "com.system76.CosmicFiles",
    "com.system76.CosmicTerm",
    "com.system76.CosmicSettings",
    "com.system76.CosmicStore",
    "com.system76.CosmicEdit",
];

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Pinned {
    pub bar: Vec<String>,
    pub menu: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Edit {
    PinBar(String),
    UnpinBar(String),
    ReorderBar(Vec<String>),
    PinMenu(String),
    UnpinMenu(String),
    SetMenu(Vec<String>),
}

impl Edit {
    fn touches_bar(&self) -> bool {
        matches!(
            self,
            Self::PinBar(_) | Self::UnpinBar(_) | Self::ReorderBar(_)
        )
    }
}

/// `ids` without repeated entries; the first occurrence stays.
fn unique(ids: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    ids.iter()
        .filter(|id| seen.insert(id.as_str()))
        .cloned()
        .collect()
}

/// `ids` in the order asked, for the ones in `known` (unknown and repeated ids dropped), then the
/// `known` ones that were not asked for, in their old order.
fn reordered(known: &[String], ids: &[String]) -> Vec<String> {
    let known_set: HashSet<&str> = known.iter().map(String::as_str).collect();
    let mut seen = HashSet::new();
    let mut out: Vec<String> = ids
        .iter()
        .filter(|id| known_set.contains(id.as_str()) && seen.insert(id.as_str()))
        .cloned()
        .collect();
    out.extend(
        known
            .iter()
            .filter(|id| !seen.contains(id.as_str()))
            .cloned(),
    );
    out
}

fn pin(list: &[String], id: &str) -> Vec<String> {
    let mut out = list.to_vec();
    if !out.iter().any(|p| p == id) {
        out.push(id.to_owned());
    }
    out
}

fn unpin(list: &[String], id: &str) -> Vec<String> {
    list.iter().filter(|p| p.as_str() != id).cloned().collect()
}

/// Pure: never a duplicate; unpinning what is not pinned changes nothing; a reorder keeps exactly the
/// ids that were pinned (unknown ids dropped, missing ones kept at the end in their old order). An edit
/// of one list never touches the other.
pub fn apply(pinned: &Pinned, edit: &Edit) -> Pinned {
    let mut next = pinned.clone();
    match edit {
        Edit::PinBar(id) => next.bar = pin(&pinned.bar, id),
        Edit::UnpinBar(id) => next.bar = unpin(&pinned.bar, id),
        Edit::ReorderBar(ids) => next.bar = reordered(&pinned.bar, ids),
        Edit::PinMenu(id) => next.menu = pin(&pinned.menu, id),
        Edit::UnpinMenu(id) => next.menu = unpin(&pinned.menu, id),
        Edit::SetMenu(ids) => next.menu = unique(ids),
    }
    next
}

/// What the menu pins while its key was never written: the bar's favorites and then, in this order,
/// the ones of `MENU_DEFAULTS` that are missing.
fn default_menu(bar: &[String]) -> Vec<String> {
    let mut menu = bar.to_vec();
    for id in MENU_DEFAULTS {
        if !menu.iter().any(|p| p == id) {
            menu.push(id.to_owned());
        }
    }
    menu
}

/// What the files hold. The menu is `None` until its key is first written (a first run).
#[derive(Debug, Clone, PartialEq, Default)]
struct Store {
    bar: Vec<String>,
    menu: Option<Vec<String>>,
}

/// Which keys an edit changed, so only those are written.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct Changed {
    bar: bool,
    menu: bool,
}

impl Store {
    /// What is published. While the menu key does not exist the default follows the bar, as the menu
    /// itself did.
    fn view(&self) -> Pinned {
        Pinned {
            bar: self.bar.clone(),
            menu: self.menu.clone().unwrap_or_else(|| default_menu(&self.bar)),
        }
    }

    /// Applies `edit`. The menu key is only set by a menu edit that changes the menu.
    fn edit(&mut self, edit: &Edit) -> Changed {
        let before = self.view();
        let after = apply(&before, edit);
        let mut changed = Changed::default();
        if edit.touches_bar() {
            if after.bar != before.bar {
                self.bar = after.bar;
                changed.bar = true;
            }
        } else if after.menu != before.menu {
            self.menu = Some(after.menu);
            changed.menu = true;
        }
        changed
    }
}

/// `None`: the key does not exist. A read that fails otherwise is an error, never "empty".
fn read_list(config: &Config, key: &str) -> Result<Option<Vec<String>>, String> {
    match config.get::<Vec<String>>(key) {
        Ok(list) => Ok(Some(unique(&list))),
        Err(cosmic::cosmic_config::Error::NotFound) => Ok(None),
        Err(err) => Err(format!("cannot read {key}: {err}")),
    }
}

/// Reads both keys. A key that cannot be read keeps what `store` had (and is logged).
fn reread(bar: &Config, menu: &Config, store: &Store) -> Store {
    let mut next = store.clone();
    match read_list(bar, BAR_KEY) {
        Ok(list) => next.bar = list.unwrap_or_default(),
        Err(err) => tracing::warn!("pinned (bar): {err}; keeping the last list"),
    }
    match read_list(menu, MENU_KEY) {
        Ok(list) => next.menu = list,
        Err(err) => tracing::warn!("pinned (menu): {err}; keeping the last list"),
    }
    next
}

/// Raises `flag` when a change touched `key`. The returned watcher must be kept alive.
fn watch(config: &Config, key: &'static str, flag: &Arc<AtomicBool>) -> Option<impl Sized + use<>> {
    let flag = Arc::clone(flag);
    config
        .watch(move |_, keys| {
            if keys.iter().any(|k| k == key) {
                flag.store(true, Ordering::SeqCst);
            }
        })
        .map_err(|err| tracing::warn!("pinned: cannot watch {key}: {err}"))
        .ok()
}

/// Publishes `view` when it differs from what is published.
fn publish(tx: &tokio::sync::watch::Sender<Pinned>, view: Pinned) {
    tx.send_if_modified(|current| {
        if *current == view {
            false
        } else {
            *current = view;
            true
        }
    });
}

/// Writes the lists `changed` marks. A list that cannot be written is logged and put back as it was in
/// `committed`, so what is published is never what the file does not hold.
fn write(bar: &Config, menu: &Config, changed: Changed, next: &mut Store, committed: &Store) {
    if changed.bar {
        if let Err(err) = bar.set(BAR_KEY, next.bar.clone()) {
            tracing::warn!("pinned: cannot save the bar's apps: {err}");
            next.bar = committed.bar.clone();
        }
    }
    if changed.menu {
        if let Some(list) = next.menu.clone() {
            if let Err(err) = menu.set(MENU_KEY, list) {
                tracing::warn!("pinned: cannot save the menu's apps: {err}");
                next.menu = committed.menu.clone();
            }
        }
    }
}

/// Supervised service "pinned", the only reader and writer of the two keys: the bar's
/// (`com.system76.CosmicAppList` v1 `favorites`) and the menu's (`io.github.Aenes0.CosmicStart.Menu` v1
/// `pinned`). Watches both (cosmic-config), applies edits off the UI thread, publishes on change.
///
/// `edits` is borrowed: the supervisor runs the service again after a failure, and the receiver must
/// outlive each run. When every sender is gone the service keeps watching the keys (the senders live
/// in the shell's state, so that is not a failure) and only ends, with `Ok`, once `stop` is requested.
/// Returns `Err` when a config cannot be opened; the supervisor tries again. Never exits the process.
pub fn service(
    stop: Stop,
    publish_to: tokio::sync::watch::Sender<Pinned>,
    edits: &Receiver<Edit>,
) -> Result<(), String> {
    let bar = Config::new(BAR_ID, CONFIG_VERSION)
        .map_err(|err| format!("cannot open {BAR_ID}: {err}"))?;
    let menu = Config::new(MENU_ID, CONFIG_VERSION)
        .map_err(|err| format!("cannot open {MENU_ID}: {err}"))?;

    let changed_on_disk = Arc::new(AtomicBool::new(false));
    // The watchers must stay alive while the service runs. A config directory that does not exist yet
    // cannot be watched: the keys are read again now and then, and the watch is tried again.
    let mut watchers = (
        watch(&bar, BAR_KEY, &changed_on_disk),
        watch(&menu, MENU_KEY, &changed_on_disk),
    );
    let mut last_reread = Instant::now();

    let mut store = reread(&bar, &menu, &Store::default());
    publish(&publish_to, store.view());

    let mut edits_open = true;
    loop {
        if stop.requested() {
            return Ok(());
        }
        if edits_open {
            match edits.recv_timeout(POLL) {
                Ok(edit) => {
                    let mut next = store.clone();
                    let changed = next.edit(&edit);
                    write(&bar, &menu, changed, &mut next, &store);
                    store = next;
                    publish(&publish_to, store.view());
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => edits_open = false,
            }
        } else {
            std::thread::sleep(POLL);
        }

        let unwatched = watchers.0.is_none() || watchers.1.is_none();
        let due = unwatched && last_reread.elapsed() >= UNWATCHED_REREAD;
        if changed_on_disk.swap(false, Ordering::SeqCst) || due {
            if due {
                last_reread = Instant::now();
                watchers = (
                    watch(&bar, BAR_KEY, &changed_on_disk),
                    watch(&menu, MENU_KEY, &changed_on_disk),
                );
            }
            // Our own write comes back here too: it reads the same lists, so nothing is published.
            store = reread(&bar, &menu, &store);
            publish(&publish_to, store.view());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn pinned(bar: &[&str], menu: &[&str]) -> Pinned {
        Pinned {
            bar: ids(bar),
            menu: ids(menu),
        }
    }

    #[test]
    fn pinning_twice_pins_once() {
        let start = pinned(&["a", "b"], &["m"]);
        let once = apply(&start, &Edit::PinBar("c".into()));
        assert_eq!(once.bar, ids(&["a", "b", "c"]));
        assert_eq!(apply(&once, &Edit::PinBar("c".into())), once);
        // Already pinned: the order does not change either.
        assert_eq!(apply(&start, &Edit::PinBar("a".into())), start);
        let menu = apply(&start, &Edit::PinMenu("z".into()));
        assert_eq!(menu.menu, ids(&["m", "z"]));
        assert_eq!(apply(&menu, &Edit::PinMenu("z".into())), menu);
        // A menu set with repeated entries keeps the first of each.
        let set = apply(
            &start,
            &Edit::SetMenu(ids(&["x", "y", "x", "group:g", "y"])),
        );
        assert_eq!(set.menu, ids(&["x", "y", "group:g"]));
    }

    #[test]
    fn unpinning_what_is_not_pinned_changes_nothing() {
        let start = pinned(&["a", "b"], &["m", "group:g"]);
        assert_eq!(apply(&start, &Edit::UnpinBar("zzz".into())), start);
        assert_eq!(apply(&start, &Edit::UnpinMenu("zzz".into())), start);
        assert_eq!(apply(&start, &Edit::UnpinBar("a".into())).bar, ids(&["b"]));
        assert_eq!(
            apply(&start, &Edit::UnpinMenu("group:g".into())).menu,
            ids(&["m"])
        );
    }

    #[test]
    fn a_reorder_keeps_exactly_what_was_pinned() {
        let start = pinned(&["a", "b", "c"], &["m"]);
        let out = apply(&start, &Edit::ReorderBar(ids(&["c", "a", "x"])));
        assert_eq!(out.bar, ids(&["c", "a", "b"]));
        // A repeated id counts once.
        let out = apply(&start, &Edit::ReorderBar(ids(&["b", "b", "c"])));
        assert_eq!(out.bar, ids(&["b", "c", "a"]));
        // Nothing asked for: nothing lost.
        assert_eq!(apply(&start, &Edit::ReorderBar(Vec::new())), start);
    }

    #[test]
    fn the_two_lists_do_not_touch_each_other() {
        let start = pinned(&["a", "b"], &["a", "m"]);
        let out = apply(&start, &Edit::PinMenu("z".into()));
        assert_eq!(out.bar, start.bar);
        assert_eq!(out.menu, ids(&["a", "m", "z"]));
        let out = apply(&start, &Edit::UnpinBar("a".into()));
        assert_eq!(out.menu, start.menu);
        assert_eq!(out.bar, ids(&["b"]));
        let out = apply(&start, &Edit::SetMenu(ids(&["q"])));
        assert_eq!(out.bar, start.bar);
        let out = apply(&start, &Edit::ReorderBar(ids(&["b", "a"])));
        assert_eq!(out.menu, start.menu);
    }

    #[test]
    fn the_first_menu_is_the_bar_and_then_the_usual_apps() {
        let menu = default_menu(&ids(&["a", "com.system76.CosmicTerm", "b"]));
        assert_eq!(
            menu,
            ids(&[
                "a",
                "com.system76.CosmicTerm",
                "b",
                "com.system76.CosmicFiles",
                "com.system76.CosmicSettings",
                "com.system76.CosmicStore",
                "com.system76.CosmicEdit",
            ])
        );
        // An unset menu key is published as that default but not written; only a menu edit writes it.
        let mut store = Store {
            bar: ids(&["a"]),
            menu: None,
        };
        assert_eq!(store.view().menu[0], "a");
        assert_eq!(
            store.edit(&Edit::PinBar("n".into())),
            Changed {
                bar: true,
                menu: false
            }
        );
        assert_eq!(store.menu, None);
        assert_eq!(store.view().menu[..2], ids(&["a", "n"])[..]);
        // Pinning what the default already holds changes nothing, so nothing is written.
        assert_eq!(
            store.edit(&Edit::PinMenu("com.system76.CosmicFiles".into())),
            Changed::default()
        );
        assert_eq!(store.menu, None);
        assert_eq!(
            store.edit(&Edit::PinMenu("z".into())),
            Changed {
                bar: false,
                menu: true
            }
        );
        assert_eq!(
            store
                .menu
                .as_ref()
                .and_then(|m| m.last())
                .map(String::as_str),
            Some("z")
        );
    }
}
