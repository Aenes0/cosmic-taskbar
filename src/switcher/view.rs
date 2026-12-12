// SPDX-License-Identifier: GPL-3.0-only

//! GPU-rendered layer-shell view for the isolated Alt+Tab / Super+Tab switcher.

use std::hash::{Hash, Hasher};
use std::sync::LazyLock;

use cosmic::{
    Apply, Element,
    iced::{
        self, Alignment, Background, Border, Color, ContentFit, Length, Padding,
        advanced::text::{Ellipsize, EllipsizeHeightLimit},
        widget::{column, mouse_area, row, space::horizontal as horizontal_space},
    },
    theme::{self, Button, Container},
    widget::{self, Image, button, container, icon, image::Handle, text},
};

use super::state::{GRID_GAP, GridSpec, LABEL_H, PANEL_PADDING};
use super::{Msg, SwitcherApp};

/// Scrollable ID used to keep the keyboard-selected row in view.
pub static SWITCHER_SCROLL_ID: LazyLock<widget::Id> =
    LazyLock::new(|| widget::Id::new("cosmic-switcher-grid"));

const CARD_PAD: f32 = 8.0;
const CARD_RADIUS: f32 = crate::shared::tokens::POPUP_RADIUS;
const THUMB_RADIUS: f32 = 8.0;
const PANEL_RADIUS: f32 = 18.0;

/// Renders the switcher surface for the active output.
pub fn view<'a>(app: &'a SwitcherApp) -> Element<'a, Msg> {
    let Some(state) = app.switcher.as_ref().filter(|s| s.panel_visible()) else {
        // Transparent placeholder during PANEL_DELAY_MS: grabs keyboard with zero flash.
        return container(horizontal_space())
            .width(Length::Fill)
            .height(Length::Fill)
            .into();
    };

    let spec = app.switcher_grid();
    let total = state.order().len();

    let title = if state.is_sticky() {
        "Visão geral das janelas"
    } else {
        "Alternar janelas"
    };

    let count_badge = container(text(format!("{total}")).size(12.0))
        .padding([2.0, 8.0])
        .class(Container::custom(|theme: &cosmic::Theme| {
            let c = theme.cosmic();
            let mut bg: Color = c.on_bg_color().into();
            bg.a = 0.12;
            container::Style {
                background: Some(Background::Color(bg)),
                text_color: Some(c.on_bg_color().into()),
                border: Border {
                    radius: crate::shared::tokens::RADIUS_PILL.into(),
                    ..Default::default()
                },
                ..Default::default()
            }
        }));

    let mut dim_color: Color = theme::active().cosmic().on_bg_color().into();
    dim_color.a = 0.6;
    let hint = text("Tab navegar · Enter abrir · Esc fechar")
        .size(12.0)
        .class(theme::Text::Color(dim_color));

    let header = row![
        text(title).size(14.0),
        count_badge,
        horizontal_space().width(Length::Fill),
        hint,
    ]
    .spacing(8)
    .align_y(Alignment::Center)
    .width(Length::Fill);

    let body: Element<'a, Msg> = if total == 0 {
        container(text("Nenhuma janela aberta").size(15.0))
            .padding([36, 48])
            .center_x(Length::Fill)
            .into()
    } else {
        let mut rows_vec: Vec<Element<'a, Msg>> = Vec::new();
        let mut current_row: Vec<Element<'a, Msg>> = Vec::new();

        for (idx, id) in state.order().iter().enumerate() {
            let Some(win) = app.windows.get(id) else {
                continue;
            };
            let selected = idx == state.selected_index();
            let hovered = app.hovered.as_deref() == Some(id.as_str());
            current_row.push(window_card(app, win, selected, hovered, &spec));
            if current_row.len() == spec.cols {
                rows_vec.push(
                    row(std::mem::take(&mut current_row))
                        .spacing(GRID_GAP)
                        .align_y(Alignment::Center)
                        .into(),
                );
            }
        }
        if !current_row.is_empty() {
            rows_vec.push(
                row(current_row)
                    .spacing(GRID_GAP)
                    .align_y(Alignment::Center)
                    .into(),
            );
        }

        let grid = column(rows_vec).spacing(GRID_GAP).align_x(Alignment::Start);
        if spec.scrolls {
            let (_, avail_h) = app.switcher_avail();
            widget::scrollable(grid)
                .id(SWITCHER_SCROLL_ID.clone())
                .height(Length::Fixed(avail_h))
                .into()
        } else {
            grid.into()
        }
    };

    let card_w = spec.preview_w + 2.0 * CARD_PAD;
    let shown_cols = total.clamp(1, spec.cols) as f32;
    let panel_inner_w = if total == 0 {
        360.0
    } else {
        shown_cols * card_w + (shown_cols - 1.0) * GRID_GAP
    };

    let panel = container(
        column![header, body]
            .spacing(14)
            .width(Length::Fixed(panel_inner_w)),
    )
    .padding(PANEL_PADDING)
    .class(Container::custom(|theme: &cosmic::Theme| {
        let c = theme.cosmic();
        let mut bg: Color = c.background(false).base.into();
        bg.a = if c.is_dark { 0.92 } else { 0.95 };
        let mut border_col: Color = c.on_bg_color().into();
        border_col.a = if c.is_dark { 0.14 } else { 0.12 };
        container::Style {
            background: Some(Background::Color(bg)),
            text_color: Some(c.on_bg_color().into()),
            border: Border {
                radius: PANEL_RADIUS.into(),
                width: crate::shared::tokens::HAIRLINE_WIDTH,
                color: border_col,
            },
            shadow: crate::shared::tokens::panel_shadow(),
            ..Default::default()
        }
    }));

    // Clicks inside the panel do not dismiss it; scroll wheel cycles selection.
    let panel_interactive = mouse_area(panel)
        .on_press(Msg::Ignore)
        .on_scroll(Msg::OnScroll);

    let centered = container(panel_interactive)
        .width(Length::Fill)
        .height(Length::Fill)
        .center_x(Length::Fill)
        .center_y(Length::Fill);

    // Clicks on the backdrop outside the panel cancel and close.
    let backdrop = mouse_area(
        container(horizontal_space())
            .width(Length::Fill)
            .height(Length::Fill)
            .class(Container::custom(|_| container::Style {
                background: Some(Background::Color(crate::shared::tokens::SCRIM_LIGHT)),
                ..Default::default()
            })),
    )
    .on_press(Msg::Cancel)
    .on_right_press(Msg::Cancel)
    .on_scroll(Msg::OnScroll);

    iced::widget::stack![backdrop, centered].into()
}

