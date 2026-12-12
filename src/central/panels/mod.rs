// SPDX-License-Identifier: GPL-3.0-only

//! The Central's and the monitor's panels, for every screen, in a process of
//! their own (`--panels`), not in the bar's applets: one stuck there leaves
//! the bar and the compositor be. It stays running, hidden between uses, and
//! its applets on the bar ask it over D-Bus to show or hide a panel.
//!
//! A panel shows on a layer surface its own size, by the bar at its end (the
//! Central) or its start (the monitor). Escape closes it, and so does the
//! keyboard going elsewhere (a click on a window, on the bar). The start
//! menu's way, a transparent surface over the whole screen, was measured
//! here and cost far more (drawn on the CPU), so it's only an option. While
//! hidden, nothing is read, watched or drawn.

pub mod place;
pub mod service;
mod watchdog;

use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

use cosmic::{
    Element, Task, app,
    applet::cosmic_panel_config::PanelAnchor,
    cctk::sctk::reexports::client::protocol::wl_output::WlOutput,
    cosmic_config::{Config, ConfigGet},
    iced::{
        self, Length, Limits, Subscription, event,
        keyboard::{self, Key, key::Named},
        platform_specific::{
            runtime::wayland::layer_surface::{IcedMargin, IcedOutput, SctkLayerSurfaceSettings},
            shell::commands::layer_surface::{
                Anchor, KeyboardInteractivity, Layer, destroy_layer_surface, get_layer_surface,
            },
        },
        window,
    },
    widget,
};

use crate::central::{
    app as central,
    app::App,
    background,
    monitor,
    monitor::Monitor,
    notifications::{
        self,
        config::{NotifConfig, NotifPosition},
        toast::{self, Toast},
    },
    services::DO_NOT_DISTURB,
};
use crate::shell::{
    feed::central::{self as feed, CornerState},
    part::{Part, Timer, lift as lift_part, owns_any},
    proto::{PanelAction, PanelWhich, Topic, TrayAction},
    surfaces::{self, Effect, Input, Kind, Surfaces, Token},
};
use place::{Request, Step, Which};

pub const APP_ID: &str = "io.github.Aenes0.CosmicCentral.Panels";

/// The Central's app, for what the shell's feed tests build it for.
#[cfg(test)]
pub(crate) use crate::central::app::App as CentralApp;

/// A close this recent was the click on the bar asking for it again: the
/// bar took the keyboard first.
const JUST_CLOSED: Duration = Duration::from_millis(300);
/// Losing the keyboard this soon after showing is the opening, not someone
/// leaving it.
const SETTLING: Duration = crate::shared::tokens::FOCUS_SETTLING;
/// After starting, when to find which monitors have DDC, if none is known.
const DETECT_AFTER: Duration = Duration::from_secs(45);
/// Tried again this much later while a panel shows or just opened.
const DETECT_AGAIN: Duration = Duration::from_secs(30);

#[derive(Clone, Debug)]
pub enum Message {
    Central(central::Message),
    Monitor(monitor::Message),
    Request(Request),
    Close,
    /// Escape was pressed with the keyboard on this surface.
    Escape(window::Id),
    /// A deadline of the surfaces' state machine (hosted by the shell only).
    SurfaceTick,
    /// The panel's surface got the keyboard (logged only).
    Focused(window::Id),
    Unfocused(window::Id),
    Output(String, WlOutput, Option<i32>),
    OutputGone(WlOutput),
    /// A surface was configured: the panel's, for timing its opening.
    Shown(window::Id),
    /// Another host serves the bus.
    Quit,
    /// On the bus: up, for systemd.
    Ready,
    /// The UI's loop still turns: for systemd's watchdog.
    Beat,
    /// Time to find which monitors have DDC, if none is known.
    DetectDdc,
    /// A click on a panel, kept from the backdrop under it.
    Nothing,
    /// The tray's icon files are written: what waited for them can be published.
    TrayFiles(Vec<std::path::PathBuf>),
    /// Notification history changed on D-Bus: check for new floating toasts.
    NotificationsChanged,
    /// What the toasts need, read off the UI for the reading numbered so (the newest wins): the
    /// notifications' settings, whether do not disturb is saved on, and the history with its images found.
    NotificationsLoaded(u64, NotifConfig, bool, Vec<notifications::Notification>),
    /// Periodic expiry check while floating toasts are visible.
    ToastTick,
    /// Dismiss a floating toast card.
    ToastDismiss(u32),
    /// Invoke a notification action button from a floating toast card.
    ToastInvoke(u32, String),
    /// Pointer entered or left the floating toast stack (pauses auto-dismiss).
    ToastHover(bool),
    /// Copy an extracted 2FA/OTP code to the clipboard and dismiss the toast.
    ToastCopyOtp(u32, String),
    /// Centered transient OSD pill (e.g. `logi-osd` keyboard/device status).
    Osd(toast::OsdPill),
}

/// The panel showing: which, on which screen, its surface and since when.
struct Shown {
    which: Which,
    output: String,
    id: window::Id,
    at: Instant,
}

/// A screen: its name, the protocol's object, and its height.
struct Output {
    name: String,
    output: WlOutput,
    height: Option<i32>,
}

