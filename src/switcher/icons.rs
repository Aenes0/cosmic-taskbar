// SPDX-License-Identifier: GPL-3.0-only

//! Cached icon lookup for open windows, kept out of `view()`. The apps come from the shell's
//! index; this part scans no `.desktop` file of its own.

use std::collections::HashMap;

use cosmic::{
    desktop::{IconSourceExt, fde},
    widget::icon,
};

use crate::shell::apps::AppIndex;

/// Resolves Wayland `app_id`s to cached `icon::Handle`s through the shell's app index.
pub struct IconResolver {
    cache: HashMap<String, icon::Handle>,
    fallback: icon::Handle,
    /// The `rev` of the index the cache was made from; a new one empties the cache.
    rev: Option<u64>,
}

impl Default for IconResolver {
    fn default() -> Self {
        Self::new()
    }
}

impl IconResolver {
    pub fn new() -> Self {
        Self {
            cache: HashMap::new(),
            fallback: named_fallback(&["application-default", "application-x-executable"]),
            rev: None,
        }
    }

    /// Ensures icons are cached for every `app_id` in `app_ids`, from the shell's app index
    /// (call in `update`, on a real event, never in `view`).
    pub fn ensure_all<'a>(&mut self, app_ids: impl IntoIterator<Item = &'a str>) {
        let index = crate::shell::state::get().apps.borrow();
        self.ensure_all_in(&index, app_ids);
    }

    /// `ensure_all` against a given index.
    fn ensure_all_in<'a>(&mut self, index: &AppIndex, app_ids: impl IntoIterator<Item = &'a str>) {
        if self.rev != Some(index.rev) {
            self.cache.clear();
            self.rev = Some(index.rev);
        }
        for app_id in app_ids {
            if app_id.is_empty() || self.cache.contains_key(app_id) {
                continue;
            }
            let handle = resolve_uncached(index, app_id);
            self.cache.insert(app_id.to_owned(), handle);
        }
    }

    /// Cheap lookup safe to call in `view()`.
    pub fn get(&self, app_id: &str) -> icon::Handle {
        self.cache
            .get(app_id)
            .cloned()
            .unwrap_or_else(|| self.fallback.clone())
    }
}

fn resolve_uncached(index: &AppIndex, app_id: &str) -> icon::Handle {
    match index.for_window(app_id) {
        Some(entry) => fde::IconSource::from_unknown(&entry.icon).as_cosmic_icon(),
        None => named_fallback(&[app_id, "application-default", "application-x-executable"]),
    }
}

fn named_fallback(names: &[&str]) -> icon::Handle {
    icon::from_name(names[0])
        .size(64)
        .fallback(Some(icon::IconFallback::Names(
            names[1..].iter().map(|n| (*n).to_owned().into()).collect(),
        )))
        .handle()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use crate::shell::apps::AppEntry;

    use super::*;

    fn index(rev: u64, ids: &[&str]) -> AppIndex {
        let entries = ids
            .iter()
            .map(|id| AppEntry {
                id: (*id).to_owned(),
                name: (*id).to_owned(),
                icon: (*id).to_owned(),
                exec: None,
                terminal: false,
                actions: Vec::new(),
                wm_class: None,
                path: PathBuf::new(),
                prefers_discrete_gpu: false,
            })
            .collect();
        AppIndex {
            rev,
            entries: Arc::new(entries),
        }
    }

    #[test]
    fn icons_are_cached_by_app_id_and_empty_ids_are_skipped() {
        let mut icons = IconResolver::new();
        let apps = index(1, &["org.mozilla.firefox"]);
        icons.ensure_all_in(&apps, ["firefox", "unknown-app", "", "firefox"]);
        assert_eq!(icons.cache.len(), 2);
        assert!(icons.cache.contains_key("firefox"));
        assert!(icons.cache.contains_key("unknown-app"));
    }

    #[test]
    fn a_new_index_revision_empties_the_cache() {
        let mut icons = IconResolver::new();
        icons.ensure_all_in(&index(1, &["a", "b"]), ["a", "b"]);
        assert_eq!(icons.cache.len(), 2);
        // Same revision: what is cached stays.
        icons.ensure_all_in(&index(1, &["a", "b"]), ["a"]);
        assert_eq!(icons.cache.len(), 2);
        // A new revision: only what is asked again comes back.
        icons.ensure_all_in(&index(2, &["a", "b"]), ["a"]);
        assert_eq!(icons.cache.len(), 1);
        assert!(icons.cache.contains_key("a"));
    }
}
