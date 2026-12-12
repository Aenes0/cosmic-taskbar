//! What the menu takes from the shell's shared state (`crate::shell::state`): the window list, the
//! pinned apps, the index of apps and the way to command the windows. The menu keeps none of it
//! on its own: no connection to the compositor, no desktop-entry walk, no config of the dock.
//!
//! `state::get()` panics before the shell has published its state, so it is called only on the
//! paths that run with the menu in the shell (showing, a click, the preview), never while the
//! menu is built.

use std::collections::HashMap;

use super::preview::Event;
use super::*;
use crate::shell::{
    pinned::Edit,
    state,
    windows::{Cmd, Snapshot, Win},
};

/// A window of the menu's list, from what the shell says of it.
fn window_of(win: &Win) -> Window {
    Window {
        id: win.id.clone(),
        title: win.title.clone(),
        app_id: win.app_id.clone(),
        active: win.active,
        minimized: win.minimized,
    }
}

/// The windows of the snapshot in the order they first appeared (`order` keeps it between calls:
/// the ones gone leave it, the ones new join it by id). The strip does not shuffle as the
/// compositor lists the windows in another order.
pub(super) fn windows_in_order(snapshot: &Snapshot, order: &mut Vec<String>) -> Vec<Window> {
    let mut by_id: HashMap<&str, &Win> = snapshot.windows.iter().map(|w| (w.id.as_str(), w)).collect();
    order.retain(|id| by_id.contains_key(id.as_str()));
    let mut new: Vec<&str> = by_id.keys().copied().filter(|id| !order.iter().any(|o| o == id)).collect();
    new.sort_unstable();
    order.extend(new.into_iter().map(str::to_owned));
    order.iter().filter_map(|id| by_id.remove(id.as_str())).map(window_of).collect()
}

/// Sends a command to the shell's window service; one that finds the service between restarts
/// is dropped, and said.
pub(super) fn window_command(cmd: Cmd) {
    send_to(&state::get().win_cmds, cmd);
}

/// `window_command` for a `CmdTx` taken beforehand (for what runs off the UI thread).
pub(super) fn send_to(tx: &crate::shell::windows::CmdTx, cmd: Cmd) {
    if !tx.send(cmd) {
        tracing::warn!("the shell's window service is between restarts: the command was dropped");
    }
}

impl StartMenu {
    /// The shell's window list as it is now (the menu shows): groups, icons, strip.
    pub(super) fn refresh_windows(&mut self) -> app::Task<Message> {
        let snapshot: Arc<Snapshot> = Arc::clone(&state::get().windows.borrow());
        let windows = windows_in_order(&snapshot, &mut self.window_order);
        self.apply_windows(windows)
    }

    /// The shell says its windows changed. While the menu is hidden nothing is done: it reads the
    /// list when it shows. An identical list changes nothing.
    // Called by the shell's `Part::windows_changed`, which nothing calls until the shell wires it
    // (Task 28b, frente 4-A).
    #[allow(dead_code)]
    pub(super) fn snapshot_changed(&mut self, snapshot: &Snapshot) -> app::Task<Message> {
        if self.surface.is_none() {
            return Task::none();
        }
        let windows = windows_in_order(snapshot, &mut self.window_order);
        if windows == self.windows {
            return Task::none();
        }
        self.apply_windows(windows)
    }

    fn apply_windows(&mut self, windows: Vec<Window>) -> app::Task<Message> {
        self.set_windows(windows);
        self.refill_window_icons();
        Task::batch([self.remeasure(), self.preview(Event::Relayout), self.preview_env()])
    }

    /// The pinned apps and groups as the shell has them.
    pub(super) fn sync_pinned(&mut self) {
        self.pinned = state::get().pinned.borrow().menu.clone();
    }

    /// The shell published another list of pins: it wins over what was edited here meanwhile.
    pub(super) fn pinned_from_shell(&mut self, list: Vec<String>) {
        if list == self.pinned {
            return;
        }
        if !self.drag.is_idle() {
            // The drag's indices point at the old list.
            self.cancel_drag();
        }
        self.pinned = list;
    }

