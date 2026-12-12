// Copyright 2023 System76 <info@system76.com>, 2026 Aenes0
// SPDX-License-Identifier: GPL-3.0-only

//! Capture scheduling and the thumbnail store of the shell.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use cosmic::widget::image::Handle;

use crate::shared::preview_card::Picture;

/// How often a shown window is captured again.
pub const REFRESH: Duration = Duration::from_secs(1);

/// Most bytes of pixels the store keeps.
pub const THUMBS_MAX_BYTES: usize = 64 * 1024 * 1024;

/// Decides which windows to capture and when; it never queues one twice.
///
/// A window stays "in flight" from the moment it is handed out until its
/// answer arrives, even when it is hidden meanwhile, so a slow capture can
/// never pile up a second job for the same window.
pub struct Scheduler<Id> {
    visible: HashSet<Id>,
    in_flight: HashSet<Id>,
    last: HashMap<Id, Instant>,
    generation: u64,
}

impl<Id: Eq + Hash + Clone> Default for Scheduler<Id> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Id: Eq + Hash + Clone> Scheduler<Id> {
    pub fn new() -> Self {
        Self {
            visible: HashSet::new(),
            in_flight: HashSet::new(),
            last: HashMap::new(),
            generation: 0,
        }
    }

    /// What shows now; returns the ids to capture at once (never one already
    /// queued or in flight).
    pub fn show(&mut self, ids: &[Id], now: Instant) -> Vec<Id> {
        self.visible = ids.iter().cloned().collect();
        // An entry older than REFRESH says the same as no entry.
        let (visible, in_flight) = (&self.visible, &self.in_flight);
        self.last.retain(|id, at| {
            visible.contains(id)
                || in_flight.contains(id)
                || now.saturating_duration_since(*at) < REFRESH
        });
        let mut due = Vec::new();
        let mut seen = HashSet::new();
        for id in ids {
            if seen.insert(id) && self.is_due(id, now) {
                self.mark(id, now);
                due.push(id.clone());
            }
        }
        due
    }

    /// Nothing shows: every pending answer becomes stale.
    pub fn hide(&mut self) {
        self.visible.clear();
        self.generation += 1;
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The worker's gate: a job for a window no longer shown costs nothing.
    pub fn is_wanted(&self, id: &Id) -> bool {
        self.visible.contains(id)
    }

    /// An answer arrived; `false` means it is stale and the picture is dropped.
    pub fn done(&mut self, id: &Id, generation: u64) -> bool {
        self.in_flight.remove(id);
        generation == self.generation && self.is_wanted(id)
    }

    /// Shown windows not in flight whose last capture is `REFRESH` old or more.
    pub fn tick(&mut self, now: Instant) -> Vec<Id> {
        let due: Vec<Id> = self
            .visible
            .iter()
            .filter(|id| self.is_due(id, now))
            .cloned()
            .collect();
        for id in &due {
            self.mark(id, now);
        }
        due
    }

    fn is_due(&self, id: &Id, now: Instant) -> bool {
        !self.in_flight.contains(id)
            && self
                .last
                .get(id)
                .is_none_or(|at| now.saturating_duration_since(*at) >= REFRESH)
    }

    fn mark(&mut self, id: &Id, now: Instant) {
        self.in_flight.insert(id.clone());
        self.last.insert(id.clone(), now);
    }
}

/// One stored picture and what is needed to tell whether it changed.
struct Thumb {
    picture: Picture,
    hash: u64,
    bytes: usize,
}

/// Window pictures by id, capped in bytes; the oldest go first.
pub struct ThumbStore {
    thumbs: HashMap<String, Thumb>,
    /// Ids from the oldest insert or replacement to the newest.
    order: VecDeque<String>,
    bytes: usize,
}

impl Default for ThumbStore {
    fn default() -> Self {
        Self::new()
    }
}

fn content_hash(w: u32, h: u32, rgba: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    w.hash(&mut hasher);
    h.hash(&mut hasher);
    rgba.hash(&mut hasher);
    hasher.finish()
}

impl ThumbStore {
    pub fn new() -> Self {
        Self {
            thumbs: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
        }
    }

    /// Same size and same pixels as what is there: keeps the handle (no new
    /// texture) and returns `false`. Returns `true` when it stored a picture.
    pub fn put(&mut self, id: &str, w: u32, h: u32, rgba: Vec<u8>) -> bool {
        let bytes = u64::from(w)
            .checked_mul(u64::from(h))
            .and_then(|px| px.checked_mul(4))
            .and_then(|n| usize::try_from(n).ok());
        let Some(bytes) = bytes.filter(|n| *n == rgba.len()) else {
            tracing::debug!(
                "thumbnail of {id}: {w}x{h} does not match {} bytes",
                rgba.len()
            );
            return false;
        };
        if bytes > THUMBS_MAX_BYTES {
            tracing::debug!("thumbnail of {id}: {bytes} bytes is above the cap, not kept");
            return false;
        }
        let hash = content_hash(w, h, &rgba);
        if self.thumbs.get(id).is_some_and(|t| t.hash == hash) {
            return false;
        }
        self.remove(id);
        let picture = (Handle::from_rgba(w, h, rgba), w, h);
        self.thumbs.insert(
            id.to_string(),
            Thumb {
                picture,
                hash,
                bytes,
            },
        );
        self.order.push_back(id.to_string());
        self.bytes += bytes;
        while self.bytes > THUMBS_MAX_BYTES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(t) = self.thumbs.remove(&oldest) {
                self.bytes -= t.bytes;
            }
        }
        true
    }

