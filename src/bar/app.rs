// Copyright 2023 System76 <info@system76.com>, 2026 Aenes0
// SPDX-License-Identifier: GPL-3.0-only

//! The taskbar applet: it draws the `BarState` the shell publishes for its output and tells the
//! shell what the user did (clicks, hover, menu, drops). It owns no window list, no desktop
//! entries, no configuration and no Wayland connection of its own: everything it knows arrives
//! through [`shell_link`], and nothing in `update`, `view` or `subscription` reads the disk or
//! opens a bus.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use cosmic::{
    Element, Task, app,
    cctk::wayland_client::protocol::wl_output::WlOutput,
    iced::{
        self, Subscription,
        event::listen_with,
        platform_specific::shell::commands::popup::destroy_popup,
        runtime::core::event,
        window,
    },
    surface,
    widget::{
        image::Handle,
        rectangle_tracker::{RectangleTracker, RectangleUpdate, rectangle_tracker_subscription},
    },
};
use rustc_hash::FxHashMap;
use tokio::time::sleep;

use super::dnd::{DndOffer, DndPathBuf};
use super::overflow::Overflow;
use super::shell_link;
use super::view::{AppletIconData, pill_target, screen_len};
use crate::shell::client::{self, ClientEvent, ClientHandle};
use crate::shell::feed::taskbar::{BarItem, BarState};
use crate::shell::icons;
use crate::shell::proto::{AppletCmd, Geometry, Hello, Hover, ShellEvent, Topic};

/// One frame of the icons' zoom and hop: 60 Hz, on a bar a few dozen px tall.
const FX_FRAME: Duration = Duration::from_millis(8);
/// How long after the applet starts `COSMIC_TASKBAR_PREVIEW` opens its preview.
const PREVIEW_ON_START_AFTER: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DockItemId {
    Item(u32),
    ActiveOverflow,
    FavoritesOverflow,
}

impl From<u32> for DockItemId {
    fn from(id: u32) -> Self {
        DockItemId::Item(id)
    }
}

impl From<usize> for DockItemId {
    fn from(id: usize) -> Self {
        DockItemId::Item(id as u32)
    }
}

#[derive(Default)]
pub struct Taskbar {
    pub(super) core: cosmic::app::Core,
    /// What the shell last sent for this output, and the `rev` it came with.
    pub(super) state: BarState,
    rev: Option<u64>,
    /// The pictures of the icons the state names, loaded off the UI thread (`None`: the file
    /// could not be read, the icon is drawn by name), and the ones already asked for.
    icons: HashMap<PathBuf, Option<Handle>>,
    icons_asked: HashSet<PathBuf>,
    /// The connection to the shell: every command the bar issues goes through it. Commands issued
    /// before the connection task is up wait here, in order, and go on its `Ready`.
    pub(super) shell: shell_link::Link<ClientHandle>,
    /// What the bar introduces itself with; built once, at `init`.
    shell_hello: Option<Hello>,
    /// The last icon size and scale the shell was told about.
    last_geometry: Option<Geometry>,
    pub(super) rectangle_tracker: Option<RectangleTracker<DockItemId>>,
    pub(super) rectangles: FxHashMap<DockItemId, iced::Rectangle>,
    /// The icon being dragged from this bar (the surface of its drag icon), and what is being
    /// dragged over the favorites.
    pub(super) dnd_source: Option<(window::Id, BarItem)>,
    pub(super) dnd_offer: Option<DndOffer>,
    pub(super) overflow_favorites_popup: Option<window::Id>,
    pub(super) overflow_active_popup: Option<window::Id>,
    /// The app button the pointer is on, and the surface it is in.
    hover: Option<(u32, window::Id)>,
    /// `COSMIC_TASKBAR_PREVIEW`: an app whose previews open by themselves once, to take
    /// screenshots.
    preview_on_start: Option<String>,
    /// The icons' zoom under the pointer and the hop of a launching app.
    pub(super) fx: crate::bar::fx::Fx,
    /// Tooltip surfaces confirmed open, so destroys for never-opened tooltips are dropped.
    open_tooltips: rustc_hash::FxHashSet<window::Id>,
    /// The app whose preview this bar last asked the shell for (by hover or by click), until it
    /// told the shell the pointer left or the popups were dismissed.
    preview_shown: Option<u32>,
    /// The logical size of each screen the compositor has told us about, by output name, and the
    /// name each output object had (to forget it when it goes).
    screens: HashMap<String, (i32, i32)>,
    output_names: FxHashMap<WlOutput, String>,
}

