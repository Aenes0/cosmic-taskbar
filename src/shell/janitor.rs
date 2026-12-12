// SPDX-License-Identifier: GPL-3.0-only

//! The janitor: keeps the cache folders the shell's parts fill within their caps.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::central::notifications::service::{TOAST_THUMBS_DIR, TOAST_THUMBS_KEEP};
use crate::shared::cache_cap;
use crate::shell::icons::{self, ICONS_MAX_BYTES};
use crate::shell::supervisor::Stop;

/// The most the covers' cache may hold.
pub const COVERS_MAX_BYTES: u64 = 16 * 1024 * 1024;
/// How long a cover is kept.
pub const COVERS_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 3600);
/// How often the janitor sweeps (besides the sweep at the start).
pub const EVERY: Duration = Duration::from_secs(6 * 3600);

/// The most one toast picture is expected to weigh.
const TOAST_THUMB_BYTES: u64 = 256 * 1024;
/// The most the toast pictures' cache may hold: what the Central keeps, at the most each.
pub const TOAST_THUMBS_MAX_BYTES: u64 = TOAST_THUMBS_KEEP as u64 * TOAST_THUMB_BYTES;
/// How long a toast picture is kept.
pub const TOAST_THUMBS_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 3600);

/// Folder of the covers, under the Central's cache folder; `central/media.rs` writes into it, so it
/// names the folder through this constant.
pub const COVERS_DIR: &str = "covers";
/// How often the wait for the next sweep looks at the stop signal.
const STOP_POLL: Duration = Duration::from_millis(250);

/// A folder and the caps it must fit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub dir: PathBuf,
    pub max_bytes: u64,
    pub max_age: Duration,
}

/// The icons' folder. It has no age cap: `icons::ensure` renews the date of a file it reuses, but
/// only when asked, and the shell and each applet ask once per icon and keep the path (a missing
/// file is remembered as a missing icon), so an icon in use can sit untouched for as long as the
/// session lasts and an age cap would delete it. The byte cap discards the oldest first.
fn icons_target(icons_dir: &Path) -> Target {
    Target {
        dir: icons_dir.to_path_buf(),
        max_bytes: ICONS_MAX_BYTES,
        max_age: Duration::MAX,
    }
}

/// The folders the janitor looks after, and nothing else: the covers and the toast pictures under
/// `<cache>/<Central app id>`, and the icons' folder.
pub fn targets(cache: &Path, icons_dir: &Path) -> Vec<Target> {
    let mut folders = cache_targets(cache);
    folders.push(icons_target(icons_dir));
    folders
}

/// The folders under the cache directory: the covers and the toast pictures.
fn cache_targets(cache: &Path) -> Vec<Target> {
    let app = cache.join(crate::central::APP_ID);
    vec![
        Target {
            dir: app.join(COVERS_DIR),
            max_bytes: COVERS_MAX_BYTES,
            max_age: COVERS_MAX_AGE,
        },
        Target {
            dir: app.join(TOAST_THUMBS_DIR),
            max_bytes: TOAST_THUMBS_MAX_BYTES,
            max_age: TOAST_THUMBS_MAX_AGE,
        },
    ]
}

/// `XDG_CACHE_HOME` when it is set and not empty, else `$HOME/.cache`.
fn cache_dir() -> Option<PathBuf> {
    match std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => Some(PathBuf::from(dir)),
        None => Some(PathBuf::from(std::env::var_os("HOME")?).join(".cache")),
    }
}

/// Trims every folder to its caps; one that fails is said and the rest go on. Returns the files and
/// the bytes removed in all.
pub fn sweep(targets: &[Target]) -> (usize, u64) {
    let (mut files, mut bytes) = (0usize, 0u64);
    for target in targets {
        match cache_cap::enforce(&target.dir, target.max_bytes, target.max_age) {
            Ok((count, size)) => {
                if count > 0 {
                    tracing::info!("janitor: {} lost {count} files, {size} bytes", target.dir.display());
                }
                files += count;
                bytes = bytes.saturating_add(size);
            }
            Err(err) => tracing::warn!("janitor: cannot trim {}: {err}", target.dir.display()),
        }
    }
    (files, bytes)
}

/// Sleeps up to `total`, in short slices; false when a stop was requested meanwhile.
fn wait(stop: &Stop, total: Duration) -> bool {
    let deadline = Instant::now() + total;
    while !stop.requested() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        std::thread::sleep(left.min(STOP_POLL));
    }
    false
}

