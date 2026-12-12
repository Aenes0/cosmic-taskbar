// SPDX-License-Identifier: GPL-3.0-only

//! The single-workspace guardian: a window must never sit only on workspaces that no output
//! shows. This module is the pure decision (no Wayland, no clock of its own); the worker in
//! `windows.rs` feeds it the compositor's state and executes the moves it plans.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::time::{Duration, Instant};

/// The same window is not rescued again within this time.
pub const RESCUE_DEBOUNCE: Duration = Duration::from_secs(1);
/// How long a rescue is remembered (older entries are dropped).
pub const RESCUE_TTL: Duration = Duration::from_secs(30);
/// How long the compositor must be quiet before the guardian looks at the windows.
pub const RESCUE_SETTLE: Duration = Duration::from_millis(500);

/// An active workspace on one output, as a rescue target.
pub(crate) struct ActiveTarget<'a, W, O> {
    pub workspace: W,
    pub output: O,
    pub name: Option<&'a str>,
    pub logical_size: Option<(i32, i32)>,
    pub group_workspaces: HashSet<W>,
}

/// Pure rescue target selector for single-workspace enforcement.
/// Returns `Some(active_idx)` when a window sits exclusively on live inactive workspaces,
/// preferring an active workspace on one of its current outputs, then its workspace group,
/// and finally a non-HDMI landscape fallback ordered by area.
pub(crate) fn pick_rescue_target<W: Eq + Hash, O: Eq + Hash>(
    win_workspaces: &HashSet<W>,
    win_outputs: &HashSet<O>,
    live_workspaces: &HashSet<W>,
    active: &[ActiveTarget<'_, W, O>],
) -> Option<usize> {
    let live_win_ws: Vec<&W> = win_workspaces
        .iter()
        .filter(|w| live_workspaces.contains(*w))
        .collect();
    if live_win_ws.is_empty() || active.is_empty() {
        return None;
    }
    if active.iter().any(|a| live_win_ws.contains(&&a.workspace)) {
        return None;
    }

    let rank =
        |idx: usize, a: &ActiveTarget<'_, W, O>| -> (bool, bool, i64, std::cmp::Reverse<usize>) {
            let non_hdmi = a.name.is_some_and(|n| !n.starts_with("HDMI"));
            let landscape = a.logical_size.map_or(true, |(w, h)| w >= h);
            let area = a
                .logical_size
                .map_or(0i64, |(w, h)| i64::from(w.max(0)) * i64::from(h.max(0)));
            (non_hdmi, landscape, area, std::cmp::Reverse(idx))
        };

    if let Some((idx, _)) = active
        .iter()
        .enumerate()
        .filter(|(_, a)| win_outputs.contains(&a.output))
        .max_by_key(|(idx, a)| rank(*idx, a))
    {
        return Some(idx);
    }

    if let Some((idx, _)) = active
        .iter()
        .enumerate()
        .filter(|(_, a)| live_win_ws.iter().any(|w| a.group_workspaces.contains(*w)))
        .max_by_key(|(idx, a)| rank(*idx, a))
    {
        return Some(idx);
    }

    active
        .iter()
        .enumerate()
        .max_by_key(|(idx, a)| rank(*idx, a))
        .map(|(idx, _)| idx)
}

/// Whether the guardian leaves `window` alone now (it was just returned to its output).
pub fn ignored(ignore: &HashMap<String, Instant>, window: &str, now: Instant) -> bool {
    ignore.get(window).is_some_and(|until| now < *until)
}

