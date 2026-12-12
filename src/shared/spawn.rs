// SPDX-License-Identifier: GPL-3.0-only

//! The single launcher: every program the shell starts goes through here, with the session's
//! environment (not the panel's own) and in a systemd scope of its own.
//!
//! Nothing here blocks the caller: `command` only spawns and hands the child to the reaper thread;
//! `desktop_exec` is the async launcher of `shared::desktop_exec`.
//!
//! A scope is made by `systemd-run`, and a `systemd-run` that exists but fails must not swallow the
//! launch. So the program does not run directly under it: a minimal `sh` writes one byte to a pipe
//! (fd 3) and then becomes the program with the pipe closed (`marked`). The byte means "the program was
//! reached"; end of file without it means `systemd-run` died first, and the program is started
//! directly, with the same clean environment (and a warning: it then stays in our cgroup).

use std::collections::BTreeMap;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{OnceLock, RwLock};
use std::time::{Duration, Instant};

/// Names never passed on to a launched program.
pub const DROPPED: &[&str] = &[
    "WAYLAND_SOCKET",
    "X_PRIVILEGED_WAYLAND_SOCKET",
    "ICED_BACKEND",
    "TOKIO_WORKER_THREADS",
    "NOTIFY_SOCKET",
    "WATCHDOG_USEC",
    "WATCHDOG_PID",
    "LISTEN_PID",
    "LISTEN_FDS",
    "LISTEN_FDNAMES",
    "INVOCATION_ID",
    "JOURNAL_STREAM",
    "MANAGERPID",
    "SYSTEMD_EXEC_PID",
    "RUST_BACKTRACE",
    "COSMIC_TASKBAR_SHELL_BACKEND",
];

/// Also dropped: every name starting with one of these.
const DROPPED_PREFIXES: &[&str] = &["COSMIC_PANEL_", "MEMORY_PRESSURE_"];

/// The name the reaper thread runs under (also how the tests find it).
const REAPER_THREAD: &str = "spawn-reaper";

/// How often the reaper looks at the children it still holds.
const REAP_INTERVAL: Duration = Duration::from_secs(1);

/// The session's environment as last reported; `None` until something reports it.
static SESSION_ENV: RwLock<Option<Vec<(String, String)>>> = RwLock::new(None);

/// The children waiting to be collected; the reaper thread starts with the first one.
static REAPER: OnceLock<Option<Sender<Held>>> = OnceLock::new();

/// `env` without what belongs to the panel or to systemd, sorted by name (a repeated name keeps its
/// last value).
pub fn session_env_filter(env: impl IntoIterator<Item = (String, String)>) -> Vec<(String, String)> {
    let kept: BTreeMap<String, String> = env
        .into_iter()
        .filter(|(name, _)| {
            !DROPPED.contains(&name.as_str()) && !DROPPED_PREFIXES.iter().any(|prefix| name.starts_with(prefix))
        })
        .collect();
    kept.into_iter().collect()
}

/// The session's environment, as the newest applet or shortcut reported it.
// Reported by the applets and shortcuts once they move over, in the next phases.
#[allow(dead_code)]
pub fn set_session_env(env: Vec<(String, String)>) {
    let filtered = session_env_filter(env);
    // A poisoned lock only means another thread panicked while holding it; the value is replaced whole.
    let mut guard = SESSION_ENV.write().unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = Some(filtered);
}

/// What a launched program gets: the session's environment (this process's, filtered, while none was
/// reported) with `extra` over it.
pub fn launch_env(extra: &[(String, String)]) -> Vec<(String, String)> {
    let reported = SESSION_ENV.read().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
    let base = reported.unwrap_or_else(|| {
        session_env_filter(
            std::env::vars_os().filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?))),
        )
    });
    let mut merged: BTreeMap<String, String> = base.into_iter().collect();
    merged.extend(extra.iter().cloned());
    merged.into_iter().collect()
}

/// An app: `shared::desktop_exec::spawn_desktop_exec` (its own `app-cosmic-…scope`), with `launch_env`.
pub async fn desktop_exec(exec: String, extra: Vec<(String, String)>, app_id: Option<String>, terminal: bool) {
    crate::shared::desktop_exec::spawn_desktop_exec(exec, launch_env(&extra), app_id.as_deref(), terminal).await;
}

