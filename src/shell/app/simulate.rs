// SPDX-License-Identifier: GPL-3.0-only

//! `ctl simular`: the shell does by itself what an applet would ask (hover a preview, open a menu,
//! toggle Start, click a window), so the latency budget can be measured without a pointer. The
//! same `PopupCmd`/`StartAction`/`WindowAction` machinery runs; the shell closes what it opened
//! once the interaction is measured. Only the part from the pointer to the applet is out of reach.

use std::collections::HashMap;
use std::time::Duration;

use cosmic::app;

use super::{Msg, Shell};
use crate::bar::popups::proto::AnchorEdge;
use crate::bar::popups::{HostMsg, PopupCmd};
use crate::shell::badges::Badges;
use crate::shell::feed::taskbar::{BarItem, BarState, Filter, Ids, build};
use crate::shell::latency::Interaction;
use crate::shell::proto::{Client, Hover, MenuRequest, Simulated};
use crate::shell::server::ConnId;
use crate::shell::windows::Cmd;
use crate::shell::{state, taskbar};
use crate::start::menu as start_menu;

/// The connection the simulated popup commands come from (no real connection has this number).
const SIM_CONN: u32 = u32::MAX;
/// Where, along the bar, the simulated icon is.
const SIM_ICON_CENTER: f32 = 200.0;

/// The spec's limits for the p95 of each interaction, in milliseconds.
const PREVIEW_MAX: Duration = Duration::from_millis(150);
const MENU_MAX: Duration = Duration::from_millis(100);
const START_MAX: Duration = Duration::from_millis(120);
const CLICK_MAX: Duration = Duration::from_millis(100);

/// What a simulation leaves open, until the interaction it measures is measured.
#[derive(Clone, Copy)]
enum Open {
    Popups,
    Start,
}

/// What the shell keeps for the simulations.
pub(super) struct Sim {
    /// The kind of applet each connection said it is (`Hello`): only a `Ctl` may simulate.
    pub(super) clients: HashMap<u32, Client>,
    /// The bar's window filter, as the bar itself applies it.
    pub(super) filter: Filter,
    /// The last `seq` given to a simulated popup command.
    seq: u64,
    /// What the last simulation left open, and the interaction whose end closes it.
    open: Option<(Interaction, Open)>,
}

impl Default for Sim {
    fn default() -> Self {
        Self {
            clients: HashMap::new(),
            filter: taskbar::filter_of(None),
            seq: 0,
            open: None,
        }
    }
}

/// The app a simulation acts on: the first item of that output's bar with at least one window (two
/// for Click, so that raising the other one is a real change); `None` when there is none.
pub fn simulation_target(bar: &BarState, need_windows: usize) -> Option<&BarItem> {
    bar.items
        .iter()
        .find(|item| item.windows.len() >= need_windows.max(1))
}

/// Whether the measured p95s meet the spec: Preview <= 150 ms, Menu <= 100 ms, Start <= 120 ms,
/// Click <= 100 ms, lost == 0. Returns the misses, by name; an interaction never measured is one.
pub fn misses(
    preview: Option<Duration>,
    menu: Option<Duration>,
    start: Option<Duration>,
    click: Option<Duration>,
    lost: u64,
) -> Vec<&'static str> {
    let goals = [
        (Interaction::Preview, preview, PREVIEW_MAX),
        (Interaction::Menu, menu, MENU_MAX),
        (Interaction::Start, start, START_MAX),
        (Interaction::Click, click, CLICK_MAX),
    ];
    let mut missed: Vec<&'static str> = goals
        .into_iter()
        .filter(|(_, p95, max)| p95.is_none_or(|p95| p95 > *max))
        .map(|(what, _, _)| what.name())
        .collect();
    if lost > 0 {
        missed.push("perdidos");
    }
    missed
}

/// The hover of the simulated preview over `item`.
fn hover_of(item: &BarItem) -> Hover {
    Hover {
        anchor: AnchorEdge::Bottom,
        icon_center: SIM_ICON_CENTER,
        app_id: item.app_id.clone(),
        icon_name: item.icon_name.clone(),
        window_ids: item.windows.iter().map(|win| win.id.clone()).collect(),
    }
}

