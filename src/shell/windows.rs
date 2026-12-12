// SPDX-License-Identifier: GPL-3.0-only

//! The one Wayland worker of the shell: toplevel info and manager, ext-workspace, outputs, seat,
//! activation and capture on a single connection. It publishes the window list as a [`Snapshot`],
//! executes [`Cmd`]s, and runs the single-workspace guardian (`guardian.rs` decides, this
//! executes).

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cosmic::cctk::{
    self,
    cosmic_protocols::{
        toplevel_info::v1::client::zcosmic_toplevel_handle_v1::{self, ZcosmicToplevelHandleV1},
        toplevel_management::v1::client::zcosmic_toplevel_manager_v1,
        workspace::v2::client::zcosmic_workspace_handle_v2::TilingState,
    },
    sctk::{
        self,
        activation::{ActivationHandler, ActivationState, RequestData, RequestDataExt},
        output::{OutputHandler, OutputState},
        reexports::{calloop, calloop_wayland_source::WaylandSource},
        registry::{ProvidesRegistryState, RegistryState},
        seat::{Capability, SeatHandler, SeatState},
    },
    toplevel_info::{ToplevelInfo, ToplevelInfoHandler, ToplevelInfoState},
    toplevel_management::{ToplevelManagerHandler, ToplevelManagerState},
    wayland_client::{
        Connection, Proxy, QueueHandle, WEnum,
        backend::WaylandError,
        globals::registry_queue_init,
        protocol::{wl_output::WlOutput, wl_seat::WlSeat, wl_surface::WlSurface},
    },
    wayland_protocols::ext::{
        foreign_toplevel_list::v1::client::ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1,
        workspace::v1::client::ext_workspace_handle_v1::{self, ExtWorkspaceHandleV1},
    },
    workspace::{Workspace, WorkspaceGroup, WorkspaceHandler, WorkspaceState},
};
use tokio::sync::{oneshot, watch};

use crate::shared::capture::{self, CaptureState, CaptureWorker, start_worker};
use crate::shell::desktop::{self, DeskWin, DesktopLists, DesktopStep, Op};
use crate::shell::guardian::{self, ActiveTarget, RESCUE_SETTLE};
use crate::shell::outputs::{self, OutputId};
use crate::shell::supervisor::Stop;

/// Largest side (in pixels) of a window thumbnail.
const THUMB_MAX: u32 = 480;
/// How often the loop looks at the stop request while nothing happens.
const STOP_POLL: Duration = Duration::from_millis(250);
/// A window raised from another output's bar this recently is not minimized by `Toggle`.
const ACTIVATE_GRACE: Duration = Duration::from_secs(8);
/// `move_to_ext_workspace` needs this version of the toplevel manager.
const MOVE_VERSION: u32 = 4;

type Qh = QueueHandle<Worker>;
type Foreign = ExtForeignToplevelHandleV1;
type Thumb = Arc<dyn Fn(String, Option<image::RgbaImage>) + Send + Sync>;

