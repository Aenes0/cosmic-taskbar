// SPDX-License-Identifier: GPL-3.0-only

//! cosmic-taskbar: everything the COSMIC panel shows from this project, one
//! program. The shell is the process that runs: it owns every surface a person
//! touches (the taskbar's previews and menus, the Start menu, the Central's
//! panels, the window switcher) and every background service (clipboard,
//! notifications, Logitech, window list, sensors), in supervised threads. What
//! stays outside it are the panel's applets, thin by monitor, and they talk to
//! the shell over its socket. The first argument says which part this process is:
//!
//! - `shell`: the single shell, the process that hosts all of the above;
//! - `taskbar`: the panel's applet with the taskbar;
//! - `start`: the panel's applet with the Start button;
//! - `workspaces`: the panel's applet with the workspaces' button;
//! - `--show-desktop`: the applet with "Show desktop";
//! - `central [flags]`: the Central's applets (`--monitor`, `--corner`, `--show-desktop`, none);
//! - `control-panel`: the native control panel app;
//! - `ctl <verb>`: the minimal client of the shell's socket (shortcuts, debugging);
//! - `--menu`, `--tools`: the shortcuts (Super, Win+X), commands to the shell's Start menu,
//!   sent by the minimal client (`ctl`);
//! - `logi --demo`, `logi --listar-nos`: tools of the Logitech service, which the shell runs.
//!
//! The parts that moved into the shell keep their old command lines, so old shortcuts, panel
//! entries and units still work: `switcher [flags]` and `central --panels` are commands to the
//! shell, sent by the minimal client; `--taskbar-popups`, `central --clipboard`,
//! `central --notifications`, `central --tray` and `logi` without a flag only say that the part is
//! the shell's now, and end well.
//!
//! Called by the old names (`cosmic-ext-applet-taskbar`, `cosmic-ext-applet-start`,
//! `cosmic-ext-applet-central`, `logi-osd`), it is that part, with the arguments it always had.

mod bar;
mod central;
mod control_panel;
mod logi;
mod shared;
mod shell;
mod start;
mod switcher;

use std::process::ExitCode;

/// A part that used to run as a process of its own and is the shell's now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Moved {
    /// The taskbar's popups host.
    TaskbarPopups,
    /// The Central's left and right panels (`central --panels`).
    Panels,
    /// The clipboard's history service.
    Clipboard,
    /// The notifications' daemon.
    Notifications,
    /// The tray of background apps, which is the Central's corner now.
    Tray,
    /// The window switcher (Alt+Tab, `io.github.Aenes0.CosmicSwitcher`).
    Switcher,
    /// The Logitech service (the tools `--demo` and `--listar-nos` are not this).
    Logi,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Taskbar,
    Start,
    /// The workspaces' button.
    Workspaces,
    /// The Central's applets (`--monitor`, `--corner`, `--show-desktop`, the quick settings).
    Central,
    /// Full native COSMIC Control Panel app.
    ControlPanel,
    /// The single shell: one process hosting the parts that used to run apart.
    Shell,
    /// A part that is the shell's now: its old command line forwards or says so, and ends.
    Moved(Moved),
    /// A tool of the Logitech service; its own arguments start at this index.
    Logi(usize),
    /// The minimal client of the shell's socket; its own arguments start at this index (`1` for the
    /// old command lines `--menu` and `--tools`, which are commands themselves).
    Ctl(usize),
}

/// What the Central's command line asks for, when it asks for a part the shell has.
fn moved_central_flag(args: &[&str]) -> Option<Moved> {
    [
        ("--panels", Moved::Panels),
        ("--clipboard", Moved::Clipboard),
        ("--notifications", Moved::Notifications),
        ("--tray", Moved::Tray),
    ]
    .into_iter()
    .find(|(flag, _)| args.contains(flag))
    .map(|(_, moved)| moved)
}

/// The Central's command line (`args` are the words after the program or after `central`).
fn central_mode(args: &[&str]) -> Mode {
    moved_central_flag(args).map_or(Mode::Central, Mode::Moved)
}