#[derive(Debug, Clone)]
pub enum Message {
    /// A press or release on an app's button: left, middle or right.
    Click(u32, cosmic::iced::core::mouse::Button),
    Pressed(window::Id, Option<cosmic::iced::core::mouse::Button>),
    Released(cosmic::iced::core::mouse::Button),
    IconHover(u32, window::Id, bool),
    PointerLeft(window::Id),
    PreviewOnStart,
    /// The shell connection: its handle, its ups and downs, what the shell says.
    Shell(ClientEvent),
    /// The pictures of icons loaded off the UI thread.
    Icons(Vec<(PathBuf, Option<Handle>)>),
    /// A screen the compositor told about (output name, its object, its logical size) or dropped.
    Screen(String, WlOutput, Option<(i32, i32)>),
    ScreenGone(WlOutput),
    CloseRequested(window::Id),
    Rectangle(RectangleUpdate<DockItemId>),
    StartDrag(u32),
    DragFinished,
    DndEnter(f64, f64),
    DndLeave,
    DndMotion(f64, f64),
    DndDropFinished,
    DndData(Option<DndPathBuf>),
    OpenFavorites,
    OpenActive,
    Surface(surface::Action<Message>),
    /// A frame of the icons' zoom and hop.
    FxTick,
    WindowOpened(window::Id),
}

/// A message, some time from now.
fn after(wait: Duration, message: Message) -> Task<cosmic::Action<Message>> {
    Task::perform(sleep(wait), move |()| cosmic::Action::App(message.clone()))
}

impl Taskbar {
    pub(super) fn item(&self, id: u32) -> Option<&BarItem> {
        self.state.items.iter().find(|item| item.id == id)
    }

    pub(super) fn pinned_count(&self) -> usize {
        self.state.items.iter().filter(|item| item.pinned).count()
    }

    /// The ids of the pinned apps as the favorites list has them, in the bar's order.
    pub(super) fn pinned_ids(&self) -> Vec<String> {
        self.state
            .items
            .iter()
            .filter(|item| item.pinned)
            .map(|item| item.original_app_id.clone())
            .collect()
    }

    /// The loaded picture of `item`'s icon, when the shell sent one and it has been read.
    pub(super) fn loaded_icon(&self, item: &BarItem) -> Option<&Handle> {
        item.icon
            .as_ref()
            .and_then(|icon| self.icons.get(&icon.path))
            .and_then(Option::as_ref)
    }

    /// Tells the shell the icon size and scale the bar draws at, when they are not what it was
    /// last told.
    fn send_geometry(&mut self) {
        let geometry = Geometry {
            icon_px: self.core.applet.suggested_size(false).0,
            scale: self.core.scale_factor(),
        };
        if self.last_geometry.as_ref() != Some(&geometry) {
            self.last_geometry = Some(geometry.clone());
            self.shell.send(AppletCmd::Geometry(geometry));
        }
    }

    /// Where on the screen the middle of the icon of item `id` is, along the bar.
    fn icon_screen_center(&self, id: u32) -> Option<f32> {
        let rect = self.rectangles.get(&id.into()).copied()?;
        let horizontal = self.core.applet.is_horizontal();
        let (icon_pos, icon_len) = if horizontal {
            (rect.x, rect.width)
        } else {
            (rect.y, rect.height)
        };
        let bar_total_len = self
            .rectangles
            .values()
            .map(|r| if horizontal { r.x + r.width } else { r.y + r.height })
            .fold(0.0f32, f32::max);
        let screen_len = screen_len(&self.screens, &self.core.applet.output_name, horizontal);
        // Start + Workspaces buttons sit immediately before CosmicTaskbar in plugins_center.
        let slot = f32::from(self.core.applet.suggested_size(true).0)
            + 2.0 * f32::from(self.core.applet.suggested_padding(true).0)
            + self.core.applet.spacing as f32;
        let prefix_len = 2.0 * slot;
        Some(crate::bar::popups::proto::icon_center_on_screen(
            icon_pos,
            icon_len,
            bar_total_len,
            prefix_len,
            screen_len,
        ))
    }

