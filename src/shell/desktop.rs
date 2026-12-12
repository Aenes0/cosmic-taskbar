// SPDX-License-Identifier: GPL-3.0-only

//! "Show desktop" one output at a time. A pure machine: given the windows the worker sees, it
//! says which to minimize and which to bring back, and keeps two lists per output. `peek` is what
//! a pointer resting on the button hid (it comes back as the pointer leaves); `pinned` is what a
//! click hid (it stays until the next click). Only what a list holds is ever brought back, so a
//! window that was already minimized is never raised, and one that is gone is skipped.

use std::collections::HashMap;

/// What a "show desktop" button asks for on its own output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopStep {
    Peek,
    Unpeek,
    Hide,
    Restore,
}

/// A window as the worker sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeskWin {
    pub id: String,
    pub outputs: Vec<String>,
    pub minimized: bool,
    pub active: bool,
}

/// What to do to a window, in the order given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    Minimize(String),
    Unminimize(String),
}

#[derive(Debug, Default)]
pub struct DesktopLists {
    peek: HashMap<String, Vec<String>>,
    pinned: HashMap<String, Vec<String>>,
}

/// The order to hide windows `(id, active)` in: the active one last, as the show-desktop does.
pub fn hide_order(mut shown: Vec<(String, bool)>) -> Vec<String> {
    shown.sort_by_key(|(_, active)| *active);
    shown.into_iter().map(|(id, _)| id).collect()
}

/// The ids of the windows of `output` that are on show and not already in `kept`, the active
/// one last.
fn visible(output: &str, wins: &[DeskWin], kept: &[String]) -> Vec<String> {
    let shown = (wins.iter())
        .filter(|w| !w.minimized && w.outputs.iter().any(|o| o == output) && !kept.contains(&w.id))
        .map(|w| (w.id.clone(), w.active))
        .collect();
    hide_order(shown)
}

/// Brings back the windows of `kept` that are still there, in the order they were kept.
fn bring_back(kept: Option<Vec<String>>, wins: &[DeskWin]) -> Vec<Op> {
    (kept.into_iter().flatten())
        .filter(|id| wins.iter().any(|w| &w.id == id))
        .map(Op::Unminimize)
        .collect()
}

impl DesktopLists {
    /// What to do to the windows for `step` on `output`. A list is kept only while it holds
    /// something, and a step that has nothing to act on returns no operations.
    pub fn apply(&mut self, output: &str, step: DesktopStep, wins: &[DeskWin]) -> Vec<Op> {
        match step {
            DesktopStep::Peek => self.peek(output, wins),
            DesktopStep::Unpeek => bring_back(self.peek.remove(output), wins),
            DesktopStep::Hide => self.hide(output, wins),
            DesktopStep::Restore => bring_back(self.pinned.remove(output), wins),
        }
    }

    fn peek(&mut self, output: &str, wins: &[DeskWin]) -> Vec<Op> {
        if self.peek.contains_key(output) || self.pinned.contains_key(output) {
            return Vec::new();
        }
        let shown = visible(output, wins, &[]);
        if shown.is_empty() {
            return Vec::new();
        }
        self.peek.insert(output.to_owned(), shown.clone());
        shown.into_iter().map(Op::Minimize).collect()
    }

