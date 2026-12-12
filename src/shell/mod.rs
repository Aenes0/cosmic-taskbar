// SPDX-License-Identifier: GPL-3.0-only

//! The single shell: one process (`cosmic-taskbar shell`) that hosts the
//! parts that used to run apart, under one systemd unit.

pub(crate) mod activation;
pub(crate) mod anchor;
pub(crate) mod app;
pub(crate) mod apps;
pub(crate) mod badges;
pub(crate) mod capture;
pub(crate) mod client;
pub(crate) mod ctl;
pub(crate) mod dbus;
pub(crate) mod desktop;
pub(crate) mod feed;
pub(crate) mod guardian;
pub(crate) mod homes;
pub(crate) mod icons;
pub(crate) mod janitor;
pub(crate) mod latency;
pub(crate) mod marks;
pub(crate) mod outputs;
pub(crate) mod part;
pub(crate) mod pinned;
pub(crate) mod proto;
pub(crate) mod queue;
pub(crate) mod selfmeasure;
pub(crate) mod server;
pub(crate) mod services;
pub(crate) mod state;
pub(crate) mod supervisor;
pub(crate) mod surfaces;
pub(crate) mod taskbar;
pub(crate) mod windows;
pub(crate) mod wl_health;

/// The application id of the shell's own Wayland client.
pub const APP_ID: &str = "io.github.Aenes0.CosmicTaskbar.Shell";

/// The environment variable that picks the shell's renderer.
const BACKEND_VAR: &str = "COSMIC_TASKBAR_SHELL_BACKEND";

/// "wgpu" unless COSMIC_TASKBAR_SHELL_BACKEND is exactly "tiny-skia".
pub fn backend(env: Option<&str>) -> &'static str {
    match env {
        Some("tiny-skia") => "tiny-skia",
        _ => "wgpu",
    }
}

/// Sets ICED_BACKEND = backend(..), TOKIO_WORKER_THREADS=4 if unset, the log
/// ("warn,cosmic_taskbar=info,usvg=error"), journal identifier "cosmic-taskbar-shell", then runs `Shell`
/// with Settings no_main_window(true).exit_on_close(false).transparent(true).
pub fn run() -> cosmic::iced::Result {
    // SAFETY: first thing, before the UI runtime and its threads start.
    unsafe {
        std::env::set_var(
            "ICED_BACKEND",
            backend(std::env::var(BACKEND_VAR).ok().as_deref()),
        );
    }
    if std::env::var_os("TOKIO_WORKER_THREADS").is_none() {
        // SAFETY: first thing, before any thread starts.
        unsafe { std::env::set_var("TOKIO_WORKER_THREADS", "4") };
    }
    crate::shared::logging::init(
        "warn,cosmic_taskbar=info,usvg=error",
        &["cosmic::applet", "iced_core::clipboard", "cosmic_config", "sctk"],
    );
    let _ = tracing_log::LogTracer::init();
    crate::shared::journal::own_output("cosmic-taskbar-shell");

    let settings = cosmic::app::Settings::default()
        .no_main_window(true)
        .exit_on_close(false)
        .transparent(true);
    cosmic::app::run::<app::Shell>(settings, ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shell_draws_on_the_gpu_unless_told_otherwise() {
        assert_eq!(backend(None), "wgpu");
        assert_eq!(backend(Some("tiny-skia")), "tiny-skia");
        assert_eq!(backend(Some("nonsense")), "wgpu");
    }
}