/// Everything a window's card draws, owned, so the card can be built from it alone.
/// Its hash is what decides whether the card is drawn again: a new thumbnail, a new title, the
/// selection or the pointer moving to or from it changes the key of that card and of no other.
struct CardKey {
    id: String,
    title: String,
    app_id: String,
    selected: bool,
    hovered: bool,
    /// The window's picture; hashed by its id, never by its pixels.
    thumb: Option<Handle>,
    icon: icon::Handle,
    preview_w: f32,
    preview_h: f32,
}

impl Hash for CardKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id.hash(state);
        self.title.hash(state);
        self.app_id.hash(state);
        self.selected.hash(state);
        self.hovered.hash(state);
        self.thumb.as_ref().map(Handle::id).hash(state);
        self.icon.symbolic.hash(state);
        match &self.icon.data {
            icon::Data::Image(handle) => {
                0u8.hash(state);
                handle.id().hash(state);
            }
            icon::Data::Svg(handle) => {
                1u8.hash(state);
                handle.id().hash(state);
            }
        }
        self.preview_w.to_bits().hash(state);
        self.preview_h.to_bits().hash(state);
    }
}

/// A window's card, drawn again only when its key changes.
fn window_card<'a>(
    app: &'a SwitcherApp,
    win: &'a crate::shell::windows::Win,
    selected: bool,
    hovered: bool,
    spec: &GridSpec,
) -> Element<'a, Msg> {
    let key = CardKey {
        id: win.id.clone(),
        title: win.title.clone(),
        app_id: win.app_id.clone(),
        selected,
        hovered,
        thumb: app.thumbs.get(&win.id).map(|(handle, _, _)| handle.clone()),
        icon: app.icons.get(&win.app_id),
        preview_w: spec.preview_w,
        preview_h: spec.preview_h,
    };
    iced::widget::lazy(key, card).into()
}