    /// Hands the whole list (groups' pins included, in order) to the shell, which keeps it. The
    /// list shown stays as edited; the shell's publication comes back over it.
    pub(super) fn save_pinned(&self) {
        if state::get().pin_edits.send(Edit::SetMenu(self.pinned.clone())).is_err() {
            tracing::warn!("cannot save the pinned apps: the shell's pinned service is gone");
        }
    }
}

/// The shell's pinned list and index of apps, as messages, while the menu shows.
pub(super) fn feed_subscription() -> Subscription<Message> {
    struct Feed;
    Subscription::run_with(std::any::TypeId::of::<Feed>(), |_| {
        stream::channel(8, |mut output: mpsc::Sender<Message>| async move {
            let shared = state::get();
            let (mut pinned, mut apps) = (shared.pinned.clone(), shared.apps.clone());
            // What is there now is read by whoever asked for the subscription.
            pinned.borrow_and_update();
            apps.borrow_and_update();
            loop {
                let message = tokio::select! {
                    changed = pinned.changed() => match changed {
                        Ok(()) => Message::PinnedChanged(pinned.borrow_and_update().menu.clone()),
                        Err(_) => break,
                    },
                    changed = apps.changed() => match changed {
                        Ok(()) => {
                            apps.borrow_and_update();
                            Message::AppsChanged
                        }
                        Err(_) => break,
                    },
                };
                if output.send(message).await.is_err() {
                    break;
                }
            }
            // The shell's services outlive the menu; ending the stream would only make iced start
            // it again, in a loop.
            futures::future::pending::<()>().await;
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(id: &str, app_id: &str, title: &str) -> Win {
        Win {
            id: id.to_owned(),
            app_id: app_id.to_owned(),
            title: title.to_owned(),
            active: false,
            minimized: false,
            outputs: vec!["DP-1".to_owned()],
            workspaces: Vec::new(),
            on_active_workspace: true,
        }
    }

    fn snapshot(windows: Vec<Win>) -> Snapshot {
        Snapshot { rev: 1, windows, ..Default::default() }
    }

    fn ids(windows: &[Window]) -> Vec<&str> {
        windows.iter().map(|w| w.id.as_str()).collect()
    }

    #[test]
    fn a_window_of_the_shell_keeps_what_the_menu_shows_of_it() {
        let mut w = win("a", "org.app", "Title");
        w.active = true;
        w.minimized = true;
        let mut order = Vec::new();
        let list = windows_in_order(&snapshot(vec![w]), &mut order);
        assert_eq!(
            list,
            vec![Window {
                id: "a".into(),
                title: "Title".into(),
                app_id: "org.app".into(),
                active: true,
                minimized: true,
            }]
        );
    }

    #[test]
    fn the_first_list_has_the_new_windows_by_id() {
        let mut order = Vec::new();
        let list = windows_in_order(&snapshot(vec![win("c", "", ""), win("a", "", ""), win("b", "", "")]), &mut order);
        assert_eq!(ids(&list), ["a", "b", "c"]);
        assert_eq!(order, ["a", "b", "c"]);
    }

    #[test]
    fn a_window_keeps_its_place_when_the_compositor_lists_them_in_another_order() {
        let mut order = Vec::new();
        windows_in_order(&snapshot(vec![win("b", "", ""), win("a", "", "")]), &mut order);
        let list = windows_in_order(&snapshot(vec![win("a", "", ""), win("b", "", "")]), &mut order);
        assert_eq!(ids(&list), ["a", "b"]);
    }

    #[test]
    fn a_new_window_goes_last_and_a_gone_one_leaves() {
        let mut order = Vec::new();
        windows_in_order(&snapshot(vec![win("m", "", ""), win("k", "", "")]), &mut order);
        // "a" sorts before the others but opened last; "m" closed.
        let list = windows_in_order(&snapshot(vec![win("k", "", ""), win("a", "", "")]), &mut order);
        assert_eq!(ids(&list), ["k", "a"]);
        assert_eq!(order, ["k", "a"]);
    }

    #[test]
    fn no_windows_make_an_empty_list_and_forget_the_order() {
        let mut order = vec!["x".to_owned()];
        assert!(windows_in_order(&snapshot(Vec::new()), &mut order).is_empty());
        assert!(order.is_empty());
    }
}
