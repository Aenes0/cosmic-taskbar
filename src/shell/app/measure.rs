// SPDX-License-Identifier: GPL-3.0-only

//! The shell's own latency stamps: what is waiting for its end (a preview to be revealed, a menu
//! to open, a window to become active), kept as plain numbers so the rules are testable without a
//! UI. All times are `CLOCK_MONOTONIC` microseconds, the clock of `Frame::sent_us`. The glue that
//! feeds them from the shell's messages is the `impl Shell` below.

use std::time::Duration;

use cosmic::app;

use super::{Msg, Shell};
use crate::bar::popups::{HostMsg, PopupCmd};
use crate::shell::latency::Interaction;
use crate::shell::part::{Part, Timer};
use crate::shell::proto::{Client, ShellEvent, StartAction};
use crate::shell::server::{ConnId, ServerEvent, ServerHandle};
use crate::shell::surfaces::HOVER_OPEN;
use crate::shell::windows::{Cmd, Snapshot};
use crate::shell::{ctl, selfmeasure, state};
use crate::start::menu as start_menu;

/// A pending interaction older than this never finished (a toggle that closed the menu opens
/// nothing): it is dropped without a sample.
pub(super) const PENDING_MAX: Duration = Duration::from_secs(5);

/// The interactions that began and have not ended yet; the newest of each kind wins.
#[derive(Default)]
pub(super) struct Stamps {
    preview: Option<u64>,
    menu: Option<u64>,
    start: Option<u64>,
    /// The window a click asked to activate, and when the command was sent.
    click: Option<(String, u64)>,
}

impl Stamps {
    /// `what` began when its command was sent at `sent_us`; a preview only counts what comes after
    /// the hover delay. Replaces a pending one of the same kind. A click needs its window:
    /// [`Stamps::start_click`].
    pub(super) fn start(&mut self, what: Interaction, sent_us: u64) {
        match what {
            Interaction::Preview => {
                self.preview = Some(sent_us.saturating_add(HOVER_OPEN.as_micros() as u64));
            }
            Interaction::Menu => self.menu = Some(sent_us),
            Interaction::Start => self.start = Some(sent_us),
            Interaction::Click => {
                tracing::error!("a click stamp needs its window: start_click");
            }
        }
    }

    /// A click on a window that is not active yet began when its command was sent.
    pub(super) fn start_click(&mut self, window: String, sent_us: u64) {
        self.click = Some((window, sent_us));
    }

    /// Forgets every pending interaction.
    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    /// The interaction was called off: nothing will be measured.
    pub(super) fn cancel(&mut self, what: Interaction) {
        match what {
            Interaction::Preview => self.preview = None,
            Interaction::Menu => self.menu = None,
            Interaction::Start => self.start = None,
            Interaction::Click => self.click = None,
        }
    }

    /// Whether `what` is waiting for its end.
    pub(super) fn pending(&self, what: Interaction) -> bool {
        match what {
            Interaction::Preview => self.preview.is_some(),
            Interaction::Menu => self.menu.is_some(),
            Interaction::Start => self.start.is_some(),
            Interaction::Click => self.click.is_some(),
        }
    }

    /// `what` ended at `now_us`: how long it took, if it was pending and not too old. A pending
    /// one older than [`PENDING_MAX`] is dropped without a sample.
    pub(super) fn end(&mut self, what: Interaction, now_us: u64) -> Option<Duration> {
        let slot = match what {
            Interaction::Preview => &mut self.preview,
            Interaction::Menu => &mut self.menu,
            Interaction::Start => &mut self.start,
            Interaction::Click => return self.end_click(now_us, |_| true),
        };
        let began = slot.take()?;
        took(what, began, now_us)
    }

    /// The click's window is `active` (or not) in the snapshot that just came: ends the click
    /// only when it is. A click that waited too long is dropped, active or not.
    pub(super) fn end_click(
        &mut self,
        now_us: u64,
        active: impl Fn(&str) -> bool,
    ) -> Option<Duration> {
        let (window, began) = self.click.as_ref()?;
        if now_us.saturating_sub(*began) > PENDING_MAX.as_micros() as u64 {
            tracing::debug!("click on {window} never became active: no sample");
            self.click = None;
            return None;
        }
        if !active(window) {
            return None;
        }
        let began = *began;
        self.click = None;
        took(Interaction::Click, began, now_us)
    }
}

/// The time from `began` to `now_us`, unless it is past [`PENDING_MAX`] (then it is logged, at
/// debug: this happens whenever a toggle closes a menu and nothing opens).
fn took(what: Interaction, began: u64, now_us: u64) -> Option<Duration> {
    let micros = now_us.saturating_sub(began);
    if micros > PENDING_MAX.as_micros() as u64 {
        tracing::debug!("{} never finished: no sample", what.name());
        return None;
    }
    Some(Duration::from_micros(micros))
}

/// Whether a connection of this kind may reset the latencies: only the `Ctl` (a measurement is
/// the script's, never an applet's).
pub(super) fn may_reset(client: Option<&Client>) -> bool {
    client == Some(&Client::Ctl)
}