#[derive(Debug, Clone, PartialEq)]
pub struct Win {
    pub id: String,
    pub app_id: String,
    pub title: String,
    pub active: bool,
    pub minimized: bool,
    pub outputs: Vec<String>,
    pub workspaces: Vec<String>,
    pub on_active_workspace: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Out {
    pub id: OutputId,
    pub logical_size: Option<(i32, i32)>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Snapshot {
    pub rev: u64,
    pub windows: Vec<Win>,
    pub outputs: Vec<Out>,
    /// The active workspace's tiling, for the Central.
    pub tiling: Option<bool>,
}

#[derive(Debug)]
pub enum Cmd {
    Activate(String),
    Toggle(String),
    Minimize(String),
    Close(String),
    CloseMany(Vec<String>),
    MinimizeAll,
    RestoreHidden,
    /// "Show desktop" on one output only; `desktop.rs` decides, the worker executes.
    Desktop { output: String, step: DesktopStep },
    SetTiling(bool),
    MoveToOutput { window: String, output: String },
    Capture(Vec<String>),
    Token { app_id: String, reply: oneshot::Sender<Option<String>> },
    Ignore { window: String, until: Instant },
}

/// Where commands go: the running service's channel, or nowhere between restarts.
#[derive(Clone, Default)]
pub struct CmdTx(Arc<Mutex<Option<calloop::channel::Sender<Cmd>>>>);

impl CmdTx {
    /// False while the service is between restarts (or just went away).
    pub fn send(&self, cmd: Cmd) -> bool {
        let slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        slot.as_ref().is_some_and(|tx| tx.send(cmd).is_ok())
    }

    fn set(&self, tx: Option<calloop::channel::Sender<Cmd>>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = tx;
    }
}

/// Which window `Toggle` minimizes instead of raising: the active one, unless it was raised from
/// another output's bar less than ACTIVATE_GRACE (8 s) ago.
pub fn toggle_minimizes(active: bool, raised_elsewhere_at: Option<Instant>, now: Instant) -> bool {
    active
        && raised_elsewhere_at.is_none_or(|at| now.saturating_duration_since(at) >= ACTIVATE_GRACE)
}

/// Whether `/sys/class/drm/<entry>` is the connector `name` (`card1-DP-1` is `DP-1`).
fn connector_matches(entry: &str, name: &str) -> bool {
    entry
        .strip_prefix("card")
        .and_then(|rest| rest.split_once('-'))
        .is_some_and(|(card, connector)| {
            !card.is_empty() && card.chars().all(|c| c.is_ascii_digit()) && connector == name
        })
}

/// Serial number from the connector's EDID in sysfs (the wl_output does not carry it).
fn read_edid_serial(name: &str) -> Option<String> {
    let entry = std::fs::read_dir("/sys/class/drm")
        .ok()?
        .filter_map(Result::ok)
        .find(|e| connector_matches(&e.file_name().to_string_lossy(), name))?;
    outputs::parse_edid_serial(&std::fs::read(entry.path().join("edid")).ok()?)
}

fn active_in<'a>(state: &'a WorkspaceState, group: &WorkspaceGroup) -> Option<&'a Workspace> {
    group
        .workspaces
        .iter()
        .filter_map(|h| state.workspace_info(h))
        .find(|w| w.state.contains(ext_workspace_handle_v1::State::Active))
}

/// Answers a token request through its oneshot once the compositor hands the token over.
struct TokenData {
    data: RequestData,
    reply: Mutex<Option<oneshot::Sender<Option<String>>>>,
}

impl RequestDataExt for TokenData {
    fn app_id(&self) -> Option<&str> {
        self.data.app_id()
    }
    fn seat_and_serial(&self) -> Option<(&WlSeat, u32)> {
        self.data.seat_and_serial()
    }
    fn surface(&self) -> Option<&WlSurface> {
        self.data.surface()
    }
}

struct Worker {
    conn: Connection,
    qh: Qh,
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    workspace_state: WorkspaceState,
    info: ToplevelInfoState,
    manager: ToplevelManagerState,
    activation: Option<ActivationState>,
    /// Read by the capture handlers of `delegate_capture!`.
    capture: CaptureState,
    worker: Option<CaptureWorker>,
    thumb: Thumb,
    snapshots: watch::Sender<Arc<Snapshot>>,
    /// EDID serial per output, read once when the output is known.
    serials: HashMap<WlOutput, Option<String>>,
    ignore: HashMap<String, Instant>,
    hidden: Vec<String>,
    /// What each output's "show desktop" hid, per output.
    desktop: DesktopLists,
    last_rescued: HashMap<String, Instant>,
    rescue_due: Option<Instant>,
    dirty: bool,
    /// The first error a handler met; the loop turns it into the service's `Err`.
    failure: Option<String>,
}

impl Worker {
    fn flush(&mut self) {
        // WouldBlock: the buffer is full, the wayland source flushes the rest on its next turn.
        if let Err(e) = self.conn.flush() {
            if !matches!(&e, WaylandError::Io(io) if io.kind() == ErrorKind::WouldBlock) {
                self.failure.get_or_insert(format!("wayland flush: {e}"));
            }
        }
    }

    fn schedule_rescue(&mut self, reset: bool) {
        if reset {
            self.rescue_due = None;
        }
        self.rescue_due.get_or_insert(Instant::now() + RESCUE_SETTLE);
    }

    fn out_name(&self, output: &WlOutput) -> Option<String> {
        self.output_state.info(output).and_then(|i| i.name)
    }

