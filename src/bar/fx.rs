// SPDX-License-Identifier: GPL-3.0-only

//! Per-item zoom and click-bounce state of the bar. Pure state and timing:
//! the view reads `scale_of`/`rise_of`, a tick subscription runs only while
//! `animating` says something still moves.

use crate::bar::anim::{Spring, bounce_offset, motion_scale};
use rustc_hash::FxHashMap;
use std::time::Instant;

// Critically damped Fluent spring (ζ ≈ 1.00, settles cleanly in ~130ms without wobble).
const STIFFNESS: f32 = 680.0;
const DAMPING: f32 = 52.0;
/// Fast critically damped press spring for tactile click squish.
const PRESS_STIFFNESS: f32 = 1100.0;
const PRESS_DAMPING: f32 = 66.0;
/// Critically damped spring for the bottom running-indicator pill width.
const PILL_STIFFNESS: f32 = 720.0;
const PILL_DAMPING: f32 = 54.0;
/// Subtle Fluent micro-lift for the hovered icon only (no macOS fish-eye on neighbours).
pub(crate) const PEAK_MAGNIFICATION: f32 = 1.08;
/// Tactile micro-squish while the left mouse button is held down on an icon.
pub(crate) const PRESS_SCALE: f32 = 0.90;

/// How much of its box an icon is drawn at when at rest, so that the one under
/// the pointer, with subtle Fluent emphasis, still fits the button's height `cell_px`.
pub fn rest_scale(cell_px: f32, icon_px: f32) -> f32 {
    if icon_px <= 0.0 {
        return 1.0;
    }
    ((cell_px - 1.0) / PEAK_MAGNIFICATION / icon_px).clamp(0.5, 1.0)
}

/// How high a hop goes: discrete tactile pulse on click, about 8% of the button.
pub fn max_rise(cell_px: f32) -> f32 {
    cell_px.max(0.0) * 0.08
}
/// The distance between two icons when there is only one to go by.
const DEFAULT_PITCH_PX: f32 = 52.0;
/// Single crisp tactile launch pulse (no prolonged multi-second bounce).
const LAUNCH_HOP_MAX_S: f32 = 0.45;
const HOP_PERIOD_S: f32 = 0.45;
const HOP_LAST_S: f32 = 0.28;

#[derive(Default, Clone)]
pub struct Fx {
    hover: Option<u32>,
    pressed: Option<u32>,
    springs: FxHashMap<u32, Spring>,
    /// Where each spring is going, as of the last tick.
    targets: FxHashMap<u32, f32>,
    pills: FxHashMap<u32, Spring>,
    pill_targets: FxHashMap<u32, f32>,
    bounces: FxHashMap<u32, Instant>,
    last_tick: Option<Instant>,
    /// Something changed since the last tick: it needs a frame to be seen.
    dirty: bool,
}

impl Fx {
    pub fn set_hover(&mut self, id: u32, entering: bool) {
        let before = self.hover;
        if entering {
            self.hover = Some(id);
        } else if self.hover == Some(id) {
            self.hover = None;
        }
        self.dirty |= self.hover != before;
    }

    /// Sets or clears the currently pressed icon id for tactile Fluent click squish.
    pub fn set_pressed(&mut self, id: Option<u32>) {
        if self.pressed != id {
            self.pressed = id;
            self.dirty = true;
        }
    }

    /// The pointer left the whole bar: nothing is hovered, whatever the icons'
    /// own exit events said (the toolkit drops them when the pointer leaves fast).
    pub fn clear_hover(&mut self) {
        let hover_changed = self.hover.take().is_some();
        let press_changed = self.pressed.take().is_some();
        self.dirty |= hover_changed || press_changed;
    }

