// SPDX-License-Identifier: GPL-3.0-only

//! Launching a `.desktop` entry's `Exec` line the way libcosmic's `desktop::spawn_desktop_exec`
//! did until libcosmic be7937d: double fork (via `cosmic-launch`), and the application lives in a
//! transient systemd scope of its own, not in our cgroup.
//!
//! The scope is made by `systemd-run --user --scope`, so the process is born inside it: there is no
//! window in which it runs in the shell's cgroup (MemoryMax, no swap, TasksMax), no move that can fail
//! afterwards, and no D-Bus connection opened per launch. The environment is exactly the one given
//! (`spawn::launch_command` clears everything else).
//!
//! A `systemd-run` that cannot start, or that dies before the app, must not swallow the click: the app
//! runs behind the marker of `spawn::marked` (one byte on fd 3 when reached). No byte before end of file
//! means `systemd-run` died first, and the app is started directly, with the same clean environment and
//! a warning that it stays in our cgroup. No word within `MARK_WAIT` is logged and does not start it
//! again (it may only be slow, and a second copy of the app is worse).

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::shared::spawn::{Mark, Word, await_word, launch_command, marked};

/// Makes the scope names of this process unique (the pid separates processes).
static LAUNCHES: AtomicU64 = AtomicU64::new(0);

const SCOPE_DESCRIPTION: &str = "Application launched by COSMIC";

/// How long to wait for the marker's byte before giving up on knowing.
const MARK_WAIT: Duration = Duration::from_secs(5);

/// Starts `exec` (a desktop entry `Exec` line, field codes dropped) detached, with exactly `env`.
/// `terminal` wraps it in the user's terminal; `app_id` names the scope.
pub async fn spawn_desktop_exec(exec: impl AsRef<str>, env: Vec<(String, String)>, app_id: Option<&str>, terminal: bool) {
    launch(exec.as_ref(), &env, app_id, terminal, MARK_WAIT).await;
}

/// `spawn_desktop_exec` with the time to wait for the marker given.
async fn launch(exec: &str, env: &[(String, String)], app_id: Option<&str>, terminal: bool, wait: Duration) {
    let Some(plain) = plain_argv(exec, terminal) else { return };
    let program = plain[0].clone();
    let mark = match Mark::new() {
        Ok(mark) => mark,
        Err(err) => {
            tracing::warn!("no pipe to follow {program} through systemd-run ({err}); started directly, it stays in our cgroup");
            start_directly(&plain, env).await;
            return;
        }
    };
    // https://systemd.io/DESKTOP_ENVIRONMENTS
    let Some(mut command) = launch_command(&scoped_argv(app_id, &plain), env) else { return };
    mark.attach(&mut command);
    let spawned = cosmic_launch::process::spawn(command).await.is_some();
    let reader = mark.into_reader();
    if !spawned {
        tracing::warn!("systemd-run did not start for {program}; started directly, it stays in our cgroup");
    } else {
        match await_word(reader, wait).await {
            Word::Reached => return,
            Word::Silent => tracing::warn!(
                "systemd-run exited before starting {program}; started directly, it stays in our cgroup"
            ),
            Word::TimedOut => {
                tracing::warn!("no word from systemd-run after {} s about {program}; not started again", wait.as_secs_f32());
                return;
            }
            Word::Unknown | Word::NotYet => {
                tracing::warn!("cannot read what systemd-run did about {program}; not started again");
                return;
            }
        }
    }
    start_directly(&plain, env).await;
}

/// `plain` without systemd-run or marker, with `env`; says so when it does not start either.
async fn start_directly(plain: &[String], env: &[(String, String)]) {
    let started = match launch_command(plain, env) {
        Some(command) => cosmic_launch::process::spawn(command).await.is_some(),
        None => false,
    };
    if !started {
        tracing::warn!("{}: the app did not start", plain[0]);
    }
}

