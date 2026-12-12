// SPDX-License-Identifier: GPL-3.0-only

//! The taskbar's window previews and right-click context menus, as a part of
//! the shell: layer-shell surfaces straight on cosmic-comp, whose life the
//! shell's `Surfaces` machine decides and this host only carries out.

use std::collections::HashMap;
use std::sync::{Arc, MutexGuard};
use std::time::{Duration, Instant};

use cosmic::{
    Element, Task, app,
    cctk::sctk::reexports::client::protocol::wl_output::WlOutput,
    iced::{
        self, Length, Subscription, event,
        keyboard::{self, Key, key::Named},
        mouse,
        platform_specific::shell::commands::layer_surface::{
            KeyboardInteractivity, destroy_layer_surface, set_input_zone, set_margin,
        },
        widget::space::horizontal as horizontal_space,
        window,
    },
    widget::text,
};

use crate::shared::anim::Spring;
use crate::shell::capture::{REFRESH, Scheduler};
use crate::shell::part::{Part, Timer};
use crate::shell::pinned;
use crate::shell::proto::{Hover, MenuRequest};
use crate::shell::state;
use crate::shell::surfaces::{Effect, Input, Request, Surfaces};
use crate::shell::windows::{self, Snapshot};

use super::cmd::{Carried, PopupCmd};
use super::proto::{AnchorEdge, MENU_WIDTH, MenuAction, estimate_preview_major};
use super::view::preview_input_zone;

pub const APP_ID: &str = "io.github.Aenes0.CosmicTaskbar.Popups";

const ANIM_FRAME: Duration = Duration::from_millis(8);

#[derive(Debug, Clone)]
pub enum HostMsg {
    /// A command from the applet on connection `conn`, sent from `output`.
    Cmd {
        conn: u32,
        seq: u64,
        output: String,
        cmd: PopupCmd,
    },
    ConnGone(u32),
    /// A `surfaces::Effect::Wake` came due.
    Wake,
    Output(String, WlOutput, f32, f32),
    OutputGone(WlOutput),
    PreviewHovered(bool),
    /// The pointer left the surface of this window. A pointer that leaves a surface makes
    /// `mouse_area` lose its cursor position, so its `on_exit` never fires: this is the preview's
    /// only way to learn the pointer went away.
    PointerLeft(window::Id),
    CardHovered(Option<String>),
    RefreshPreview,
    AnimTick,
    ActivateWindow(String),
    CloseWindow(String),
    CloseAllWindows(Vec<String>),
    Exec {
        exec: String,
        app_id: String,
        terminal: bool,
    },
    TogglePin {
        original_app_id: String,
        currently_pinned: bool,
    },
    Opened(window::Id),
    Focused(window::Id),
    Unfocused(window::Id),
    /// Escape, on this window.
    Close(window::Id),
}

pub(super) struct Output {
    pub(super) name: String,
    pub(super) output: WlOutput,
    pub(super) width: f32,
    pub(super) height: f32,
}

#[derive(Debug, Clone)]
pub(super) struct PreviewData {
    pub(super) app_id: String,
    pub(super) icon_name: String,
    pub(super) window_ids: Vec<String>,
}

#[derive(Debug, Clone)]
pub(super) struct MenuData {
    pub(super) app_id: String,
    pub(super) original_app_id: String,
    pub(super) app_name: String,
    pub(super) icon_name: String,
    pub(super) exec: Option<String>,
    pub(super) terminal: bool,
    pub(super) is_pinned: bool,
    pub(super) actions: Vec<MenuAction>,
    pub(super) window_ids: Vec<String>,
}

#[derive(Debug, Clone)]
enum ActiveKind {
    Preview(PreviewData),
    Menu(MenuData),
}

/// The layer surface that exists, as the machine asked for it.
struct ActivePopup {
    id: window::Id,
    anchor: AnchorEdge,
    /// A preview is made hidden ("prewarmed") and shown on `Effect::Reveal`.
    revealed: bool,
    kind: ActiveKind,
}

pub struct TaskbarPopups {
    core: app::Core,
    pub(super) outputs: Vec<Output>,
    surfaces: Surfaces,
    active: Option<ActivePopup>,
    /// The shell's last window list, for the titles on the cards.
    snapshot: Arc<Snapshot>,
    pub(super) hovered_card: Option<String>,
    pub(super) fade: Spring,
    fade_last: Option<Instant>,
    pub(super) lifts: HashMap<String, Spring>,
}

