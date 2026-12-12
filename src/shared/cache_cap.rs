// SPDX-License-Identifier: GPL-3.0-only

//! Caps for the cache folders: what to delete so a folder fits a size and holds nothing too old.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// A file modified more recently than this is never chosen: it is being written (a `.part` or a
/// `.tmp`) or was just reused.
pub const IN_USE_GRACE: Duration = Duration::from_secs(60);

/// A regular file of a cache folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub path: PathBuf,
    pub bytes: u64,
    pub modified: SystemTime,
}

/// Whether the file was touched so recently (or claims to be from the future) that it may be in use.
fn is_protected(entry: &Entry, now: SystemTime) -> bool {
    match now.duration_since(entry.modified) {
        Ok(age) => age < IN_USE_GRACE,
        Err(_) => true,
    }
}

/// What to delete so the directory fits `max_bytes` and holds nothing older than `max_age`: the old
/// ones, then the least recently modified until it fits. A file modified within `IN_USE_GRACE` (or
/// dated in the future) is never chosen, though its bytes count toward the total. Ties in the date
/// go by path, so the answer is always the same. Pure.
pub fn plan(entries: &[Entry], max_bytes: u64, max_age: Duration, now: SystemTime) -> Vec<PathBuf> {
    let mut candidates: Vec<&Entry> = entries.iter().filter(|e| !is_protected(e, now)).collect();
    candidates.sort_by(|a, b| a.modified.cmp(&b.modified).then_with(|| a.path.cmp(&b.path)));

    let mut total: u64 = entries.iter().map(|e| e.bytes).fold(0, u64::saturating_add);
    let mut chosen = Vec::new();
    let mut rest = Vec::new();
    for entry in candidates {
        // A candidate is never in the future, so the age is always known.
        let is_old = now.duration_since(entry.modified).is_ok_and(|age| age > max_age);
        if is_old {
            total = total.saturating_sub(entry.bytes);
            chosen.push(entry.path.clone());
        } else {
            rest.push(entry);
        }
    }
    for entry in rest {
        if total <= max_bytes {
            break;
        }
        total = total.saturating_sub(entry.bytes);
        chosen.push(entry.path.clone());
    }
    chosen
}

/// The regular files directly inside `dir`: no symlink, no subdirectory, no recursion.
fn regular_files(dir: &Path) -> io::Result<Vec<Entry>> {
    let mut files = Vec::new();
    for item in std::fs::read_dir(dir)? {
        let item = match item {
            Ok(item) => item,
            Err(err) => {
                tracing::warn!("cannot read an entry of {}: {err}", dir.display());
                continue;
            }
        };
        let path = item.path();
        match item.file_type() {
            Ok(kind) if kind.is_file() => {}
            Ok(_) => continue,
            Err(err) => {
                tracing::warn!("cannot tell what {} is: {err}", path.display());
                continue;
            }
        }
        // `DirEntry::metadata` does not follow a symlink.
        match item.metadata().and_then(|meta| Ok((meta.len(), meta.modified()?))) {
            Ok((bytes, modified)) => files.push(Entry { path, bytes, modified }),
            Err(err) => tracing::warn!("cannot stat {}: {err}", path.display()),
        }
    }
    Ok(files)
}