    /// What the shell needs to preview this app's windows from its button: `None` when the app
    /// has no window on this bar or the button has no place on the screen yet.
    fn hover_for(&self, id: u32) -> Option<Hover> {
        let item = self.item(id)?;
        let center = self.icon_screen_center(id)?;
        shell_link::hover_of(item, self.core.applet.anchor.into(), center)
    }

    /// Asks the shell for the app's window previews now.
    fn open_preview(&mut self, id: u32) {
        if let Some(hover) = self.hover_for(id) {
            self.preview_shown = Some(id);
            self.shell.send(AppletCmd::Preview(hover));
        }
    }

    /// The pointer left the preview's button: the shell closes what it opened.
    fn end_preview(&mut self) {
        if self.preview_shown.take().is_some() {
            tracing::debug!("bar: hover ended (end of the preview)");
            self.shell.send(shell_link::on_icon_hover(false, None));
        }
    }

    fn preview_on_start(&mut self) {
        let Some(app_id) = self.preview_on_start.as_deref() else {
            return;
        };
        let found = self
            .state
            .items
            .iter()
            .find(|item| item.app_id == app_id)
            .filter(|item| !item.windows.is_empty())
            .map(|item| item.id);
        if let Some(id) = found.filter(|id| self.rectangles.contains_key(&(*id).into())) {
            self.preview_on_start = None;
            self.open_preview(id);
        }
    }

    /// What a click on the button of item `id` asks of the shell, and what the bar does on its
    /// own side as it asks.
    fn on_click(&mut self, id: u32, button: cosmic::iced::core::mouse::Button) {
        let Some(item) = self.item(id).cloned() else {
            return;
        };
        let center = self.icon_screen_center(id);
        let anchor = self.core.applet.anchor.into();
        let hover = center.and_then(|c| shell_link::hover_of(&item, anchor, c));
        let menu = shell_link::menu_of(&item, anchor, center.unwrap_or_default());
        let Some(cmd) = shell_link::click(&item, button, hover, menu) else {
            return;
        };
        match &cmd {
            // The shell decides whether to raise or minimize: the bar only closes its popups.
            AppletCmd::Window(_) => {
                self.shell.send(cmd);
                self.preview_shown = None;
                self.shell.send(AppletCmd::Dismiss);
            }
            // An app that is not open hops, then starts.
            AppletCmd::Launch(_) if button == cosmic::iced::core::mouse::Button::Left => {
                self.fx.launch(id);
                self.preview_shown = None;
                self.shell.send(AppletCmd::Dismiss);
                self.shell.send(cmd);
            }
            // A new window, at once.
            AppletCmd::Launch(_) => self.shell.send(cmd),
            // As on Windows: a group's click shows its windows.
            AppletCmd::Preview(_) => {
                self.preview_shown = Some(id);
                self.shell.send(cmd);
            }
            AppletCmd::Menu(_) => {
                // The menu is placed from the button's place on the screen.
                if center.is_some() {
                    self.hover = None;
                    self.preview_shown = None;
                    self.shell.send(cmd);
                }
            }
            _ => {}
        }
    }

    /// The line under each app follows its target length: sets it for every item.
    fn sync_pill_targets(&mut self) {
        let app_icon = AppletIconData::new(&self.core.applet);
        let targets: Vec<(u32, f32)> = self
            .state
            .items
            .iter()
            .map(|item| {
                let len = pill_target(
                    !item.windows.is_empty(),
                    item.windows.iter().any(|w| w.focused),
                    app_icon.bar_short,
                    app_icon.bar_long,
                );
                (item.id, len)
            })
            .collect();
        self.fx.sync_pills(&targets);
    }

