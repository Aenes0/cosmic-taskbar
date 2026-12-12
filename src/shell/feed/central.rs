// SPDX-License-Identifier: GPL-3.0-only

//! What the bar's corner draws, ready: the shell's Central reads the system once and publishes
//! this on `Topic::Central`; each corner applet only applies it and draws. It is a projection with
//! DTOs of its own (nothing here needs `serde` on the services' types): exactly what `bar_button`,
//! `bar_plan`, `tile_state` and their helpers read, and nothing of the panel's pages.
//!
//! Publishing is driven by the panels' part (`central::panels`): nothing here runs on its own.

use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    path::PathBuf,
};

use cosmic::{
    iced::core::{image, svg},
    widget::icon::{self, Data},
};
use serde::{Deserialize, Serialize};

use crate::shell::services::Services;

/// Starts what this feed keeps up to date: nothing to supervise, publishing is driven by the
/// panels' part, which owns the services the state comes from.
pub fn start(_: &mut Services) {}

/// Everything the bar's corner draws, ready: the fields of the Central's `App` that `corner_view()`
/// and the bar strip read, plus the tray's items.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct CornerState {
    pub network: NetworkDto,
    pub bluetooth: BluetoothDto,
    pub peripherals: Vec<PeripheralDto>,
    pub battery: Option<BatteryDto>,
    pub volume: Option<VolumeDto>,
    pub microphone: Option<bool>,
    /// Current and maximum: what a scroll over the battery's icon steps from.
    pub brightness: Option<(i32, i32)>,
    pub power: Option<PowerDto>,
    pub do_not_disturb: bool,
    pub dark_mode: bool,
    pub inhibited: bool,
    pub magnifier: Option<bool>,
    /// Inverted colors, the only part of the screen filter a tile shows.
    pub inverted: Option<bool>,
    pub screen_reader: Option<bool>,
    pub hot_edge: bool,
    pub touchpad: Option<TouchpadDto>,
    pub camera: CameraDto,
    pub privacy_camera: Vec<String>,
    pub privacy_microphone: Vec<String>,
    pub show_percentage: bool,
    pub bar_spacing: SpacingDto,
    /// When each bar item shows, by `BarItem::id`, every item in a fixed order.
    pub shows: Vec<(String, ShowDto)>,
    /// The bar items' ids, in the user's order.
    pub order: Vec<String>,
    /// How many notifications are new since the panel was last open (what the bell counts).
    pub new_notifications: usize,
    pub tray: Vec<TrayIcon>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct NetworkDto {
    pub wifi_enabled: bool,
    pub has_wifi: bool,
    pub connection: Option<(String, String)>,
    /// Name and whether on.
    pub vpns: Vec<(String, bool)>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct BluetoothDto {
    pub adapter: bool,
    pub powered: bool,
    pub connected: Vec<String>,
    /// The connected devices' names and batteries.
    pub batteries: Vec<(String, Option<u8>)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeripheralDto {
    pub name: String,
    pub icon: String,
    pub percentage: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatteryDto {
    pub icon: String,
    pub percentage: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VolumeDto {
    pub level: f32,
    pub muted: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PowerDto {
    pub active: String,
    pub available: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TouchpadDto {
    Enabled,
    Disabled,
    DisabledOnExternalMouse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CameraStateDto {
    Starting,
    WaitingPhone,
    Active,
    Error,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CameraDto {
    pub iriun_installed: bool,
    pub on: bool,
    pub state: Option<CameraStateDto>,
    pub hw_switch: Option<bool>,
    /// The first camera detected: the tile's subtitle.
    pub device: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SpacingDto {
    #[default]
    Small,
    Medium,
    Large,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShowDto {
    Always,
    Active,
    Never,
}

/// A background app on the bar.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrayIcon {
    /// Its id in the shell's Central: what a click names.
    pub id: usize,
    pub key: Option<String>,
    pub title: String,
    /// The icon's file (svg or png), by path.
    pub icon_name: Option<String>,
    /// An icon with no file of its own: RGBA pixels in a file under `$XDG_RUNTIME_DIR/cosmic-taskbar/tray/`.
    pub pixmap: Option<(u32, u32, PathBuf)>,
    /// Drawn in the theme's color, as symbolic icons are.
    pub symbolic: bool,
    /// Its click opens its menu (the app has no action of its own): the applet asks for the panel,
    /// which then opens on the applet's own screen.
    pub menu: bool,
}

/// Whether `now` is worth publishing after `last` was.
pub fn changed(last: Option<&CornerState>, now: &CornerState) -> bool {
    last != Some(now)
}

/// Where the tray's icon files live.
pub(crate) fn tray_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("cosmic-taskbar")
        .join("tray")
}

/// A file named by what it holds: a changed icon is a new path, never a rewritten one.
fn content_path(bytes: &[u8], size: (u32, u32), extension: &str) -> PathBuf {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    size.hash(&mut hasher);
    tray_dir().join(format!("{:016x}.{extension}", hasher.finish()))
}

fn text(path: &std::path::Path) -> String {
    path.to_string_lossy().into_owned()
}

/// An icon as the feed carries it: its file's path, or RGBA pixels' size and file. Nothing is
/// read or written here.
pub(crate) fn describe_icon(handle: &icon::Handle) -> (Option<String>, Option<(u32, u32, PathBuf)>) {
    match &handle.data {
        Data::Svg(handle) => match handle.data() {
            svg::Data::Path(path) => (Some(text(path)), None),
            svg::Data::Bytes(bytes) => (Some(text(&content_path(bytes, (0, 0), "svg"))), None),
        },
        Data::Image(handle) => match handle {
            image::Handle::Path(_, path) => (Some(text(path)), None),
            image::Handle::Bytes(_, bytes) => (Some(text(&content_path(bytes, (0, 0), "img"))), None),
            image::Handle::Rgba { width, height, pixels, .. } => {
                (None, Some((*width, *height, content_path(pixels, (*width, *height), "rgba"))))
            }
        },
    }
}

/// What `describe_icon` points to that is not a file already: its path and content, to write.
pub(crate) fn icon_file(handle: &icon::Handle) -> Option<(PathBuf, Vec<u8>)> {
    match &handle.data {
        Data::Svg(handle) => match handle.data() {
            svg::Data::Bytes(bytes) => Some((content_path(bytes, (0, 0), "svg"), bytes.to_vec())),
            svg::Data::Path(_) => None,
        },
        Data::Image(handle) => match handle {
            image::Handle::Path(..) => None,
            image::Handle::Bytes(_, bytes) => Some((content_path(bytes, (0, 0), "img"), bytes.to_vec())),
            image::Handle::Rgba { width, height, pixels, .. } => {
                Some((content_path(pixels, (*width, *height), "rgba"), pixels.to_vec()))
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::central::panels::CentralApp as App;

    /// A state with something in every field, the items in the canonical form `corner_state` gives.
    fn filled() -> CornerState {
        let mut state = App::idle_for_test().corner_state();
        state.network.connection = Some(("home".into(), "802-11-wireless".into()));
        state.network.has_wifi = true;
        state.network.wifi_enabled = true;
        state.network.vpns = vec![("work".into(), true), ("lab".into(), false)];
        state.bluetooth.adapter = true;
        state.bluetooth.powered = true;
        state.bluetooth.connected = vec!["Mouse".into()];
        state.bluetooth.batteries = vec![("Mouse".into(), Some(80))];
        state.peripherals = vec![PeripheralDto { name: "Mouse".into(), icon: "input-mouse-symbolic".into(), percentage: 80.0 }];
        state.battery = Some(BatteryDto { icon: "battery-good".into(), percentage: 55.0 });
        state.volume = Some(VolumeDto { level: 0.5, muted: false });
        state.microphone = Some(true);
        state.brightness = Some((50, 100));
        state.power = Some(PowerDto { active: "performance".into(), available: vec!["power-saver".into(), "performance".into()] });
        state.do_not_disturb = true;
        state.dark_mode = true;
        state.inhibited = true;
        state.magnifier = Some(false);
        state.inverted = Some(true);
        state.screen_reader = Some(false);
        state.hot_edge = true;
        state.touchpad = Some(TouchpadDto::DisabledOnExternalMouse);
        state.camera = CameraDto {
            iriun_installed: true,
            on: true,
            state: Some(CameraStateDto::Active),
            hw_switch: Some(true),
            device: Some("Webcam".into()),
        };
        state.privacy_camera = vec!["obs".into()];
        state.privacy_microphone = vec!["firefox".into()];
        state.show_percentage = true;
        state.bar_spacing = SpacingDto::Large;
        state.new_notifications = 3;
        state.order.reverse();
        state.shows[0].1 = ShowDto::Never;
        state.tray = vec![
            TrayIcon {
                id: 4,
                key: Some("steam".into()),
                title: "Steam".into(),
                icon_name: Some("/usr/share/icons/steam.svg".into()),
                pixmap: None,
                symbolic: false,
                menu: true,
            },
            TrayIcon {
                id: 7,
                key: None,
                title: "App".into(),
                icon_name: None,
                pixmap: Some((22, 22, "/run/user/1000/cosmic-taskbar/tray/abc.rgba".into())),
                symbolic: true,
                menu: false,
            },
        ];
        state
    }

    #[test]
    fn the_corner_state_survives_the_feed() {
        for state in [CornerState::default(), filled()] {
            let body = serde_json::to_value(&state).unwrap();
            let back: CornerState = serde_json::from_value(body).unwrap();
            assert_eq!(back, state);
        }
    }

    #[test]
    fn applying_a_state_gives_the_same_state_back() {
        let state = filled();
        let mut app = App::idle_for_test();
        app.apply_corner(state.clone());
        assert_eq!(app.corner_state(), state);
    }

    #[test]
    fn a_pixmap_goes_to_a_file_named_by_its_content() {
        let pixels = |byte: u8| icon::from_raster_pixels(2, 2, vec![byte; 16]);
        let (name, pixmap) = describe_icon(&pixels(1));
        let (_, other) = describe_icon(&pixels(2));
        let (width, height, path) = pixmap.expect("pixels have a file");
        assert_eq!((name, width, height), (None, 2, 2));
        assert_ne!(path, other.expect("pixels have a file").2);
        assert_eq!(path.extension().and_then(|e| e.to_str()), Some("rgba"));
        let (file, content) = icon_file(&pixels(1)).expect("pixels are written");
        assert_eq!((file, content), (path, vec![1; 16]));
    }

    #[test]
    fn an_icon_that_is_a_file_is_sent_by_its_path() {
        let handle = icon::from_svg_bytes(b"<svg/>".as_slice());
        let (name, pixmap) = describe_icon(&handle);
        assert!(pixmap.is_none());
        assert!(name.is_some_and(|name| name.ends_with(".svg")));
        let named = icon::Handle::new(false, Data::Svg(svg::Handle::from_path("/usr/share/icons/a.svg")));
        assert_eq!(describe_icon(&named), (Some("/usr/share/icons/a.svg".to_owned()), None));
        assert!(icon_file(&named).is_none());
    }

    #[test]
    fn an_unchanged_state_is_not_published_again() {
        let state = filled();
        assert!(changed(None, &state));
        assert!(!changed(Some(&state), &state.clone()));
        let mut other = state.clone();
        other.new_notifications += 1;
        assert!(changed(Some(&state), &other));
    }
}
