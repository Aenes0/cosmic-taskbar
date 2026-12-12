//! Icon-related parts of loading the apps: the pre-rasters kept per app and
//! the signature that tells when the apps (or the icon theme) changed.

use super::*;
use std::sync::Mutex;

/// The application folders' times, and their subfolders': a file added,
/// removed or renamed in one changes it.
// Only the shell's apps service calls it now, and that service is not registered yet (Task 33b2).
#[allow(dead_code)]
pub(crate) fn apps_signature() -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let stamp = |path: &Path, hasher: &mut std::collections::hash_map::DefaultHasher| {
        if let Ok(modified) = std::fs::metadata(path).and_then(|m| m.modified()) {
            path.hash(hasher);
            modified.hash(hasher);
        }
    };
    for dir in fde::default_paths() {
        stamp(&dir, &mut hasher);
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    stamp(&entry.path(), &mut hasher);
                }
            }
        }
    }
    signature_with_theme(hasher.finish(), &cosmic::icon_theme::default())
}

/// A number that changes with the icon theme, for the shell's icon cache keys.
pub(crate) fn theme_signature() -> u64 {
    signature_with_theme(0, &cosmic::icon_theme::default())
}

/// The languages names are read in, as the menu reads them (for the shell's app index).
pub(crate) fn desktop_locales() -> Vec<String> {
    load::locales()
}

/// A desktop entry read as the menu reads it, also the ones the crate's reader refuses.
pub(crate) fn read_desktop_entry(path: &Path, locales: &[String]) -> Result<fde::DesktopEntry, String> {
    desktop_entry::read(path, locales)
}

/// The 41 and 28 px rasters of an icon, as the renderers draw it at scale 1 (the menu's logical
/// pixels are device pixels there): made here, off the UI thread, so the first frame copies them
/// instead of decoding the PNG or the SVG. An icon that cannot be matched to the pixel gets none
/// and draws as its handle.
pub(super) fn rasters_for(icon: &icon::Handle) -> AppRasters {
    AppRasters {
        big: icon_raster::prerender(icon, px(36.0)),
        small: icon_raster::prerender(icon, px(24.0)),
    }
}

/// The icons of the recent files, looked up in the theme by the pool, by the icon theme and the
/// names a file lists them under (a new theme finds nothing here and is looked up again): the UI
/// thread only takes them from here.
static FILE_ICONS: Mutex<Option<HashMap<String, icon::Handle>>> = Mutex::new(None);

#[cfg(test)]
thread_local! {
    /// Lookups the UI thread (the test's own) had to make for lack of a prepared icon.
    static UI_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn names_key(theme: u64, names: &[&str]) -> String {
    format!("{theme:016x}\0{}", names.join("\0"))
}

fn file_icons() -> std::sync::MutexGuard<'static, Option<HashMap<String, icon::Handle>>> {
    FILE_ICONS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Looks up, off the UI thread, the icons the recent files show, and drops the ones no recent file
/// wants any more.
pub(super) fn prepare_file_icons(recents: &[RecentFile], resolve: impl Fn(&[&str]) -> icon::Handle) {
    let theme = theme_signature();
    let mut next = HashMap::new();
    for file in recents {
        let names: Vec<&str> = file.icons.iter().map(String::as_str).collect();
        if names.is_empty() {
            continue;
        }
        let key = names_key(theme, &names);
        if next.contains_key(&key) {
            continue;
        }
        let known = file_icons().as_ref().and_then(|map| map.get(&key).cloned());
        next.insert(key, known.unwrap_or_else(|| resolve(&names)));
    }
    *file_icons() = Some(next);
}

/// The icon of a recent file: the one the pool prepared, or (it was not listed through
/// `prepare_file_icons`) a lookup here.
pub(super) fn file_icon(names: &[&str]) -> icon::Handle {
    let prepared = file_icons().as_ref().and_then(|map| map.get(&names_key(theme_signature(), names)).cloned());
    prepared.unwrap_or_else(|| {
        #[cfg(test)]
        UI_LOOKUPS.with(|count| count.set(count.get() + 1));
        named_icon(names)
    })
}

/// How many icons the UI thread of this test looked up itself.
#[cfg(test)]
pub(super) fn ui_file_icon_lookups() -> usize {
    UI_LOOKUPS.with(std::cell::Cell::get)
}

/// Forgets what the pool prepared.
#[cfg(test)]
pub(super) fn forget_file_icons() {
    *file_icons() = None;
}

/// Folds the icon theme into the apps signature: a new theme reloads the handles.
fn signature_with_theme(base: u64, theme: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    base.hash(&mut hasher);
    theme.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use load::tests::entry;

    fn square_svg() -> icon::Handle {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64"><circle cx="32" cy="32" r="26" fill="#e53935"/></svg>"##;
        icon::from_svg_bytes(svg.as_bytes().to_vec())
    }

    /// The image id a handle draws with: two handles share it only if one is a clone.
    fn hid(h: &icon::Handle) -> String {
        match &h.data {
            icon::Data::Svg(svg) => format!("{:?}", svg.id()),
            icon::Data::Image(image) => format!("{:?}", image.id()),
        }
    }

    #[test]
    fn icon_at_picks_the_raster_of_its_size_only() {
        let (big, small) = (square_svg(), square_svg());
        let mut app = entry("a", None);
        app.rasters = AppRasters { big: Some(big.clone()), small: Some(small.clone()) };
        assert_eq!(hid(&app.icon_at(41)), hid(&big));
        assert_eq!(hid(&app.icon_at(28)), hid(&small));
        assert_eq!(hid(&app.icon_at(37)), hid(&app.icon));
        let plain = entry("b", None);
        assert_eq!(hid(&plain.icon_at(41)), hid(&plain.icon));
    }

    #[test]
    fn rasters_for_an_svg_fill_both_sizes() {
        let r = rasters_for(&square_svg());
        assert!(r.big.is_some() && r.small.is_some());
    }

    #[test]
    fn rasters_for_a_symbol_stay_empty() {
        let r = rasters_for(&square_svg().symbolic(true));
        assert!(r.big.is_none() && r.small.is_none());
    }

    #[test]
    fn a_prepared_file_icon_is_found_by_its_theme_and_names_only() {
        let key = names_key(1, &["text-x-generic", "application-octet-stream"]);
        assert_eq!(key, names_key(1, &["text-x-generic", "application-octet-stream"]));
        assert_ne!(key, names_key(2, &["text-x-generic", "application-octet-stream"]));
        assert_ne!(key, names_key(1, &["application-octet-stream", "text-x-generic"]));
        assert_ne!(names_key(1, &["a", "bc"]), names_key(1, &["ab", "c"]));
    }

    #[test]
    fn signature_changes_with_the_icon_theme_only() {
        assert_ne!(signature_with_theme(7, "Cosmic"), signature_with_theme(7, "Adwaita"));
        assert_eq!(signature_with_theme(7, "Cosmic"), signature_with_theme(7, "Cosmic"));
    }
}
