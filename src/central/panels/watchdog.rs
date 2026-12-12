// SPDX-License-Identifier: GPL-3.0-only

//! Telling systemd the host is up and its UI alive: the one copy lives in
//! `shared::sd_notify`; this keeps the panels' host's names for it.

pub use crate::shared::sd_notify::{beat, period, ready};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::sd_notify::period_of;
    use std::os::unix::net::UnixDatagram;
    use std::time::Duration;

    #[test]
    fn beats_at_half_the_limit_and_only_for_the_process_watched() {
        assert_eq!(period_of(Some("20000000"), None, 7), Some(Duration::from_secs(10)));
        assert_eq!(period_of(Some("20000000"), Some("7"), 7), Some(Duration::from_secs(10)));
        assert_eq!(period_of(Some("20000000"), Some("8"), 7), None);
        assert_eq!(period_of(None, None, 7), None);
        assert_eq!(period_of(Some("0"), None, 7), None);
        assert_eq!(period_of(Some("x"), None, 7), None);
    }

    #[test]
    fn the_notification_reaches_the_socket() {
        let dir = std::env::temp_dir().join(format!("central-notify-{}", std::process::id()));
        _ = std::fs::create_dir_all(&dir);
        let path = dir.join("notify");
        _ = std::fs::remove_file(&path);
        let socket = UnixDatagram::bind(&path).unwrap();
        // SAFETY: this test alone reads NOTIFY_SOCKET.
        unsafe { std::env::set_var("NOTIFY_SOCKET", &path) };
        ready();
        let mut buf = [0u8; 32];
        let n = socket.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"READY=1");
        _ = std::fs::remove_dir_all(&dir);
    }
}
