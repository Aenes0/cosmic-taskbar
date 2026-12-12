//! How the shell gets its listening socket: the one systemd activated (fd 3) or, when run by hand,
//! one bound at `socket_path()`.
//!
//! The socket and the icon files live under [`runtime_base`]: `$XDG_RUNTIME_DIR/cosmic-taskbar`, or,
//! when there is no runtime directory, `<temp>/cosmic-taskbar-<uid>` made private (0700, ours, never
//! a symlink). A world-writable temp dir with a fixed name would let another user plant the directory
//! first and own the socket the applets talk to.

use std::ffi::OsString;
use std::io;
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

/// First descriptor systemd passes to an activated service (`SD_LISTEN_FDS_START`).
const LISTEN_FDS_START: RawFd = 3;
/// More descriptors than this is not a systemd hand-over this shell understands: treated as none.
const LISTEN_FDS_MAX: usize = 256;
/// Folder under `$XDG_RUNTIME_DIR` (and prefix of the per-uid folder under the temp dir).
const BASE_NAME: &str = "cosmic-taskbar";
/// Where the socket is claimed to be when no safe base exists. `/dev/null` is not a directory, so
/// neither `bind` nor `connect` can ever succeed there (`ENOTDIR`): the shell does not listen and a
/// client never talks to a socket someone else planted.
const UNUSABLE_SOCKET: &str = "/dev/null/cosmic-taskbar/shell.sock";

/// Where the runtime files go, and whether that folder must be checked private: with a non-empty
/// `xdg` it is `<xdg>/cosmic-taskbar` (the systemd runtime dir is already 0700 and ours, no extra
/// check); otherwise `<tmp>/cosmic-taskbar-<uid>`, which anyone could have created first.
pub fn runtime_base_from(xdg: Option<OsString>, tmp: &Path, uid: u32) -> (PathBuf, bool) {
    match xdg.filter(|dir| !dir.is_empty()) {
        Some(dir) => (PathBuf::from(dir).join(BASE_NAME), false),
        None => (tmp.join(format!("{BASE_NAME}-{uid}")), true),
    }
}

/// Creates `dir` (its parent must exist) with mode 0700, or accepts it when it already exists, and
/// then checks what is there: a real directory (a symlink is refused, never followed), owned by this
/// user, without any group or other permission. Anything else is `PermissionDenied`.
pub fn private_dir(dir: &Path) -> io::Result<()> {
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    let denied = |why: &str| {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is not a private directory: {why}", dir.display()),
        ))
    };
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() {
        return denied("it is not a directory (a symlink is never followed)");
    }
    let euid = rustix::process::geteuid().as_raw();
    if meta.uid() != euid {
        return denied(&format!("it belongs to uid {}, not {euid}", meta.uid()));
    }
    if meta.mode() & 0o077 != 0 {
        return denied(&format!("its mode {:o} gives access to others", meta.mode() & 0o777));
    }
    Ok(())
}

/// The folder of the runtime files (`runtime_base_from` with the real environment); a folder under the
/// temp dir is made private, or refused, before it is returned.
pub fn runtime_base() -> io::Result<PathBuf> {
    let (base, must_be_private) = runtime_base_from(
        std::env::var_os("XDG_RUNTIME_DIR"),
        &std::env::temp_dir(),
        rustix::process::geteuid().as_raw(),
    );
    if must_be_private {
        private_dir(&base)?;
    }
    Ok(base)
}

/// `$XDG_RUNTIME_DIR/cosmic-taskbar/shell.sock`; without the variable, `shell.sock` in a private
/// per-uid folder under the temp dir. When no safe folder can be had (said in the log), a path that
/// cannot exist: nothing listens there and nothing connects.
pub fn socket_path() -> PathBuf {
    match runtime_base() {
        Ok(base) => base.join("shell.sock"),
        Err(err) => {
            tracing::warn!(%err, "no private runtime directory: the shell socket is unavailable");
            PathBuf::from(UNUSABLE_SOCKET)
        }
    }
}

/// The descriptors systemd handed over: 3..3+LISTEN_FDS when LISTEN_PID is this process; else none.
pub fn listen_fds(listen_pid: Option<&str>, listen_fds: Option<&str>, own_pid: u32) -> Vec<RawFd> {
    let meant_for_us = listen_pid.and_then(|pid| pid.trim().parse::<u32>().ok()) == Some(own_pid);
    if !meant_for_us {
        return Vec::new();
    }
    let count = listen_fds
        .and_then(|count| count.trim().parse::<usize>().ok())
        .filter(|count| *count <= LISTEN_FDS_MAX)
        .unwrap_or(0);
    (0..count)
        .map(|offset| LISTEN_FDS_START + offset as RawFd)
        .collect()
}

/// The activated socket (fd 3) or, run by hand, one bound at `socket_path()`: a file already there is
/// removed only if connecting to it is refused (never the socket of a live shell). Mode 0600, dir 0700.
pub fn listener() -> io::Result<UnixListener> {
    let fds = listen_fds(
        std::env::var("LISTEN_PID").ok().as_deref(),
        std::env::var("LISTEN_FDS").ok().as_deref(),
        std::process::id(),
    );
    match fds.first() {
        // SAFETY: systemd hands the descriptors 3.. to the process named in LISTEN_PID, which
        // `listen_fds` just checked is this one; nothing else in the process owns that descriptor.
        Some(&fd) => Ok(unsafe { UnixListener::from_raw_fd(fd) }),
        None => listener_at(&socket_path()),
    }
}