/// The shell's capture scheduler, even if a holder panicked (its state is plain sets and numbers).
fn scheduler() -> MutexGuard<'static, Scheduler<String>> {
    state::get()
        .capture
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// The popups' look: what the standalone host set on its own core, now on the shell's.
pub fn apply_look(core: &mut app::Core) {
    core.set_app_type(cosmic::core::AppType::Applet);
    core.set_auto_blur(cosmic::core::Auto::Popup.into());
}

impl TaskbarPopups {
    fn new(mut core: app::Core) -> Self {
        apply_look(&mut core);
        Self {
            core,
            outputs: Vec::new(),
            surfaces: Surfaces::default(),
            active: None,
            snapshot: Arc::new(Snapshot::default()),
            hovered_card: None,
            fade: Spring::new(1.0),
            fade_last: None,
            lifts: HashMap::new(),
        }
    }

    /// The popups as a part of the shell, with the shell's core.
    pub fn hosted(core: app::Core) -> Self {
        Self::new(core)
    }

    pub(super) fn output_info(&self, name: &str) -> Option<&Output> {
        self.outputs.iter().find(|o| o.name == name)
    }

    fn is_current(&self, id: window::Id) -> bool {
        self.active.as_ref().is_some_and(|a| a.id == id)
    }

    /// `id` is the surface of the preview that exists (shown or prewarmed).
    fn is_preview(&self, id: window::Id) -> bool {
        matches!(
            &self.active,
            Some(ActivePopup {
                id: active,
                kind: ActiveKind::Preview(_),
                ..
            }) if *active == id
        )
    }

    fn is_preview_revealed(&self) -> bool {
        matches!(
            &self.active,
            Some(ActivePopup {
                revealed: true,
                kind: ActiveKind::Preview(_),
                ..
            })
        )
    }

    /// Feeds the machine and carries out what it answers.
    pub(super) fn step(
        &mut self,
        input: Input,
        carried: Option<Carried<'_>>,
    ) -> app::Task<HostMsg> {
        let effects = self.surfaces.step(input);
        Task::batch(
            effects
                .into_iter()
                .map(|effect| self.carry_out(effect, carried)),
        )
    }

    /// Closes what is shown right now. The machine's `OutputGone` is its one way to close the
    /// surface on an output at once, whatever it is and wherever the pointer is.
    fn close_now(&mut self) -> app::Task<HostMsg> {
        match self.surfaces.shown().map(|req| req.output.clone()) {
            Some(output) => self.step(Input::OutputGone(output), None),
            None => Task::none(),
        }
    }

    fn carry_out(&mut self, effect: Effect, carried: Option<Carried<'_>>) -> app::Task<HostMsg> {
        match (effect, carried) {
            (Effect::Prewarm(req), Some(Carried::Preview(h))) => {
                self.create_preview(&req, h, false)
            }
            (Effect::Open(req), Some(Carried::Preview(h))) => self.create_preview(&req, h, true),
            (Effect::Open(req), Some(Carried::Menu(m))) => self.create_menu(&req, m),
            (Effect::Retarget(req), Some(Carried::Preview(h))) => self.retarget(&req, h),
            (Effect::Prewarm(req) | Effect::Open(req) | Effect::Retarget(req), _) => {
                tracing::warn!("no payload for the {:?} the machine asked for", req.kind);
                Task::none()
            }
            (Effect::Reveal, _) => self.reveal(),
            (Effect::Close, _) => self.close_surface(),
            (Effect::DismissOthers, _) => Task::future(async {
                crate::shared::overlay::dismiss_others(crate::shared::overlay::Overlay::Taskbar)
                    .await;
                cosmic::Action::None
            }),
            (Effect::Wake(at), _) => Task::perform(
                tokio::time::sleep_until(tokio::time::Instant::from_std(at)),
                |()| cosmic::Action::App(HostMsg::Wake),
            ),
            (Effect::Log(what), _) => {
                tracing::warn!("popups: {what}");
                Task::none()
            }
        }
    }

    fn close_surface(&mut self) -> app::Task<HostMsg> {
        self.hovered_card = None;
        self.lifts.clear();
        match self.active.take() {
            Some(active) => {
                // Outside the shell (a test) there is no capture scheduler to tell.
                if let Some(shared) = state::try_get() {
                    shared
                        .capture
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .hide();
                }
                destroy_layer_surface(active.id)
            }
            None => Task::none(),
        }
    }

