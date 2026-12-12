// SPDX-License-Identifier: GPL-3.0-only

//! Lightweight, non-blocking overlay mutual-exclusion coordinator.
//!
//! Opening any top-level panel overlay (`StartMenu`, `CentralPanels`, or
//! `TaskbarPopups`) immediately dismisses the others so the user never has to
//! click twice or wait for compositor focus-loss races. None of these calls
//! ever spawn a process that is not already running.
//!
//! Inside the shell the overlays are parts of one process: [`serve_locally`] makes
//! [`dismiss_others`] only tell the shell, which closes the other parts itself
//! (`Shell::dismiss_others`). In any other process the others are asked over D-Bus.

use std::sync::OnceLock;

use cosmic::iced::{Subscription, stream};
use futures::SinkExt;
use tokio::sync::{
    Mutex, OnceCell,
    mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
};

/// Which overlay is taking ownership of the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overlay {
    Start,
    Central,
    Taskbar,
}

const START_BUS: &str = "io.github.Aenes0.CosmicStart";
const START_PATH: &str = "/io/github/Aenes0/CosmicStart";
const PANELS_BUS: &str = "io.github.Aenes0.CosmicCentral.Panels";
const PANELS_PATH: &str = "/io/github/Aenes0/CosmicCentral/Panels";

/// The channel of announcements to the shell, when this process is it.
struct Local {
    tx: UnboundedSender<Overlay>,
    rx: Mutex<UnboundedReceiver<Overlay>>,
}

static LOCAL: OnceLock<Local> = OnceLock::new();

/// The shell calls it once, before any overlay opens: from then on `dismiss_others` only
/// announces the owner (see [`announcements`]) and the shell closes the rest.
pub fn serve_locally() {
    LOCAL.get_or_init(|| {
        let (tx, rx) = unbounded_channel();
        Local { tx, rx: Mutex::new(rx) }
    });
}

/// The overlays that opened and announced themselves with `dismiss_others`, for the shell.
pub fn announcements() -> Subscription<Overlay> {
    struct Announcements;
    Subscription::run_with(std::any::TypeId::of::<Announcements>(), |_| {
        stream::channel(8, |mut output: futures::channel::mpsc::Sender<Overlay>| async move {
            if let Some(local) = LOCAL.get() {
                let mut rx = local.rx.lock().await;
                while let Some(owner) = rx.recv().await {
                    if output.send(owner).await.is_err() {
                        break;
                    }
                }
            }
            // Ending the stream would only make iced start it again, in a loop.
            futures::future::pending::<()>().await;
        })
    })
}

/// Asks the panels' host (a process of its own until the shell hosts the panels) to close.
pub async fn close_panels() {
    send_dbus_close(PANELS_BUS, PANELS_PATH).await;
}

async fn session_bus() -> Option<&'static zbus::Connection> {
    static BUS: OnceCell<zbus::Connection> = OnceCell::const_new();
    BUS.get_or_try_init(zbus::Connection::session).await.ok()
}

async fn send_dbus_close(bus_name: &'static str, path: &'static str) {
    let Some(conn) = session_bus().await else {
        return;
    };
    let Ok(msg) = zbus::Message::method_call(path, "Close")
        .and_then(|b| b.destination(bus_name))
        .and_then(|b| b.interface(bus_name))
        .and_then(|b| b.with_flags(zbus::message::Flags::NoReplyExpected))
        .and_then(|b| b.build(&()))
    else {
        return;
    };
    let _ = conn.send(&msg).await;
}

/// Dismisses every other panel overlay asynchronously without blocking UI or
/// starting stopped services. In the shell it only tells the shell who opened.
pub async fn dismiss_others(owner: Overlay) {
    if let Some(local) = LOCAL.get() {
        if local.tx.send(owner).is_err() {
            tracing::warn!("the shell is not listening for overlays: {owner:?} dismissed nothing");
        }
        return;
    }
    // The taskbar's popups live in the shell only: nothing outside it has them to dismiss.
    let dismiss_start = async {
        if owner != Overlay::Start {
            send_dbus_close(START_BUS, START_PATH).await;
        }
    };
    let dismiss_central = async {
        if owner != Overlay::Central {
            close_panels().await;
        }
    };
    tokio::join!(dismiss_start, dismiss_central);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn once_the_shell_listens_an_opening_overlay_is_only_announced() {
        serve_locally();
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        runtime.block_on(dismiss_others(Overlay::Start));
        runtime.block_on(dismiss_others(Overlay::Taskbar));
        let local = LOCAL.get().unwrap();
        let mut rx = local.rx.try_lock().unwrap();
        assert_eq!(rx.try_recv().ok(), Some(Overlay::Start));
        assert_eq!(rx.try_recv().ok(), Some(Overlay::Taskbar));
        assert!(rx.try_recv().is_err());
    }
}
