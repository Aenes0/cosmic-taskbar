// SPDX-License-Identifier: GPL-3.0-only

//! The shell's application: no window of its own; the parts it hosts open
//! their surfaces. It tells systemd it is up and alive, and it owns the applets' socket: the
//! server's events come in as `Msg::Server`, and what concerns a part is handed to it. An overlay
//! that opens announces itself (`shared::overlay`), and the shell closes the other parts. The
//! background services (clipboard, notifications, Logitech) run beside, each under the supervisor.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use cosmic::{
    Element, app,
    iced::{Subscription, stream, window},
    widget,
};
use futures::SinkExt;
use futures::channel::mpsc::Sender;

mod held;
mod measure;
mod simulate;

pub(crate) use simulate::misses;

use super::anchor;
use super::apps::AppIndex;
use super::badges::{self, BadgeUpdate};
use super::feed::taskbar::Filter;
use super::homes::{Homes, Homing, MapFile, Save};
use super::icons::IconRef;
use super::latency;
use super::part::Timer;
use super::part::{Part, lift};
use super::pinned::Pinned;
use super::proto::{
    AppletCmd, Client, LaunchRequest, PanelAction, PanelWhich, ShellEvent, StartAction, Topic,
};
use super::server::{self, ConnId, ServerEvent, ServerHandle};
use super::services::{self, Services};
use super::state;
use super::taskbar::{self, BarFeed};
use super::windows::{Cmd, Snapshot};
use crate::bar::config::{self as bar_config, AppListConfig};
use crate::bar::popups::{HostMsg, PopupCmd, TaskbarPopups, apply_look};
use crate::central::panels::{self, Panels};
use crate::shared::gpus::{self, Gpu};
use crate::shared::overlay::{self, Overlay};
use crate::shared::{sd_notify, spawn};
use crate::start::menu::{self as start_menu, StartMenu};
use crate::switcher::{self, SwitcherApp};

pub struct Shell {
    core: app::Core,
    /// The invisible surface the iced clipboard stays bound to.
    anchor: anchor::Anchor,
    /// Talks back to the applets' connections; set by `ServerEvent::Ready`.
    server: Option<ServerHandle>,
    /// The taskbar's previews and context menus.
    popups: TaskbarPopups,
    /// The Start menu and the Win+X tools.
    menu: StartMenu,
    /// The Central's and the monitor's panels.
    panels: Panels,
    /// The Alt+Tab window switcher and the window overview.
    switcher: SwitcherApp,
    /// The background services, under the supervisor; they are asked to end when the shell does
    /// (kept for that, and for the restart counts the self-measurement reads).
    services: Services,
    /// The output each connection said it is on (`Hello`): where its commands apply.
    outputs: HashMap<u32, String>,
    /// Which window belongs on which output, and what to hand back when an output returns.
    homes: Homes,
    /// How the window map reaches its file (not oftener than once a second).
    map_file: MapFile,
    /// What each taskbar connection is shown, and the commands of the bar.
    bar: BarFeed,
    /// How long the interactions took (the `latencias` report).
    latency: latency::Recorder,
    /// The interactions that began and have not ended yet.
    stamps: measure::Stamps,
    /// What `ctl simular` needs: who is the ctl, the bar's filter, what it left open.
    sim: simulate::Sim,
    /// The window commands that came while the windows' service was between restarts.
    held: held::Held,
}

#[derive(Debug, Clone)]
pub enum Msg {
    /// Up: told to systemd once, by `init`.
    Ready,
    /// Still alive, from the UI's own loop.
    Beat,
    /// Something happened on the applets' socket.
    Server(ServerEvent),
    Anchor(anchor::Event),
    Popups(HostMsg),
    Menu(start_menu::Message),
    Panels(panels::Message),
    Switcher(switcher::Msg),
    /// An overlay opened: the others close.
    DismissOthers(Overlay),
    /// The windows' service published a new snapshot.
    Windows(Arc<Snapshot>),
    /// The picture of this window changed.
    Thumb(String),
    /// The wait before a postponed save of the window map is over.
    SaveMap,
    /// The wait before looking again at the held window commands is over.
    RetryHeld,
    /// The apps' service published a new index.
    Apps(AppIndex),
    /// The pinned launchers changed.
    Pinned(Pinned),
    /// An app said something of its badge.
    Badge(BadgeUpdate),
    /// The bar's window filter setting changed (or was read for the first time).
    Filter(Filter),
    /// An icon was rasterized (`None`: it cannot be drawn).
    Icon {
        name: String,
        px: u16,
        icon: Option<IconRef>,
    },
    /// The GPUs the machine can launch an app on (`None`: no switching).
    Gpus(Option<Vec<Gpu>>),
}

