// SPDX-License-Identifier: GPL-3.0-only

//! Isolated Alt+Tab / Super+Tab window switcher (`io.github.Aenes0.CosmicSwitcher`).
//!
//! Runs as a part of the shell (`cosmic-taskbar shell`): it draws on a Wayland `layer-shell`
//! surface on Vulkan GPU (`wgpu`) and takes its windows, thumbnails and apps from the shell's
//! shared state (`shell::state`); it has no Wayland connection of its own. It owns its own D-Bus
//! name so it never collides with system `cosmic-workspaces`.

mod icons;
pub(crate) mod service;
mod state;
mod view;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cosmic::{
    Element, Task, app,
    cctk::sctk::reexports::client::protocol::wl_output::WlOutput,
    iced::{
        self, Limits, Subscription, event,
        keyboard,
        mouse::ScrollDelta,
        platform_specific::{
            runtime::wayland::layer_surface::{IcedOutput, SctkLayerSurfaceSettings},
            shell::commands::layer_surface::{
                Anchor, KeyboardInteractivity, Layer, destroy_layer_surface, get_layer_surface,
            },
        },
        window,
    },
    widget,
};

use crate::shared::preview_card::Picture;
use crate::shell::capture::ThumbStore;
use crate::shell::part::{Part, Timer};
use crate::shell::proto::SwitcherAction;
use crate::shell::state as shell_state;
use crate::shell::windows::{Cmd, Snapshot, Win};

use icons::IconResolver;
use service::DbusEvent;
use state::{
    CycleSource, GRID_GAP, GridSpec, HEADER_H, HELD_CHECK_MS, KeyAction, LABEL_H, Mru, Outcome,
    PANEL_DELAY_MS, PANEL_PADDING, SwitcherState, key_action, layout, output_named, should_dedup,
};

pub const APP_ID: &str = "io.github.Aenes0.CosmicSwitcher";

/// Safety net so an Alt+Tab grab can never remain stuck if a modifier release is missed.
const SWITCHER_SAFETY_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug)]
pub enum Msg {
    Dbus(DbusEvent),
    Output(String, WlOutput, f32, f32),
    OutputGone(WlOutput),
    /// A key on a surface (`window`): only this part's own are its business when hosted.
    KeyAction(window::Id, KeyAction, bool),
    ModifiersChanged { window: window::Id, alt: bool, logo: bool },
    OnScroll(ScrollDelta),
    ShowPanel(u64),
    HeldCheck(u64),
    SafetyTimeout(u64),
    Activate(String),
    CloseWindow(String),
    Hover(Option<String>),
    Cancel,
    Beat,
    Trim,
    Ignore,
}

struct Output {
    name: String,
    handle: WlOutput,
    width: f32,
    height: f32,
}

pub struct SwitcherApp {
    core: app::Core,
    outputs: Vec<Output>,
    surface: Option<window::Id>,
    active_output: Option<String>,
    pub(crate) windows: HashMap<String, Win>,
    window_order: Vec<String>,
    mru: Mru<String>,
    pub(crate) switcher: Option<SwitcherState<String>>,
    gen_id: u64,
    last_cycle: Option<(Instant, CycleSource)>,
    pub(crate) thumbs: HashMap<String, Picture>,
    pub(crate) icons: IconResolver,
    pub(crate) hovered: Option<String>,
    /// Hosted by the shell: its bus and its beat are the shell's, and only events on its own
    /// surface count. Alone (the old process), as it always was.
    in_shell: bool,
}

/// The core as this part sets it up: a transparent fullscreen overlay never auto-blurs the
/// entire desktop.
fn tuned(mut core: app::Core) -> app::Core {
    core.set_auto_blur(Default::default());
    core
}

impl SwitcherApp {
    fn build(core: app::Core, in_shell: bool) -> Self {
        Self {
            core: tuned(core),
            outputs: Vec::new(),
            surface: None,
            active_output: None,
            windows: HashMap::new(),
            window_order: Vec::new(),
            mru: Mru::new(),
            switcher: None,
            gen_id: 0,
            last_cycle: None,
            thumbs: HashMap::new(),
            icons: IconResolver::new(),
            hovered: None,
            in_shell,
        }
    }