    fn cache_serial(&mut self, output: &WlOutput) {
        if let (false, Some(name)) = (self.serials.contains_key(output), self.out_name(output)) {
            self.serials.insert(output.clone(), read_edid_serial(&name));
        }
    }

    fn toplevel(&self, id: &str) -> Option<&ToplevelInfo> {
        self.info.toplevels().find(|t| t.identifier == id)
    }

    fn cosmic_handle(&self, id: &str) -> Option<ZcosmicToplevelHandleV1> {
        self.toplevel(id)?.cosmic_toplevel.clone()
    }

    fn can_move(&self) -> bool {
        self.manager.manager.version() >= MOVE_VERSION
    }

    /// Moves every window that sits only on inactive workspaces to an active one.
    fn enforce(&mut self) {
        if !self.can_move() {
            return;
        }
        let now = Instant::now();
        self.ignore.retain(|_, until| now < *until);
        let live: HashSet<ExtWorkspaceHandleV1> = self
            .workspace_state
            .workspaces()
            .map(|w| w.handle.clone())
            .collect();
        let mut owned = Vec::new();
        for group in self.workspace_state.workspace_groups() {
            let Some(ws) = active_in(&self.workspace_state, group) else {
                continue;
            };
            for output in &group.outputs {
                let info = self.output_state.info(output);
                let (name, size) = info.map_or((None, None), |i| (i.name, i.logical_size));
                let group_ws = group.workspaces.clone();
                owned.push((ws.handle.clone(), output.clone(), name, size, group_ws));
            }
        }
        let targets: Vec<ActiveTarget<'_, ExtWorkspaceHandleV1, WlOutput>> = owned
            .iter()
            .map(|(ws, out, name, size, group_ws)| ActiveTarget {
                workspace: ws.clone(),
                output: out.clone(),
                name: name.as_deref(),
                logical_size: *size,
                group_workspaces: group_ws.clone(),
            })
            .collect();
        let movable: Vec<_> = (self.info.toplevels())
            .filter(|t| t.cosmic_toplevel.is_some())
            .collect();
        let candidates = (movable.iter()).map(|t| (t.identifier.as_str(), &t.workspace, &t.output));
        let (ignore, rescued) = (&self.ignore, &mut self.last_rescued);
        let plan = guardian::plan(candidates, &live, &targets, ignore, rescued, now);
        for (window, target) in &plan {
            let t = movable[*window];
            let (target_ws, target_output, target_name, _, _) = &owned[*target];
            tracing::info!(
                id = %t.identifier,
                app_id = %t.app_id,
                target_output = ?target_name,
                "single-workspace guardian: moving window out of inactive workspace"
            );
            if let Some(handle) = t.cosmic_toplevel.as_ref() {
                let manager = &self.manager.manager;
                manager.move_to_ext_workspace(handle, target_ws, target_output);
            }
        }
        if !plan.is_empty() {
            self.flush();
        }
    }

    /// The workspace whose tiling the Central shows: the active one of the output that has the
    /// active window, else of the first group that has one.
    fn tiling_workspace(&self) -> Option<&Workspace> {
        use zcosmic_toplevel_handle_v1::State as S;
        let state = &self.workspace_state;
        let outs = self
            .info
            .toplevels()
            .find(|t| t.state.contains(&S::Activated))
            .map(|t| &t.output);
        let by_output = outs.and_then(|outs| {
            state
                .workspace_groups()
                .filter(|g| g.outputs.iter().any(|o| outs.contains(o)))
                .find_map(|g| active_in(state, g))
        });
        by_output.or_else(|| state.workspace_groups().find_map(|g| active_in(state, g)))
    }

    fn windows(&self) -> Vec<Win> {
        use zcosmic_toplevel_handle_v1::State as S;
        let is_active = |w: &&Workspace| w.state.contains(ext_workspace_handle_v1::State::Active);
        self.info
            .toplevels()
            .map(|t| {
                let mut names: Vec<String> =
                    t.output.iter().filter_map(|o| self.out_name(o)).collect();
                names.sort();
                let areas: Vec<&Workspace> = t
                    .workspace
                    .iter()
                    .filter_map(|h| self.workspace_state.workspace_info(h))
                    .collect();
                let mut workspaces: Vec<String> = areas
                    .iter()
                    .map(|w| w.id.clone().unwrap_or_else(|| w.name.clone()))
                    .collect();
                workspaces.sort();
                Win {
                    id: t.identifier.clone(),
                    app_id: t.app_id.clone(),
                    title: t.title.clone(),
                    active: t.state.contains(&S::Activated),
                    minimized: t.state.contains(&S::Minimized),
                    outputs: names,
                    workspaces,
                    on_active_workspace: areas.iter().any(is_active),
                }
            })
            .collect()
    }

