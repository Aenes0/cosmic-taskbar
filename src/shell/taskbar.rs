// SPDX-License-Identifier: GPL-3.0-only

//! The glue of the taskbar's feed: what the shell keeps per applet connection (output, icon size,
//! the last bar it sent), when a bar is built and published, which icons still have to be
//! rasterized, and what the bar's commands (window, launch, pin) turn into. No I/O here except
//! the two async helpers at the end; everything else is pure, so the shell's UI thread never waits.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

use super::apps::{AppEntry, AppIndex};
use super::badges::{BadgeUpdate, Badges};
use super::feed::taskbar::{BarState, Filter, Ids, build};
use super::icons::{self, IconRef};
use super::pinned::{Edit, Pinned};
use super::proto::{Client, LaunchRequest, PinAction, Topic, WindowAction};
use super::server::ConnId;
use super::state;
use super::windows::{Cmd, Snapshot, Win};
use crate::bar::config::ToplevelFilter;
use crate::shared::gpus::Gpu;
use crate::shared::spawn;

/// The icon size used for a connection until its first `Geometry` says the real one.
pub const DEFAULT_ICON_PX: u16 = 32;

/// How long a window raised from this bar still counts as "ours": a click on its button from
/// another output's bar minimizes it instead of raising it again (the bar's `ACTIVATE_GRACE`).
const RAISE_GRACE: Duration = Duration::from_secs(8);

/// How long a launch waits for the compositor's activation token; without it the program starts
/// all the same.
const TOKEN_WAIT: Duration = Duration::from_secs(1);

/// What the shell keeps of one taskbar connection.
struct Conn {
    output: String,
    icon_px: u16,
    /// Whether it asked for `Topic::Bar`.
    subscribed: bool,
    /// The last bar built for it (sent or about to be): a build that equals it is not sent.
    last: Option<BarState>,
    /// The window this connection raised last, and when.
    raised: Option<(String, Instant)>,
}

/// A bar to hand to one connection.
#[derive(Debug, Clone, PartialEq)]
pub struct Publication {
    pub conn: ConnId,
    pub rev: u64,
    pub state: BarState,
}

/// What a rebuild asks of the shell: bars to send and icons to rasterize (name, size).
#[derive(Debug, Default)]
pub struct Refresh {
    pub publish: Vec<Publication>,
    pub icons: Vec<(String, u16)>,
}

/// What a launch needs, decided from the app index (pure; the starting itself is [`launch`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub app_id: String,
    pub exec: String,
    pub terminal: bool,
    /// The environment of the GPU chosen (empty without a dual-GPU machine).
    pub gpu_env: Vec<(String, String)>,
}

/// Why a launch request does nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchError {
    NoEntry,
    NoExec,
    UnknownAction,
}

impl std::fmt::Display for LaunchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NoEntry => "no desktop entry for the app",
            Self::NoExec => "the desktop entry has nothing to run",
            Self::UnknownAction => "the desktop entry has no such action",
        })
    }
}

/// The bar's state in the shell: the inputs of `build` and everything per connection.
pub struct BarFeed {
    conns: HashMap<ConnId, Conn>,
    ids: Ids,
    rev: u64,
    snapshot: Arc<Snapshot>,
    apps: AppIndex,
    pinned: Pinned,
    badges: Badges,
    filter: Filter,
    gpus: Option<Vec<Gpu>>,
    /// Rasterized icons by (icon name, size); `None` is an icon that could not be drawn, and it is
    /// not asked for again.
    icon_cache: HashMap<(String, u16), Option<IconRef>>,
    /// Icons asked for and not back yet.
    icons_pending: HashSet<(String, u16)>,
}

/// The bar's `filter_top_levels` setting as `build` takes it: unset shows every window.
pub fn filter_of(setting: Option<ToplevelFilter>) -> Filter {
    match setting {
        None => Filter::All,
        Some(ToplevelFilter::ActiveWorkspace) => Filter::ActiveWorkspace,
        Some(ToplevelFilter::ConfiguredOutput) => Filter::ConfiguredOutput,
    }
}

/// The edit the pinned service applies for a pin command of the bar.
pub fn pin_edit(action: PinAction) -> Edit {
    match action {
        PinAction::PinBar(id) => Edit::PinBar(id),
        PinAction::UnpinBar(id) => Edit::UnpinBar(id),
        PinAction::ReorderBar(ids) => Edit::ReorderBar(ids),
    }
}

/// Whether a click on the button of `win` from the bar of `conn_output` minimizes it: the window is
/// the active one, or this connection raised it less than [`RAISE_GRACE`] ago and it is still
/// shown on another output (the rule of the bar's `should_minimize`).
pub fn should_minimize(
    win: &Win,
    conn_output: &str,
    raised_by_this_conn: Option<&(String, Instant)>,
    now: Instant,
) -> bool {
    if win.active {
        return true;
    }
    let Some((window, at)) = raised_by_this_conn else {
        return false;
    };
    let on_this_output = win.outputs.iter().any(|name| name == conn_output);
    *window == win.id
        && now.saturating_duration_since(*at) < RAISE_GRACE
        && !on_this_output
        && !win.minimized
}

