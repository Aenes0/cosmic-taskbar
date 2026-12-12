//! The renderer of the Start menu's embedded button.
use std::sync::atomic::{AtomicBool, Ordering};

/// True when the renderer chosen for the menu is tiny-skia (the CPU).
static CPU: AtomicBool = AtomicBool::new(false);

/// True when the menu draws on the CPU (tiny-skia).
pub fn is_cpu() -> bool {
    CPU.load(Ordering::Relaxed)
}

/// Embedded panel buttons run inside cosmic-panel's nested compositor, where
/// wgpu falls back to broken Mesa EGL and breaks popups; keep them on tiny-skia
/// and remember the original ICED_BACKEND for `--menu` and launched apps.
pub fn init_button() {
    crate::start::BACKEND.get_or_init(|| std::env::var_os("ICED_BACKEND"));
    // SAFETY: nothing else runs yet.
    unsafe { std::env::set_var("ICED_BACKEND", "tiny-skia") };
}