/// The periodic wake-ups the shell itself needs right now (the parts' come from their own
/// subscriptions). It has no state to look at: its only one is the systemd watchdog beat.
fn own_timers() -> Vec<Timer> {
    vec![Timer::Watchdog]
}

/// Whether the environment a client reports is the session's: the applets live in the panel,
/// started by the session; a `ctl` runs from whatever terminal, venv or sandbox the person is in,
/// and its environment is not.
fn adopts_session_env(client: Client) -> bool {
    !matches!(client, Client::Ctl)
}

/// Who acknowledges a command of an applet once it was dealt with.
enum Settles {
    /// `on_server`, as soon as `on_cmd` returns.
    Here,
    /// The queue of held window commands already did, or will, in order.
    Queue,
}

/// What a Start command from the applets and shortcuts asks of the menu.
fn start_message(action: StartAction) -> start_menu::Message {
    match action {
        StartAction::Toggle => start_menu::Message::Toggle,
        StartAction::Tools => start_menu::Message::Tools,
        StartAction::Close => start_menu::Message::Hide,
    }
}

/// The window feed for the UI: one message per snapshot the windows' service publishes.
fn windows_feed() -> Subscription<Msg> {
    struct WindowsFeed;
    Subscription::run_with(std::any::TypeId::of::<WindowsFeed>(), |_| {
        stream::channel(4, |mut output: Sender<Msg>| async move {
            let mut snapshots = state::get().windows.clone();
            // What was published before this started is unseen by the clone: it comes first.
            while snapshots.changed().await.is_ok() {
                let snapshot = snapshots.borrow_and_update().clone();
                if output.send(Msg::Windows(snapshot)).await.is_err() {
                    return;
                }
            }
            // The service's side is gone for good (the shell is ending). Ending the stream would
            // only make iced start it again, in a loop.
            futures::future::pending::<()>().await;
        })
    })
}

/// The apps' index for the UI: one message per index the apps' service publishes.
fn apps_feed() -> Subscription<Msg> {
    struct AppsFeed;
    Subscription::run_with(std::any::TypeId::of::<AppsFeed>(), |_| {
        stream::channel(4, |mut output: Sender<Msg>| async move {
            let mut indexes = state::get().apps.clone();
            // What was published before this started is unseen by the clone: it comes first.
            while indexes.changed().await.is_ok() {
                let index = indexes.borrow_and_update().clone();
                if output.send(Msg::Apps(index)).await.is_err() {
                    return;
                }
            }
            // The service's side is gone for good (the shell is ending); see `windows_feed`.
            futures::future::pending::<()>().await;
        })
    })
}

/// The pinned launchers for the UI: one message per change.
fn pinned_feed() -> Subscription<Msg> {
    struct PinnedFeed;
    Subscription::run_with(std::any::TypeId::of::<PinnedFeed>(), |_| {
        stream::channel(4, |mut output: Sender<Msg>| async move {
            let mut lists = state::get().pinned.clone();
            while lists.changed().await.is_ok() {
                let list = lists.borrow_and_update().clone();
                if output.send(Msg::Pinned(list)).await.is_err() {
                    return;
                }
            }
            futures::future::pending::<()>().await;
        })
    })
}

/// A rasterized icon, off the UI thread, told back as `Msg::Icon`.
fn icon_task(name: String, px: u16) -> app::Task<Msg> {
    app::Task::future(async move {
        let icon = taskbar::rasterize(name.clone(), px).await;
        cosmic::Action::App(Msg::Icon { name, px, icon })
    })
}