pub struct Panels {
    core: app::Core,
    central: App,
    monitor: Monitor,
    outputs: Vec<Output>,
    shown: Option<Shown>,
    /// Asked before the screens were known.
    pending: Option<Request>,
    /// The panel that closed last, where, its page (for the Central), and when.
    closed: Option<(Which, String, Option<String>, Instant)>,
    /// When a panel last opened.
    opened_at: Option<Instant>,
    /// The bar's edge, read once: moving the bar restarts its applets, not this.
    bar: PanelAnchor,
    /// The surface over the whole screen, a click outside closing it, as
    /// the start menu's; or, the default, the panel's size only: drawn on
    /// the CPU, the whole screen cost 5–10× the time to show and several
    /// times the CPU, here and in the compositor (the cursor stuttered).
    /// COSMIC_PANELS_SURFACE=screen brings it back, for comparing.
    whole_screen: bool,
    /// What the corners were last told, and its revision (it starts over with the shell).
    corner_last: Option<CornerState>,
    corner_rev: u64,
    /// The tray's icon files written, and those being written now.
    tray_written: HashSet<std::path::PathBuf>,
    tray_writing: HashSet<std::path::PathBuf>,
    /// Active floating notification toasts (newest first).
    toasts: Vec<Toast>,
    /// True while the pointer is hovering over the toast stack (pauses expiry).
    toast_hovered: bool,
    /// Timestamp of the last `ToastTick` for accurate hover-pause accumulation.
    last_toast_tick: Option<Instant>,
    /// Layer-shell surface currently hosting floating toasts and its anchor position.
    toast_surface: Option<(window::Id, NotifPosition)>,
    /// Notification `(id, time)` pairs already seen so old history never pops up as toasts,
    /// while reused IDs after a daemon restart always show.
    seen_toast_ids: HashSet<(u32, std::time::SystemTime)>,
    /// Live user configuration for floating notification toasts.
    notif_config: NotifConfig,
    /// The number of the newest reading of the toasts' data asked for.
    toast_reading: u64,
    /// Active centered OSD pill (e.g. `logi-osd`) and its layer surface.
    osd: Option<toast::OsdPill>,
    osd_surface: Option<window::Id>,
    /// Hosted by the shell: its bus, its watchdog, its surfaces' state machine.
    in_shell: bool,
    /// Decides the panel's focus, confirmation and vanished screen, when hosted.
    surfaces: Surfaces,
    /// The sequence the machine's tokens carry (one connection, `conn` 0).
    surface_seq: u64,
}

/// The bar the applets are on: the panel's edge. COSMIC's own default if
/// it can't be read.
fn bar_anchor() -> PanelAnchor {
    Config::new("com.system76.CosmicPanel.Panel", 1)
        .ok()
        .and_then(|config| config.get::<PanelAnchor>("anchor").ok())
        .unwrap_or_default()
}

/// COSMIC_QS_PREVIEW=sound, or COSMIC_MONITOR_PREVIEW=1|edit|place, shows
/// that panel by itself, for screenshots, on COSMIC_QS_PREVIEW_OUTPUT's
/// screen (none: the active one).
fn preview_from_env() -> Option<Request> {
    let output = std::env::var("COSMIC_QS_PREVIEW_OUTPUT").unwrap_or_default();
    if let Ok(page) = std::env::var("COSMIC_QS_PREVIEW") {
        return Some(Request { which: Which::Central, output, page: Some(page) });
    }
    let page = std::env::var("COSMIC_MONITOR_PREVIEW").ok()?;
    Some(Request { which: Which::Monitor, output, page: Some(page) })
}

/// A child's task as the host's.
fn lift<M: Send + 'static>(task: app::Task<M>, wrap: fn(M) -> Message) -> app::Task<Message> {
    lift_part(task, wrap)
}

/// What a request on the shell's socket asks of the panels, as the bus' `Toggle`/`Open` do:
/// closing is not a request to show anything.
fn as_request(which: PanelWhich, action: &PanelAction, output: &str) -> Option<Request> {
    let which = match which {
        PanelWhich::Central => Which::Central,
        PanelWhich::Monitor => Which::Monitor,
    };
    let page = match action {
        PanelAction::Toggle => None,
        PanelAction::Open(page) => Some(page.clone()),
        PanelAction::Close => return None,
    };
    Some(Request { which, output: output.to_owned(), page })
}

/// How the panels look wherever they run: the theme as the applets' popups had it, see-through,
/// but no blur, which on a layer surface would be the whole screen's.
fn tuned(mut core: app::Core) -> app::Core {
    core.set_app_type(cosmic::core::AppType::Applet);
    // (A layer surface blurs only with Auto::System: none is asked for;
    // measured, turning this off too changed nothing.)
    core.set_auto_blur(cosmic::core::Auto::Popup.into());
    core
}

impl Panels {
    fn build(core: app::Core, pending: Option<Request>, in_shell: bool) -> Self {
        let core = tuned(core);
        let initial_seen: HashSet<(u32, std::time::SystemTime)> = notifications::load()
            .into_iter()
            .map(|n| (n.id, n.time))
            .collect();
        Self {
            central: App::hosted(core.clone()),
            monitor: Monitor::hosted(core.clone()),
            core,
            outputs: Vec::new(),
            shown: None,
            pending,
            closed: None,
            opened_at: None,
            bar: bar_anchor(),
            whole_screen: std::env::var("COSMIC_PANELS_SURFACE").as_deref() == Ok("screen"),
            corner_last: None,
            corner_rev: 0,
            tray_written: HashSet::new(),
            tray_writing: HashSet::new(),
            toasts: Vec::new(),
            toast_hovered: false,
            last_toast_tick: None,
            toast_surface: None,
            seen_toast_ids: initial_seen,
            notif_config: NotifConfig::load(),
            toast_reading: 0,
            osd: None,
            osd_surface: None,
            in_shell,
            surfaces: Surfaces::default(),
            surface_seq: 0,
        }
    }

    /// The panels as a part of the shell: its bus, its beat, its surfaces' machine. The shell
    /// runs `startup()` once.
    pub fn hosted(core: app::Core) -> Self {
        Self::build(core, None, true)
    }

    /// The periodic wake-ups the panels need right now: the toasts' and the OSD's expiry while
    /// one is on screen, and, outside the shell, the beat for systemd's watchdog. A panel shown
    /// keeps its own time (its subscription), and the Central's polls of data are not here.
    /// `subscription()` builds its time subscriptions from this list and from nothing else.
    pub fn timers(&self) -> Vec<Timer> {
        let mut timers = Vec::new();
        if (!self.toasts.is_empty() && self.notif_config.timeout_secs > 0) || self.osd.is_some() {
            timers.push(Timer::ToastExpiry);
        }
        if !self.in_shell && watchdog::period().is_some() {
            timers.push(Timer::Watchdog);
        }
        timers
    }