/// Trims `dir` to `max_bytes` and `max_age` as `plan` says; returns (files, bytes) removed. A
/// missing directory is fine; a `dir` that is itself a symlink is refused (`InvalidInput`), and
/// symlinks inside it are neither counted nor followed. A file that vanished meanwhile is not an
/// error; any other failure to remove one is logged and the rest go on.
pub fn enforce(dir: &Path, max_bytes: u64, max_age: Duration) -> io::Result<(usize, u64)> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a plain directory", dir.display()),
            ));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok((0, 0)),
        Err(err) => return Err(err),
    }
    let entries = regular_files(dir)?;
    let sizes: HashMap<&Path, u64> = entries.iter().map(|e| (e.path.as_path(), e.bytes)).collect();
    let (mut files, mut bytes) = (0, 0u64);
    for path in plan(&entries, max_bytes, max_age, SystemTime::now()) {
        match std::fs::remove_file(&path) {
            Ok(()) => {
                files += 1;
                bytes = bytes.saturating_add(sizes.get(path.as_path()).copied().unwrap_or(0));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => tracing::warn!("cannot remove {}: {err}", path.display()),
        }
    }
    Ok((files, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime};

    const DAY: Duration = Duration::from_secs(24 * 3600);

    fn now() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000_000)
    }

    fn entry(name: &str, bytes: u64, age: Duration) -> Entry {
        Entry { path: PathBuf::from(name), bytes, modified: now() - age }
    }

    fn names(paths: &[PathBuf]) -> Vec<&str> {
        paths.iter().map(|p| p.to_str().unwrap()).collect()
    }

    /// A fresh temporary directory, removed by `Scratch::drop`.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("cache_cap_{}_{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        /// A file of `bytes` bytes last modified `age` ago.
        fn file(&self, name: impl AsRef<OsStr>, bytes: usize, age: Duration) -> PathBuf {
            write_file(&self.0.join(name.as_ref()), bytes, age)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_file(path: &Path, bytes: usize, age: Duration) -> PathBuf {
        std::fs::write(path, vec![b'x'; bytes]).unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - age).unwrap();
        path.to_path_buf()
    }

    #[test]
    fn old_files_go_whatever_the_size() {
        let entries = [
            entry("old", 10, 40 * DAY),
            entry("young", 10, DAY),
        ];
        let gone = plan(&entries, 1_000_000, 30 * DAY, now());
        assert_eq!(names(&gone), ["old"]);
    }

    #[test]
    fn the_least_recent_go_until_it_fits() {
        let entries = [
            entry("newest", 40, Duration::from_secs(300)),
            entry("oldest", 40, Duration::from_secs(3000)),
            entry("middle", 40, Duration::from_secs(1000)),
        ];
        // 120 bytes in a 80-byte cap: the oldest goes, and that is enough.
        let gone = plan(&entries, 80, 30 * DAY, now());
        assert_eq!(names(&gone), ["oldest"]);
        // In a 50-byte cap two go, the least recent first.
        let gone = plan(&entries, 50, 30 * DAY, now());
        assert_eq!(names(&gone), ["oldest", "middle"]);
    }

    #[test]
    fn a_directory_within_its_limits_loses_nothing() {
        let entries = [entry("a", 40, DAY), entry("b", 40, 2 * DAY)];
        assert!(plan(&entries, 80, 30 * DAY, now()).is_empty());
    }

    #[test]
    fn an_empty_or_missing_directory_is_fine() {
        assert!(plan(&[], 0, Duration::ZERO, now()).is_empty());
        let scratch = Scratch::new("empty");
        assert_eq!(enforce(scratch.path(), 0, Duration::ZERO).unwrap(), (0, 0));
        let missing = scratch.path().join("nowhere");
        assert_eq!(enforce(&missing, 0, Duration::ZERO).unwrap(), (0, 0));
    }

    #[test]
    fn enforce_removes_what_the_plan_says() {
        let scratch = Scratch::new("five");
        scratch.file("a", 100, Duration::from_secs(5000));
        scratch.file("b", 100, Duration::from_secs(4000));
        scratch.file("c", 100, Duration::from_secs(3000));
        scratch.file("d", 100, Duration::from_secs(2000));
        scratch.file("e", 100, Duration::from_secs(1000));
        // 500 bytes in a 300-byte cap, nothing too old: the two least recent go.
        let removed = enforce(scratch.path(), 300, 30 * DAY).unwrap();
        assert_eq!(removed, (2, 200));
        for gone in ["a", "b"] {
            assert!(!scratch.path().join(gone).exists(), "{gone} should be gone");
        }
        for kept in ["c", "d", "e"] {
            assert!(scratch.path().join(kept).exists(), "{kept} should stay");
        }
    }

    #[test]
    fn a_file_being_written_is_never_taken() {
        let entries = [
            entry("writing", 100, Duration::from_secs(5)),
            entry("old", 100, Duration::from_secs(3600)),
        ];
        // Cap 0 and age 0: everything is "too much", yet the fresh one is protected.
        let gone = plan(&entries, 0, Duration::ZERO, now());
        assert_eq!(names(&gone), ["old"]);

        let scratch = Scratch::new("fresh");
        let fresh = scratch.file("part", 100, Duration::from_secs(1));
        assert_eq!(enforce(scratch.path(), 0, Duration::ZERO).unwrap(), (0, 0));
        assert!(fresh.exists());
    }

    #[test]
    fn a_file_dated_in_the_future_is_not_old() {
        let future = Entry {
            path: PathBuf::from("future"),
            bytes: 10,
            modified: now() + 10 * DAY,
        };
        assert!(plan(&[future], 0, Duration::ZERO, now()).is_empty());
    }

    #[test]
    fn ties_in_the_date_are_broken_by_the_path() {
        let entries = [entry("b", 10, DAY), entry("a", 10, DAY)];
        let gone = plan(&entries, 10, 30 * DAY, now());
        assert_eq!(names(&gone), ["a"]);
    }

    #[test]
    fn protected_files_over_the_cap_do_not_loop() {
        let entries = [entry("one", 100, Duration::from_secs(1)), entry("two", 100, Duration::from_secs(2))];
        assert!(plan(&entries, 10, 30 * DAY, now()).is_empty());
    }

    #[test]
    fn enforce_never_follows_a_symlink_out_of_the_directory() {
        let inside = Scratch::new("link_in");
        let outside = Scratch::new("link_out");
        let target = outside.file("precious", 64, 400 * DAY);
        let link = inside.path().join("shortcut");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let victim = inside.file("stale", 10, 400 * DAY);

        let removed = enforce(inside.path(), 0, Duration::ZERO).unwrap();
        assert_eq!(removed, (1, 10));
        assert!(!victim.exists());
        assert!(link.symlink_metadata().is_ok(), "the link itself stays");
        assert_eq!(std::fs::read(&target).unwrap(), vec![b'x'; 64]);
    }

    #[test]
    fn enforce_refuses_a_directory_that_is_a_symlink() {
        let real = Scratch::new("real_dir");
        let kept = real.file("old", 10, 400 * DAY);
        let holder = Scratch::new("holder");
        let link = holder.path().join("dir_link");
        std::os::unix::fs::symlink(real.path(), &link).unwrap();

        let result = enforce(&link, 0, Duration::ZERO);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::InvalidInput);
        assert!(kept.exists());
    }

    #[test]
    fn strange_names_are_handled_like_any_other() {
        let scratch = Scratch::new("names");
        let weird: [&OsStr; 5] = [
            OsStr::new("-rf"),
            OsStr::new("with space"),
            OsStr::new("new\nline"),
            OsStr::new(".hidden"),
            OsStr::from_bytes(b"\xffbad"),
        ];
        for name in weird {
            scratch.file(name, 10, 400 * DAY);
        }
        // A bystander outside the folder, which a shell-style expansion might reach.
        let outside = Scratch::new("names_out");
        let bystander = outside.file("bystander", 10, 400 * DAY);

        let removed = enforce(scratch.path(), u64::MAX, DAY).unwrap();
        assert_eq!(removed, (5, 50));
        assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 0);
        assert!(bystander.exists());
    }

    #[test]
    fn subdirectories_are_left_alone() {
        let scratch = Scratch::new("subdirs");
        let sub = scratch.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let inner = write_file(&sub.join("inner"), 10, 400 * DAY);

        let removed = enforce(scratch.path(), 0, Duration::ZERO).unwrap();
        assert_eq!(removed, (0, 0));
        assert!(inner.exists());
        assert!(sub.is_dir());
    }
}