/// The Logitech command line: without a tool flag it used to be the service, the shell's now.
/// `from` is the index in the whole command line where its own arguments start.
fn logi_mode(from: usize, args: &[&str]) -> Mode {
    if args.is_empty() { Mode::Moved(Moved::Logi) } else { Mode::Logi(from) }
}

/// The part to run, from the name the program was called by and the arguments after it.
fn mode(program: &str, args: &[&str]) -> Option<Mode> {
    let first_arg = args.first().copied();
    match first_arg {
        Some("taskbar") => return Some(Mode::Taskbar),
        Some("--taskbar-popups") => return Some(Mode::Moved(Moved::TaskbarPopups)),
        Some("start") => return Some(Mode::Start),
        // The Super key's and Win+X's command lines: a command to the shell, nothing more.
        Some("--menu" | "--tools") => return Some(Mode::Ctl(1)),
        Some("workspaces") => return Some(Mode::Workspaces),
        Some("central") => return Some(central_mode(&args[1..])),
        Some("control-panel" | "--control-panel") => return Some(Mode::ControlPanel),
        Some("switcher" | "--switcher") => return Some(Mode::Moved(Moved::Switcher)),
        // Only the Central has these: the panel runs its own executable with them, which is this program.
        Some("--monitor") => return Some(Mode::Central),
        Some("--panels" | "--clipboard" | "--notifications" | "--tray") => {
            return Some(central_mode(args));
        }
        Some("shell") => return Some(Mode::Shell),
        Some("logi") => return Some(logi_mode(2, &args[1..])),
        Some("ctl") => return Some(Mode::Ctl(2)),
        _ => {}
    }
    let name = std::path::Path::new(program)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    match (name, first_arg) {
        ("cosmic-ext-applet-taskbar", _) => Some(Mode::Taskbar),
        ("cosmic-ext-applet-start", _) => Some(Mode::Start),
        ("cosmic-ext-applet-central", _) => Some(central_mode(args)),
        ("logi-osd", _) => Some(logi_mode(1, args)),
        // The Start menu's "show desktop" shortcut, by the new name.
        (_, Some("--show-desktop")) => Some(Mode::Start),
        _ => None,
    }
}

fn exit_code(result: cosmic::iced::Result) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("cosmic-taskbar: {err}");
            ExitCode::FAILURE
        }
    }
}

/// The old command line of a part the shell has: what there is to forward goes to the shell's
/// socket, the rest only says so. Starts no UI and no thread.
fn forward(moved: Moved, args: &[String]) -> ExitCode {
    match moved {
        // A request still made this way goes to the shell's socket, on the screen it names, and is
        // not waited for: what follows `--panels` is the request.
        Moved::Panels => {
            let request = args
                .iter()
                .position(|arg| arg == "--panels")
                .map_or(&[][..], |at| &args[at + 1..]);
            shell::ctl::panels(request)
        }
        // `switcher --show …` and the like are commands to the switcher the shell hosts.
        Moved::Switcher => shell::ctl::switcher(args.get(2..).unwrap_or_default()),
        Moved::TaskbarPopups | Moved::Clipboard | Moved::Notifications | Moved::Tray | Moved::Logi => {
            eprintln!("{}", shell::ctl::NOW_IN_THE_SHELL);
            ExitCode::SUCCESS
        }
    }
}

