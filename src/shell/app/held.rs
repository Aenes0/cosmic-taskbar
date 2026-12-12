// SPDX-License-Identifier: GPL-3.0-only

//! The window commands that came while the windows' service was between restarts: held, in arrival
//! order, and handed to it once it is back. The channel to the service gives a command back to no
//! one when it is down (it is consumed), so the shell keeps a copy of what it sends and sends the
//! copy again. A command that waited longer than `HOLD_MAX_AGE` (the moment has passed) or that
//! would make more than `HOLD_CAP` wait is discarded, and the caller counts it as lost.
//!
//! An applet is told a command was applied by an acknowledgement that covers every command up to
//! it (the server's mark is the highest `seq` applied). So while a connection has a command held,
//! the acknowledgements of its later commands wait in the same queue, behind it: nothing is
//! acknowledged that was not applied or discarded. Pure logic: the shell hands in the clock and
//! the way to send, and acts on what this says got settled.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::shell::server::ConnId;
use crate::shell::windows::Cmd;

/// Window commands held at once; the oldest goes first.
pub(super) const HOLD_CAP: usize = 16;
/// Held for longer than this, a command is dropped: the moment has passed.
pub(super) const HOLD_MAX_AGE: Duration = Duration::from_secs(2);
/// How often to look again while something is held.
pub(super) const HOLD_RETRY: Duration = Duration::from_millis(100);

/// A copy of a window command the shell may hold and send again; `None` for the ones that cannot
/// be copied (`Token` carries a reply channel) or that never come from an applet.
pub(super) fn replica(cmd: &Cmd) -> Option<Cmd> {
    Some(match cmd {
        Cmd::Activate(id) => Cmd::Activate(id.clone()),
        Cmd::Toggle(id) => Cmd::Toggle(id.clone()),
        Cmd::Minimize(id) => Cmd::Minimize(id.clone()),
        Cmd::Close(id) => Cmd::Close(id.clone()),
        Cmd::CloseMany(ids) => Cmd::CloseMany(ids.clone()),
        Cmd::MinimizeAll => Cmd::MinimizeAll,
        Cmd::RestoreHidden => Cmd::RestoreHidden,
        Cmd::Desktop { output, step } => Cmd::Desktop {
            output: output.clone(),
            step: *step,
        },
        Cmd::SetTiling(_)
        | Cmd::MoveToOutput { .. }
        | Cmd::Capture(_)
        | Cmd::Token { .. }
        | Cmd::Ignore { .. } => return None,
    })
}

/// What became of a held entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Settled {
    /// The service took the command (or it never needed to): the applet may be told.
    Applied,
    /// The command will never be applied: it counts as lost, and is acknowledged all the same.
    Discarded,
}

/// What was settled, in order: the connection, the `seq` of its command, and its fate.
pub(super) type Settles = Vec<(ConnId, u64, Settled)>;

enum What {
    /// A command not yet taken by the service.
    Waiting(Cmd),
    /// An acknowledgement that waits behind an older held command of the same connection.
    Done,
    /// A command pushed out by the cap: it leaves as `Discarded` with the next walk.
    Dropped,
}

struct Entry {
    conn: ConnId,
    seq: u64,
    at: Instant,
    what: What,
}

/// The queue of what waits for the windows' service, oldest first (one queue for all connections,
/// so the order of arrival is kept).
pub(super) struct Held {
    entries: VecDeque<Entry>,
    /// A retry is already scheduled.
    armed: bool,
}

impl Held {
    pub fn new() -> Self {
        Self {
            entries: VecDeque::new(),
            armed: false,
        }
    }

