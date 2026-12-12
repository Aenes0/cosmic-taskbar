// SPDX-License-Identifier: GPL-3.0-only

//! The shell's index of installed apps (the desktop entries), the one the bar, the menu and the
//! switcher read instead of each parsing the folders on its own.
//!
//! The service loads the entries once, then watches every application folder with inotify and
//! loads them again a moment after the last change, publishing only when the folders really
//! changed (`apps_signature`). It is a plain blocking service for the supervisor: it ends with
//! `Err` when it cannot work and never takes the process down.

use crate::bar::popups::proto::MenuAction;
use crate::shell::supervisor::Stop;
use crate::start::menu::load_icons::{apps_signature, desktop_locales, read_desktop_entry};
use cosmic::desktop::fde;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::inotify::{self, CreateFlags, Reader, WatchFlags};
use rustix::io::Errno;
use std::collections::HashSet;
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long the service sleeps at most before it looks at `Stop` again.
const POLL_INTERVAL: Duration = Duration::from_millis(250);
/// The quiet time after the last inotify event before the folders are read again: package
/// managers write many files in a burst.
const RELOAD_DELAY: Duration = Duration::from_millis(500);
/// How often the folders that did not exist are tried again, the new subfolders are watched and
/// the signature is looked at even without an event (the icon theme is part of it).
const RECHECK_INTERVAL: Duration = Duration::from_secs(30);
/// Room for a burst of inotify events.
const EVENT_BUFFER_BYTES: usize = 4096;

/// One installed app, as its desktop entry says.
#[derive(Debug, Clone, PartialEq)]
pub struct AppEntry {
    /// The desktop entry id without ".desktop" ("org.gnome.Nautilus").
    pub id: String,
    /// The name in the session's language.
    pub name: String,
    /// The `Icon=` key as written (a theme name or a file), or the id when there is none.
    pub icon: String,
    pub exec: Option<String>,
    pub terminal: bool,
    pub actions: Vec<MenuAction>,
    /// `StartupWMClass=`.
    pub wm_class: Option<String>,
    /// The desktop entry file.
    pub path: PathBuf,
    /// `PrefersNonDefaultGPU=`.
    pub prefers_discrete_gpu: bool,
}

/// The apps, in a fixed order (by name, then id); `rev` grows with every change published.
#[derive(Debug, Clone, Default)]
pub struct AppIndex {
    pub rev: u64,
    pub entries: Arc<Vec<AppEntry>>,
}

impl AppIndex {
    /// The entry with exactly this id.
    pub fn by_id(&self, id: &str) -> Option<&AppEntry> {
        self.entries.iter().find(|entry| entry.id == id)
    }

    /// The entry of a window's app_id: the exact id, then the id in any case, then the
    /// StartupWMClass in any case, then an id that ends in `.app_id` (the rules of
    /// start/menu/load.rs::app_for_id and of the bar's find_desktop_entry_for_toplevel).
    /// An empty app_id has none.
    pub fn for_window(&self, app_id: &str) -> Option<&AppEntry> {
        if app_id.is_empty() {
            return None;
        }
        let wanted = app_id.to_lowercase();
        self.entries
            .iter()
            .find(|entry| entry.id == app_id)
            .or_else(|| {
                self.entries
                    .iter()
                    .find(|entry| lower_eq(&entry.id, &wanted))
            })
            .or_else(|| {
                self.entries.iter().find(|entry| {
                    entry
                        .wm_class
                        .as_deref()
                        .is_some_and(|class| lower_eq(class, &wanted))
                })
            })
            .or_else(|| {
                self.entries
                    .iter()
                    .find(|entry| dotted_suffix(&entry.id.to_lowercase(), &wanted))
            })
    }
}

/// Whether `text` in lower case is `wanted` (already in lower case), without building the text.
fn lower_eq(text: &str, wanted: &str) -> bool {
    text.chars().flat_map(char::to_lowercase).eq(wanted.chars())
}

/// Whether `hay` ends with `.wanted`, without building that text.
fn dotted_suffix(hay: &str, wanted: &str) -> bool {
    hay.ends_with(wanted)
        && hay.len() > wanted.len()
        && hay.as_bytes().get(hay.len() - wanted.len() - 1) == Some(&b'.')
}

/// Every app of the application folders, the first folder winning an id, in a fixed order.
/// The filters are the menu's (hidden, no display, no Exec, not an application, not for this
/// desktop).
fn load_entries() -> Vec<AppEntry> {
    let locales = desktop_locales();
    let desktop = fde::current_desktop();
    let mut seen = HashSet::new();
    let mut entries: Vec<AppEntry> = fde::Iter::new(fde::default_paths())
        .filter_map(|path| read_desktop_entry(&path, &locales).ok())
        .filter(|de| seen.insert(de.id().to_owned()))
        .filter(|de| !de.hidden() && !de.no_display() && de.exec().is_some())
        .filter(|de| de.type_().is_none_or(|kind| kind == "Application"))
        .filter(|de| shown_on(de, desktop.as_deref()))
        .map(|de| entry_of(&de, &locales))
        .collect();
    entries.sort_by_cached_key(|entry| (entry.name.to_lowercase(), entry.id.clone()));
    entries
}