/// The windows whose picture changed, one message each, however many arrived since the last wake.
fn thumb_feed() -> Subscription<Msg> {
    struct ThumbFeed;
    Subscription::run_with(std::any::TypeId::of::<ThumbFeed>(), |_| {
        stream::channel(8, |mut output: Sender<Msg>| async move {
            let notes = services::thumb_notes();
            loop {
                notes.noted().await;
                for window in notes.drain() {
                    if output.send(Msg::Thumb(window)).await.is_err() {
                        return;
                    }
                }
            }
        })
    })
}

impl Shell {
    /// The periodic wake-ups the shell itself needs right now; `subscription()` builds its time
    /// subscriptions from this list and from nothing else. Idle, only the watchdog's.
    pub fn timers(&self) -> Vec<Timer> {
        own_timers()
    }

    fn on_server(&mut self, event: ServerEvent) -> app::Task<Msg> {
        match event {
            ServerEvent::Ready(handle) => self.server = Some(handle),
            ServerEvent::Connected { conn, hello } => {
                tracing::debug!("applet {:?} connected as {}", hello.client, conn.0);
                self.outputs.insert(conn.0, hello.output.clone());
                self.sim.clients.insert(conn.0, hello.client);
                self.bar.connected(conn, hello.client, &hello.output);
                // What the newest applet reports of the session is what launched programs get; the
                // ctl is not part of the session, whatever terminal it runs from.
                if adopts_session_env(hello.client) {
                    spawn::set_session_env(hello.env);
                } else {
                    tracing::debug!("the environment of the ctl on connection {} is ignored", conn.0);
                }
                return self.bar_refresh();
            }
            ServerEvent::Cmd { conn, frame } => {
                let seq = frame.seq;
                let (task, settles) = self.on_cmd(conn, seq, frame.sent_us, frame.body);
                // Only now is the command applied: the server moves the applet's mark (and
                // acknowledges it) after this, so a shell killed before this point gets it resent.
                if matches!(settles, Settles::Here) {
                    self.applied(conn, seq);
                }
                return task;
            }
            ServerEvent::Gone { conn } => {
                tracing::debug!("connection {} gone", conn.0);
                self.outputs.remove(&conn.0);
                self.sim.clients.remove(&conn.0);
                self.bar.gone(conn);
                return self.popups_update(HostMsg::ConnGone(conn.0));
            }
        }
        app::Task::none()
    }

    /// A command of an applet. The window commands go to the windows' service through the queue
    /// of the ones held between its restarts, which settles them itself (what was sent, held or
    /// discarded is acknowledged as the queue says); every other command is applied here.
    fn on_cmd(
        &mut self,
        conn: ConnId,
        seq: u64,
        sent_us: u64,
        body: AppletCmd,
    ) -> (app::Task<Msg>, Settles) {
        match body {
            AppletCmd::Window(action) => {
                let cmd = self.bar.window_cmd(conn, action, Instant::now());
                self.stamp_click(&cmd, sent_us);
                (self.window_command(conn, seq, cmd), Settles::Queue)
            }
            AppletCmd::ShowDesktop(action) => {
                let cmd = match action {
                    super::proto::DesktopAction::Hide => Cmd::MinimizeAll,
                    super::proto::DesktopAction::Restore => Cmd::RestoreHidden,
                };
                (self.window_command(conn, seq, cmd), Settles::Queue)
            }
            AppletCmd::ShowDesktopOn { action, output } => {
                use super::{desktop::DesktopStep as Step, proto::ShowDesktopAction as Act};
                let step = match action {
                    Act::Peek => Step::Peek,
                    Act::Unpeek => Step::Unpeek,
                    Act::Hide => Step::Hide,
                    Act::Restore => Step::Restore,
                };
                let cmd = Cmd::Desktop { output, step };
                (self.window_command(conn, seq, cmd), Settles::Queue)
            }
            other => (self.route_cmd(conn, seq, sent_us, other), Settles::Here),
        }
    }