    /// How often the toasts' (or the OSD's) expiry is checked: the OSD's pill is short-lived.
    fn toast_expiry_interval(&self) -> Duration {
        if self.osd.is_some() { Duration::from_millis(200) } else { Duration::from_millis(500) }
    }

    /// Panels with nothing shown, for the tests: no config read, nothing on the bus.
    #[cfg(test)]
    pub(crate) fn idle_for_test() -> Self {
        Self {
            core: tuned(app::Core::default()),
            central: App::idle_for_test(),
            monitor: Monitor::default(),
            outputs: Vec::new(),
            shown: None,
            pending: None,
            closed: None,
            opened_at: None,
            bar: PanelAnchor::default(),
            whole_screen: false,
            corner_last: None,
            corner_rev: 0,
            tray_written: HashSet::new(),
            tray_writing: HashSet::new(),
            toasts: Vec::new(),
            toast_hovered: false,
            last_toast_tick: None,
            toast_surface: None,
            seen_toast_ids: HashSet::new(),
            notif_config: NotifConfig::default(),
            toast_reading: 0,
            osd: None,
            osd_surface: None,
            in_shell: true,
            surfaces: Surfaces::default(),
            surface_seq: 0,
        }
    }

    /// What is done once, in the background, after starting: which monitors have DDC (found
    /// well after starting, if not known from before: see `DetectDdc`) and what the Central
    /// reads once (its brightness).
    pub fn startup(&self) -> app::Task<Message> {
        let detect = Task::perform(tokio::time::sleep(DETECT_AFTER), |()| cosmic::action::app(Message::DetectDdc));
        let warm = lift(self.central.warm_up(), Message::Central);
        Task::batch([detect, warm])
    }

    /// A panel to show, or hide, as asked on the shell's socket.
    pub fn request(&mut self, which: PanelWhich, action: PanelAction, output: String) -> app::Task<Message> {
        match as_request(which, &action, &output) {
            Some(request) => self.ask(request),
            None => self.hide(),
        }
    }

    /// A click on a tray icon of a bar's corner: the tray is the shell's, one host for all bars. A
    /// menu shows on the active screen: the click carries no screen of its own.
    pub fn tray(&mut self, action: TrayAction) -> app::Task<Message> {
        use central::TrayClick;
        match self.central.tray_click(action) {
            TrayClick::Nothing => Task::none(),
            TrayClick::Task(task) => lift(task, Message::Central),
            TrayClick::Menu(key) => {
                self.ask(Request { which: Which::Central, output: String::new(), page: Some(format!("tray:{key}")) })
            }
        }
    }

    /// Tells the corners what changed in what they draw. The tray's icons that are not files yet
    /// are written first, off this thread, and nothing is published meanwhile: the corners read
    /// the state as it was, not out of order.
    fn publish_corner(&mut self) -> app::Task<Message> {
        if !self.in_shell {
            return Task::none();
        }
        let now = self.central.corner_state();
        if !feed::changed(self.corner_last.as_ref(), &now) {
            return Task::none();
        }
        let missing: Vec<_> = self
            .central
            .tray_files()
            .into_iter()
            .filter(|(path, _)| !self.tray_written.contains(path))
            .collect();
        if !missing.is_empty() {
            let fresh: Vec<_> =
                missing.into_iter().filter(|(path, _)| self.tray_writing.insert(path.clone())).collect();
            if fresh.is_empty() {
                return Task::none();
            }
            return Task::perform(
                async move {
                    tokio::task::spawn_blocking(move || write_tray_files(fresh)).await.unwrap_or_default()
                },
                |paths| cosmic::action::app(Message::TrayFiles(paths)),
            );
        }
        // Before the server is up there is nobody to tell: the state stays unsent, for later.
        let Some(server) = crate::shell::server::handle() else {
            return Task::none();
        };
        match serde_json::to_value(&now) {
            Ok(body) => {
                self.corner_rev += 1;
                server.publish(Topic::Central, self.corner_rev, body);
            }
            Err(err) => tracing::warn!("cannot encode the Central's state: {err}"),
        }
        self.corner_last = Some(now);
        Task::none()
    }

    fn output(&self, name: &str) -> Option<&Output> {
        self.outputs.iter().find(|o| o.name == name)
    }

    /// Feeds the surfaces' machine (hosted only) and does what it asks.
    fn drive(&mut self, input: Input) -> app::Task<Message> {
        let mut tasks = Vec::new();
        let effects = self.surfaces.step(input);
        // A surface the compositor never mapped was nobody's click: the next click on the bar
        // opens, it is not "the click that closed it".
        let dropped_unmapped = surfaces::dropped_unmapped(&effects);
        for effect in effects {
            match effect {
                Effect::Wake(at) => tasks.push(Task::perform(tokio::time::sleep_until(at.into()), |()| {
                    cosmic::action::app(Message::SurfaceTick)
                })),
                Effect::Close => tasks.push(self.hide()),
                Effect::Log(line) => tracing::debug!("the panel's surface: {line}"),
                // `show` creates the surface and dismisses the others itself; the rest is the
                // previews'.
                Effect::Open(_)
                | Effect::DismissOthers
                | Effect::Prewarm(_)
                | Effect::Retarget(_)
                | Effect::Reveal => {}
            }
        }
        if dropped_unmapped {
            // `hide()` stamped `closed` with now; both guards of `ask` read it: take it back.
            self.closed = None;
        }
        Task::batch(tasks)
    }

    /// The panel is going (or gone) on its own account: the machine forgets it, so the next
    /// `Show` of the same surface opens instead of toggling it closed.
    fn forget_surface(&mut self) {
        if self.in_shell {
            // The `Close` it answers with is what is already being done.
            _ = self.surfaces.step(Input::Hide {
                conn: 0,
                upto: u64::MAX,
                kind: Some(Kind::Panel),
                at: Instant::now(),
            });
        }
    }