    /// Takes the shell's `Feed` for the bar: a newer, different state replaces the one drawn.
    fn apply_feed(&mut self, rev: u64, body: serde_json::Value) -> Task<cosmic::Action<Message>> {
        if self.rev.is_some_and(|last| rev <= last) {
            return Task::none();
        }
        let state: BarState = match serde_json::from_value(body) {
            Ok(state) => state,
            Err(err) => {
                tracing::warn!(rev, %err, "the shell sent a bar state this applet cannot read");
                return Task::none();
            }
        };
        self.rev = Some(rev);
        if state == self.state {
            return Task::none();
        }
        self.state = state;
        self.sync_pill_targets();
        self.load_icons()
    }

    /// Reads, off the UI thread, the pictures the state names that are not loaded yet.
    fn load_icons(&mut self) -> Task<cosmic::Action<Message>> {
        let wanted: Vec<icons::IconRef> = self
            .state
            .items
            .iter()
            .filter_map(|item| item.icon.clone())
            .collect();
        let current: HashSet<&PathBuf> = wanted.iter().map(|icon| &icon.path).collect();
        self.icons.retain(|path, _| current.contains(path));
        self.icons_asked.retain(|path| current.contains(path));
        let missing: Vec<icons::IconRef> = wanted
            .iter()
            .filter(|icon| self.icons_asked.insert(icon.path.clone()))
            .cloned()
            .collect();
        if missing.is_empty() {
            return Task::none();
        }
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    missing
                        .into_iter()
                        .map(|icon| {
                            let handle = icons::load(&icon);
                            (icon.path, handle)
                        })
                        .collect::<Vec<_>>()
                })
                .await
                .unwrap_or_default()
            },
            |loaded| cosmic::Action::App(Message::Icons(loaded)),
        )
    }

    /// Close the preview and any overflow list that is open.
    pub(super) fn close_popups(&mut self) -> Task<cosmic::Action<Message>> {
        self.preview_shown = None;
        self.shell.send(AppletCmd::Dismiss);
        let mut commands = Vec::new();
        if let Some(popup) = self.overflow_active_popup.take() {
            commands.push(destroy_popup(popup));
        }
        if let Some(popup) = self.overflow_favorites_popup.take() {
            commands.push(destroy_popup(popup));
        }
        Task::batch(commands)
    }

    fn update_main(&mut self, message: Message) -> app::Task<Message> {
        match message {
            Message::Click(id, button) => self.on_click(id, button),
            Message::IconHover(id, parent_window_id, entering) => {
                self.fx.set_hover(id, entering);
                if entering {
                    // The pointer rests 280 ms before anything shows: that wait is the shell's.
                    self.hover = Some((id, parent_window_id));
                    let hover = self.hover_for(id);
                    tracing::debug!(
                        app = hover.as_ref().map(|h| h.app_id.as_str()),
                        "bar: hover sent"
                    );
                    self.preview_shown = hover.as_ref().map(|_| id);
                    self.shell.send(shell_link::on_icon_hover(true, hover));
                    return Task::none();
                }
                // Stale exit from a previously hovered icon when re-entering the bar
                // on a different icon must NOT clear the new icon's hover.
                if self.hover.is_some_and(|(hovered, _)| hovered == id) {
                    self.hover = None;
                    tracing::debug!("bar: hover ended (pointer left the icon)");
                    self.shell.send(shell_link::on_icon_hover(false, None));
                    self.preview_shown = None;
                } else if self.hover.is_none() && self.preview_shown == Some(id) {
                    self.end_preview();
                }
            }
            Message::PreviewOnStart => self.preview_on_start(),
            Message::PointerLeft(id) => {
                // Out of the bar, so out of every icon: the zoom comes back down.
                self.fx.clear_hover();
                if self.hover.is_some_and(|(_, parent)| parent == id) {
                    self.hover = None;
                    tracing::debug!("bar: hover ended (pointer left the bar)");
                    self.shell.send(shell_link::on_icon_hover(false, None));
                    self.preview_shown = None;
                }
            }
            Message::Shell(event) => match event {
                // The handle: everything issued before it goes now, in order.
                ClientEvent::Ready(handle) => self.shell.ready(handle),
                // The client resends its state by itself after a drop. A shell that comes back
                // may count its revisions from the start again: the next feed is taken.
                ClientEvent::Down => self.rev = None,
                ClientEvent::Up => {}
                ClientEvent::Event(ShellEvent::Feed {
                    topic: Topic::Bar,
                    rev,
                    body,
                }) => return self.apply_feed(rev, body),
                ClientEvent::Event(event) => {
                    tracing::trace!("shell event: {event:?}");
                }
            },
            Message::Icons(loaded) => {
                for (path, handle) in loaded {
                    if self.icons_asked.contains(&path) {
                        self.icons.insert(path, handle);
                    }
                }
            }
            Message::Screen(name, output, size) => {
                match size {
                    Some(size) => self.screens.insert(name.clone(), size),
                    None => self.screens.remove(&name),
                };
                self.output_names.insert(output, name);
            }
            Message::ScreenGone(output) => {
                if let Some(name) = self.output_names.remove(&output) {
                    self.screens.remove(&name);
                }
            }
            Message::FxTick => {
                self.sync_pill_targets();
                let items: Vec<(u32, f32)> = self
                    .rectangles
                    .iter()
                    .filter_map(|(k, r)| match k {
                        DockItemId::Item(i) => Some((*i, r.x + r.width / 2.0)),
                        _ => None,
                    })
                    .collect();
                let open: Vec<u32> = items
                    .iter()
                    .map(|(i, _)| *i)
                    .filter(|i| self.item(*i).is_some_and(|item| !item.windows.is_empty()))
                    .collect();
                let icon_px = f32::from(self.core.applet.suggested_size(false).0);
                self.fx.tick(&items, icon_px, &|id| open.contains(&id));
            }
            message @ (Message::StartDrag(_)
            | Message::DragFinished
            | Message::DndEnter(..)
            | Message::DndLeave
            | Message::DndMotion(..)
            | Message::DndDropFinished
            | Message::DndData(_)) => return self.update_dnd(message),
            Message::Rectangle(u) => match u {
                RectangleUpdate::Rectangle(r) => {
                    self.rectangles.insert(r.0, r.1);
                }
                RectangleUpdate::Init(tracker) => {
                    self.rectangle_tracker.replace(tracker);
                }
            },
            Message::CloseRequested(id) => {
                self.open_tooltips.remove(&id);
                if self.overflow_active_popup.is_some_and(|p| p == id) {
                    self.overflow_active_popup = None;
                }
                if self.overflow_favorites_popup.is_some_and(|p| p == id) {
                    self.overflow_favorites_popup = None;
                }
            }
            Message::WindowOpened(id) => {
                let ours = self.core.main_window_id() == Some(id)
                    || self.overflow_active_popup == Some(id)
                    || self.overflow_favorites_popup == Some(id);
                if !ours {
                    self.open_tooltips.insert(id);
                }
            }
            Message::OpenActive => return self.toggle_overflow(Overflow::Active),
            Message::OpenFavorites => return self.toggle_overflow(Overflow::Favorites),
            Message::Pressed(id, button) => {
                if button == Some(cosmic::iced::core::mouse::Button::Right) {
                    self.hover = None;
                    self.fx.set_pressed(None);
                } else if button == Some(cosmic::iced::core::mouse::Button::Left)
                    && let Some((item_id, win_id)) = self.hover
                    && win_id == id
                {
                    self.fx.set_pressed(Some(item_id));
                }
            }
            Message::Released(button) => {
                if button == cosmic::iced::core::mouse::Button::Left {
                    self.fx.set_pressed(None);
                }
            }
            Message::Surface(surface::Action::DestroyPopup(id)) => {
                if self.open_tooltips.remove(&id) {
                    return cosmic::task::message(cosmic::Action::Surface(
                        surface::Action::DestroyPopup(id),
                    ));
                }
            }
            Message::Surface(a) => {
                return cosmic::task::message(cosmic::Action::Surface(a));
            }
        }

        Task::none()
    }
}