    /// The switcher with nothing shown and no I/O, for tests.
    #[cfg(test)]
    fn idle_for_test() -> Self {
        Self::build(app::Core::default(), true)
    }

    /// The periodic wake-ups the switcher needs right now; `subscription()` builds its time
    /// subscriptions from this list and from nothing else. The switcher has no animation and
    /// nothing to refresh on a clock, so hosted it asks for none: the beat is the shell's.
    /// Alone (the old process, `run`), it still tells systemd it is alive, as the watchdog.
    pub fn timers(&self) -> Vec<Timer> {
        if !self.in_shell && service::watchdog_period().is_some() {
            vec![Timer::Watchdog]
        } else {
            Vec::new()
        }
    }

    /// The switcher as a part of the shell: its bus is served on the shell's connection and
    /// the shell tells systemd.
    pub fn hosted(core: app::Core) -> Self {
        Self::build(core, true)
    }

    /// What is asked of the switcher on the shell's socket: the same as on its bus.
    pub fn act(&mut self, action: SwitcherAction) -> app::Task<Msg> {
        self.on_dbus(match action {
            SwitcherAction::Show { reverse, output } => DbusEvent::ShowSwitcherOn { reverse, output },
            SwitcherAction::Overview { output } => DbusEvent::ShowOverviewOn { output },
            SwitcherAction::Cycle(delta) => DbusEvent::Cycle { delta },
            SwitcherAction::Release => DbusEvent::Release,
            SwitcherAction::Hide => DbusEvent::Hide,
        })
    }

    /// What the bus (or the shell's socket, by `act`) asks.
    fn on_dbus(&mut self, event: DbusEvent) -> app::Task<Msg> {
        match event {
            DbusEvent::ShowSwitcher { reverse } => self.open_switcher(reverse, "", false),
            DbusEvent::ShowSwitcherOn { reverse, output } => {
                self.open_switcher(reverse, &output, false)
            }
            DbusEvent::ShowOverviewOn { output } => self.open_switcher(false, &output, true),
            DbusEvent::Cycle { delta } => self.cycle(delta, CycleSource::Dbus),
            DbusEvent::Release => self.confirm(),
            DbusEvent::Hide => self.hide(),
            // The shell tells systemd when hosted.
            DbusEvent::Ready => {
                if !self.in_shell {
                    service::sd_ready();
                }
                Task::none()
            }
            // Another host took the name: there is nothing left to do here, and ending the
            // process is never ours to do (alone or hosted, it is the shell's to go on).
            DbusEvent::Quit => {
                tracing::warn!("the switcher's bus name was taken by another process");
                Task::none()
            }
        }
    }

    /// Available inner width and height for the grid on the active output.
    pub(crate) fn switcher_avail(&self) -> (f32, f32) {
        let (out_w, out_h) = self
            .active_output
            .as_deref()
            .and_then(|name| self.outputs.iter().find(|o| o.name == name))
            .or_else(|| self.outputs.first())
            .map_or((1920.0, 1080.0), |o| (o.width, o.height));
        let avail_w = (out_w * 0.86 - 2.0 * PANEL_PADDING).max(320.0);
        let avail_h = (out_h * 0.78 - 2.0 * PANEL_PADDING - HEADER_H - 14.0).max(220.0);
        (avail_w, avail_h)
    }

    pub(crate) fn switcher_grid(&self) -> GridSpec {
        let (avail_w, avail_h) = self.switcher_avail();
        let count = self.switcher.as_ref().map_or(0, |s| s.order().len());
        layout(avail_w, avail_h, count, GRID_GAP, LABEL_H)
    }

    fn focused_output_name(&self) -> Option<String> {
        let ordered = self.mru.ordered(&self.window_order);
        ordered
            .first()
            .and_then(|id| self.windows.get(id))
            .and_then(|w| w.outputs.first().cloned())
            .or_else(|| self.outputs.first().map(|o| o.name.clone()))
    }