    fn ask(&mut self, request: Request) -> app::Task<Message> {
        // The screens come a moment after starting.
        if self.outputs.is_empty() {
            self.pending = Some(request);
            return Task::none();
        }
        let shown_page = self.shown.as_ref().and_then(|s| match s.which {
            Which::Central => self.central.page_name(),
            Which::Monitor => None,
        });
        let shown = self.shown.as_ref().map(|s| (s.which, s.output.as_str(), shown_page.as_deref()));
        let recent_closed = self
            .closed
            .as_ref()
            .filter(|(_, _, _, at)| at.elapsed() < JUST_CLOSED);
        // Clicking the same bar icon (system page, `^`, or tray app) while its
        // popup is open closes it on focus loss right before the D-Bus Open
        // arrives: treat that as a toggle-close and do not reopen.
        let req_base = request.page.as_deref().map(|p| {
            p.split_once(':').filter(|(head, _)| *head == central::Page::Background.name()).map_or(p, |(head, _)| head)
        });
        if shown.is_none()
            && request.which == Which::Central
            && req_base.is_some()
            && recent_closed.is_some_and(|(which, output, page, _)| {
                *which == Which::Central
                    && output.as_str() == request.output.as_str()
                    && page.as_deref() == req_base
            })
        {
            tracing::debug!("the panel's click ignored: the page {req_base:?} closed less than {JUST_CLOSED:?} ago");
            return Task::none();
        }
        let just_closed = recent_closed.map(|(which, output, page, _)| (*which, output.as_str(), page.as_deref()));
        match place::step(shown, just_closed, &request) {
            Step::Open => self.show(request),
            Step::Close => self.hide(),
            Step::Switch => {
                let hide = self.hide();
                Task::batch([hide, self.show(request)])
            }
            Step::Page => {
                let page = request.page.as_deref().unwrap_or(central::Page::Main.name());
                let task = match request.which {
                    Which::Central => lift(self.central.turn_to(page), Message::Central),
                    Which::Monitor => lift(self.monitor.turn_to(page), Message::Monitor),
                };
                self.follow_child();
                task
            }
            Step::Ignore => {
                tracing::debug!("the panel's click ignored: it closed less than {JUST_CLOSED:?} ago ({:?})", request.which);
                Task::none()
            }
        }
    }

    fn show(&mut self, request: Request) -> app::Task<Message> {
        crate::central::timing::opening(request.which.name());
        let id = window::Id::unique();
        let screen = self.output(&request.output);
        let height = screen.and_then(|o| o.height);
        let output = screen.map_or(IcedOutput::Active, |o| IcedOutput::Output(o.output.clone()));
        // Over the screen but the bar (its exclusive zone keeps it out):
        // a click on the bar is the bar's.
        let surface = if self.whole_screen {
            get_layer_surface(SctkLayerSurfaceSettings {
                id,
                layer: Layer::Top,
                keyboard_interactivity: KeyboardInteractivity::OnDemand,
                anchor: Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
                output,
                namespace: "central-panels".into(),
                size: Some((None, None)),
                exclusive_zone: 0,
                size_limits: Limits::NONE.min_width(1.0).min_height(1.0),
                ..Default::default()
            })
        } else {
            // The panel's size only, by the bar at its end.
            let [top, bottom, left, right] = place::edges(self.bar, request.which);
            let mut anchor = Anchor::empty();
            anchor.set(Anchor::TOP, top);
            anchor.set(Anchor::BOTTOM, bottom);
            anchor.set(Anchor::LEFT, left);
            anchor.set(Anchor::RIGHT, right);
            let gap = place::GAP as i32;
            get_layer_surface(SctkLayerSurfaceSettings {
                id,
                layer: Layer::Top,
                keyboard_interactivity: KeyboardInteractivity::OnDemand,
                anchor,
                output,
                namespace: "central-panels".into(),
                margin: IcedMargin { top: gap, right: gap, bottom: gap, left: gap },
                size: None,
                exclusive_zone: 0,
                size_limits: Limits::NONE.min_width(1.0).min_height(1.0),
                ..Default::default()
            })
        };
        // The theme as it is now, for what the panels read of it.
        let core = self.core.clone();
        let page = request.page.as_deref();
        let panel = match request.which {
            Which::Central => {
                *cosmic::Application::core_mut(&mut self.central) = core;
                lift(self.central.show_hosted(id, page, height), Message::Central)
            }
            Which::Monitor => {
                *cosmic::Application::core_mut(&mut self.monitor) = core;
                lift(self.monitor.show_hosted(id, page, height), Message::Monitor)
            }
        };
        tracing::debug!("showing the {} on {:?}: {id:?}", request.which.name(), request.output);
        self.shown = Some(Shown { which: request.which, output: request.output, id, at: Instant::now() });
        self.opened_at = Some(Instant::now());
        let dismiss = Task::future(async {
            crate::shared::overlay::dismiss_others(crate::shared::overlay::Overlay::Central).await;
            cosmic::action::app(Message::Nothing)
        });
        let mut tasks = vec![surface, panel, dismiss];
        if self.in_shell
            && let Some(shown) = &self.shown
        {
            self.surface_seq += 1;
            let asked = surfaces::Request {
                kind: Kind::Panel,
                token: Token { conn: 0, seq: self.surface_seq },
                output: shown.output.clone(),
                key: shown.which.name().to_owned(),
            };
            // Whatever it still held of an earlier panel is gone.
            self.forget_surface();
            tasks.push(self.drive(Input::Show(asked, Instant::now())));
        }
        Task::batch(tasks)
    }

    fn hide(&mut self) -> app::Task<Message> {
        self.forget_surface();
        let Some(shown) = self.shown.take() else {
            return Task::none();
        };
        tracing::debug!("hiding the {}: {:?}", shown.which.name(), shown.id);
        let page = match shown.which {
            Which::Central => self.central.page_name(),
            Which::Monitor => None,
        };
        self.closed = Some((shown.which, shown.output, page, Instant::now()));
        match shown.which {
            Which::Central => lift(self.central.close_hosted(), Message::Central),
            Which::Monitor => lift(self.monitor.close_hosted(), Message::Monitor),
        }
    }