impl cosmic::Application for Taskbar {
    type Message = Message;
    type Executor = cosmic::SingleThreadExecutor;
    type Flags = ();
    const APP_ID: &'static str = crate::bar::APP_ID;

    fn init(core: cosmic::app::Core, _flags: Self::Flags) -> (Self, app::Task<Self::Message>) {
        let shell_hello = Some(shell_link::hello(&core.applet.output_name));
        let mut app = Self {
            core,
            shell_hello,
            preview_on_start: std::env::var("COSMIC_TASKBAR_PREVIEW").ok(),
            ..Default::default()
        };
        // Both wait in the link until the connection exists; the client resends them by itself
        // when it reconnects.
        app.shell.send(AppletCmd::Subscribe(vec![Topic::Bar]));
        app.send_geometry();

        let preview_on_start = if app.preview_on_start.is_some() {
            after(PREVIEW_ON_START_AFTER, Message::PreviewOnStart)
        } else {
            Task::none()
        };
        (app, preview_on_start)
    }

    fn core(&self) -> &cosmic::app::Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut cosmic::app::Core {
        &mut self.core
    }

    fn update(&mut self, message: Self::Message) -> app::Task<Self::Message> {
        let task = self.update_main(message);
        self.send_geometry();
        task
    }

    fn view(&self) -> Element<'_, Message> {
        self.bar_view()
    }

    fn view_window(&self, id: window::Id) -> Element<'_, Message> {
        self.window_view(id)
    }

    fn subscription(&self) -> Subscription<Message> {
        let fx_frames = if self.fx.animating() {
            iced::time::every(FX_FRAME).map(|_| Message::FxTick)
        } else {
            Subscription::none()
        };
        // The shell connection, keyed by who this bar is (its output): the `Hello` is built once.
        let shell = match &self.shell_hello {
            Some(hello) => client::subscription(hello.clone()).map(Message::Shell),
            None => Subscription::none(),
        };
        Subscription::batch([
            fx_frames,
            shell,
            listen_with(|e, _, id| match e {
                cosmic::iced::core::Event::PlatformSpecific(event::PlatformSpecific::Wayland(
                    event::wayland::Event::Output(
                        event::wayland::OutputEvent::Created(Some(info))
                        | event::wayland::OutputEvent::InfoUpdate(info),
                        output,
                    ),
                )) => info
                    .name
                    .map(|name| Message::Screen(name, output, info.logical_size)),
                cosmic::iced::core::Event::PlatformSpecific(event::PlatformSpecific::Wayland(
                    event::wayland::Event::Output(event::wayland::OutputEvent::Removed, output),
                )) => Some(Message::ScreenGone(output)),
                cosmic::iced::core::Event::Mouse(
                    cosmic::iced::core::mouse::Event::ButtonPressed(button),
                ) => Some(Message::Pressed(id, Some(button))),
                cosmic::iced::core::Event::Mouse(
                    cosmic::iced::core::mouse::Event::ButtonReleased(button),
                ) => Some(Message::Released(button)),
                cosmic::iced::core::Event::Mouse(cosmic::iced::core::mouse::Event::CursorLeft) => {
                    Some(Message::PointerLeft(id))
                }
                cosmic::iced::core::Event::Window(window::Event::Opened { .. }) => {
                    Some(Message::WindowOpened(id))
                }
                _ => None,
            }),
            rectangle_tracker_subscription(0).map(|update| Message::Rectangle(update.1)),
        ])
    }

    fn style(&self) -> Option<iced::theme::Style> {
        Some(cosmic::applet::style())
    }

    fn on_close_requested(&self, id: window::Id) -> Option<Message> {
        Some(Message::CloseRequested(id))
    }
}

