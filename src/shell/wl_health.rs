// SPDX-License-Identifier: GPL-3.0-only

//! Health of the Wayland connection.
//!
//! The windows' service reconnects on its own when the compositor restarts. When there is no
//! compositor to come back to (the session ended), it would retry for ever, logging each try;
//! so a connection that stays down for [`GIVE_UP_AFTER`] ends the process.
//!
//! iced's own connection (the one every surface of the process is drawn on) is never reconnected:
//! when it fails (the compositor went away, `Broken pipe`; or the client's object map broke,
//! `Invalid argument`), iced's dispatch thread logs the error in a loop with no pause and the
//! renderer panics a few milliseconds later. [`is_fatal`] recognises that error in the log and
//! [`connection_failed`] ends the process at once, so its supervisor (systemd, or the panel for an
//! applet) starts it again.

use std::io::Write;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How long the connection may stay down before the process gives up.
pub const GIVE_UP_AFTER: Duration = Duration::from_secs(10);

/// The compositor is gone when the windows' service could not connect for [`GIVE_UP_AFTER`] in a
/// row: `first_failure` is when the streak of failures began.
pub fn gone(first_failure: Option<Instant>, now: Instant) -> bool {
    first_failure.is_some_and(|first| now.saturating_duration_since(first) >= GIVE_UP_AFTER)
}

/// Folds one attempt into the streak. A good connection forgets it; a failure starts it only if
/// there is none yet, so later failures do not push the start forward. True when it is `gone`.
fn note(first_failure: &mut Option<Instant>, connected: bool, now: Instant) -> bool {
    if connected {
        *first_failure = None;
        return false;
    }
    let first = *first_failure.get_or_insert(now);
    gone(Some(first), now)
}

/// The log target of the dispatch thread of iced's own connection (iced_winit's Wayland event loop).
pub const SCTK_TARGET: &str = "iced_winit::platform_specific::wayland::event_loop";

/// Whether a log event says the main Wayland connection is dead. The dispatch thread logs
/// "SCTK dispatch error" at error level, in a loop, and every error of that kind seen in practice
/// (`Invalid argument`, `Broken pipe`) is permanent, so any of them is fatal. The target must match
/// exactly, and the phrase must start the message: another target or another message of the same
/// target (such as "SCTK failed to send Control::AboutToWait") is not this error.
pub fn is_fatal(target: &str, level: tracing::Level, message: &str) -> bool {
    target == SCTK_TARGET
        && level == tracing::Level::ERROR
        && message.starts_with("SCTK dispatch error")
}

/// Ends the process because the main Wayland connection failed: writes one line to stderr and
/// exits with 1, so systemd (or the panel, for an applet) starts the process again.
///
/// It is `_exit`, not `std::process::exit`, because the caller is the log layer on the dispatch
/// thread while the main thread is about to panic in the renderer, on a connection that is broken:
/// the `atexit` handlers of the graphics drivers, run from another thread over that connection,
/// can hang, and a hung process is never restarted. This and [`report`] are the only two places
/// where the project ends the process on its own.
pub fn connection_failed(message: &str) -> ! {
    // A line that cannot be written (stderr closed) is not worth failing for: the exit matters.
    let _ = writeln!(
        std::io::stderr(),
        "wayland: the connection to the compositor failed ({message}): exiting with 1 to be restarted"
    );
    // SAFETY: `_exit` has no preconditions; it ends the process without running destructors or
    // `atexit` handlers, which is the intent, and nothing after it runs.
    unsafe { libc::_exit(1) }
}

/// When the current streak of failed connections began.
static FIRST_FAILURE: Mutex<Option<Instant>> = Mutex::new(None);