    /// Creates, repositions, or destroys the floating toast layer surface to match `self.toasts`.
    fn sync_toast_surface(&mut self) -> app::Task<Message> {
        if self.toasts.is_empty() {
            self.toast_hovered = false;
            self.last_toast_tick = None;
            return match self.toast_surface.take() {
                Some((id, _)) => destroy_layer_surface(id),
                None => Task::none(),
            };
        }
        let wanted_pos = self.notif_config.position;
        if let Some((_, cur_pos)) = self.toast_surface
            && cur_pos == wanted_pos
        {
            return Task::none();
        }
        let mut tasks = Vec::new();
        if let Some((old_id, _)) = self.toast_surface.take() {
            tasks.push(destroy_layer_surface(old_id));
        }
        let id = window::Id::unique();
        let (anchor, margin) = toast::surface_placement(wanted_pos);
        let surface = get_layer_surface(SctkLayerSurfaceSettings {
            id,
            layer: Layer::Overlay,
            keyboard_interactivity: KeyboardInteractivity::None,
            anchor,
            output: IcedOutput::Active,
            namespace: "central-notifications-toast".into(),
            margin,
            size: None,
            exclusive_zone: 0,
            size_limits: Limits::NONE.min_width(1.0).min_height(1.0),
            ..Default::default()
        });
        self.toast_surface = Some((id, wanted_pos));
        tasks.push(surface);
        Task::batch(tasks)
    }

    /// Creates or destroys the centered OSD pill layer surface to match `self.osd`.
    fn sync_osd_surface(&mut self) -> app::Task<Message> {
        if self.osd.is_none() {
            return match self.osd_surface.take() {
                Some(id) => destroy_layer_surface(id),
                None => Task::none(),
            };
        }
        if self.osd_surface.is_some() {
            return Task::none();
        }
        let id = window::Id::unique();
        let surface = get_layer_surface(SctkLayerSurfaceSettings {
            id,
            layer: Layer::Overlay,
            keyboard_interactivity: KeyboardInteractivity::None,
            anchor: Anchor::BOTTOM,
            output: IcedOutput::Active,
            namespace: "central-osd-pill".into(),
            margin: IcedMargin { top: 0, right: 0, bottom: 72, left: 0 },
            size: None,
            exclusive_zone: 0,
            size_limits: Limits::NONE.min_width(1.0).min_height(1.0),
            ..Default::default()
        });
        self.osd_surface = Some(id);
        surface
    }

    /// A panel that closed itself (it ran something, say) is no longer shown.
    fn follow_child(&mut self) {
        let Some(shown) = &self.shown else {
            return;
        };
        let surface = match shown.which {
            Which::Central => self.central.surface(),
            Which::Monitor => self.monitor.surface(),
        };
        if surface != Some(shown.id)
            && let Some(shown) = self.shown.take()
        {
            let page = match shown.which {
                Which::Central => self.central.last_page_name(),
                Which::Monitor => None,
            };
            self.closed = Some((shown.which, shown.output, page, Instant::now()));
            self.forget_surface();
        }
    }
}

/// What the toasts read, off the UI: the settings, whether do not disturb is saved on, and the history.
fn read_for_toasts() -> (NotifConfig, bool, Vec<notifications::Notification>) {
    (NotifConfig::load(), DO_NOT_DISTURB.get(), with_images_found(notifications::load()))
}

/// The history with each image that is not a file taken out (`image_path` None): the toast's view only
/// draws what is there and never asks the disk.
fn with_images_found(mut list: Vec<notifications::Notification>) -> Vec<notifications::Notification> {
    for n in &mut list {
        if n.image_path.as_deref().is_some_and(|path| !std::path::Path::new(path).is_file()) {
            n.image_path = None;
        }
    }
    list
}

