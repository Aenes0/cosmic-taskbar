// SPDX-License-Identifier: GPL-3.0-only

//! The apps that do not fit: how many slots the bar has for each of its two groups, and the
//! popup lists the "more" buttons open for the rest.

use cosmic::{
    Task,
    applet::cosmic_panel_config::PanelAnchor,
    iced::{self, Limits, window},
};

use super::app::{DockItemId, Message, Taskbar};
use super::view::AppletIconData;

/// The two lists an overflow button opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Overflow {
    Favorites,
    Active,
}

impl Taskbar {
    /// Number of apps in the second row: those open and not pinned (the shell sends only the
    /// ones with a window on this bar).
    pub(super) fn active_count(&self) -> usize {
        self.state.items.iter().filter(|item| !item.pinned).count()
    }

    /// Returns the length of the group in the favorite list (and active list) after which items
    /// are displayed in an overflow popup.
    pub(super) fn panel_overflow_lengths(&self) -> (Option<usize>, Option<usize>) {
        let Some(max_major_axis_len) = self.core.applet.suggested_bounds.as_ref().map(|c| {
            // if we have a configure for width and height, we're in a overflow popup
            match self.core.applet.anchor {
                PanelAnchor::Top | PanelAnchor::Bottom => c.width as u32,
                PanelAnchor::Left | PanelAnchor::Right => c.height as u32,
            }
        }) else {
            return (None, None);
        };
        let max_major_axis_len = max_major_axis_len.saturating_sub(1);
        let applet_icon = AppletIconData::new(&self.core.applet);

        let button_total_size = (self.core.applet.suggested_size(false).0
            + self.core.applet.suggested_padding(false).0 * 2
            + applet_icon.icon_spacing as u16)
            .max(1);

        let btn_count = (max_major_axis_len / button_total_size as u32) as usize;
        let pinned_len = self.pinned_count();
        let active_len = self.active_count();
        let favorite_active_cnt = self
            .state
            .items
            .iter()
            .filter(|item| item.pinned && !item.windows.is_empty())
            .count();

        compute_overflow_cutoffs(btn_count, pinned_len, favorite_active_cnt, active_len)
    }

    /// Opens (or, when it is open, closes) the list of the apps that did not fit.
    pub(super) fn toggle_overflow(&mut self, which: Overflow) -> Task<cosmic::Action<Message>> {
        let slot = match which {
            Overflow::Favorites => DockItemId::FavoritesOverflow,
            Overflow::Active => DockItemId::ActiveOverflow,
        };
        let create_new = match which {
            Overflow::Favorites => self.overflow_favorites_popup.is_none(),
            Overflow::Active => self.overflow_active_popup.is_none(),
        };
        let mut cmds = vec![self.close_popups()];
        if !create_new {
            return Task::batch(cmds);
        }
        let new_id = window::Id::unique();
        match which {
            Overflow::Favorites => self.overflow_favorites_popup = Some(new_id),
            Overflow::Active => self.overflow_active_popup = Some(new_id),
        }
        let Some(iced::Rectangle {
            x,
            y,
            width,
            height,
        }) = self.rectangles.get(&slot).copied()
        else {
            return Task::none();
        };
        let Some(main_window) = self.core.main_window_id() else {
            return Task::none();
        };
        cmds.push(cosmic::surface::surface_task(
            cosmic::surface::action::app_popup(
                |_| Default::default(),
                move |app: &mut Self| {
                    let mut popup_settings =
                        app.core
                            .applet
                            .get_popup_settings(main_window, new_id, None, None, None);

                    popup_settings.positioner.anchor_rect = iced::Rectangle::<i32> {
                        x: x as i32,
                        y: y as i32,
                        width: width as i32,
                        height: height as i32,
                    };

                    let applet_suggested_size = app.core.applet.suggested_size(false).0
                        + 2 * app.core.applet.suggested_padding(false).0;
                    let (favorite_popup_cutoff, active_popup_cutoff) = app.panel_overflow_lengths();
                    let (total, cutoff) = match which {
                        Overflow::Favorites => (app.pinned_count(), favorite_popup_cutoff),
                        Overflow::Active => (app.active_count(), active_popup_cutoff),
                    };
                    let popup_applet_count =
                        total.saturating_sub(cutoff.unwrap_or_default().saturating_sub(1)) as f32;
                    let popup_applet_size = applet_suggested_size as f32 * popup_applet_count
                        + 4.0 * (popup_applet_count - 1.);
                    let (max_width, max_height) = match app.core.applet.anchor {
                        PanelAnchor::Top | PanelAnchor::Bottom => {
                            (popup_applet_size, applet_suggested_size as f32)
                        }
                        PanelAnchor::Left | PanelAnchor::Right => {
                            (applet_suggested_size as f32, popup_applet_size)
                        }
                    };
                    popup_settings.positioner.size_limits = Limits::NONE
                        .max_width(max_width)
                        .min_width(1.)
                        .max_height(max_height)
                        .min_height(1.);
                    popup_settings
                },
                None,
            ),
        ));
        Task::batch(cmds)
    }
}

