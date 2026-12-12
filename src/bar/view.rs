// SPDX-License-Identifier: GPL-3.0-only

//! What the bar draws from the shell's `BarState`: the buttons, the line under a running app, the
//! counter and progress over an icon, the overflow lists and their popups. The pure rules of the
//! drawing (the line's length, the counter's label, where on the screen an icon sits) are each the
//! rule the applet had before the shell took the window list over, fixed by a test.

use std::collections::HashMap;

use cosmic::{
    Element,
    applet::{
        Context, Size,
        cosmic_panel_config::{PanelAnchor, PanelSize},
    },
    desktop::{IconSourceExt, fde},
    iced::{
        self, Alignment, Background, Border, Length, Limits, Padding,
        widget::{
            Column, Row, column, mouse_area, row,
            space::{horizontal as horizontal_space, vertical as vertical_space},
        },
        window,
    },
    theme::{self, Button},
    widget::{DndDestination, DndSource, button, container, dnd_source, icon, text},
};

use super::app::{DockItemId, Message, Taskbar};
use super::dnd::DndPathBuf;
use crate::shared::design::tokens::{RADIUS_INDICATOR, RADIUS_ITEM};
use crate::shell::feed::taskbar::BarItem;

/// The drop target of the favorites row.
const DND_FAVORITES: u64 = u64::MAX;
/// The space between the icons of an overflow popup.
const POPUP_SPACING: f32 = 4.0;

#[derive(Debug, Clone)]
pub(super) struct AppletIconData {
    pub(super) icon_size: u16,
    pub(super) icon_spacing: f32,
    /// How thick the line under a running app is, and how long: short when
    /// its windows are in the back, long when one of them is in front, as
    /// on Windows 11.
    pub(super) bar_thickness: f32,
    pub(super) bar_short: f32,
    pub(super) bar_long: f32,
    pub(super) bar_gap: f32,
    pub(super) padding: Padding,
}

impl AppletIconData {
    pub(super) fn new(applet: &Context) -> Self {
        let icon_size = applet.suggested_size(false).0;
        let (major_padding, cross_padding) = applet.suggested_padding(false);
        let (h_padding, v_padding) = if applet.is_horizontal() {
            (major_padding as f32, cross_padding as f32)
        } else {
            (cross_padding as f32, major_padding as f32)
        };
        let icon_spacing = applet.spacing as f32;

        let (bar_thickness, bar_short, bar_long): (f32, f32, f32) = match applet.size {
            Size::Hardcoded(_) => (3.0, 6.0, 16.0),
            Size::PanelSize(ref s) => {
                let size = s.get_applet_icon_size_with_padding(false);
                let medium_size_threshold = PanelSize::M.get_applet_icon_size_with_padding(false);
                if size <= medium_size_threshold {
                    (3.0, 6.0, 16.0)
                } else {
                    (4.0, 8.0, 22.0)
                }
            }
        };
        // The line takes its room from the padding on the panel's edge; on
        // a thin panel, it thins to fit.
        let edge_padding = if applet.is_horizontal() { v_padding } else { h_padding };
        let bar_thickness = bar_thickness.min(edge_padding - 1.).max(2.);
        // Off the screen's edge by a pixel at least, and off the icon by one
        // when there is room for both.
        let bar_gap = if edge_padding >= bar_thickness + 2. { 1. } else { 0. };
        let room = bar_thickness + bar_gap;
        let padding = match applet.anchor {
            PanelAnchor::Top => [v_padding - room, h_padding, v_padding, h_padding],
            PanelAnchor::Bottom => [v_padding, h_padding, v_padding - room, h_padding],
            PanelAnchor::Left => [v_padding, h_padding, v_padding, h_padding - room],
            PanelAnchor::Right => [v_padding, h_padding - room, v_padding, h_padding],
        };
        AppletIconData {
            icon_size,
            icon_spacing,
            bar_thickness,
            bar_short,
            bar_long,
            bar_gap,
            padding: padding.map(|p| p.max(0.)).into(),
        }
    }
}