    /// A click: the peek's windows (and whatever else is on show) stay hidden until the next one.
    /// What the peek hid is not hidden again, whatever the snapshot says yet.
    fn hide(&mut self, output: &str, wins: &[DeskWin]) -> Vec<Op> {
        let mut list = self.pinned.remove(output).unwrap_or_default();
        list.extend(self.peek.remove(output).unwrap_or_default());
        let shown = visible(output, wins, &list);
        list.extend(shown.iter().cloned());
        if !list.is_empty() {
            self.pinned.insert(output.to_owned(), list);
        }
        shown.into_iter().map(Op::Minimize).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use DesktopStep::{Hide, Peek, Restore, Unpeek};

    fn win(id: &str, outputs: &[&str], minimized: bool, active: bool) -> DeskWin {
        DeskWin {
            id: id.into(),
            outputs: outputs.iter().map(|o| (*o).into()).collect(),
            minimized,
            active,
        }
    }

    fn min(id: &str) -> Op {
        Op::Minimize(id.into())
    }

    fn un(id: &str) -> Op {
        Op::Unminimize(id.into())
    }

    /// Windows `a1` (active) and `a2` on A, `b1` on B, and `a0` on A already minimized.
    fn desk() -> Vec<DeskWin> {
        vec![
            win("a1", &["A"], false, true),
            win("a0", &["A"], true, false),
            win("a2", &["A"], false, false),
            win("b1", &["B"], false, false),
        ]
    }

    /// `desk()` after the ops: what the compositor would then report.
    fn after(wins: &[DeskWin], ops: &[Op]) -> Vec<DeskWin> {
        let mut wins = wins.to_vec();
        for op in ops {
            let (id, minimized) = match op {
                Op::Minimize(id) => (id, true),
                Op::Unminimize(id) => (id, false),
            };
            wins.iter_mut().filter(|w| &w.id == id).for_each(|w| w.minimized = minimized);
        }
        wins
    }

    #[test]
    fn peek_hides_only_the_visible_windows_of_its_output_with_the_active_one_last() {
        let mut lists = DesktopLists::default();
        assert_eq!(lists.apply("A", Peek, &desk()), [min("a2"), min("a1")]);
    }

    #[test]
    fn peek_on_one_output_leaves_the_other_untouched() {
        let mut lists = DesktopLists::default();
        let ops = lists.apply("A", Peek, &desk());
        assert!(!ops.contains(&min("b1")));
        assert_eq!(lists.apply("B", Peek, &after(&desk(), &ops)), [min("b1")]);
    }

    #[test]
    fn unpeek_brings_back_exactly_what_the_peek_hid_with_the_active_one_last() {
        let mut lists = DesktopLists::default();
        let ops = lists.apply("A", Peek, &desk());
        let wins = after(&desk(), &ops);
        assert_eq!(lists.apply("A", Unpeek, &wins), [un("a2"), un("a1")]);
    }

    #[test]
    fn a_window_minimized_before_the_peek_is_never_brought_back() {
        let mut lists = DesktopLists::default();
        let ops = lists.apply("A", Peek, &desk());
        let ops = lists.apply("A", Unpeek, &after(&desk(), &ops));
        assert!(!ops.contains(&un("a0")));
    }

    #[test]
    fn a_window_minimized_before_the_hide_is_never_brought_back() {
        let mut lists = DesktopLists::default();
        let ops = lists.apply("A", Hide, &desk());
        assert_eq!(ops, [min("a2"), min("a1")]);
        let ops = lists.apply("A", Restore, &after(&desk(), &ops));
        assert_eq!(ops, [un("a2"), un("a1")]);
    }

    #[test]
    fn unpeek_and_restore_with_nothing_kept_do_nothing() {
        let mut lists = DesktopLists::default();
        assert!(lists.apply("A", Unpeek, &desk()).is_empty());
        assert!(lists.apply("A", Restore, &desk()).is_empty());
    }

    #[test]
    fn unpeek_twice_brings_back_once() {
        let mut lists = DesktopLists::default();
        let ops = lists.apply("A", Peek, &desk());
        let wins = after(&desk(), &ops);
        assert_eq!(lists.apply("A", Unpeek, &wins).len(), 2);
        assert!(lists.apply("A", Unpeek, &wins).is_empty());
    }

    #[test]
    fn hide_during_a_peek_pins_it_and_a_later_unpeek_restores_nothing() {
        let mut lists = DesktopLists::default();
        let ops = lists.apply("A", Peek, &desk());
        let wins = after(&desk(), &ops);
        // The click arrives while the peek's windows still look minimized: nothing new to hide.
        assert!(lists.apply("A", Hide, &wins).is_empty());
        assert!(lists.apply("A", Unpeek, &wins).is_empty());
        assert_eq!(lists.apply("A", Restore, &wins), [un("a2"), un("a1")]);
    }

    #[test]
    fn hide_during_a_peek_does_not_hide_again_what_the_peek_hid_even_if_the_state_is_stale() {
        let mut lists = DesktopLists::default();
        lists.apply("A", Peek, &desk());
        // The compositor has not reported the minimizing yet.
        assert!(lists.apply("A", Hide, &desk()).is_empty());
        assert_eq!(lists.apply("A", Restore, &desk()), [un("a2"), un("a1")]);
    }

    #[test]
    fn hide_during_a_peek_also_hides_a_window_that_appeared_meanwhile() {
        let mut lists = DesktopLists::default();
        let ops = lists.apply("A", Peek, &desk());
        let mut wins = after(&desk(), &ops);
        wins.push(win("a3", &["A"], false, true));
        assert_eq!(lists.apply("A", Hide, &wins), [min("a3")]);
        let wins = after(&wins, &[min("a3")]);
        assert_eq!(lists.apply("A", Restore, &wins), [un("a2"), un("a1"), un("a3")]);
    }

    #[test]
    fn restore_after_a_hide_brings_back_the_hidden_ones_and_clears_the_list() {
        let mut lists = DesktopLists::default();
        let ops = lists.apply("A", Hide, &desk());
        let wins = after(&desk(), &ops);
        assert_eq!(lists.apply("A", Restore, &wins), [un("a2"), un("a1")]);
        assert!(lists.apply("A", Restore, &wins).is_empty());
    }

    #[test]
    fn a_window_closed_in_the_meantime_is_skipped() {
        let mut lists = DesktopLists::default();
        lists.apply("A", Hide, &desk());
        let wins: Vec<_> = desk().into_iter().filter(|w| w.id != "a2").collect();
        assert_eq!(lists.apply("A", Restore, &wins), [un("a1")]);
    }

    #[test]
    fn peek_with_a_pinned_list_does_nothing() {
        let mut lists = DesktopLists::default();
        let ops = lists.apply("A", Hide, &desk());
        let mut wins = after(&desk(), &ops);
        wins.push(win("a3", &["A"], false, false));
        assert!(lists.apply("A", Peek, &wins).is_empty());
        // And nothing was kept for it: an Unpeek brings nothing back.
        assert!(lists.apply("A", Unpeek, &wins).is_empty());
    }

    #[test]
    fn peek_with_a_peek_already_running_does_nothing() {
        let mut lists = DesktopLists::default();
        lists.apply("A", Peek, &desk());
        assert!(lists.apply("A", Peek, &desk()).is_empty());
    }

    #[test]
    fn peek_with_no_visible_window_keeps_nothing() {
        let mut lists = DesktopLists::default();
        let wins = [win("a0", &["A"], true, false)];
        assert!(lists.apply("A", Peek, &wins).is_empty());
        assert!(lists.apply("A", Unpeek, &wins).is_empty());
    }

    #[test]
    fn hide_with_nothing_visible_and_a_pinned_list_changes_nothing() {
        let mut lists = DesktopLists::default();
        let ops = lists.apply("A", Hide, &desk());
        let wins = after(&desk(), &ops);
        assert!(lists.apply("A", Hide, &wins).is_empty());
        assert_eq!(lists.apply("A", Restore, &wins), [un("a2"), un("a1")]);
    }

    #[test]
    fn hide_with_a_pinned_list_and_a_new_window_keeps_the_old_ones_too() {
        let mut lists = DesktopLists::default();
        let ops = lists.apply("A", Hide, &desk());
        let mut wins = after(&desk(), &ops);
        wins.push(win("a3", &["A"], false, true));
        assert_eq!(lists.apply("A", Hide, &wins), [min("a3")]);
        assert_eq!(lists.apply("A", Restore, &wins).len(), 3);
    }

    #[test]
    fn the_lists_of_two_outputs_are_independent() {
        let mut lists = DesktopLists::default();
        let on_a = lists.apply("A", Hide, &desk());
        let on_b = lists.apply("B", Peek, &after(&desk(), &on_a));
        assert_eq!(on_b, [min("b1")]);
        // A's pinned list is untouched by B's unpeek, and B's peek by A's restore.
        let wins = after(&after(&desk(), &on_a), &on_b);
        assert_eq!(lists.apply("B", Unpeek, &wins), [un("b1")]);
        assert_eq!(lists.apply("A", Restore, &wins), [un("a2"), un("a1")]);
        assert!(lists.apply("B", Unpeek, &wins).is_empty());
    }

    #[test]
    fn a_window_on_two_outputs_is_hidden_once_and_not_by_the_second_output() {
        let mut lists = DesktopLists::default();
        let wins = vec![win("w", &["A", "B"], false, true)];
        let ops = lists.apply("A", Peek, &wins);
        assert_eq!(ops, [min("w")]);
        assert!(lists.apply("B", Peek, &after(&wins, &ops)).is_empty());
    }

    #[test]
    fn windows_on_other_workspaces_of_the_output_are_hidden_too() {
        // The worker hands over every window of the output; areas are not told apart.
        let mut lists = DesktopLists::default();
        let wins = [win("b1", &["B"], false, false), win("b2", &["B"], false, true)];
        assert_eq!(lists.apply("B", Hide, &wins), [min("b1"), min("b2")]);
    }

    #[test]
    fn the_active_window_is_hidden_last_and_so_comes_back_on_top() {
        assert_eq!(hide_order(vec![("a".into(), true), ("b".into(), false)]), ["b", "a"]);
    }
}
