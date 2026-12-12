// SPDX-License-Identifier: GPL-3.0-only

//! App icons rasterized once, in the background, into small files the applets only read.
//!
//! The shell resolves an icon (a theme name or a file) and draws it at a size with the same
//! steps the menu's CPU renderer uses (`icon_raster`), then keeps the pixels in
//! `$XDG_RUNTIME_DIR/cosmic-taskbar/icons/<key>.cti` (a private per-uid folder under the temp dir
//! when there is no runtime dir). An applet gets an [`IconRef`] and loads the
//! file: no SVG parsing, no theme lookup and no resampling in the process that draws the bar.
//!
//! File layout (`.cti`): `b"CTI1"`, width and height as little-endian `u16`, then `width * height`
//! straight RGBA pixels. A file is written to a temporary name and renamed, so a reader never sees
//! one half written.

use super::activation::runtime_base;
use crate::start::menu::icon_raster::prerender_pixels;
use crate::start::menu::load_icons::theme_signature;
use cosmic::desktop::{IconSourceExt, fde};
use cosmic::widget::image::Handle;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

/// The most the icon folder may hold; the janitor (Task 41) trims it, nothing here does.
pub const ICONS_MAX_BYTES: u64 = 32 * 1024 * 1024;

/// The first bytes of every icon file.
const MAGIC: &[u8; 4] = b"CTI1";
/// Magic, width and height.
const HEADER_BYTES: usize = 8;
/// Folder holding the icon files, under the shell's runtime directory.
const DIR_NAME: &str = "icons";
/// Extension of an icon file.
const EXTENSION: &str = "cti";
/// FNV-1a 64-bit constants: a hash that does not change between builds, so the file names the
/// shell wrote are the names an applet of the same build asks for.
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// An icon file and the size it was drawn for.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct IconRef {
    pub path: PathBuf,
    pub px: u16,
}

/// `$XDG_RUNTIME_DIR/cosmic-taskbar/icons`; without a runtime dir, `icons` in the private per-uid
/// folder under the temp dir (`activation::runtime_base`). An error when no private folder can be had.
pub fn dir() -> std::io::Result<PathBuf> {
    Ok(runtime_base()?.join(DIR_NAME))
}

fn fnv(hash: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(hash, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(FNV_PRIME)
    })
}

/// The file name of an icon at a size under an icon theme: 16 hex digits, "-", the size, ".cti".
pub fn key(icon: &str, px: u16, theme_signature: u64) -> String {
    let mut hash = fnv(FNV_OFFSET, icon.as_bytes());
    hash = fnv(hash, &[0]);
    hash = fnv(hash, &px.to_le_bytes());
    hash = fnv(hash, &theme_signature.to_le_bytes());
    format!("{hash:016x}-{px}.{EXTENSION}")
}

/// The bytes of an icon file for `w` x `h` straight RGBA pixels.
pub fn encode(w: u16, h: u16, rgba: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(HEADER_BYTES + rgba.len());
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&w.to_le_bytes());
    bytes.extend_from_slice(&h.to_le_bytes());
    bytes.extend_from_slice(rgba);
    bytes
}

/// Width, height and pixels of an icon file; None unless the magic is right, both sides are not
/// zero and the length is exactly `8 + w * h * 4`.
pub fn decode(bytes: &[u8]) -> Option<(u16, u16, &[u8])> {
    let (header, pixels) = bytes.split_at_checked(HEADER_BYTES)?;
    if &header[..4] != MAGIC {
        return None;
    }
    let w = u16::from_le_bytes([header[4], header[5]]);
    let h = u16::from_le_bytes([header[6], header[7]]);
    let expected = usize::from(w) * usize::from(h) * 4;
    (w > 0 && h > 0 && pixels.len() == expected).then_some((w, h, pixels))
}

/// Background only: resolves and rasterizes `icon` at `px` unless the file is already there.
/// `icon` is a file path (used as it is) or a name of the icon theme. None when the icon cannot
/// be drawn to the pixel as the widget would (see `icon_raster::prerender`: the stock path stays
/// the one that draws it) or when the file cannot be written (logged).
pub fn ensure(icon: &str, px: u16) -> Option<IconRef> {
    match dir() {
        Ok(dir) => ensure_in(&dir, icon, px),
        Err(err) => {
            tracing::warn!(icon, px, %err, "icons: no private folder for the icon files");
            None
        }
    }
}

fn ensure_in(dir: &Path, icon: &str, px: u16) -> Option<IconRef> {
    if icon.is_empty() || px == 0 {
        return None;
    }
    let path = dir.join(key(icon, px, theme_signature()));
    if path.is_file() {
        renew(&path);
        return Some(IconRef { path, px });
    }
    let handle = fde::IconSource::from_unknown(icon).as_cosmic_icon();
    let (w, h, pixels) = prerender_pixels(&handle, px)?;
    let (w, h) = (u16::try_from(w).ok()?, u16::try_from(h).ok()?);
    match write_atomically(dir, &path, &encode(w, h, &pixels)) {
        Ok(()) => Some(IconRef { path, px }),
        Err(err) => {
            tracing::warn!(icon, px, path = %path.display(), %err, "icons: cannot write the icon file");
            None
        }
    }
}