/// The command line of an `Exec` string without field codes: the program, then its arguments.
/// `None` when there is no program, or it is an `NAME=value` assignment (not a program).
fn plain_argv(exec: &str, terminal: bool) -> Option<Vec<String>> {
    let term_exec;
    let exec_str = if terminal {
        let term = cosmic_settings_config::shortcuts::context()
            .ok()
            .and_then(|config| {
                cosmic_settings_config::shortcuts::system_actions(&config)
                    .get(&cosmic_settings_config::shortcuts::action::System::Terminal)
                    .cloned()
            })
            .unwrap_or_else(|| String::from("cosmic-term"));
        term_exec = format!("{term} -e {exec}");
        &term_exec
    } else {
        exec
    };

    let mut words = shlex::Shlex::new(exec_str);
    let executable = match words.next() {
        Some(executable) if !executable.contains('=') => executable,
        _ => return None,
    };
    // Field codes (%f, %U, ...) have no meaning here: nothing to open with.
    Some(std::iter::once(executable).chain(words.filter(|arg| !arg.starts_with('%'))).collect())
}

/// `plain` run in its own scope: ["systemd-run", "--user", "--scope", "--collect", "--quiet",
/// "--unit=app-cosmic-<escaped id>-<pid>_<n>.scope", "--description=Application launched by COSMIC",
/// "--", "sh", "-c", <marker>, "sh", program, args…] (`spawn::marked`). `<escaped id>` is `app_id`, or the
/// program without it.
fn scoped_argv(app_id: Option<&str>, plain: &[String]) -> Vec<String> {
    let name = app_id.or_else(|| plain.first().map(String::as_str)).unwrap_or_default();
    let unit = format!(
        "app-cosmic-{}-{}_{}.scope",
        escape_unit_name(name),
        std::process::id(),
        LAUNCHES.fetch_add(1, Ordering::Relaxed)
    );
    ["systemd-run", "--user", "--scope", "--collect", "--quiet"]
        .into_iter()
        .map(String::from)
        .chain([format!("--unit={unit}"), format!("--description={SCOPE_DESCRIPTION}"), "--".to_string()])
        .chain(marked(plain))
        .collect()
}

/// `systemd-escape` for a unit name part: every byte outside [A-Za-z0-9_.:] (so `-` and `/` too)
/// becomes `\xNN`, lower-case hex.
fn escape_unit_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b':') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("\\x{byte:02x}"));
        }
    }
    out
}