/// The GPU a launch uses: `wanted` when it exists, else the one the entry prefers, else the first.
/// `None` when the machine has no GPU list (no dual-GPU switching).
fn gpu_for<'a>(
    entry: &AppEntry,
    gpus: Option<&'a [Gpu]>,
    wanted: Option<usize>,
) -> Option<&'a Gpu> {
    let gpus = gpus?;
    let at = wanted.filter(|at| *at < gpus.len()).unwrap_or_else(|| {
        gpus.iter()
            .position(|gpu| gpu.default ^ entry.prefers_discrete_gpu)
            .unwrap_or(0)
    });
    gpus.get(at)
}

/// Pure: the entry, the command, the GPU and its environment a launch request means.
/// `action` names one of the entry's actions (its `name`, or its `exec` as written); an action
/// that the entry does not have launches nothing. The GPU is the one asked for when it exists,
/// else the one the entry prefers (`default ^ PrefersNonDefaultGPU`, as the bar does), else the
/// first; none without a dual-GPU machine.
pub fn resolve_launch(
    apps: &AppIndex,
    gpus: Option<&[Gpu]>,
    req: &LaunchRequest,
) -> Result<Resolved, LaunchError> {
    let entry = apps
        .by_id(&req.app_id)
        .or_else(|| apps.for_window(&req.app_id))
        .ok_or(LaunchError::NoEntry)?;
    let exec = match &req.action {
        Some(wanted) => entry
            .actions
            .iter()
            .find(|action| action.name == *wanted)
            .or_else(|| entry.actions.iter().find(|action| action.exec == *wanted))
            .map(|action| action.exec.clone())
            .ok_or(LaunchError::UnknownAction)?,
        None => entry.exec.clone().ok_or(LaunchError::NoExec)?,
    };
    // The GPU's variables in a fixed order: the same launch always has the same environment.
    let mut gpu_env: Vec<(String, String)> = gpu_for(entry, gpus, req.gpu)
        .map(|gpu| {
            gpu.environment
                .iter()
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect()
        })
        .unwrap_or_default();
    gpu_env.sort();
    Ok(Resolved {
        app_id: entry.id.clone(),
        exec,
        terminal: entry.terminal,
        gpu_env,
    })
}

/// What a launched program is told: the activation token (twice, as the bar does), then the GPU's.
pub fn launch_env(token: Option<&str>, gpu_env: &[(String, String)]) -> Vec<(String, String)> {
    let mut env = Vec::new();
    if let Some(token) = token {
        env.push(("XDG_ACTIVATION_TOKEN".to_owned(), token.to_owned()));
        env.push(("DESKTOP_STARTUP_ID".to_owned(), token.to_owned()));
    }
    env.extend(gpu_env.iter().cloned());
    env
}

impl BarFeed {
    pub fn new() -> Self {
        Self {
            conns: HashMap::new(),
            ids: Ids::default(),
            rev: 0,
            snapshot: Arc::new(Snapshot::default()),
            apps: AppIndex::default(),
            pinned: Pinned::default(),
            badges: Badges::default(),
            filter: filter_of(None),
            gpus: None,
            icon_cache: HashMap::new(),
            icons_pending: HashSet::new(),
        }
    }

    /// A connection said `Hello`: only taskbars get a bar. A connection that is already known
    /// keeps its state and only changes output.
    pub fn connected(&mut self, conn: ConnId, client: Client, output: &str) {
        if client != Client::Taskbar {
            return;
        }
        match self.conns.get_mut(&conn) {
            Some(known) => known.output = output.to_owned(),
            None => {
                self.conns.insert(
                    conn,
                    Conn {
                        output: output.to_owned(),
                        icon_px: DEFAULT_ICON_PX,
                        subscribed: false,
                        last: None,
                        raised: None,
                    },
                );
            }
        }
    }

    pub fn gone(&mut self, conn: ConnId) {
        self.conns.remove(&conn);
    }

    /// The topics the connection now wants (a `Subscribe` replaces the set).
    pub fn subscribe(&mut self, conn: ConnId, topics: &[Topic]) {
        if let Some(known) = self.conns.get_mut(&conn) {
            known.subscribed = topics.contains(&Topic::Bar);
        }
    }

    /// The icon size the connection draws at.
    pub fn geometry(&mut self, conn: ConnId, icon_px: u16) {
        if let Some(known) = self.conns.get_mut(&conn) {
            known.icon_px = icon_px;
        }
    }

    /// A new window snapshot. An app whose window is active has been looked at: its attention
    /// flag goes (the bar's `badges.seen`).
    pub fn set_snapshot(&mut self, snapshot: Arc<Snapshot>) {
        for win in snapshot.windows.iter().filter(|win| win.active) {
            let app = self
                .apps
                .for_window(&win.app_id)
                .map_or(win.app_id.as_str(), |entry| entry.id.as_str());
            self.badges.seen(app);
        }
        self.snapshot = snapshot;
    }

