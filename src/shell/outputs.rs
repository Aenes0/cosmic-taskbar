//! Output identity and the window -> output map.
//!
//! An output is told apart by its connector name and, when the compositor reports a usable one, its
//! EDID (make / model / serial). The map remembers where each window lives, so that when an output
//! goes away and comes back, every window that belonged to it is handed back to it.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// How long the single-workspace guardian ignores a window that was just handed back to an output.
pub const GUARD_IGNORE: Duration = Duration::from_secs(5);
/// A window that left an output less than this long before the output vanished still counts as
/// belonging to it (the compositor may have moved it just ahead of the removal event).
pub const RACE_WINDOW: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Edid {
    pub make: String,
    pub model: String,
    pub serial: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OutputId {
    pub name: String,
    pub edid: Option<Edid>,
}

/// `edid` is None when make and model are empty or generic ("Unknown", "Generic", "0x0000", all
/// zeros): then only the name identifies the output.
pub fn identity(name: &str, make: &str, model: &str, serial: Option<&str>) -> OutputId {
    let edid = if is_generic(make) && is_generic(model) {
        None
    } else {
        Some(Edid {
            make: make.trim().to_string(),
            model: model.trim().to_string(),
            serial: serial
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        })
    };
    OutputId {
        name: name.to_string(),
        edid,
    }
}

/// Empty, "unknown", "generic" (any case) or nothing but zeros ("0", "0000", "0x0000").
fn is_generic(field: &str) -> bool {
    let f = field.trim().to_ascii_lowercase();
    if f.is_empty() || f == "unknown" || f == "generic" {
        return true;
    }
    f.strip_prefix("0x").unwrap_or(&f).chars().all(|c| c == '0')
}

/// Same connector name and, when both have one, the same EDID.
pub fn same_output(a: &OutputId, b: &OutputId) -> bool {
    a.name == b.name
        && match (&a.edid, &b.edid) {
            (Some(x), Some(y)) => x == y,
            _ => true,
        }
}

/// Serial number (bytes 12..16, little-endian, non-zero) of a raw EDID block.
pub fn parse_edid_serial(edid: &[u8]) -> Option<String> {
    let bytes: [u8; 4] = edid.get(12..16)?.try_into().ok()?;
    match u32::from_le_bytes(bytes) {
        0 => None,
        n => Some(format!("{n:08X}")),
    }
}

/// Where a window lives now, and where it was just before (for the removal race).
#[derive(Debug, Serialize, Deserialize)]
struct Home {
    output: OutputId,
    since: SystemTime,
    /// The output it left, and when it left it.
    previous: Option<(OutputId, SystemTime)>,
}

/// Windows kept for an output that is away.
#[derive(Debug, Serialize, Deserialize)]
struct Kept {
    output: OutputId,
    windows: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct WindowMap {
    homes: BTreeMap<String, Home>,
    kept: Vec<Kept>,
}

impl WindowMap {
    /// Where each window is now (its first output): remembered as its home while that output is alive.
    pub fn observe(
        &mut self,
        windows: &[(String, Vec<String>)],
        alive: &[OutputId],
        now: SystemTime,
    ) {
        for (id, names) in windows {
            let Some(output) = names
                .iter()
                .find_map(|n| alive.iter().find(|o| &o.name == n))
            else {
                continue;
            };
            match self.homes.get_mut(id) {
                Some(home) if same_output(&home.output, output) => {}
                Some(home) => {
                    let left = std::mem::replace(&mut home.output, output.clone());
                    home.previous = Some((left, now));
                    home.since = now;
                }
                None => {
                    self.homes.insert(
                        id.clone(),
                        Home {
                            output: output.clone(),
                            since: now,
                            previous: None,
                        },
                    );
                }
            }
        }
    }

    /// `gone` left: the windows whose home it was, or that left it less than RACE_WINDOW ago, are
    /// kept as belonging to it. Returns how many.
    ///
    /// A window already kept for another output stays with that one (it belongs to a single list).
    pub fn output_gone(&mut self, gone: &OutputId, now: SystemTime) -> usize {
        let mut belonging: Vec<String> = Vec::new();
        for (id, home) in &self.homes {
            let at_home = same_output(&home.output, gone);
            let just_left = home.previous.as_ref().is_some_and(|(prev, left_at)| {
                same_output(prev, gone)
                    && now.duration_since(*left_at).unwrap_or(Duration::ZERO) < RACE_WINDOW
            });
            if (at_home || just_left) && !self.kept_for_another(id, gone) {
                belonging.push(id.clone());
            }
        }
        let idx = match self.kept.iter().position(|k| same_output(&k.output, gone)) {
            Some(i) => i,
            None => {
                self.kept.push(Kept {
                    output: gone.clone(),
                    windows: Vec::new(),
                });
                self.kept.len() - 1
            }
        };
        let list = &mut self.kept[idx].windows;
        let mut added = 0;
        for id in belonging {
            if !list.contains(&id) {
                list.push(id);
                added += 1;
            }
        }
        if self.kept[idx].windows.is_empty() {
            self.kept.remove(idx);
        }
        added
    }

    fn kept_for_another(&self, window: &str, output: &OutputId) -> bool {
        self.kept
            .iter()
            .any(|k| !same_output(&k.output, output) && k.windows.iter().any(|w| w == window))
    }

    /// `back` returned: every window kept for it that still exists, wherever it is now (moved by
    /// hand or not); windows first seen after it left are not in the list. Each is handed out once.
    pub fn output_back(&mut self, back: &OutputId, existing: &[String]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut i = 0;
        while i < self.kept.len() {
            if same_output(&self.kept[i].output, back) {
                let entry = self.kept.remove(i);
                for w in entry.windows {
                    if existing.contains(&w) && !out.contains(&w) {
                        out.push(w);
                    }
                }
            } else {
                i += 1;
            }
        }
        out
    }

    pub fn forget(&mut self, window: &str) {
        self.homes.remove(window);
        for k in &mut self.kept {
            k.windows.retain(|w| w != window);
        }
        self.kept.retain(|k| !k.windows.is_empty());
    }
}

/// A new login gets a new key: the map of another session is thrown away.
pub fn session_key(wayland_socket_modified: SystemTime, session_id: &str) -> String {
    let since = wayland_socket_modified
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO);
    format!(
        "{}:{}.{}",
        session_id,
        since.as_secs(),
        since.subsec_nanos()
    )
}

#[derive(Serialize)]
struct SavedRef<'a> {
    key: &'a str,
    map: &'a WindowMap,
}