/// Whether OnlyShowIn / NotShowIn let the entry show on the current desktop.
fn shown_on(de: &fde::DesktopEntry, desktop: Option<&[String]>) -> bool {
    let Some(desktop) = desktop else { return true };
    let listed = |names: &[&str]| {
        names
            .iter()
            .any(|name| desktop.iter().any(|d| d.eq_ignore_ascii_case(name)))
    };
    de.only_show_in().is_none_or(|only| listed(&only))
        && !de.not_show_in().is_some_and(|not| listed(&not))
}

fn entry_of(de: &fde::DesktopEntry, locales: &[String]) -> AppEntry {
    let actions = de
        .actions()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|action| {
            let name = de.action_entry_localized(action, "Name", locales)?;
            let exec = de.action_entry(action, "Exec")?;
            let icon = de.action_entry(action, "Icon").map(str::to_owned);
            Some(MenuAction {
                name: name.to_string(),
                exec: exec.to_owned(),
                icon,
            })
        })
        .collect();
    AppEntry {
        id: de.appid.clone(),
        name: de
            .name(locales)
            .map_or_else(|| de.appid.clone(), |name| name.to_string()),
        icon: de.icon().unwrap_or(&de.appid).to_owned(),
        exec: de.exec().map(str::to_owned),
        terminal: de.terminal(),
        actions,
        wm_class: de.startup_wm_class().map(str::to_owned),
        path: de.path.clone(),
        prefers_discrete_gpu: de.prefers_non_default_gpu(),
    }
}

/// Supervised service "apps": loads once, then again 500 ms after the last inotify event on any
/// application directory (rustix inotify), and only publishes when `apps_signature()` changed.
///
/// The folders are the XDG ones (`fde::default_paths()`) and their subfolders, as `apps_signature`
/// stamps them; one that does not exist is left out (logged once) and tried again every 30 s.
/// Returns `Ok` once `stop` is requested and `Err` when inotify cannot be set up; the supervisor
/// starts it again. Never exits the process.
pub fn service(stop: Stop, publish: tokio::sync::watch::Sender<AppIndex>) -> Result<(), String> {
    let mut watcher = Watcher::new()?;
    let mut published: Option<u64> = None;
    let mut deadline: Option<Instant> = None;
    let mut next_recheck = Instant::now() + RECHECK_INTERVAL;
    watcher.refresh();
    load_and_publish(&publish, &mut published);
    while !stop.requested() {
        let wait = deadline.map_or(POLL_INTERVAL, |due| {
            due.saturating_duration_since(Instant::now())
                .min(POLL_INTERVAL)
        });
        if watcher.wait(wait)? {
            deadline = Some(Instant::now() + RELOAD_DELAY);
        }
        let now = Instant::now();
        if deadline.is_some_and(|due| now >= due) {
            deadline = None;
            watcher.refresh();
            load_and_publish(&publish, &mut published);
        } else if now >= next_recheck {
            next_recheck = now + RECHECK_INTERVAL;
            watcher.refresh();
            load_and_publish(&publish, &mut published);
        }
    }
    Ok(())
}

/// Reads the folders and publishes the apps, unless the signature is the one already published.
fn load_and_publish(publish: &tokio::sync::watch::Sender<AppIndex>, published: &mut Option<u64>) {
    let signature = apps_signature();
    if *published == Some(signature) {
        return;
    }
    let entries = load_entries();
    let rev = publish.borrow().rev + 1;
    tracing::info!(rev, apps = entries.len(), "apps: index published");
    publish.send_replace(AppIndex {
        rev,
        entries: Arc::new(entries),
    });
    *published = Some(signature);
}

/// The inotify instance and the folders it watches.
struct Watcher {
    fd: OwnedFd,
    /// Folders that could not be watched and were already logged.
    reported: HashSet<PathBuf>,
}