    fn create_preview(&mut self, req: &Request, h: &Hover, reveal: bool) -> app::Task<HostMsg> {
        let close = self.close_surface();
        let id = window::Id::unique();
        let est = estimate_preview_major(h.window_ids.len(), h.anchor.is_horizontal());
        let surface = self.build_layer_surface(
            id,
            &req.output,
            h.anchor,
            h.icon_center,
            est,
            KeyboardInteractivity::None,
            preview_input_zone(reveal),
        );
        self.active = Some(ActivePopup {
            id,
            anchor: h.anchor,
            revealed: false,
            kind: ActiveKind::Preview(PreviewData {
                app_id: h.app_id.clone(),
                icon_name: h.icon_name.clone(),
                window_ids: h.window_ids.clone(),
            }),
        });
        if reveal {
            // Made with the normal input zone already: nothing to give back.
            self.reveal_state();
        }
        Task::batch([close, surface])
    }

    fn create_menu(&mut self, req: &Request, m: &MenuRequest) -> app::Task<HostMsg> {
        let close = self.close_surface();
        let id = window::Id::unique();
        let surface = self.build_layer_surface(
            id,
            &req.output,
            m.anchor,
            m.icon_center,
            MENU_WIDTH,
            KeyboardInteractivity::OnDemand,
            None,
        );
        self.active = Some(ActivePopup {
            id,
            anchor: m.anchor,
            revealed: true,
            kind: ActiveKind::Menu(MenuData {
                app_id: m.app_id.clone(),
                original_app_id: m.original_app_id.clone(),
                app_name: m.app_name.clone(),
                icon_name: m.icon_name.clone(),
                exec: m.exec.clone(),
                terminal: m.terminal,
                is_pinned: m.is_pinned,
                actions: m.actions.clone(),
                window_ids: m.window_ids.clone(),
            }),
        });
        Task::batch([close, surface])
    }

    /// Gliding to another app's icon: the surface stays and moves (zero flicker, no new
    /// swapchain), unless the bar sits on another edge.
    fn retarget(&mut self, req: &Request, h: &Hover) -> app::Task<HostMsg> {
        let Some(active) = &self.active else {
            return self.create_preview(req, h, false);
        };
        if active.anchor != h.anchor || !matches!(active.kind, ActiveKind::Preview(_)) {
            let revealed = active.revealed;
            return self.create_preview(req, h, revealed);
        }
        let id = active.id;
        let est = estimate_preview_major(h.window_ids.len(), h.anchor.is_horizontal());
        let (_, _, margin) = self.compute_placement(&req.output, h.anchor, h.icon_center, est);
        if let Some(ActivePopup {
            kind: ActiveKind::Preview(data),
            ..
        }) = &mut self.active
        {
            *data = PreviewData {
                app_id: h.app_id.clone(),
                icon_name: h.icon_name.clone(),
                window_ids: h.window_ids.clone(),
            };
        }
        self.hovered_card = None;
        self.lifts.clear();
        self.capture_shown();
        set_margin(id, margin.top, margin.right, margin.bottom, margin.left)
    }

    /// The prewarmed preview shows: its input zone is given back, its fade starts and its
    /// windows are captured.
    fn reveal(&mut self) -> app::Task<HostMsg> {
        let was_hidden = self.active.as_ref().filter(|a| !a.revealed).map(|a| a.id);
        self.reveal_state();
        match was_hidden {
            Some(id) => set_input_zone(id, preview_input_zone(true)),
            None => Task::none(),
        }
    }

    /// The preview is marked as shown: its fade starts and its windows are captured.
    fn reveal_state(&mut self) {
        if let Some(active) = &mut self.active {
            active.revealed = true;
        }
        self.fade = Spring::new(if crate::shared::anim::motion_scale() > 0.0 {
            0.0
        } else {
            1.0
        });
        self.fade_last = None;
        self.capture_shown();
    }

    /// The same app asked again with another list of windows: the preview follows.
    pub(super) fn refresh_preview(&mut self, h: &Hover) {
        let Some(ActivePopup {
            kind: ActiveKind::Preview(data),
            ..
        }) = &mut self.active
        else {
            return;
        };
        if data.app_id != h.app_id || data.window_ids == h.window_ids {
            return;
        }
        data.icon_name = h.icon_name.clone();
        data.window_ids = h.window_ids.clone();
        self.capture_shown();
    }

