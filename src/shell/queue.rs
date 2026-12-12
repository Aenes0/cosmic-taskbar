// SPDX-License-Identifier: GPL-3.0-only

//! Client-side outbox: what an applet has not yet sent to the shell, and what it has sent but the
//! shell has not yet confirmed.
//!
//! Numbering: the `Hello` is always seq 0, outside the stream of commands. Every command gets the
//! next seq (1, 2, 3...) when it is pushed, for the life of the `Outbox` (a reconnect does not
//! restart the count). `Hover`, `Geometry` and `Subscribe` are "latest wins": a newer one replaces,
//! in place and keeping the seq, an unsent one of the same slot. Everything else is discrete and
//! is never replaced or reordered; past [`DISCRETE_CAP`] the oldest held discrete is handed back to
//! the caller (to be logged and counted) instead of being dropped in silence, leaving a hole in the
//! seqs that the shell counts as lost.
//!
//! A frame that `next` hands out stays held until [`Outbox::ack`] says the shell applied it, so a
//! shell that dies with the frame in its socket buffer does not take the command with it:
//! [`Outbox::on_reconnect`] puts it back, with its original seq (the shell drops what it already
//! applied).

use std::collections::VecDeque;

use super::proto::{AppletCmd, Frame, Hello};

/// Commands of which only the most recent value matters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    Hover,
    Geometry,
    Subscribe,
}

/// How a command behaves in the queue.
#[derive(Debug, Clone, PartialEq)]
pub enum Class {
    Latest(Slot),
    Discrete,
}

/// Hover/Geometry/Subscribe are Latest; Hello and everything else are Discrete.
pub fn class(cmd: &AppletCmd) -> Class {
    match cmd {
        AppletCmd::Hover(_) => Class::Latest(Slot::Hover),
        AppletCmd::Geometry(_) => Class::Latest(Slot::Geometry),
        AppletCmd::Subscribe(_) => Class::Latest(Slot::Subscribe),
        _ => Class::Discrete,
    }
}

/// Most discrete commands held at once, unsent or unconfirmed (the `Hello` does not count). Sized
/// for a shell that is away for a while: 4096 menu clicks and the like is far more than a person
/// makes, so past it something is wrong and is logged and counted, never silent.
pub const DISCRETE_CAP: usize = 4096;

/// The seq of the `Hello`.
const HELLO_SEQ: u64 = 0;

/// Order in which the Latest slots are resent after a reconnect: the shell
/// needs the geometry before it can place a hover.
const RESEND_ORDER: [Slot; 3] = [Slot::Subscribe, Slot::Geometry, Slot::Hover];

/// Outcome of [`Outbox::push`].
#[derive(Debug, Clone, PartialEq)]
pub enum Pushed {
    /// Appended to the queue.
    Queued,
    /// Replaced, in place, an unsent command of the same Latest slot.
    Replaced,
    /// Appended, but the queue was full: the oldest held discrete, handed
    /// back to be logged.
    Overflow(AppletCmd),
}

/// A command and the seq it travels under.
#[derive(Debug, Clone)]
struct Queued {
    seq: u64,
    cmd: AppletCmd,
}

impl Queued {
    fn is_hello(&self) -> bool {
        matches!(self.cmd, AppletCmd::Hello(_))
    }
}

#[derive(Debug)]
pub struct Outbox {
    hello: Hello,
    /// Commands not yet handed out by `next`, in send order. After a reconnect: the `Hello`, what
    /// was unconfirmed, what was never sent, the Latest slots; seqs ascend after the `Hello`.
    unsent: VecDeque<Queued>,
    /// Handed out by `next`, not yet confirmed, oldest first (the `Hello` is not kept).
    unacked: VecDeque<Queued>,
    /// Last value ever pushed per Latest slot, indexed by [`slot_index`].
    last: [Option<AppletCmd>; 3],
    /// Seq of the last command numbered.
    seq: u64,
    /// Discrete commands held (unsent or unconfirmed) that count against [`DISCRETE_CAP`].
    capped: usize,
    /// Discrete commands given up because of [`DISCRETE_CAP`].
    dropped: u64,
}

fn slot_index(slot: Slot) -> usize {
    match slot {
        Slot::Hover => 0,
        Slot::Geometry => 1,
        Slot::Subscribe => 2,
    }
}