impl Panels {
    /// One message, as the host handles it.
    fn step(&mut self, message: Message) -> app::Task<Message> {
        match message {
            // An app's own action failed and its menu is the fallback: with the panel closed it
            // opens on the active screen (the failure does not say which screen's bar was clicked).
            Message::Central(central::Message::Tray(background::Msg::OpenMenu(id)))
                if !self.shown.as_ref().is_some_and(|shown| shown.which == Which::Central) =>
            {
                let Some(key) = self.central.background.key_of(id).map(str::to_owned) else {
                    return Task::none();
                };
                return self.ask(Request { which: Which::Central, output: String::new(), page: Some(format!("tray:{key}")) });
            }
            Message::Central(message) => {
                let task = lift(cosmic::Application::update(&mut self.central, message), Message::Central);
                self.follow_child();
                return task;
            }
            Message::Monitor(message) => {
                let task = lift(cosmic::Application::update(&mut self.monitor, message), Message::Monitor);
                self.follow_child();
                return task;
            }
            Message::Request(request) => return self.ask(request),
            Message::Close => return self.hide(),
            // Events are the whole shell's: only the panel's own surface counts when hosted.
            Message::Escape(id) => {
                if !self.in_shell || self.owns(id) {
                    return self.hide();
                }
            }
            Message::SurfaceTick => return self.drive(Input::Tick(Instant::now())),
            Message::Focused(id) => {
                if self.shown.as_ref().is_some_and(|s| s.id == id) {
                    tracing::debug!("the panel has the keyboard");
                    if self.in_shell && self.owns(id) {
                        return self.drive(Input::Focused(Instant::now()));
                    }
                }
            }
            Message::Unfocused(id) => {
                if self.in_shell {
                    if self.owns(id) && self.shown.as_ref().is_some_and(|s| s.id == id) {
                        return self.drive(Input::Unfocused(Instant::now()));
                    }
                } else if self.shown.as_ref().is_some_and(|s| s.id == id && s.at.elapsed() > SETTLING) {
                    return self.hide();
                }
            }
            Message::Output(name, output, height) => {
                match self.outputs.iter_mut().find(|o| o.output == output) {
                    Some(known) => {
                        known.name = name;
                        known.height = height.or(known.height);
                    }
                    None => self.outputs.push(Output { name, output, height }),
                }
                if let Some(request) = self.pending.take() {
                    return self.ask(request);
                }
            }
            Message::OutputGone(output) => {
                let gone = self.outputs.iter().find(|o| o.output == output).map(|o| o.name.clone());
                self.outputs.retain(|o| o.output != output);
                if self.in_shell
                    && let Some(name) = gone
                {
                    return self.drive(Input::OutputGone(name));
                }
            }
            Message::Shown(id) => {
                if (!self.in_shell || self.owns(id))
                    && let Some(shown) = self.shown.as_ref().filter(|s| s.id == id)
                {
                    crate::central::timing::drawn(shown.which.name());
                    if self.in_shell {
                        return self.drive(Input::Mapped(Instant::now()));
                    }
                }
            }
            Message::Quit => {
                // Nothing ends the process over a name: it is only recorded.
                if self.in_shell {
                    tracing::info!("another host took the panels' bus name: staying, serving the shell's socket");
                } else {
                    tracing::warn!("another host took the panels' bus name: staying");
                }
            }
            Message::Ready => watchdog::ready(),
            Message::Beat => watchdog::beat(),
            Message::DetectDdc => {
                // Finding out holds the GPU's I²C, and the compositor's
                // rendering with it, for a moment: never while opening.
                if !place::quiet(self.shown.is_some(), self.opened_at.map(|at| at.elapsed())) {
                    return Task::perform(tokio::time::sleep(DETECT_AGAIN), |()| {
                        cosmic::action::app(Message::DetectDdc)
                    });
                }
                return Task::perform(
                    crate::central::slow::bounded(crate::central::slow::Slow::Ddc, crate::central::services::detect_ddc_if_unknown()),
                    |known| {
                        tracing::debug!("monitors with DDC known: {known:?}");
                        cosmic::action::app(Message::Nothing)
                    },
                );
            }
            Message::Nothing => {}
            Message::TrayFiles(paths) => {
                for path in paths {
                    self.tray_writing.remove(&path);
                    self.tray_written.insert(path);
                }
            }
            Message::NotificationsChanged => {
                // The three readings are made off the UI; the toasts follow when they arrive.
                self.toast_reading += 1;
                let reading = self.toast_reading;
                return Task::future(async move {
                    match tokio::task::spawn_blocking(read_for_toasts).await {
                        Ok((config, saved, list)) => {
                            cosmic::action::app(Message::NotificationsLoaded(reading, config, saved, list))
                        }
                        Err(_) => cosmic::action::app(Message::Nothing),
                    }
                });
            }
            Message::NotificationsLoaded(reading, config, dnd_saved, list) => {
                if reading != self.toast_reading {
                    // An older reading than the one asked for last: its answer is stale.
                    return Task::none();
                }
                self.notif_config = config;
                let in_call = !self.central.privacy.camera.is_empty()
                    || !self.central.privacy.microphone.is_empty();
                let dnd = dnd_saved || in_call;
                let live_ids: HashSet<u32> = list
                    .iter()
                    .filter(|n| !n.restored)
                    .map(|n| n.id)
                    .collect();
                // Remove toasts whose notification was already closed/dismissed.
                self.toasts.retain(|t| live_ids.contains(&t.notification.id));
                let mut added = false;
                for n in list.into_iter().rev() {
                    let key = (n.id, n.time);
                    if n.restored || n.seen || self.seen_toast_ids.contains(&key) {
                        continue;
                    }
                    self.seen_toast_ids.insert(key);
                    if !dnd {
                        self.toasts.retain(|t| t.notification.id != n.id);
                        self.toasts.insert(0, Toast::new(n));
                        added = true;
                    }
                }
                self.toasts.truncate(toast::MAX_TOASTS);
                if added || self.toast_surface.is_some() {
                    return self.sync_toast_surface();
                }
            }
            Message::ToastTick => {
                let now = Instant::now();
                let delta = self
                    .last_toast_tick
                    .map_or(Duration::from_millis(250), |prev| now.saturating_duration_since(prev));
                self.last_toast_tick = Some(now);
                let mut tasks = Vec::new();
                let timeout = self.notif_config.timeout_secs;
                if self.toast_hovered {
                    for toast in &mut self.toasts {
                        toast.pause_step(delta);
                    }
                } else {
                    let before = self.toasts.len();
                    self.toasts.retain(|t| !t.is_expired(timeout));
                    if self.toasts.len() != before {
                        tasks.push(self.sync_toast_surface());
                    }
                }
                if self.osd.as_ref().is_some_and(toast::OsdPill::is_expired) {
                    self.osd = None;
                    tasks.push(self.sync_osd_surface());
                }
                if !tasks.is_empty() {
                    return Task::batch(tasks);
                }
            }
            Message::ToastHover(hovered) => {
                self.toast_hovered = hovered;
                self.last_toast_tick = Some(Instant::now());
            }
            Message::ToastCopyOtp(id, code) => {
                self.toasts.retain(|t| t.notification.id != id);
                let sync = self.sync_toast_surface();
                // The code goes by stdin, off the UI; the child is the reaper's.
                let copy = Task::future(async move {
                    _ = tokio::task::spawn_blocking(move || crate::central::services::copy_text_blocking(&code)).await;
                    cosmic::action::app(Message::Nothing)
                });
                return Task::batch([sync, copy]);
            }
            Message::Osd(pill) => {
                self.osd = Some(pill);
                return self.sync_osd_surface();
            }
            Message::ToastDismiss(id) => {
                self.toasts.retain(|t| t.notification.id != id);
                return self.sync_toast_surface();
            }
            Message::ToastInvoke(id, action) => {
                self.toasts.retain(|t| t.notification.id != id);
                let sync = self.sync_toast_surface();
                let invoke = Task::future(async move {
                    notifications::invoke(id, action).await;
                    notifications::dismiss(vec![id]).await;
                    cosmic::action::app(Message::Nothing)
                });
                return Task::batch([sync, invoke]);
            }
        }
        Task::none()
    }
}