    fn outs(&self) -> Vec<Out> {
        let mut outs: Vec<Out> = self
            .output_state
            .outputs()
            .filter_map(|o| {
                let info = self.output_state.info(&o)?;
                let name = info.name.as_deref()?;
                let serial = self.serials.get(&o).and_then(|s| s.as_deref());
                Some(Out {
                    id: outputs::identity(name, &info.make, &info.model, serial),
                    logical_size: info.logical_size,
                })
            })
            .collect();
        outs.sort_by(|a, b| a.id.name.cmp(&b.id.name));
        outs
    }

    /// Publishes the state when it differs from the last one published.
    fn report(&mut self) {
        if !std::mem::take(&mut self.dirty) {
            return;
        }
        let windows = self.windows();
        let outputs = self.outs();
        let tiling = self
            .tiling_workspace()
            .and_then(|w| w.tiling)
            .map(|t| matches!(t, WEnum::Value(TilingState::TilingEnabled)));
        self.snapshots.send_if_modified(|cur| {
            if cur.windows == windows && cur.outputs == outputs && cur.tiling == tiling {
                return false;
            }
            let rev = cur.rev + 1;
            *cur = Arc::new(Snapshot {
                rev,
                windows,
                outputs,
                tiling,
            });
            true
        });
    }

    fn activate(&self, handle: &ZcosmicToplevelHandleV1) {
        self.manager.manager.unset_minimized(handle);
        if let Some(seat) = self.seat_state.seats().next() {
            self.manager.manager.activate(handle, &seat);
        }
    }

    fn set_tiling(&mut self, tiling: bool) {
        let Some(handle) = self
            .tiling_workspace()
            .and_then(|w| w.cosmic_handle.clone())
        else {
            return;
        };
        handle.set_tiling_state(match tiling {
            true => TilingState::TilingEnabled,
            false => TilingState::FloatingOnly,
        });
        if let Ok(manager) = self.workspace_state.workspace_manager().get() {
            manager.commit();
        }
    }

    /// Hands the window to the active workspace of `output`; the guardian leaves it alone after.
    fn move_to_output(&mut self, window: &str, output: &str) {
        let Some(handle) = self.cosmic_handle(window).filter(|_| self.can_move()) else {
            return;
        };
        let named = |o: &WlOutput| self.out_name(o).as_deref() == Some(output);
        let found = self.output_state.outputs().find(named);
        let Some(target) = found else { return };
        let state = &self.workspace_state;
        let area = state
            .workspace_groups()
            .filter(|g| g.outputs.contains(&target))
            .find_map(|g| active_in(state, g))
            .map(|w| w.handle.clone());
        let Some(area) = area else { return };
        let manager = &self.manager.manager;
        manager.move_to_ext_workspace(&handle, &area, &target);
        let until = Instant::now() + outputs::GUARD_IGNORE;
        self.ignore.insert(window.to_string(), until);
    }

    fn token(&self, app_id: String, reply: oneshot::Sender<Option<String>>) {
        let Some(activation) = self.activation.as_ref() else {
            let _ = reply.send(None);
            return;
        };
        let seat_and_serial = self.seat_state.seats().next().map(|seat| (seat, 0));
        let data = RequestData {
            app_id: Some(app_id),
            seat_and_serial,
            surface: None,
        };
        let reply = Mutex::new(Some(reply));
        activation.request_token_with_data(&self.qh, TokenData { data, reply });
    }

    fn close(&self, ids: &[String]) {
        for handle in ids.iter().filter_map(|id| self.cosmic_handle(id)) {
            self.manager.manager.close(&handle);
        }
    }