/// One pass of the guardian over candidate windows (id, workspaces, outputs), already limited to
/// those the worker can move. Returns `(window index, target index)` for each window to move now
/// and records it in `last_rescued`.
pub(crate) fn plan<'a, W: Eq + Hash + 'a, O: Eq + Hash + 'a>(
    windows: impl IntoIterator<Item = (&'a str, &'a HashSet<W>, &'a HashSet<O>)>,
    live_workspaces: &HashSet<W>,
    active: &[ActiveTarget<'_, W, O>],
    ignore: &HashMap<String, Instant>,
    last_rescued: &mut HashMap<String, Instant>,
    now: Instant,
) -> Vec<(usize, usize)> {
    last_rescued.retain(|_, at| now.saturating_duration_since(*at) < RESCUE_TTL);
    let mut moves = Vec::new();
    for (idx, (id, workspaces, outputs)) in windows.into_iter().enumerate() {
        let Some(target) = pick_rescue_target(workspaces, outputs, live_workspaces, active) else {
            continue;
        };
        if ignored(ignore, id, now) {
            continue;
        }
        if last_rescued
            .get(id)
            .is_some_and(|at| now.saturating_duration_since(*at) < RESCUE_DEBOUNCE)
        {
            continue;
        }
        last_rescued.insert(id.to_string(), now);
        moves.push((idx, target));
    }
    moves
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::outputs::GUARD_IGNORE;

    fn target<'a>(
        workspace: u32,
        output: u32,
        name: &'a str,
        logical_size: (i32, i32),
        group_workspaces: &[u32],
    ) -> ActiveTarget<'a, u32, u32> {
        ActiveTarget {
            workspace,
            output,
            name: Some(name),
            logical_size: Some(logical_size),
            group_workspaces: group_workspaces.iter().copied().collect(),
        }
    }

    #[test]
    fn active_window_is_not_rescued() {
        let live = HashSet::from([1u32, 2, 11, 12]);
        let active = vec![
            target(1, 10, "DP-3", (3440, 1440), &[1, 11]),
            target(2, 20, "HDMI-A-1", (1920, 1080), &[2, 12]),
        ];
        assert_eq!(
            pick_rescue_target(&HashSet::from([2]), &HashSet::from([20]), &live, &active),
            None
        );
        assert_eq!(
            pick_rescue_target(&HashSet::new(), &HashSet::from([20]), &live, &active),
            None
        );
    }

    #[test]
    fn stale_dead_workspace_handle_is_not_rescued() {
        let live = HashSet::from([1u32, 2, 3]);
        let active = vec![
            target(1, 10, "DP-1", (1080, 1920), &[1]),
            target(2, 20, "DP-3", (3440, 1440), &[2]),
            target(3, 30, "HDMI-A-1", (1920, 1080), &[3]),
        ];
        // Window grabbed during drag has empty outputs and only a stale dead handle 999
        // from an earlier monitor hotplug. Must NOT be rescued mid-drag.
        assert_eq!(
            pick_rescue_target(&HashSet::from([999]), &HashSet::new(), &live, &active),
            None
        );
    }

    #[test]
    fn inactive_window_stays_on_its_workspace_group_even_with_empty_outputs() {
        let live = HashSet::from([1u32, 2, 3, 32]);
        let active = vec![
            target(1, 10, "DP-1", (1080, 1920), &[1]),
            target(2, 20, "HDMI-A-1", (1920, 1080), &[2]),
            target(3, 30, "DP-3", (3440, 1440), &[3, 32]),
        ];
        // Inactive workspace 32 belongs to DP-3's group, even though t.output is empty.
        assert_eq!(
            pick_rescue_target(&HashSet::from([32]), &HashSet::new(), &live, &active),
            Some(2)
        );
    }

    #[test]
    fn fallback_prefers_non_hdmi_landscape_largest_over_portrait() {
        let live = HashSet::from([1u32, 2, 3, 99]);
        let active = vec![
            target(1, 10, "DP-1", (1080, 1920), &[1]),
            target(2, 20, "HDMI-A-1", (1920, 1080), &[2]),
            target(3, 30, "DP-3", (3440, 1440), &[3]),
        ];
        // Workspace 99 has no matching active output/group: picks DP-3 (landscape, non-HDMI),
        // not DP-1 (portrait) listed first.
        assert_eq!(
            pick_rescue_target(&HashSet::from([99]), &HashSet::from([999]), &live, &active),
            Some(2)
        );
    }

    #[test]
    fn fallback_prefers_non_hdmi_when_only_hdmi_and_portrait() {
        let live = HashSet::from([1u32, 2, 99]);
        let active = vec![
            target(1, 10, "HDMI-A-1", (1920, 1080), &[1]),
            target(2, 20, "DP-1", (1080, 1920), &[2]),
        ];
        assert_eq!(
            pick_rescue_target(&HashSet::from([99]), &HashSet::from([999]), &live, &active),
            Some(1)
        );
    }

    #[test]
    fn the_windows_current_output_beats_its_group_and_the_fallback() {
        let live = HashSet::from([3u32, 2, 5]);
        let active = vec![
            target(3, 30, "DP-3", (3440, 1440), &[3, 5]),
            target(2, 20, "HDMI-A-1", (1920, 1080), &[2]),
        ];
        // Window on live inactive workspace 5 (DP-3's group), sitting on the HDMI output:
        // the current output wins although DP-3 is bigger, non-HDMI and owns the group.
        assert_eq!(
            pick_rescue_target(&HashSet::from([5]), &HashSet::from([20]), &live, &active),
            Some(1)
        );
    }

    #[test]
    fn among_several_current_outputs_non_hdmi_beats_hdmi() {
        let live = HashSet::from([1u32, 2, 99]);
        let active = vec![
            target(1, 10, "HDMI-A-1", (2560, 1440), &[1]),
            target(2, 20, "DP-1", (1920, 1080), &[2]),
        ];
        assert_eq!(
            pick_rescue_target(
                &HashSet::from([99]),
                &HashSet::from([10, 20]),
                &live,
                &active
            ),
            Some(1)
        );
    }

    #[test]
    fn among_non_hdmi_landscape_beats_portrait_and_then_area_decides() {
        let live = HashSet::from([1u32, 2, 3, 99]);
        let active = vec![
            target(1, 10, "DP-1", (2160, 3840), &[1]),
            target(2, 20, "DP-2", (1920, 1080), &[2]),
            target(3, 30, "DP-3", (3440, 1440), &[3]),
        ];
        let win_ws = HashSet::from([99]);
        // Portrait DP-1 has the biggest area, but landscape wins; then the larger area.
        assert_eq!(
            pick_rescue_target(&win_ws, &HashSet::from([10, 20, 30]), &live, &active),
            Some(2)
        );
        assert_eq!(
            pick_rescue_target(&win_ws, &HashSet::from([10, 20]), &live, &active),
            Some(1)
        );
    }

    #[test]
    fn a_complete_tie_goes_to_the_lowest_index() {
        let live = HashSet::from([1u32, 2, 3, 99]);
        let active = vec![
            target(1, 10, "DP-1", (1920, 1080), &[1]),
            target(2, 20, "DP-2", (1920, 1080), &[2]),
            target(3, 30, "DP-3", (1920, 1080), &[3]),
        ];
        assert_eq!(
            pick_rescue_target(
                &HashSet::from([99]),
                &HashSet::from([10, 20, 30]),
                &live,
                &active
            ),
            Some(0)
        );
        assert_eq!(
            pick_rescue_target(
                &HashSet::from([99]),
                &HashSet::from([20, 30]),
                &live,
                &active
            ),
            Some(1)
        );
        assert_eq!(
            pick_rescue_target(&HashSet::from([99]), &HashSet::from([999]), &live, &active),
            Some(0)
        );
    }

    #[test]
    fn without_any_active_workspace_nothing_is_picked() {
        let live = HashSet::from([1u32]);
        let active: Vec<ActiveTarget<'_, u32, u32>> = Vec::new();
        assert_eq!(
            pick_rescue_target(&HashSet::from([1]), &HashSet::from([10]), &live, &active),
            None
        );
    }

    #[test]
    fn the_windows_group_beats_the_fallback() {
        let live = HashSet::from([3u32, 2, 5]);
        let active = vec![
            target(3, 30, "DP-3", (3440, 1440), &[3]),
            target(2, 20, "HDMI-A-1", (1920, 1080), &[2, 5]),
        ];
        // Workspace 5 belongs to the HDMI group; no current output: the group wins over the
        // bigger non-HDMI fallback.
        assert_eq!(
            pick_rescue_target(&HashSet::from([5]), &HashSet::new(), &live, &active),
            Some(1)
        );
    }

    struct Candidate {
        id: &'static str,
        workspaces: HashSet<u32>,
        outputs: HashSet<u32>,
    }

    /// A window the pick always sends to the first active output.
    fn stranded(id: &'static str) -> Candidate {
        Candidate {
            id,
            workspaces: HashSet::from([99]),
            outputs: HashSet::from([999]),
        }
    }

    /// Ids of the candidates `plan` moves, after checking each goes to the first target.
    fn moved(
        candidates: &[Candidate],
        ignore: &HashMap<String, Instant>,
        last_rescued: &mut HashMap<String, Instant>,
        now: Instant,
    ) -> Vec<&'static str> {
        let live = HashSet::from([1u32, 2, 99]);
        let active = vec![
            target(1, 10, "DP-1", (1920, 1080), &[1]),
            target(2, 20, "DP-2", (1920, 1080), &[2]),
        ];
        let windows = candidates.iter().map(|c| (c.id, &c.workspaces, &c.outputs));
        plan(windows, &live, &active, ignore, last_rescued, now)
            .into_iter()
            .map(|(window, to)| {
                assert_eq!(to, 0);
                candidates[window].id
            })
            .collect()
    }

    #[test]
    fn a_window_just_returned_is_left_alone_until_its_time_is_up() {
        let now = Instant::now();
        let until = now + Duration::from_secs(5);
        let ignore = HashMap::from([("w".to_string(), until)]);
        assert!(ignored(&ignore, "w", now));
        assert!(ignored(&ignore, "w", until - Duration::from_millis(1)));
        assert!(!ignored(&ignore, "w", until));
        assert!(!ignored(&ignore, "w", until + Duration::from_secs(1)));
        assert!(!ignored(&ignore, "other", now));
    }

    #[test]
    fn a_window_is_not_rescued_again_within_the_debounce() {
        let t0 = Instant::now();
        let candidates = [stranded("w")];
        let ignore = HashMap::new();
        let mut last = HashMap::new();
        assert_eq!(moved(&candidates, &ignore, &mut last, t0), ["w"]);
        let soon = t0 + Duration::from_millis(500);
        assert!(moved(&candidates, &ignore, &mut last, soon).is_empty());
        let later = t0 + RESCUE_DEBOUNCE;
        assert_eq!(moved(&candidates, &ignore, &mut last, later), ["w"]);
    }

    #[test]
    fn rescues_older_than_the_ttl_are_forgotten() {
        let t0 = Instant::now();
        let mut last = HashMap::from([
            ("old".to_string(), t0),
            ("recent".to_string(), t0 + Duration::from_secs(20)),
        ]);
        moved(
            &[],
            &HashMap::new(),
            &mut last,
            t0 + Duration::from_secs(31),
        );
        assert!(!last.contains_key("old"));
        assert!(last.contains_key("recent"));
    }

    #[test]
    fn a_window_that_needs_no_rescue_is_not_recorded() {
        let t0 = Instant::now();
        let on_active = Candidate {
            id: "w",
            workspaces: HashSet::from([1]),
            outputs: HashSet::from([10]),
        };
        let mut last = HashMap::new();
        assert!(moved(&[on_active], &HashMap::new(), &mut last, t0).is_empty());
        assert!(last.is_empty());
    }

    #[test]
    fn the_return_to_an_output_does_not_loop_with_the_guardian() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let candidates = [stranded("returned"), stranded("other")];
        // `returned` was just handed back: left alone for GUARD_IGNORE; `other` has no ignore.
        let ignore = HashMap::from([("returned".to_string(), t0 + GUARD_IGNORE)]);
        let mut last = HashMap::new();
        let mut returned = Vec::new();
        let mut other = Vec::new();
        for step in 0..=20u64 {
            let now = at(step * 500);
            for id in moved(&candidates, &ignore, &mut last, now) {
                match id {
                    "returned" => returned.push(now),
                    _ => other.push(now),
                }
            }
            if now < t0 + GUARD_IGNORE {
                assert!(!last.contains_key("returned"));
            }
        }
        assert!(returned.iter().all(|at| *at >= t0 + GUARD_IGNORE));
        assert!(
            !returned.is_empty(),
            "the guardian takes over once the ignore is over"
        );
        assert!(returned.windows(2).all(|w| w[1] - w[0] >= RESCUE_DEBOUNCE));
        // The ignore does not blind the guardian to the other windows: one move per debounce.
        assert_eq!(other.first(), Some(&t0));
        assert_eq!(other.len(), 11);
        assert!(other.windows(2).all(|w| w[1] - w[0] >= RESCUE_DEBOUNCE));
    }
}