impl Part for Panels {
    fn owns(&self, id: window::Id) -> bool {
        owns_any(
            &[self.shown.as_ref().map(|shown| shown.id), self.toast_surface.map(|(id, _)| id), self.osd_surface],
            id,
        )
    }

    fn adopt_core(&mut self, core: &app::Core) {
        let core = tuned(core.clone());
        *cosmic::Application::core_mut(&mut self.central) = core.clone();
        *cosmic::Application::core_mut(&mut self.monitor) = core.clone();
        self.core = core;
    }
}

impl cosmic::Application for Panels {
    type Message = Message;
    // One worker thread, not one per core: there is little to do.
    type Executor = cosmic::SingleThreadExecutor;
    type Flags = Option<Request>;
    const APP_ID: &'static str = APP_ID;

    fn init(core: app::Core, request: Option<Request>) -> (Self, app::Task<Message>) {
        let panels = Self::build(core, request.or_else(preview_from_env), false);
        let startup = panels.startup();
        (panels, startup)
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
        let task = self.step(message);
        Task::batch([task, self.publish_corner()])
    }

    fn subscription(&self) -> Subscription<Message> {
        let mut subscriptions = vec![
            service::dbus_service(self.in_shell),
            // The screens: where a panel can show, and how tall each is.
            event::listen_with(|event, _, _| {
                use iced::event::wayland::{Event as Wayland, OutputEvent};
                match event {
                    iced::Event::PlatformSpecific(iced::event::PlatformSpecific::Wayland(Wayland::Output(
                        OutputEvent::Created(Some(info)) | OutputEvent::InfoUpdate(info),
                        output,
                    ))) => {
                        let height = info.logical_size.map(|(_, h)| h);
                        info.name.map(|name| Message::Output(name, output, height))
                    }
                    iced::Event::PlatformSpecific(iced::event::PlatformSpecific::Wayland(Wayland::Output(
                        OutputEvent::Removed,
                        output,
                    ))) => Some(Message::OutputGone(output)),
                    _ => None,
                }
            }),
        ];
        // Always listen for incoming notifications & centered OSD pills.
        subscriptions.push(notifications::subscription().map(|()| Message::NotificationsChanged));
        subscriptions.push(notifications::osd_subscription().map(Message::Osd));
        // The periodic wake-ups come from `timers()` and from nothing else.
        for timer in self.timers() {
            match timer {
                Timer::ToastExpiry => {
                    subscriptions
                        .push(iced::time::every(self.toast_expiry_interval()).map(|_| Message::ToastTick));
                }
                // Under systemd's watchdog only: the beat, from this loop (the shell's, when hosted).
                Timer::Watchdog => {
                    if let Some(period) = watchdog::period() {
                        subscriptions.push(iced::time::every(period).map(|_| Message::Beat));
                    }
                }
                // The panels have no animation, preview or clock of their own to ask for here.
                Timer::Animation | Timer::PreviewRefresh | Timer::Clock => {}
            }
        }
        // What the system tells the Central, shown or not: read once, for every bar's corner.
        subscriptions.push(self.central.data_subscription().map(Message::Central));
        // Only while a panel shows: its own, and Escape or leaving it.
        if let Some(shown) = &self.shown {
            subscriptions.push(event::listen_with(|event, _, window| {
                use iced::event::wayland::{Event as Wayland, LayerEvent};
                match event {
                    // A layer surface's first configure.
                    iced::Event::Window(window::Event::Opened { .. }) => Some(Message::Shown(window)),
                    iced::Event::Keyboard(keyboard::Event::KeyPressed {
                        key: Key::Named(Named::Escape),
                        ..
                    }) => Some(Message::Escape(window)),
                    iced::Event::PlatformSpecific(iced::event::PlatformSpecific::Wayland(Wayland::Layer(
                        LayerEvent::Unfocused,
                        ..,
                    ))) => Some(Message::Unfocused(window)),
                    iced::Event::PlatformSpecific(iced::event::PlatformSpecific::Wayland(Wayland::Layer(
                        LayerEvent::Focused,
                        ..,
                    ))) => Some(Message::Focused(window)),
                    _ => None,
                }
            }));
            subscriptions.push(match shown.which {
                Which::Central => cosmic::Application::subscription(&self.central).map(Message::Central),
                Which::Monitor => cosmic::Application::subscription(&self.monitor).map(Message::Monitor),
            });
        }
        Subscription::batch(subscriptions)
    }

    fn view(&self) -> Element<'_, Message> {
        widget::text("").into()
    }

    fn view_window(&self, id: window::Id) -> Element<'_, Message> {
        if self.osd_surface == Some(id) {
            let Some(pill) = &self.osd else {
                return widget::text("").into();
            };
            return cosmic::widget::autosize::autosize(
                toast::osd_view(pill),
                widget::Id::new("central-osd-autosize"),
            )
            .into();
        }
        if self.toast_surface.is_some_and(|(tid, _)| tid == id) {
            if self.toasts.is_empty() {
                return widget::text("").into();
            }
            let stack = toast::view(
                &self.toasts,
                &self.notif_config,
                Message::ToastDismiss,
                Message::ToastInvoke,
                Message::ToastHover,
                Message::ToastCopyOtp,
            );
            return cosmic::widget::autosize::autosize(
                stack,
                widget::Id::new("central-toast-autosize"),
            )
            .into();
        }
        let Some(shown) = self.shown.as_ref().filter(|s| s.id == id) else {
            return widget::text("").into();
        };
        let panel = match shown.which {
            Which::Central => cosmic::Application::view_window(&self.central, id).map(Message::Central),
            Which::Monitor => cosmic::Application::view_window(&self.monitor, id).map(Message::Monitor),
        };
        if !self.whole_screen {
            // The surface takes the panel's size, as it changes.
            return cosmic::widget::autosize::autosize(panel, widget::Id::new("central-panels-autosize")).into();
        }
        // Clicks on the panel stay there; anywhere else, they close it.
        let panel = widget::mouse_area(panel).on_press(Message::Nothing);
        let (x, y) = place::corner(self.bar, shown.which);
        let placed = widget::container(panel)
            .padding(place::GAP)
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(x)
            .align_y(y);
        let backdrop = widget::mouse_area(
            widget::container(widget::space::horizontal())
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .on_press(Message::Close)
        .on_right_press(Message::Close);
        iced::widget::stack(vec![backdrop.into(), placed.into()]).into()
    }

    fn on_close_requested(&self, id: window::Id) -> Option<Message> {
        let shown = self.shown.as_ref().filter(|s| s.id == id)?;
        Some(match shown.which {
            Which::Central => Message::Central(central::Message::Closed(id)),
            Which::Monitor => Message::Monitor(monitor::Message::Closed(id)),
        })
    }
}