impl Shell {
    /// Forgets the latency samples and the pending stamps, for a measurement that starts clean, and
    /// answers `conn` with the emptied report. Only a `Ctl` may ask. The lost-commands counter is
    /// the server's and cumulative: it is not reset (the script measures its delta).
    pub(super) fn reset_latencies(&mut self, conn: ConnId) -> app::Task<Msg> {
        if !may_reset(self.sim.clients.get(&conn.0)) {
            tracing::warn!(
                "connection {} asked to reset the latencies but is not the ctl",
                conn.0
            );
            return app::Task::none();
        }
        self.latency.clear();
        self.stamps.clear();
        tracing::info!("latency samples reset");
        if let Some(server) = &self.server {
            server.send(conn, ShellEvent::Report(self.latency.report(server.lost())));
        }
        app::Task::none()
    }

    /// A Start command began (or called off) the menu's opening.
    pub(super) fn stamp_start(&mut self, action: StartAction, sent_us: u64) {
        match action {
            StartAction::Toggle | StartAction::Tools => {
                self.stamps.start(Interaction::Start, sent_us);
            }
            StartAction::Close => self.stamps.cancel(Interaction::Start),
        }
    }

    /// A popup command began (or called off) an interaction. A hover over a preview that is
    /// already shown only moves it, at once: that is not measured.
    pub(super) fn stamp_popup_cmd(&mut self, cmd: &PopupCmd, sent_us: u64) {
        match cmd {
            PopupCmd::Hover(Some(_)) => {
                if !self.popups.timers().contains(&Timer::PreviewRefresh) {
                    self.stamps.start(Interaction::Preview, sent_us);
                }
            }
            PopupCmd::Hover(None) => self.stamps.cancel(Interaction::Preview),
            PopupCmd::Menu(_) => self.stamps.start(Interaction::Menu, sent_us),
            PopupCmd::Dismiss => {
                self.stamps.cancel(Interaction::Menu);
                self.stamps.cancel(Interaction::Preview);
            }
            // A discrete preview is not a hover: nothing waits for a delay.
            PopupCmd::Preview(_) => {}
        }
    }

    /// A click on a window that is not the active one yet is measured until it is.
    pub(super) fn stamp_click(&mut self, cmd: &Cmd, sent_us: u64) {
        let Cmd::Activate(id) = cmd else { return };
        let already = state::get()
            .windows
            .borrow()
            .windows
            .iter()
            .any(|win| win.id == *id && win.active);
        if !already {
            self.stamps.start_click(id.clone(), sent_us);
        }
    }

    /// `what` ended now: the time it took is kept (if it was waiting). What a simulation left
    /// open for it is closed (a real interaction is never closed by the shell).
    fn measured(&mut self, what: Interaction) -> app::Task<Msg> {
        match self.stamps.end(what, ctl::monotonic_us()) {
            Some(took) => {
                self.latency.record(what, took);
                self.close_simulated_for(what)
            }
            None => app::Task::none(),
        }
    }

    /// A pending preview ends when it is revealed (the preview's refresh timer is then asked for).
    fn measure_preview(&mut self) -> app::Task<Msg> {
        if self.stamps.pending(Interaction::Preview)
            && self.popups.timers().contains(&Timer::PreviewRefresh)
        {
            return self.measured(Interaction::Preview);
        }
        app::Task::none()
    }

    /// A pending click ends with the snapshot in which its window is active.
    pub(super) fn measure_click(&mut self, snapshot: &Snapshot) {
        let took = self.stamps.end_click(ctl::monotonic_us(), |id| {
            snapshot
                .windows
                .iter()
                .any(|win| win.id == id && win.active)
        });
        if let Some(took) = took {
            self.latency.record(Interaction::Click, took);
        }
    }

    /// An event of the applets' socket, and then whether it revealed the pending preview.
    pub(super) fn on_server_measured(&mut self, event: ServerEvent) -> app::Task<Msg> {
        let task = self.on_server(event);
        app::Task::batch([task, self.measure_preview()])
    }

    /// A message of the popups. Every part is told of every `Opened`: only a window the popups
    /// own counts. The popups' windows are a menu or a preview; a menu is what is waited for.
    pub(super) fn on_popups_measured(&mut self, message: HostMsg) -> app::Task<Msg> {
        let menu_opened = matches!(&message, HostMsg::Opened(id) if self.popups.owns(*id));
        let task = self.popups_update(message);
        let menu = if menu_opened {
            self.measured(Interaction::Menu)
        } else {
            app::Task::none()
        };
        app::Task::batch([task, menu, self.measure_preview()])
    }

    /// A message of the Start menu; its own `Opened` ends the Start's opening.
    pub(super) fn on_menu_measured(&mut self, message: start_menu::Message) -> app::Task<Msg> {
        let start_opened = matches!(
            &message,
            start_menu::Message::Opened(id) if self.menu.owns(*id)
        );
        let task = self.menu_update(message);
        let start = if start_opened {
            self.measured(Interaction::Start)
        } else {
            app::Task::none()
        };
        app::Task::batch([task, start])
    }