    /// Hides every visible window, remembering which (the active one last) for `restore_hidden`;
    /// with none visible the earlier list stays.
    fn minimize_all(&mut self) {
        use zcosmic_toplevel_handle_v1::State as S;
        let shown: Vec<_> = (self.info.toplevels())
            .filter(|t| !t.state.contains(&S::Minimized) && t.cosmic_toplevel.is_some())
            .map(|t| (t.identifier.clone(), t.state.contains(&S::Activated)))
            .collect();
        if shown.is_empty() {
            return;
        }
        self.hidden = desktop::hide_order(shown);
        for handle in self.hidden.iter().filter_map(|id| self.cosmic_handle(id)) {
            self.manager.manager.set_minimized(&handle);
        }
    }

    fn restore_hidden(&mut self) {
        let hidden = std::mem::take(&mut self.hidden);
        for handle in hidden.iter().filter_map(|id| self.cosmic_handle(id)) {
            self.manager.manager.unset_minimized(&handle);
        }
    }

    /// One step of "show desktop" on `output`: the windows as they are now go to `desktop.rs`,
    /// and its operations are sent in order.
    fn desktop_step(&mut self, output: &str, step: DesktopStep) {
        use zcosmic_toplevel_handle_v1::State as S;
        let wins: Vec<DeskWin> = (self.info.toplevels())
            .filter(|t| t.cosmic_toplevel.is_some())
            .map(|t| DeskWin {
                id: t.identifier.clone(),
                outputs: t.output.iter().filter_map(|o| self.out_name(o)).collect(),
                minimized: t.state.contains(&S::Minimized),
                active: t.state.contains(&S::Activated),
            })
            .collect();
        for op in self.desktop.apply(output, step, &wins) {
            let (id, hide) = match op {
                Op::Minimize(id) => (id, true),
                Op::Unminimize(id) => (id, false),
            };
            let Some(handle) = self.cosmic_handle(&id) else { continue };
            match hide {
                true => self.manager.manager.set_minimized(&handle),
                false => self.manager.manager.unset_minimized(&handle),
            }
        }
    }

    fn capture_all(&self, ids: Vec<String>) {
        for id in ids {
            let foreign = self.toplevel(&id).map(|t| t.foreign_toplevel.clone());
            match &self.worker {
                Some(worker) => worker.request(id, foreign),
                None => (self.thumb)(id, None),
            }
        }
    }

    fn toggle(&self, id: &str) {
        use zcosmic_toplevel_handle_v1::State as S;
        let Some(handle) = self.cosmic_handle(id) else {
            return;
        };
        let active = self
            .toplevel(id)
            .is_some_and(|t| t.state.contains(&S::Activated));
        if toggle_minimizes(active, None, Instant::now()) {
            self.manager.manager.set_minimized(&handle);
        } else {
            self.activate(&handle);
        }
    }

    fn handle_cmd(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Activate(id) => (self.cosmic_handle(&id).iter()).for_each(|h| self.activate(h)),
            Cmd::Toggle(id) => self.toggle(&id),
            Cmd::Minimize(id) => {
                (self.cosmic_handle(&id).iter()).for_each(|h| self.manager.manager.set_minimized(h))
            }
            Cmd::Close(id) => self.close(&[id]),
            Cmd::CloseMany(ids) => self.close(&ids),
            Cmd::MinimizeAll => self.minimize_all(),
            Cmd::RestoreHidden => self.restore_hidden(),
            Cmd::Desktop { output, step } => self.desktop_step(&output, step),
            Cmd::SetTiling(tiling) => self.set_tiling(tiling),
            Cmd::MoveToOutput { window, output } => self.move_to_output(&window, &output),
            Cmd::Capture(ids) => self.capture_all(ids),
            Cmd::Token { app_id, reply } => self.token(app_id, reply),
            Cmd::Ignore { window, until } => drop(self.ignore.insert(window, until)),
        }
        self.flush();
    }
}

/// The one Wayland worker of the shell (toplevel info and manager, ext-workspace, outputs, seat,
/// activation, capture). Publishes a Snapshot when something changed — `watch` keeps only the
/// newest, so a slow UI never blocks this loop. Returns Err on any dispatch or flush error (the
/// supervisor reconnects) and Ok once `stop` asks for it. Thumbnails go to `thumb`.
pub fn service(
    stop: Stop,
    snapshots: watch::Sender<Arc<Snapshot>>,
    cmds: CmdTx,
    thumb: impl Fn(String, Option<image::RgbaImage>) + Send + Sync + 'static,
) -> Result<(), String> {
    // A panic leaves a sender whose receiver is gone: `send` reports false for it.
    let result = run(&stop, snapshots, &cmds, Arc::new(thumb));
    cmds.set(None);
    result
}