/// Marks a reused icon file as new: the janitor discards by the oldest date, and an icon in use
/// must not be the first to go. A failure is only logged; the icon is reused all the same.
fn renew(path: &Path) {
    let renewed = std::fs::File::options()
        .write(true)
        .open(path)
        .and_then(|file| file.set_modified(std::time::SystemTime::now()));
    if let Err(err) = renewed {
        tracing::debug!(path = %path.display(), %err, "icons: cannot renew the icon file's date");
    }
}

/// Writes `bytes` to a temporary file next to `path` and renames it over `path`; the folder is
/// created private (0700) when it is not there.
fn write_atomically(dir: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = dir.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = std::fs::write(&temp, bytes).and_then(|()| std::fs::rename(&temp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// Applet side: the file as an image handle. Every path is read once per process; one that cannot
/// be read or does not decode is remembered as missing (logged once). Does file I/O the first
/// time: call it outside `update()` and `view()`, on the loading side, and keep the handle.
pub fn load(icon: &IconRef) -> Option<Handle> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Option<Handle>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Mutex::default);
    let mut cache = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache
        .entry(icon.path.clone())
        .or_insert_with(|| read_handle(&icon.path))
        .clone()
}

fn read_handle(path: &Path) -> Option<Handle> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::warn!(path = %path.display(), %err, "icons: cannot read the icon file");
            return None;
        }
    };
    let Some((w, h, pixels)) = decode(&bytes) else {
        tracing::warn!(path = %path.display(), "icons: the icon file is not a valid CTI1 image");
        return None;
    };
    Some(Handle::from_rgba(
        u32::from(w),
        u32::from(h),
        pixels.to_vec(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, SystemTime};

    const SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64"><circle cx="32" cy="32" r="26" fill="#e53935"/></svg>"##;

    /// A unique, empty directory under the system temp dir, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("shell_icons_{}_{n}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn an_icon_file_survives_and_a_truncated_one_is_refused() {
        let bytes = encode(2, 1, &[1; 8]);
        assert_eq!(&bytes[..4], b"CTI1");
        assert_eq!(decode(&bytes), Some((2, 1, &[1u8; 8][..])));
        assert_eq!(decode(&bytes[..9]), None);
        assert_eq!(decode(&bytes[..4]), None);
        assert_eq!(decode(&[]), None);
        let mut longer = bytes.clone();
        longer.push(0);
        assert_eq!(decode(&longer), None);
        let mut other_magic = bytes.clone();
        other_magic[..4].copy_from_slice(b"XXXX");
        assert_eq!(decode(&other_magic), None);
        assert_eq!(
            decode(&encode(0, 3, &[])),
            None,
            "a zero side is not an image"
        );
    }

    #[test]
    fn the_key_changes_with_size_and_theme() {
        let base = key("firefox", 36, 7);
        assert_eq!(base, key("firefox", 36, 7));
        assert_ne!(base, key("firefox", 24, 7));
        assert_ne!(base, key("firefox", 36, 8));
        assert_ne!(base, key("chromium", 36, 7));
        let (hex, rest) = base.split_at(16);
        assert!(hex.bytes().all(|b| b.is_ascii_hexdigit()), "{base}");
        assert_eq!(rest, "-36.cti");
    }

    #[test]
    fn asking_twice_rasterizes_once_and_renews_the_date() {
        let temp = TempDir::new();
        let svg = temp.0.join("fixture.svg");
        std::fs::write(&svg, SVG).expect("write the fixture");
        let cache = temp.0.join("cache");
        let icon = svg.to_str().expect("utf-8 path");

        let first = ensure_in(&cache, icon, 36).expect("the fixture rasterizes at 36 px");
        assert_eq!(first.px, 36);
        assert!(first.path.starts_with(&cache));
        let bytes = std::fs::read(&first.path).expect("the cache file");
        let (w, h, pixels) = decode(&bytes).expect("a valid cache file");
        assert_eq!((w, h, pixels.len()), (36, 36, 36 * 36 * 4));
        assert!(
            pixels.chunks_exact(4).any(|p| p[3] > 0),
            "the circle left ink"
        );

        // Age the file: reusing it must bring its date back (the janitor goes by the oldest), and
        // must not write it again (the same file, the same bytes).
        let aged = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        std::fs::File::options()
            .write(true)
            .open(&first.path)
            .and_then(|file| file.set_modified(aged))
            .expect("age the file");
        let inode = std::fs::metadata(&first.path).expect("metadata").ino();
        let second = ensure_in(&cache, icon, 36).expect("the file is already there");
        assert_eq!(second, first);
        let after = std::fs::metadata(&second.path).expect("metadata");
        assert_eq!(after.ino(), inode, "the file was written again");
        assert_eq!(
            std::fs::read(&second.path).expect("the cache file"),
            bytes,
            "the file changed"
        );
        let modified = after.modified().expect("mtime");
        assert!(
            modified > aged + Duration::from_secs(3600),
            "reusing the file did not renew its date"
        );

        // Another size is another file.
        let other = ensure_in(&cache, icon, 24).expect("24 px");
        assert_ne!(other.path, first.path);

        // The applet side reads it back, once per path.
        assert!(load(&first).is_some());
        std::fs::remove_file(&first.path).expect("remove the cache file");
        assert!(
            load(&first).is_some(),
            "the second load comes from the process cache"
        );
    }
}