    /// What the self-measurement line reports: the events the server lost and how many times the
    /// services were started again.
    pub(super) fn publish_counts(&self) {
        let lost = self.server.as_ref().map_or(0, ServerHandle::lost);
        let restarts = self
            .services
            .restarts()
            .iter()
            .fold(0u32, |sum, (_, n)| sum.saturating_add(*n));
        selfmeasure::set_counts(lost, restarts);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SENT: u64 = 1_000_000;

    fn ms(n: u64) -> u64 {
        n * 1_000
    }

    #[test]
    fn a_preview_counts_from_the_hover_delay() {
        let mut stamps = Stamps::default();
        stamps.start(Interaction::Preview, SENT);
        // Revealed 400 ms after the command: 280 ms of that is the hover delay.
        let took = stamps.end(Interaction::Preview, SENT + ms(400));
        assert_eq!(took, Some(Duration::from_millis(120)));
        assert!(!stamps.pending(Interaction::Preview), "an end consumes it");
        assert_eq!(stamps.end(Interaction::Preview, SENT + ms(500)), None);

        // Shown before the delay is over (it cannot be, but the clock may disagree): zero, never
        // a negative time.
        stamps.start(Interaction::Preview, SENT);
        assert_eq!(
            stamps.end(Interaction::Preview, SENT + ms(100)),
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn a_cancelled_interaction_records_nothing() {
        let mut stamps = Stamps::default();
        stamps.start(Interaction::Menu, SENT);
        stamps.start(Interaction::Preview, SENT);
        stamps.start(Interaction::Start, SENT);
        stamps.start_click("w1".to_owned(), SENT);
        stamps.cancel(Interaction::Menu);
        stamps.cancel(Interaction::Preview);
        stamps.cancel(Interaction::Start);
        stamps.cancel(Interaction::Click);
        assert_eq!(stamps.end(Interaction::Menu, SENT + ms(50)), None);
        assert_eq!(stamps.end(Interaction::Preview, SENT + ms(500)), None);
        assert_eq!(stamps.end(Interaction::Start, SENT + ms(50)), None);
        assert_eq!(stamps.end_click(SENT + ms(50), |_| true), None);
    }

    #[test]
    fn a_newer_command_replaces_the_pending_one() {
        let mut stamps = Stamps::default();
        stamps.start(Interaction::Menu, SENT);
        stamps.start(Interaction::Menu, SENT + ms(300));
        assert_eq!(
            stamps.end(Interaction::Menu, SENT + ms(340)),
            Some(Duration::from_millis(40))
        );
    }

    #[test]
    fn a_pending_older_than_five_seconds_gives_no_sample() {
        let mut stamps = Stamps::default();
        stamps.start(Interaction::Start, SENT);
        assert_eq!(stamps.end(Interaction::Start, SENT + ms(5_001)), None);
        assert!(!stamps.pending(Interaction::Start), "the stale one is gone");

        // Exactly at the limit it still counts.
        stamps.start(Interaction::Start, SENT);
        assert_eq!(
            stamps.end(Interaction::Start, SENT + ms(5_000)),
            Some(Duration::from_secs(5))
        );

        stamps.start_click("w1".to_owned(), SENT);
        assert_eq!(stamps.end_click(SENT + ms(6_000), |_| true), None);
    }

    #[test]
    fn clearing_forgets_every_pending_stamp() {
        let mut stamps = Stamps::default();
        stamps.start(Interaction::Preview, SENT);
        stamps.start(Interaction::Menu, SENT);
        stamps.start(Interaction::Start, SENT);
        stamps.start_click("w1".to_owned(), SENT);
        stamps.clear();
        for what in [
            Interaction::Preview,
            Interaction::Menu,
            Interaction::Start,
            Interaction::Click,
        ] {
            assert!(!stamps.pending(what), "{}", what.name());
        }
        assert_eq!(stamps.end(Interaction::Preview, SENT + ms(500)), None);
        assert_eq!(stamps.end(Interaction::Menu, SENT + ms(50)), None);
        assert_eq!(stamps.end(Interaction::Start, SENT + ms(50)), None);
        assert_eq!(stamps.end_click(SENT + ms(50), |_| true), None);
    }

    #[test]
    fn only_the_ctl_may_reset_the_latencies() {
        assert!(may_reset(Some(&Client::Ctl)));
        assert!(!may_reset(None));
        for applet in [Client::Taskbar, Client::Start, Client::Corner, Client::Monitor] {
            assert!(!may_reset(Some(&applet)), "{applet:?}");
        }
    }

    #[test]
    fn a_click_ends_only_when_its_window_is_active() {
        let mut stamps = Stamps::default();
        stamps.start_click("w2".to_owned(), SENT);
        // Another window is the active one: still waiting.
        assert_eq!(stamps.end_click(SENT + ms(30), |id| id == "w1"), None);
        assert!(stamps.pending(Interaction::Click));
        // The asked one became active.
        assert_eq!(
            stamps.end_click(SENT + ms(60), |id| id == "w2"),
            Some(Duration::from_millis(60))
        );
        assert!(!stamps.pending(Interaction::Click));
        assert_eq!(stamps.end_click(SENT + ms(70), |_| true), None);
    }
}