    /// Captures what the revealed preview shows, once each (the scheduler dedupes).
    fn capture_shown(&self) {
        let Some(ActivePopup {
            revealed: true,
            kind: ActiveKind::Preview(data),
            ..
        }) = &self.active
        else {
            return;
        };
        let (due, generation) = {
            let mut scheduler = scheduler();
            (
                scheduler.show(&data.window_ids, Instant::now()),
                scheduler.generation(),
            )
        };
        self.send_captures(due, generation);
    }

    /// The refresh: the shown windows whose last capture is old.
    fn capture_due(&self) {
        let (due, generation) = {
            let mut scheduler = scheduler();
            (scheduler.tick(Instant::now()), scheduler.generation())
        };
        self.send_captures(due, generation);
    }

    /// Asks the shell's window service for these pictures.
    fn send_captures(&self, ids: Vec<String>, generation: u64) {
        if ids.is_empty() {
            return;
        }
        if state::get()
            .win_cmds
            .send(windows::Cmd::Capture(ids.clone()))
        {
            return;
        }
        tracing::warn!(
            "the window service is not up: no pictures for {} windows",
            ids.len()
        );
        // Nobody will answer these: they must not stay "in flight".
        let mut scheduler = scheduler();
        for id in &ids {
            scheduler.done(id, generation);
        }
    }

    fn on_output(&mut self, name: String, output: WlOutput, width: f32, height: f32) {
        match self.outputs.iter_mut().find(|o| o.output == output) {
            Some(known) => {
                known.name = name;
                if width > 0.0 {
                    known.width = width;
                }
                if height > 0.0 {
                    known.height = height;
                }
            }
            None => self.outputs.push(Output {
                name,
                output,
                width,
                height,
            }),
        }
    }

    /// A command to the shell's window service; a service that is down is a warning, not silence.
    fn send_window_cmd(&self, cmd: windows::Cmd) {
        if !state::get().win_cmds.send(cmd) {
            tracing::warn!("the window service is not up: a window command was dropped");
        }
    }

    /// The title the shell's list gives `id` (none once the window is gone).
    pub(super) fn title_of(&self, id: &str) -> String {
        self.snapshot
            .windows
            .iter()
            .find(|w| w.id == id)
            .map(|w| w.title.clone())
            .unwrap_or_default()
    }

    /// The periodic wake-ups the popups need right now: the preview's picture refresh while it is
    /// shown and the spring frames while it moves. With nothing shown, none.
    pub fn timers(&self) -> Vec<Timer> {
        let mut timers = Vec::new();
        if self.is_preview_revealed() {
            timers.push(Timer::PreviewRefresh);
        }
        if self.preview_animating() {
            timers.push(Timer::Animation);
        }
        timers
    }

    /// A popup host with nothing shown, built without I/O (no shell state, no config, no Wayland).
    #[cfg(test)]
    pub(crate) fn idle_for_test() -> Self {
        Self::new(app::Core::default())
    }

    fn preview_animating(&self) -> bool {
        if !self.is_preview_revealed() {
            return false;
        }
        !self.fade.settled_loose(1.0)
            || self.lifts.iter().any(|(id, s)| {
                let target = if self.hovered_card.as_deref() == Some(id.as_str()) {
                    1.0
                } else {
                    0.0
                };
                !s.settled_loose(target)
            })
    }
}

impl Part for TaskbarPopups {
    fn owns(&self, id: window::Id) -> bool {
        self.is_current(id)
    }

    /// The titles follow the shell's list; the windows of the previewed app that are gone leave
    /// the preview, and with the last one the preview closes.
    fn windows_changed(&mut self, snapshot: &Arc<Snapshot>) -> app::Task<HostMsg> {
        self.snapshot = snapshot.clone();
        if let Some(ActivePopup {
            kind: ActiveKind::Preview(data),
            ..
        }) = &mut self.active
        {
            data.window_ids
                .retain(|id| snapshot.windows.iter().any(|w| w.id == *id));
            if data.window_ids.is_empty() {
                return self.close_now();
            }
        }
        Task::none()
    }

    /// A picture came in: the card reads it from the shell's store when it draws, and iced
    /// draws again after this message.
    fn thumb_changed(&mut self, _window: &str) -> app::Task<HostMsg> {
        Task::none()
    }

    fn adopt_core(&mut self, core: &app::Core) {
        self.core = core.clone();
        apply_look(&mut self.core);
    }
}

