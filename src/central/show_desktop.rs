// SPDX-License-Identifier: GPL-3.0-only

//! Windows' "show desktop": a thin button at the bar's very end; a click
//! minimizes the windows of its own screen, the next brings back those, the
//! one in front last. Resting on it a moment (the pointer still) only peeks:
//! the windows come back as the pointer leaves, by any edge, unless a click
//! pinned them. Nothing of a peek is kept: each visit starts afresh. Its own
//! applet, by the same program, put after the clock. It opens no Wayland
//! connection: the windows are the shell's, which it asks with
//! `AppletCmd::ShowDesktopOn`.

use cosmic::{
    Element, Task, app,
    iced::{self, Length, Subscription},
    theme, widget,
};

use crate::shell::{
    client::{self, ClientEvent, ClientHandle},
    proto::{AppletCmd, Client, Hello, PROTO_VERSION, ShowDesktopAction},
};

pub const APP_ID: &str = "io.github.Aenes0.CosmicCentral.ShowDesktop";

#[derive(Clone, Debug)]
pub enum Message {
    /// The shell connection: standing alone it gives the handle the commands go through.
    Shell(ClientEvent),
    /// What to ask the shell; the embedding applet takes it, standing alone nothing does.
    Send(AppletCmd),
    Click,
    Enter,
    Leave,
    /// The pointer came to or left a window; ours only counts.
    Hover(cosmic::iced::window::Id, bool),
    /// The pointer moved on the button: from its `mouse_area` in a corner (no window), from the
    /// window standing alone.
    Moved(Option<cosmic::iced::window::Id>, cosmic::iced::Point),
    PeekTimer(u64),
    /// The left button pressed on a window: the bar's own, ours. Taken from
    /// the window, as a button may miss it not knowing where the pointer is.
    Press(cosmic::iced::window::Id),
    None,
}

pub struct ShowDesktop {
    core: app::Core,
    hello: Hello,
    /// Standing alone only; embedded, the embedding applet holds the link.
    shell: Option<ClientHandle>,
    peek: Peek,
    /// Embedded in a bigger applet: the pointer comes from a `mouse_area`
    /// around the button, not from the window.
    corner: bool,
}

/// What a window event means to us; in the corner the window is not ours, and only the pointer
/// leaving its surface counts: leaving by the edge never reaches the area's `on_exit`.
fn window_event(
    corner: bool,
    event: &cosmic::iced::Event,
    id: cosmic::iced::window::Id,
) -> Option<Message> {
    use cosmic::iced::{Event, mouse};
    if corner {
        return matches!(event, Event::Mouse(mouse::Event::CursorLeft)).then_some(Message::Leave);
    }
    match event {
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => Some(Message::Press(id)),
        Event::Mouse(mouse::Event::CursorMoved { position }) => {
            Some(Message::Moved(Some(id), *position))
        }
        // The applet's window is the button itself, so the pointer
        // entering or leaving it is the pointer on the button.
        Event::Mouse(mouse::Event::CursorEntered) => Some(Message::Hover(id, true)),
        Event::Mouse(mouse::Event::CursorLeft) => Some(Message::Hover(id, false)),
        _ => None,
    }
}

/// The same applet, living in a corner of a bigger one.
pub(crate) fn in_corner(core: app::Core) -> (ShowDesktop, app::Task<Message>) {
    let (mut app, task) = <ShowDesktop as cosmic::Application>::init(core, ());
    app.corner = true;
    (app, task)
}

impl ShowDesktop {
    /// The button for the embedding applet: no autosize, the pointer through
    /// a `mouse_area` as the window is not ours.
    pub(crate) fn corner_view(&self) -> Element<'_, Message> {
        // The press is the button's, on the press as the window's was: a
        // mouse_area would never see it, the button takes it.
        widget::mouse_area(self.button().on_press_down(Message::Click))
            .on_enter(Message::Enter)
            .on_move(|point| Message::Moved(None, point))
            .on_exit(Message::Leave)
            .into()
    }

    fn button(&self) -> widget::Button<'_, Message> {
        let applet = &self.core.applet;
        let horizontal = applet.is_horizontal();
        let size = applet.suggested_size(true).0 as f32 + 2.0 * applet.suggested_padding(true).1 as f32;
        // A sliver, as Windows has it: a thin line in it, the rest to aim at.
        let line = widget::container(widget::space::horizontal())
            .width(if horizontal { Length::Fixed(1.0) } else { Length::Fixed(size * 0.6) })
            .height(if horizontal { Length::Fixed(size * 0.6) } else { Length::Fixed(1.0) })
            .class(theme::Container::custom(|theme| widget::container::Style {
                background: Some(iced::Background::Color(
                    theme.cosmic().background(theme.transparent).divider.into(),
                )),
                ..Default::default()
            }));
        widget::button::custom(widget::container(line).center(Length::Fill))
            .width(if horizontal { Length::Fixed(12.0) } else { Length::Fixed(size) })
            .height(if horizontal { Length::Fixed(size) } else { Length::Fixed(12.0) })
            .padding(0)
            .class(theme::Button::AppletIcon)
            .on_press(Message::None)
    }
}