    /// The server is told the command `seq` of `conn` is applied; the acknowledgement waits when
    /// the connection still has a window command held (it would cover it).
    fn applied(&mut self, conn: ConnId, seq: u64) {
        if self.held.holds(conn) {
            self.held.applied_later(conn, seq, Instant::now());
        } else if let Some(server) = &self.server {
            server.applied(conn, seq);
        }
    }

    /// A window command for the windows' service: sent now, or held for when it is back.
    fn window_command(&mut self, conn: ConnId, seq: u64, cmd: Cmd) -> app::Task<Msg> {
        let settled = self.held.command(conn, seq, cmd, Instant::now(), |cmd| {
            state::get().win_cmds.send(cmd)
        });
        self.settle(settled);
        self.retry_held()
    }

    /// Tells the server what became of the held commands: applied, or discarded (counted as lost,
    /// one warning for the lot).
    fn settle(&mut self, settled: held::Settles) {
        let Some(server) = &self.server else { return };
        let mut discarded = 0_usize;
        for (conn, seq, fate) in settled {
            match fate {
                held::Settled::Applied => server.applied(conn, seq),
                held::Settled::Discarded => {
                    server.discarded(conn, seq);
                    discarded += 1;
                }
            }
        }
        if discarded > 0 {
            tracing::warn!(
                "{discarded} window command(s) dropped: the windows' service was down too long"
            );
        }
    }

    /// While something is held, one look again after `HOLD_RETRY` (none is scheduled when one is
    /// already on its way, nor when nothing is held).
    fn retry_held(&mut self) -> app::Task<Msg> {
        if !self.held.arm() {
            return app::Task::none();
        }
        app::Task::perform(tokio::time::sleep(held::HOLD_RETRY), |()| {
            cosmic::Action::App(Msg::RetryHeld)
        })
    }

    /// The held window commands go to the windows' service again, those that expired are given up.
    fn flush_held(&mut self) {
        let settled = self
            .held
            .flush(Instant::now(), |cmd| state::get().win_cmds.send(cmd));
        self.settle(settled);
    }

    fn route_cmd(
        &mut self,
        conn: ConnId,
        seq: u64,
        sent_us: u64,
        body: AppletCmd,
    ) -> app::Task<Msg> {
        let cmd = match body {
            AppletCmd::Ping => {
                match &self.server {
                    Some(server) => server.send(conn, ShellEvent::Pong),
                    None => tracing::warn!(
                        "Ping from connection {} before the server was ready",
                        conn.0
                    ),
                }
                return app::Task::none();
            }
            AppletCmd::Latencies => {
                if let Some(server) = &self.server {
                    let report = self.latency.report(server.lost());
                    server.send(conn, ShellEvent::Report(report));
                }
                return app::Task::none();
            }
            AppletCmd::ResetLatencies => return self.reset_latencies(conn),
            AppletCmd::Simulate(what) => return self.simulate(conn, sent_us, what),
            AppletCmd::Hover(hover) => PopupCmd::Hover(hover),
            AppletCmd::Preview(hover) => PopupCmd::Preview(hover),
            AppletCmd::Menu(menu) => PopupCmd::Menu(menu),
            AppletCmd::Dismiss => PopupCmd::Dismiss,
            AppletCmd::Start(action) => {
                self.stamp_start(action, sent_us);
                return self.menu_update(start_message(action));
            }
            AppletCmd::Panel { which, action } => return self.panel_request(conn, which, action),
            // The server hands a subscriber the last feed it was sent; the bar of this
            // connection is built and sent now.
            AppletCmd::Subscribe(topics) => {
                self.bar.subscribe(conn, &topics);
                return self.bar_refresh();
            }
            AppletCmd::Geometry(geometry) => {
                self.bar.geometry(conn, geometry.icon_px);
                return self.bar_refresh();
            }
            AppletCmd::Launch(request) => return self.launch(&request),
            AppletCmd::Pin(action) => {
                if let Err(err) = state::get().pin_edits.send(taskbar::pin_edit(action)) {
                    tracing::warn!("pin edit dropped: the pinned service is gone ({err})");
                }
                return app::Task::none();
            }
            AppletCmd::Tray(action) => return lift(self.panels.tray(action), Msg::Panels),
            AppletCmd::Switcher(action) => return lift(self.switcher.act(action), Msg::Switcher),
            // The parts that handle the other commands plug in with the next tasks.
            other => {
                tracing::debug!("connection {}: {other:?} is not routed yet", conn.0);
                return app::Task::none();
            }
        };
        let Some(output) = self.outputs.get(&conn.0).cloned() else {
            tracing::warn!("connection {} sent a popup command without a Hello", conn.0);
            return app::Task::none();
        };
        self.stamp_popup_cmd(&cmd, sent_us);
        self.popups_update(HostMsg::Cmd {
            conn: conn.0,
            seq,
            output,
            cmd,
        })
    }