impl cosmic::Application for TaskbarPopups {
    type Message = HostMsg;
    type Executor = cosmic::SingleThreadExecutor;
    type Flags = ();
    const APP_ID: &'static str = APP_ID;

    fn init(core: app::Core, _flags: ()) -> (Self, app::Task<HostMsg>) {
        (Self::new(core), Task::none())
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

    fn update(&mut self, message: HostMsg) -> app::Task<HostMsg> {
        match message {
            HostMsg::Cmd {
                conn,
                seq,
                output,
                cmd,
            } => return self.on_cmd(conn, seq, &output, cmd),
            HostMsg::ConnGone(conn) => return self.step(Input::ConnGone(conn), None),
            HostMsg::Wake => return self.step(Input::Tick(Instant::now()), None),
            HostMsg::Output(name, output, width, height) => {
                self.on_output(name, output, width, height)
            }
            HostMsg::OutputGone(output) => {
                let name = self
                    .outputs
                    .iter()
                    .find(|o| o.output == output)
                    .map(|o| o.name.clone());
                self.outputs.retain(|o| o.output != output);
                if let Some(name) = name {
                    return self.step(Input::OutputGone(name), None);
                }
            }
            HostMsg::PreviewHovered(hovered) => {
                tracing::debug!(
                    "popups: pointer {} the preview (on_enter/on_exit)",
                    if hovered { "entered" } else { "left" }
                );
                if !hovered {
                    self.hovered_card = None;
                }
                return self.step(Input::Inside(hovered, Instant::now()), None);
            }
            // The surface's CursorLeft: `on_exit` of the preview never comes after it. The same
            // event reaches every part, so only the preview's own surface counts.
            HostMsg::PointerLeft(id) if self.is_preview(id) => {
                tracing::debug!("popups: pointer left the preview surface");
                self.hovered_card = None;
                return self.step(Input::Inside(false, Instant::now()), None);
            }
            HostMsg::CardHovered(id) => {
                self.hovered_card = id.clone();
                if let Some(id) = id {
                    self.lifts.entry(id).or_insert_with(|| Spring::new(0.0));
                }
            }
            HostMsg::RefreshPreview => self.capture_due(),
            HostMsg::AnimTick => {
                let now = Instant::now();
                let dt = self.fade_last.map_or(0.0, |t| (now - t).as_secs_f32());
                self.fade_last = Some(now);
                self.fade.step(1.0, dt, 720.0, 54.0);
                if self.fade.settled_loose(1.0) {
                    self.fade = Spring::new(1.0);
                }
                for (id, spring) in &mut self.lifts {
                    let target = if self.hovered_card.as_deref() == Some(id.as_str()) {
                        1.0
                    } else {
                        0.0
                    };
                    spring.step(target, dt, 680.0, 52.0);
                    if spring.settled_loose(target) {
                        *spring = Spring::new(target);
                    }
                }
            }
            HostMsg::ActivateWindow(id) => {
                self.send_window_cmd(windows::Cmd::Toggle(id));
                return self.close_now();
            }
            HostMsg::CloseWindow(id) => self.send_window_cmd(windows::Cmd::Close(id)),
            HostMsg::CloseAllWindows(ids) => {
                self.send_window_cmd(windows::Cmd::CloseMany(ids));
                return self.close_now();
            }
            HostMsg::Exec {
                exec,
                app_id,
                terminal,
            } => {
                let launch = Task::future(async move {
                    crate::shared::spawn::desktop_exec(exec, Vec::new(), Some(app_id), terminal)
                        .await;
                    cosmic::Action::None
                });
                return Task::batch([launch, self.close_now()]);
            }
            HostMsg::TogglePin {
                original_app_id,
                currently_pinned,
            } => {
                let edit = if currently_pinned {
                    pinned::Edit::UnpinBar(original_app_id)
                } else {
                    pinned::Edit::PinBar(original_app_id)
                };
                if state::get().pin_edits.send(edit).is_err() {
                    tracing::warn!("the pinned service is gone: the pin was not changed");
                }
                return self.close_now();
            }
            // Events of every window reach every part: only this part's own surface counts.
            HostMsg::Opened(id) if self.is_current(id) => {
                return self.step(Input::Mapped(Instant::now()), None);
            }
            HostMsg::Focused(id) if self.is_current(id) => {
                return self.step(Input::Focused(Instant::now()), None);
            }
            HostMsg::Unfocused(id) if self.is_current(id) => {
                return self.step(Input::Unfocused(Instant::now()), None);
            }
            HostMsg::Close(id) if self.is_current(id) => return self.close_now(),
            HostMsg::PointerLeft(_)
            | HostMsg::Opened(_)
            | HostMsg::Focused(_)
            | HostMsg::Unfocused(_)
            | HostMsg::Close(_) => {}
        }
        Task::none()
    }

    fn subscription(&self) -> Subscription<HostMsg> {
        let mut subs = vec![event::listen_with(|event, _, _| {
            use iced::event::wayland::{Event as Wayland, OutputEvent};
            match event {
                iced::Event::PlatformSpecific(iced::event::PlatformSpecific::Wayland(
                    Wayland::Output(
                        OutputEvent::Created(Some(info)) | OutputEvent::InfoUpdate(info),
                        output,
                    ),
                )) => {
                    let (w, h) = info
                        .logical_size
                        .map_or((1920.0, 1080.0), |(w, h)| (w as f32, h as f32));
                    info.name.map(|name| HostMsg::Output(name, output, w, h))
                }
                iced::Event::PlatformSpecific(iced::event::PlatformSpecific::Wayland(
                    Wayland::Output(OutputEvent::Removed, output),
                )) => Some(HostMsg::OutputGone(output)),
                _ => None,
            }
        })];

        if self.active.is_some() {
            subs.push(event::listen_with(|event, _, window| {
                use iced::event::wayland::{Event as Wayland, LayerEvent};
                match event {
                    iced::Event::Keyboard(keyboard::Event::KeyPressed {
                        key: Key::Named(Named::Escape),
                        ..
                    }) => Some(HostMsg::Close(window)),
                    // The pointer left a surface: `mouse_area` loses its cursor then and never
                    // fires `on_exit`, so the preview learns it from here.
                    iced::Event::Mouse(mouse::Event::CursorLeft) => {
                        Some(HostMsg::PointerLeft(window))
                    }
                    // A layer surface's first configure: it exists.
                    iced::Event::Window(window::Event::Opened { .. }) => {
                        Some(HostMsg::Opened(window))
                    }
                    iced::Event::PlatformSpecific(iced::event::PlatformSpecific::Wayland(
                        Wayland::Layer(LayerEvent::Focused, ..),
                    )) => Some(HostMsg::Focused(window)),
                    iced::Event::PlatformSpecific(iced::event::PlatformSpecific::Wayland(
                        Wayland::Layer(LayerEvent::Unfocused, ..),
                    )) => Some(HostMsg::Unfocused(window)),
                    _ => None,
                }
            }));
        }

        // Time subscriptions come from `timers()` and from nothing else.
        for timer in self.timers() {
            match timer {
                Timer::PreviewRefresh => {
                    subs.push(iced::time::every(REFRESH).map(|_| HostMsg::RefreshPreview));
                }
                Timer::Animation => {
                    subs.push(iced::time::every(ANIM_FRAME).map(|_| HostMsg::AnimTick));
                }
                // Not the popups' beats.
                Timer::ToastExpiry | Timer::Clock | Timer::Watchdog => {}
            }
        }

        Subscription::batch(subs)
    }

    fn view(&self) -> Element<'_, HostMsg> {
        text::body("").into()
    }

