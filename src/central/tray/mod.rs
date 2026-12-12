// Copyright 2023 System76 <info@system76.com>, 2026 Aenes0
// SPDX-License-Identifier: GPL-3.0-only

//! The tray, as on Windows 11: background apps (StatusNotifierItem) in the Central's corner. What
//! is left of the standalone applet (a fork of cosmic-applet-status-area, which was never
//! installed) is what the Central uses: the watcher and the items' subscriptions, the config and
//! the items' menu.

pub(crate) mod components;
pub(crate) mod config;
mod identity;
pub(crate) mod subscriptions;

/// The id it had as its own program: the config keeps it.
pub const APP_ID: &str = "io.github.Aenes0.CosmicTray";