fn run(
    stop: &Stop,
    snapshots: watch::Sender<Arc<Snapshot>>,
    cmds: &CmdTx,
    thumb: Thumb,
) -> Result<(), String> {
    // Always a fresh connection: the privileged socket fd cannot be reused across restarts.
    let conn = Connection::connect_to_env().map_err(|e| {
        crate::shell::wl_health::report(false);
        format!("wayland connect: {e}")
    })?;
    let (globals, mut event_queue) = registry_queue_init(&conn).map_err(|e| {
        crate::shell::wl_health::report(false);
        format!("wayland registry: {e}")
    })?;
    let qh = event_queue.handle();
    let registry_state = RegistryState::new(&globals);
    let info = ToplevelInfoState::try_new(&registry_state, &qh).ok_or("no toplevel info")?;
    let manager =
        ToplevelManagerState::try_new(&registry_state, &qh).ok_or("no toplevel manager")?;
    let mut state = Worker {
        conn: conn.clone(),
        qh: qh.clone(),
        seat_state: SeatState::new(&globals, &qh),
        output_state: OutputState::new(&globals, &qh),
        workspace_state: WorkspaceState::new(&registry_state, &qh),
        activation: ActivationState::bind::<Worker>(&globals, &qh).ok(),
        capture: CaptureState::new(&globals, &qh),
        worker: None,
        thumb: thumb.clone(),
        registry_state,
        info,
        manager,
        snapshots,
        serials: HashMap::new(),
        ignore: HashMap::new(),
        hidden: Vec::new(),
        desktop: DesktopLists::default(),
        last_rescued: HashMap::new(),
        rescue_due: None,
        dirty: true,
        failure: None,
    };
    state.worker = state.capture.data(&conn, &qh).map(|data| {
        let done = move |id: String, image: Option<image::RgbaImage>| thumb(id, image);
        start_worker(data, THUMB_MAX, |_: &String| true, done)
    });
    // Outputs, workspaces and toplevels arrive in waves: have them before the first report.
    for _ in 0..2 {
        event_queue
            .roundtrip(&mut state)
            .map_err(|e| format!("wayland roundtrip: {e}"))?;
    }
    crate::shell::wl_health::report(true);
    let mut event_loop =
        calloop::EventLoop::<Worker>::try_new().map_err(|e| format!("event loop: {e}"))?;
    WaylandSource::new(conn, event_queue)
        .insert(event_loop.handle())
        .map_err(|e| format!("wayland source: {}", e.error))?;
    let (tx, rx) = calloop::channel::channel::<Cmd>();
    event_loop
        .handle()
        .insert_source(rx, |event, (), state| {
            if let calloop::channel::Event::Msg(cmd) = event {
                state.handle_cmd(cmd);
            }
        })
        .map_err(|e| format!("command channel: {}", e.error))?;
    cmds.set(Some(tx));

    while !stop.requested() {
        let wait = state.rescue_due.map_or(STOP_POLL, |due| {
            due.saturating_duration_since(Instant::now()).min(STOP_POLL)
        });
        event_loop
            .dispatch(wait, &mut state)
            .map_err(|e| format!("wayland dispatch: {e}"))?;
        if state.rescue_due.is_some_and(|due| Instant::now() >= due) {
            state.rescue_due = None;
            state.enforce();
        }
        state.report();
        if let Some(failure) = state.failure.take() {
            return Err(failure);
        }
    }
    Ok(())
}

impl ProvidesRegistryState for Worker {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    sctk::registry_handlers![SeatState, OutputState];
}

impl SeatHandler for Worker {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }
    fn new_seat(&mut self, _: &Connection, _: &Qh, _: WlSeat) {}
    fn new_capability(&mut self, _: &Connection, _: &Qh, _: WlSeat, _: Capability) {}
    fn remove_capability(&mut self, _: &Connection, _: &Qh, _: WlSeat, _: Capability) {}
    fn remove_seat(&mut self, _: &Connection, _: &Qh, _: WlSeat) {}
}