    pub fn get(&self, id: &str) -> Option<&Picture> {
        self.thumbs.get(id).map(|t| &t.picture)
    }

    /// Drops every picture whose id `alive` rejects.
    pub fn retain(&mut self, alive: impl Fn(&str) -> bool) {
        let gone: Vec<String> = self
            .thumbs
            .keys()
            .filter(|id| !alive(id))
            .cloned()
            .collect();
        for id in gone {
            self.remove(&id);
        }
    }

    /// Bytes of pixels kept; never above `THUMBS_MAX_BYTES`.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    fn remove(&mut self, id: &str) {
        if let Some(t) = self.thumbs.remove(id) {
            self.bytes -= t.bytes;
            self.order.retain(|k| k != id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t0() -> Instant {
        Instant::now()
    }

    fn px(n: u8, w: u32, h: u32) -> Vec<u8> {
        vec![n; (w * h * 4) as usize]
    }

    #[test]
    fn a_window_already_queued_is_not_queued_again() {
        let mut s = Scheduler::new();
        let now = t0();
        assert_eq!(s.show(&["a", "b"], now), vec!["a", "b"]);
        assert_eq!(s.show(&["a", "b", "c"], now), vec!["c"]);
    }

    #[test]
    fn nothing_is_captured_again_before_a_second_passes() {
        let mut s = Scheduler::new();
        let now = t0();
        assert_eq!(s.show(&["a"], now), vec!["a"]);
        assert!(s.done(&"a", s.generation()));
        assert!(s.tick(now + Duration::from_millis(500)).is_empty());
        assert_eq!(s.tick(now + REFRESH), vec!["a"]);
    }

    #[test]
    fn a_window_in_flight_is_not_refreshed() {
        let mut s = Scheduler::new();
        let now = t0();
        assert_eq!(s.show(&["a"], now), vec!["a"]);
        assert!(s.tick(now + Duration::from_secs(5)).is_empty());
        assert!(s.done(&"a", s.generation()));
        assert_eq!(s.tick(now + Duration::from_secs(5)), vec!["a"]);
    }

    #[test]
    fn hiding_makes_every_pending_answer_stale() {
        let mut s = Scheduler::new();
        let now = t0();
        s.show(&["a"], now);
        let g = s.generation();
        s.hide();
        assert!(!s.done(&"a", g));
        assert!(!s.is_wanted(&"a"));
        assert!(s.generation() > g);
    }

    #[test]
    fn hidden_nothing_ticks() {
        let mut s = Scheduler::new();
        let now = t0();
        s.show(&["a"], now);
        s.done(&"a", s.generation());
        s.hide();
        assert!(s.tick(now + Duration::from_secs(10)).is_empty());
    }

    #[test]
    fn a_slow_capture_never_piles_up_jobs() {
        let mut s = Scheduler::new();
        let t = t0();
        assert_eq!(s.show(&["a"], t), vec!["a"]);
        for k in 1..=20u32 {
            let at = t + Duration::from_secs(u64::from(k));
            s.hide();
            assert!(s.show(&["a"], at).is_empty());
            assert!(s.tick(at + Duration::from_millis(500)).is_empty());
        }
        let _ = s.done(&"a", s.generation());
        let later = t + Duration::from_secs(22);
        assert_eq!(s.tick(later), vec!["a"]);
    }

    #[test]
    fn the_same_picture_keeps_its_handle() {
        let mut st = ThumbStore::new();
        assert!(st.put("a", 2, 2, px(1, 2, 2)));
        let id = st.get("a").map(|p| p.0.id()).expect("stored");
        assert!(!st.put("a", 2, 2, px(1, 2, 2)));
        assert_eq!(st.get("a").map(|p| p.0.id()), Some(id));
        assert_eq!(st.bytes(), 16);
    }

    #[test]
    fn a_changed_picture_or_size_replaces_it() {
        let mut st = ThumbStore::new();
        assert!(st.put("a", 2, 2, px(1, 2, 2)));
        let id = st.get("a").map(|p| p.0.id()).expect("stored");
        assert!(st.put("a", 2, 2, px(9, 2, 2)));
        let id2 = st.get("a").map(|p| p.0.id()).expect("stored");
        assert_ne!(id, id2);
        assert!(st.put("a", 4, 1, px(9, 4, 1)));
        assert_eq!(st.get("a").map(|p| (p.1, p.2)), Some((4, 1)));
        assert_eq!(st.bytes(), 16);
        st.retain(|k| k != "a");
        assert!(st.get("a").is_none());
        assert_eq!(st.bytes(), 0);
    }

    #[test]
    fn the_store_never_grows_past_its_cap() {
        let mut st = ThumbStore::new();
        // 1024 x 1024 x 4 = 4 MiB each; 20 of them is 80 MiB > 64 MiB.
        for n in 0..20u8 {
            assert!(st.put(&format!("w{n}"), 1024, 1024, px(n, 1024, 1024)));
            assert!(st.bytes() <= THUMBS_MAX_BYTES);
        }
        assert!(st.get("w19").is_some());
        assert!(st.get("w0").is_none());
        assert_eq!(st.bytes(), THUMBS_MAX_BYTES);
        // One picture alone above the cap never enters (4096 x 4097 x 4 bytes).
        assert!(!st.put("big", 4096, 4097, px(3, 4096, 4097)));
        assert!(st.get("big").is_none());
        assert!(st.get("w19").is_some());
        assert!(st.bytes() <= THUMBS_MAX_BYTES);
    }
}