/// The shell that tells the pipe "reached" and becomes the program (`"$@"`), fd 3 closed for it. SIGPIPE is
/// ignored just for the write (nobody may be listening any more, e.g. after the wait of 5 s) and back to
/// its default for the program: the mark must never be what kills the app.
const MARK_SCRIPT: &str = r#"trap '' PIPE; printf . >&3; trap - PIPE; exec "$@" 3>&-"#;

/// The descriptor the marker writes to.
const MARK_FD: i32 = 3;

/// `argv` run through the marker: ["sh", "-c", MARK_SCRIPT, "sh", program, args…].
pub fn marked(argv: &[String]) -> Vec<String> {
    ["sh", "-c", MARK_SCRIPT, "sh"].into_iter().map(String::from).chain(argv.iter().cloned()).collect()
}

/// The argv that runs `program args` in a scope of its own: ["systemd-run", "--user", "--scope",
/// "--collect", "--quiet", "--", "sh", "-c", MARK_SCRIPT, "sh", program, args…].
pub fn scoped_argv(program: &str, args: &[String]) -> Vec<String> {
    let argv: Vec<String> = std::iter::once(program.to_string()).chain(args.iter().cloned()).collect();
    ["systemd-run", "--user", "--scope", "--collect", "--quiet", "--"]
        .into_iter()
        .map(String::from)
        .chain(marked(&argv))
        .collect()
}

/// The command that runs `argv` with exactly `env` (nothing inherited from this process) and stdio null.
/// `None` for an empty `argv` (there is no program to run); callers log that and give up.
pub fn launch_command(argv: &[String], env: &[(String, String)]) -> Option<Command> {
    let (program, args) = argv.split_first()?;
    let mut command = Command::new(program);
    command
        .args(args)
        .env_clear()
        .envs(env.iter().map(|(name, value)| (name, value)))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    Some(command)
}

/// What the marker said, or did not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Word {
    /// One byte: the program was reached.
    Reached,
    /// End of file without a byte: `systemd-run` ended before the program.
    Silent,
    /// Nothing within the time given (async reading only).
    TimedOut,
    /// Not yet: nothing to read, but another process still holds the write end (one forked at the same
    /// moment by another thread, between its fork and its exec). Not a verdict: look again.
    NotYet,
    /// The pipe could not be read; nobody knows.
    Unknown,
}

/// The pipe the marker writes to. The parent keeps `read`; `write` goes to the child as fd 3.
pub struct Mark {
    read: OwnedFd,
    write: OwnedFd,
}