    fn view_window(&self, id: window::Id) -> Element<'_, HostMsg> {
        let Some(active) = self.active.as_ref().filter(|a| a.id == id) else {
            return text::body("").into();
        };
        let content: Element<'_, HostMsg> = match &active.kind {
            // Prewarmed, not shown yet: nothing to see, nothing to hit.
            ActiveKind::Preview(_) if !active.revealed => horizontal_space()
                .width(Length::Fixed(1.0))
                .height(Length::Fixed(1.0))
                .into(),
            ActiveKind::Preview(data) => self.view_preview(data, active.anchor.is_horizontal()),
            ActiveKind::Menu(data) => self.view_menu(data),
        };
        cosmic::widget::autosize::autosize(
            content,
            cosmic::widget::Id::new("taskbar-popups-autosize"),
        )
        .into()
    }
}

#[cfg(test)]
mod timers {
    use super::*;

    fn preview_popup(revealed: bool) -> ActivePopup {
        ActivePopup {
            id: window::Id::unique(),
            anchor: AnchorEdge::Bottom,
            revealed,
            kind: ActiveKind::Preview(PreviewData {
                app_id: "app".into(),
                icon_name: "app".into(),
                window_ids: vec!["w1".into()],
            }),
        }
    }

    #[test]
    fn with_nothing_shown_the_popups_ask_for_no_timer() {
        assert!(TaskbarPopups::idle_for_test().timers().is_empty());
    }

