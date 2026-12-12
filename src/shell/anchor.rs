// SPDX-License-Identifier: GPL-3.0-only

//! A permanent, invisible anchor surface for the shell, so the iced clipboard is never rebuilt.
//!
//! Why: `iced_winit` (libcosmic be7937d, `iced/winit/src/lib.rs`) binds its clipboard
//! (smithay-clipboard, which shares the Wayland connection) to the first window that opens when
//! it has none (`lib.rs:994`, `if clipboard.window_id().is_none() { clipboard = Clipboard::connect(..) }`);
//! when that window closes it drops the clipboard and binds a new one to the first window left,
//! or to none (`lib.rs:2179-2192`). The shell has at most one popup at a time
//! (`surfaces.rs`), so every preview or menu used to rebuild the clipboard: each rebuild leaks a
//! `wl_registry`/`wl_seat`/`wl_output` on the server and races with `data_offer(new_id)`, and
//! the connection dies with `EINVAL`. With an anchor opened before any popup and never closed,
//! the clipboard stays bound to it for the life of the shell.
//!
//! The anchor is a 1x1 layer surface on the background layer, with no edge to stick to, no
//! exclusive zone, no keyboard, and an empty input zone (it never takes a click). Nothing
//! draws on it: `Shell::view_window` hands a window that no part claims `widget::text("")`, and
//! the shell's style (`cosmic::applet::style()`) has a fully transparent background.
//!
//! The compositor may still close it (`LayerEvent::Done`, e.g. when its output goes away). The
//! anchor then reopens, always with a fresh `window::Id`, on the output that has been present
//! the longest (an output that vanishes and returns goes to the end of the line, so a flaky
//! HDMI is not chosen while another output is there). With no output it waits for the next one.
//! At most [`MAX_REOPENS`] reopenings in [`REOPEN_WINDOW`]: past that it waits, and only an
//! output created once the window has emptied wakes it, so a compositor that keeps closing the
//! surface cannot make a loop. Every decision here is pure (`State`); time comes from the caller.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use cosmic::{
    app,
    cctk::sctk::reexports::client::protocol::wl_output::WlOutput,
    iced::{
        Limits, Subscription, event,
        platform_specific::{
            runtime::wayland::layer_surface::{IcedOutput, SctkLayerSurfaceSettings},
            shell::commands::layer_surface::{
                Anchor as Edges, KeyboardInteractivity, Layer, get_layer_surface,
            },
        },
        window,
    },
};

/// The most reopenings allowed inside [`REOPEN_WINDOW`].
pub const MAX_REOPENS: usize = 5;
/// The sliding window the reopenings are counted in.
pub const REOPEN_WINDOW: Duration = Duration::from_secs(60);

/// A surface to open: its fresh id and where (`None`: the compositor's active output, used
/// before any output is known).
#[derive(Debug, Clone, PartialEq)]
pub struct Open<O> {
    pub id: window::Id,
    pub output: Option<O>,
}

/// What the anchor knows, with no I/O: the id it has now, the outputs in order of arrival, the
/// output it sits on, and when it last reopened.
#[derive(Debug)]
pub struct State<O> {
    id: Option<window::Id>,
    on: Option<O>,
    outputs: Vec<(String, O)>,
    reopened: VecDeque<Instant>,
}

impl<O: Clone + PartialEq> State<O> {
    pub fn new() -> Self {
        Self {
            id: None,
            on: None,
            outputs: Vec::new(),
            reopened: VecDeque::new(),
        }
    }

    /// The id of the live anchor (`None`: closed, or not opened yet).
    pub fn id(&self) -> Option<window::Id> {
        self.id
    }

    /// The first opening, at startup: now, on the active output (no output is known yet). It
    /// does not count against the reopening limit.
    pub fn start(&mut self) -> Open<O> {
        let id = window::Id::unique();
        self.id = Some(id);
        self.on = None;
        Open { id, output: None }
    }

    /// The compositor closed a layer surface. Only the anchor's own id matters; any other is
    /// ignored. It reopens on the oldest present output, if the limit allows.
    pub fn closed(&mut self, id: window::Id, now: Instant) -> Option<Open<O>> {
        if self.id != Some(id) {
            return None;
        }
        self.id = None;
        self.on = None;
        tracing::info!("the clipboard anchor was closed by the compositor");
        self.reopen(now)
    }

    /// An output appeared (it goes to the end of the line). With the anchor absent, it reopens
    /// there.
    pub fn output_added(&mut self, name: String, output: O, now: Instant) -> Option<Open<O>> {
        if !self.outputs.iter().any(|(_, known)| *known == output) {
            self.outputs.push((name, output));
        }
        self.reopen(now)
    }

    /// An output went away. Only noted: when it was the anchor's, the compositor sends the
    /// `Done` next, and the reopening comes from that.
    pub fn output_removed(&mut self, output: &O) {
        self.outputs.retain(|(_, known)| known != output);
        if self.on.as_ref() == Some(output) {
            tracing::info!("the output of the clipboard anchor is gone; waiting for its Done");
        }
    }