/// Called by the windows' service on each failed and each good connection; when `gone`, logs once
/// and ends the process with code 1.
pub fn report(connected: bool) {
    let gone = {
        let mut first = FIRST_FAILURE.lock().unwrap_or_else(PoisonError::into_inner);
        note(&mut first, connected, Instant::now())
    };
    if gone {
        tracing::error!(
            "no Wayland compositor for {} s: giving up",
            GIVE_UP_AFTER.as_secs()
        );
        // One of the two places the project ends the process on its own (the other is
        // `connection_failed`): with no compositor the session is over, so there is nothing to
        // serve. Exiting with 1 lets systemd restart the unit if the session is still there; if it
        // is not, the unit stops together with the session.
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC: Duration = Duration::from_secs(1);

    #[test]
    fn gone_needs_a_first_failure_that_is_old_enough() {
        let t = Instant::now();
        assert!(!gone(None, t + 100 * SEC));
        assert!(!gone(Some(t), t));
        assert!(!gone(Some(t), t + GIVE_UP_AFTER - Duration::from_millis(1)));
        assert!(gone(Some(t), t + GIVE_UP_AFTER));
        // A clock that reads earlier than the first failure is not "gone".
        assert!(!gone(Some(t + 5 * SEC), t));
    }

    #[test]
    fn ten_seconds_without_a_compositor_is_gone_and_one_good_connection_resets_it() {
        let t = Instant::now();
        let mut first = None;
        assert!(!note(&mut first, false, t));
        assert!(!note(&mut first, false, t + 9 * SEC));
        // Later failures do not move the start of the streak.
        assert_eq!(first, Some(t));
        assert!(note(&mut first, false, t + 10 * SEC));

        // One good connection forgets the streak: the next failure starts a new one.
        let mut first = None;
        assert!(!note(&mut first, false, t));
        assert!(!note(&mut first, false, t + 9 * SEC));
        assert!(!note(&mut first, true, t + 9 * SEC));
        assert_eq!(first, None);
        assert!(!note(&mut first, false, t + 12 * SEC));
        assert!(!note(&mut first, false, t + 21 * SEC));
        assert!(note(&mut first, false, t + 22 * SEC));
    }

    #[test]
    fn the_real_sctk_dispatch_errors_are_fatal() {
        for message in [
            "SCTK dispatch error: other error during loop operation: underlying IO error: Invalid argument (os error 22)",
            "SCTK dispatch error: underlying IO error: Invalid argument (os error 22)",
            "SCTK dispatch error: underlying IO error: Broken pipe (os error 32)",
        ] {
            assert!(
                is_fatal(SCTK_TARGET, tracing::Level::ERROR, message),
                "{message}"
            );
        }
    }

    #[test]
    fn only_the_exact_target_level_and_start_of_message_are_fatal() {
        let text = "SCTK dispatch error: underlying IO error: Broken pipe (os error 32)";
        let error = tracing::Level::ERROR;
        // Same text, another origin.
        assert!(!is_fatal("cosmic_taskbar::shell::app", error, text));
        // Targets that only look like the one of the event loop.
        assert!(!is_fatal(
            "iced_winit::platform_specific::wayland::event_loop_extra",
            error,
            text
        ));
        assert!(!is_fatal(
            "iced_winit::platform_specific::wayland",
            error,
            text
        ));
        assert!(!is_fatal("", error, text));
        // The other message of the same target, which is not fatal.
        assert!(!is_fatal(
            SCTK_TARGET,
            error,
            "SCTK failed to send Control::AboutToWait. x"
        ));
        // The phrase must start the message.
        assert!(!is_fatal(SCTK_TARGET, error, " SCTK dispatch error"));
        assert!(!is_fatal(SCTK_TARGET, error, "x SCTK dispatch error"));
        assert!(!is_fatal(SCTK_TARGET, error, ""));
        // Only an error is fatal.
        assert!(!is_fatal(SCTK_TARGET, tracing::Level::WARN, text));
        assert!(!is_fatal(SCTK_TARGET, tracing::Level::INFO, text));
    }

    #[test]
    fn a_good_connection_never_is_gone() {
        let mut first = None;
        assert!(!note(&mut first, true, Instant::now()));
        assert_eq!(first, None);
    }
}