fn card(key: &CardKey) -> Element<'static, Msg> {
    let preview_inner: Element<'static, Msg> = match &key.thumb {
        Some(handle) => Image::new(handle.clone())
            .width(Length::Fixed(key.preview_w))
            .height(Length::Fixed(key.preview_h))
            .content_fit(ContentFit::Contain)
            .border_radius(THUMB_RADIUS)
            .into(),
        None => container(icon::icon(key.icon.clone()).size(56))
            .center_x(Length::Fixed(key.preview_w))
            .center_y(Length::Fixed(key.preview_h))
            .into(),
    };

    let preview_box = container(preview_inner)
        .width(Length::Fixed(key.preview_w))
        .height(Length::Fixed(key.preview_h))
        .center_x(Length::Fixed(key.preview_w))
        .center_y(Length::Fixed(key.preview_h))
        .class(Container::custom(|theme: &cosmic::Theme| {
            let mut bg: Color = theme.cosmic().on_bg_color().into();
            bg.a = if theme.cosmic().is_dark { 0.06 } else { 0.05 };
            container::Style {
                background: Some(Background::Color(bg)),
                border: Border {
                    radius: THUMB_RADIUS.into(),
                    ..Default::default()
                },
                ..Default::default()
            }
        }));

    let display_title = if key.title.trim().is_empty() {
        key.app_id.clone()
    } else {
        key.title.clone()
    };

    let title_text = text(display_title)
        .size(13.0)
        .width(Length::Fill)
        .ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)));

    let close_el: Element<'static, Msg> = if key.hovered || key.selected {
        button::custom(icon::from_name("window-close-symbolic").size(12))
            .class(Button::Destructive)
            .padding(4)
            .on_press(Msg::CloseWindow(key.id.clone()))
            .into()
    } else {
        horizontal_space().width(Length::Fixed(20.0)).into()
    };

    let footer = row![icon::icon(key.icon.clone()).size(20), title_text, close_el]
        .spacing(8)
        .align_y(Alignment::Center)
        .width(Length::Fixed(key.preview_w))
        .height(Length::Fixed(LABEL_H));

    let content = column![preview_box, footer]
        .spacing(6)
        .align_x(Alignment::Center);

    let id_press = key.id.clone();
    let id_middle = key.id.clone();
    let id_enter = key.id.clone();

    content
        .apply(button::custom)
        .padding(Padding::from(CARD_PAD))
        .class(card_button_style(key.selected))
        .on_press(Msg::Activate(id_press))
        .apply(mouse_area)
        .on_enter(Msg::Hover(Some(id_enter)))
        .on_exit(Msg::Hover(None))
        .on_middle_press(Msg::CloseWindow(id_middle))
        .into()
}

fn card_button_style(selected: bool) -> Button {
    let make = move |theme: &cosmic::Theme, hovered: bool| {
        let c = theme.cosmic();
        let accent: Color = c.accent_color().into();
        let mut bg: Color = if selected {
            accent
        } else {
            c.on_bg_color().into()
        };
        bg.a = match (selected, hovered) {
            (true, true) => 0.22,
            (true, false) => 0.16,
            (false, true) => 0.08,
            (false, false) => 0.02,
        };
        let mut border_color: Color = if selected {
            accent
        } else {
            c.on_bg_color().into()
        };
        if !selected {
            border_color.a = if hovered { 0.22 } else { 0.06 };
        }
        button::Style {
            background: Some(Background::Color(bg)),
            border_radius: CARD_RADIUS.into(),
            border_width: if selected { 2.5 } else { 1.0 },
            border_color,
            text_color: Some(c.on_bg_color().into()),
            icon_color: Some(c.on_bg_color().into()),
            outline_width: 0.0,
            ..button::Style::new()
        }
    };
    Button::Custom {
        active: Box::new(move |_, theme| make(theme, false)),
        hovered: Box::new(move |_, theme| make(theme, true)),
        pressed: Box::new(move |_, theme| make(theme, true)),
        disabled: Box::new(move |theme| make(theme, false)),
    }
}

#[cfg(test)]
mod tests {
    use std::hash::DefaultHasher;

    use super::*;

    fn key() -> CardKey {
        CardKey {
            id: "w1".to_owned(),
            title: "A title".to_owned(),
            app_id: "app".to_owned(),
            selected: false,
            hovered: false,
            thumb: None,
            icon: icon::from_svg_bytes(&b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>"[..]),
            preview_w: 240.0,
            preview_h: 135.0,
        }
    }

    fn hash_of(key: &CardKey) -> u64 {
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        hasher.finish()
    }

    #[test]
    fn a_card_that_did_not_change_keeps_its_key() {
        assert_eq!(hash_of(&key()), hash_of(&key()));
    }

    #[test]
    fn a_new_thumbnail_changes_the_key_of_its_card() {
        let mut with_thumb = key();
        with_thumb.thumb = Some(Handle::from_rgba(1, 1, vec![0, 0, 0, 255]));
        let mut with_other = key();
        with_other.thumb = Some(Handle::from_rgba(1, 1, vec![0, 0, 0, 255]));
        assert_ne!(hash_of(&key()), hash_of(&with_thumb));
        assert_ne!(hash_of(&with_thumb), hash_of(&with_other));
        // The same picture, cloned, is the same key.
        let mut same = key();
        same.thumb = with_thumb.thumb.clone();
        assert_eq!(hash_of(&with_thumb), hash_of(&same));
    }

    #[test]
    fn selection_hover_title_and_size_each_change_the_key() {
        let base = hash_of(&key());
        let mut selected = key();
        selected.selected = true;
        let mut hovered = key();
        hovered.hovered = true;
        let mut retitled = key();
        retitled.title = "Another".to_owned();
        let mut resized = key();
        resized.preview_w = 300.0;
        for changed in [selected, hovered, retitled, resized] {
            assert_ne!(base, hash_of(&changed));
        }
    }
}