/// Writes the tray's icons where the applets read them; the paths written (all the ones asked
/// for, written or not: a file that cannot be written is logged, and its icon shows blank).
fn write_tray_files(files: Vec<(std::path::PathBuf, Vec<u8>)>) -> Vec<std::path::PathBuf> {
    let mut done = Vec::new();
    for (path, content) in files {
        let result = match path.parent() {
            Some(dir) => std::fs::create_dir_all(dir).and_then(|()| std::fs::write(&path, &content)),
            None => Err(std::io::Error::other("no directory")),
        };
        if let Err(err) = result {
            tracing::warn!("cannot write the tray icon {}: {err}", path.display());
        }
        done.push(path);
    }
    done
}

/// The service's own line to the journal (see `shared::journal`).
pub fn own_output() {
    crate::shared::journal::own_output("cosmic-taskbar-panels");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::proto::{PanelAction, PanelWhich};

    fn notification_with_image(id: u32, image: Option<&str>) -> notifications::Notification {
        notifications::Notification {
            id,
            app: "app".into(),
            icon: String::new(),
            summary: "summary".into(),
            body: String::new(),
            actions: Vec::new(),
            image_path: image.map(str::to_owned),
            time: std::time::SystemTime::UNIX_EPOCH,
            restored: false,
            seen: false,
        }
    }

    #[test]
    fn the_toasts_data_drops_an_image_that_is_not_a_file_and_keeps_the_one_that_is() {
        let dir = std::env::temp_dir().join(format!("cosmic-taskbar-toast-images-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let there = dir.join("shot.png");
        std::fs::write(&there, b"png").unwrap();
        let gone = dir.join("gone.png");
        let (there, gone) = (there.to_str().unwrap().to_owned(), gone.to_str().unwrap().to_owned());
        // A directory is not a file either.
        let folder = dir.to_str().unwrap().to_owned();

        let list = with_images_found(vec![
            notification_with_image(1, Some(&there)),
            notification_with_image(2, Some(&gone)),
            notification_with_image(3, None),
            notification_with_image(4, Some(&folder)),
        ]);
        let _ = std::fs::remove_dir_all(&dir);

        let images: Vec<Option<&str>> = list.iter().map(|n| n.image_path.as_deref()).collect();
        assert_eq!(images, [Some(there.as_str()), None, None, None]);
        // Nothing else of the notifications changes, nor their order.
        assert_eq!(list.iter().map(|n| n.id).collect::<Vec<_>>(), [1, 2, 3, 4]);
    }

    #[test]
    fn a_panel_request_from_the_socket_is_the_same_as_from_the_bus() {
        // The bus' `Open("central", "DP-1", "wifi")`.
        assert_eq!(
            as_request(PanelWhich::Central, &PanelAction::Open("wifi".into()), "DP-1"),
            Some(Request { which: Which::Central, output: "DP-1".into(), page: Some("wifi".into()) })
        );
        // The bus' `Toggle("monitor", "DP-3")`.
        assert_eq!(
            as_request(PanelWhich::Monitor, &PanelAction::Toggle, "DP-3"),
            Some(Request { which: Which::Monitor, output: "DP-3".into(), page: None })
        );
        // The active screen is the empty name, as on the bus.
        assert_eq!(
            as_request(PanelWhich::Central, &PanelAction::Toggle, ""),
            Some(Request { which: Which::Central, output: String::new(), page: None })
        );
        assert_eq!(
            as_request(PanelWhich::Monitor, &PanelAction::Open("edit".into()), "DP-1"),
            Some(Request { which: Which::Monitor, output: "DP-1".into(), page: Some("edit".into()) })
        );
        // Closing is not a request to show anything.
        assert_eq!(as_request(PanelWhich::Central, &PanelAction::Close, "DP-1"), None);
        assert_eq!(as_request(PanelWhich::Monitor, &PanelAction::Close, ""), None);
    }
}

#[cfg(test)]
mod timers {
    use super::*;
    use crate::central::notifications::Notification;

    fn a_notification() -> Notification {
        Notification {
            id: 1,
            app: "test".into(),
            icon: String::new(),
            summary: "summary".into(),
            body: String::new(),
            actions: Vec::new(),
            image_path: None,
            time: std::time::SystemTime::now(),
            restored: false,
            seen: false,
        }
    }

    #[test]
    fn with_nothing_shown_the_panels_ask_for_no_timer() {
        // No toast, no OSD, no panel, hosted by the shell: its watchdog beats for them.
        assert!(Panels::idle_for_test().timers().is_empty());
    }

    #[test]
    fn a_toast_on_screen_is_the_only_reason_the_panels_tick() {
        let mut panels = Panels::idle_for_test();
        panels.notif_config.timeout_secs = 5;
        panels.toasts.push(Toast::new(a_notification()));
        assert_eq!(panels.timers(), vec![Timer::ToastExpiry]);
        // A toast that never expires needs no tick.
        panels.notif_config.timeout_secs = 0;
        assert!(panels.timers().is_empty());
    }
}