fn app_list_icon_style(selected: bool, urgent: bool) -> cosmic::theme::Button {
    // An app that wants to be looked at glows orange until it is, as on
    // Windows.
    let urgent_color = |theme: &cosmic::Theme, alpha: f32| {
        let mut c: iced::Color = theme.cosmic().warning_color().into();
        c.a = alpha;
        Some(Background::Color(c))
    };
    Button::Custom {
        active: Box::new(move |focused, theme| {
            let a = button::Catalog::active(theme, focused, selected, &Button::AppletIcon);
            button::Style {
                background: if urgent {
                    urgent_color(theme, 0.45)
                } else if selected {
                    Some(Background::Color(
                        theme.cosmic().icon_button.selected_state_color().into(),
                    ))
                } else {
                    a.background
                },
                ..a
            }
        }),
        hovered: Box::new(move |focused, theme| {
            let h = button::Catalog::hovered(theme, focused, selected, &Button::AppletIcon);
            button::Style {
                background: if urgent { urgent_color(theme, 0.6) } else { h.background },
                ..h
            }
        }),
        disabled: Box::new(|theme| button::Catalog::disabled(theme, &Button::AppletIcon)),
        pressed: Box::new(move |focused, theme| {
            button::Catalog::pressed(theme, focused, selected, &Button::AppletIcon)
        }),
    }
}

/// How long the line under an item should be: none without windows, the long accent one under the
/// app in front on this screen, the short one under any other running app. (Was `item_button` and
/// `sync_pill_targets` in `bar/app.rs`.)
pub fn pill_target(has_windows: bool, focused: bool, short: f32, long: f32) -> f32 {
    match (has_windows, focused) {
        (false, _) => 0.0,
        (true, true) => long,
        (true, false) => short,
    }
}

/// The counter over an icon: the number itself, "99+" above 99. (Was `DockItem::as_icon`.)
pub fn badge_label(count: i64) -> String {
    if count > 99 {
        "99+".to_string()
    } else {
        count.to_string()
    }
}

/// The length of this output's screen along the bar, in logical px: from the sizes the compositor
/// reported (`output name → (width, height)`), or 1920 (horizontal bar) / 1080 (vertical) while
/// it has not said. (Was `Taskbar::icon_screen_center`.)
pub fn screen_len(sizes: &HashMap<String, (i32, i32)>, output_name: &str, horizontal: bool) -> f32 {
    sizes
        .get(output_name)
        .map_or(if horizontal { 1920.0 } else { 1080.0 }, |&(w, h)| {
            if horizontal { w as f32 } else { h as f32 }
        })
}


