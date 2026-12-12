// SPDX-License-Identifier: GPL-3.0-only

//! What the shell remembers of each applet identity: the mark (the highest seq the UI applied) and
//! `delivered` (the highest seq handed to the UI, in memory only), the bounded table that holds them,
//! and the `applied.json` file beside the socket that keeps the marks across a restart, written by
//! a single persister task.

use std::collections::HashMap;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tokio::net::UnixListener;
use tokio::sync::{Notify, watch};

use super::proto::{Client, Hello};
use super::server::lock;

/// What each applet identity has applied, beside the socket.
const MARKS_FILE: &str = "applied.json";
/// Identities kept; past it the least recently seen one that is not connected goes.
const MARKS_CAP: usize = 256;

/// Who an applet is across its reconnections. `Ctl` has none: it is one-shot.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Identity {
    client: Client,
    output: String,
    pid: u32,
}

impl Identity {
    pub(super) fn of(hello: &Hello) -> Option<Self> {
        (hello.client != Client::Ctl).then(|| Self {
            client: hello.client,
            output: hello.output.clone(),
            pid: hello.pid,
        })
    }
}

#[derive(Debug)]
struct Entry {
    /// Highest seq the UI applied: what is persisted and what the applet is told with `Ack`.
    mark: u64,
    /// Highest seq handed to the UI, applied or not (never below `mark`; a restart starts it at the
    /// mark). A resend at or below it is not delivered again, whichever connection carries it.
    delivered: u64,
    /// Connections of this identity open right now.
    live: u32,
    /// Recency, from `Table::tick`.
    stamp: u64,
}

#[derive(Debug, Default)]
struct Table {
    entries: HashMap<Identity, Entry>,
    tick: u64,
    /// Bumped by every mark that moves; the persister reports which one it has written.
    generation: u64,
}

impl Table {
    /// Makes room for one more identity: drops the least recently seen one that is not connected.
    fn make_room(&mut self) {
        if self.entries.len() < MARKS_CAP {
            return;
        }
        let oldest = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.live == 0)
            .min_by_key(|(_, entry)| entry.stamp)
            .map(|(identity, _)| identity.clone());
        match oldest {
            Some(identity) => {
                self.entries.remove(&identity);
            }
            None => tracing::debug!("every applet identity in the marks table is connected"),
        }
    }

    fn touch(&mut self, identity: &Identity) -> &mut Entry {
        self.tick += 1;
        let stamp = self.tick;
        if !self.entries.contains_key(identity) {
            self.make_room();
        }
        let entry = self.entries.entry(identity.clone()).or_insert(Entry {
            mark: 0,
            delivered: 0,
            live: 0,
            stamp,
        });
        entry.stamp = stamp;
        entry
    }
}

/// What [`Marks::admit`] decided about a command.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Admission {
    /// Not seen before; `missing` commands before it never arrived.
    New { missing: u64 },
    /// Already delivered. `mark` and `generation` are what the applet may be told is applied.
    Duplicate {
        delivered: u64,
        mark: u64,
        generation: u64,
    },
}

/// What each applet identity has had applied (see the module docs), and how much of it is on disk.
#[derive(Debug)]
pub(super) struct Marks {
    table: Mutex<Table>,
    /// Something changed that the persister has not written.
    dirty: Notify,
    /// The newest `Table::generation` whose marks are on disk.
    pub(super) persisted: watch::Sender<u64>,
}

impl Marks {
    pub(super) fn new(stored: Vec<(Identity, u64)>) -> Self {
        let mut table = Table::default();
        for (identity, mark) in stored.into_iter().take(MARKS_CAP) {
            let entry = table.touch(&identity);
            entry.mark = mark;
            entry.delivered = mark;
        }
        Self {
            table: Mutex::new(table),
            dirty: Notify::new(),
            persisted: watch::channel(0).0,
        }
    }

    /// An applet of `identity` connected: its mark and the current generation.
    pub(super) fn join(&self, identity: &Identity) -> (u64, u64) {
        let mut table = lock(&self.table);
        let generation = table.generation;
        let entry = table.touch(identity);
        entry.live += 1;
        (entry.mark, generation)
    }

    pub(super) fn leave(&self, identity: &Identity) {
        if let Some(entry) = lock(&self.table).entries.get_mut(identity) {
            entry.live = entry.live.saturating_sub(1);
        }
    }

    /// A command with `seq` arrived from an applet of `identity`: is it new? One at or below
    /// `delivered` is a resend of something the UI already has (applied or not): `Duplicate`, with the
    /// mark and generation to tell the applet again what is really applied. Otherwise it is
    /// delivered from now on, and `missing` counts the commands skipped above `delivered`.
    pub(super) fn admit(&self, identity: &Identity, seq: u64) -> Admission {
        let mut table = lock(&self.table);
        let generation = table.generation;
        let entry = table.touch(identity);
        if seq <= entry.delivered {
            return Admission::Duplicate {
                delivered: entry.delivered,
                mark: entry.mark,
                generation,
            };
        }
        let missing = seq - entry.delivered - 1;
        entry.delivered = seq;
        Admission::New { missing }
    }

    /// The UI applied `seq`: the mark moves up to it. Returns the mark and the generation whose
    /// persistence covers it.
    pub(super) fn advance(&self, identity: &Identity, seq: u64) -> (u64, u64) {
        let mut table = lock(&self.table);
        let entry = table.touch(identity);
        let moved = seq > entry.mark;
        if moved {
            entry.mark = seq;
            entry.delivered = entry.delivered.max(seq);
        }
        let mark = entry.mark;
        if moved {
            table.generation += 1;
            self.dirty.notify_one();
        }
        (mark, table.generation)
    }

