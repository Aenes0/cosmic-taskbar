// SPDX-License-Identifier: GPL-3.0-only

//! What an applet's command means to the popups: its translation to the machine's input, the
//! payload a command carries and the host's way of taking one in.

use std::time::Instant;

use cosmic::{Task, app};

use crate::shell::proto::{Hover, MenuRequest};
use crate::shell::surfaces::{Input, Kind, Request, Token};

use super::host::{HostMsg, TaskbarPopups};

/// What an applet asked of the popups.
#[derive(Debug, Clone)]
pub enum PopupCmd {
    Hover(Option<Hover>),
    Preview(Hover),
    Menu(MenuRequest),
    Dismiss,
}

/// What a command means to the machine (pure).
pub fn to_input(conn: u32, seq: u64, output: &str, cmd: &PopupCmd, now: Instant) -> Input {
    let token = Token { conn, seq };
    let request = |kind, key: &str| Request {
        kind,
        token,
        output: output.to_string(),
        key: key.to_string(),
    };
    match cmd {
        PopupCmd::Hover(Some(h)) => Input::Intent(request(Kind::Preview, &h.app_id), now),
        PopupCmd::Hover(None) => Input::Hide {
            conn,
            upto: seq,
            kind: Some(Kind::Preview),
            at: now,
        },
        PopupCmd::Preview(h) => Input::Show(request(Kind::Preview, &h.app_id), now),
        PopupCmd::Menu(m) => Input::Show(request(Kind::Menu, &m.app_id), now),
        PopupCmd::Dismiss => Input::Hide {
            conn,
            upto: seq,
            kind: None,
            at: now,
        },
    }
}

/// The payload of a command, which a `Request` does not carry.
#[derive(Clone, Copy)]
pub(super) enum Carried<'a> {
    Preview(&'a Hover),
    Menu(&'a MenuRequest),
}

impl PopupCmd {
    fn carried(&self) -> Option<Carried<'_>> {
        match self {
            Self::Hover(Some(h)) | Self::Preview(h) => Some(Carried::Preview(h)),
            Self::Menu(m) => Some(Carried::Menu(m)),
            Self::Hover(None) | Self::Dismiss => None,
        }
    }
}

impl TaskbarPopups {
    pub(super) fn on_cmd(
        &mut self,
        conn: u32,
        seq: u64,
        output: &str,
        cmd: PopupCmd,
    ) -> app::Task<HostMsg> {
        // No windows, nothing to preview.
        let cmd = match cmd {
            PopupCmd::Hover(Some(h)) if h.window_ids.is_empty() => PopupCmd::Hover(None),
            PopupCmd::Preview(h) if h.window_ids.is_empty() => return Task::none(),
            cmd => cmd,
        };
        if let PopupCmd::Hover(h) = &cmd {
            tracing::debug!(
                conn,
                seq,
                app = h.as_ref().map(|h| h.app_id.as_str()),
                "popups: hover command"
            );
        }
        let carried = cmd.carried();
        let task = self.step(to_input(conn, seq, output, &cmd, Instant::now()), carried);
        if let Some(Carried::Preview(h)) = carried {
            self.refresh_preview(h);
        }
        task
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bar::popups::proto::AnchorEdge;

    fn hover(app: &str) -> Hover {
        Hover {
            anchor: AnchorEdge::Bottom,
            icon_center: 120.0,
            app_id: app.into(),
            icon_name: "app-icon".into(),
            window_ids: vec!["w1".into()],
        }
    }

    fn menu(app: &str) -> MenuRequest {
        MenuRequest {
            anchor: AnchorEdge::Bottom,
            icon_center: 120.0,
            app_id: app.into(),
            original_app_id: app.into(),
            app_name: "App".into(),
            icon_name: "app-icon".into(),
            exec: None,
            terminal: false,
            is_pinned: false,
            actions: Vec::new(),
            window_ids: Vec::new(),
        }
    }

    fn request(kind: Kind, seq: u64, key: &str) -> Request {
        Request {
            kind,
            token: Token { conn: 1, seq },
            output: "DP-1".into(),
            key: key.into(),
        }
    }

    #[test]
    fn a_hover_is_an_intent_and_its_end_a_hide_of_previews_only() {
        let t = Instant::now();
        assert_eq!(
            to_input(1, 5, "DP-1", &PopupCmd::Hover(Some(hover("app-a"))), t),
            Input::Intent(request(Kind::Preview, 5, "app-a"), t)
        );
        assert_eq!(
            to_input(1, 6, "DP-1", &PopupCmd::Hover(None), t),
            Input::Hide {
                conn: 1,
                upto: 6,
                kind: Some(Kind::Preview),
                at: t
            }
        );
    }

    #[test]
    fn a_group_click_opens_now_and_a_right_click_asks_the_menu() {
        let t = Instant::now();
        assert_eq!(
            to_input(1, 7, "DP-1", &PopupCmd::Preview(hover("app-a")), t),
            Input::Show(request(Kind::Preview, 7, "app-a"), t)
        );
        assert_eq!(
            to_input(1, 8, "DP-1", &PopupCmd::Menu(menu("app-b")), t),
            Input::Show(request(Kind::Menu, 8, "app-b"), t)
        );
    }

    #[test]
    fn dismiss_hides_whatever_this_applet_opened() {
        let t = Instant::now();
        assert_eq!(
            to_input(2, 9, "DP-2", &PopupCmd::Dismiss, t),
            Input::Hide {
                conn: 2,
                upto: 9,
                kind: None,
                at: t
            }
        );
    }
}