impl Taskbar {
    /// An app's button: the windows' previews on the pointer when it has windows open, its name
    /// when it hasn't, as on Windows.
    pub(super) fn item_button<'a>(
        &'a self,
        item: &'a BarItem,
        window_id: window::Id,
        tracked: bool,
        interaction_enabled: bool,
    ) -> Element<'a, Message> {
        let applet = &self.core.applet;
        let app_icon = AppletIconData::new(applet);
        let has_windows = !item.windows.is_empty();
        let is_focused = item.windows.iter().any(|w| w.focused);
        let target = pill_target(has_windows, is_focused, app_icon.bar_short, app_icon.bar_long);
        let pill_length = self.fx.pill_of(item.id, target);
        // The button's own height, as the panel gave it: how big the icon may rest and how high
        // it may hop follow it.
        let icon_px = f32::from(app_icon.icon_size);
        let cell_px = self
            .rectangles
            .get(&item.id.into())
            .map_or(icon_px + 8.0, |r| r.height);
        let zoom = (
            crate::bar::fx::rest_scale(cell_px, icon_px) * self.fx.scale_of(item.id),
            self.fx.rise_of(item.id, icon_px, cell_px, has_windows),
        );
        let button = self.icon_button(
            item,
            window_id,
            (tracked, interaction_enabled),
            &app_icon,
            is_focused,
            (zoom, pill_length),
        );
        if has_windows || !interaction_enabled {
            return button;
        }
        let parent = (self.core.main_window_id() != Some(window_id)).then_some(window_id);
        applet
            .applet_tooltip::<Message>(button, item.name.clone(), false, Message::Surface, parent)
            .into()
    }

    /// The icon of `item`: the shell's pre-rasterized picture once it is loaded, the themed icon
    /// by name before that (or when there is no picture for it).
    fn icon_of<'a>(&'a self, item: &'a BarItem, size: u16) -> Element<'a, Message> {
        match self.loaded_icon(item) {
            Some(handle) => cosmic::widget::image(handle.clone())
                .width(size)
                .height(size)
                .into(),
            None => by_name(&item.icon_name, size).into(),
        }
    }

    /// The button proper: icon with its counter and progress, the line under it, the pointer and
    /// drag handling, and the place it takes in the rectangle tracker.
    fn icon_button<'a>(
        &'a self,
        item: &'a BarItem,
        window_id: window::Id,
        (tracked, interaction_enabled): (bool, bool),
        app_icon: &AppletIconData,
        is_focused: bool,
        // How much the icon has grown, how high it hops, and the animated pill length, in px.
        (zoom, animated_bar_length): ((f32, f32), f32),
    ) -> Element<'a, Message> {
        let applet = &self.core.applet;
        let icon_size = f32::from(app_icon.icon_size);
        let id = item.id;

        // Over the icon, as on Windows: the count at the top right, the progress along the
        // bottom.
        let mut layers: Vec<Element<_>> = vec![self.icon_of(item, app_icon.icon_size)];
        if let Some(progress) = item.progress {
            let track = (icon_size - 2.0).max(1.0);
            layers.push(
                container(
                    container(horizontal_space().width(Length::Fixed(0.0)))
                        .width(Length::Fixed((track * progress as f32).max(2.0)))
                        .height(Length::Fixed(3.0))
                        .class(theme::Container::custom(|theme| container::Style {
                            background: Some(Background::Color(
                                theme.cosmic().success_color().into(),
                            )),
                            border: Border {
                                radius: RADIUS_INDICATOR.into(),
                                ..Default::default()
                            },
                            ..Default::default()
                        })),
                )
                .width(Length::Fill)
                .height(Length::Fill)
                .padding([0.0, 1.0])
                .align_x(Alignment::Start)
                .align_y(Alignment::End)
                .into(),
            );
        }
        if let Some(count) = item.count {
            layers.push(
                container(
                    container(text(badge_label(count)).size(9.0).line_height(1.0))
                        .center_x(Length::Shrink)
                        .padding([1.0, 3.5])
                        .class(theme::Container::custom(|theme| container::Style {
                            text_color: Some(theme.cosmic().accent_text_color().into()),
                            background: Some(Background::Color(
                                theme.cosmic().accent_color().into(),
                            )),
                            border: Border {
                                radius: RADIUS_ITEM.into(),
                                ..Default::default()
                            },
                            ..Default::default()
                        })),
                )
                .width(Length::Fill)
                .height(Length::Fill)
                .align_x(Alignment::End)
                .align_y(Alignment::Start)
                .into(),
            );
        }
        let icon: Element<_> = if layers.len() == 1 {
            layers.remove(0)
        } else {
            container(iced::widget::Stack::with_children(layers))
                .width(Length::Fixed(icon_size))
                .height(Length::Fixed(icon_size))
                .into()
        };

        // Larger and higher on the screen only: its room in the layout is the same.
        let icon: Element<_> = crate::bar::zoomed::Zoomed::new(icon, zoom.0, zoom.1).into();

        // The line under a running app: always there, so the icons don't
        // move; long and in the accent color under the app in front.
        let bar_length = animated_bar_length;
        let (bar_w, bar_h) = if applet.is_horizontal() {
            (bar_length, app_icon.bar_thickness)
        } else {
            (app_icon.bar_thickness, bar_length)
        };
        let thickness = app_icon.bar_thickness;
        let indicator = container(horizontal_space().width(Length::Fixed(0.0)))
            .width(Length::Fixed(bar_w))
            .height(Length::Fixed(bar_h))
            .class(theme::Container::custom(move |theme| container::Style {
                background: (bar_length > 0.5).then(|| {
                    Background::Color(if is_focused {
                        theme.cosmic().accent_color().into()
                    } else {
                        let mut c: iced::Color = theme.cosmic().on_bg_color().into();
                        c.a = 0.55;
                        c
                    })
                }),
                border: Border {
                    radius: (thickness / 2.0).into(),
                    ..Default::default()
                },
                ..Default::default()
            }));
        let indicator = if applet.is_horizontal() {
            container(indicator).center_x(Length::Fixed(icon_size))
        } else {
            container(indicator).center_y(Length::Fixed(icon_size))
        };

        let gap = || -> Element<_> {
            if applet.is_horizontal() {
                vertical_space().height(Length::Fixed(app_icon.bar_gap)).into()
            } else {
                horizontal_space().width(Length::Fixed(app_icon.bar_gap)).into()
            }
        };
        let icon_wrapper: Element<_> = match applet.anchor {
            PanelAnchor::Left => row([indicator.into(), gap(), icon])
                .align_y(Alignment::Center)
                .into(),
            PanelAnchor::Right => row([icon, gap(), indicator.into()])
                .align_y(Alignment::Center)
                .into(),
            PanelAnchor::Top => column([indicator.into(), gap(), icon])
                .align_x(Alignment::Center)
                .into(),
            PanelAnchor::Bottom => column([icon, gap(), indicator.into()])
                .align_x(Alignment::Center)
                .into(),
        };

        let icon_button = button::custom(icon_wrapper)
            .padding(app_icon.padding)
            .selected(is_focused)
            .class(app_list_icon_style(is_focused, item.urgent && !is_focused));

        let icon_button: Element<_> = if interaction_enabled {
            mouse_area(
                // An app with neither window nor `Exec` has nothing to start.
                icon_button
                    .on_press_maybe(
                        (!item.windows.is_empty() || item.exec.is_some())
                            .then_some(Message::Click(id, cosmic::iced::core::mouse::Button::Left)),
                    )
                    .width(Length::Shrink)
                    .height(Length::Shrink),
            )
            .on_right_press(Message::Click(id, cosmic::iced::core::mouse::Button::Right))
            .on_middle_release(Message::Click(id, cosmic::iced::core::mouse::Button::Middle))
            .on_enter(Message::IconHover(id, window_id, true))
            .on_exit(Message::IconHover(id, window_id, false))
            .into()
        } else {
            icon_button.into()
        };

        let icon_button = match (&item.path, interaction_enabled) {
            (Some(path), true) => {
                let path = path.clone();
                let drag_icon = by_name(&item.icon_name, app_icon.icon_size);
                DndSource::with_id(icon_button, cosmic::widget::Id::new("asdfasdfadfs"))
                    .window(window_id)
                    .drag_icon(move |_| {
                        (
                            drag_icon.clone().into(),
                            iced::core::widget::tree::State::None,
                            iced::Vector::ZERO,
                        )
                    })
                    .drag_threshold(16.)
                    .drag_content(move || DndPathBuf(path.clone()))
                    .on_start(Some(Message::StartDrag(id)))
                    .on_cancel(Some(Message::DragFinished))
                    .on_finish(Some(Message::DragFinished))
            }
            _ => dnd_source(icon_button),
        };

        if tracked && let Some(tracker) = self.rectangle_tracker.as_ref() {
            tracker.container(id.into(), icon_button).into()
        } else {
            icon_button.into()
        }
    }

    /// The "more" button that opens an overflow list. It has the same shape as an app's button
    /// (drag source, pointer area, button): a slot of the row that turns from an app into this
    /// button must not meet a state of another kind (the "Downcast widget state" crash when the
    /// bar overflows).
    fn overflow_button(&self, slot: DockItemId, on_press: Message) -> Element<'_, Message> {
        // A distinct ellipsis icon, so it is not confused with the system tray chevron on
        // narrow or portrait monitors.
        let icon = match self.core.applet.anchor {
            PanelAnchor::Top | PanelAnchor::Bottom => "view-more-horizontal-symbolic",
            PanelAnchor::Left | PanelAnchor::Right => "view-more-symbolic",
        };
        let btn = self.core.applet.icon_button(icon).on_press(on_press);
        let btn: DndSource<'_, Message, DndPathBuf> = dnd_source(mouse_area(btn));
        match self.rectangle_tracker.as_ref() {
            Some(tracker) => tracker.container(slot, btn).into(),
            None => btn.into(),
        }
    }

    /// The bar: the pinned apps, then the others that are open, one row (or column).
    pub(super) fn bar_view(&self) -> Element<'_, Message> {
        let applet = &self.core.applet;
        let app_icon = AppletIconData::new(applet);
        let is_horizontal = applet.is_horizontal();
        let (favorite_popup_cutoff, active_popup_cutoff) = self.panel_overflow_lengths();
        let pinned: Vec<&BarItem> = self.state.items.iter().filter(|i| i.pinned).collect();
        let open: Vec<&BarItem> = self.state.items.iter().filter(|i| !i.pinned).collect();

        let mut favorite_to_remove = favorite_popup_cutoff
            .filter(|cutoff| *cutoff < pinned.len())
            .map_or(0, |cutoff| pinned.len() - cutoff + 1);
        let shown: Vec<_> = pinned
            .iter()
            .rev()
            .filter(|f| {
                if favorite_to_remove > 0 && f.windows.is_empty() {
                    favorite_to_remove -= 1;
                    false
                } else {
                    true
                }
            })
            .collect();
        let Some(main_window) = self.core.main_window_id() else {
            return container(horizontal_space()).into();
        };
        let mut favorites: Vec<_> = shown[favorite_to_remove..]
            .iter()
            .rev()
            .map(|item| self.item_button(item, main_window, true, true))
            .collect();

        if favorite_popup_cutoff.is_some_and(|n| n < pinned.len()) {
            favorites.push(self.overflow_button(DockItemId::FavoritesOverflow, Message::OpenFavorites));
        }

        if let Some((item, index)) = self
            .dnd_offer
            .as_ref()
            .and_then(|o| o.item.as_ref().map(|item| (item, o.preview_index)))
        {
            favorites.insert(
                index.min(favorites.len()),
                self.item_button(item, main_window, false, false),
            );
        }

        let mut active: Vec<_> = open[..active_popup_cutoff.map_or(open.len(), |n| {
            if n < open.len() { n.saturating_sub(1) } else { n }
        })]
            .iter()
            .map(|item| self.item_button(item, main_window, true, true))
            .collect();

        if active_popup_cutoff.is_some_and(|n| n < open.len()) {
            active.push(self.overflow_button(DockItemId::ActiveOverflow, Message::OpenActive));
        }

        let window_size = applet.suggested_bounds.as_ref();
        let max_num = if is_horizontal {
            let suggested_width = applet.suggested_size(false).0 + applet.suggested_padding(false).0 * 2;
            window_size
                .map(|w| w.width)
                .map_or(u32::MAX, |b| (b / suggested_width as f32) as u32) as usize
        } else {
            let suggested_height = applet.suggested_size(false).1 + applet.suggested_padding(false).0 * 2;
            window_size
                .map(|w| w.height)
                .map_or(u32::MAX, |b| (b / suggested_height as f32) as u32) as usize
        }
        .max(4);
        if max_num < favorites.len() + active.len() {
            let active_leftover = max_num.saturating_sub(favorites.len());
            favorites.truncate(max_num - active_leftover);
            active.truncate(active_leftover);
        }
        let (favorites, active): (_, Element<_>) = if is_horizontal {
            (
                DndDestination::for_data::<DndPathBuf>(
                    row(favorites).spacing(app_icon.icon_spacing),
                    |_, _| Message::DndDropFinished,
                )
                .drag_id(DND_FAVORITES),
                row(active).spacing(app_icon.icon_spacing).into(),
            )
        } else {
            (
                DndDestination::for_data(
                    column(favorites).spacing(app_icon.icon_spacing),
                    |_data: Option<DndPathBuf>, _| Message::DndDropFinished,
                )
                .drag_id(DND_FAVORITES),
                column(active).spacing(app_icon.icon_spacing).into(),
            )
        };

        let favorites = favorites
            .on_enter(|x, y, _| Message::DndEnter(x, y))
            .on_motion(Message::DndMotion)
            .on_leave(|| Message::DndLeave);

        let show_pinned = !pinned.is_empty() || self.dnd_offer.is_some();
        let content_list: Vec<Element<_>> = if show_pinned && !open.is_empty() {
            vec![favorites.into(), active]
        } else if show_pinned {
            vec![favorites.into()]
        } else if !open.is_empty() {
            vec![active]
        } else {
            vec![
                icon::from_name("com.system76.CosmicAppList")
                    .size(applet.suggested_size(false).0)
                    .into(),
            ]
        };

        let mut content = match &applet.anchor {
            PanelAnchor::Left | PanelAnchor::Right => container(
                Column::with_children(content_list)
                    .spacing(app_icon.icon_spacing)
                    .align_x(Alignment::Center)
                    .height(Length::Shrink)
                    .width(Length::Shrink),
            ),
            PanelAnchor::Top | PanelAnchor::Bottom => container(
                Row::with_children(content_list)
                    .spacing(app_icon.icon_spacing)
                    .align_y(Alignment::Center)
                    .height(Length::Shrink)
                    .width(Length::Shrink),
            ),
        };
        if self.state.items.is_empty() {
            let suggested_size = applet.suggested_size(false);
            content = content.width(suggested_size.0).height(suggested_size.1);
        }

        let mut limits = Limits::NONE.min_width(1.).min_height(1.);
        if let Some(b) = applet.suggested_bounds {
            if b.width as i32 > 0 {
                limits = limits.max_width(b.width);
            }
            if b.height as i32 > 0 {
                limits = limits.max_height(b.height);
            }
        }

        applet.autosize_window(content).limits(limits).into()
    }

    /// The content of one of the applet's own windows: the icon that follows the pointer while an
    /// app is dragged, or an overflow list.
    pub(super) fn window_view(&self, id: window::Id) -> Element<'_, Message> {
        if let Some((_, item)) = self.dnd_source.as_ref().filter(|s| s.0 == id) {
            by_name(&item.icon_name, self.core.applet.suggested_size(false).0).into()
        } else if self.overflow_active_popup == Some(id) {
            let (_, active_popup_cutoff) = self.panel_overflow_lengths();
            let open: Vec<&BarItem> = self.state.items.iter().filter(|i| !i.pinned).collect();
            let take = active_popup_cutoff.map_or(open.len(), |n| {
                if n < open.len() { open.len() - n + 1 } else { 0 }
            });
            let buttons: Vec<_> = open
                .iter()
                .rev()
                .take(take)
                .map(|item| self.item_button(item, id, true, true))
                .collect();
            self.overflow_popup(buttons)
        } else if self.overflow_favorites_popup == Some(id) {
            let (favorite_popup_cutoff, _) = self.panel_overflow_lengths();
            let pinned: Vec<&BarItem> = self.state.items.iter().filter(|i| i.pinned).collect();
            let mut favorite_to_remove = favorite_popup_cutoff
                .filter(|cutoff| *cutoff < pinned.len())
                .map_or(0, |cutoff| pinned.len() - cutoff + 1);
            let mut favorites_extra = Vec::with_capacity(favorite_to_remove);
            let mut favorites: Vec<&BarItem> = pinned
                .iter()
                .rev()
                .filter(|f| {
                    if favorite_to_remove > 0 && f.windows.is_empty() {
                        favorite_to_remove -= 1;
                        true
                    } else {
                        favorites_extra.push(**f);
                        false
                    }
                })
                .copied()
                .collect();
            favorites.extend(favorites_extra[..favorite_to_remove].iter().copied());
            let buttons: Vec<_> = favorites
                .iter()
                .rev()
                .map(|item| self.item_button(item, id, true, true))
                .collect();
            self.overflow_popup(buttons)
        } else {
            let suggested = self.core.applet.suggested_size(false);
            iced::widget::row!()
                .width(Length::Fixed(suggested.0 as f32))
                .height(Length::Fixed(suggested.1 as f32))
                .into()
        }
    }

    /// An overflow list's buttons, side by side (or one above the other) in the applet's popup.
    fn overflow_popup<'a>(&'a self, buttons: Vec<Element<'a, Message>>) -> Element<'a, Message> {
        let content = match &self.core.applet.anchor {
            PanelAnchor::Left | PanelAnchor::Right => container(
                Column::with_children(buttons)
                    .spacing(POPUP_SPACING)
                    .align_x(Alignment::Center)
                    .width(Length::Shrink)
                    .height(Length::Shrink),
            ),
            PanelAnchor::Top | PanelAnchor::Bottom => container(
                Row::with_children(buttons)
                    .spacing(POPUP_SPACING)
                    .align_y(Alignment::Center)
                    .width(Length::Shrink)
                    .height(Length::Shrink),
            ),
        };
        self.core
            .applet
            .popup_container(content)
            .limits(
                Limits::NONE
                    .min_width(1.)
                    .min_height(1.)
                    .max_width(1920.)
                    .max_height(1000.),
            )
            .into()
    }
}