    /// Synchronizes target lengths for each item's running-indicator pill.
    /// Newly seen items snap immediately to their initial target without animating.
    pub fn sync_pills(&mut self, targets: &[(u32, f32)]) {
        for &(id, target) in targets {
            let prev = self.pill_targets.insert(id, target);
            if !self.pills.contains_key(&id) {
                self.pills.insert(id, Spring::new(target));
            } else if prev.is_some_and(|p| (p - target).abs() > 0.01) {
                self.dirty = true;
            }
        }
        self.pills.retain(|id, _| targets.iter().any(|(tid, _)| tid == id));
        self.pill_targets.retain(|id, _| targets.iter().any(|(tid, _)| tid == id));
    }

    pub fn pill_of(&self, id: u32, fallback: f32) -> f32 {
        if motion_scale() <= 0.0 {
            return fallback;
        }
        self.pills.get(&id).map_or(fallback, |s| s.pos.max(0.0))
    }

    pub fn launch(&mut self, id: u32) {
        if motion_scale() > 0.0 {
            self.bounces.insert(id, Instant::now());
            self.dirty = true;
        }
    }

    pub fn scale_of(&self, id: u32) -> f32 {
        self.springs.get(&id).map_or(1.0, |s| s.pos)
    }

    /// Upward offset in px of the item's hop right now.
    pub fn rise_of(&self, id: u32, icon_px: f32, cell_px: f32, has_windows: bool) -> f32 {
        let Some(start) = self.bounces.get(&id) else {
            return 0.0;
        };
        hop_rise(start.elapsed().as_secs_f32(), icon_px, cell_px, has_windows)
    }

    /// Whether frames are needed: a change not yet drawn, a hop going, or a
    /// spring still on its way. Not while the pointer merely rests on an icon.
    pub fn animating(&self) -> bool {
        self.dirty
            || !self.bounces.is_empty()
            || self.springs.iter().any(|(id, s)| {
                !s.settled_loose(self.targets.get(id).copied().unwrap_or(1.0))
            })
            || self.pills.iter().any(|(id, s)| {
                !pill_settled(s, self.pill_targets.get(id).copied().unwrap_or(0.0))
            })
    }

    /// Advance the springs and drop finished hops. `items`: each app's
    /// centre along the bar; `has_windows`: whether the app is open.
    pub fn tick(&mut self, items: &[(u32, f32)], _icon_px: f32, has_windows: &dyn Fn(u32) -> bool) {
        let now = Instant::now();
        let dt = self.last_tick.map_or(0.0, |t| (now - t).as_secs_f32());
        self.last_tick = Some(now);
        self.dirty = false;
        let motion = motion_scale() > 0.0;
        for (id, _) in items {
            let is_pressed = motion && self.pressed == Some(*id);
            let (target, stiffness, damping) = if is_pressed {
                (PRESS_SCALE, PRESS_STIFFNESS, PRESS_DAMPING)
            } else if motion && self.hover == Some(*id) {
                (PEAK_MAGNIFICATION, STIFFNESS, DAMPING)
            } else {
                (1.0, STIFFNESS, DAMPING)
            };
            self.targets.insert(*id, target);
            let spring = self.springs.entry(*id).or_insert_with(|| Spring::new(1.0));
            spring.step(target, dt, stiffness, damping);
            if spring.settled_loose(target) {
                *spring = Spring { pos: target, vel: 0.0 };
            }
        }
        for (id, spring) in &mut self.pills {
            let target = self.pill_targets.get(id).copied().unwrap_or(0.0);
            if !motion {
                *spring = Spring::new(target);
                continue;
            }
            spring.step(target, dt, PILL_STIFFNESS, PILL_DAMPING);
            if pill_settled(spring, target) {
                *spring = Spring { pos: target, vel: 0.0 };
            }
        }
        self.bounces.retain(|id, start| {
            let t = start.elapsed().as_secs_f32();
            if has_windows(*id) {
                t < HOP_LAST_S
            } else {
                t < LAUNCH_HOP_MAX_S
            }
        });
        if !self.animating() {
            self.last_tick = None;
        }
    }
}

/// Sub-pixel settling threshold for pixel-space indicator pill widths (~0.15 px).
fn pill_settled(spring: &Spring, target: f32) -> bool {
    (spring.pos - target).abs() < 0.15 && spring.vel.abs() < 1.5
}