    fn resolve_output(&self, requested: &str) -> (Option<String>, IcedOutput) {
        let known: Vec<(String, WlOutput)> = self
            .outputs
            .iter()
            .map(|o| (o.name.clone(), o.handle.clone()))
            .collect();
        if let Some(handle) = output_named(requested, &known) {
            return (Some(requested.to_owned()), IcedOutput::Output(handle));
        }
        if let Some(focused) = self.focused_output_name()
            && let Some(handle) = output_named(&focused, &known)
        {
            return (Some(focused), IcedOutput::Output(handle));
        }
        (None, IcedOutput::Active)
    }

    fn open_switcher(
        &mut self,
        reverse: bool,
        requested_output: &str,
        sticky: bool,
    ) -> app::Task<Msg> {
        // Toggle closed if already open in sticky overview mode.
        if sticky && self.switcher.as_ref().is_some_and(SwitcherState::is_sticky) {
            return self.hide();
        }
        // If already open in Alt+Tab mode, another shortcut press advances selection.
        if !sticky && self.switcher.is_some() {
            return self.cycle(if reverse { -1 } else { 1 }, CycleSource::Dbus);
        }

        let mut tasks: Vec<app::Task<Msg>> = Vec::new();
        if self.surface.is_some() {
            tasks.push(self.hide());
        }

        let ordered = self.mru.ordered(&self.window_order);
        let state = SwitcherState::open(ordered.clone(), reverse, sticky);
        self.switcher = Some(state);
        self.gen_id += 1;
        let gen_id = self.gen_id;
        self.hovered = None;
        self.last_cycle = None;

        // Pre-resolve icons before view() runs.
        self.icons
            .ensure_all(self.windows.values().map(|w| w.app_id.as_str()));

        // What the shell already holds of these windows shows at once; the captures asked for
        // now are ready when the panel shows.
        self.thumbs = stored_thumbs(&shell_state::get().thumbs, &ordered);
        self.start_captures(&ordered);

        let (out_name, iced_output) = self.resolve_output(requested_output);
        self.active_output = out_name;

        let id = window::Id::unique();
        self.surface = Some(id);
        tasks.push(get_layer_surface(SctkLayerSurfaceSettings {
            id,
            layer: Layer::Overlay,
            keyboard_interactivity: KeyboardInteractivity::Exclusive,
            anchor: Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
            output: iced_output,
            namespace: "cosmic-switcher".into(),
            size: Some((None, None)),
            exclusive_zone: -1,
            size_limits: Limits::NONE.min_width(1.0).min_height(1.0),
            ..Default::default()
        }));

        if !sticky {
            tasks.push(Task::perform(
                tokio::time::sleep(Duration::from_millis(PANEL_DELAY_MS)),
                move |()| cosmic::Action::App(Msg::ShowPanel(gen_id)),
            ));
            tasks.push(Task::perform(
                tokio::time::sleep(Duration::from_millis(HELD_CHECK_MS)),
                move |()| cosmic::Action::App(Msg::HeldCheck(gen_id)),
            ));
            tasks.push(Task::perform(
                tokio::time::sleep(SWITCHER_SAFETY_TIMEOUT),
                move |()| cosmic::Action::App(Msg::SafetyTimeout(gen_id)),
            ));
        }

        Task::batch(tasks)
    }

    fn cycle(&mut self, delta: i32, source: CycleSource) -> app::Task<Msg> {
        let now = Instant::now();
        if should_dedup(self.last_cycle, now, source) {
            return Task::none();
        }
        let Some(state) = self.switcher.as_mut() else {
            return Task::none();
        };
        state.cycle(delta);
        // Pressing Tab a second time shows the panel immediately without waiting.
        if !state.panel_visible() {
            state.show_panel();
        }
        self.last_cycle = Some((now, source));

        let index = state.selected_index();
        let total = state.order().len();
        let grid = self.switcher_grid();
        if grid.scrolls && total > 0 {
            let rows = total.div_ceil(grid.cols);
            let fraction = if rows > 1 {
                (index / grid.cols) as f32 / (rows - 1) as f32
            } else {
                0.0
            };
            cosmic::iced::runtime::widget::operation::snap_to(
                view::SWITCHER_SCROLL_ID.clone(),
                iced::widget::scrollable::RelativeOffset {
                    x: None,
                    y: Some(fraction),
                },
            )
        } else {
            Task::none()
        }
    }

