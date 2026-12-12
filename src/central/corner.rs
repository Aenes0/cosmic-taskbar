// SPDX-License-Identifier: GPL-3.0-only

//! The bar's right corner as one applet: the Central (quick settings + clock)
//! and "show desktop" in one process per screen. Each runs as it would alone,
//! taking clicks and the pointer only on its own part, and only this one fits
//! the window. The system tray is left to COSMIC's own Status Area applet so
//! this applet opens zero xdg_popups inside cosmic-panel.

use cosmic::{
    Element, Task, app,
    iced::{self, Subscription, window},
    widget,
};

use std::sync::Mutex;

use zbus::zvariant::OwnedObjectPath;

use crate::central::{
    app::{self as central, App as Central},
    audio::Privacy,
    bar_spacing::BarSpacing,
    layout::{BarItem, PanelIcons, Show},
    services::{
        Battery, Bluetooth, BluetoothDevice, Camera, CameraState, CameraStatus, Network, Peripheral,
        PowerProfiles, Touchpad, VideoDevice, Volume, Vpn,
    },
    show_desktop::{self, ShowDesktop},
    tiles::Tile,
};
use crate::shell::{
    feed::central::{
        BatteryDto, BluetoothDto, CameraDto, CameraStateDto, CornerState, NetworkDto, PeripheralDto, PowerDto,
        ShowDto, SpacingDto, TouchpadDto, VolumeDto,
    },
    part::lift,
};

pub const APP_ID: &str = "io.github.Aenes0.CosmicCentral.Corner";

pub struct Corner {
    core: app::Core,
    central: Central,
    show: ShowDesktop,
}

#[derive(Debug, Clone)]
pub enum Message {
    Central(central::Message),
    Show(show_desktop::Message),
}

impl Corner {
    /// The children read the panel's size and theme from their own copy.
    fn sync(&mut self) {
        let core = self.core.clone();
        *cosmic::Application::core_mut(&mut self.central) = core.clone();
        *cosmic::Application::core_mut(&mut self.show) = core;
    }
}

impl cosmic::Application for Corner {
    type Executor = cosmic::SingleThreadExecutor;
    type Message = Message;
    type Flags = ();
    const APP_ID: &'static str = APP_ID;

    fn init(mut core: app::Core, _flags: ()) -> (Self, app::Task<Message>) {
        // See-through, but no blur behind, as each of them alone.
        core.set_auto_blur(cosmic::core::Auto::System.into());
        let (central, central_task) = central::in_corner(core.clone());
        let (show, show_task) = show_desktop::in_corner(core.clone());
        let mut corner = Self { core, central, show };
        corner.sync();
        let tasks = Task::batch([
            lift(central_task, Message::Central),
            lift(show_task, Message::Show),
        ]);
        (corner, tasks)
    }

    fn core(&self) -> &app::Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut app::Core {
        &mut self.core
    }

    fn style(&self) -> Option<iced::theme::Style> {
        Some(cosmic::applet::style())
    }

    fn update(&mut self, message: Message) -> app::Task<Message> {
        self.sync();
        match message {
            Message::Central(message) => {
                lift(cosmic::Application::update(&mut self.central, message), Message::Central)
            }
            // The embedded "show desktop" asks the shell through the Corner's own link.
            Message::Show(show_desktop::Message::Send(cmd)) => {
                self.central.send_to_shell(cmd);
                cosmic::Task::none()
            }
            Message::Show(message) => {
                lift(cosmic::Application::update(&mut self.show, message), Message::Show)
            }
        }
    }

    // These change the core without a message: the children follow at once.
    fn system_theme_update(
        &mut self,
        _keys: &[&'static str],
        _theme: &cosmic::cosmic_theme::Theme,
    ) -> app::Task<Message> {
        self.sync();
        Task::none()
    }

    fn system_theme_mode_update(
        &mut self,
        _keys: &[&'static str],
        _mode: &cosmic::cosmic_theme::ThemeMode,
    ) -> app::Task<Message> {
        self.sync();
        Task::none()
    }

    fn on_window_resize(&mut self, _id: window::Id, _width: f32, _height: f32) {
        self.sync();
    }

    fn subscription(&self) -> Subscription<Message> {
        Subscription::batch([
            cosmic::Application::subscription(&self.central).map(Message::Central),
            cosmic::Application::subscription(&self.show).map(Message::Show),
        ])
    }

    fn view(&self) -> Element<'_, Message> {
        let parts = [
            self.central.corner_view().map(Message::Central),
            self.show.corner_view().map(Message::Show),
        ];
        let line: Element<'_, Message> = if self.core.applet.is_horizontal() {
            widget::row::with_children(parts).align_y(iced::Alignment::Center).into()
        } else {
            widget::column::with_children(parts).align_x(iced::Alignment::Center).into()
        };
        let mut limits = iced::Limits::NONE.min_width(1.0).min_height(1.0);
        if let Some(b) = self.core.applet.suggested_bounds {
            if b.width as i32 > 0 {
                limits = limits.max_width(b.width);
            }
            if b.height as i32 > 0 {
                limits = limits.max_height(b.height);
            }
        }
        self.core.applet.autosize_window(line).limits(limits).into()
    }
}