    /// Opens a new anchor if none is live, there is an output, and the limit allows it.
    fn reopen(&mut self, now: Instant) -> Option<Open<O>> {
        if self.id.is_some() {
            return None;
        }
        let Some((name, output)) = self.outputs.first().cloned() else {
            tracing::info!("no output for the clipboard anchor; waiting for one");
            return None;
        };
        while let Some(oldest) = self.reopened.front() {
            if now.saturating_duration_since(*oldest) >= REOPEN_WINDOW {
                self.reopened.pop_front();
            } else {
                break;
            }
        }
        if self.reopened.len() >= MAX_REOPENS {
            tracing::warn!(
                max = MAX_REOPENS,
                window_secs = REOPEN_WINDOW.as_secs(),
                "the clipboard anchor keeps closing; not reopening it until a new output comes"
            );
            return None;
        }
        self.reopened.push_back(now);
        let id = window::Id::unique();
        self.id = Some(id);
        self.on = Some(output.clone());
        tracing::info!(output = name, "reopening the clipboard anchor");
        Some(Open {
            id,
            output: Some(output),
        })
    }
}

impl<O: Clone + PartialEq> Default for State<O> {
    fn default() -> Self {
        Self::new()
    }
}

/// What reaches the anchor from the compositor.
#[derive(Debug, Clone)]
pub enum Event {
    /// A layer surface was closed by the compositor (any: `State::closed` checks the id).
    Closed(window::Id),
    OutputAdded(String, WlOutput),
    OutputRemoved(WlOutput),
}

/// The layer-closed and output events the anchor lives by.
pub fn subscription() -> Subscription<Event> {
    event::listen_with(|event, _, _| {
        use cosmic::iced::event::wayland::{Event as Wayland, LayerEvent, OutputEvent};
        match event {
            cosmic::iced::Event::PlatformSpecific(
                cosmic::iced::event::PlatformSpecific::Wayland(Wayland::Layer(
                    LayerEvent::Done,
                    _,
                    id,
                )),
            ) => Some(Event::Closed(id)),
            cosmic::iced::Event::PlatformSpecific(
                cosmic::iced::event::PlatformSpecific::Wayland(Wayland::Output(
                    OutputEvent::Created(info),
                    output,
                )),
            ) => {
                let name = info.and_then(|info| info.name).unwrap_or_default();
                Some(Event::OutputAdded(name, output))
            }
            cosmic::iced::Event::PlatformSpecific(
                cosmic::iced::event::PlatformSpecific::Wayland(Wayland::Output(
                    OutputEvent::Removed,
                    output,
                )),
            ) => Some(Event::OutputRemoved(output)),
            _ => None,
        }
    })
}

/// The anchor of the shell: the state above, and the surface it opens.
pub struct Anchor {
    state: State<WlOutput>,
}

impl Anchor {
    /// The anchor and the task that opens its first surface (to run before any popup opens).
    pub fn start<M: Send + 'static>() -> (Self, app::Task<M>) {
        let mut state = State::new();
        let open = state.start();
        (Self { state }, surface(open))
    }

    pub fn update<M: Send + 'static>(&mut self, event: Event, now: Instant) -> app::Task<M> {
        let open = match event {
            Event::Closed(id) => self.state.closed(id, now),
            Event::OutputAdded(name, output) => self.state.output_added(name, output, now),
            Event::OutputRemoved(output) => {
                self.state.output_removed(&output);
                None
            }
        };
        open.map_or_else(app::Task::none, surface)
    }

    /// The id of the live anchor surface (for a part that needs to tell it from its own).
    #[allow(dead_code)]
    pub fn id(&self) -> Option<window::Id> {
        self.state.id()
    }
}

