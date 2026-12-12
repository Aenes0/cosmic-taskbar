// SPDX-License-Identifier: GPL-3.0-only

//! Telling systemd a process is up and its UI alive (sd_notify), when run by
//! its unit: the beat comes from the UI's own loop, so a stuck UI misses it
//! and systemd restarts the process, the rest of the desktop untouched.
//! The one copy: the shell, the Central's panels and the switcher use it.

use std::os::unix::net::UnixDatagram;
use std::time::Duration;

/// Up and serving.
pub fn ready() {
    notify("READY=1");
}

/// Still alive.
pub fn beat() {
    notify("WATCHDOG=1");
}

/// How often to beat, when systemd watches this process: half its limit.
pub fn period() -> Option<Duration> {
    let usec = std::env::var("WATCHDOG_USEC").ok();
    let pid = std::env::var("WATCHDOG_PID").ok();
    period_of(usec.as_deref(), pid.as_deref(), std::process::id())
}

/// The beat from the watchdog's limit (`WATCHDOG_USEC`) and the process it
/// watches (`WATCHDOG_PID`, absent: this one, `own`).
pub fn period_of(usec: Option<&str>, pid: Option<&str>, own: u32) -> Option<Duration> {
    let usec: u64 = usec?.trim().parse().ok().filter(|u| *u > 0)?;
    if let Some(pid) = pid
        && pid.trim().parse::<u32>().ok() != Some(own)
    {
        return None;
    }
    Some(Duration::from_micros(usec / 2))
}

fn notify(state: &str) {
    let Some(path) = std::env::var_os("NOTIFY_SOCKET") else {
        return;
    };
    let sent = UnixDatagram::unbound().and_then(|socket| {
        let bytes = path.as_encoded_bytes();
        let address = match bytes.strip_prefix(b"@") {
            Some(name) => {
                use std::os::linux::net::SocketAddrExt;
                std::os::unix::net::SocketAddr::from_abstract_name(name)?
            }
            None => std::os::unix::net::SocketAddr::from_pathname(&path)?,
        };
        socket.send_to_addr(state.as_bytes(), &address)
    });
    if let Err(err) = sent {
        tracing::warn!("cannot tell systemd {state}: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn the_beat_is_half_the_watchdog_and_only_for_the_watched_pid() {
        assert_eq!(period_of(Some("20000000"), None, 7), Some(Duration::from_secs(10)));
        assert_eq!(period_of(Some("20000000"), Some("7"), 7), Some(Duration::from_secs(10)));
        assert_eq!(period_of(Some("20000000"), Some("8"), 7), None);
        assert_eq!(period_of(None, None, 7), None);
    }
}