/// Every item the bar can show, in a fixed order.
fn all_bar_items() -> Vec<BarItem> {
    let mut items = vec![BarItem::Privacy, BarItem::Notifications];
    items.extend(Tile::ALL.into_iter().map(BarItem::Tile));
    items.extend([BarItem::Network, BarItem::Volume, BarItem::Peripherals, BarItem::Battery, BarItem::Clock]);
    items
}

/// An icon name from the feed as the `&'static str` the services' types hold: each distinct name
/// is kept once, for good (there are a handful).
fn interned(name: &str) -> &'static str {
    static NAMES: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
    let mut names = NAMES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(known) = names.iter().find(|known| **known == name) {
        return known;
    }
    let leaked: &'static str = Box::leak(name.to_owned().into_boxed_str());
    names.push(leaked);
    leaked
}

impl CornerState {
    /// What the app (the shell's Central) knows now, without the tray and the new notifications,
    /// which the app adds.
    pub(crate) fn project(app: &Central) -> Self {
        let items = all_bar_items();
        let camera = &app.camera;
        Self {
            network: NetworkDto {
                wifi_enabled: app.network.wifi_enabled,
                has_wifi: app.network.has_wifi,
                connection: app.network.connection.clone(),
                vpns: app.network.vpns.iter().map(|v| (v.name.clone(), v.active.is_some())).collect(),
            },
            bluetooth: BluetoothDto {
                adapter: app.bluetooth.adapter.is_some(),
                powered: app.bluetooth.powered,
                connected: app.bluetooth.connected.clone(),
                batteries: app
                    .bluetooth
                    .devices
                    .iter()
                    .filter(|d| d.connected)
                    .map(|d| (d.name.clone(), d.battery))
                    .collect(),
            },
            peripherals: app
                .peripherals
                .iter()
                .map(|p| PeripheralDto { name: p.name.clone(), icon: p.icon.to_owned(), percentage: p.percentage })
                .collect(),
            battery: app.battery.as_ref().map(|b| BatteryDto { icon: b.icon.clone(), percentage: b.percentage }),
            volume: app.volume.as_ref().map(|v| VolumeDto { level: v.level, muted: v.muted }),
            microphone: app.microphone,
            brightness: app.brightness,
            power: app.power.as_ref().map(|p| PowerDto { active: p.active.clone(), available: p.available.clone() }),
            do_not_disturb: app.do_not_disturb,
            dark_mode: app.dark_mode,
            inhibited: app.inhibit.is_some(),
            magnifier: app.magnifier,
            inverted: app.screen_filter.map(|(inverted, _)| inverted),
            screen_reader: app.screen_reader,
            hot_edge: app.hot_edge,
            touchpad: app.touchpad.map(|t| match t {
                Touchpad::Enabled => TouchpadDto::Enabled,
                Touchpad::Disabled => TouchpadDto::Disabled,
                Touchpad::DisabledOnExternalMouse => TouchpadDto::DisabledOnExternalMouse,
            }),
            camera: CameraDto {
                iriun_installed: camera.iriun_installed,
                on: camera.on,
                state: camera.status.as_ref().and_then(|s| s.state).map(|s| match s {
                    CameraState::Starting => CameraStateDto::Starting,
                    CameraState::WaitingPhone => CameraStateDto::WaitingPhone,
                    CameraState::Active => CameraStateDto::Active,
                    CameraState::Error => CameraStateDto::Error,
                    CameraState::Stopped => CameraStateDto::Stopped,
                }),
                hw_switch: camera.hw_switch,
                device: camera.devices.first().map(|d| d.name.clone()),
            },
            privacy_camera: app.privacy.camera.clone(),
            privacy_microphone: app.privacy.microphone.clone(),
            show_percentage: app.show_percentage,
            bar_spacing: match app.bar_spacing {
                BarSpacing::Small => SpacingDto::Small,
                BarSpacing::Medium => SpacingDto::Medium,
                BarSpacing::Large => SpacingDto::Large,
            },
            shows: items
                .iter()
                .map(|item| {
                    let show = match app.panel_icons.get(*item) {
                        Show::Always => ShowDto::Always,
                        Show::Active => ShowDto::Active,
                        Show::Never => ShowDto::Never,
                    };
                    (item.id(), show)
                })
                .collect(),
            order: app.panel_icons.ordered(&items).into_iter().map(BarItem::id).collect(),
            new_notifications: 0,
            tray: Vec::new(),
        }
    }