/// The scope name inside `argv`'s `--unit=` argument.
#[cfg(test)]
fn unit_of(argv: &[String]) -> &str {
    argv.iter().find_map(|arg| arg.strip_prefix("--unit=")).expect("a --unit= argument")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::spawn::DROPPED;
    use std::collections::BTreeSet;
    use crate::shared::spawn::testing::{self, Scratch};
    use std::path::Path;
    use std::time::{Duration, Instant};

    fn strings(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    #[test]
    fn the_scope_name_escapes_what_systemd_would_escape() {
        assert_eq!(escape_unit_name("org.foo-bar/x"), "org.foo\\x2dbar\\x2fx");
        assert_eq!(escape_unit_name("a_b:c.d"), "a_b:c.d");
        assert_eq!(escape_unit_name("é"), "\\xc3\\xa9");
    }

    #[test]
    fn the_app_is_started_by_systemd_run_in_a_scope_named_after_its_id() {
        let plain = plain_argv("firefox --new-window %u %F", false).expect("a program");
        assert_eq!(plain, strings(&["firefox", "--new-window"]), "field codes are dropped");

        let argv = scoped_argv(Some("org.foo-bar/x"), &plain);
        assert_eq!(&argv[..5], ["systemd-run", "--user", "--scope", "--collect", "--quiet"]);
        let unit = unit_of(&argv);
        let prefix = "app-cosmic-org.foo\\x2dbar\\x2fx-";
        let suffix = ".scope";
        assert!(unit.starts_with(prefix) && unit.ends_with(suffix), "unexpected unit {unit}");
        let (pid, n) = unit[prefix.len()..unit.len() - suffix.len()].split_once('_').expect("<pid>_<n>");
        assert_eq!(pid, std::process::id().to_string());
        n.parse::<u64>().expect("<n> is a number");
        assert_eq!(&argv[6..8], ["--description=Application launched by COSMIC", "--"]);
        assert_eq!(argv[8..], marked(&plain)[..], "the app runs behind the marker");

        // Without an app id the program names the scope; every launch gets its own name.
        let other = scoped_argv(None, &plain);
        assert!(unit_of(&other).starts_with("app-cosmic-firefox-"), "unexpected unit {}", unit_of(&other));
        assert_ne!(unit_of(&other), unit_of(&scoped_argv(None, &plain)));
    }

    #[test]
    fn a_program_that_is_an_assignment_is_not_launched() {
        assert_eq!(plain_argv("FOO=1 firefox", false), None);
        assert_eq!(plain_argv("", false), None);
    }

    #[test]
    fn a_terminal_app_runs_inside_the_terminal() {
        let plain = plain_argv("htop -d 5", true).expect("a program");
        assert_eq!(&plain[1..], ["-e", "htop", "-d", "5"], "the configured terminal, then -e and the command");
        let argv = scoped_argv(Some("htop"), &plain);
        assert_eq!(&argv[..5], ["systemd-run", "--user", "--scope", "--collect", "--quiet"]);
        assert_eq!(argv[8..], marked(&plain)[..]);
    }

    /// Reads `path` once it has content and the writer is done (the shell writes it with `>` and
    /// the marker file comes last), within 5 s.
    fn wait_for(path: &Path) -> Option<String> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(text) = std::fs::read_to_string(path) {
                if !text.is_empty() {
                    return Some(text);
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }

    /// Needs the user's systemd (`systemd-run --user`), like the session the shell runs in.
    #[tokio::test]
    async fn a_launched_app_gets_the_given_environment_and_is_born_in_its_own_scope() {
        let scratch = Scratch::new("desktop-exec-e2e");
        let dir = scratch.path().display().to_string();
        let mut env: Vec<(String, String)> = ["PATH", "XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"]
            .iter()
            .filter_map(|name| Some((name.to_string(), std::env::var(name).ok()?)))
            .collect();
        env.push(("C3_MARK".to_string(), "1".to_string()));
        let given: BTreeSet<String> = env.iter().map(|(name, _)| name.clone()).collect();

        // The cgroup file is written last: once it exists, the environment file is complete.
        let exec = format!("sh -c 'env > {dir}/env; echo x >> {dir}/runs; cat /proc/self/cgroup > {dir}/cgroup'");
        spawn_desktop_exec(exec, env, Some("c3-test"), false).await;

        let cgroup = wait_for(&scratch.path().join("cgroup")).expect("the app wrote its cgroup within 5 s");
        let env_text = wait_for(&scratch.path().join("env")).expect("the app wrote its environment within 5 s");

        let names: BTreeSet<String> =
            env_text.lines().filter_map(|line| line.split_once('=').map(|(name, _)| name.to_string())).collect();
        // What `sh` itself adds.
        let own: BTreeSet<String> = ["PWD", "SHLVL", "_", "OLDPWD"].iter().map(|name| name.to_string()).collect();
        // systemd itself gives the new scope an INVOCATION_ID of its own (checked below: never ours).
        let extra: Vec<&String> = names
            .iter()
            .filter(|name| !given.contains(*name) && !own.contains(*name) && name.as_str() != "INVOCATION_ID")
            .collect();
        assert!(extra.is_empty(), "the app inherited more than it was given: {extra:?}");
        assert!(env_text.lines().any(|line| line == "C3_MARK=1"), "the given variable is there: {env_text}");
        for dropped in DROPPED.iter().filter(|name| **name != "INVOCATION_ID") {
            assert!(!names.contains(*dropped), "{dropped} must not reach the app");
        }
        let child_invocation = env_text.lines().find_map(|line| line.strip_prefix("INVOCATION_ID="));
        if let (Some(child), Ok(ours)) = (child_invocation, std::env::var("INVOCATION_ID")) {
            assert_ne!(child, ours, "the app got the shell's INVOCATION_ID, not its own scope's");
        }
        assert!(cgroup.contains("app-cosmic-c3\\x2dtest-"), "not born in its own scope: {cgroup}");
        // The marker reached us through the real systemd-run: the app was not started a second time.
        std::thread::sleep(Duration::from_millis(1500));
        let runs = std::fs::read_to_string(scratch.path().join("runs")).unwrap_or_default();
        assert_eq!(runs.lines().count(), 1, "the app ran more than once: {runs:?}");
    }

    /// Runs `spawn_desktop_exec`-like `launch` on this thread, so the warnings it logs can be read.
    fn launch_capturing(exec: &str, env: &[(String, String)], wait: Duration) -> Vec<String> {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a runtime");
        testing::capture_warnings(|| runtime.block_on(launch(exec, env, Some("c3-fake"), false, wait))).1
    }

    fn env_with_fake(dir: &Path) -> Vec<(String, String)> {
        let path = format!("{}:{}", dir.display(), std::env::var("PATH").expect("the test environment has a PATH"));
        vec![("PATH".to_string(), path)]
    }

    fn runs_after_waiting(dir: &Path, runs: usize) -> usize {
        let count = || std::fs::read_to_string(dir.join("runs")).map(|text| text.lines().count()).unwrap_or(0);
        let deadline = Instant::now() + Duration::from_secs(5);
        while count() < runs && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(1500)); // a second copy would show by now
        count()
    }

    #[test]
    fn an_app_still_starts_once_when_systemd_run_fails_and_the_log_says_why() {
        let scratch = Scratch::new("app-fail");
        testing::fake_systemd_run(scratch.path(), testing::FAILS);
        let dir = scratch.path().display().to_string();
        let warns = launch_capturing(&format!("sh -c 'echo x >> {dir}/runs'"), &env_with_fake(scratch.path()), MARK_WAIT);
        assert_eq!(runs_after_waiting(scratch.path(), 1), 1, "the app runs exactly once");
        assert!(
            warns.iter().any(|warn| warn.contains("systemd-run exited before starting sh") && warn.contains("our cgroup")),
            "no warning about the failed systemd-run: {warns:?}"
        );
    }

    #[test]
    fn an_app_is_not_started_again_when_systemd_run_works() {
        let scratch = Scratch::new("app-works");
        testing::fake_systemd_run(scratch.path(), testing::RUNS);
        let dir = scratch.path().display().to_string();
        let warns = launch_capturing(&format!("sh -c 'echo x >> {dir}/runs'"), &env_with_fake(scratch.path()), MARK_WAIT);
        assert_eq!(runs_after_waiting(scratch.path(), 1), 1, "the app runs exactly once");
        assert!(warns.is_empty(), "nothing to warn about: {warns:?}");
    }

    #[test]
    fn an_app_that_systemd_run_reaches_late_still_starts_once_after_we_stopped_listening() {
        let scratch = Scratch::new("app-slow");
        testing::fake_systemd_run(scratch.path(), testing::SLOW);
        let dir = scratch.path().display().to_string();
        let warns =
            launch_capturing(&format!("sh -c 'echo x >> {dir}/runs'"), &env_with_fake(scratch.path()), Duration::from_millis(300));
        assert!(warns.iter().any(|warn| warn.contains("no word from systemd-run")), "no warning about the wait: {warns:?}");
        // The marker writes after our end of the pipe closed: that must not kill the app (SIGPIPE).
        assert_eq!(runs_after_waiting(scratch.path(), 1), 1, "the app runs exactly once, late");
    }

    #[test]
    fn an_app_is_not_started_again_when_there_is_no_word_in_time() {
        let scratch = Scratch::new("app-hangs");
        testing::fake_systemd_run(scratch.path(), testing::HANGS);
        let dir = scratch.path().display().to_string();
        let warns =
            launch_capturing(&format!("sh -c 'echo x >> {dir}/runs'"), &env_with_fake(scratch.path()), Duration::from_millis(300));
        assert_eq!(runs_after_waiting(scratch.path(), 1), 0, "a slow systemd-run must not get the app started twice");
        assert!(warns.iter().any(|warn| warn.contains("no word from systemd-run")), "no warning about the wait: {warns:?}");
    }
}