    /// Builds the bar of every subscribed connection and sends the ones that changed; the icons
    /// that are missing go to the rasterizer, off this thread.
    fn bar_refresh(&mut self) -> app::Task<Msg> {
        let refresh = self.bar.refresh();
        if let Some(server) = &self.server {
            for publication in refresh.publish {
                match serde_json::to_value(&publication.state) {
                    Ok(body) => {
                        server.publish_to(publication.conn, Topic::Bar, publication.rev, body)
                    }
                    Err(err) => tracing::warn!("the bar could not be encoded: {err}"),
                }
            }
        }
        app::Task::batch(
            refresh
                .icons
                .into_iter()
                .map(|(name, px)| icon_task(name, px)),
        )
    }

    /// Starts an app for the bar. Resolved here (pure); the token and the start await elsewhere.
    fn launch(&self, request: &LaunchRequest) -> app::Task<Msg> {
        match self.bar.launch(request) {
            Ok(resolved) => app::Task::future(async move {
                taskbar::launch(resolved).await;
                cosmic::Action::None
            }),
            Err(err) => {
                tracing::warn!("launch of {} ignored: {err}", request.app_id);
                app::Task::none()
            }
        }
    }

    /// A new snapshot of the windows: the outputs' comings and goings are settled first (windows
    /// handed back, the map kept), the pictures of closed windows are dropped, then every part is
    /// told. Nothing here waits for the disk or the compositor.
    fn on_windows(&mut self, snapshot: Arc<Snapshot>) -> app::Task<Msg> {
        self.measure_click(&snapshot);
        let shared = state::get();
        self.bar.set_snapshot(snapshot.clone());
        for action in self
            .homes
            .on_snapshot(&snapshot, SystemTime::now(), Instant::now())
        {
            match action {
                Homing::Ignore { window, until } => {
                    if !shared.win_cmds.send(Cmd::Ignore {
                        window: window.clone(),
                        until,
                    }) {
                        tracing::warn!(
                            "window {window} could not be guarded: the windows' service is down"
                        );
                    }
                }
                Homing::Move { window, output } => {
                    tracing::info!("returning window {window} to {output}");
                    if !shared.win_cmds.send(Cmd::MoveToOutput {
                        window: window.clone(),
                        output: output.clone(),
                    }) {
                        tracing::warn!(
                            "window {window} not returned to {output}: the windows' service is down"
                        );
                    }
                }
            }
        }
        let open: HashSet<&str> = snapshot.windows.iter().map(|win| win.id.as_str()).collect();
        shared
            .thumbs
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|id| open.contains(id));
        let save = self.save_map();
        let bar = self.bar_refresh();
        let tasks = [
            save,
            bar,
            lift(self.popups.windows_changed(&snapshot), Msg::Popups),
            lift(self.menu.windows_changed(&snapshot), Msg::Menu),
            lift(self.panels.windows_changed(&snapshot), Msg::Panels),
            lift(self.switcher.windows_changed(&snapshot), Msg::Switcher),
        ];
        app::Task::batch(tasks)
    }

    /// The map goes to its file when it changed; a write that comes too soon after the last waits.
    fn save_map(&mut self) -> app::Task<Msg> {
        let Some(json) = self.homes.changed(&self.map_file.key) else {
            return app::Task::none();
        };
        match self.map_file.pace.submit(json, Instant::now()) {
            Save::Now(json) => self.map_file.write(json),
            Save::After(wait) => {
                return app::Task::perform(tokio::time::sleep(wait), |()| {
                    cosmic::Action::App(Msg::SaveMap)
                });
            }
            Save::Wait => {}
        }
        app::Task::none()
    }

    /// The postponed save is due.
    fn save_map_due(&mut self) {
        if let Some(json) = self.map_file.pace.due(Instant::now()) {
            self.map_file.write(json);
        }
    }

    /// The picture of `window` changed: the parts that show it look again.
    fn on_thumb(&mut self, window: &str) -> app::Task<Msg> {
        app::Task::batch([
            lift(self.popups.thumb_changed(window), Msg::Popups),
            lift(self.menu.thumb_changed(window), Msg::Menu),
            lift(self.panels.thumb_changed(window), Msg::Panels),
            lift(self.switcher.thumb_changed(window), Msg::Switcher),
        ])
    }

    fn popups_update(&mut self, message: HostMsg) -> app::Task<Msg> {
        lift(
            cosmic::Application::update(&mut self.popups, message),
            Msg::Popups,
        )
    }

    fn menu_update(&mut self, message: start_menu::Message) -> app::Task<Msg> {
        lift(
            cosmic::Application::update(&mut self.menu, message),
            Msg::Menu,
        )
    }

    fn switcher_update(&mut self, message: switcher::Msg) -> app::Task<Msg> {
        lift(
            cosmic::Application::update(&mut self.switcher, message),
            Msg::Switcher,
        )
    }

    fn panels_update(&mut self, message: panels::Message) -> app::Task<Msg> {
        lift(
            cosmic::Application::update(&mut self.panels, message),
            Msg::Panels,
        )
    }

    /// A panel to show or hide, on the output the asking connection said it is on.
    fn panel_request(
        &mut self,
        conn: ConnId,
        which: PanelWhich,
        action: PanelAction,
    ) -> app::Task<Msg> {
        let Some(output) = self.outputs.get(&conn.0).cloned() else {
            tracing::warn!("connection {} sent a panel command without a Hello", conn.0);
            return app::Task::none();
        };
        lift(self.panels.request(which, action, output), Msg::Panels)
    }

    /// `owner` opened: every other overlay goes away at once, whichever part it is.
    fn dismiss_others(&mut self, owner: Overlay) -> app::Task<Msg> {
        let mut tasks = Vec::new();
        if owner != Overlay::Start {
            tasks.push(self.menu_update(start_menu::Message::Hide));
        }
        if owner != Overlay::Taskbar {
            // Whatever each applet's connection has open (a context menu closes now; a preview
            // follows its own rule for the pointer).
            let conns: Vec<(u32, String)> = self
                .outputs
                .iter()
                .map(|(conn, output)| (*conn, output.clone()))
                .collect();
            for (conn, output) in conns {
                tasks.push(self.popups_update(HostMsg::Cmd {
                    conn,
                    seq: u64::MAX,
                    output,
                    cmd: PopupCmd::Dismiss,
                }));
            }
        }
        if owner != Overlay::Central {
            // The panels are the shell's own: closed here, like the rest.
            tasks.push(lift(
                self.panels
                    .request(PanelWhich::Central, PanelAction::Close, String::new()),
                Msg::Panels,
            ));
        }
        app::Task::batch(tasks)
    }
}