    /// Sets what the corner reads on `app`; what the state does not carry stays as it is. The tray
    /// and the new notifications are the app's own to set.
    pub(crate) fn apply(&self, app: &mut Central) {
        let path = || OwnedObjectPath::default();
        app.network = Network {
            wifi_enabled: self.network.wifi_enabled,
            has_wifi: self.network.has_wifi,
            connection: self.network.connection.clone(),
            details: None,
            vpns: self
                .network
                .vpns
                .iter()
                .map(|(name, on)| Vpn { path: path(), name: name.clone(), active: on.then(path) })
                .collect(),
        };
        app.bluetooth = Bluetooth {
            adapter: self.bluetooth.adapter.then(path),
            powered: self.bluetooth.powered,
            connected: self.bluetooth.connected.clone(),
            devices: self
                .bluetooth
                .batteries
                .iter()
                .map(|(name, battery)| BluetoothDevice {
                    path: path(),
                    name: name.clone(),
                    icon: String::new(),
                    connected: true,
                    battery: *battery,
                })
                .collect(),
        };
        app.peripherals = self
            .peripherals
            .iter()
            .map(|p| Peripheral { name: p.name.clone(), icon: interned(&p.icon), percentage: p.percentage })
            .collect();
        app.battery = self
            .battery
            .as_ref()
            .map(|b| Battery { icon: b.icon.clone(), percentage: b.percentage, ..Battery::default() });
        app.volume = self.volume.as_ref().map(|v| Volume { level: v.level, muted: v.muted });
        app.microphone = self.microphone;
        app.brightness = self.brightness;
        app.power = self
            .power
            .as_ref()
            .map(|p| PowerProfiles { active: p.active.clone(), available: p.available.clone() });
        app.do_not_disturb = self.do_not_disturb;
        app.dark_mode = self.dark_mode;
        app.inhibit = self.inhibited.then_some(0);
        app.magnifier = self.magnifier;
        app.screen_filter = self.inverted.map(|inverted| (inverted, None));
        app.screen_reader = self.screen_reader;
        app.hot_edge = self.hot_edge;
        app.touchpad = self.touchpad.map(|t| match t {
            TouchpadDto::Enabled => Touchpad::Enabled,
            TouchpadDto::Disabled => Touchpad::Disabled,
            TouchpadDto::DisabledOnExternalMouse => Touchpad::DisabledOnExternalMouse,
        });
        app.camera = Camera {
            iriun_installed: self.camera.iriun_installed,
            on: self.camera.on,
            status: self.camera.state.map(|state| CameraStatus {
                state: Some(match state {
                    CameraStateDto::Starting => CameraState::Starting,
                    CameraStateDto::WaitingPhone => CameraState::WaitingPhone,
                    CameraStateDto::Active => CameraState::Active,
                    CameraStateDto::Error => CameraState::Error,
                    CameraStateDto::Stopped => CameraState::Stopped,
                }),
                ..CameraStatus::default()
            }),
            devices: self
                .camera
                .device
                .iter()
                .map(|name| VideoDevice { path: String::new(), name: name.clone(), is_virtual: false })
                .collect(),
            hw_switch: self.camera.hw_switch,
        };
        app.privacy = Privacy { camera: self.privacy_camera.clone(), microphone: self.privacy_microphone.clone() };
        app.show_percentage = self.show_percentage;
        app.bar_spacing = match self.bar_spacing {
            SpacingDto::Small => BarSpacing::Small,
            SpacingDto::Medium => BarSpacing::Medium,
            SpacingDto::Large => BarSpacing::Large,
        };
        let shows = self
            .shows
            .iter()
            .filter_map(|(id, show)| {
                let show = match show {
                    ShowDto::Always => Show::Always,
                    ShowDto::Active => Show::Active,
                    ShowDto::Never => Show::Never,
                };
                Some((BarItem::from_id(id)?, show))
            })
            .collect();
        app.panel_icons = PanelIcons::from_resolved(shows, self.order.clone());
    }
}