/// The 1x1 invisible layer surface: background layer, no edge, no zone, no keyboard, and an
/// empty input zone, so it never takes a click.
fn surface<M: Send + 'static>(open: Open<WlOutput>) -> app::Task<M> {
    get_layer_surface(SctkLayerSurfaceSettings {
        id: open.id,
        layer: Layer::Background,
        keyboard_interactivity: KeyboardInteractivity::None,
        anchor: Edges::empty(),
        output: open.output.map_or(IcedOutput::Active, IcedOutput::Output),
        namespace: "cosmic-taskbar-anchor".into(),
        size: Some((Some(1), Some(1))),
        input_zone: Some(Vec::new()),
        exclusive_zone: 0,
        size_limits: Limits::NONE
            .min_width(1.0)
            .min_height(1.0)
            .max_width(1.0)
            .max_height(1.0),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(base: Instant, secs: u64) -> Instant {
        base + Duration::from_secs(secs)
    }

    /// An anchor already started, with the given outputs known (and the anchor open).
    fn with(outputs: &[(&str, u32)]) -> State<u32> {
        let mut s = State::new();
        s.start();
        for (name, o) in outputs {
            // The anchor is open, so adding outputs opens nothing.
            assert!(
                s.output_added((*name).to_string(), *o, Instant::now())
                    .is_none()
            );
        }
        s
    }

    #[test]
    fn opens_at_startup_on_the_active_output() {
        let mut s: State<u32> = State::new();
        assert_eq!(s.id(), None);
        let open = s.start();
        assert_eq!(open.output, None);
        assert_eq!(s.id(), Some(open.id));
    }

    #[test]
    fn done_of_its_own_id_reopens_on_the_oldest_output() {
        let mut s = with(&[("DP-1", 1), ("DP-2", 2), ("HDMI-A-1", 3)]);
        let id = s.id().unwrap();
        let open = s.closed(id, Instant::now()).expect("reopens");
        assert_eq!(open.output, Some(1));
        assert_eq!(s.id(), Some(open.id));
    }

    #[test]
    fn done_of_another_id_is_ignored() {
        let mut s = with(&[("DP-1", 1)]);
        let mine = s.id();
        assert!(s.closed(window::Id::unique(), Instant::now()).is_none());
        assert_eq!(s.id(), mine);
    }

    #[test]
    fn a_vanished_output_that_returns_goes_to_the_end() {
        let mut s = with(&[("HDMI-A-1", 3), ("DP-1", 1), ("DP-2", 2)]);
        s.output_removed(&3);
        assert!(
            s.output_added("HDMI-A-1".into(), 3, Instant::now())
                .is_none()
        );
        let id = s.id().unwrap();
        let open = s.closed(id, Instant::now()).expect("reopens");
        assert_eq!(open.output, Some(1), "DP-1, not the HDMI that came back");
    }

    #[test]
    fn the_removal_of_its_own_output_only_notes_it() {
        let mut s = with(&[("DP-1", 1), ("DP-2", 2)]);
        let id = s.id();
        s.output_removed(&1);
        assert_eq!(s.id(), id, "the id stays until the compositor's Done");
        let open = s.closed(id.unwrap(), Instant::now()).expect("reopens");
        assert_eq!(open.output, Some(2));
    }

    #[test]
    fn without_outputs_it_waits_and_reopens_when_one_comes() {
        let mut s: State<u32> = State::new();
        let first = s.start();
        assert!(s.closed(first.id, Instant::now()).is_none());
        assert_eq!(s.id(), None);
        let open = s
            .output_added("DP-1".into(), 1, Instant::now())
            .expect("reopens");
        assert_eq!(open.output, Some(1));
        assert_eq!(s.id(), Some(open.id));
    }

    #[test]
    fn done_without_outputs_then_an_output_reopens_only_once() {
        let mut s: State<u32> = State::new();
        let first = s.start();
        assert!(s.closed(first.id, Instant::now()).is_none());
        assert!(s.output_added("DP-1".into(), 1, Instant::now()).is_some());
        assert!(s.output_added("DP-2".into(), 2, Instant::now()).is_none());
    }

    #[test]
    fn the_sixth_close_in_a_minute_does_not_reopen_and_a_minute_later_it_does() {
        let base = Instant::now();
        let mut s = with(&[("DP-1", 1)]);
        // Five reopenings, ten seconds apart.
        for n in 0..MAX_REOPENS as u64 {
            let id = s.id().unwrap();
            assert!(s.closed(id, at(base, n * 10)).is_some(), "reopening {n}");
        }
        // The sixth close, 50 s after the first reopening: it waits.
        let id = s.id().unwrap();
        assert!(s.closed(id, at(base, 50)).is_none());
        assert_eq!(s.id(), None);
        // An output created while the window is still full does not wake it.
        assert!(s.output_added("DP-2".into(), 2, at(base, 55)).is_none());
        // Once the window has emptied (the first reopening, at 0 s, is 60 s old), one does.
        let open = s
            .output_added("DP-3".into(), 3, at(base, 61))
            .expect("reopens");
        assert_eq!(open.output, Some(1));
    }

    #[test]
    fn the_window_slides_so_a_close_after_a_minute_reopens() {
        let base = Instant::now();
        let mut s = with(&[("DP-1", 1)]);
        for n in 0..MAX_REOPENS as u64 {
            let id = s.id().unwrap();
            assert!(s.closed(id, at(base, n)).is_some());
        }
        let id = s.id().unwrap();
        assert!(s.closed(id, at(base, 59)).is_none());
        // Back to a live anchor through an output, then closing again 60 s after the first.
        assert!(s.output_added("DP-2".into(), 2, at(base, 60)).is_some());
    }

    #[test]
    fn every_reopening_has_a_new_id() {
        let mut s = with(&[("DP-1", 1)]);
        let mut seen = vec![s.id().unwrap()];
        for _ in 0..3 {
            let id = s.id().unwrap();
            let open = s.closed(id, Instant::now()).expect("reopens");
            assert!(!seen.contains(&open.id));
            seen.push(open.id);
        }
    }
}