#[cfg(test)]
mod feed_tests {
    use super::*;
    use crate::shell::feed::taskbar::BarWin;

    fn item(id: u32, app: &str, windows: usize) -> BarItem {
        BarItem {
            id,
            app_id: app.into(),
            original_app_id: app.into(),
            name: app.into(),
            icon_name: app.into(),
            icon: None,
            pinned: true,
            windows: (0..windows)
                .map(|n| BarWin {
                    id: format!("{app}-{n}"),
                    title: String::new(),
                    active: false,
                    minimized: false,
                    focused: false,
                })
                .collect(),
            count: None,
            progress: None,
            urgent: false,
            exec: Some(app.into()),
            terminal: false,
            actions: vec![],
            path: None,
        }
    }

    fn feed(items: Vec<BarItem>) -> serde_json::Value {
        serde_json::to_value(BarState { items }).unwrap()
    }

    #[test]
    fn a_newer_and_different_state_replaces_the_one_drawn() {
        let mut bar = Taskbar::default();
        let _ = bar.apply_feed(1, feed(vec![item(0, "files", 0)]));
        assert_eq!(bar.state.items.len(), 1);
        let _ = bar.apply_feed(2, feed(vec![item(0, "files", 2), item(1, "editor", 1)]));
        assert_eq!(bar.state.items.len(), 2);
        assert_eq!(bar.state.items[0].windows.len(), 2);
        assert_eq!(bar.rev, Some(2));
    }