impl ShowDesktop {
    /// Asks the shell for what the peek decided: through the embedding applet in a corner, by
    /// the connection of its own standing alone.
    fn send(&self, action: Action) -> app::Task<Message> {
        let Some(action) = action else {
            return Task::none();
        };
        let Some(cmd) = command(action, &self.hello.output) else {
            tracing::warn!("show desktop: no output known, {action:?} dropped");
            return Task::none();
        };
        if self.corner {
            return Task::done(cosmic::action::app(Message::Send(cmd)));
        }
        match &self.shell {
            Some(handle) => handle.send(cmd),
            None => tracing::warn!("show desktop: no connection to the shell yet, {action:?} dropped"),
        }
        Task::none()
    }
}

impl cosmic::Application for ShowDesktop {
    type Message = Message;
    type Executor = cosmic::SingleThreadExecutor;
    type Flags = ();
    const APP_ID: &'static str = APP_ID;

    fn init(mut core: app::Core, _flags: ()) -> (Self, app::Task<Message>) {
        // See-through, but no blur behind: the theme stays transparent while any
        // kind is set, and only layer surfaces, which there are none of here, blur.
        core.set_auto_blur(cosmic::core::Auto::System.into());
        let hello = Hello {
            version: PROTO_VERSION,
            client: Client::Corner,
            output: std::env::var("COSMIC_PANEL_OUTPUT").unwrap_or_default(),
            pid: std::process::id(),
            env: client::own_env(),
        };
        let app = Self { core, hello, shell: None, peek: Peek::default(), corner: false };
        (app, Task::none())
    }

    fn core(&self) -> &app::Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut app::Core {
        &mut self.core
    }

    fn style(&self) -> Option<iced::theme::Style> {
        Some(cosmic::applet::style())
    }

    fn update(&mut self, message: Message) -> app::Task<Message> {
        match message {
            Message::Shell(ClientEvent::Ready(handle)) => self.shell = Some(handle),
            // The connection keeps itself up; commands wait in its outbox meanwhile.
            Message::Shell(_) => {}
            Message::Press(id) => {
                if Some(id) == self.core.main_window_id() {
                    return self.update(Message::Click);
                }
            }
            Message::Hover(id, inside) => {
                if Some(id) == self.core.main_window_id() {
                    return self.update(if inside { Message::Enter } else { Message::Leave });
                }
            }
            Message::Enter => {
                if let Some(seq) = self.peek.enter() {
                    return peek_timer(seq);
                }
            }
            Message::Moved(id, point) => {
                if id.is_none_or(|id| Some(id) == self.core.main_window_id())
                    && let Some(seq) = self.peek.moved(point.x, point.y)
                {
                    return peek_timer(seq);
                }
            }
            Message::PeekTimer(seq) => {
                let action = self.peek.timer(seq);
                return self.send(action);
            }
            Message::Leave => {
                let action = self.peek.leave();
                return self.send(action);
            }
            Message::Click => {
                let action = self.peek.click();
                return self.send(action);
            }
            // Only the embedding applet acts on it; reaching here changes nothing.
            Message::Send(_) | Message::None => {}
        }
        Task::none()
    }

    fn subscription(&self) -> Subscription<Message> {
        // `listen_with` takes a plain fn, so the mode picks which one.
        let press = if self.corner {
            cosmic::iced::event::listen_with(|event, _, id| window_event(true, &event, id))
        } else {
            cosmic::iced::event::listen_with(|event, _, id| window_event(false, &event, id))
        };
        let shell = if self.corner {
            Subscription::none()
        } else {
            client::subscription(self.hello.clone()).map(Message::Shell)
        };
        Subscription::batch([press, shell])
    }

