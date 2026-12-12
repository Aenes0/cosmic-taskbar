// SPDX-License-Identifier: GPL-3.0-only

//! Where each window belongs across the outputs' comings and goings, and how that map reaches its
//! file. `Homes` is the pure part: the shell hands it every snapshot of the windows and it answers
//! with what to ask of the windows' service. `SavePace` and `MapFile` keep the map in
//! `$XDG_RUNTIME_DIR/cosmic-taskbar/window-map.json`, not oftener than once a second and never from
//! the UI thread.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use super::outputs::{self, GUARD_IGNORE, WindowMap};
use super::state;
use super::windows::Snapshot;

/// What the shell asks of the windows' service when an output comes back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Homing {
    /// The single-workspace guardian leaves `window` alone until `until`.
    Ignore { window: String, until: Instant },
    /// `window` goes back to the output called `output`.
    Move { window: String, output: String },
}

/// Which window belongs on which output across the outputs' comings and goings: pure, with no
/// Wayland, so the order of its steps is tested.
pub(crate) struct Homes {
    map: WindowMap,
    /// The snapshot before the one being handled.
    last: Arc<Snapshot>,
    /// What the map last looked like as JSON: a save only when this changes.
    saved: String,
}

impl Homes {
    pub(crate) fn new(map: WindowMap, key: &str) -> Self {
        let saved = outputs::save(&map, key);
        Self {
            map,
            last: Arc::default(),
            saved,
        }
    }

    /// A new snapshot. The windows are observed first (a window that changed output just before
    /// the other one vanished still counts for the one it left), then the outputs that went are
    /// told to the map, then the ones that came back give their windows back: each guarded
    /// (`Ignore`) before it is moved.
    pub(crate) fn on_snapshot(
        &mut self,
        snapshot: &Arc<Snapshot>,
        now: SystemTime,
        at: Instant,
    ) -> Vec<Homing> {
        let (gone, back) = state::outputs_diff(&self.last.outputs, &snapshot.outputs);
        let windows: Vec<(String, Vec<String>)> = snapshot
            .windows
            .iter()
            .map(|win| (win.id.clone(), win.outputs.clone()))
            .collect();
        let alive: Vec<outputs::OutputId> =
            snapshot.outputs.iter().map(|out| out.id.clone()).collect();
        self.map.observe(&windows, &alive, now);
        // A closed window is no longer anyone's: the map does not grow for ever.
        let open: HashSet<&str> = snapshot.windows.iter().map(|win| win.id.as_str()).collect();
        for old in &self.last.windows {
            if !open.contains(old.id.as_str()) {
                self.map.forget(&old.id);
            }
        }
        for output in &gone {
            let kept = self.map.output_gone(output, now);
            tracing::info!(
                "output {} went away; {kept} window(s) kept for it",
                output.name
            );
        }
        let existing: Vec<String> = snapshot.windows.iter().map(|win| win.id.clone()).collect();
        let mut actions = Vec::new();
        for output in &back {
            for window in self.map.output_back(output, &existing) {
                actions.push(Homing::Ignore {
                    window: window.clone(),
                    until: at + GUARD_IGNORE,
                });
                actions.push(Homing::Move {
                    window,
                    output: output.name.clone(),
                });
            }
        }
        self.last = snapshot.clone();
        actions
    }

    /// The map as JSON when it differs from what was last handed out.
    pub(crate) fn changed(&mut self, key: &str) -> Option<String> {
        let json = outputs::save(&self.map, key);
        (json != self.saved).then(|| {
            self.saved = json.clone();
            json
        })
    }
}

/// What the writer of the window map's file decided about a new text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Save {
    /// Write it now.
    Now(String),
    /// Too soon after the last write: ask again after this long (the newest text is kept).
    After(Duration),
    /// A postponed write is already waiting; it will take the newest text.
    Wait,
}

/// The rate limit of the window map's file: one write a second at the most, with at most one
/// postponed write and never a periodic timer.
#[derive(Default)]
pub(crate) struct SavePace {
    last: Option<Instant>,
    pending: Option<String>,
    postponed: bool,
}

impl SavePace {
    const MIN_GAP: Duration = Duration::from_secs(1);