impl Mark {
    pub fn new() -> io::Result<Self> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `pipe2` fills the two integers of `fds`; on success both are fresh descriptors we own.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: just created above and owned by nobody else.
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        // Move the write end out of the way of 0..=2 (the child's stdio is set up before `pre_exec`) and of
        // fd 3 itself, so `dup2` onto fd 3 always has a different source and clears close-on-exec there.
        // SAFETY: `fcntl(F_DUPFD_CLOEXEC)` returns a new descriptor (>= 10) or -1.
        let high = unsafe { libc::fcntl(write.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 10) };
        if high < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `high` is a fresh descriptor we own; the old `write` closes when replaced.
        let write = unsafe { OwnedFd::from_raw_fd(high) };
        Ok(Self { read, write })
    }

    /// Makes the write end fd 3 of what `command` starts. The `Mark` must outlive the spawn.
    pub fn attach(&self, command: &mut Command) {
        let raw = self.write.as_raw_fd();
        // SAFETY: the closure runs in the child between fork and exec and does only `dup2`, which is
        // async-signal-safe and allocates nothing; `raw` is open (the `Mark` lives through the spawn). The
        // copy on fd 3 has no close-on-exec, the original has it and closes at exec.
        unsafe {
            command.pre_exec(move || {
                if libc::dup2(raw, MARK_FD) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    /// Closes our write end (call after the spawn) and gives the read end.
    pub fn into_reader(self) -> OwnedFd {
        self.read
    }
}

/// Waits for the marker's word on `read` for at most `limit`.
pub async fn await_word(read: OwnedFd, limit: Duration) -> Word {
    use tokio::io::AsyncReadExt;
    let Ok(mut receiver) = tokio::net::unix::pipe::Receiver::from_owned_fd(read) else { return Word::Unknown };
    let mut byte = [0u8; 1];
    match tokio::time::timeout(limit, receiver.read(&mut byte)).await {
        Err(_) => Word::TimedOut,
        Ok(Ok(1)) => Word::Reached,
        Ok(Ok(_)) => Word::Silent,
        Ok(Err(_)) => Word::Unknown,
    }
}

/// Makes `fd` non-blocking; `false` when that did not work.
fn set_nonblocking(fd: &OwnedFd) -> bool {
    // SAFETY: `fcntl(F_GETFL/F_SETFL)` on a descriptor we own.
    unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        flags >= 0 && libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) == 0
    }
}

/// The marker's word on the non-blocking `read` as it is now, without waiting: a byte, the end of the file, or
/// `NotYet` while some process still holds the write end.
fn word_now(read: &OwnedFd) -> Word {
    let mut byte = 0u8;
    // SAFETY: reads at most one byte into a one-byte buffer, from a descriptor we own.
    let n = unsafe { libc::read(read.as_raw_fd(), std::ptr::addr_of_mut!(byte).cast(), 1) };
    match n {
        1 => Word::Reached,
        0 => Word::Silent,
        _ => match io::Error::last_os_error().kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => Word::NotYet,
            _ => Word::Unknown,
        },
    }
}

/// How long the reaper keeps listening after `systemd-run` ended, with the pipe still held by someone.
const LISTEN_LIMIT: Duration = Duration::from_secs(5);

/// How often the reaper looks again while it listens.
const LISTEN_INTERVAL: Duration = Duration::from_millis(100);

/// What the reaper needs to start a helper directly if `systemd-run` died before it.
struct Retry {
    read: OwnedFd,
    argv: Vec<String>,
    env: Vec<(String, String)>,
    /// Set the first time it is looked at after `systemd-run` ended: when to stop waiting for a word.
    deadline: Option<Instant>,
}

/// What looking at a `Retry` found.
enum Step {
    /// Settled: the child started again directly, if there was need.
    Done(Option<Child>),
    /// Still nothing; look again soon.
    Listen(Retry),
}

impl Retry {
    /// Reads the word. A byte: nothing to do. The end without one: `systemd-run` died first, so it is said and
    /// the program starts directly (the new child, with no marker, is returned for the reaper). `NotYet` is not
    /// an answer: keep listening, up to `LISTEN_LIMIT`, then say there was no word and do not start it again.
    fn step(mut self, now: Instant) -> Step {
        let program = self.argv.first().cloned().unwrap_or_default();
        match word_now(&self.read) {
            Word::Reached => Step::Done(None),
            Word::Silent => {
                tracing::warn!("systemd-run exited before starting {program}; started directly, it stays in our cgroup");
                Step::Done(direct(&self.argv, &self.env))
            }
            Word::NotYet if now < *self.deadline.get_or_insert(now + LISTEN_LIMIT) => Step::Listen(self),
            Word::NotYet | Word::TimedOut | Word::Unknown => {
                tracing::warn!("no word from systemd-run about {program}; not started again");
                Step::Done(None)
            }
        }
    }
}

/// `argv` started directly with exactly `env` (no scope, no marker); a failure is logged.
fn direct(argv: &[String], env: &[(String, String)]) -> Option<Child> {
    let program = argv.first().map(String::as_str).unwrap_or_default();
    match launch_command(argv, env)?.spawn() {
        Ok(child) => Some(child),
        Err(err) => {
            tracing::warn!("cannot start {program}: {err}");
            None
        }
    }
}

/// A child the reaper holds, with what is needed to start it again when `systemd-run` died first.
struct Held {
    child: Child,
    retry: Option<Retry>,
}

