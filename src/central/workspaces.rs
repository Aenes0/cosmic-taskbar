// SPDX-License-Identifier: GPL-3.0-only

//! Tiling of the active workspace, as the shell's window worker has it: read from its snapshots
//! and asked of it with `windows::Cmd::SetTiling`. No Wayland connection here.

use cosmic::iced::{
    Subscription,
    futures::{self, SinkExt, channel::mpsc},
    stream,
};
use cosmic::cctk::sctk::reexports::calloop;
use tokio::sync::watch;

use crate::shell::{
    state,
    windows::{Cmd, Snapshot},
};

#[derive(Clone, Debug)]
pub enum Event {
    Ready(calloop::channel::Sender<bool>),
    /// Whether the active workspace tiles its windows.
    Tiling(bool),
}

/// Outside the shell (`state::try_get` is `None`, as in the corner) it says nothing and never
/// ends: a stream that ended would be started again, over and over.
pub fn subscription() -> Subscription<Event> {
    Subscription::run_with(std::any::TypeId::of::<Event>(), |_| {
        stream::channel(4, |mut output: mpsc::Sender<Event>| async move {
            if let Some(shared) = state::try_get() {
                let (tx, rx) = calloop::channel::channel::<bool>();
                _ = output.send(Event::Ready(tx)).await;
                // The sender is the calloop one the host asks for; the shell's commands go
                // through a plain thread that waits on it.
                let cmds = shared.win_cmds.clone();
                std::thread::spawn(move || {
                    while let Ok(tiling) = rx.recv() {
                        if !cmds.send(Cmd::SetTiling(tiling)) {
                            tracing::warn!("tiling: the window worker is between restarts");
                        }
                    }
                });
                follow(output, shared.windows.clone()).await;
            }
            futures::future::pending::<()>().await;
        })
    })
}

/// Tells each change of the active workspace's tiling, once; ends when the shell's feed does.
async fn follow(mut output: mpsc::Sender<Event>, mut windows: watch::Receiver<std::sync::Arc<Snapshot>>) {
    let mut last = None;
    loop {
        let tiling = windows.borrow_and_update().tiling;
        if let Some(tiling) = tiling.filter(|t| Some(*t) != last) {
            last = Some(tiling);
            if output.send(Event::Tiling(tiling)).await.is_err() {
                return;
            }
        }
        if windows.changed().await.is_err() {
            return;
        }
    }
}
