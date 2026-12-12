// SPDX-License-Identifier: GPL-3.0-only

//! What every part and service of the shell shares.

use std::sync::{Arc, Mutex, OnceLock, RwLock};

use crate::shell::{apps, capture, outputs, pinned, windows};

/// What every part and service of the shell shares: the window feed, the way to command it, and
/// the picture store with its capture scheduler.
// Used from Task 28b.
pub struct Shared {
    pub windows: tokio::sync::watch::Receiver<Arc<windows::Snapshot>>,
    pub win_cmds: windows::CmdTx,
    pub thumbs: Arc<RwLock<capture::ThumbStore>>,
    pub capture: Arc<Mutex<capture::Scheduler<String>>>,
    /// The installed-apps index, republished when the desktop entries change.
    pub apps: tokio::sync::watch::Receiver<apps::AppIndex>,
    /// The pinned launchers, republished after every edit or external change of the list.
    pub pinned: tokio::sync::watch::Receiver<pinned::Pinned>,
    /// Where pin/unpin/reorder edits go; the pinned service drains it.
    pub pin_edits: std::sync::mpsc::Sender<pinned::Edit>,
}

static SHARED: OnceLock<Shared> = OnceLock::new();

/// Publishes the shared state. A second call keeps the first value and logs an error.
// Used from Task 28b.
pub fn init(shared: Shared) {
    if SHARED.set(shared).is_err() {
        tracing::error!("shell::state::init called twice; keeping the first value");
    }
}

/// The shared state. Panics when called before `init`.
// Used from Task 28b.
pub fn get() -> &'static Shared {
    SHARED
        .get()
        .expect("shell::state::get called before shell::state::init")
}

/// The shared state, or `None` outside the shell (a Central or a corner run on its own).
pub fn try_get() -> Option<&'static Shared> {
    SHARED.get()
}

/// What changed between two snapshots' outputs: `(gone, back)`. Compares the whole identity
/// (connector name and EDID), so a monitor swapped on the same plug is one gone and one back;
/// the order of the lists does not matter. `gone` follows the order of `before`, `back` that of
/// `after`.
// Used from Task 28b.
pub fn outputs_diff(
    before: &[windows::Out],
    after: &[windows::Out],
) -> (Vec<outputs::OutputId>, Vec<outputs::OutputId>) {
    let gone = before
        .iter()
        .filter(|old| !after.iter().any(|new| new.id == old.id))
        .map(|old| old.id.clone())
        .collect();
    let back = after
        .iter()
        .filter(|new| !before.iter().any(|old| old.id == new.id))
        .map(|new| new.id.clone())
        .collect();
    (gone, back)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::outputs;
    use crate::shell::windows::Out;

    fn out(name: &str, model: &str) -> Out {
        Out { id: outputs::identity(name, "Make", model, Some("S1")), logical_size: Some((1920, 1080)) }
    }

    #[test]
    fn an_output_that_left_and_one_that_came_are_told_apart() {
        let (a, b, c) = (out("DP-1", "A"), out("DP-2", "B"), out("DP-3", "C"));
        let (gone, back) = outputs_diff(&[a.clone(), b.clone()], &[b, c.clone()]);
        assert_eq!(gone, vec![a.id]);
        assert_eq!(back, vec![c.id]);
    }

    #[test]
    fn the_same_outputs_in_another_order_changed_nothing() {
        let (a, b) = (out("DP-1", "A"), out("DP-2", "B"));
        let (gone, back) = outputs_diff(&[a.clone(), b.clone()], &[b, a]);
        assert!(gone.is_empty());
        assert!(back.is_empty());
    }

    #[test]
    fn a_monitor_swapped_on_the_same_plug_is_one_gone_and_one_back() {
        let before = out("DP-1", "Old");
        let after = out("DP-1", "New");
        let (gone, back) = outputs_diff(std::slice::from_ref(&before), std::slice::from_ref(&after));
        assert_eq!(gone, vec![before.id]);
        assert_eq!(back, vec![after.id]);
    }

    #[test]
    fn try_get_agrees_with_get() {
        // Publishes nothing (the state is a global of the process): whatever is there, or not,
        // `get` panics exactly when `try_get` has nothing.
        let published = std::panic::catch_unwind(|| {
            get();
        })
        .is_ok();
        assert_eq!(try_get().is_some(), published);
    }
}