/// Binds a listener at `path`: creates the parent directory (0700), replaces a stale socket file (one
/// whose connection is refused), refuses with `AddrInUse` when a live shell answers, sets mode 0600.
pub fn listener_at(path: &Path) -> io::Result<UnixListener> {
    if let Some(parent) = path.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    let listener = match UnixListener::bind(path) {
        Ok(listener) => listener,
        Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
            match UnixStream::connect(path) {
                // A shell answers: it is alive, its socket is never touched.
                Ok(_) => return Err(err),
                // Nobody listens: the file is a leftover of a dead shell.
                Err(refused) if refused.kind() == io::ErrorKind::ConnectionRefused => {
                    std::fs::remove_file(path)?;
                    UnixListener::bind(path)?
                }
                Err(other) => return Err(other),
            }
        }
        Err(err) => return Err(err),
    };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    /// Removes the test's temporary directory even when an assertion fails.
    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            // Best effort: a failure to clean up a temp dir must not turn into a panic while
            // unwinding from the real failure, and the OS temp cleanup collects leftovers.
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Waits until nothing accepts at `path`: a child forked by a parallel test, between its fork and
    /// exec, can still hold a copy of a just-dropped listener. Panics if it is still live after 5 s.
    fn wait_until_stale(path: &Path) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while UnixStream::connect(path).is_ok() {
            assert!(
                std::time::Instant::now() < deadline,
                "the dropped listener is still accepting at {path:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// A fresh path under the system temp dir (not created), removed with its tree on drop.
    fn fresh_dir(tag: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!(
            "ct-act-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        TempDir(dir)
    }

    #[test]
    fn the_runtime_base_follows_xdg_or_a_private_dir_per_uid() {
        let tmp = Path::new("/tmp");
        assert_eq!(
            runtime_base_from(Some("/run/user/1000".into()), tmp, 1000),
            (PathBuf::from("/run/user/1000/cosmic-taskbar"), false)
        );
        let private = (PathBuf::from("/tmp/cosmic-taskbar-1000"), true);
        assert_eq!(runtime_base_from(None, tmp, 1000), private);
        assert_eq!(runtime_base_from(Some("".into()), tmp, 1000), private);
    }

    #[test]
    fn a_new_private_dir_is_created_with_mode_0700() {
        let root = fresh_dir("new");
        std::fs::create_dir(&root.0).expect("temp root");
        let dir = root.0.join("private");
        private_dir(&dir).expect("a new dir is created and accepted");
        let meta = std::fs::symlink_metadata(&dir).expect("metadata");
        assert!(meta.is_dir());
        assert_eq!(meta.permissions().mode() & 0o777, 0o700);
        // Asking again for the same, already private dir is fine.
        private_dir(&dir).expect("an existing private dir is accepted");
    }

    #[test]
    fn an_existing_dir_open_to_others_is_refused() {
        let root = fresh_dir("open");
        std::fs::create_dir(&root.0).expect("temp root");
        let dir = root.0.join("shared");
        std::fs::create_dir(&dir).expect("dir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let err = private_dir(&dir).expect_err("0755 is not private");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(err.to_string().contains(dir.to_str().expect("utf-8 path")));
    }

    #[test]
    fn a_symlink_to_a_private_dir_is_refused() {
        let root = fresh_dir("link");
        std::fs::create_dir(&root.0).expect("temp root");
        let target = root.0.join("target");
        private_dir(&target).expect("our own private dir");
        let link = root.0.join("link");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        let err = private_dir(&link).expect_err("a symlink is never followed");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn a_dir_of_another_owner_is_refused() {
        // `/` belongs to root; the check fails on its owner (or its mode) before anything is made.
        let err = private_dir(Path::new("/")).expect_err("not ours");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn fds_are_taken_only_when_meant_for_this_process() {
        assert_eq!(listen_fds(Some("42"), Some("1"), 42), vec![3]);
        assert_eq!(listen_fds(Some("42"), Some("2"), 42), vec![3, 4]);
        assert!(listen_fds(Some("41"), Some("1"), 42).is_empty());
        assert!(listen_fds(None, Some("1"), 42).is_empty());
        assert!(listen_fds(Some("42"), Some("x"), 42).is_empty());
    }

    #[test]
    fn a_stale_socket_file_is_replaced_and_a_live_one_is_not() {
        let dir = std::env::temp_dir().join(format!(
            "ct-act-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _cleanup = TempDir(dir.clone());
        let path = dir.join("shell.sock");

        // A first bind creates the directory (0700) and the socket (0600).
        let first = listener_at(&path).expect("first bind");
        let dir_mode = std::fs::metadata(&dir)
            .expect("dir metadata")
            .permissions()
            .mode();
        assert_eq!(dir_mode & 0o777, 0o700);
        let sock_mode = std::fs::metadata(&path)
            .expect("socket metadata")
            .permissions()
            .mode();
        assert_eq!(sock_mode & 0o777, 0o600);

        // Dropping the listener keeps the file: it is now stale, so it is replaced.
        drop(first);
        assert!(path.exists());
        // Our copy of the descriptor is closed, so no new fork can inherit it: once a child that a
        // parallel test forked before the drop has exec'd, "refused" is permanent and the bind
        // below is deterministic.
        wait_until_stale(&path);
        let live = listener_at(&path).expect("a stale socket file is replaced");

        // With a live listener at the path, a second bind is refused and the file is left alone.
        let err = listener_at(&path).expect_err("a live socket is never replaced");
        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
        assert!(path.exists());
        // `live` and `first` are declared after `_cleanup`, so they drop before it removes the directory.
        drop(live);
    }
}
