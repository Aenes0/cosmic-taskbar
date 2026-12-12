// SPDX-License-Identifier: GPL-3.0-only

//! Taskbar v2 popups (window previews & right-click context menu): layer-shell
//! surfaces directly on cosmic-comp, a part of the shell.

mod cmd;
mod host;
pub mod proto;
mod view;

pub use cmd::PopupCmd;
pub use host::{HostMsg, TaskbarPopups, apply_look};