    fn view(&self) -> Element<'_, Message> {
        self.core.applet.autosize_window(self.button()).into()
    }
}

/// What the peek asks the shell to do, if anything.
type Action = Option<ShowDesktopAction>;

/// How long the pointer must rest on the button before the peek.
const PEEK_DELAY: std::time::Duration = std::time::Duration::from_millis(700);

/// How far (in pixels) the pointer may drift from where it rested before the wait starts over.
const REST_SLOP: f32 = 4.0;

/// The one timer there is: it runs from the pointer coming in, or from it last moving.
fn peek_timer(seq: u64) -> app::Task<Message> {
    Task::future(async move {
        tokio::time::sleep(PEEK_DELAY).await;
        cosmic::action::app(Message::PeekTimer(seq))
    })
}

/// What to tell the shell: always about this button's own output, so none without one.
fn command(action: ShowDesktopAction, output: &str) -> Option<AppletCmd> {
    (!output.is_empty()).then(|| AppletCmd::ShowDesktopOn { action, output: output.to_owned() })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Idle,
    /// Pointer in, timer `seq` running.
    Waiting(u64),
    /// Windows hidden for as long as the pointer stays.
    Peeking,
    /// Hidden by a click: stays until the next click.
    Pinned,
}

/// The peek as a pure machine: each event says what to do next. Nothing outlives a visit: leaving
/// (by any way) while peeking brings the windows back, and the next entry waits afresh.
#[derive(Debug, Default)]
struct Peek {
    phase: Phase,
    seq: u64,
    /// Where the pointer rested when the wait began (or last restarted).
    anchor: Option<(f32, f32)>,
}

impl Peek {
    /// Pointer entered; the generation of the timer to start, if any.
    fn enter(&mut self) -> Option<u64> {
        if self.phase != Phase::Idle {
            return None;
        }
        self.seq += 1;
        self.anchor = None;
        self.phase = Phase::Waiting(self.seq);
        Some(self.seq)
    }

    /// Pointer moved to `(x, y)` on the button; the generation of the new timer if the move was
    /// far enough from where it rested for the wait to start over (the old timer is then stale).
    fn moved(&mut self, x: f32, y: f32) -> Option<u64> {
        if !matches!(self.phase, Phase::Waiting(_)) {
            return None;
        }
        let Some((ax, ay)) = self.anchor else {
            self.anchor = Some((x, y));
            return None;
        };
        if (x - ax).hypot(y - ay) <= REST_SLOP {
            return None;
        }
        self.seq += 1;
        self.anchor = Some((x, y));
        self.phase = Phase::Waiting(self.seq);
        Some(self.seq)
    }

    /// A timer of generation `seq` fired.
    fn timer(&mut self, seq: u64) -> Action {
        if self.phase != Phase::Waiting(seq) {
            return None;
        }
        self.phase = Phase::Peeking;
        Some(ShowDesktopAction::Peek)
    }

    fn leave(&mut self) -> Action {
        match self.phase {
            Phase::Waiting(_) => {
                self.phase = Phase::Idle;
                None
            }
            Phase::Peeking => {
                self.phase = Phase::Idle;
                Some(ShowDesktopAction::Unpeek)
            }
            Phase::Idle | Phase::Pinned => None,
        }
    }