/// Supervised service "janitor": at start and every `EVERY`, trims the covers' cache
/// (`~/.cache/io.github.Aenes0.CosmicCentral/covers`), the toast pictures' and the icons' folder to
/// their caps. There is no pixmap cache of the tray on disk, so there is nothing of it to trim.
/// Never fails: what goes wrong is said and the next sweep tries again.
pub fn service(stop: Stop) -> Result<(), String> {
    loop {
        if stop.requested() {
            return Ok(());
        }
        let icons_dir = icons::dir();
        if let Err(err) = &icons_dir {
            tracing::warn!(%err, "janitor: no private icons folder, the icons are not trimmed");
        }
        let folders = match (cache_dir(), icons_dir) {
            (Some(cache), Ok(icons_dir)) => targets(&cache, &icons_dir),
            (Some(cache), Err(_)) => cache_targets(&cache),
            (None, Ok(icons_dir)) => {
                tracing::warn!("janitor: no cache directory, only the icons are trimmed");
                vec![icons_target(&icons_dir)]
            }
            (None, Err(_)) => {
                tracing::warn!("janitor: no cache directory and no icons folder, nothing to trim");
                Vec::new()
            }
        };
        sweep(&folders);
        if !wait(&stop, EVERY) {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime};

    const DAY: Duration = Duration::from_secs(24 * 3600);

    /// A fresh temporary directory, removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("janitor_{}_{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_file(dir: &Path, name: &str, bytes: usize, age: Duration) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, vec![b'x'; bytes]).unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_modified(SystemTime::now() - age).unwrap();
        path
    }

    #[test]
    fn the_janitor_looks_only_at_its_own_folders() {
        let cache = Path::new("/somewhere/cache");
        let icons = Path::new("/somewhere/run/icons");
        let app = cache.join(crate::central::APP_ID);
        let found = targets(cache, icons);
        let expected = [
            Target { dir: app.join("covers"), max_bytes: COVERS_MAX_BYTES, max_age: COVERS_MAX_AGE },
            Target {
                dir: app.join(crate::central::notifications::service::TOAST_THUMBS_DIR),
                max_bytes: TOAST_THUMBS_MAX_BYTES,
                max_age: 30 * DAY,
            },
            Target {
                dir: icons.to_path_buf(),
                max_bytes: crate::shell::icons::ICONS_MAX_BYTES,
                max_age: Duration::MAX,
            },
        ];
        assert_eq!(found, expected);
        assert_eq!(TOAST_THUMBS_MAX_BYTES, 32 * 256 * 1024);
        for target in &found {
            assert!(target.dir.starts_with(cache) || target.dir.starts_with(icons));
        }
    }

    #[test]
    fn a_sweep_trims_each_folder_to_its_cap() {
        let scratch = Scratch::new("sweep");
        let sized = scratch.path().join("sized");
        let aged = scratch.path().join("aged");
        let linked = scratch.path().join("linked");
        for dir in [&sized, &aged] {
            std::fs::create_dir(dir).unwrap();
        }
        std::os::unix::fs::symlink(&sized, &linked).unwrap();

        let hour = Duration::from_secs(3600);
        write_file(&sized, "oldest", 60, 3 * hour);
        write_file(&sized, "middle", 60, 2 * hour);
        let newest = write_file(&sized, "newest", 60, hour);
        let stale = write_file(&aged, "stale", 10, 40 * DAY);
        let young = write_file(&aged, "young", 10, DAY);

        let targets = [
            Target { dir: sized.clone(), max_bytes: 100, max_age: Duration::MAX },
            Target { dir: aged.clone(), max_bytes: u64::MAX, max_age: 30 * DAY },
            // Refused (a symlink) and missing: said and skipped, the sweep goes on.
            Target { dir: linked, max_bytes: 0, max_age: Duration::ZERO },
            Target { dir: scratch.path().join("nowhere"), max_bytes: 0, max_age: Duration::ZERO },
        ];
        assert_eq!(sweep(&targets), (3, 130));

        assert_eq!(std::fs::read_dir(&sized).unwrap().count(), 1);
        assert!(newest.exists());
        assert!(!stale.exists());
        assert!(young.exists());
    }
}