    fn snapshot(&self) -> (StoredMarks, u64) {
        let table = lock(&self.table);
        let entries = table
            .entries
            .iter()
            .map(|(identity, entry)| StoredEntry {
                client: identity.client,
                output: identity.output.clone(),
                pid: identity.pid,
                mark: entry.mark,
            })
            .collect();
        (StoredMarks { entries }, table.generation)
    }
}

/// `applied.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct StoredMarks {
    entries: Vec<StoredEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
struct StoredEntry {
    client: Client,
    output: String,
    pid: u32,
    mark: u64,
}

/// `applied.json` beside the socket the listener is bound to; `None` (marks kept in memory only)
/// for a socket without a path.
pub(super) fn marks_path(listener: &UnixListener) -> Option<PathBuf> {
    match listener.local_addr() {
        Ok(addr) => {
            let dir = addr.as_pathname().and_then(Path::parent);
            if dir.is_none() {
                tracing::warn!("the shell socket has no path: applied commands are not persisted");
            }
            dir.map(|dir| dir.join(MARKS_FILE))
        }
        Err(err) => {
            tracing::warn!(
                "cannot tell where the shell socket is ({err}): applied commands are not persisted"
            );
            None
        }
    }
}

/// Reads the marks file. One that is missing is a first start; one that cannot be read starts empty,
/// with a warning.
pub(super) fn load_marks(path: &Path) -> Vec<(Identity, u64)> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => {
            tracing::warn!(
                "cannot read {}: {err}; starting with no marks",
                path.display()
            );
            return Vec::new();
        }
    };
    match serde_json::from_slice::<StoredMarks>(&bytes) {
        Ok(stored) => stored
            .entries
            .into_iter()
            .map(|entry| {
                let identity = Identity {
                    client: entry.client,
                    output: entry.output,
                    pid: entry.pid,
                };
                (identity, entry.mark)
            })
            .collect(),
        Err(err) => {
            tracing::warn!(
                "{} is unreadable: {err}; starting with no marks",
                path.display()
            );
            Vec::new()
        }
    }
}

/// Writes the marks to a temporary file and renames it over `path`, so a reader never sees half.
fn write_marks(path: &Path, marks: &StoredMarks) -> io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec(marks).map_err(io::Error::other)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(&bytes)?;
    drop(file);
    std::fs::rename(&tmp, path)
}

/// The marks' only writer: when something moved, writes the newest state off the async threads
/// (moves that arrive meanwhile are picked up by the next round), then tells the connections which
/// generation is on disk so their `Ack`s can leave.
pub(super) async fn persist_loop(marks: &Marks, path: Option<PathBuf>) {
    let mut failing = false;
    loop {
        marks.dirty.notified().await;
        let (snapshot, generation) = marks.snapshot();
        if let Some(path) = path.clone() {
            let written = tokio::task::spawn_blocking(move || write_marks(&path, &snapshot)).await;
            match written {
                Ok(Ok(())) => failing = false,
                Ok(Err(err)) => report_write_failure(&mut failing, &err),
                Err(err) => report_write_failure(&mut failing, &err),
            }
        }
        // Even after a failure: the mark is good in memory for as long as this shell lives, and
        // holding every Ack back would only make the applets pile up what they have.
        marks.persisted.send_replace(generation);
    }
}

/// One error per streak of failures; the rest at debug.
fn report_write_failure(failing: &mut bool, err: &dyn std::fmt::Display) {
    if std::mem::replace(failing, true) {
        tracing::debug!("cannot write the applied-commands marks: {err}");
    } else {
        tracing::error!("cannot write the applied-commands marks: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // RX.4: the table is bounded; what leaves is the least recent identity that is not connected.
    #[test]
    fn the_marks_table_is_capped_and_never_forgets_a_connected_identity() {
        let marks = Marks::new(Vec::new());
        let identity = |pid: u32| Identity {
            client: Client::Taskbar,
            output: "DP-1".into(),
            pid,
        };
        let connected = identity(1);
        marks.join(&connected);
        marks.advance(&connected, 7);
        for pid in 100..500 {
            let gone = identity(pid);
            marks.join(&gone);
            marks.advance(&gone, 1);
            marks.leave(&gone);
        }
        let table = lock(&marks.table);
        assert!(table.entries.len() <= MARKS_CAP, "{}", table.entries.len());
        assert_eq!(table.entries[&connected].mark, 7);
    }

    fn taskbar() -> Identity {
        Identity {
            client: Client::Taskbar,
            output: "DP-1".into(),
            pid: 1,
        }
    }

    // Item C: delivery and application are two steps; only the second moves the mark.
    #[test]
    fn delivery_moves_delivered_and_only_the_application_moves_the_mark() {
        let marks = Marks::new(vec![(taskbar(), 3)]);
        let identity = taskbar();
        assert_eq!(marks.admit(&identity, 4), Admission::New { missing: 0 });
        assert_eq!(marks.admit(&identity, 7), Admission::New { missing: 2 });
        assert_eq!(
            marks.admit(&identity, 7),
            Admission::Duplicate {
                delivered: 7,
                mark: 3,
                generation: 0
            }
        );
        assert!(matches!(
            marks.admit(&identity, 2),
            Admission::Duplicate { mark: 3, .. }
        ));
        let (mark, generation) = marks.advance(&identity, 4);
        assert_eq!((mark, generation), (4, 1));
        // Applying never lowers `delivered`, and an old application never lowers the mark.
        assert!(matches!(
            marks.admit(&identity, 7),
            Admission::Duplicate {
                delivered: 7,
                mark: 4,
                ..
            }
        ));
        assert_eq!(marks.advance(&identity, 2), (4, 1));
    }
}
