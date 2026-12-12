// SPDX-License-Identifier: GPL-3.0-only

//! Running the system's programs, wpctl, pactl, cosmic-randr…: directly, or
//! from a Flatpak sandbox, which has none of them, on the host through
//! `flatpak-spawn --host`.

use std::sync::LazyLock;

static FLATPAK: LazyLock<bool> =
    LazyLock::new(|| std::path::Path::new("/.flatpak-info").exists());

pub fn in_flatpak() -> bool {
    *FLATPAK
}

/// A host program, with these environment variables. In a sandbox the
/// program ends with the applet, as it would outside.
pub fn command(program: &str, env: &[(&str, &str)]) -> tokio::process::Command {
    if in_flatpak() {
        let mut command = tokio::process::Command::new("flatpak-spawn");
        command.args(["--host", "--watch-bus"]);
        for (key, value) in env {
            command.arg(format!("--env={key}={value}"));
        }
        command.arg(program);
        command
    } else {
        let mut command = tokio::process::Command::new(program);
        command.envs(env.iter().copied());
        command
    }
}

/// What `spawn` hands to `shared::spawn::command`: the program and its arguments, with
/// `flatpak-spawn --host` in front when in a sandbox.
fn spawn_argv(sandboxed: bool, program: &str, args: &[&str]) -> (String, Vec<String>) {
    let args = args.iter().map(|arg| (*arg).to_owned());
    if sandboxed {
        let argv = ["--host".to_owned(), program.to_owned()].into_iter().chain(args).collect();
        ("flatpak-spawn".to_owned(), argv)
    } else {
        (program.to_owned(), args.collect())
    }
}

/// Start a host program and leave it be: `shared::spawn::command` (the session's environment, a
/// scope of its own, collected by the one reaper thread).
pub fn spawn(program: &str, args: &[&str]) {
    let (program, args) = spawn_argv(in_flatpak(), program, args);
    crate::shared::spawn::command(&program, &args);
}

/// A file on the host: the sandbox has its own /tmp, where browsers leave
/// covers.
pub async fn read(path: &std::path::Path) -> Option<Vec<u8>> {
    if in_flatpak() {
        let output = command("cat", &[]).arg(path).output().await.ok()?;
        output.status.success().then_some(output.stdout)
    } else {
        tokio::fs::read(path).await.ok()
    }
}

/// When a file on the host last changed, in seconds since the epoch.
pub async fn modified(path: &std::path::Path) -> Option<u64> {
    if in_flatpak() {
        let output = command("stat", &[]).args(["-c", "%Y"]).arg(path).output().await.ok()?;
        String::from_utf8_lossy(&output.stdout).trim().parse().ok()
    } else {
        let modified = tokio::fs::metadata(path).await.ok()?.modified().ok()?;
        modified
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|d| d.as_secs())
    }
}

#[cfg(test)]
mod tests {
    use super::spawn_argv;

    #[test]
    fn outside_a_sandbox_the_program_is_run_as_it_is() {
        assert_eq!(
            spawn_argv(false, "wpctl", &["set-mute", "@DEFAULT_AUDIO_SINK@", "1"]),
            ("wpctl".to_owned(), vec!["set-mute".to_owned(), "@DEFAULT_AUDIO_SINK@".to_owned(), "1".to_owned()])
        );
    }

    #[test]
    fn in_a_sandbox_it_is_run_on_the_host() {
        assert_eq!(
            spawn_argv(true, "wpctl", &["status"]),
            ("flatpak-spawn".to_owned(), vec!["--host".to_owned(), "wpctl".to_owned(), "status".to_owned()])
        );
        assert_eq!(spawn_argv(true, "cosmic-ext-hot-edge-daemon", &[]).1, ["--host", "cosmic-ext-hot-edge-daemon"]);
    }
}