impl cosmic::Application for Shell {
    type Message = Msg;
    type Executor = cosmic::SingleThreadExecutor;
    type Flags = ();
    const APP_ID: &'static str = super::APP_ID;

    fn init(mut core: app::Core, _flags: ()) -> (Self, app::Task<Msg>) {
        // The runtime takes the look of every surface from this core and this app's `style()`,
        // not from the parts': this is what the standalone popups host had (frosted like an
        // applet's popup, see-through background). Not an empty set: that would turn the blur off.
        apply_look(&mut core);
        let popups = TaskbarPopups::hosted(core.clone());
        // What the menu kept in its older homes, once, before it reads its own settings.
        start_menu::migrate();
        // From here on an overlay that opens only announces itself, to this shell.
        overlay::serve_locally();
        let menu = StartMenu::hosted(core.clone());
        let panels = Panels::hosted(core.clone());
        let switcher = SwitcherApp::hosted(core.clone());
        // What the panels do once, in the background, after starting.
        let startup = lift(panels.startup(), Msg::Panels);
        // The window map of this login, if the last shell left one: read once, here.
        let (map_file, map) = MapFile::open();
        let homes = Homes::new(map, &map_file.key);
        // The services create the shared state, which the menu's prewarm reads: after them.
        let services = services::start_all();
        // The menu reads its apps and recent files now, off the UI thread, so its first opening
        // does not wait for them (once; nothing repeats).
        let warm_menu = lift(StartMenu::prewarm(), Msg::Menu);
        // The anchor surface opens before any popup, so the clipboard binds to it.
        let (anchor, open_anchor) = anchor::Anchor::start();
        (
            Self {
                core,
                anchor,
                server: None,
                popups,
                menu,
                panels,
                switcher,
                // The services of the shell, under the supervisor (started above).
                services,
                outputs: HashMap::new(),
                homes,
                map_file,
                bar: BarFeed::new(),
                latency: latency::Recorder::default(),
                stamps: measure::Stamps::default(),
                sim: simulate::Sim::default(),
                held: held::Held::new(),
            },
            app::Task::batch([
                open_anchor,
                cosmic::task::message(Msg::Ready),
                startup,
                warm_menu,
                // Once: the GPUs a launch can pick from. A task, not a supervised service.
                app::Task::perform(gpus::dual_gpus(), |found| {
                    cosmic::Action::App(Msg::Gpus(found))
                }),
            ]),
        )
    }