    fn confirm(&mut self) -> app::Task<Msg> {
        if let Some(state) = self.switcher.take()
            && let Outcome::Activate(id) = state.release()
        {
            self.activate_window(id);
        }
        self.hide()
    }

    fn activate_window(&mut self, id: String) {
        self.mru.touch(id.clone());
        send_to_windows(Cmd::Activate(id));
    }

    /// Tells the shell's scheduler which windows show, and asks for the captures it says are due.
    fn start_captures(&self, shown: &[String]) {
        let shared = shell_state::get();
        let due = shared
            .capture
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .show(shown, Instant::now());
        if !due.is_empty() {
            send_to_windows(Cmd::Capture(due));
        }
    }

    fn hide(&mut self) -> app::Task<Msg> {
        // The scheduler is shared with the taskbar's preview: only a switcher that was open
        // may tell it that nothing shows.
        let was_open = self.switcher.is_some() || self.surface.is_some();
        self.switcher = None;
        self.active_output = None;
        self.hovered = None;
        self.last_cycle = None;
        if was_open {
            shell_state::get()
                .capture
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .hide();
        }
        self.thumbs.clear();

        let Some(id) = self.surface.take() else {
            return Task::none();
        };
        let trim = Task::perform(tokio::time::sleep(Duration::from_millis(500)), |()| {
            cosmic::Action::App(Msg::Trim)
        });
        Task::batch([destroy_layer_surface(id), trim])
    }

    // Used once the shell calls `Part::windows_changed`.
    #[allow(dead_code)]
    fn update_windows(&mut self, list: &[Win]) {
        let prev_active: HashMap<String, bool> = self
            .windows
            .iter()
            .map(|(id, w)| (id.clone(), w.active))
            .collect();

        let mut next_map = HashMap::with_capacity(list.len());
        let mut present_ids = Vec::with_capacity(list.len());

        for win in list {
            let was_active = prev_active.get(&win.id).copied().unwrap_or(false);
            if win.active && !was_active {
                self.mru.touch(win.id.clone());
            }
            present_ids.push(win.id.clone());
            next_map.insert(win.id.clone(), win.clone());
        }

        // Remove closed windows from MRU, active switcher session, and thumbnail cache.
        self.mru.retain_present(&present_ids);
        self.thumbs.retain(|id, _| next_map.contains_key(id));
        if let Some(state) = self.switcher.as_mut() {
            let closed: Vec<String> = state
                .order()
                .iter()
                .filter(|id| !next_map.contains_key(*id))
                .cloned()
                .collect();
            for id in closed {
                state.remove(&id);
            }
        }

        // Keep stable insertion order for unseen windows.
        self.window_order.retain(|id| next_map.contains_key(id));
        for id in &present_ids {
            if !self.window_order.contains(id) {
                self.window_order.push(id.clone());
            }
        }

        self.windows = next_map;
        if self.switcher.is_some() {
            self.icons
                .ensure_all(self.windows.values().map(|w| w.app_id.as_str()));
        }
    }
}

impl cosmic::Application for SwitcherApp {
    type Message = Msg;
    type Executor = cosmic::SingleThreadExecutor;
    type Flags = ();
    const APP_ID: &'static str = APP_ID;

