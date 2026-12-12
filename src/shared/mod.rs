// SPDX-License-Identifier: GPL-3.0-only

//! What the taskbar and the Start menu have in common.

pub mod anim;
pub mod button_zoom;
pub mod cache_cap;
pub mod capture;
pub mod debounce;
pub mod design;
pub mod desktop_exec;
pub mod gpus;
pub mod icon_theme;
#[cfg(test)]
mod guards;
pub mod journal;
pub mod locale;
pub mod logging;
pub mod overlay;
#[cfg(test)]
mod pins;
pub mod preview_card;
pub mod rates;
pub mod ratelimit;
pub mod sd_notify;
pub mod spawn;
pub mod texts;
pub mod tokens;