    fn core(&self) -> &app::Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut app::Core {
        &mut self.core
    }

    fn style(&self) -> Option<cosmic::iced::theme::Style> {
        Some(cosmic::applet::style())
    }

    fn update(&mut self, message: Msg) -> app::Task<Msg> {
        match message {
            Msg::Ready => sd_notify::ready(),
            Msg::Beat => {
                sd_notify::beat();
                self.publish_counts();
            }
            Msg::Server(event) => return self.on_server_measured(event),
            Msg::Anchor(event) => return self.anchor.update(event, Instant::now()),
            Msg::Popups(message) => return self.on_popups_measured(message),
            Msg::Menu(message) => return self.on_menu_measured(message),
            Msg::Panels(message) => return self.panels_update(message),
            Msg::Switcher(message) => return self.switcher_update(message),
            Msg::DismissOthers(owner) => return self.dismiss_others(owner),
            Msg::Windows(snapshot) => {
                // The service published: it is up, so what was held goes to it first.
                self.flush_held();
                let task = self.on_windows(snapshot);
                return app::Task::batch([task, self.retry_held()]);
            }
            Msg::Thumb(window) => return self.on_thumb(&window),
            Msg::SaveMap => self.save_map_due(),
            Msg::RetryHeld => {
                self.held.disarm();
                self.flush_held();
                return self.retry_held();
            }
            Msg::Apps(index) => {
                self.bar.set_apps(index);
                return self.bar_refresh();
            }
            Msg::Pinned(pinned) => {
                self.bar.set_pinned(pinned);
                return self.bar_refresh();
            }
            Msg::Badge(update) => {
                self.bar.badge(update);
                return self.bar_refresh();
            }
            Msg::Filter(filter) => {
                self.sim.filter = filter;
                self.bar.set_filter(filter);
                return self.bar_refresh();
            }
            Msg::Icon { name, px, icon } => {
                self.bar.icon_ready(name, px, icon);
                return self.bar_refresh();
            }
            Msg::Gpus(found) => self.bar.set_gpus(found),
        }
        app::Task::none()
    }