#[derive(Deserialize)]
struct Saved {
    key: String,
    map: WindowMap,
}

/// Empty when the key differs or the JSON is bad.
pub fn load(json: &str, key: &str) -> WindowMap {
    match serde_json::from_str::<Saved>(json) {
        Ok(saved) if saved.key == key => saved.map,
        Ok(_) => {
            tracing::debug!("window map belongs to another session, starting empty");
            WindowMap::default()
        }
        Err(err) => {
            tracing::warn!("window map unreadable, starting empty: {err}");
            WindowMap::default()
        }
    }
}

pub fn save(map: &WindowMap, key: &str) -> String {
    serde_json::to_string(&SavedRef { key, map }).unwrap_or_else(|err| {
        tracing::warn!("window map not saved: {err}");
        String::new()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ms: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(1_700_000_000_000 + ms)
    }

    /// `observe` for windows that each sit on one output: `placed` is "window=OUTPUT window=OUTPUT".
    fn see(map: &mut WindowMap, placed: &str, alive: &[&OutputId], ms: u64) {
        let windows: Vec<(String, Vec<String>)> = placed
            .split_whitespace()
            .filter_map(|p| p.split_once('='))
            .map(|(w, o)| (w.to_string(), vec![o.to_string()]))
            .collect();
        let alive: Vec<OutputId> = alive.iter().map(|o| (*o).clone()).collect();
        map.observe(&windows, &alive, at(ms));
    }

    /// A Dell U2723QE with the given serial on the given plug.
    fn dell(plug: &str, serial: &str) -> OutputId {
        identity(plug, "Dell", "U2723QE", Some(serial))
    }

    /// The EDID `identity` should build for a monitor with this make, model and serial.
    fn some_edid(make: &str, model: &str, serial: Option<&str>) -> Option<Edid> {
        let (make, model) = (make.to_string(), model.to_string());
        Some(Edid {
            make,
            model,
            serial: serial.map(str::to_string),
        })
    }

    /// The EDID `identity` builds for a monitor on DP-1.
    fn edid(make: &str, model: &str, serial: Option<&str>) -> Option<Edid> {
        identity("DP-1", make, model, serial).edid
    }

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn plain(name: &str) -> OutputId {
        identity(name, "", "", None)
    }

    #[test]
    fn an_empty_or_generic_edid_leaves_only_the_name() {
        assert_eq!(identity("HDMI-A-1", "", "", None).edid, None);
        assert_eq!(edid("Unknown", "0x0000", None), None);
        assert_eq!(edid("GENERIC", " unknown ", Some("1234")), None);
        assert_eq!(edid("Generic", "", None), None);
        assert_eq!(edid("000000", "0", None), None);
        assert_eq!(edid("0x0000", "0000", None), None);
        // One real half is enough to tell the monitor.
        assert_eq!(
            edid("Dell", "Unknown", Some("  ")),
            some_edid("Dell", "Unknown", None)
        );
        let e = edid("Dell", "U2723QE", Some("A1B2"));
        assert_eq!(e, some_edid("Dell", "U2723QE", Some("A1B2")));
    }

    #[test]
    fn the_same_plug_with_another_monitor_is_another_output() {
        let a = dell("DP-1", "111");
        let b = identity("DP-1", "LG", "27UP850", Some("222"));
        assert!(!same_output(&a, &b));
        assert!(!same_output(&b, &a));
        // Same monitor, same plug: the same output.
        assert!(same_output(&a, &dell("DP-1", "111")));
        // Same model but another serial is another monitor.
        assert!(!same_output(&a, &dell("DP-1", "112")));
        // Another plug is another output even for the identical monitor.
        assert!(!same_output(&a, &dell("DP-2", "111")));
    }

    #[test]
    fn a_generic_edid_matches_by_name_alone() {
        let none_a = identity("HDMI-A-1", "", "", None);
        let none_b = identity("HDMI-A-1", "Unknown", "0x0000", None);
        let with = identity("HDMI-A-1", "Samsung", "LS24", Some("9"));
        assert!(same_output(&none_a, &none_b));
        assert!(same_output(&none_a, &with));
        assert!(same_output(&with, &none_a));
        assert!(!same_output(&none_a, &identity("HDMI-A-2", "", "", None)));
    }

    #[test]
    fn three_equal_monitors_are_told_apart_by_plug_and_serial() {
        let a = dell("DP-1", "S1");
        let b = dell("DP-2", "S2");
        let c = dell("DP-3", "S3");
        let all = [&a, &b, &c];
        for (i, x) in all.iter().enumerate() {
            for (j, y) in all.iter().enumerate() {
                assert_eq!(same_output(x, y), i == j, "{} vs {}", x.name, y.name);
            }
        }
        // The same serial on another plug is still another output.
        let moved = dell("DP-2", "S1");
        assert!(!same_output(&a, &moved));
        assert!(!same_output(&b, &moved));
        // Same plug, serial swapped between two of them: not the output that left.
        assert!(!same_output(&b, &dell("DP-2", "S3")));
    }

    #[test]
    fn windows_go_back_to_the_output_that_returned() {
        let (dp3, dp1) = (plain("DP-3"), plain("DP-1"));
        let mut map = WindowMap::default();
        see(&mut map, "a=DP-3 b=DP-3", &[&dp3, &dp1], 0);
        assert_eq!(map.output_gone(&dp3, at(1_000)), 2);
        // The compositor moves them to the surviving output.
        see(&mut map, "a=DP-1 b=DP-1", &[&dp1], 1_100);
        assert_eq!(map.output_back(&dp3, &ids(&["a", "b"])), ids(&["a", "b"]));
    }

    #[test]
    fn a_window_moved_by_hand_meanwhile_goes_back_too() {
        let (dp3, dp1) = (plain("DP-3"), plain("DP-1"));
        let dp2 = plain("DP-2");
        let mut map = WindowMap::default();
        see(&mut map, "a=DP-3 b=DP-3", &[&dp3, &dp1, &dp2], 0);
        assert_eq!(map.output_gone(&dp3, at(1_000)), 2);
        see(&mut map, "a=DP-1 b=DP-1", &[&dp1, &dp2], 1_100);
        // The user drags "a" to DP-2 by hand while DP-3 is away.
        see(&mut map, "a=DP-2 b=DP-1", &[&dp1, &dp2], 30_000);
        assert_eq!(map.output_back(&dp3, &ids(&["a", "b"])), ids(&["a", "b"]));
    }

    #[test]
    fn a_window_opened_after_the_output_left_stays_where_it_is() {
        let (dp3, dp1) = (plain("DP-3"), plain("DP-1"));
        let mut map = WindowMap::default();
        see(&mut map, "a=DP-3", &[&dp3, &dp1], 0);
        assert_eq!(map.output_gone(&dp3, at(1_000)), 1);
        see(&mut map, "a=DP-1 c=DP-1", &[&dp1], 2_000);
        assert_eq!(map.output_back(&dp3, &ids(&["a", "c"])), ids(&["a"]));
    }

    #[test]
    fn a_window_that_changed_output_just_before_the_removal_still_counts() {
        let (dp3, dp1) = (plain("DP-3"), plain("DP-1"));
        let mut map = WindowMap::default();
        see(&mut map, "a=DP-3", &[&dp3, &dp1], 0);
        see(&mut map, "a=DP-1", &[&dp3, &dp1], 300);
        assert_eq!(map.output_gone(&dp3, at(400)), 1);
        assert_eq!(map.output_back(&dp3, &ids(&["a"])), ids(&["a"]));
    }

    #[test]
    fn a_window_that_left_long_before_does_not_count() {
        let (dp3, dp1) = (plain("DP-3"), plain("DP-1"));
        let mut map = WindowMap::default();
        see(&mut map, "a=DP-3", &[&dp3, &dp1], 0);
        see(&mut map, "a=DP-1", &[&dp3, &dp1], 300);
        // DP-3 vanishes 5 s after the window left it: far outside RACE_WINDOW.
        assert_eq!(map.output_gone(&dp3, at(5_300)), 0);
        assert!(map.output_back(&dp3, &ids(&["a"])).is_empty());
    }

    #[test]
    fn a_different_monitor_on_the_same_plug_gets_nothing_back() {
        let dell = dell("DP-3", "111");
        let lg = identity("DP-3", "LG", "27UP850", Some("222"));
        let dp1 = plain("DP-1");
        let mut map = WindowMap::default();
        see(&mut map, "a=DP-3", &[&dell, &dp1], 0);
        assert_eq!(map.output_gone(&dell, at(1_000)), 1);
        see(&mut map, "a=DP-1", &[&dp1], 1_100);
        assert!(map.output_back(&lg, &ids(&["a"])).is_empty());
        // The original monitor, when it does return, still finds its window kept.
        assert_eq!(map.output_back(&dell, &ids(&["a"])), ids(&["a"]));
    }

    #[test]
    fn a_returned_window_is_handed_out_once() {
        let (dp3, dp1) = (plain("DP-3"), plain("DP-1"));
        let mut map = WindowMap::default();
        see(&mut map, "a=DP-3", &[&dp3, &dp1], 0);
        assert_eq!(map.output_gone(&dp3, at(1_000)), 1);
        // A flapping monitor: it returns for a moment and goes again before the guard looks at it.
        // "b" lands on DP-3 and the output vanishes a second time: the new list joins the old one.
        see(&mut map, "a=DP-1 b=DP-3", &[&dp3, &dp1], 1_200);
        assert_eq!(map.output_gone(&dp3, at(1_500)), 1);
        assert_eq!(map.output_back(&dp3, &ids(&["a", "b"])), ids(&["a", "b"]));
        assert!(map.output_back(&dp3, &ids(&["a", "b"])).is_empty());
    }

    #[test]
    fn a_closed_window_is_not_returned() {
        let (dp3, dp1) = (plain("DP-3"), plain("DP-1"));
        let mut map = WindowMap::default();
        see(&mut map, "a=DP-3 b=DP-3 c=DP-3", &[&dp3, &dp1], 0);
        assert_eq!(map.output_gone(&dp3, at(1_000)), 3);
        // "a" is closed (and forgotten), "c" is gone from the existing list without being forgotten.
        map.forget("a");
        assert_eq!(map.output_back(&dp3, &ids(&["b"])), ids(&["b"]));
        assert!(map.output_back(&dp3, &ids(&["a", "b", "c"])).is_empty());
    }

    #[test]
    fn another_sessions_map_is_discarded() {
        let dp3 = plain("DP-3");
        let mut map = WindowMap::default();
        see(&mut map, "a=DP-3", &[&dp3], 0);
        let json = save(&map, "k1");
        let mut same = load(&json, "k1");
        assert_eq!(same.output_gone(&dp3, at(100)), 1);
        let mut other = load(&json, "k2");
        assert_eq!(other.output_gone(&dp3, at(100)), 0);
        let mut garbage = load("garbage", "k1");
        assert_eq!(garbage.output_gone(&dp3, at(100)), 0);
        // A new login (another socket mtime or session id) gets another key.
        let k = session_key(at(0), "c2");
        assert_eq!(k, session_key(at(0), "c2"));
        assert_ne!(k, session_key(at(1), "c2"));
        assert_ne!(k, session_key(at(0), "c3"));
        assert!(k.starts_with("c2:"));
        assert!(session_key(UNIX_EPOCH - Duration::from_secs(5), "c2").starts_with("c2:0."));
    }

    #[test]
    fn the_serial_comes_from_bytes_12_to_16() {
        let mut block = [0u8; 128];
        block[12..16].copy_from_slice(&[0x78, 0x56, 0x34, 0x12]);
        assert_eq!(parse_edid_serial(&block), Some("12345678".to_string()));
        assert_eq!(parse_edid_serial(&[0u8; 128]), None);
        assert_eq!(parse_edid_serial(&[0u8; 15]), None);
        assert_eq!(parse_edid_serial(&[]), None);
        let mut small = [0u8; 16];
        small[12] = 0x0A;
        assert_eq!(parse_edid_serial(&small), Some("0000000A".to_string()));
    }
}