    pub fn set_apps(&mut self, apps: AppIndex) {
        self.apps = apps;
    }

    pub fn set_pinned(&mut self, pinned: Pinned) {
        self.pinned = pinned;
    }

    pub fn badge(&mut self, update: BadgeUpdate) {
        self.badges.update(update);
    }

    pub fn set_filter(&mut self, filter: Filter) {
        self.filter = filter;
    }

    pub fn set_gpus(&mut self, gpus: Option<Vec<Gpu>>) {
        self.gpus = gpus;
    }

    /// An icon came back from the rasterizer (`None`: it cannot be drawn).
    pub fn icon_ready(&mut self, name: String, px: u16, icon: Option<IconRef>) {
        let key = (name, px);
        self.icons_pending.remove(&key);
        self.icon_cache.insert(key, icon);
    }

    /// Builds the bar of every subscribed connection; the ones that differ from what that
    /// connection was last given come back to be sent, and the icons that are neither known nor
    /// on their way come back to be rasterized (each once).
    pub fn refresh(&mut self) -> Refresh {
        let mut refresh = Refresh::default();
        let mut subscribed: Vec<ConnId> = self
            .conns
            .iter()
            .filter(|(_, conn)| conn.subscribed)
            .map(|(id, _)| *id)
            .collect();
        subscribed.sort_by_key(|id| id.0);
        for id in subscribed {
            let Some((output, px)) = self
                .conns
                .get(&id)
                .map(|conn| (conn.output.clone(), conn.icon_px))
            else {
                continue;
            };
            let mut state = build(
                &self.snapshot,
                &self.apps,
                &self.pinned.bar,
                &self.badges,
                &output,
                self.filter,
                px,
                &mut self.ids,
            );
            for item in &mut state.items {
                let key = (item.icon_name.clone(), px);
                match self.icon_cache.get(&key) {
                    Some(icon) => item.icon = icon.clone(),
                    None => {
                        if self.icons_pending.insert(key.clone()) {
                            refresh.icons.push(key);
                        }
                    }
                }
            }
            let Some(conn) = self.conns.get_mut(&id) else {
                continue;
            };
            if conn.last.as_ref() == Some(&state) {
                continue;
            }
            conn.last = Some(state.clone());
            self.rev += 1;
            refresh.publish.push(Publication {
                conn: id,
                rev: self.rev,
                state,
            });
        }
        refresh
    }

    /// What a window command of `conn` is for the windows' service. A toggle decides here
    /// (see [`should_minimize`]) and remembers what it raised.
    pub fn window_cmd(&mut self, conn: ConnId, action: WindowAction, now: Instant) -> Cmd {
        match action {
            WindowAction::Activate(id) => Cmd::Activate(id),
            WindowAction::Minimize(id) => Cmd::Minimize(id),
            WindowAction::Close(id) => Cmd::Close(id),
            WindowAction::CloseMany(ids) => Cmd::CloseMany(ids),
            WindowAction::Toggle(id) => {
                let known = self.conns.get_mut(&conn);
                let output = known.as_ref().map_or("", |conn| conn.output.as_str());
                let raised = known.as_ref().and_then(|conn| conn.raised.as_ref());
                let win = self.snapshot.windows.iter().find(|win| win.id == id);
                if win.is_none() {
                    tracing::debug!("toggle of window {id}, which is not in the snapshot: raised");
                }
                if win.is_some_and(|win| should_minimize(win, output, raised, now)) {
                    return Cmd::Minimize(id);
                }
                if let Some(known) = known {
                    known.raised = Some((id.clone(), now));
                }
                Cmd::Activate(id)
            }
        }
    }

    pub fn launch(&self, req: &LaunchRequest) -> Result<Resolved, LaunchError> {
        resolve_launch(&self.apps, self.gpus.as_deref(), req)
    }
}

/// Rasterizes an icon off the UI thread; `None` when it cannot be drawn.
pub async fn rasterize(name: String, px: u16) -> Option<IconRef> {
    blocking_icon(move || icons::ensure(&name, px)).await
}

/// Runs the icon work on the blocking pool. It parses an icon file from disk, so a panic in it (or
/// the job failing otherwise) is said and there is no icon: it never goes further.
async fn blocking_icon(work: impl FnOnce() -> Option<IconRef> + Send + 'static) -> Option<IconRef> {
    match tokio::task::spawn_blocking(|| super::supervisor::contain(work)).await {
        Ok(Ok(icon)) => icon,
        Ok(Err(why)) => {
            tracing::warn!("the icon job panicked: {why}");
            None
        }
        Err(err) => {
            tracing::warn!("the icon job failed: {err}");
            None
        }
    }
}