/// A discrete command that counts against [`DISCRETE_CAP`].
fn is_capped(cmd: &AppletCmd) -> bool {
    class(cmd) == Class::Discrete && !matches!(cmd, AppletCmd::Hello(_))
}

impl Outbox {
    /// A queue whose first frame is `hello`.
    pub fn new(hello: Hello) -> Self {
        let mut unsent = VecDeque::new();
        unsent.push_back(Queued {
            seq: HELLO_SEQ,
            cmd: AppletCmd::Hello(hello.clone()),
        });
        Self {
            hello,
            unsent,
            unacked: VecDeque::new(),
            last: [None, None, None],
            seq: 0,
            capped: 0,
            dropped: 0,
        }
    }

    fn number(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    pub fn push(&mut self, cmd: AppletCmd) -> Pushed {
        match class(&cmd) {
            Class::Latest(slot) => {
                self.last[slot_index(slot)] = Some(cmd.clone());
                // The LAST unsent one of the slot: after a reconnect earlier ones are frames that
                // were already written once (resent under their old seq), which a newer value must
                // never be folded into.
                let pending = self
                    .unsent
                    .iter_mut()
                    .rev()
                    .find(|queued| class(&queued.cmd) == Class::Latest(slot));
                match pending {
                    Some(queued) => {
                        queued.cmd = cmd;
                        Pushed::Replaced
                    }
                    None => {
                        let seq = self.number();
                        self.unsent.push_back(Queued { seq, cmd });
                        Pushed::Queued
                    }
                }
            }
            Class::Discrete => {
                let capped = is_capped(&cmd);
                let overflow = if capped && self.capped >= DISCRETE_CAP {
                    self.give_up_oldest()
                } else {
                    None
                };
                if capped {
                    self.capped += 1;
                }
                let seq = self.number();
                self.unsent.push_back(Queued { seq, cmd });
                overflow.map_or(Pushed::Queued, Pushed::Overflow)
            }
        }
    }

    /// Removes the oldest held discrete (written-but-unconfirmed ones are older than unsent ones).
    fn give_up_oldest(&mut self) -> Option<AppletCmd> {
        let victim = if let Some(at) = self.unacked.iter().position(|q| is_capped(&q.cmd)) {
            self.unacked.remove(at)
        } else {
            let at = self.unsent.iter().position(|q| is_capped(&q.cmd))?;
            self.unsent.remove(at)
        }?;
        self.capped -= 1;
        self.dropped += 1;
        Some(victim.cmd)
    }

    /// The next frame to put on the wire. It stays held (unconfirmed) until [`Outbox::ack`].
    pub fn next(&mut self, now_us: u64) -> Option<Frame<AppletCmd>> {
        let queued = self.unsent.pop_front()?;
        let frame = Frame {
            seq: queued.seq,
            sent_us: now_us,
            body: queued.cmd.clone(),
        };
        if !queued.is_hello() {
            self.unacked.push_back(queued);
        }
        Some(frame)
    }

    /// The shell applied every command up to seq `upto`: they are forgotten, wherever they wait.
    pub fn ack(&mut self, upto: u64) {
        while self.unacked.front().is_some_and(|q| q.seq <= upto) {
            if let Some(done) = self.unacked.pop_front() {
                self.capped -= usize::from(is_capped(&done.cmd));
            }
        }
        // After a reconnect the unconfirmed ones wait in `unsent` (behind the Hello, in seq order).
        let covered = |q: &Queued| !q.is_hello() && q.seq <= upto;
        if self.unsent.iter().any(covered) {
            let capped = &mut self.capped;
            self.unsent.retain(|q| {
                let done = covered(q);
                if done {
                    *capped -= usize::from(is_capped(&q.cmd));
                }
                !done
            });
        }
    }

    /// The connection dropped. The queue becomes: the `Hello`; what was written but not confirmed
    /// (original seqs, in order); what was never written; then the last value of each Latest slot
    /// that is not already waiting, with new seqs (the shell's state is per connection, so a value
    /// the old shell applied must be told again, even if its old frame is still held: the shell
    /// drops that one as already applied).
    pub fn on_reconnect(&mut self) {
        let never_written: Vec<Queued> = self.unsent.drain(..).filter(|q| !q.is_hello()).collect();
        self.unsent.push_back(Queued {
            seq: HELLO_SEQ,
            cmd: AppletCmd::Hello(self.hello.clone()),
        });
        self.unsent.extend(self.unacked.drain(..));
        let waiting = |slot: Slot| {
            never_written
                .iter()
                .any(|q| class(&q.cmd) == Class::Latest(slot))
        };
        let mut again = Vec::new();
        for slot in RESEND_ORDER {
            if let Some(last) = &self.last[slot_index(slot)]
                && !waiting(slot)
            {
                again.push(last.clone());
            }
        }
        self.unsent.extend(never_written);
        for cmd in again {
            let seq = self.number();
            self.unsent.push_back(Queued { seq, cmd });
        }
    }

    /// Commands not yet handed out by `next`, `Hello` included.
    pub fn len(&self) -> usize {
        self.unsent.len()
    }

    /// Whether another discrete command fits under [`DISCRETE_CAP`] without giving one up: the
    /// applet takes commands from its channel only while this holds (back-pressure on a live
    /// connection, where the shell's Acks free the room).
    pub fn has_room(&self) -> bool {
        self.capped < DISCRETE_CAP
    }

    /// Discrete commands given up because the queue was full.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bar::popups::proto::AnchorEdge;
    use crate::shell::proto::{Client, Geometry, Hover, MenuRequest, WindowAction};

    fn hello() -> Hello {
        Hello {
            version: 2,
            client: Client::Taskbar,
            output: "DP-1".into(),
            pid: 42,
            env: vec![],
        }
    }

    fn hover(app: &str) -> Hover {
        Hover {
            anchor: AnchorEdge::Bottom,
            icon_center: 10.0,
            app_id: app.into(),
            icon_name: app.into(),
            window_ids: vec![],
        }
    }

    fn menu() -> AppletCmd {
        AppletCmd::Menu(MenuRequest {
            anchor: AnchorEdge::Bottom,
            icon_center: 10.0,
            app_id: "a".into(),
            original_app_id: "a".into(),
            app_name: "A".into(),
            icon_name: "a".into(),
            exec: None,
            terminal: false,
            is_pinned: false,
            actions: vec![],
            window_ids: vec![],
        })
    }

    fn activate(n: usize) -> AppletCmd {
        AppletCmd::Window(WindowAction::Activate(n.to_string()))
    }

    fn drain(out: &mut Outbox) -> Vec<Frame<AppletCmd>> {
        std::iter::from_fn(|| out.next(5)).collect()
    }

    fn bodies(frames: Vec<Frame<AppletCmd>>) -> Vec<AppletCmd> {
        frames.into_iter().map(|f| f.body).collect()
    }

    fn seqs(frames: &[Frame<AppletCmd>]) -> Vec<u64> {
        frames.iter().map(|f| f.seq).collect()
    }

    #[test]
    fn hello_goes_first_as_seq_0_then_commands_in_the_order_pushed() {
        let mut out = Outbox::new(hello());
        out.push(menu());
        out.push(AppletCmd::Dismiss);
        let frames = drain(&mut out);
        assert_eq!(seqs(&frames), vec![0, 1, 2]);
        assert!(frames.iter().all(|f| f.sent_us == 5));
        assert_eq!(
            bodies(frames),
            vec![AppletCmd::Hello(hello()), menu(), AppletCmd::Dismiss]
        );
    }

    #[test]
    fn a_newer_hover_replaces_an_unsent_one_and_keeps_its_place_and_seq() {
        let mut out = Outbox::new(hello());
        let a = out.push(AppletCmd::Hover(Some(hover("A"))));
        let m = out.push(menu());
        let b = out.push(AppletCmd::Hover(Some(hover("B"))));
        assert_eq!(
            (a, m, b),
            (Pushed::Queued, Pushed::Queued, Pushed::Replaced)
        );
        let frames = drain(&mut out);
        assert_eq!(seqs(&frames), vec![0, 1, 2], "no hole where B replaced A");
        assert_eq!(
            bodies(frames),
            vec![
                AppletCmd::Hello(hello()),
                AppletCmd::Hover(Some(hover("B"))),
                menu()
            ]
        );
    }

    #[test]
    fn a_hover_already_sent_is_not_replaced_a_new_one_queues_after() {
        let mut out = Outbox::new(hello());
        out.push(AppletCmd::Hover(Some(hover("A"))));
        drain(&mut out);
        let b = out.push(AppletCmd::Hover(Some(hover("B"))));
        assert_eq!(b, Pushed::Queued);
        let frames = drain(&mut out);
        assert_eq!(seqs(&frames), vec![2]);
        assert_eq!(bodies(frames), vec![AppletCmd::Hover(Some(hover("B")))]);
    }

    #[test]
    fn discretes_are_never_replaced_or_reordered() {
        let mut out = Outbox::new(hello());
        let r = [
            out.push(menu()),
            out.push(AppletCmd::Dismiss),
            out.push(menu()),
        ];
        assert_eq!(r, [Pushed::Queued, Pushed::Queued, Pushed::Queued]);
        assert_eq!(
            bodies(drain(&mut out)),
            vec![
                AppletCmd::Hello(hello()),
                menu(),
                AppletCmd::Dismiss,
                menu()
            ]
        );
    }

    #[test]
    fn past_the_cap_the_oldest_discrete_is_handed_back_not_lost_in_silence() {
        let mut out = Outbox::new(hello());
        out.push(menu());
        for _ in 1..DISCRETE_CAP {
            assert_eq!(out.push(AppletCmd::Dismiss), Pushed::Queued);
        }
        assert_eq!(out.len(), DISCRETE_CAP + 1);
        // One more: the oldest (the Menu) comes back, the new Dismiss takes its place at the end.
        assert_eq!(out.push(AppletCmd::Dismiss), Pushed::Overflow(menu()));
        assert_eq!(out.len(), DISCRETE_CAP + 1);
        assert_eq!(out.dropped(), 1);
        let sent = bodies(drain(&mut out));
        assert_eq!(sent[0], AppletCmd::Hello(hello()));
        assert!(sent[1..].iter().all(|c| *c == AppletCmd::Dismiss));
        assert_eq!(sent.len(), DISCRETE_CAP + 1);
    }

    // RX.9: with the shell away 5000 discretes arrive; the newest 4096 are kept, in order, and every
    // one that goes leaves a hole in the seqs (the shell counts it) and a tick in `dropped()`.
    #[test]
    fn five_thousand_discretes_keep_the_newest_4096_and_count_904_dropped() {
        let mut out = Outbox::new(hello());
        let mut overflows = 0;
        for i in 0..5000 {
            if matches!(out.push(activate(i)), Pushed::Overflow(_)) {
                overflows += 1;
            }
        }
        assert_eq!(DISCRETE_CAP, 4096);
        assert_eq!(overflows, 904);
        assert_eq!(out.dropped(), 904);
        let frames = drain(&mut out);
        assert_eq!(frames.len(), 1 + 4096);
        let kept = &frames[1..];
        assert_eq!(
            kept[0].seq, 905,
            "seqs 1..=904 went, a hole the shell counts"
        );
        assert!(kept.windows(2).all(|w| w[1].seq == w[0].seq + 1));
        assert_eq!(kept[0].body, activate(904));
        assert_eq!(kept[4095].body, activate(4999));
    }

    #[test]
    fn what_is_written_but_not_acked_still_counts_against_the_cap_and_goes_first() {
        let mut out = Outbox::new(hello());
        for i in 0..DISCRETE_CAP {
            out.push(activate(i));
        }
        assert!(!out.has_room());
        drain(&mut out); // all written, none acked
        assert!(!out.has_room(), "unconfirmed commands are still held");
        // The oldest held command, even though already written, is the one given up.
        assert_eq!(
            out.push(activate(DISCRETE_CAP)),
            Pushed::Overflow(activate(0))
        );
        out.ack(100);
        assert!(out.has_room());
    }

    #[test]
    fn commands_written_but_not_acked_are_resent_in_order_with_their_seq() {
        let mut out = Outbox::new(hello());
        out.push(menu());
        out.push(AppletCmd::Dismiss);
        out.push(menu());
        drain(&mut out);
        out.ack(1);
        out.push(AppletCmd::Dismiss); // seq 4, never written
        out.on_reconnect();
        let frames = drain(&mut out);
        assert_eq!(seqs(&frames), vec![0, 2, 3, 4]);
        assert_eq!(
            bodies(frames),
            vec![
                AppletCmd::Hello(hello()),
                AppletCmd::Dismiss,
                menu(),
                AppletCmd::Dismiss
            ]
        );
    }

    #[test]
    fn an_ack_also_forgets_the_commands_already_queued_for_resending() {
        let mut out = Outbox::new(hello());
        out.push(menu());
        out.push(AppletCmd::Dismiss);
        out.push(menu());
        drain(&mut out);
        out.on_reconnect();
        // The new shell says it already applied 1 and 2 (its mark).
        out.ack(2);
        let frames = drain(&mut out);
        assert_eq!(seqs(&frames), vec![0, 3]);
        assert_eq!(bodies(frames), vec![AppletCmd::Hello(hello()), menu()]);
    }

    // Review focus 2.
    #[test]
    fn reconnecting_resends_hello_the_unconfirmed_then_hover_and_geometry() {
        let geo = Geometry {
            icon_px: 32,
            scale: 1.0,
        };
        let mut out = Outbox::new(hello());
        out.push(AppletCmd::Geometry(geo.clone()));
        out.push(AppletCmd::Hover(Some(hover("A"))));
        out.push(menu());
        drain(&mut out);
        out.ack(3); // everything so far was applied and confirmed
        out.push(AppletCmd::Dismiss);
        out.on_reconnect();
        let frames = drain(&mut out);
        // Hello, the queue, then the Latest slots with seqs of their own (state is per connection).
        assert_eq!(seqs(&frames), vec![0, 4, 5, 6]);
        assert_eq!(
            bodies(frames),
            vec![
                AppletCmd::Hello(hello()),
                AppletCmd::Dismiss,
                AppletCmd::Geometry(geo),
                AppletCmd::Hover(Some(hover("A"))),
            ]
        );
    }

    // A Latest value the old shell applied is gone from the new shell: it is always sent again, even
    // when the old frame is still held as unconfirmed (and then dropped as "applied" by the mark).
    #[test]
    fn a_latest_value_that_was_written_is_always_sent_again_with_a_new_seq() {
        let mut out = Outbox::new(hello());
        out.push(AppletCmd::Subscribe(vec![]));
        drain(&mut out);
        out.on_reconnect();
        out.ack(1); // the new shell's mark covers the old Subscribe
        let frames = drain(&mut out);
        assert_eq!(seqs(&frames), vec![0, 2]);
        assert_eq!(
            bodies(frames),
            vec![AppletCmd::Hello(hello()), AppletCmd::Subscribe(vec![])]
        );
    }

    #[test]
    fn a_latest_value_never_written_is_not_sent_twice_on_reconnect() {
        let mut out = Outbox::new(hello());
        out.push(AppletCmd::Geometry(Geometry {
            icon_px: 32,
            scale: 1.0,
        }));
        assert!(out.next(1).is_some()); // only the Hello went out
        out.on_reconnect();
        let frames = drain(&mut out);
        assert_eq!(seqs(&frames), vec![0, 1]);
    }

    #[test]
    fn a_hover_cleared_before_reconnect_is_resent_as_cleared() {
        let mut out = Outbox::new(hello());
        out.push(AppletCmd::Hover(Some(hover("A"))));
        drain(&mut out);
        out.push(AppletCmd::Hover(None));
        drain(&mut out);
        out.ack(2);
        out.on_reconnect();
        assert_eq!(
            bodies(drain(&mut out)),
            vec![AppletCmd::Hello(hello()), AppletCmd::Hover(None)]
        );
    }

    // After a reconnect the queue holds the written-but-unconfirmed Hover(A) (old seq) and, last, the
    // reaffirmed one (new seq). A newer Hover must replace the LAST one: dropping it into the old
    // frame would let a shell whose mark covers that seq discard it, and leave A as the final state.
    #[test]
    fn a_hover_pushed_after_a_reconnect_replaces_the_last_one_not_the_resent_frame() {
        let mut out = Outbox::new(hello());
        out.push(AppletCmd::Hover(Some(hover("A"))));
        drain(&mut out);
        out.on_reconnect();
        assert_eq!(
            out.push(AppletCmd::Hover(Some(hover("B")))),
            Pushed::Replaced
        );
        let frames = drain(&mut out);
        let hovers: Vec<(u64, AppletCmd)> = frames
            .into_iter()
            .filter(|f| matches!(f.body, AppletCmd::Hover(_)))
            .map(|f| (f.seq, f.body))
            .collect();
        assert_eq!(
            hovers,
            vec![
                (1, AppletCmd::Hover(Some(hover("A")))),
                (2, AppletCmd::Hover(Some(hover("B")))),
            ],
            "the resent frame stays A; B goes last with the highest seq"
        );
    }
}
