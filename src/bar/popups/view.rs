// SPDX-License-Identifier: GPL-3.0-only

//! What the popups draw (the window preview and the right-click menu) and where their layer
//! surfaces sit.

use cosmic::{
    Element, app,
    desktop::{IconSourceExt, fde},
    iced::{
        Alignment, Length, Limits, Rectangle,
        platform_specific::{
            runtime::wayland::layer_surface::{IcedMargin, IcedOutput, SctkLayerSurfaceSettings},
            shell::commands::layer_surface::{
                Anchor, KeyboardInteractivity, Layer, get_layer_surface,
            },
        },
        widget::{column, lazy, mouse_area, row},
        window,
    },
    widget::{container, divider, icon, menu},
};

use crate::bar::texts::texts;
use crate::shared::design::components::{Box as Surface, menu_item, surface_box};
use crate::shared::preview_card::{self, CardParams};

use super::host::{HostMsg, MenuData, PreviewData, TaskbarPopups};
use super::proto::{
    AnchorEdge, MENU_WIDTH, PREVIEW_MAX_H, PREVIEW_MAX_W, PREVIEW_PADDING, PREVIEW_SPACING,
    clamp_margin,
};

/// The gap between the bar and a popup, and the least a popup keeps from the screen's edge.
const PANEL_GAP: i32 = 8;
const SCREEN_PAD: f32 = 8.0;

