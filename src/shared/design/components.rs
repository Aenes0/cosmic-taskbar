// SPDX-License-Identifier: GPL-3.0-only

//! Components of the design system, built from the tokens: the container of a
//! floating surface, a row of a context menu, and the window preview card.
//! They draw what the shell's surfaces draw today; the surfaces switch to them
//! one area at a time.

use cosmic::{
    Element,
    iced::{
        Alignment, Background, Border, Length, Padding,
        advanced::text::{Ellipsize, EllipsizeHeightLimit},
        widget::{row, space::horizontal as horizontal_space},
    },
    theme::{self, Button, Container},
    widget::{button, container, icon, text},
};

use super::tokens::{
    CARD_RADIUS, HAIRLINE_WIDTH, POPUP_RADIUS, card_shadow, menu_shadow, popup_shadow,
};

// The preview card is part of the system and is named from here too; nothing
// reaches it through here until Tasks 35-37 convert the bar and the menu.
#[allow(unused_imports)]
pub use super::preview_card::{CardParams, Picture, card as preview_card};

/// The kinds of floating surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Box {
    /// A popup the size of a menu or a panel: the Start menu, the tools.
    Popup,
    /// A compact context menu: the taskbar's right-click menu, Win+X.
    Menu,
    /// A card that floats by itself, such as a window preview.
    // No surface is built as a bare card yet: previews go through `preview_card`.
    #[allow(dead_code)]
    Card,
}

/// The container style of a floating surface: radius, hairline border, shadow,
/// background from the theme.
pub fn surface_box(kind: Box) -> Container<'static> {
    Container::custom(move |theme: &cosmic::Theme| {
        let c = theme.cosmic();
        let bg = c.background(theme.transparent);
        let (radius, shadow) = match kind {
            Box::Popup => (POPUP_RADIUS.into(), popup_shadow()),
            // A menu takes the theme's own medium radius.
            Box::Menu => (c.corner_radii.radius_m.into(), menu_shadow()),
            Box::Card => (CARD_RADIUS.into(), card_shadow()),
        };
        container::Style {
            background: Some(Background::Color(bg.base.into())),
            text_color: Some(bg.on.into()),
            icon_color: (kind != Box::Menu).then(|| bg.on.into()),
            border: Border {
                radius,
                width: HAIRLINE_WIDTH,
                color: bg.divider.into(),
            },
            shadow,
            ..Default::default()
        }
    })
}

/// One row of a context menu: optional icon, label, hover and press states
/// (what the taskbar's menu builds today). Without an icon the label keeps the
/// icon's place, so the labels of a menu line up.
pub fn menu_item<'a, M: Clone + 'a>(
    glyph: Option<icon::Handle>,
    label: impl Into<String>,
    on_press: M,
) -> Element<'a, M> {
    let space_xxs = theme::spacing().space_xxs;
    let space_m = theme::spacing().space_m;
    let label = text::body(label.into()).ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)));
    let content: Element<'a, M> = match glyph {
        Some(glyph) => row![icon::icon(glyph).size(16), label]
            .spacing(8)
            .align_y(Alignment::Center)
            .into(),
        None => row![horizontal_space().width(Length::Fixed(16.0)), label]
            .spacing(8)
            .align_y(Alignment::Center)
            .into(),
    };
    button::custom(content)
        .height(20 + 2 * space_xxs)
        .class(Button::MenuItem)
        .padding(Padding::from([space_xxs as f32, space_m as f32]))
        .width(Length::Fill)
        .on_press(on_press)
        .into()
}