    /// Whether anything of `conn` is held (its acknowledgements must then wait, in order).
    pub fn holds(&self, conn: ConnId) -> bool {
        self.entries.iter().any(|entry| entry.conn == conn)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// A window command of `conn`/`seq`: sent at once when nothing is held and `send` takes it;
    /// otherwise held behind what is (the oldest command is dropped if `HOLD_CAP` would be
    /// exceeded). Returns what got settled, in order, ending with this command's own fate when it
    /// was sent at once.
    pub fn command(
        &mut self,
        conn: ConnId,
        seq: u64,
        cmd: Cmd,
        now: Instant,
        mut send: impl FnMut(Cmd) -> bool,
    ) -> Settles {
        // The ones that cannot be copied are sent once and never held (an applet does not send
        // them; this is only so a new kind of command cannot be lost silently).
        let Some(copy) = replica(&cmd) else {
            let fate = if send(cmd) {
                Settled::Applied
            } else {
                Settled::Discarded
            };
            return vec![(conn, seq, fate)];
        };
        let mut settled = self.flush(now, &mut send);
        if self.entries.is_empty() && send(cmd) {
            settled.push((conn, seq, Settled::Applied));
            return settled;
        }
        self.entries.push_back(Entry {
            conn,
            seq,
            at: now,
            what: What::Waiting(copy),
        });
        while self.waiting() > HOLD_CAP {
            if let Some(oldest) = self
                .entries
                .iter_mut()
                .find(|entry| matches!(entry.what, What::Waiting(_)))
            {
                oldest.what = What::Dropped;
            }
        }
        settled.extend(self.flush(now, send));
        settled
    }

    /// `conn`/`seq` was applied by the UI but `conn` has something held: its acknowledgement waits
    /// behind it (nothing to do if `seq` is itself a held command). Only for a `conn` that
    /// `holds` something.
    pub fn applied_later(&mut self, conn: ConnId, seq: u64, now: Instant) {
        if self
            .entries
            .iter()
            .any(|entry| entry.conn == conn && entry.seq == seq)
        {
            return;
        }
        self.entries.push_back(Entry {
            conn,
            seq,
            at: now,
            what: What::Done,
        });
    }

    /// Walks from the front: an acknowledgement that waited is `Applied`; a dropped command, or one
    /// that waited longer than `HOLD_MAX_AGE`, is `Discarded`; a waiting command is sent again:
    /// taken is `Applied`, refused stops the walk (it and everything behind it stay, in order).
    pub fn flush(&mut self, now: Instant, mut send: impl FnMut(Cmd) -> bool) -> Settles {
        let mut settled = Vec::new();
        while let Some(entry) = self.entries.front() {
            let fate = match &entry.what {
                What::Done => Settled::Applied,
                What::Dropped => Settled::Discarded,
                What::Waiting(_) if now.saturating_duration_since(entry.at) > HOLD_MAX_AGE => {
                    Settled::Discarded
                }
                What::Waiting(cmd) => match replica(cmd) {
                    Some(copy) => {
                        if !send(copy) {
                            break;
                        }
                        Settled::Applied
                    }
                    None => Settled::Discarded,
                },
            };
            settled.push((entry.conn, entry.seq, fate));
            self.entries.pop_front();
        }
        settled
    }

    /// True once per stretch of holding: the caller then schedules one retry after `HOLD_RETRY`.
    pub fn arm(&mut self) -> bool {
        if self.is_empty() || self.armed {
            return false;
        }
        self.armed = true;
        true
    }

    /// The retry fired.
    pub fn disarm(&mut self) {
        self.armed = false;
    }

    fn waiting(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| matches!(entry.what, What::Waiting(_)))
            .count()
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use tokio::sync::oneshot;

    use super::*;
    use crate::shell::desktop::DesktopStep;
    use crate::shell::server::ConnId;
    use crate::shell::windows::Cmd;

    /// The windows' service as the tests see it: up or between restarts, and what it was handed.
    struct Service {
        up: bool,
        got: Vec<String>,
    }

    impl Service {
        fn new(up: bool) -> Self {
            Self { up, got: Vec::new() }
        }

        fn send(&mut self, cmd: Cmd) -> bool {
            if self.up {
                self.got.push(format!("{cmd:?}"));
            }
            self.up
        }
    }

    fn activate(id: &str) -> Cmd {
        Cmd::Activate(id.to_string())
    }

    fn debug(cmd: Cmd) -> String {
        format!("{cmd:?}")
    }

    const C1: ConnId = ConnId(1);
    const C2: ConnId = ConnId(2);

    #[test]
    fn a_command_goes_straight_through_when_the_service_is_up() {
        let mut held = Held::new();
        let mut service = Service::new(true);
        let settled = held.command(C1, 1, activate("a"), Instant::now(), |c| service.send(c));
        assert_eq!(settled, vec![(C1, 1, Settled::Applied)]);
        assert_eq!(service.got, vec![debug(activate("a"))]);
        assert!(held.is_empty());
        assert!(!held.holds(C1));
    }

    #[test]
    fn a_command_is_held_while_the_service_is_down_and_sent_when_it_is_back() {
        let mut held = Held::new();
        let mut service = Service::new(false);
        let t0 = Instant::now();
        let settled = held.command(C1, 1, activate("a"), t0, |c| service.send(c));
        assert!(settled.is_empty());
        assert!(held.holds(C1));
        assert!(!held.holds(C2));
        assert!(service.got.is_empty());

        service.up = true;
        let settled = held.flush(t0 + Duration::from_millis(100), |c| service.send(c));
        assert_eq!(settled, vec![(C1, 1, Settled::Applied)]);
        assert_eq!(service.got, vec![debug(activate("a"))]);
        assert!(held.is_empty());
    }

    #[test]
    fn held_commands_go_out_in_arrival_order_across_connections() {
        let mut held = Held::new();
        let mut service = Service::new(false);
        let t0 = Instant::now();
        assert!(held.command(C1, 1, activate("a"), t0, |c| service.send(c)).is_empty());
        assert!(held.command(C2, 1, activate("b"), t0, |c| service.send(c)).is_empty());
        assert!(held.command(C1, 2, activate("c"), t0, |c| service.send(c)).is_empty());

        service.up = true;
        let settled = held.flush(t0, |c| service.send(c));
        assert_eq!(
            settled,
            vec![
                (C1, 1, Settled::Applied),
                (C2, 1, Settled::Applied),
                (C1, 2, Settled::Applied),
            ]
        );
        assert_eq!(
            service.got,
            vec![debug(activate("a")), debug(activate("b")), debug(activate("c"))]
        );
    }

    #[test]
    fn a_later_ack_of_the_same_connection_waits_behind_the_held_command() {
        let mut held = Held::new();
        let mut service = Service::new(false);
        let t0 = Instant::now();
        assert!(held.command(C1, 1, activate("a"), t0, |c| service.send(c)).is_empty());
        held.applied_later(C1, 2, t0);

        assert!(held.flush(t0, |c| service.send(c)).is_empty());
        assert!(held.holds(C1));

        service.up = true;
        let settled = held.flush(t0, |c| service.send(c));
        assert_eq!(
            settled,
            vec![(C1, 1, Settled::Applied), (C1, 2, Settled::Applied)]
        );
        assert_eq!(service.got, vec![debug(activate("a"))]);
    }

    #[test]
    fn a_new_command_does_not_overtake_held_ones() {
        let mut held = Held::new();
        let mut service = Service::new(false);
        let t0 = Instant::now();
        assert!(held.command(C1, 1, activate("a"), t0, |c| service.send(c)).is_empty());

        service.up = true;
        let settled = held.command(C1, 2, activate("b"), t0, |c| service.send(c));
        assert_eq!(
            settled,
            vec![(C1, 1, Settled::Applied), (C1, 2, Settled::Applied)]
        );
        assert_eq!(service.got, vec![debug(activate("a")), debug(activate("b"))]);
        assert!(held.is_empty());
    }

    #[test]
    fn a_command_older_than_the_max_age_is_discarded() {
        let mut held = Held::new();
        let mut service = Service::new(false);
        let t0 = Instant::now();
        assert!(held.command(C1, 1, activate("a"), t0, |c| service.send(c)).is_empty());

        service.up = true;
        let settled = held.flush(t0 + HOLD_MAX_AGE + Duration::from_millis(1), |c| {
            service.send(c)
        });
        assert_eq!(settled, vec![(C1, 1, Settled::Discarded)]);
        assert!(service.got.is_empty());
        assert!(held.is_empty());
    }

    #[test]
    fn past_the_cap_the_oldest_command_is_discarded() {
        let mut held = Held::new();
        let mut service = Service::new(false);
        let t0 = Instant::now();
        let mut last = Vec::new();
        for seq in 1..=(HOLD_CAP as u64 + 1) {
            last = held.command(C1, seq, activate(&format!("w{seq}")), t0, |c| service.send(c));
        }
        assert!(last.contains(&(C1, 1, Settled::Discarded)), "{last:?}");

        service.up = true;
        let settled = held.flush(t0, |c| service.send(c));
        let expected: Vec<(ConnId, u64, Settled)> = (2..=(HOLD_CAP as u64 + 1))
            .map(|seq| (C1, seq, Settled::Applied))
            .collect();
        assert_eq!(settled, expected);
        let sent: Vec<String> = (2..=(HOLD_CAP + 1))
            .map(|seq| debug(activate(&format!("w{seq}"))))
            .collect();
        assert_eq!(service.got, sent);
    }

    #[test]
    fn the_retry_is_armed_once_per_stretch() {
        let mut held = Held::new();
        let mut service = Service::new(false);
        assert!(!held.arm());
        let t0 = Instant::now();
        held.command(C1, 1, activate("a"), t0, |c| service.send(c));
        assert!(held.arm());
        assert!(!held.arm());
        held.disarm();
        assert!(held.arm());
    }

    #[test]
    fn replica_copies_the_applet_commands_only() {
        let copyable = [
            Cmd::Activate("a".into()),
            Cmd::Toggle("b".into()),
            Cmd::Minimize("c".into()),
            Cmd::Close("d".into()),
            Cmd::CloseMany(vec!["e".into(), "f".into()]),
            Cmd::MinimizeAll,
            Cmd::RestoreHidden,
            Cmd::Desktop {
                output: "DP-1".into(),
                step: DesktopStep::Peek,
            },
        ];
        for cmd in copyable {
            let copy = replica(&cmd).unwrap_or_else(|| panic!("{cmd:?} has no replica"));
            assert_eq!(format!("{copy:?}"), format!("{cmd:?}"));
        }
        let others = [
            Cmd::Token {
                app_id: "x".into(),
                reply: oneshot::channel().0,
            },
            Cmd::Capture(vec!["a".into()]),
            Cmd::Ignore {
                window: "a".into(),
                until: Instant::now(),
            },
            Cmd::MoveToOutput {
                window: "a".into(),
                output: "DP-1".into(),
            },
            Cmd::SetTiling(true),
        ];
        for cmd in &others {
            assert!(replica(cmd).is_none(), "{cmd:?} must not be copied");
        }
    }
}