impl OutputHandler for Worker {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &Qh, output: WlOutput) {
        self.cache_serial(&output);
        self.dirty = true;
        self.schedule_rescue(true);
    }
    fn update_output(&mut self, _: &Connection, _: &Qh, output: WlOutput) {
        self.cache_serial(&output);
        self.dirty = true;
    }
    fn output_destroyed(&mut self, _: &Connection, _: &Qh, output: WlOutput) {
        self.serials.remove(&output);
        self.dirty = true;
        self.schedule_rescue(true);
    }
}

impl WorkspaceHandler for Worker {
    fn workspace_state(&mut self) -> &mut WorkspaceState {
        &mut self.workspace_state
    }
    fn done(&mut self) {
        self.dirty = true;
        self.schedule_rescue(true);
    }
}

impl ToplevelInfoHandler for Worker {
    fn toplevel_info_state(&mut self) -> &mut ToplevelInfoState {
        &mut self.info
    }
    fn new_toplevel(&mut self, _: &Connection, _: &Qh, _: &Foreign) {
        self.dirty = true;
        self.schedule_rescue(false);
    }
    fn update_toplevel(&mut self, _: &Connection, _: &Qh, _: &Foreign) {
        self.dirty = true;
        self.schedule_rescue(false);
    }
    fn toplevel_closed(&mut self, _: &Connection, _: &Qh, _: &Foreign) {
        self.dirty = true;
    }
}

impl ToplevelManagerHandler for Worker {
    fn toplevel_manager_state(&mut self) -> &mut ToplevelManagerState {
        &mut self.manager
    }
    fn capabilities(
        &mut self,
        _: &Connection,
        _: &Qh,
        _: Vec<WEnum<zcosmic_toplevel_manager_v1::ZcosmicToplelevelManagementCapabilitiesV1>>,
    ) {
    }
}

impl ActivationHandler for Worker {
    type RequestData = TokenData;
    fn new_token(&mut self, token: String, data: &TokenData) {
        let reply = data.reply.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(reply) = reply {
            let _ = reply.send(Some(token));
        }
    }
}

cctk::delegate_toplevel_info!(Worker);
cctk::delegate_toplevel_manager!(Worker);
cctk::delegate_workspace!(Worker);
capture::delegate_capture!(Worker);
sctk::delegate_seat!(Worker);
sctk::delegate_output!(Worker);
sctk::delegate_registry!(Worker);
sctk::delegate_activation!(Worker, TokenData);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_active_window_minimizes_unless_it_was_just_raised_from_another_bar() {
        let now = Instant::now() + Duration::from_secs(60);
        assert!(toggle_minimizes(true, None, now));
        assert!(!toggle_minimizes(false, None, now));
        assert!(!toggle_minimizes(true, Some(now - Duration::from_secs(3)), now));
        assert!(toggle_minimizes(true, Some(now - Duration::from_secs(9)), now));
    }

    #[test]
    fn a_command_sent_between_restarts_is_reported_not_lost_in_silence() {
        assert!(!CmdTx::default().send(Cmd::MinimizeAll));
    }

    #[test]
    fn a_command_reaches_the_running_service_and_not_one_that_ended() {
        let (tx, rx) = calloop::channel::channel::<Cmd>();
        let cmds = CmdTx::default();
        cmds.set(Some(tx));
        assert!(cmds.send(Cmd::MinimizeAll));
        drop(rx);
        assert!(!cmds.send(Cmd::MinimizeAll), "its receiver is gone");
        cmds.set(None);
        assert!(!cmds.send(Cmd::MinimizeAll));
    }

    #[test]
    fn a_drm_entry_is_matched_by_its_whole_connector_name() {
        assert!(connector_matches("card1-DP-1", "DP-1"));
        assert!(connector_matches("card0-HDMI-A-1", "HDMI-A-1"));
        assert!(!connector_matches("card1-eDP-1", "DP-1"));
        assert!(!connector_matches("card1-DP-10", "DP-1"));
        assert!(!connector_matches("renderD128", "DP-1"));
        assert!(!connector_matches("card1", "DP-1"));
    }
}