fn main() -> ExitCode {
    // Before anything else: a panic outside a supervised thread ends the process (the binary is built
    // with `panic = "unwind"`, which alone would leave it half broken). It starts no thread.
    shell::supervisor::install_panic_hook();
    let args: Vec<String> = std::env::args().collect();
    let program = args.first().map(String::as_str).unwrap_or_default();
    let rest: Vec<&str> = args.iter().skip(1).map(String::as_str).collect();
    let mode = mode(program, &rest);
    // The minimal client does nothing else first: it runs from shortcuts and must answer at once.
    if let Some(Mode::Ctl(from)) = mode {
        return shell::ctl::main(program, &args, from);
    }
    // The parts that moved into the shell are commands to it or a line saying so: no surface, no icons.
    if let Some(Mode::Moved(moved)) = mode {
        return forward(moved, &args);
    }
    // Every surface draws its icons from the theme the user chose (libcosmic 1.12 no longer does this).
    shared::icon_theme::apply_user_choice();
    // A part that panics prints where, with file and line, to the journal.
    if std::env::var_os("RUST_BACKTRACE").is_none() {
        // SAFETY: no other thread exists yet (the panic hook starts none).
        unsafe { std::env::set_var("RUST_BACKTRACE", "1") };
    }
    match mode {
        Some(Mode::Taskbar) => exit_code(bar::run()),
        Some(Mode::Start) => exit_code(start::run()),
        Some(Mode::Workspaces) => exit_code(start::run_workspaces()),
        Some(Mode::Central) => exit_code(central::run()),
        Some(Mode::ControlPanel) => exit_code(control_panel::run()),
        Some(Mode::Shell) => exit_code(shell::run()),
        Some(Mode::Logi(from)) => logi::run_service(args.get(from..).unwrap_or_default()),
        // Answered above: they are not started by this program.
        Some(Mode::Ctl(from)) => shell::ctl::main(program, &args, from),
        Some(Mode::Moved(moved)) => forward(moved, &args),
        None => {
            eprintln!(
                "cosmic-taskbar: unknown mode {:?}; use shell, taskbar, start, workspaces, --menu, --tools, --show-desktop, central, control-panel, switcher, logi or ctl",
                args.get(1)
            );
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_argument_picks_the_part() {
        assert_eq!(mode("cosmic-taskbar", &["taskbar"]), Some(Mode::Taskbar));
        assert_eq!(mode("cosmic-taskbar", &["start"]), Some(Mode::Start));
        assert_eq!(mode("cosmic-taskbar", &["workspaces"]), Some(Mode::Workspaces));
        assert_eq!(mode("cosmic-taskbar", &["central"]), Some(Mode::Central));
        assert_eq!(mode("cosmic-taskbar", &["control-panel"]), Some(Mode::ControlPanel));
        assert_eq!(mode("cosmic-taskbar", &["--control-panel"]), Some(Mode::ControlPanel));
    }

    #[test]
    fn the_parts_that_moved_into_the_shell_only_forward() {
        // The popups' host.
        assert_eq!(mode("cosmic-taskbar", &["--taskbar-popups"]), Some(Mode::Moved(Moved::TaskbarPopups)));
        // What the Central used to host, asked of it by name...
        assert_eq!(mode("cosmic-taskbar", &["central", "--panels"]), Some(Mode::Moved(Moved::Panels)));
        assert_eq!(mode("cosmic-taskbar", &["central", "--clipboard"]), Some(Mode::Moved(Moved::Clipboard)));
        assert_eq!(
            mode("cosmic-taskbar", &["central", "--notifications"]),
            Some(Mode::Moved(Moved::Notifications))
        );
        assert_eq!(mode("cosmic-taskbar", &["central", "--tray"]), Some(Mode::Moved(Moved::Tray)));
        // ...the same flags on their own, as the Central's host ran its own executable...
        assert_eq!(mode("/home/a/.local/bin/cosmic-taskbar", &["--panels"]), Some(Mode::Moved(Moved::Panels)));
        assert_eq!(mode("cosmic-taskbar", &["--clipboard"]), Some(Mode::Moved(Moved::Clipboard)));
        assert_eq!(mode("cosmic-taskbar", &["--notifications"]), Some(Mode::Moved(Moved::Notifications)));
        assert_eq!(mode("cosmic-taskbar", &["--tray"]), Some(Mode::Moved(Moved::Tray)));
        // ...and by the Central's old name.
        assert_eq!(
            mode("/home/a/.local/bin/cosmic-ext-applet-central", &["--panels"]),
            Some(Mode::Moved(Moved::Panels))
        );
        assert_eq!(
            mode("/home/a/.local/bin/cosmic-ext-applet-central", &["--tray"]),
            Some(Mode::Moved(Moved::Tray))
        );
        // The window switcher.
        assert_eq!(mode("cosmic-taskbar", &["switcher"]), Some(Mode::Moved(Moved::Switcher)));
        assert_eq!(mode("cosmic-taskbar", &["--switcher"]), Some(Mode::Moved(Moved::Switcher)));
        assert_eq!(mode("cosmic-taskbar", &["switcher", "--show"]), Some(Mode::Moved(Moved::Switcher)));
        // The Logitech service, with no tool flag.
        assert_eq!(mode("cosmic-taskbar", &["logi"]), Some(Mode::Moved(Moved::Logi)));
        assert_eq!(mode("/home/a/.local/bin/logi-osd", &[]), Some(Mode::Moved(Moved::Logi)));
    }

    #[test]
    fn the_logitech_tools_stay_processes_of_their_own() {
        assert_eq!(mode("cosmic-taskbar", &["logi", "--demo"]), Some(Mode::Logi(2)));
        assert_eq!(mode("cosmic-taskbar", &["logi", "--listar-nos"]), Some(Mode::Logi(2)));
        assert_eq!(mode("/home/a/.local/bin/logi-osd", &["--demo"]), Some(Mode::Logi(1)));
        assert_eq!(mode("/home/a/.local/bin/logi-osd", &["--listar-nos"]), Some(Mode::Logi(1)));
    }

    #[test]
    fn the_menu_shortcuts_are_the_minimal_client() {
        assert!(matches!(mode("cosmic-taskbar", &["--menu"]), Some(Mode::Ctl(_))));
        assert!(matches!(mode("/x/cosmic-ext-applet-start", &["--tools"]), Some(Mode::Ctl(_))));
        assert_eq!(mode("/x/cosmic-ext-applet-start", &[]), Some(Mode::Start));
    }

    #[test]
    fn ctl_is_a_part_and_its_arguments_start_after_it() {
        assert_eq!(mode("cosmic-taskbar", &["ctl"]), Some(Mode::Ctl(2)));
    }

    #[test]
    fn shell_is_a_part() {
        assert_eq!(mode("cosmic-taskbar", &["shell"]), Some(Mode::Shell));
    }

    #[test]
    fn the_central_applet_flags_reach_the_central_by_the_new_name_too() {
        // The monitor and the corner are applets of the Central still, run by the panel with
        // these flags, which are `cosmic-taskbar --monitor`.
        assert_eq!(mode("/home/a/.local/bin/cosmic-taskbar", &["--monitor"]), Some(Mode::Central));
        assert_eq!(mode("cosmic-taskbar", &["central", "--monitor"]), Some(Mode::Central));
        assert_eq!(mode("cosmic-taskbar", &["central", "--corner"]), Some(Mode::Central));
        assert_eq!(mode("cosmic-taskbar", &["central", "--show-desktop"]), Some(Mode::Central));
    }

    #[test]
    fn show_desktop_goes_to_the_menu_by_the_new_name_and_to_the_central_by_its_old_one() {
        assert_eq!(mode("cosmic-taskbar", &["--show-desktop"]), Some(Mode::Start));
        assert_eq!(mode("/x/cosmic-ext-applet-start", &["--show-desktop"]), Some(Mode::Start));
        assert_eq!(mode("/x/cosmic-ext-applet-central", &["--show-desktop"]), Some(Mode::Central));
    }

    #[test]
    fn the_old_names_still_work_with_or_without_an_argument() {
        assert_eq!(mode("/home/a/.local/bin/cosmic-ext-applet-start", &[]), Some(Mode::Start));
        assert_eq!(mode("/home/a/.local/bin/cosmic-ext-applet-taskbar", &[]), Some(Mode::Taskbar));
        assert_eq!(mode("/home/a/.local/bin/cosmic-ext-applet-central", &[]), Some(Mode::Central));
        assert_eq!(mode("/home/a/.local/bin/cosmic-ext-applet-central", &["--corner"]), Some(Mode::Central));
    }

    #[test]
    fn an_unknown_mode_is_refused_instead_of_guessed() {
        assert_eq!(mode("cosmic-taskbar", &[]), None);
        assert_eq!(mode("cosmic-taskbar", &["--nonsense"]), None);
        assert_eq!(mode("", &[]), None);
    }
}