    // These change the core without a message: the parts follow at once.
    fn system_theme_update(
        &mut self,
        _keys: &[&'static str],
        _theme: &cosmic::cosmic_theme::Theme,
    ) -> app::Task<Msg> {
        self.popups.adopt_core(&self.core);
        self.menu.adopt_core(&self.core);
        self.panels.adopt_core(&self.core);
        self.switcher.adopt_core(&self.core);
        app::Task::none()
    }

    fn system_theme_mode_update(
        &mut self,
        _keys: &[&'static str],
        _mode: &cosmic::cosmic_theme::ThemeMode,
    ) -> app::Task<Msg> {
        self.popups.adopt_core(&self.core);
        self.menu.adopt_core(&self.core);
        self.panels.adopt_core(&self.core);
        self.switcher.adopt_core(&self.core);
        app::Task::none()
    }

    fn subscription(&self) -> Subscription<Msg> {
        // The shell's own time subscriptions come from `timers()` and from nothing else.
        let beats: Vec<Subscription<Msg>> = self
            .timers()
            .into_iter()
            .map(|timer| match timer {
                // Under systemd's watchdog only: the beat, from this loop.
                Timer::Watchdog => match sd_notify::period() {
                    Some(period) => cosmic::iced::time::every(period).map(|_| Msg::Beat),
                    None => Subscription::none(),
                },
                // The parts' timers come from their own subscriptions; the shell has no other.
                other => {
                    tracing::error!(?other, "the shell asked for a timer it does not own");
                    Subscription::none()
                }
            })
            .collect();
        Subscription::batch([
            Subscription::batch(beats),
            server::subscription().map(Msg::Server),
            anchor::subscription().map(Msg::Anchor),
            cosmic::Application::subscription(&self.popups).map(Msg::Popups),
            cosmic::Application::subscription(&self.menu).map(Msg::Menu),
            cosmic::Application::subscription(&self.panels).map(Msg::Panels),
            cosmic::Application::subscription(&self.switcher).map(Msg::Switcher),
            overlay::announcements().map(Msg::DismissOthers),
            windows_feed(),
            thumb_feed(),
            apps_feed(),
            pinned_feed(),
            // The apps' badges come straight from D-Bus, in this subscription (badges.rs has no
            // service of its own).
            badges::subscription().map(Msg::Badge),
            // The bar's own setting of which windows it shows.
            self.core
                .watch_config::<AppListConfig>(bar_config::APP_ID)
                .map(|update| {
                    for why in update.errors {
                        tracing::error!(why = why.to_string(), "error watching the bar's config");
                    }
                    Msg::Filter(taskbar::filter_of(update.config.filter_top_levels))
                }),
        ])
    }

    fn view(&self) -> Element<'_, Msg> {
        widget::text("").into()
    }

    fn view_window(&self, id: window::Id) -> Element<'_, Msg> {
        if self.popups.owns(id) {
            return cosmic::Application::view_window(&self.popups, id).map(Msg::Popups);
        }
        if self.menu.owns(id) {
            return cosmic::Application::view_window(&self.menu, id).map(Msg::Menu);
        }
        if self.panels.owns(id) {
            return cosmic::Application::view_window(&self.panels, id).map(Msg::Panels);
        }
        if self.switcher.owns(id) {
            return cosmic::Application::view_window(&self.switcher, id).map(Msg::Switcher);
        }
        widget::text("").into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_start_command_is_the_menus_own_message() {
        assert!(matches!(
            start_message(StartAction::Toggle),
            start_menu::Message::Toggle
        ));
        assert!(matches!(
            start_message(StartAction::Tools),
            start_menu::Message::Tools
        ));
        assert!(matches!(
            start_message(StartAction::Close),
            start_menu::Message::Hide
        ));
    }

    #[test]
    fn only_the_applets_set_the_session_environment() {
        assert!(!adopts_session_env(Client::Ctl));
        for client in [Client::Taskbar, Client::Start, Client::Corner, Client::Monitor] {
            assert!(adopts_session_env(client), "{client:?}");
        }
    }
}

#[cfg(test)]
mod timers {
    use super::*;

    #[test]
    fn the_idle_shell_only_beats_for_the_watchdog() {
        assert_eq!(own_timers(), vec![Timer::Watchdog]);
    }
}