    pub(crate) fn submit(&mut self, json: String, now: Instant) -> Save {
        match self.last {
            Some(last) if now.saturating_duration_since(last) < Self::MIN_GAP => {
                self.pending = Some(json);
                if std::mem::replace(&mut self.postponed, true) {
                    Save::Wait
                } else {
                    Save::After(Self::MIN_GAP - now.saturating_duration_since(last))
                }
            }
            _ => {
                self.pending = None;
                self.last = Some(now);
                Save::Now(json)
            }
        }
    }

    /// The postponed wait is over: the text to write, if one is still waiting.
    pub(crate) fn due(&mut self, now: Instant) -> Option<String> {
        self.postponed = false;
        let json = self.pending.take()?;
        self.last = Some(now);
        Some(json)
    }
}

/// Where the window map lives and when it is written.
pub(crate) struct MapFile {
    /// `$XDG_RUNTIME_DIR/cosmic-taskbar/window-map.json`; none without the variable.
    path: Option<PathBuf>,
    /// Identifies this login: the map of another one is thrown away.
    pub(crate) key: String,
    pub(crate) pace: SavePace,
}

impl MapFile {
    /// Reads the environment and the file once, at start: the map of the same login, or empty.
    pub(crate) fn open() -> (Self, WindowMap) {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
        let socket = runtime
            .as_ref()
            .zip(std::env::var_os("WAYLAND_DISPLAY"))
            .map(|(dir, name)| dir.join(name));
        let modified = socket
            .and_then(|path| {
                std::fs::metadata(path)
                    .and_then(|meta| meta.modified())
                    .ok()
            })
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let session = std::env::var("XDG_SESSION_ID").unwrap_or_default();
        let key = outputs::session_key(modified, &session);
        let path = runtime.map(|dir| dir.join("cosmic-taskbar").join("window-map.json"));
        if path.is_none() {
            tracing::warn!("no XDG_RUNTIME_DIR: the window map is not kept across restarts");
        }
        let map = match path.as_deref().map(std::fs::read_to_string) {
            Some(Ok(json)) => outputs::load(&json, &key),
            Some(Err(err)) => {
                tracing::debug!("no window map to start from: {err}");
                WindowMap::default()
            }
            None => WindowMap::default(),
        };
        (
            Self {
                path,
                key,
                pace: SavePace::default(),
            },
            map,
        )
    }

    /// Writes `json` on a thread of its own: the UI never waits for the disk.
    pub(crate) fn write(&self, json: String) {
        let Some(path) = self.path.clone() else {
            return;
        };
        let spawned = std::thread::Builder::new()
            .name("window-map".to_owned())
            .spawn(move || {
                if let Err(err) = write_atomically(&path, &json) {
                    tracing::warn!("window map not saved: {err}");
                }
            });
        if let Err(err) = spawned {
            tracing::warn!("window map not saved: {err}");
        }
    }
}