/// Starts `program args` in a scope with the marker (`scoped_argv`), exactly `env`. When that cannot be
/// done (no pipe, `systemd-run` cannot start) the program is started directly and the log says so.
fn start_marked(program: &str, args: &[String], env: &[(String, String)]) -> Option<Held> {
    let plain: Vec<String> = std::iter::once(program.to_string()).chain(args.iter().cloned()).collect();
    match Mark::new() {
        Ok(mark) => start_with_mark(mark, program, args, env),
        Err(err) => {
            tracing::warn!("no pipe to follow {program} through systemd-run ({err}); started directly, it stays in our cgroup");
            direct(&plain, env).map(|child| Held { child, retry: None })
        }
    }
}

/// `start_marked` with the pipe given.
fn start_with_mark(mark: Mark, program: &str, args: &[String], env: &[(String, String)]) -> Option<Held> {
    let plain: Vec<String> = std::iter::once(program.to_string()).chain(args.iter().cloned()).collect();
    let mut command = launch_command(&scoped_argv(program, args), env)?;
    mark.attach(&mut command);
    match command.spawn() {
        Ok(child) => {
            let read = mark.into_reader();
            if !set_nonblocking(&read) {
                tracing::warn!("cannot follow {program} through systemd-run: the pipe stays blocking");
                return Some(Held { child, retry: None });
            }
            Some(Held { child, retry: Some(Retry { read, argv: plain, env: env.to_vec(), deadline: None }) })
        }
        Err(err) => {
            tracing::warn!("cannot start systemd-run for {program} ({err}); started directly, it stays in our cgroup");
            direct(&plain, env).map(|child| Held { child, retry: None })
        }
    }
}

/// A helper (xdg-open, wl-copy, pw-play…): `scoped_argv`, `launch_env`, stdio null; the child goes to `reap`.
/// Never blocks; a program that cannot start is logged, and one that `systemd-run` never reached is
/// started again, directly, when the reaper collects `systemd-run`.
pub fn command(program: &str, args: &[String]) {
    command_with_env(program, args, &launch_env(&[]));
}

/// `command` with the environment given.
fn command_with_env(program: &str, args: &[String], env: &[(String, String)]) {
    match start_marked(program, args, env) {
        Some(held) => reap_held(held),
        None => tracing::warn!("cannot start {program}"),
    }
}

/// One thread for every child: it keeps them and collects the ones that ended (on each arrival, and
/// once a second while any is left). No thread per process.
pub fn reap(child: Child) {
    reap_held(Held { child, retry: None });
}