    fn click(&mut self) -> Action {
        match self.phase {
            // A click while peeking pins what the peek hid (the shell turns it into the pinned list).
            Phase::Idle | Phase::Waiting(_) | Phase::Peeking => {
                self.phase = Phase::Pinned;
                Some(ShowDesktopAction::Hide)
            }
            Phase::Pinned => {
                self.phase = Phase::Idle;
                Some(ShowDesktopAction::Restore)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ShowDesktopAction::{Hide, Peek as PeekIt, Restore, Unpeek};

    fn press() -> cosmic::iced::Event {
        cosmic::iced::Event::Mouse(cosmic::iced::mouse::Event::ButtonPressed(
            cosmic::iced::mouse::Button::Left,
        ))
    }

    fn mouse(event: cosmic::iced::mouse::Event) -> cosmic::iced::Event {
        cosmic::iced::Event::Mouse(event)
    }

    /// A pointer that came in and rested at (10, 10): the timer of the wait it started.
    fn waiting() -> (Peek, u64) {
        let mut p = Peek::default();
        let seq = p.enter().expect("timer");
        assert_eq!(p.moved(10.0, 10.0), None, "the first move only marks where it rests");
        (p, seq)
    }

    fn peeking() -> Peek {
        let (mut p, seq) = waiting();
        assert_eq!(p.timer(seq), Some(PeekIt));
        p
    }

    #[test]
    fn corner_ignores_window_press_enter_and_motion() {
        let id = cosmic::iced::window::Id::unique();
        let at = cosmic::iced::Point::new(3.0, 3.0);
        assert!(window_event(true, &press(), id).is_none());
        assert!(window_event(true, &mouse(cosmic::iced::mouse::Event::CursorEntered), id).is_none());
        assert!(window_event(true, &mouse(cosmic::iced::mouse::Event::CursorMoved { position: at }), id).is_none());
    }

    /// Was: the corner ignored `CursorLeft` too (`window_event(true, ..)` gave None), so a pointer
    /// leaving the surface by its edge never ended the peek: the windows stayed hidden.
    #[test]
    fn corner_takes_the_pointer_leaving_the_surface_as_leave() {
        let id = cosmic::iced::window::Id::unique();
        let left = mouse(cosmic::iced::mouse::Event::CursorLeft);
        assert!(matches!(window_event(true, &left, id), Some(Message::Leave)));
        // ... which, while peeking, asks for the windows back.
        let mut p = peeking();
        assert_eq!(p.leave(), Some(Unpeek));
    }

    #[test]
    fn leave_from_the_surface_does_nothing_when_idle_or_pinned() {
        let mut idle = Peek::default();
        assert_eq!(idle.leave(), None);
        let mut pinned = Peek::default();
        pinned.click();
        assert_eq!(pinned.leave(), None);
        assert_eq!(pinned.phase, Phase::Pinned);
    }

    #[test]
    fn alone_still_converts_window_events() {
        let id = cosmic::iced::window::Id::unique();
        let enter = mouse(cosmic::iced::mouse::Event::CursorEntered);
        let at = cosmic::iced::Point::new(3.0, 4.0);
        let moved = mouse(cosmic::iced::mouse::Event::CursorMoved { position: at });
        assert!(matches!(window_event(false, &press(), id), Some(Message::Press(i)) if i == id));
        assert!(matches!(window_event(false, &enter, id), Some(Message::Hover(i, true)) if i == id));
        assert!(matches!(window_event(false, &moved, id), Some(Message::Moved(Some(i), p)) if i == id && p == at));
    }

    #[test]
    fn enter_then_timer_peeks() {
        let mut p = Peek::default();
        let seq = p.enter().expect("timer");
        assert_eq!(p.timer(seq), Some(PeekIt));
        assert_eq!(p.phase, Phase::Peeking);
    }

    #[test]
    fn a_quick_pass_sends_nothing_and_its_late_timer_is_stale() {
        let mut p = Peek::default();
        let seq = p.enter().unwrap();
        assert_eq!(p.leave(), None);
        assert_eq!(p.timer(seq), None);
        assert_eq!(p.phase, Phase::Idle);
    }

    #[test]
    fn stale_timer_after_reenter_does_nothing() {
        let mut p = Peek::default();
        let old = p.enter().unwrap();
        p.leave();
        let new = p.enter().unwrap();
        assert_ne!(old, new);
        assert_eq!(p.timer(old), None);
        assert_eq!(p.timer(new), Some(PeekIt));
    }

    #[test]
    fn moving_more_than_the_slop_restarts_the_wait_and_the_old_timer_is_stale() {
        let (mut p, old) = waiting();
        let new = p.moved(10.0 + REST_SLOP + 0.5, 10.0).expect("restarted");
        assert_ne!(old, new);
        assert_eq!(p.timer(old), None, "the old timer no longer fires");
        assert_eq!(p.timer(new), Some(PeekIt));
    }

    #[test]
    fn moving_no_more_than_the_slop_does_not_restart_the_wait() {
        let (mut p, seq) = waiting();
        assert_eq!(p.moved(10.0 + REST_SLOP, 10.0), None);
        assert_eq!(p.moved(10.0, 10.0 - REST_SLOP), None);
        assert_eq!(p.moved(12.0, 12.0), None, "2.8 px away, diagonally");
        assert_eq!(p.timer(seq), Some(PeekIt), "the first timer still stands");
    }

    #[test]
    fn the_slop_is_measured_from_where_it_last_rested_not_from_the_last_move() {
        let (mut p, _) = waiting();
        // Creeping by 3 px at a time drifts away from the resting point: the second step restarts.
        assert_eq!(p.moved(13.0, 10.0), None);
        let seq = p.moved(16.0, 10.0).expect("6 px from where it rested");
        // The new resting point is where it restarted.
        assert_eq!(p.moved(18.0, 10.0), None);
        assert_eq!(p.timer(seq), Some(PeekIt));
    }

    #[test]
    fn moving_outside_a_wait_never_starts_one() {
        let mut idle = Peek::default();
        assert_eq!(idle.moved(1.0, 1.0), None);
        assert_eq!(idle.moved(99.0, 99.0), None);
        assert_eq!(idle.phase, Phase::Idle);
        let mut p = peeking();
        assert_eq!(p.moved(99.0, 99.0), None);
        assert_eq!(p.phase, Phase::Peeking);
        let mut pinned = Peek::default();
        pinned.click();
        assert_eq!(pinned.moved(99.0, 99.0), None);
        assert_eq!(pinned.phase, Phase::Pinned);
    }

    #[test]
    fn leave_while_peeking_unpeeks() {
        let mut p = peeking();
        assert_eq!(p.leave(), Some(Unpeek));
        assert_eq!(p.phase, Phase::Idle);
    }

    #[test]
    fn nothing_of_a_peek_is_kept_the_next_entry_waits_afresh() {
        let mut p = peeking();
        p.leave();
        let seq = p.enter().expect("a new wait");
        assert_eq!(p.phase, Phase::Waiting(seq));
        // Nothing is hidden until its own timer, and the first move re-marks the resting point.
        assert_eq!(p.moved(50.0, 50.0), None);
        assert_eq!(p.timer(seq), Some(PeekIt));
    }

    /// Was: a click while peeking sent nothing (the old peek had hidden everything itself); now the
    /// shell keeps the peek's windows apart per output, so the click says Hide and it pins them.
    #[test]
    fn click_while_peeking_pins_and_leave_keeps_hidden() {
        let mut p = peeking();
        assert_eq!(p.click(), Some(Hide));
        assert_eq!(p.phase, Phase::Pinned);
        assert_eq!(p.leave(), None, "leaving after the click restores nothing");
        assert_eq!(p.phase, Phase::Pinned);
    }

    #[test]
    fn click_again_after_pinning_restores() {
        let mut p = peeking();
        p.click();
        assert_eq!(p.click(), Some(Restore));
        assert_eq!(p.phase, Phase::Idle);
    }

    #[test]
    fn enter_when_pinned_does_nothing() {
        let mut p = Peek::default();
        assert_eq!(p.click(), Some(Hide));
        assert_eq!(p.phase, Phase::Pinned);
        assert_eq!(p.enter(), None);
        assert_eq!(p.leave(), None);
        assert_eq!(p.phase, Phase::Pinned);
    }

    #[test]
    fn click_without_peek_hides_and_pins_and_another_click_restores() {
        let mut p = Peek::default();
        assert_eq!(p.click(), Some(Hide));
        assert_eq!(p.phase, Phase::Pinned);
        assert_eq!(p.click(), Some(Restore));
        assert_eq!(p.phase, Phase::Idle);
    }

    #[test]
    fn click_while_waiting_hides_and_makes_the_timer_stale() {
        let (mut p, seq) = waiting();
        assert_eq!(p.click(), Some(Hide));
        assert_eq!(p.timer(seq), None);
        assert_eq!(p.phase, Phase::Pinned);
    }

    #[test]
    fn a_stale_timer_after_a_pinned_click_and_restore_does_nothing() {
        let (mut p, seq) = waiting();
        p.click();
        p.click();
        assert_eq!(p.phase, Phase::Idle);
        assert_eq!(p.timer(seq), None, "the wait before the click is long gone");
    }

    #[test]
    fn the_command_names_the_buttons_own_output() {
        assert_eq!(
            command(Unpeek, "DP-3"),
            Some(AppletCmd::ShowDesktopOn { action: Unpeek, output: "DP-3".to_owned() })
        );
    }

    #[test]
    fn with_no_output_known_nothing_is_sent() {
        for action in [PeekIt, Unpeek, Hide, Restore] {
            assert_eq!(command(action, ""), None);
        }
    }

    #[test]
    fn the_rest_before_a_peek_is_700_ms() {
        assert_eq!(PEEK_DELAY, std::time::Duration::from_millis(700));
    }
}