/// Writes `text` to a temporary file beside `path` and renames it over `path`: a reader never
/// sees half of it.
fn write_atomically(path: &Path, text: &str) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    let temp = path.with_extension("json.tmp");
    let result = std::fs::write(&temp, text).and_then(|()| std::fs::rename(&temp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::windows::{Out, Win};

    fn snapshot(rev: u64, outputs: &[&str], windows: &[(&str, &[&str])]) -> Arc<Snapshot> {
        Arc::new(Snapshot {
            rev,
            windows: windows
                .iter()
                .map(|(id, on)| Win {
                    id: (*id).to_owned(),
                    app_id: "app".to_owned(),
                    title: String::new(),
                    active: false,
                    minimized: false,
                    outputs: on.iter().map(|name| (*name).to_owned()).collect(),
                    workspaces: Vec::new(),
                    on_active_workspace: true,
                })
                .collect(),
            outputs: outputs
                .iter()
                .map(|name| Out {
                    // The model is the name: three monitors of one make stay distinct.
                    id: outputs::identity(name, "Make", name, Some(name)),
                    logical_size: Some((1920, 1080)),
                })
                .collect(),
            tiling: None,
        })
    }

    fn start() -> (Homes, SystemTime, Instant) {
        (
            Homes::new(WindowMap::default(), "key"),
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_000),
            Instant::now(),
        )
    }

    fn pair(window: &str, output: &str, at: Instant) -> [Homing; 2] {
        [
            Homing::Ignore {
                window: window.to_owned(),
                until: at + GUARD_IGNORE,
            },
            Homing::Move {
                window: window.to_owned(),
                output: output.to_owned(),
            },
        ]
    }

    #[test]
    fn an_output_that_comes_back_gets_each_window_guarded_before_it_is_moved() {
        let (mut homes, now, at) = start();
        assert!(
            homes
                .on_snapshot(
                    &snapshot(
                        1,
                        &["A", "B"],
                        &[("w1", &["A"]), ("w2", &["A"]), ("w3", &["B"])]
                    ),
                    now,
                    at
                )
                .is_empty()
        );
        // A is unplugged: the compositor moves its windows to B.
        let later = now + Duration::from_secs(60);
        assert!(
            homes
                .on_snapshot(
                    &snapshot(2, &["B"], &[("w1", &["B"]), ("w2", &["B"]), ("w3", &["B"])]),
                    later,
                    at
                )
                .is_empty()
        );
        // A is plugged again: the windows are still on B.
        let back = homes.on_snapshot(
            &snapshot(
                3,
                &["A", "B"],
                &[("w1", &["B"]), ("w2", &["B"]), ("w3", &["B"])],
            ),
            later + Duration::from_secs(30),
            at,
        );
        let expected: Vec<Homing> = pair("w1", "A", at)
            .into_iter()
            .chain(pair("w2", "A", at))
            .collect();
        assert_eq!(back, expected);
    }

    #[test]
    fn a_window_that_changed_output_just_before_the_other_vanished_goes_back_to_the_one_that_vanished()
     {
        let (mut homes, now, at) = start();
        homes.on_snapshot(&snapshot(1, &["A", "B"], &[("w", &["A"])]), now, at);
        // Moved by hand to B, and 300 ms later A is gone.
        homes.on_snapshot(
            &snapshot(2, &["A", "B"], &[("w", &["B"])]),
            now + Duration::from_secs(50),
            at,
        );
        homes.on_snapshot(
            &snapshot(3, &["B"], &[("w", &["B"])]),
            now + Duration::from_millis(50_300),
            at,
        );
        let back = homes.on_snapshot(
            &snapshot(4, &["A", "B"], &[("w", &["B"])]),
            now + Duration::from_secs(90),
            at,
        );
        assert_eq!(back, pair("w", "A", at));
    }

    #[test]
    fn a_window_moved_long_before_the_output_vanished_stays_where_it_is() {
        let (mut homes, now, at) = start();
        homes.on_snapshot(&snapshot(1, &["A", "B"], &[("w", &["A"])]), now, at);
        homes.on_snapshot(
            &snapshot(2, &["A", "B"], &[("w", &["B"])]),
            now + Duration::from_secs(10),
            at,
        );
        homes.on_snapshot(
            &snapshot(3, &["B"], &[("w", &["B"])]),
            now + Duration::from_secs(50),
            at,
        );
        let back = homes.on_snapshot(
            &snapshot(4, &["A", "B"], &[("w", &["B"])]),
            now + Duration::from_secs(90),
            at,
        );
        assert!(back.is_empty(), "{back:?}");
    }

    #[test]
    fn a_window_opened_after_the_output_vanished_is_not_moved() {
        let (mut homes, now, at) = start();
        homes.on_snapshot(&snapshot(1, &["A", "B"], &[("old", &["A"])]), now, at);
        homes.on_snapshot(
            &snapshot(2, &["B"], &[("old", &["B"])]),
            now + Duration::from_secs(10),
            at,
        );
        homes.on_snapshot(
            &snapshot(3, &["B"], &[("old", &["B"]), ("new", &["B"])]),
            now + Duration::from_secs(20),
            at,
        );
        let back = homes.on_snapshot(
            &snapshot(4, &["A", "B"], &[("old", &["B"]), ("new", &["B"])]),
            now + Duration::from_secs(30),
            at,
        );
        assert_eq!(back, pair("old", "A", at));
    }

    #[test]
    fn a_window_that_was_closed_is_forgotten_and_does_not_come_back() {
        let (mut homes, now, at) = start();
        homes.on_snapshot(&snapshot(1, &["A", "B"], &[("w", &["A"])]), now, at);
        homes.on_snapshot(
            &snapshot(2, &["B"], &[("w", &["B"])]),
            now + Duration::from_secs(10),
            at,
        );
        // Closed while A was away.
        homes.on_snapshot(&snapshot(3, &["B"], &[]), now + Duration::from_secs(20), at);
        // A returns, and a window that happens to carry the same id is there.
        let back = homes.on_snapshot(
            &snapshot(4, &["A", "B"], &[("w", &["B"])]),
            now + Duration::from_secs(30),
            at,
        );
        assert!(back.is_empty(), "{back:?}");
    }

    #[test]
    fn each_output_that_comes_back_gets_its_own_windows_by_its_own_name() {
        let (mut homes, now, at) = start();
        homes.on_snapshot(
            &snapshot(
                1,
                &["A", "B", "C"],
                &[("a", &["A"]), ("c", &["C"]), ("b", &["B"])],
            ),
            now,
            at,
        );
        homes.on_snapshot(
            &snapshot(2, &["B"], &[("a", &["B"]), ("c", &["B"]), ("b", &["B"])]),
            now + Duration::from_secs(10),
            at,
        );
        let back = homes.on_snapshot(
            &snapshot(
                3,
                &["A", "B", "C"],
                &[("a", &["B"]), ("c", &["B"]), ("b", &["B"])],
            ),
            now + Duration::from_secs(20),
            at,
        );
        let expected: Vec<Homing> = pair("a", "A", at)
            .into_iter()
            .chain(pair("c", "C", at))
            .collect();
        assert_eq!(back, expected);
    }

    #[test]
    fn a_snapshot_that_changes_no_output_asks_nothing() {
        let (mut homes, now, at) = start();
        let windows: &[(&str, &[&str])] = &[("w", &["A"])];
        homes.on_snapshot(&snapshot(1, &["A", "B"], windows), now, at);
        assert!(
            homes
                .on_snapshot(&snapshot(2, &["A", "B"], windows), now, at)
                .is_empty()
        );
    }

    #[test]
    fn the_map_is_handed_out_for_saving_only_when_it_changed() {
        let (mut homes, now, at) = start();
        assert_eq!(
            homes.changed("key"),
            None,
            "an empty map is what the file already says"
        );
        homes.on_snapshot(&snapshot(1, &["A"], &[("w", &["A"])]), now, at);
        let json = homes.changed("key").expect("a window was learnt");
        assert!(json.contains("\"w\""), "{json}");
        assert_eq!(
            homes.changed("key"),
            None,
            "the same text is not written twice"
        );
        // And what was handed out is what the next shell reads back.
        let again = outputs::load(&json, "key");
        assert_eq!(outputs::save(&again, "key"), json);
    }

    #[test]
    fn the_first_save_is_at_once_and_a_quick_second_waits_for_one_postponed_write() {
        let mut pace = SavePace::default();
        let t0 = Instant::now();
        assert_eq!(pace.submit("a".into(), t0), Save::Now("a".into()));
        assert_eq!(
            pace.submit("b".into(), t0 + Duration::from_millis(100)),
            Save::After(Duration::from_millis(900))
        );
        // A third one does not schedule another wait: the postponed write takes the newest text.
        assert_eq!(
            pace.submit("c".into(), t0 + Duration::from_millis(200)),
            Save::Wait
        );
        assert_eq!(pace.due(t0 + Duration::from_secs(1)), Some("c".to_owned()));
        // Nothing periodic: with nothing waiting a wake-up writes nothing.
        assert_eq!(pace.due(t0 + Duration::from_secs(2)), None);
    }

    #[test]
    fn a_save_a_second_after_the_last_one_is_at_once_again() {
        let mut pace = SavePace::default();
        let t0 = Instant::now();
        assert_eq!(pace.submit("a".into(), t0), Save::Now("a".into()));
        assert_eq!(
            pace.submit("b".into(), t0 + Duration::from_millis(1_000)),
            Save::Now("b".into())
        );
        // The wait that came late finds nothing left to write.
        assert_eq!(pace.due(t0 + Duration::from_millis(1_100)), None);
    }

    #[test]
    fn the_map_file_is_written_whole_and_leaves_no_temporary_behind() {
        let dir = std::env::temp_dir().join(format!("window_map_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("cosmic-taskbar").join("window-map.json");
        write_atomically(&path, "one").unwrap();
        write_atomically(&path, "two").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