    fn init(core: app::Core, _flags: ()) -> (Self, app::Task<Msg>) {
        (Self::build(core, false), Task::none())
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

    fn update(&mut self, message: Msg) -> app::Task<Msg> {
        match message {
            Msg::Dbus(evt) => return self.on_dbus(evt),
            Msg::Output(name, handle, width, height) => {
                match self.outputs.iter_mut().find(|o| o.handle == handle) {
                    Some(existing) => {
                        existing.name = name;
                        if width > 0.0 {
                            existing.width = width;
                        }
                        if height > 0.0 {
                            existing.height = height;
                        }
                    }
                    None => self.outputs.push(Output {
                        name,
                        handle,
                        width: if width > 0.0 { width } else { 1920.0 },
                        height: if height > 0.0 { height } else { 1080.0 },
                    }),
                }
            }
            Msg::OutputGone(handle) => {
                self.outputs.retain(|o| o.handle != handle);
            }
            Msg::KeyAction(window, action, modifier_held) => {
                if self.in_shell && !self.owns(window) {
                    return Task::none();
                }
                if self.switcher.is_none() {
                    return Task::none();
                }
                if modifier_held && let Some(state) = self.switcher.as_mut() {
                    state.note_modifier_held();
                }
                match action {
                    KeyAction::Cancel => return self.hide(),
                    KeyAction::Confirm => return self.confirm(),
                    KeyAction::Cycle(delta) => {
                        return self.cycle(delta, CycleSource::Keyboard);
                    }
                    KeyAction::Row(rows) => {
                        let cols = self.switcher_grid().cols as i32;
                        return self.cycle(rows * cols, CycleSource::Keyboard);
                    }
                }
            }
            Msg::ModifiersChanged { window, alt, logo } => {
                if self.in_shell && !self.owns(window) {
                    return Task::none();
                }
                if (alt || logo) && let Some(state) = self.switcher.as_mut() {
                    state.note_modifier_held();
                }
                if let Some(state) = self.switcher.as_ref()
                    && !state.is_sticky()
                    && !alt
                    && !logo
                    && std::env::var_os("CS_NO_HELD_CHECK").is_none()
                {
                    return self.confirm();
                }
            }
            Msg::OnScroll(delta) => {
                let y = match delta {
                    ScrollDelta::Lines { y, .. } => y,
                    ScrollDelta::Pixels { y, .. } => y / 40.0,
                };
                if y > 0.0 {
                    return self.cycle(-1, CycleSource::Keyboard);
                } else if y < 0.0 {
                    return self.cycle(1, CycleSource::Keyboard);
                }
            }
            Msg::ShowPanel(gen_id) => {
                if gen_id == self.gen_id
                    && let Some(state) = self.switcher.as_mut()
                {
                    state.show_panel();
                }
            }
            Msg::HeldCheck(gen_id) => {
                if std::env::var_os("CS_NO_HELD_CHECK").is_some() {
                    return Task::none();
                }
                if gen_id == self.gen_id
                    && self
                        .switcher
                        .as_ref()
                        .is_some_and(SwitcherState::modifier_already_released)
                {
                    tracing::debug!("switcher: modifier never observed held, confirming switch");
                    return self.confirm();
                }
            }
            Msg::SafetyTimeout(gen_id) => {
                if gen_id == self.gen_id
                    && self
                        .switcher
                        .as_ref()
                        .is_some_and(|s| !s.is_sticky())
                    && std::env::var_os("CS_NO_HELD_CHECK").is_none()
                {
                    tracing::warn!("switcher: safety timeout elapsed, closing");
                    return self.hide();
                }
            }
            Msg::Activate(id) => {
                self.activate_window(id);
                return self.hide();
            }
            Msg::CloseWindow(id) => {
                send_to_windows(Cmd::Close(id));
            }
            Msg::Hover(id) => self.hovered = id,
            Msg::Cancel => return self.hide(),
            Msg::Beat => {
                // Hosted, the shell's own beat says it all.
                if !self.in_shell {
                    service::sd_beat();
                }
            }
            Msg::Trim => {
                if self.surface.is_none() {
                    // SAFETY: hands freed thumbnail memory back to the OS.
                    unsafe { libc::malloc_trim(0) };
                }
            }
            Msg::Ignore => {}
        }
        Task::none()
    }

    fn subscription(&self) -> Subscription<Msg> {
        let mut subs = vec![
            service::subscription(self.in_shell).map(Msg::Dbus),
            event::listen_with(|evt, _, _| {
                use iced::event::wayland::{Event as Wayland, OutputEvent};
                match evt {
                    iced::Event::PlatformSpecific(
                        iced::event::PlatformSpecific::Wayland(Wayland::Output(
                            OutputEvent::Created(Some(info)) | OutputEvent::InfoUpdate(info),
                            output,
                        )),
                    ) => {
                        let (w, h) = info
                            .logical_size
                            .map_or((0.0, 0.0), |(w, h)| (w as f32, h as f32));
                        info.name.map(|name| Msg::Output(name, output, w, h))
                    }
                    iced::Event::PlatformSpecific(
                        iced::event::PlatformSpecific::Wayland(Wayland::Output(
                            OutputEvent::Removed,
                            output,
                        )),
                    ) => Some(Msg::OutputGone(output)),
                    _ => None,
                }
            }),
        ];

        for timer in self.timers() {
            match timer {
                Timer::Watchdog => {
                    if let Some(period) = service::watchdog_period() {
                        subs.push(iced::time::every(period).map(|_| Msg::Beat));
                    }
                }
                // The switcher never asks for these.
                Timer::Animation | Timer::PreviewRefresh | Timer::ToastExpiry | Timer::Clock => {}
            }
        }

        if self.surface.is_some() {
            subs.push(event::listen_with(|evt, _, window| match evt {
                iced::Event::Keyboard(keyboard::Event::KeyPressed {
                    key, modifiers, ..
                }) => key_action(&key, modifiers)
                    .map(|act| Msg::KeyAction(window, act, modifiers.alt() || modifiers.logo())),
                iced::Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) => {
                    Some(Msg::ModifiersChanged {
                        window,
                        alt: modifiers.alt(),
                        logo: modifiers.logo(),
                    })
                }
                _ => None,
            }));
        }

        Subscription::batch(subs)
    }