    #[test]
    fn an_old_or_repeated_revision_is_ignored() {
        let mut bar = Taskbar::default();
        let _ = bar.apply_feed(5, feed(vec![item(0, "files", 1)]));
        let _ = bar.apply_feed(5, feed(vec![item(0, "files", 3)]));
        let _ = bar.apply_feed(4, feed(vec![item(0, "files", 3)]));
        assert_eq!(bar.state.items[0].windows.len(), 1, "what was drawn stays");
        assert_eq!(bar.rev, Some(5));
    }

    #[test]
    fn a_state_that_cannot_be_read_keeps_the_last_one_and_its_revision() {
        let mut bar = Taskbar::default();
        let _ = bar.apply_feed(1, feed(vec![item(0, "files", 1)]));
        let _ = bar.apply_feed(2, serde_json::json!({ "items": 7 }));
        assert_eq!(bar.state.items.len(), 1);
        assert_eq!(bar.rev, Some(1), "the broken one did not count as applied");
        let _ = bar.apply_feed(3, feed(vec![item(0, "files", 2)]));
        assert_eq!(bar.state.items[0].windows.len(), 2);
    }

    #[test]
    fn a_shell_that_restarts_may_count_its_revisions_from_the_start() {
        let mut bar = Taskbar::default();
        let _ = bar.apply_feed(900, feed(vec![item(0, "files", 1)]));
        let _ = bar.update_main(Message::Shell(ClientEvent::Down));
        let _ = bar.apply_feed(1, feed(vec![item(0, "files", 2)]));
        assert_eq!(bar.state.items[0].windows.len(), 2);
    }

    #[test]
    fn a_picture_that_the_state_no_longer_names_is_forgotten() {
        let with_icon = |path: &str| {
            let mut it = item(0, "files", 0);
            it.icon = Some(icons::IconRef {
                path: PathBuf::from(path),
                px: 32,
            });
            it
        };
        let mut bar = Taskbar::default();
        let _ = bar.apply_feed(1, feed(vec![with_icon("/run/a.cti")]));
        assert!(bar.icons_asked.contains(&PathBuf::from("/run/a.cti")));
        let _ = bar.update_main(Message::Icons(vec![(PathBuf::from("/run/a.cti"), None)]));
        assert!(bar.icons.contains_key(&PathBuf::from("/run/a.cti")));
        let _ = bar.apply_feed(2, feed(vec![with_icon("/run/b.cti")]));
        assert!(!bar.icons.contains_key(&PathBuf::from("/run/a.cti")));
        assert!(!bar.icons_asked.contains(&PathBuf::from("/run/a.cti")));
        assert!(bar.icons_asked.contains(&PathBuf::from("/run/b.cti")));
    }
}