/// The themed icon `name`, `size` px (picked from the 128 px variant), as the bar drew every icon
/// before the shell's pictures: also what shows while a picture loads.
fn by_name(name: &str, size: u16) -> cosmic::widget::Icon {
    cosmic::widget::icon(fde::IconSource::from_unknown(name).as_cosmic_icon())
        // sets the preferred icon size variant
        .size(128)
        .width(size.into())
        .height(size.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_is_absent_without_windows_long_under_the_focused_app_and_short_otherwise() {
        let (short, long) = (6.0, 14.0);
        assert_eq!(pill_target(false, false, short, long), 0.0);
        assert_eq!(
            pill_target(false, true, short, long),
            0.0,
            "focus without windows cannot happen, and would still draw nothing"
        );
        assert_eq!(pill_target(true, true, short, long), long);
        assert_eq!(pill_target(true, false, short, long), short);
    }

    #[test]
    fn the_counter_shows_the_number_up_to_99_and_99_plus_above() {
        assert_eq!(badge_label(0), "0");
        assert_eq!(badge_label(7), "7");
        assert_eq!(badge_label(99), "99");
        assert_eq!(badge_label(100), "99+");
        assert_eq!(badge_label(12_345), "99+");
    }

    #[test]
    fn the_screen_length_is_the_reported_one_or_the_old_fallback() {
        let sizes = HashMap::from([
            ("DP-1".to_string(), (2560, 1440)),
            ("DP-3".to_string(), (3440, 1440)),
        ]);
        assert_eq!(screen_len(&sizes, "DP-3", true), 3440.0, "width on a horizontal bar");
        assert_eq!(screen_len(&sizes, "DP-1", false), 1440.0, "height on a vertical bar");
        assert_eq!(screen_len(&sizes, "HDMI-A-9", true), 1920.0, "unknown output, horizontal");
        assert_eq!(screen_len(&sizes, "HDMI-A-9", false), 1080.0, "unknown output, vertical");
        assert_eq!(screen_len(&HashMap::new(), "DP-1", true), 1920.0);
    }
}