    fn view(&self) -> Element<'_, Msg> {
        widget::text("").into()
    }

    fn view_window(&self, id: window::Id) -> Element<'_, Msg> {
        if self.surface != Some(id) {
            return widget::text("").into();
        }
        view::view(self)
    }

    fn on_close_requested(&self, id: window::Id) -> Option<Msg> {
        (self.surface == Some(id)).then_some(Msg::Cancel)
    }
}

impl Part for SwitcherApp {
    fn owns(&self, id: window::Id) -> bool {
        crate::shell::part::owns_any(&[self.surface], id)
    }

    fn adopt_core(&mut self, core: &app::Core) {
        self.core = tuned(core.clone());
    }

    fn windows_changed(&mut self, snapshot: &Arc<Snapshot>) -> app::Task<Msg> {
        self.update_windows(&snapshot.windows);
        Task::none()
    }

    fn thumb_changed(&mut self, window: &str) -> app::Task<Msg> {
        if self.switcher.is_some() {
            let picture = shell_state::get()
                .thumbs
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(window)
                .cloned();
            match picture {
                Some(picture) => {
                    self.thumbs.insert(window.to_owned(), picture);
                }
                None => {
                    self.thumbs.remove(window);
                }
            }
        }
        Task::none()
    }
}

/// Sends a command to the shell's window service; `false` from it means it is between restarts.
fn send_to_windows(cmd: Cmd) {
    if !shell_state::get().win_cmds.send(cmd) {
        tracing::warn!("switcher: the window service is not running, command dropped");
    }
}

/// What the picture store holds of `ids`.
fn stored_thumbs(
    store: &std::sync::RwLock<ThumbStore>,
    ids: &[String],
) -> HashMap<String, Picture> {
    let store = store.read().unwrap_or_else(|e| e.into_inner());
    ids.iter()
        .filter_map(|id| store.get(id).map(|picture| (id.clone(), picture.clone())))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::RwLock;

    use super::*;

    #[test]
    fn with_nothing_shown_the_switcher_asks_for_no_timer() {
        assert!(SwitcherApp::idle_for_test().timers().is_empty());
    }

    #[test]
    fn stored_thumbs_has_only_the_pictures_the_store_holds_of_those_windows() {
        let store = RwLock::new(ThumbStore::new());
        {
            let mut store = store.write().unwrap();
            assert!(store.put("a", 1, 1, vec![1, 2, 3, 4]));
            assert!(store.put("other", 1, 1, vec![5, 6, 7, 8]));
        }
        let ids = vec!["a".to_owned(), "b".to_owned()];
        let found = stored_thumbs(&store, &ids);
        assert_eq!(found.len(), 1);
        assert!(found.contains_key("a"));
    }
}