/// The context menu of the simulated right click on `item`.
fn menu_of(item: &BarItem) -> MenuRequest {
    MenuRequest {
        anchor: AnchorEdge::Bottom,
        icon_center: SIM_ICON_CENTER,
        app_id: item.app_id.clone(),
        original_app_id: item.original_app_id.clone(),
        app_name: item.name.clone(),
        icon_name: item.icon_name.clone(),
        exec: None,
        terminal: false,
        is_pinned: item.pinned,
        actions: Vec::new(),
        window_ids: item.windows.iter().map(|win| win.id.clone()).collect(),
    }
}

impl Sim {
    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }
}

impl Shell {
    /// Does what `what` says, as an applet's command would, and measures it. Only a `Ctl` may ask;
    /// what an earlier simulation left open (never measured) is closed first.
    pub(super) fn simulate(
        &mut self,
        conn: ConnId,
        sent_us: u64,
        what: Simulated,
    ) -> app::Task<Msg> {
        if self.sim.clients.get(&conn.0) != Some(&Client::Ctl) {
            tracing::warn!(
                "connection {} asked for a simulation but is not the ctl",
                conn.0
            );
            return app::Task::none();
        }
        let closing = self.close_simulated();
        let run = match what {
            Simulated::Start => self.simulate_start(sent_us),
            Simulated::Preview { output } => {
                self.simulate_popup(conn, Interaction::Preview, output, sent_us)
            }
            Simulated::Menu { output } => {
                self.simulate_popup(conn, Interaction::Menu, output, sent_us)
            }
            Simulated::Click { output } => self.simulate_click(conn, output, sent_us),
        };
        app::Task::batch([closing, run])
    }

    /// The bar of `asked` (empty: the screen of `conn`'s Hello), built from the shared state the
    /// way the feed builds it. `None` (and a warning) when no screen is known.
    fn simulated_bar(&self, conn: ConnId, asked: String) -> Option<(String, BarState)> {
        let output = if asked.is_empty() {
            self.outputs.get(&conn.0).cloned().unwrap_or_default()
        } else {
            asked
        };
        if output.is_empty() {
            tracing::warn!("simulation: no output named, and the connection has none");
            return None;
        }
        let shared = state::get();
        let bar = build(
            &shared.windows.borrow(),
            &shared.apps.borrow(),
            &shared.pinned.borrow().bar,
            &Badges::default(),
            &output,
            self.sim.filter,
            0,
            &mut Ids::default(),
        );
        Some((output, bar))
    }

    /// A preview (hover) or a context menu over the first app with a window.
    fn simulate_popup(
        &mut self,
        conn: ConnId,
        what: Interaction,
        asked: String,
        sent_us: u64,
    ) -> app::Task<Msg> {
        let Some((output, bar)) = self.simulated_bar(conn, asked) else {
            return app::Task::none();
        };
        let Some(item) = simulation_target(&bar, 1) else {
            tracing::warn!("simulation: no app with 1 windows on {output}");
            return app::Task::none();
        };
        let cmd = match what {
            Interaction::Preview => PopupCmd::Hover(Some(hover_of(item))),
            _ => PopupCmd::Menu(menu_of(item)),
        };
        self.stamp_popup_cmd(&cmd, sent_us);
        self.sim.open = Some((what, Open::Popups));
        let seq = self.sim.next_seq();
        self.popups_update(HostMsg::Cmd {
            conn: SIM_CONN,
            seq,
            output,
            cmd,
        })
    }

    /// The Start menu, toggled.
    fn simulate_start(&mut self, sent_us: u64) -> app::Task<Msg> {
        self.stamps.start(Interaction::Start, sent_us);
        self.sim.open = Some((Interaction::Start, Open::Start));
        self.menu_update(start_menu::Message::Toggle)
    }

    /// A click on a window of the first app with two, one that is not the active.
    fn simulate_click(&mut self, conn: ConnId, asked: String, sent_us: u64) -> app::Task<Msg> {
        let Some((output, bar)) = self.simulated_bar(conn, asked) else {
            return app::Task::none();
        };
        let Some(item) = simulation_target(&bar, 2) else {
            tracing::warn!("simulation: no app with 2 windows on {output}");
            return app::Task::none();
        };
        let Some(win) = item.windows.iter().find(|win| !win.active) else {
            tracing::warn!("simulation: every window of {} is active", item.app_id);
            return app::Task::none();
        };
        let cmd = Cmd::Activate(win.id.clone());
        self.stamp_click(&cmd, sent_us);
        if !state::get().win_cmds.send(cmd) {
            tracing::warn!("simulated click dropped: the windows' service is down");
        }
        app::Task::none()
    }