/// Compute `(favorite_cutoff, active_cutoff)` given available button slots `btn_count`.
/// Each returned `Some(k)` means that section may occupy at most `k` total slots
/// (`k - 1` visible icons + 1 overflow button), and `k < section_len` strictly.
/// `None` means the entire section fits without an overflow button.
fn compute_overflow_cutoffs(
    btn_count: usize,
    pinned_len: usize,
    pinned_active_cnt: usize,
    active_len: usize,
) -> (Option<usize>, Option<usize>) {
    if btn_count >= pinned_len + active_len {
        return (None, None);
    }
    let slots = btn_count.max(2);
    if pinned_len == 0 {
        return (None, (slots < active_len).then_some(slots));
    }
    if active_len == 0 {
        return ((slots < pinned_len).then_some(slots), None);
    }
    // Prefer keeping all active windows on this monitor visible while shrinking
    // inactive pinned favorites first.
    if active_len < slots {
        let fav_slots = slots - active_len;
        let fav_cutoff = (fav_slots < pinned_len).then_some(fav_slots);
        return (fav_cutoff, None);
    }
    // Both sections compete for space: keep at least active pinned apps (up to half)
    // and split remaining slots for active windows.
    let half = (slots / 2).max(1);
    let fav_slots = pinned_active_cnt.clamp(1, half).min(pinned_len);
    let act_slots = slots.saturating_sub(fav_slots).max(1);
    (
        (fav_slots < pinned_len).then_some(fav_slots),
        (act_slots < active_len).then_some(act_slots),
    )
}

#[cfg(test)]
mod overflow_tests {
    use super::compute_overflow_cutoffs;

    #[test]
    fn everything_fits_returns_none() {
        assert_eq!(compute_overflow_cutoffs(8, 5, 1, 3), (None, None));
        assert_eq!(compute_overflow_cutoffs(10, 5, 1, 3), (None, None));
        assert_eq!(compute_overflow_cutoffs(5, 5, 0, 0), (None, None));
    }

    #[test]
    fn portrait_keeps_all_local_active_and_shrinks_favorites() {
        // 6 slots available, 5 pinned + 3 active on this monitor -> 3 slots for pinned (2 icons + ...), all 3 active visible
        assert_eq!(compute_overflow_cutoffs(6, 5, 1, 3), (Some(3), None));
        // 5 slots available, 5 pinned + 3 active -> 2 slots for pinned (1 icon + ...), all 3 active visible
        assert_eq!(compute_overflow_cutoffs(5, 5, 1, 3), (Some(2), None));
    }

    #[test]
    fn never_returns_cutoff_ge_section_len() {
        assert_eq!(compute_overflow_cutoffs(4, 1, 1, 5), (None, Some(3)));
        assert_eq!(compute_overflow_cutoffs(3, 0, 0, 5), (None, Some(3)));
        assert_eq!(compute_overflow_cutoffs(3, 5, 0, 0), (Some(3), None));
    }

    #[test]
    fn both_sections_overflow_when_very_narrow() {
        let (fav, act) = compute_overflow_cutoffs(4, 5, 1, 5);
        assert_eq!(fav, Some(1));
        assert_eq!(act, Some(3));
        assert!(fav.unwrap() + act.unwrap() <= 4);
    }

    #[test]
    fn zero_btn_count_does_not_panic() {
        let (fav, act) = compute_overflow_cutoffs(0, 5, 1, 3);
        assert_eq!(fav, Some(1));
        assert_eq!(act, Some(1));
    }
}