/// The distance between neighbouring icons: the smallest gap between centres.
fn pitch_of(items: &[(u32, f32)]) -> f32 {
    let mut xs: Vec<f32> = items.iter().map(|(_, x)| *x).collect();
    xs.sort_by(f32::total_cmp);
    xs.windows(2)
        .map(|w| w[1] - w[0])
        .filter(|gap| *gap > 1.0)
        .min_by(f32::total_cmp)
        .unwrap_or(DEFAULT_PITCH_PX)
}

/// Rise at `t_s` since the click: one hop if the window is already up,
/// repeated hops while the app is still opening.
fn hop_rise(t_s: f32, icon_px: f32, cell_px: f32, has_windows: bool) -> f32 {
    let t = if has_windows { t_s } else { t_s % HOP_PERIOD_S };
    // The hop is shaped for half an icon of height; the panel has `max_rise`.
    bounce_offset(t, icon_px) * max_rise(cell_px) / (0.5 * icon_px).max(1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ITEMS: [(u32, f32); 4] = [(1, 20.0), (2, 72.0), (3, 124.0), (4, 176.0)];

    fn run(fx: &mut Fx, ms: u32) {
        for _ in 0..(ms / 8) {
            fx.tick(&ITEMS, 32.0, &|_| false);
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
    }

    #[test]
    fn only_the_hovered_icon_gets_fluent_emphasis_while_neighbours_stay_still() {
        let mut fx = Fx::default();
        fx.set_hover(2, true);
        run(&mut fx, 250);
        assert!((fx.scale_of(2) - PEAK_MAGNIFICATION).abs() < 0.015, "hovered {}", fx.scale_of(2));
        assert_eq!(fx.scale_of(1), 1.0, "left {}", fx.scale_of(1));
        assert_eq!(fx.scale_of(3), 1.0, "right {}", fx.scale_of(3));
        assert_eq!(fx.scale_of(4), 1.0, "two away {}", fx.scale_of(4));
    }

    #[test]
    fn it_stops_asking_for_frames_once_settled_even_with_the_pointer_still_there() {
        let mut fx = Fx::default();
        assert!(!fx.animating());
        fx.set_hover(2, true);
        assert!(fx.animating(), "a new hover needs frames");
        run(&mut fx, 350);
        assert!(!fx.animating(), "settled on the icon: no more frames");
        fx.set_hover(2, false);
        assert!(fx.animating(), "leaving needs frames");
        run(&mut fx, 400);
        assert!(!fx.animating());
        assert_eq!(fx.scale_of(2), 1.0);
    }

    #[test]
    fn the_hop_rises_no_more_than_the_room_above_the_icon() {
        let peak = (0..=450)
            .map(|ms| hop_rise(ms as f32 / 1000.0, 32.0, 40.0, true))
            .fold(0.0f32, f32::max);
        assert!(peak <= max_rise(40.0) + 0.01, "peak {peak}");
        assert!(peak >= max_rise(40.0) * 0.5, "peak {peak}");
        assert_eq!(hop_rise(0.9, 32.0, 40.0, true), 0.0);
    }

    #[test]
    fn an_app_still_opening_keeps_hopping() {
        assert!(hop_rise(HOP_PERIOD_S + 0.25, 32.0, 40.0, false) > max_rise(40.0) * 0.5);
    }

    #[test]
    fn a_launch_starts_a_hop_that_needs_frames() {
        let mut fx = Fx::default();
        fx.launch(7);
        assert!(fx.animating());
        assert!(fx.rise_of(7, 32.0, 40.0, false) >= 0.0);
        assert_eq!(fx.rise_of(8, 32.0, 40.0, false), 0.0);
    }

    #[test]
    fn the_pitch_is_the_smallest_gap_and_defaults_with_one_icon() {
        assert_eq!(pitch_of(&[(1, 20.0), (2, 72.0), (3, 124.0)]), 52.0);
        assert_eq!(pitch_of(&[(3, 124.0), (1, 20.0), (2, 100.0)]), 24.0);
        assert_eq!(pitch_of(&[(1, 20.0)]), DEFAULT_PITCH_PX);
        assert_eq!(pitch_of(&[]), DEFAULT_PITCH_PX);
        assert_eq!(pitch_of(&[(1, 20.0), (2, 20.0)]), DEFAULT_PITCH_PX);
    }

    #[test]
    fn the_pointer_leaving_the_bar_lets_every_icon_back_down_even_without_an_exit_event() {
        let mut fx = Fx::default();
        fx.set_hover(2, true);
        run(&mut fx, 250);
        assert!((fx.scale_of(2) - PEAK_MAGNIFICATION).abs() < 0.015);
        // No `set_hover(2, false)`: the exit event never came.
        fx.clear_hover();
        assert!(fx.animating(), "it needs frames to come back down");
        run(&mut fx, 400);
        assert_eq!(fx.scale_of(2), 1.0);
        assert_eq!(fx.scale_of(1), 1.0);
        assert!(!fx.animating());
    }

    #[test]
    fn clearing_with_nothing_hovered_asks_for_no_frames() {
        let mut fx = Fx::default();
        fx.clear_hover();
        assert!(!fx.animating());
    }

    #[test]
    fn the_resting_size_leaves_room_for_the_fluent_emphasis_in_any_panel() {
        for (cell, icon) in [(40.0, 32.0), (48.0, 36.0), (56.0, 40.0), (64.0, 48.0), (80.0, 48.0)] {
            let rest = rest_scale(cell, icon) * icon;
            assert!(rest * PEAK_MAGNIFICATION <= cell, "cell {cell} icon {icon}: {}", rest * PEAK_MAGNIFICATION);
            assert!((0.5..=1.0).contains(&rest_scale(cell, icon)));
        }
    }

    #[test]
    fn a_taller_panel_makes_the_icons_rest_bigger_and_the_hop_higher() {
        assert!(rest_scale(64.0, 48.0) * 48.0 > rest_scale(40.0, 32.0) * 32.0);
        assert!(max_rise(64.0) > max_rise(40.0));
        assert!((max_rise(40.0) - 3.2).abs() < 0.01);
    }

    #[test]
    fn a_degenerate_panel_does_not_divide_by_zero() {
        assert!((0.5..=1.0).contains(&rest_scale(0.0, 0.0)));
        assert!((0.5..=1.0).contains(&rest_scale(40.0, 0.0)));
    }

    #[test]
    fn a_stale_id_in_the_hover_does_not_panic() {
        let mut fx = Fx::default();
        fx.set_hover(9, true);
        fx.tick(&[(1, 20.0)], 32.0, &|_| false);
        assert_eq!(fx.scale_of(9), 1.0);
    }

    #[test]
    fn pressing_squishes_icon_and_releasing_restores_smoothly() {
        let mut fx = Fx::default();
        fx.set_hover(2, true);
        fx.set_pressed(Some(2));
        run(&mut fx, 200);
        assert!((fx.scale_of(2) - PRESS_SCALE).abs() < 0.02, "pressed {}", fx.scale_of(2));
        fx.set_pressed(None);
        run(&mut fx, 250);
        assert!((fx.scale_of(2) - PEAK_MAGNIFICATION).abs() < 0.02, "released {}", fx.scale_of(2));
    }

    #[test]
    fn pill_snaps_on_first_sync_then_transitions_smoothly_and_settles() {
        let mut fx = Fx::default();
        fx.sync_pills(&[(1, 6.0), (2, 16.0)]);
        assert!(!fx.animating());
        assert_eq!(fx.pill_of(1, 0.0), 6.0);
        assert_eq!(fx.pill_of(2, 0.0), 16.0);

        fx.sync_pills(&[(1, 16.0), (2, 6.0)]);
        assert!(fx.animating());
        run(&mut fx, 300);
        assert!(!fx.animating());
        assert!((fx.pill_of(1, 0.0) - 16.0).abs() < 0.05);
        assert!((fx.pill_of(2, 0.0) - 6.0).abs() < 0.05);
    }
}