    /// Closes what the last simulation left open, at once (a dismissed popup would wait out its
    /// grace; the synthetic connection going away does not).
    fn close_simulated(&mut self) -> app::Task<Msg> {
        match self.sim.open.take() {
            Some((_, Open::Popups)) => self.popups_update(HostMsg::ConnGone(SIM_CONN)),
            Some((_, Open::Start)) => self.menu_update(start_menu::Message::Hide),
            None => app::Task::none(),
        }
    }

    /// `what` was just measured: if a simulation left it open, it is closed.
    pub(super) fn close_simulated_for(&mut self, what: Interaction) -> app::Task<Msg> {
        if self.sim.open.is_some_and(|(open_for, _)| open_for == what) {
            self.close_simulated()
        } else {
            app::Task::none()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::apps::AppIndex;
    use crate::shell::windows::{Snapshot, Win};

    fn ms(n: u64) -> Option<Duration> {
        Some(Duration::from_millis(n))
    }

    /// The windows of `app_id`, `count` of them (the first one active).
    fn wins(app_id: &str, count: usize) -> Vec<Win> {
        (0..count)
            .map(|n| Win {
                id: format!("{app_id}-{n}"),
                app_id: app_id.to_owned(),
                title: String::new(),
                active: n == 0,
                minimized: false,
                outputs: vec!["DP-1".to_owned()],
                workspaces: Vec::new(),
                on_active_workspace: true,
            })
            .collect()
    }

    /// A bar the way the feed builds it: a pinned app with no window, then apps with 1, 2 and 3.
    fn bar_of(windows: Vec<Win>, pinned: &[&str]) -> BarState {
        let snapshot = Snapshot {
            windows,
            ..Snapshot::default()
        };
        let pinned: Vec<String> = pinned.iter().map(|id| (*id).to_owned()).collect();
        build(
            &snapshot,
            &AppIndex::default(),
            &pinned,
            &Badges::default(),
            "DP-1",
            Filter::All,
            0,
            &mut Ids::default(),
        )
    }

    #[test]
    fn every_goal_met_is_no_miss() {
        // The limits are inclusive.
        assert!(misses(ms(150), ms(100), ms(120), ms(100), 0).is_empty());
        assert!(misses(ms(0), ms(0), ms(0), ms(0), 0).is_empty());
    }

    #[test]
    fn each_goal_over_its_limit_is_named() {
        assert_eq!(
            misses(ms(151), ms(100), ms(121), ms(100), 0),
            ["previa", "iniciar"]
        );
        assert_eq!(
            misses(ms(150), ms(101), ms(120), ms(101), 0),
            ["menu", "clique"]
        );
    }

    #[test]
    fn a_single_lost_command_is_a_miss() {
        assert_eq!(misses(ms(1), ms(1), ms(1), ms(1), 1), ["perdidos"]);
    }

    #[test]
    fn an_interaction_never_measured_is_a_miss() {
        assert_eq!(misses(None, ms(1), None, ms(1), 0), ["previa", "iniciar"]);
        assert_eq!(
            misses(None, None, None, None, 2),
            ["previa", "menu", "iniciar", "clique", "perdidos"]
        );
    }

    #[test]
    fn the_simulation_picks_an_app_with_enough_windows() {
        let windows = [("one", 1), ("two", 2), ("three", 3)]
            .into_iter()
            .flat_map(|(app_id, count)| wins(app_id, count))
            .collect();
        let bar = bar_of(windows, &["pinned"]);
        assert_eq!(bar.items.len(), 4, "the pinned app has a button of its own");
        let name = |need| simulation_target(&bar, need).map(|found| found.app_id.as_str());
        assert_eq!(name(1), Some("one"));
        assert_eq!(name(2), Some("two"));
        assert_eq!(name(3), Some("three"));
        assert_eq!(name(4), None);
        assert!(simulation_target(&bar_of(Vec::new(), &[]), 1).is_none());
    }
}