fn reap_held(held: Held) {
    let sender = REAPER.get_or_init(|| {
        let (sender, receiver) = mpsc::channel::<Held>();
        let started = std::thread::Builder::new().name(REAPER_THREAD.into()).spawn(move || {
            let mut children: Vec<Held> = Vec::new();
            // Retries of children already collected, still waiting for a word (see `Retry::step`).
            let mut listening: Vec<Retry> = Vec::new();
            loop {
                let arrival = if !listening.is_empty() {
                    receiver.recv_timeout(LISTEN_INTERVAL)
                } else if children.is_empty() {
                    receiver.recv().map_err(|_| RecvTimeoutError::Disconnected)
                } else {
                    receiver.recv_timeout(REAP_INTERVAL)
                };
                match arrival {
                    Ok(held) => children.push(held),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
                children.retain_mut(|held| match held.child.try_wait() {
                    Ok(None) => true,
                    Ok(Some(_)) => {
                        listening.extend(held.retry.take());
                        false
                    }
                    Err(err) => {
                        tracing::warn!("cannot collect process {}: {err}", held.child.id());
                        false
                    }
                });
                let now = Instant::now();
                let mut still: Vec<Retry> = Vec::new();
                for retry in listening.drain(..) {
                    match retry.step(now) {
                        Step::Done(Some(child)) => children.push(Held { child, retry: None }),
                        Step::Done(None) => {}
                        Step::Listen(retry) => still.push(retry),
                    }
                }
                listening = still;
            }
        });
        match started {
            Ok(_) => Some(sender),
            Err(err) => {
                tracing::warn!("cannot start the thread that collects launched programs: {err}");
                None
            }
        }
    });
    match sender {
        Some(sender) => {
            if let Err(mpsc::SendError(held)) = sender.send(held) {
                tracing::warn!("the thread that collects launched programs is gone; process {} is not collected", held.child.id());
            }
        }
        None => tracing::warn!("process {} is not collected: no collector thread", held.child.id()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::time::{Duration, Instant};

    fn owned(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn pairs(env: &[(String, String)]) -> Vec<(&str, &str)> {
        env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
    }

    #[test]
    fn what_belongs_to_the_panel_or_to_systemd_is_not_passed_on() {
        let env = [
            ("PATH", "/a"),
            ("WAYLAND_SOCKET", "9"),
            ("COSMIC_PANEL_SIZE", "M"),
            ("NOTIFY_SOCKET", "/x"),
            ("ICED_BACKEND", "tiny-skia"),
            ("LANG", "pt_BR.UTF-8"),
            ("MEMORY_PRESSURE_WATCH", "/y"),
        ];
        let out = session_env_filter(owned(&env));
        assert_eq!(pairs(&out), [("LANG", "pt_BR.UTF-8"), ("PATH", "/a")]); // sorted by name
    }

    /// The only test that touches the process-wide session environment.
    #[test]
    fn the_reported_session_environment_wins_over_the_units_and_extra_wins_over_both() {
        // While nothing was reported: this process's environment, filtered and sorted.
        let unit = session_env_filter(
            std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))),
        );
        assert_eq!(launch_env(&[]), unit);
        assert!(unit.iter().any(|(k, _)| k == "PATH"), "the test environment has a PATH");

        set_session_env(owned(&[
            ("PATH", "/reported"),
            ("ONLY_REPORTED", "r"),
            ("SHARED", "reported"),
            ("NOTIFY_SOCKET", "/x"),
        ]));
        let out = launch_env(&owned(&[("SHARED", "extra"), ("ONLY_EXTRA", "e")]));
        assert_eq!(
            pairs(&out),
            [("ONLY_EXTRA", "e"), ("ONLY_REPORTED", "r"), ("PATH", "/reported"), ("SHARED", "extra")]
        );
    }

    #[test]
    fn a_launched_program_gets_exactly_the_given_environment() {
        let path = std::env::var("PATH").expect("the test environment has a PATH");
        let env = owned(&[("PATH", path.as_str()), ("C3_MARK", "1")]);
        let output = launch_command(&["env".to_string()], &env)
            .expect("a command line with a program")
            .stdout(Stdio::piped())
            .output()
            .expect("`env` runs");
        assert!(output.status.success(), "`env` failed: {:?}", output.status);
        let text = String::from_utf8_lossy(&output.stdout);
        let mut names: Vec<&str> = text.lines().filter_map(|line| line.split_once('=').map(|(name, _)| name)).collect();
        names.sort_unstable();
        assert_eq!(names, ["C3_MARK", "PATH"], "only the given names, not this process's (HOME, USER, CARGO_*…)");
        assert!(text.lines().any(|line| line == "C3_MARK=1"));
    }

    #[test]
    fn an_empty_command_line_has_no_command() {
        assert!(launch_command(&[], &[]).is_none());
    }

    #[test]
    fn a_helper_runs_in_a_scope_of_its_own() {
        let argv = scoped_argv("xdg-open", &["/tmp".into()]);
        assert_eq!(&argv[..6], ["systemd-run", "--user", "--scope", "--collect", "--quiet", "--"]);
        assert_eq!(&argv[6..], marked(&owned_words(&["xdg-open", "/tmp"])[..]));
    }

    fn owned_words(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    #[test]
    fn the_marker_says_reached_on_fd_3_and_becomes_the_program() {
        let argv = marked(&owned_words(&["xdg-open", "a b"]));
        assert_eq!(&argv[..2], ["sh", "-c"]);
        assert_eq!(argv[2], r#"trap '' PIPE; printf . >&3; trap - PIPE; exec "$@" 3>&-"#);
        assert_eq!(&argv[3..], ["sh", "xdg-open", "a b"], "the program and its arguments follow as words, unquoted");
    }

    /// One `Mark` through the marker for real: the byte comes, and the program does not hold fd 3.
    #[tokio::test]
    async fn the_marker_writes_one_byte_and_closes_the_pipe_for_the_program() {
        let mark = Mark::new().expect("a pipe");
        // `ls /proc/self/fd` lists what the program was left with: fd 3 must not be among it.
        let mut command = launch_command(
            // fd 3 is closed for the program, and SIGPIPE is back to its default (bit 13 of SigIgn is 0x1000).
            &marked(&owned_words(&[
                "sh",
                "-c",
                "test ! -e /proc/self/fd/3; while read k v; do [ \"$k\" = SigIgn: ] && m=$v; done < /proc/self/status; \
                 test $(( 0x$m & 0x1000 )) -eq 0",
            ])),
            &env_with_real_path(&[]),
        )
        .expect("a command line");
        mark.attach(&mut command);
        let mut child = command.spawn().expect("sh starts");
        let reader = mark.into_reader();
        assert_eq!(await_word(reader, Duration::from_secs(5)).await, Word::Reached);
        assert!(child.wait().expect("sh ends").success(), "the program had no fd 3");
    }

    #[tokio::test]
    async fn no_byte_before_the_end_is_silence_and_no_end_is_a_timeout() {
        let silent = Mark::new().expect("a pipe");
        let mut command = launch_command(&owned_words(&["true"]), &env_with_real_path(&[])).expect("a command line");
        silent.attach(&mut command);
        command.spawn().expect("`true` starts").wait().expect("`true` ends");
        assert_eq!(await_word(silent.into_reader(), Duration::from_secs(5)).await, Word::Silent);

        let slow = Mark::new().expect("a pipe");
        let mut command = launch_command(&owned_words(&["sleep", "2"]), &env_with_real_path(&[])).expect("a command line");
        slow.attach(&mut command);
        let mut child = command.spawn().expect("`sleep` starts");
        assert_eq!(await_word(slow.into_reader(), Duration::from_millis(200)).await, Word::TimedOut);
        child.kill().expect("sleep is killed");
        let _ = child.wait();
    }

    fn env_with_real_path(extra: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut env = owned(&[("PATH", std::env::var("PATH").expect("the test environment has a PATH").as_str())]);
        env.extend(owned(extra));
        env
    }

    /// The `PATH` that finds the fake `systemd-run` in `dir` first.
    fn env_with_fake(dir: &Path) -> Vec<(String, String)> {
        let path = format!("{}:{}", dir.display(), std::env::var("PATH").expect("the test environment has a PATH"));
        owned(&[("PATH", path.as_str())])
    }

    fn runs_in(dir: &Path) -> usize {
        std::fs::read_to_string(dir.join("runs")).map(|text| text.lines().count()).unwrap_or(0)
    }

    /// Waits until the program has run `runs` times (at most 5 s), then 1.5 s more to catch a duplicate;
    /// returns how many times it ran.
    fn runs_after_waiting(dir: &Path, runs: usize) -> usize {
        let deadline = Instant::now() + Duration::from_secs(5);
        while runs_in(dir) < runs && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(1500));
        runs_in(dir)
    }

    #[test]
    fn a_helper_still_runs_once_when_systemd_run_fails() {
        let scratch = testing::Scratch::new("helper-fail");
        testing::fake_systemd_run(scratch.path(), testing::FAILS);
        let line = format!("echo x >> {}/runs", scratch.path().display());
        command_with_env("sh", &owned_words(&["-c", &line]), &env_with_fake(scratch.path()));
        assert_eq!(runs_after_waiting(scratch.path(), 1), 1, "the helper runs exactly once");
    }

    #[test]
    fn a_helper_runs_once_without_a_second_start_when_systemd_run_works() {
        let scratch = testing::Scratch::new("helper-works");
        testing::fake_systemd_run(scratch.path(), testing::RUNS);
        let line = format!("echo x >> {}/runs", scratch.path().display());
        command_with_env("sh", &owned_words(&["-c", &line]), &env_with_fake(scratch.path()));
        assert_eq!(runs_after_waiting(scratch.path(), 1), 1, "the helper runs exactly once");
    }

    /// What the reaper does with a collected helper, here on this thread: looks again every 20 ms until settled.
    /// Also says how many times it had to look again.
    fn settle(mut retry: Retry) -> (Option<Child>, usize) {
        let mut waits = 0;
        loop {
            match retry.step(Instant::now()) {
                Step::Done(child) => return (child, waits),
                Step::Listen(again) => {
                    waits += 1;
                    retry = again;
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }

    #[test]
    fn a_pipe_still_held_is_not_yet_and_then_the_verdict() {
        let scratch = testing::Scratch::new("helper-held-step");
        let Held { mut child, retry } =
            start_with_a_copy_of_the_pipe_held(scratch.path(), testing::FAILS, Duration::from_millis(300));
        child.wait().expect("the fake ends");
        let retry = retry.expect("a marked helper");
        assert_eq!(word_now(&retry.read), Word::NotYet, "a holder of the write end is not a verdict");
        let ((relaunched, waits), warns) = testing::capture_warnings(|| settle(retry));
        assert!(waits >= 1, "it looked again at least once");
        let mut relaunched = relaunched.expect("started again, directly");
        relaunched.wait().expect("the helper ends");
        assert_eq!(runs_in(scratch.path()), 1);
        assert!(warns.iter().any(|warn| warn.contains("systemd-run exited before starting sh")), "{warns:?}");
    }

    /// A copy of the pipe's write end held for `hold` after `systemd-run` ended, as a process forked at the same
    /// moment by another thread holds it between its fork and its exec.
    fn start_with_a_copy_of_the_pipe_held(dir: &Path, script: &str, hold: Duration) -> Held {
        testing::fake_systemd_run(dir, script);
        let line = format!("echo x >> {}/runs", dir.display());
        let mark = Mark::new().expect("a pipe");
        let copy = mark.write.try_clone().expect("a copy of the write end");
        let held = start_with_mark(mark, "sh", &owned_words(&["-c", &line]), &env_with_fake(dir)).expect("started");
        std::thread::spawn(move || {
            std::thread::sleep(hold);
            drop(copy);
        });
        held
    }

    #[test]
    fn a_helper_is_not_lost_when_a_forked_process_still_holds_the_pipe_as_systemd_run_ends() {
        let scratch = testing::Scratch::new("helper-held");
        let held = start_with_a_copy_of_the_pipe_held(scratch.path(), testing::FAILS, Duration::from_millis(300));
        reap_held(held);
        assert_eq!(runs_after_waiting(scratch.path(), 1), 1, "the helper runs exactly once");
    }

    #[test]
    fn a_helper_is_not_started_twice_when_the_pipe_is_held_a_while_and_the_mark_came() {
        let scratch = testing::Scratch::new("helper-held-reached");
        let held = start_with_a_copy_of_the_pipe_held(scratch.path(), testing::RUNS, Duration::from_millis(300));
        reap_held(held);
        assert_eq!(runs_after_waiting(scratch.path(), 1), 1, "the helper runs exactly once");
    }

    #[test]
    fn the_reaper_says_so_when_it_starts_a_helper_that_systemd_run_never_reached() {
        let scratch = testing::Scratch::new("helper-warn");
        testing::fake_systemd_run(scratch.path(), testing::FAILS);
        let line = format!("echo x >> {}/runs", scratch.path().display());
        let held = start_marked("sh", &owned_words(&["-c", &line]), &env_with_fake(scratch.path())).expect("started");
        let Held { mut child, retry } = held;
        child.wait().expect("the fake ends");
        let (relaunched, warns) = testing::capture_warnings(|| settle(retry.expect("a marked helper")).0);
        let mut relaunched = relaunched.expect("started again, directly");
        relaunched.wait().expect("the helper ends");
        assert_eq!(runs_in(scratch.path()), 1);
        assert!(
            warns.iter().any(|warn| warn.contains("systemd-run exited before starting sh") && warn.contains("our cgroup")),
            "no warning about the failed systemd-run: {warns:?}"
        );

        // A helper that was reached is not started again and says nothing.
        let scratch = testing::Scratch::new("helper-reached");
        testing::fake_systemd_run(scratch.path(), testing::RUNS);
        let line = format!("echo x >> {}/runs", scratch.path().display());
        let Held { mut child, retry } =
            start_marked("sh", &owned_words(&["-c", &line]), &env_with_fake(scratch.path())).expect("started");
        child.wait().expect("the helper ends");
        let (relaunched, warns) = testing::capture_warnings(|| settle(retry.expect("a marked helper")).0);
        assert!(relaunched.is_none() && warns.is_empty(), "nothing to start again: {warns:?}");
        assert_eq!(runs_in(scratch.path()), 1);
    }

    fn reaper_threads() -> usize {
        let Ok(tasks) = std::fs::read_dir("/proc/self/task") else { return 0 };
        tasks
            .filter_map(Result::ok)
            .filter(|task| {
                std::fs::read_to_string(task.path().join("comm")).is_ok_and(|comm| comm.trim() == REAPER_THREAD)
            })
            .count()
    }

    /// The state letter in `/proc/<pid>/stat`; `None` once the process is gone (collected).
    fn state(pid: u32) -> Option<char> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        stat.rsplit_once(')')?.1.trim_start().chars().next()
    }

    #[test]
    fn ended_children_are_collected_without_a_thread_each() {
        let mut pids = Vec::new();
        for _ in 0..20 {
            let child = std::process::Command::new("true").spawn().expect("`true` starts");
            pids.push(child.id());
            reap(child);
        }
        // `true` ends at once, but a child that has not ended yet is not a zombie yet: wait until
        // every one is gone (or 3 s), so a missing collector shows as zombies, not as a lucky check.
        let deadline = Instant::now() + Duration::from_secs(3);
        while pids.iter().any(|pid| state(*pid).is_some()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        let left: Vec<(u32, Option<char>)> =
            pids.iter().map(|pid| (*pid, state(*pid))).filter(|(_, state)| state.is_some()).collect();
        assert!(left.is_empty(), "children not collected within 3 s (pid, state): {left:?}");
        assert!(reaper_threads() <= 1, "one reaper thread for all children, found {}", reaper_threads());
    }
}

/// Shared by the tests of the launchers: a scratch directory, a fake `systemd-run`, and the warnings a
/// closure logged.
#[cfg(test)]
pub(crate) mod testing {
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::layer::SubscriberExt;

    /// A fake `systemd-run` that ends with status 1 before running anything.
    pub const FAILS: &str = "#!/bin/sh\nexit 1\n";

    /// A fake `systemd-run` that drops its options up to `--` and runs the rest, as the real one does.
    pub const RUNS: &str = "#!/bin/sh\nwhile [ \"$1\" != \"--\" ]; do shift; done\nshift\nexec \"$@\"\n";

    /// A fake `systemd-run` that is slow (about 1 s) and then runs the rest, as the real one does.
    pub const SLOW: &str =
        "#!/bin/sh\nsleep 1\nwhile [ \"$1\" != \"--\" ]; do shift; done\nshift\nexec \"$@\"\n";

    /// A fake `systemd-run` that holds on and never reaches the program.
    pub const HANGS: &str = "#!/bin/sh\nexec sleep 3\n";

    /// A scratch directory of its own (named after the test and this process), removed on drop.
    pub struct Scratch(PathBuf);

    impl Scratch {
        pub fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("c3-{label}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("scratch directory");
            Self(dir)
        }

        pub fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Writes an executable (0755) `systemd-run` with `script` into `dir`.
    pub fn fake_systemd_run(dir: &Path, script: &str) {
        let path = dir.join("systemd-run");
        std::fs::write(&path, script).expect("fake systemd-run");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod fake systemd-run");
    }

    struct Warnings(Arc<Mutex<Vec<String>>>);

    struct Message(String);

    impl tracing::field::Visit for Message {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                self.0 = format!("{value:?}");
            }
        }
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Warnings {
        fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
            if *event.metadata().level() == tracing::Level::WARN {
                let mut message = Message(String::new());
                event.record(&mut message);
                self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push(message.0);
            }
        }
    }

    /// Runs `body` on this thread and returns its value with the warnings it logged here.
    pub fn capture_warnings<T>(body: impl FnOnce() -> T) -> (T, Vec<String>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(Warnings(seen.clone()));
        let value = tracing::subscriber::with_default(subscriber, body);
        let warnings = seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
        (value, warnings)
    }
}
