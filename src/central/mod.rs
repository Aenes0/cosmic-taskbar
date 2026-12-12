// SPDX-License-Identifier: GPL-3.0-only

mod app;
pub(crate) mod audio;
mod background;
pub(crate) mod bar_spacing;
mod board;
mod calendar;
pub(crate) mod clipboard;
mod corner;
mod host;
mod i18n;
pub(crate) mod layout;
mod latest;
mod media;
pub(crate) mod monitor;
pub(crate) mod notifications;
mod pages;
pub(crate) mod panels;
pub(crate) mod services;
mod show_desktop;
mod slow;
mod texts;
pub(crate) mod tiles;
mod timing;
mod transition;
pub(crate) mod tray;
pub(crate) mod widgets;
mod workspaces;

pub const APP_ID: &str = "io.github.Aenes0.CosmicCentral";

/// The Central's modes: the main applet, `--corner`, `--monitor` and `--show-desktop`. The panels,
/// the clipboard, the notifications and the tray are the shell's, and `main` answers their old
/// command lines before it gets here.
pub fn run() -> cosmic::iced::Result {
    // A couple of threads do: an applet waits on events, it doesn't crunch;
    // one per core (24 here) only took memory.
    if std::env::var_os("TOKIO_WORKER_THREADS").is_none() {
        // SAFETY: first thing, before any thread starts.
        unsafe { std::env::set_var("TOKIO_WORKER_THREADS", "2") };
    }
    crate::shared::logging::init("warn,cosmic_taskbar=info", &[]);
    // Embedded panel applets run inside cosmic-panel's nested compositor, where
    // wgpu falls back to Mesa EGL and breaks popup rendering (EGL_BAD_ALLOC).
    // The panels (the shell's) connect directly to cosmic-comp on Vulkan GPU.
    // SAFETY: before starting the UI runtime.
    unsafe { std::env::set_var("ICED_BACKEND", "tiny-skia") };
    // The bar's right corner, the tray, the Central and "show desktop" in one.
    if std::env::args().any(|arg| arg == "--corner") {
        return cosmic::applet::run::<corner::Corner>(());
    }
    // The same program is also the "show desktop" button, its own applet.
    if std::env::args().any(|arg| arg == "--show-desktop") {
        return cosmic::applet::run::<show_desktop::ShowDesktop>(());
    }
    // And the system monitor, at the bar's other end.
    if std::env::args().any(|arg| arg == "--monitor") {
        return cosmic::applet::run::<monitor::Monitor>(());
    }
    cosmic::applet::run::<app::App>(())
}