/// The compositor's activation token for a launch, asked of the windows' service; `None` when the
/// service is down, does not answer within [`TOKEN_WAIT`] or has none.
async fn activation_token() -> Option<String> {
    let (reply, answer) = oneshot::channel();
    let app_id = super::APP_ID.to_owned();
    if !state::get().win_cmds.send(Cmd::Token { app_id, reply }) {
        return None;
    }
    tokio::time::timeout(TOKEN_WAIT, answer).await.ok()?.ok()?
}

/// Starts a resolved launch: asks the compositor for an activation token (a second at most), then
/// runs the command in a scope of its own. Everything awaits; nothing blocks.
pub async fn launch(resolved: Resolved) {
    let token = activation_token().await;
    let env = launch_env(token.as_deref(), &resolved.gpu_env);
    spawn::desktop_exec(resolved.exec, env, Some(resolved.app_id), resolved.terminal).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bar::popups::proto::MenuAction;
    use crate::shell::outputs;
    use std::path::PathBuf;

    #[test]
    fn a_panic_rasterizing_an_icon_gives_no_icon() {
        assert!(crate::shell::supervisor::survives_with_hook(
            "shell::taskbar::tests::a_panic_rasterizing_an_icon_gives_no_icon",
            || {
                let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();

                let icon = runtime.block_on(blocking_icon(|| panic!("injected: the rasterizer falls")));

                assert!(icon.is_none(), "a panic is an icon that could not be drawn");
                assert!(
                    runtime.block_on(blocking_icon(|| None)).is_none(),
                    "the next job runs as usual"
                );
            }
        ));
    }

    fn entry(id: &str, prefers_discrete: bool) -> AppEntry {
        AppEntry {
            id: id.to_owned(),
            name: id.to_uppercase(),
            icon: format!("{id}-icon"),
            exec: Some(format!("{id} %U")),
            terminal: id == "term",
            actions: vec![MenuAction {
                name: "New window".to_owned(),
                exec: format!("{id} --new"),
                icon: None,
            }],
            wm_class: None,
            path: PathBuf::from(format!("/usr/share/applications/{id}.desktop")),
            prefers_discrete_gpu: prefers_discrete,
        }
    }

    fn index() -> AppIndex {
        let mut noexec = entry("noexec", false);
        noexec.exec = None;
        AppIndex {
            rev: 1,
            entries: Arc::new(vec![
                entry("files", false),
                entry("browser", false),
                entry("game", true),
                entry("term", false),
                noexec,
            ]),
        }
    }

    fn gpu(name: &str, default: bool) -> Gpu {
        Gpu {
            name: name.to_owned(),
            environment: HashMap::from([(format!("{name}_VAR"), "1".to_owned())]),
            default,
            discrete: !default,
        }
    }

    /// An integrated GPU (the default) first, a discrete one second.
    fn dual() -> Vec<Gpu> {
        vec![gpu("igpu", true), gpu("dgpu", false)]
    }

    fn request(app: &str, action: Option<&str>, gpu: Option<usize>) -> LaunchRequest {
        LaunchRequest {
            app_id: app.to_owned(),
            action: action.map(str::to_owned),
            gpu,
        }
    }

    fn win(id: &str, app_id: &str, output: &str) -> Win {
        Win {
            id: id.to_owned(),
            app_id: app_id.to_owned(),
            title: format!("title of {id}"),
            active: false,
            minimized: false,
            outputs: vec![output.to_owned()],
            workspaces: vec!["1".to_owned()],
            on_active_workspace: true,
        }
    }

    fn snapshot(wins: Vec<Win>) -> Arc<Snapshot> {
        Arc::new(Snapshot {
            rev: 1,
            windows: wins,
            outputs: vec![
                crate::shell::windows::Out {
                    id: outputs::identity("DP-1", "", "", None),
                    logical_size: Some((1920, 1080)),
                },
                crate::shell::windows::Out {
                    id: outputs::identity("DP-2", "", "", None),
                    logical_size: Some((1920, 1080)),
                },
            ],
            tiling: None,
        })
    }

    /// A feed that knows the apps, has "files" pinned and a browser window on DP-1.
    fn feed() -> BarFeed {
        let mut feed = BarFeed::new();
        feed.set_apps(index());
        feed.set_pinned(Pinned {
            bar: vec!["files".to_owned()],
            menu: Vec::new(),
        });
        feed.set_snapshot(snapshot(vec![win("w1", "browser", "DP-1")]));
        feed
    }

    /// A connection that said Hello as a taskbar of `output` and subscribed to the bar.
    fn taskbar(feed: &mut BarFeed, conn: u32, output: &str) {
        feed.connected(ConnId(conn), Client::Taskbar, output);
        feed.subscribe(ConnId(conn), &[Topic::Bar]);
    }

    fn conns_of(refresh: &Refresh) -> Vec<u32> {
        refresh.publish.iter().map(|p| p.conn.0).collect()
    }

    fn app_ids(state: &BarState) -> Vec<&str> {
        state.items.iter().map(|i| i.app_id.as_str()).collect()
    }

    // ---- filter_of ----

    #[test]
    fn the_bars_setting_maps_to_the_feeds_filter() {
        assert_eq!(filter_of(None), Filter::All);
        assert_eq!(
            filter_of(Some(ToplevelFilter::ActiveWorkspace)),
            Filter::ActiveWorkspace
        );
        assert_eq!(
            filter_of(Some(ToplevelFilter::ConfiguredOutput)),
            Filter::ConfiguredOutput
        );
    }

    // ---- should_minimize ----

    fn raised(window: &str, at: Instant) -> (String, Instant) {
        (window.to_owned(), at)
    }

    #[test]
    fn the_active_window_is_minimized_by_a_click() {
        let mut active = win("w1", "browser", "DP-1");
        active.active = true;
        assert!(should_minimize(&active, "DP-1", None, Instant::now()));
    }

    #[test]
    fn a_window_this_bar_raised_on_another_output_a_moment_ago_is_minimized() {
        let t0 = Instant::now();
        let on_other = win("w1", "browser", "DP-2");
        let by_me = raised("w1", t0);
        assert!(should_minimize(
            &on_other,
            "DP-1",
            Some(&by_me),
            t0 + Duration::from_secs(3)
        ));
    }

    #[test]
    fn a_window_raised_eight_seconds_ago_or_more_is_raised_again() {
        let t0 = Instant::now();
        let on_other = win("w1", "browser", "DP-2");
        let by_me = raised("w1", t0);
        assert!(!should_minimize(
            &on_other,
            "DP-1",
            Some(&by_me),
            t0 + Duration::from_secs(8)
        ));
        assert!(!should_minimize(
            &on_other,
            "DP-1",
            Some(&by_me),
            t0 + Duration::from_secs(30)
        ));
    }

    #[test]
    fn a_window_raised_here_on_this_very_output_is_not_minimized_by_the_grace() {
        let t0 = Instant::now();
        let here = win("w1", "browser", "DP-1");
        let by_me = raised("w1", t0);
        assert!(!should_minimize(
            &here,
            "DP-1",
            Some(&by_me),
            t0 + Duration::from_secs(1)
        ));
    }

    #[test]
    fn a_minimized_window_or_another_one_is_not_minimized_by_the_grace() {
        let t0 = Instant::now();
        let now = t0 + Duration::from_secs(1);
        let mut minimized = win("w1", "browser", "DP-2");
        minimized.minimized = true;
        assert!(!should_minimize(
            &minimized,
            "DP-1",
            Some(&raised("w1", t0)),
            now
        ));
        // What this bar raised was another window.
        let other = win("w2", "editor", "DP-2");
        assert!(!should_minimize(
            &other,
            "DP-1",
            Some(&raised("w1", t0)),
            now
        ));
        assert!(!should_minimize(&other, "DP-1", None, now));
    }

    // ---- window commands ----

    #[test]
    fn a_toggle_raises_then_minimizes_from_the_bar_that_raised_it_and_raises_again_after_the_grace()
    {
        let mut feed = feed();
        feed.set_snapshot(snapshot(vec![win("w1", "browser", "DP-2")]));
        taskbar(&mut feed, 1, "DP-1");
        taskbar(&mut feed, 2, "DP-2");
        let t0 = Instant::now();
        let toggle = || WindowAction::Toggle("w1".to_owned());

        assert!(matches!(
            feed.window_cmd(ConnId(1), toggle(), t0),
            Cmd::Activate(id) if id == "w1"
        ));
        assert!(matches!(
            feed.window_cmd(ConnId(1), toggle(), t0 + Duration::from_secs(3)),
            Cmd::Minimize(id) if id == "w1"
        ));
        // Another bar did not raise it: it raises.
        assert!(matches!(
            feed.window_cmd(ConnId(2), toggle(), t0 + Duration::from_secs(3)),
            Cmd::Activate(id) if id == "w1"
        ));
        // Past the grace the first bar raises it again.
        assert!(matches!(
            feed.window_cmd(ConnId(1), toggle(), t0 + Duration::from_secs(9)),
            Cmd::Activate(id) if id == "w1"
        ));
    }

    #[test]
    fn a_toggle_of_the_active_window_minimizes_and_of_an_unknown_one_raises() {
        let mut feed = feed();
        let mut active = win("w1", "browser", "DP-1");
        active.active = true;
        feed.set_snapshot(snapshot(vec![active]));
        taskbar(&mut feed, 1, "DP-1");
        let now = Instant::now();
        assert!(matches!(
            feed.window_cmd(ConnId(1), WindowAction::Toggle("w1".into()), now),
            Cmd::Minimize(id) if id == "w1"
        ));
        assert!(matches!(
            feed.window_cmd(ConnId(1), WindowAction::Toggle("gone".into()), now),
            Cmd::Activate(id) if id == "gone"
        ));
    }

    #[test]
    fn the_other_window_actions_go_straight_to_the_service() {
        let mut feed = feed();
        let now = Instant::now();
        let conn = ConnId(1);
        assert!(matches!(
            feed.window_cmd(conn, WindowAction::Activate("a".into()), now),
            Cmd::Activate(id) if id == "a"
        ));
        assert!(matches!(
            feed.window_cmd(conn, WindowAction::Minimize("b".into()), now),
            Cmd::Minimize(id) if id == "b"
        ));
        assert!(matches!(
            feed.window_cmd(conn, WindowAction::Close("c".into()), now),
            Cmd::Close(id) if id == "c"
        ));
        assert!(matches!(
            feed.window_cmd(conn, WindowAction::CloseMany(vec!["d".into(), "e".into()]), now),
            Cmd::CloseMany(ids) if ids == ["d", "e"]
        ));
    }

    // ---- launch ----

    #[test]
    fn a_launch_runs_the_entrys_command_by_id_or_by_the_windows_app_id() {
        let apps = index();
        let by_id = resolve_launch(&apps, None, &request("files", None, None)).unwrap();
        assert_eq!(
            by_id,
            Resolved {
                app_id: "files".into(),
                exec: "files %U".into(),
                terminal: false,
                gpu_env: Vec::new(),
            }
        );
        // The case differs from the entry's: the window's rules find it, and the entry's id is used.
        let by_window = resolve_launch(&apps, None, &request("FILES", None, None)).unwrap();
        assert_eq!(by_window.app_id, "files");
        // The terminal flag is the entry's.
        assert!(
            resolve_launch(&apps, None, &request("term", None, None))
                .unwrap()
                .terminal
        );
    }

    #[test]
    fn a_launch_with_an_action_runs_that_action_by_name_or_by_exec() {
        let apps = index();
        let by_name =
            resolve_launch(&apps, None, &request("files", Some("New window"), None)).unwrap();
        assert_eq!(by_name.exec, "files --new");
        let by_exec =
            resolve_launch(&apps, None, &request("files", Some("files --new"), None)).unwrap();
        assert_eq!(by_exec.exec, "files --new");
        assert_eq!(
            resolve_launch(&apps, None, &request("files", Some("Nope"), None)),
            Err(LaunchError::UnknownAction),
            "an action the entry lacks must not start the plain app"
        );
    }

    #[test]
    fn a_launch_without_entry_or_command_does_nothing() {
        let apps = index();
        assert_eq!(
            resolve_launch(&apps, None, &request("ghost", None, None)),
            Err(LaunchError::NoEntry)
        );
        assert_eq!(
            resolve_launch(&apps, None, &request("noexec", None, None)),
            Err(LaunchError::NoExec)
        );
    }

    #[test]
    fn an_explicit_gpu_wins_and_its_environment_is_the_launchs() {
        let apps = index();
        let gpus = dual();
        let r = resolve_launch(&apps, Some(&gpus), &request("files", None, Some(1))).unwrap();
        assert_eq!(r.gpu_env, [("dgpu_VAR".to_owned(), "1".to_owned())]);
        let r = resolve_launch(&apps, Some(&gpus), &request("game", None, Some(0))).unwrap();
        assert_eq!(r.gpu_env, [("igpu_VAR".to_owned(), "1".to_owned())]);
    }

    #[test]
    fn without_an_explicit_gpu_the_entrys_preference_decides() {
        let apps = index();
        let gpus = dual();
        // Does not prefer the discrete one: the default GPU.
        let plain = resolve_launch(&apps, Some(&gpus), &request("files", None, None)).unwrap();
        assert_eq!(plain.gpu_env, [("igpu_VAR".to_owned(), "1".to_owned())]);
        // PrefersNonDefaultGPU: the other one.
        let game = resolve_launch(&apps, Some(&gpus), &request("game", None, None)).unwrap();
        assert_eq!(game.gpu_env, [("dgpu_VAR".to_owned(), "1".to_owned())]);
    }

    #[test]
    fn an_explicit_gpu_that_does_not_exist_falls_back_to_the_preference() {
        let apps = index();
        let gpus = dual();
        let r = resolve_launch(&apps, Some(&gpus), &request("game", None, Some(7))).unwrap();
        assert_eq!(r.gpu_env, [("dgpu_VAR".to_owned(), "1".to_owned())]);
    }

    #[test]
    fn without_a_dual_gpu_machine_no_gpu_environment_is_added() {
        let apps = index();
        let r = resolve_launch(&apps, None, &request("game", None, Some(1))).unwrap();
        assert!(r.gpu_env.is_empty());
    }

    #[test]
    fn the_launch_environment_is_the_token_twice_then_the_gpus() {
        let gpu_env = vec![("DRI_PRIME".to_owned(), "1".to_owned())];
        assert_eq!(
            launch_env(Some("tok"), &gpu_env),
            [
                ("XDG_ACTIVATION_TOKEN".to_owned(), "tok".to_owned()),
                ("DESKTOP_STARTUP_ID".to_owned(), "tok".to_owned()),
                ("DRI_PRIME".to_owned(), "1".to_owned()),
            ]
        );
        assert_eq!(launch_env(None, &[]), []);
    }

    // ---- pin ----

    #[test]
    fn a_pin_command_is_the_matching_edit() {
        assert_eq!(
            pin_edit(PinAction::PinBar("a".into())),
            Edit::PinBar("a".into())
        );
        assert_eq!(
            pin_edit(PinAction::UnpinBar("a".into())),
            Edit::UnpinBar("a".into())
        );
        assert_eq!(
            pin_edit(PinAction::ReorderBar(vec!["b".into(), "a".into()])),
            Edit::ReorderBar(vec!["b".into(), "a".into()])
        );
    }

    // ---- publication ----

    #[test]
    fn only_taskbar_connections_that_subscribed_to_the_bar_get_it() {
        let mut feed = feed();
        taskbar(&mut feed, 1, "DP-1");
        // Said Hello as a taskbar but never subscribed.
        feed.connected(ConnId(2), Client::Taskbar, "DP-2");
        // Subscribed, but to something else.
        feed.connected(ConnId(3), Client::Taskbar, "DP-1");
        feed.subscribe(ConnId(3), &[Topic::Sensors]);
        // Another kind of applet that subscribed to the bar.
        feed.connected(ConnId(4), Client::Start, "DP-1");
        feed.subscribe(ConnId(4), &[Topic::Bar]);

        let refresh = feed.refresh();
        assert_eq!(conns_of(&refresh), [1]);
        let state = &refresh.publish[0].state;
        assert_eq!(app_ids(state), ["files", "browser"]);
    }

    #[test]
    fn an_identical_second_build_is_not_sent() {
        let mut feed = feed();
        taskbar(&mut feed, 1, "DP-1");
        assert_eq!(feed.refresh().publish.len(), 1);
        assert!(feed.refresh().publish.is_empty());
        // A snapshot that changes nothing the bar shows (another rev) is not sent either.
        feed.set_snapshot(snapshot(vec![win("w1", "browser", "DP-1")]));
        assert!(feed.refresh().publish.is_empty());
    }

    #[test]
    fn revisions_grow_with_every_bar_sent() {
        let mut feed = feed();
        taskbar(&mut feed, 1, "DP-1");
        taskbar(&mut feed, 2, "DP-1");
        let first = feed.refresh();
        assert_eq!(first.publish.len(), 2);
        feed.set_snapshot(snapshot(vec![]));
        let second = feed.refresh();
        let revs: Vec<u64> = first
            .publish
            .iter()
            .chain(&second.publish)
            .map(|p| p.rev)
            .collect();
        assert!(revs.windows(2).all(|w| w[0] < w[1]), "{revs:?}");
    }

    #[test]
    fn a_change_of_windows_apps_pins_or_badges_is_sent_to_every_subscriber() {
        let mut feed = feed();
        taskbar(&mut feed, 1, "DP-1");
        taskbar(&mut feed, 2, "DP-2");
        feed.refresh();

        feed.set_snapshot(snapshot(vec![
            win("w1", "browser", "DP-1"),
            win("w2", "game", "DP-1"),
        ]));
        assert_eq!(conns_of(&feed.refresh()), [1, 2], "windows");

        feed.set_pinned(Pinned {
            bar: vec!["files".into(), "term".into()],
            menu: Vec::new(),
        });
        assert_eq!(conns_of(&feed.refresh()), [1, 2], "pinned");

        feed.badge(BadgeUpdate::for_test("browser", 3, 0.0, false));
        let refresh = feed.refresh();
        assert_eq!(conns_of(&refresh), [1, 2], "badge");
        let browser = refresh.publish[0]
            .state
            .items
            .iter()
            .find(|i| i.app_id == "browser")
            .unwrap();
        assert_eq!(browser.count, Some(3));

        feed.set_apps(AppIndex {
            rev: 2,
            entries: Arc::new(vec![entry("files", false)]),
        });
        assert_eq!(conns_of(&feed.refresh()), [1, 2], "apps");

        feed.set_filter(Filter::ConfiguredOutput);
        assert_eq!(
            conns_of(&feed.refresh()),
            [2],
            "filter: DP-1 keeps all its windows"
        );
    }

    #[test]
    fn each_connection_gets_the_bar_of_its_own_output() {
        let mut feed = feed();
        feed.set_snapshot(snapshot(vec![
            win("w1", "browser", "DP-1"),
            win("w2", "game", "DP-2"),
        ]));
        feed.set_filter(Filter::ConfiguredOutput);
        taskbar(&mut feed, 1, "DP-1");
        taskbar(&mut feed, 2, "DP-2");
        let refresh = feed.refresh();
        assert_eq!(app_ids(&refresh.publish[0].state), ["files", "browser"]);
        assert_eq!(app_ids(&refresh.publish[1].state), ["files", "game"]);
    }

    #[test]
    fn a_new_output_or_a_new_icon_size_sends_the_bar_again() {
        let mut feed = feed();
        feed.set_filter(Filter::ConfiguredOutput);
        taskbar(&mut feed, 1, "DP-1");
        assert_eq!(feed.refresh().publish.len(), 1);

        // The same connection announced on another output: the browser window is not there.
        feed.connected(ConnId(1), Client::Taskbar, "DP-2");
        let refresh = feed.refresh();
        assert_eq!(conns_of(&refresh), [1]);
        assert_eq!(app_ids(&refresh.publish[0].state), ["files"]);

        // A bigger icon: the same items, but the icon asked for is another one, so it is built
        // again; nothing differs in the bar until that icon arrives.
        feed.geometry(ConnId(1), 48);
        let refresh = feed.refresh();
        assert!(refresh.publish.is_empty());
        assert!(refresh.icons.contains(&("files-icon".to_owned(), 48)));
        feed.icon_ready(
            "files-icon".into(),
            48,
            Some(IconRef {
                path: "/run/icons/files-48.cti".into(),
                px: 48,
            }),
        );
        let refresh = feed.refresh();
        assert_eq!(conns_of(&refresh), [1]);
        assert_eq!(
            refresh.publish[0].state.items[0]
                .icon
                .as_ref()
                .map(|i| i.px),
            Some(48)
        );
    }

    #[test]
    fn a_connection_that_is_gone_gets_nothing_more() {
        let mut feed = feed();
        taskbar(&mut feed, 1, "DP-1");
        taskbar(&mut feed, 2, "DP-1");
        feed.refresh();
        feed.gone(ConnId(1));
        feed.set_snapshot(snapshot(vec![]));
        assert_eq!(conns_of(&feed.refresh()), [2]);
    }

    #[test]
    fn a_subscription_that_comes_later_is_handed_the_bar_at_once() {
        let mut feed = feed();
        feed.connected(ConnId(1), Client::Taskbar, "DP-1");
        assert!(feed.refresh().publish.is_empty());
        feed.subscribe(ConnId(1), &[Topic::Bar]);
        assert_eq!(conns_of(&feed.refresh()), [1]);
    }

    #[test]
    fn a_window_that_is_looked_at_clears_its_apps_attention() {
        let mut feed = feed();
        feed.badge(BadgeUpdate::for_test("browser", 0, 0.0, true));
        taskbar(&mut feed, 1, "DP-1");
        let first = feed.refresh();
        let urgent = |p: &Publication| {
            p.state
                .items
                .iter()
                .find(|i| i.app_id == "browser")
                .unwrap()
                .urgent
        };
        assert!(urgent(&first.publish[0]));

        let mut active = win("w1", "browser", "DP-1");
        active.active = true;
        feed.set_snapshot(snapshot(vec![active]));
        let second = feed.refresh();
        assert!(!urgent(&second.publish[0]), "the attention flag stayed");
    }

    // ---- icons ----

    #[test]
    fn each_icon_is_asked_for_once_even_for_two_connections() {
        let mut feed = feed();
        taskbar(&mut feed, 1, "DP-1");
        taskbar(&mut feed, 2, "DP-2");
        let mut asked = feed.refresh().icons;
        asked.sort();
        assert_eq!(
            asked,
            [
                ("browser-icon".to_owned(), 32),
                ("files-icon".to_owned(), 32)
            ]
        );
        // Still pending: another build asks for nothing.
        feed.set_snapshot(snapshot(vec![]));
        assert!(feed.refresh().icons.is_empty());
    }

    #[test]
    fn an_icon_that_arrives_is_in_the_bar_and_sends_it_again() {
        let mut feed = feed();
        taskbar(&mut feed, 1, "DP-1");
        let first = feed.refresh();
        assert!(
            first.publish[0]
                .state
                .items
                .iter()
                .all(|i| i.icon.is_none())
        );

        let icon = IconRef {
            path: "/run/icons/browser.cti".into(),
            px: 32,
        };
        feed.icon_ready("browser-icon".into(), 32, Some(icon.clone()));
        let second = feed.refresh();
        assert_eq!(conns_of(&second), [1]);
        let items = &second.publish[0].state.items;
        let browser = items.iter().find(|i| i.app_id == "browser").unwrap();
        let files = items.iter().find(|i| i.app_id == "files").unwrap();
        assert_eq!(browser.icon.as_ref(), Some(&icon));
        assert!(files.icon.is_none(), "only the icon that arrived is filled");
    }

    #[test]
    fn an_icon_that_cannot_be_drawn_is_not_asked_for_again() {
        let mut feed = feed();
        taskbar(&mut feed, 1, "DP-1");
        assert!(!feed.refresh().icons.is_empty());
        feed.icon_ready("browser-icon".into(), 32, None);
        feed.icon_ready("files-icon".into(), 32, None);
        feed.set_snapshot(snapshot(vec![win("w9", "browser", "DP-1")]));
        let refresh = feed.refresh();
        assert!(refresh.icons.is_empty(), "{:?}", refresh.icons);
        // Nothing changed in the bar's items for the connection: no icon, no new bar... except
        // the window that changed.
        assert_eq!(conns_of(&refresh), [1]);
    }
}