impl Watcher {
    fn new() -> Result<Self, String> {
        let fd = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC)
            .map_err(|err| format!("apps: cannot create the inotify instance: {err}"))?;
        Ok(Self {
            fd,
            reported: HashSet::new(),
        })
    }

    /// Watches every application folder and its subfolders again (a folder that came back, or a
    /// new subfolder, is picked up; one already watched is a no-op for the kernel).
    fn refresh(&mut self) {
        for dir in fde::default_paths() {
            self.add(&dir);
            let Ok(children) = std::fs::read_dir(&dir) else {
                continue;
            };
            for child in children.flatten() {
                if child.file_type().is_ok_and(|kind| kind.is_dir()) {
                    self.add(&child.path());
                }
            }
        }
    }

    fn add(&mut self, dir: &Path) {
        let flags = WatchFlags::CREATE
            | WatchFlags::DELETE
            | WatchFlags::MODIFY
            | WatchFlags::MOVED_FROM
            | WatchFlags::MOVED_TO
            | WatchFlags::DELETE_SELF
            | WatchFlags::MOVE_SELF
            | WatchFlags::ONLYDIR;
        match inotify::add_watch(&self.fd, dir, flags) {
            Ok(_) => {
                self.reported.remove(dir);
            }
            Err(Errno::NOENT | Errno::NOTDIR) => {
                if self.reported.insert(dir.to_owned()) {
                    tracing::info!(dir = %dir.display(), "apps: folder does not exist, left out until it does");
                }
            }
            Err(err) => {
                if self.reported.insert(dir.to_owned()) {
                    tracing::warn!(dir = %dir.display(), %err, "apps: cannot watch the folder, left out");
                }
            }
        }
    }

    /// Sleeps until an event arrives or `timeout` passes; true when events were read.
    fn wait(&self, timeout: Duration) -> Result<bool, String> {
        let limit = Timespec {
            tv_sec: timeout.as_secs() as _,
            tv_nsec: timeout.subsec_nanos() as _,
        };
        let mut fds = [PollFd::new(&self.fd, PollFlags::IN)];
        match poll(&mut fds, Some(&limit)) {
            Ok(0) | Err(Errno::INTR) => return Ok(false),
            Ok(_) => {}
            Err(err) => return Err(format!("apps: waiting for inotify failed: {err}")),
        }
        self.drain()
    }

    /// Reads every event waiting; true when there was one. A folder that went away takes its
    /// watch with it; `refresh` sets it up again when the reload runs.
    fn drain(&self) -> Result<bool, String> {
        let mut buffer = [MaybeUninit::uninit(); EVENT_BUFFER_BYTES];
        let mut reader = Reader::new(&self.fd, &mut buffer);
        let mut any = false;
        loop {
            match reader.next() {
                Ok(_) => any = true,
                Err(Errno::WOULDBLOCK) => return Ok(any),
                Err(Errno::INTR) => {}
                Err(err) => return Err(format!("apps: reading inotify failed: {err}")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, wm_class: Option<&str>) -> AppEntry {
        AppEntry {
            id: id.to_owned(),
            name: id.to_owned(),
            icon: id.to_owned(),
            exec: Some(format!("{id} %U")),
            terminal: false,
            actions: Vec::new(),
            wm_class: wm_class.map(str::to_owned),
            path: PathBuf::from(format!("/usr/share/applications/{id}.desktop")),
            prefers_discrete_gpu: false,
        }
    }

    fn index() -> AppIndex {
        AppIndex {
            rev: 1,
            entries: Arc::new(vec![
                entry("org.gnome.Nautilus", None),
                entry("brave-browser", Some("Brave-browser")),
                entry("com.x.Foo", None),
                entry("firefox_firefox", Some("Navigator")),
            ]),
        }
    }

    fn found<'a>(index: &'a AppIndex, app_id: &str) -> Option<&'a str> {
        index.for_window(app_id).map(|entry| entry.id.as_str())
    }

    #[test]
    fn a_window_finds_its_app_by_id_case_class_or_last_segment() {
        let index = index();
        assert_eq!(
            found(&index, "org.gnome.Nautilus"),
            Some("org.gnome.Nautilus")
        );
        assert_eq!(
            found(&index, "ORG.GNOME.NAUTILUS"),
            Some("org.gnome.Nautilus")
        );
        assert_eq!(found(&index, "Brave-browser"), Some("brave-browser"));
        assert_eq!(
            found(&index, "navigator"),
            Some("firefox_firefox"),
            "the StartupWMClass, any case"
        );
        assert_eq!(
            found(&index, "nautilus"),
            Some("org.gnome.Nautilus"),
            "the last dotted segment"
        );
        assert_eq!(found(&index, "Foo"), Some("com.x.Foo"));
        assert_eq!(
            index.by_id("com.x.Foo").map(|e| e.name.as_str()),
            Some("com.x.Foo")
        );
        assert!(index.by_id("com.x.foo").is_none(), "by_id is exact");
    }

    #[test]
    fn an_unknown_window_has_no_entry() {
        let index = index();
        for app_id in [
            "",
            "unknown",
            "oo",
            "x.Foo.",
            "com",
            "gnome",
            "steam_app_default",
        ] {
            assert!(index.for_window(app_id).is_none(), "{app_id:?}");
        }
        assert!(AppIndex::default().for_window("anything").is_none());
    }
}