    #[test]
    fn a_prewarmed_preview_asks_for_no_timer() {
        let mut popups = TaskbarPopups::idle_for_test();
        popups.active = Some(preview_popup(false));
        assert!(popups.timers().is_empty());
    }

    #[test]
    fn a_shown_preview_refreshes_its_pictures_and_animates_only_while_it_moves() {
        let mut popups = TaskbarPopups::idle_for_test();
        popups.active = Some(preview_popup(true));
        // Settled: the picture refresh is the only beat.
        assert_eq!(popups.timers(), vec![Timer::PreviewRefresh]);
        // The fade has not finished: the frames join in.
        popups.fade = Spring::new(0.0);
        assert_eq!(
            popups.timers(),
            vec![Timer::PreviewRefresh, Timer::Animation]
        );
    }
}

#[cfg(test)]
mod pointer_leaves {
    use super::*;
    use crate::shell::surfaces::{Kind, Token};
    use cosmic::Application as _;

    const CONN: u32 = 1;
    const OUTPUT: &str = "DP-1";

    /// The machine's `Wake` is a tokio sleep, which needs a runtime to be made (not to run).
    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("a current-thread runtime")
    }

    /// A preview the machine asked for (seq 1) and the compositor mapped, with its surface `id`.
    fn shown_preview(popups: &mut TaskbarPopups, now: Instant) -> window::Id {
        let req = Request {
            kind: Kind::Preview,
            token: Token { conn: CONN, seq: 1 },
            output: OUTPUT.into(),
            key: "app-a".into(),
        };
        // No payload: the machine's `Open` is only logged, the surface is set by hand below.
        let _ = popups.step(Input::Show(req, now), None);
        let _ = popups.step(Input::Mapped(now), None);
        let id = window::Id::unique();
        popups.active = Some(ActivePopup {
            id,
            anchor: AnchorEdge::Bottom,
            revealed: true,
            kind: ActiveKind::Preview(PreviewData {
                app_id: "app-a".into(),
                icon_name: "app-a".into(),
                window_ids: vec!["w1".into()],
            }),
        });
        assert!(popups.surfaces.shown().is_some());
        id
    }

    /// The applet's pointer left the icon (seq 2) while the pointer is on the preview.
    fn pointer_on_preview_then_applet_hides(popups: &mut TaskbarPopups) {
        let _ = popups.update(HostMsg::PreviewHovered(true));
        let _ = popups.update(HostMsg::Cmd {
            conn: CONN,
            seq: 2,
            output: OUTPUT.into(),
            cmd: PopupCmd::Hover(None),
        });
        // The applet's Hide is ignored while the pointer is inside.
        assert!(popups.surfaces.shown().is_some());
    }

    #[test]
    fn a_pointer_that_leaves_the_preview_surface_closes_it_without_an_on_exit() {
        let runtime = runtime();
        let _entered = runtime.enter();
        let now = Instant::now();
        let mut popups = TaskbarPopups::idle_for_test();
        let id = shown_preview(&mut popups, now);
        pointer_on_preview_then_applet_hides(&mut popups);
        // `on_exit` never comes; the surface's CursorLeft is all there is.
        let _ = popups.update(HostMsg::PointerLeft(id));
        let _ = popups.step(Input::Tick(now + Duration::from_secs(2)), None);
        assert!(popups.surfaces.shown().is_none());
        assert!(popups.active.is_none());
    }

    #[test]
    fn the_pointer_leaving_another_window_closes_nothing() {
        let runtime = runtime();
        let _entered = runtime.enter();
        let now = Instant::now();
        let mut popups = TaskbarPopups::idle_for_test();
        let _ = shown_preview(&mut popups, now);
        pointer_on_preview_then_applet_hides(&mut popups);
        let _ = popups.update(HostMsg::PointerLeft(window::Id::unique()));
        let _ = popups.step(Input::Tick(now + Duration::from_secs(2)), None);
        assert!(popups.surfaces.shown().is_some());
        assert!(popups.active.is_some());
    }
}