impl TaskbarPopups {
    pub(super) fn view_preview<'a>(
        &'a self,
        data: &'a PreviewData,
        horizontal: bool,
    ) -> Element<'a, HostMsg> {
        let app_icon = fde::IconSource::from_unknown(data.icon_name.as_str()).as_cosmic_icon();
        let fade = self.fade.pos.clamp(0.0, 1.0);
        // The pictures are the shell's; a read lock for the length of this build.
        let thumbs = crate::shell::state::get()
            .thumbs
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let cards: Vec<Element<'a, HostMsg>> = data
            .window_ids
            .iter()
            .map(|win_id| {
                let title = self.title_of(win_id);
                let picture = thumbs.get(win_id).cloned();
                let hovered = self.hovered_card.as_deref() == Some(win_id.as_str());
                let lift = self.lifts.get(win_id).map_or(0.0, |s| s.pos);
                // The card is rebuilt only when what it shows changes: its window, title and
                // picture (the handle's id changes with the pixels), the app icon, the pointer
                // on it, and the fade and lift springs (exact bits, so a settled spring is a
                // stable key). A new picture of one window redraws that window's card alone.
                let key = (
                    win_id.clone(),
                    title,
                    picture.as_ref().map(|(handle, _, _)| handle.id()),
                    data.icon_name.clone(),
                    hovered,
                    fade.to_bits(),
                    lift.to_bits(),
                );
                let app_icon = app_icon.clone();
                lazy(key, move |(win_id, title, _, _, hovered, fade, lift)| {
                    preview_card::card(CardParams {
                        picture: picture.clone(),
                        app_icon: app_icon.clone(),
                        title: title.clone(),
                        hovered: *hovered,
                        fade: f32::from_bits(*fade),
                        lift: f32::from_bits(*lift),
                        max_w: PREVIEW_MAX_W,
                        max_h: PREVIEW_MAX_H,
                        on_press: HostMsg::ActivateWindow(win_id.clone()),
                        on_close: HostMsg::CloseWindow(win_id.clone()),
                        on_middle: HostMsg::CloseWindow(win_id.clone()),
                        on_enter: HostMsg::CardHovered(Some(win_id.clone())),
                        on_exit: HostMsg::CardHovered(None),
                    })
                })
                .into()
            })
            .collect();
        drop(thumbs);

        let body: Element<'a, HostMsg> = if horizontal {
            row(cards)
                .spacing(PREVIEW_SPACING)
                .align_y(Alignment::Center)
                .into()
        } else {
            column(cards)
                .spacing(PREVIEW_SPACING)
                .align_x(Alignment::Center)
                .into()
        };

        mouse_area(container(body).padding(PREVIEW_PADDING))
            .on_enter(HostMsg::PreviewHovered(true))
            .on_exit(HostMsg::PreviewHovered(false))
            .into()
    }

    pub(super) fn view_menu<'a>(&'a self, data: &'a MenuData) -> Element<'a, HostMsg> {
        let t = texts();
        let app_icon = fde::IconSource::from_unknown(data.icon_name.as_str()).as_cosmic_icon();
        let mut content =
            menu::menu_column::MenuColumn::with_capacity(8).align_x(Alignment::Center);

        if !data.actions.is_empty() {
            for action in &data.actions {
                let action_icon = action
                    .icon
                    .as_deref()
                    .map(|i| fde::IconSource::from_unknown(i).as_cosmic_icon());
                content = content.push(menu_item(
                    action_icon,
                    action.name.clone(),
                    HostMsg::Exec {
                        exec: action.exec.clone(),
                        app_id: data.app_id.clone(),
                        terminal: data.terminal,
                    },
                ));
            }
            content = content.push(divider::horizontal::light());
        }

        if let Some(exec) = &data.exec {
            content = content.push(menu_item(
                Some(app_icon),
                data.app_name.clone(),
                HostMsg::Exec {
                    exec: exec.clone(),
                    app_id: data.app_id.clone(),
                    terminal: data.terminal,
                },
            ));
        }

        content = content.push(menu_item(
            Some(icon::from_name("view-pin-symbolic").into()),
            if data.is_pinned { t.unpin } else { t.pin },
            HostMsg::TogglePin {
                original_app_id: data.original_app_id.clone(),
                currently_pinned: data.is_pinned,
            },
        ));

        if !data.window_ids.is_empty() {
            let win_ids = data.window_ids.clone();
            let label = if win_ids.len() == 1 {
                t.close_window
            } else {
                t.close_all
            };
            content = content.push(menu_item(
                Some(icon::from_name("window-close-symbolic").into()),
                label,
                HostMsg::CloseAllWindows(win_ids),
            ));
        }

        container(content)
            .width(Length::Fixed(MENU_WIDTH))
            .padding(6)
            .class(surface_box(Surface::Menu))
            .into()
    }

    pub(super) fn compute_placement(
        &self,
        output_name: &str,
        anchor: AnchorEdge,
        icon_center: f32,
        popup_major: f32,
    ) -> (IcedOutput, Anchor, IcedMargin) {
        let info = self.output_info(output_name);
        let output = info.map_or(IcedOutput::Active, |o| IcedOutput::Output(o.output.clone()));
        let screen_major = info.map_or(1920.0, |o| {
            if anchor.is_horizontal() {
                o.width
            } else {
                o.height
            }
        });
        let lead = clamp_margin(icon_center, popup_major, screen_major, SCREEN_PAD);
        let (wl_anchor, margin) = match anchor {
            AnchorEdge::Bottom => (
                Anchor::BOTTOM | Anchor::LEFT,
                IcedMargin {
                    bottom: PANEL_GAP,
                    left: lead,
                    top: 0,
                    right: 0,
                },
            ),
            AnchorEdge::Top => (
                Anchor::TOP | Anchor::LEFT,
                IcedMargin {
                    top: PANEL_GAP,
                    left: lead,
                    bottom: 0,
                    right: 0,
                },
            ),
            AnchorEdge::Left => (
                Anchor::LEFT | Anchor::TOP,
                IcedMargin {
                    left: PANEL_GAP,
                    top: lead,
                    right: 0,
                    bottom: 0,
                },
            ),
            AnchorEdge::Right => (
                Anchor::RIGHT | Anchor::TOP,
                IcedMargin {
                    right: PANEL_GAP,
                    top: lead,
                    left: 0,
                    bottom: 0,
                },
            ),
        };
        (output, wl_anchor, margin)
    }

    pub(super) fn build_layer_surface(
        &self,
        id: window::Id,
        output_name: &str,
        anchor: AnchorEdge,
        icon_center: f32,
        popup_major: f32,
        keyboard: KeyboardInteractivity,
        input_zone: Option<Vec<Rectangle>>,
    ) -> app::Task<HostMsg> {
        let (output, wl_anchor, margin) =
            self.compute_placement(output_name, anchor, icon_center, popup_major);
        get_layer_surface(SctkLayerSurfaceSettings {
            id,
            layer: Layer::Top,
            keyboard_interactivity: keyboard,
            anchor: wl_anchor,
            output,
            namespace: "cosmic-taskbar-popups".into(),
            margin,
            size: None,
            input_zone,
            exclusive_zone: 0,
            size_limits: Limits::NONE.min_width(1.0).min_height(1.0),
            ..Default::default()
        })
    }
}

/// Where a preview surface takes the pointer: nowhere while it is prewarmed (an empty zone, so
/// the 1x1 surface never steals a click), the whole surface (`None`) once it shows.
pub(super) fn preview_input_zone(revealed: bool) -> Option<Vec<Rectangle>> {
    if revealed { None } else { Some(Vec::new()) }
}
