// SPDX-License-Identifier: GPL-3.0-only

//! The shell's side of the applet socket. One task per connection, with one writer inside it. The
//! first frame must be a `Hello`: another protocol version gets `Incompatible` and the connection
//! closes; a compatible one gets `Welcome`, then `Connected` goes up to the UI.
//!
//! Commands are applied once. Per applet identity (client, output, pid; `Ctl` is one-shot and has
//! none) the shell keeps two numbers. `delivered` is the highest seq handed to the UI: a frame at or
//! below it is a resend of something the UI already has and is dropped; a hole above it is counted
//! (`ServerHandle::lost`). The mark is the highest seq the UI has *applied* (it says so with
//! `ServerHandle::applied`): it is written to `applied.json` beside the socket, so a shell killed
//! and started again still knows what its predecessor applied, and the applet is told with `Ack`,
//! which leaves only once the mark covering it is on disk. A command delivered but not applied when
//! the shell dies is therefore resent by the applet and delivered again by the new shell.
//!
//! The replies queued for a connection have a cap too: one that stopped reading (alive, but its
//! socket buffer is full) has the excess dropped and counted (`ServerHandle::events_dropped`) and
//! is cut, to reconnect and resend what was not acknowledged.
//!
//! Feeds are coalesced: a connection that has not read what the shell already wrote only ever gets
//! the newest feed of each topic. The shell keeps the last feed of each topic (and the last one
//! sent to each connection with `publish_to`) and hands it to whoever subscribes, so a new or
//! reconnected applet does not wait for the next change.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::Duration;

use cosmic::iced::{Subscription, stream};
use futures::SinkExt;
use futures::channel::mpsc::Sender;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;
use tokio::task::JoinSet;

use super::activation;
use super::marks::{Admission, Identity, Marks, load_marks, marks_path, persist_loop};
use super::proto::{AppletCmd, Decoder, Frame, Hello, PROTO_VERSION, ShellEvent, Topic, encode};

/// How long a new connection has to say `Hello` before it is closed.
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// Bytes read from a socket at once.
const READ_CHUNK: usize = 16 * 1024;
/// Events queued towards the UI before a connection's reader waits for it.
const EVENTS_CAPACITY: usize = 64;
/// Events (replies) queued for one connection that has not read them; past this the reader is stalled: the
/// event is dropped and the connection is cut (the applet reconnects and resends what was not acknowledged).
const EVENTS_OUT_CAP: usize = 256;
/// First wait before looking again whether a stalled reader caught up; doubles up to the cap.
const FEED_RETRY_FIRST: Duration = Duration::from_millis(1);
const FEED_RETRY_MAX: Duration = Duration::from_millis(100);
/// Pause after a failed `accept` (descriptors exhausted, say) so it does not spin.
const ACCEPT_RETRY: Duration = Duration::from_millis(50);

/// One applet connection, as the shell numbers them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConnId(pub u32);

/// What the server tells the UI.
#[derive(Debug, Clone)]
pub enum ServerEvent {
    /// The server is up; the handle talks back to the connections.
    Ready(ServerHandle),
    /// A compatible applet said `Hello` and got its `Welcome`.
    Connected { conn: ConnId, hello: Hello },
    /// A command from a connected applet (`Hello` excluded).
    Cmd {
        conn: ConnId,
        frame: Frame<AppletCmd>,
    },
    /// The connection ended.
    Gone { conn: ConnId },
}

/// What is shared between the accept loop, the connections and the handles.
#[derive(Debug)]
struct Shared {
    conns: Mutex<HashMap<ConnId, Arc<ConnOut>>>,
    /// The commands each connection has handed to the UI that the UI has not confirmed yet, kept
    /// past the end of the connection until the last one is confirmed.
    awaiting: Mutex<HashMap<ConnId, Awaiting>>,
    /// The last feed published to everyone, per topic. Held while a feed is fanned out and while
    /// one is replayed to a new subscriber, so a replay never overwrites a newer feed.
    latest: Mutex<HashMap<Topic, (u64, serde_json::Value)>>,
    lost: AtomicU64,
    events_dropped: AtomicU64,
    marks: Marks,
}

impl Shared {
    fn new(marks: Marks) -> Self {
        Self {
            conns: Mutex::default(),
            awaiting: Mutex::default(),
            latest: Mutex::default(),
            lost: AtomicU64::new(0),
            events_dropped: AtomicU64::new(0),
            marks,
        }
    }
}

/// Where a connection's commands that the UI has not applied yet will be credited.
#[derive(Debug)]
struct Awaiting {
    identity: Identity,
    /// Commands handed to the UI and not confirmed.
    inflight: u32,
    /// The connection ended; the entry goes with its last unconfirmed command.
    closed: bool,
}

/// What the shell wants written to one connection, and what the connection subscribed to.
#[derive(Debug, Default)]
struct ConnOut {
    queue: Mutex<Outgoing>,
    subs: Mutex<HashSet<Topic>>,
    wake: Notify,
    /// Asks the connection's own task to cut the connection (see [`Outgoing::cut`]).
    cut: Notify,
}

#[derive(Debug, Default)]
struct Outgoing {
    /// Replies and the like: every one is written, in order.
    events: VecDeque<ShellEvent>,
    /// The newest unwritten feed of each topic.
    feeds: HashMap<Topic, (u64, serde_json::Value)>,
    /// The last feed `publish_to` addressed to this connection, per topic (written or not): what a
    /// `Subscribe` is answered with, ahead of the global one.
    last: HashMap<Topic, (u64, serde_json::Value)>,
    /// The newest unwritten `Ack`: the seq, and the marks generation that must be on disk first.
    ack: Option<(u64, u64)>,
    /// The cut has been asked for: the reader stopped reading and `events` hit [`EVENTS_OUT_CAP`].
    cut: bool,
}

impl Outgoing {
    /// Coalesces: only the newest confirmation is ever pending.
    fn confirm(&mut self, upto: u64, generation: u64) {
        self.ack = Some(match self.ack {
            Some((was, since)) => (was.max(upto), since.max(generation)),
            None => (upto, generation),
        });
    }
}

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A poisoned lock only means another thread panicked while holding it; the data is still whole.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Talks to the connections from anywhere (UI, services).
#[derive(Debug, Clone)]
pub struct ServerHandle {
    shared: Arc<Shared>,
}

impl ServerHandle {
    /// Queues `event` for `conn`; never blocks. A connection that is gone drops it, with a log line.
    /// The queue has a cap ([`EVENTS_OUT_CAP`]): an applet that stopped reading and let that many
    /// replies pile up has the excess dropped (counted in [`events_dropped`](Self::events_dropped))
    /// and its connection cut, so the queue never grows without bound; the applet reconnects.
    pub fn send(&self, conn: ConnId, event: ShellEvent) {
        let out = lock(&self.shared.conns).get(&conn).cloned();
        let Some(out) = out else {
            return tracing::debug!("connection {} is gone, event dropped", conn.0);
        };
        let mut queue = lock(&out.queue);
        if queue.events.len() < EVENTS_OUT_CAP {
            queue.events.push_back(event);
            drop(queue);
            out.wake.notify_one();
            return;
        }
        self.shared.events_dropped.fetch_add(1, Ordering::Relaxed);
        if queue.cut {
            return tracing::debug!("connection {} stopped reading: event dropped", conn.0);
        }
        queue.cut = true;
        let unread = queue.events.len();
        drop(queue);
        tracing::warn!(
            "connection {} stopped reading: {unread} events unread, cut",
            conn.0
        );
        out.cut.notify_one();
    }

    /// To every connection subscribed to `topic`; a connection that has not read the previous one
    /// of that topic only ever gets the newest (coalesced, never queued without bound).
    /// It is also kept as the last state of the topic, which a later subscriber is handed.
    pub fn publish(&self, topic: Topic, rev: u64, body: serde_json::Value) {
        let mut latest = lock(&self.shared.latest);
        latest.insert(topic, (rev, body.clone()));
        let subscribed: Vec<Arc<ConnOut>> = lock(&self.shared.conns)
            .values()
            .filter(|out| lock(&out.subs).contains(&topic))
            .cloned()
            .collect();
        for out in subscribed {
            lock(&out.queue).feeds.insert(topic, (rev, body.clone()));
            out.wake.notify_one();
        }
    }

    /// Like [`publish`](Self::publish), for one connection only: coalesced the same way, delivered
    /// only if the connection is subscribed to `topic`, and kept as what that connection is handed
    /// when it subscribes (it wins over the last global feed of the topic). A connection that does
    /// not exist gets nothing.
    pub fn publish_to(&self, conn: ConnId, topic: Topic, rev: u64, body: serde_json::Value) {
        let Some(out) = lock(&self.shared.conns).get(&conn).cloned() else {
            tracing::debug!("connection {} is gone, feed dropped", conn.0);
            return;
        };
        let mut queue = lock(&out.queue);
        queue.last.insert(topic, (rev, body.clone()));
        if lock(&out.subs).contains(&topic) {
            queue.feeds.insert(topic, (rev, body));
            drop(queue);
            out.wake.notify_one();
        }
    }

    /// The UI has dealt with the command `seq` that connection `conn` sent: its applet identity's
    /// mark moves up to it (and is persisted), and the applet is told with an `Ack` once the mark is
    /// on disk: on `conn` if it is still there and on any other live connection of the same
    /// identity (the applet reconnected meanwhile and may be holding the command for a resend).
    /// Works after `conn` has ended. A connection without an identity (`ctl`) has nothing to credit.
    pub fn applied(&self, conn: ConnId, seq: u64) {
        let (identity, mut to_tell) = {
            let mut awaiting = lock(&self.shared.awaiting);
            let Some(entry) = awaiting.get_mut(&conn) else {
                return;
            };
            entry.inflight = entry.inflight.saturating_sub(1);
            let identity = entry.identity.clone();
            if entry.closed && entry.inflight == 0 {
                awaiting.remove(&conn);
            }
            let live: Vec<ConnId> = awaiting
                .iter()
                .filter(|(_, other)| !other.closed && other.identity == identity)
                .map(|(id, _)| *id)
                .collect();
            (identity, live)
        };
        if !to_tell.contains(&conn) {
            to_tell.push(conn);
        }
        let (mark, generation) = self.shared.marks.advance(&identity, seq);
        for id in to_tell {
            let out = lock(&self.shared.conns).get(&id).cloned();
            if let Some(out) = out {
                lock(&out.queue).confirm(mark, generation);
                out.wake.notify_one();
            }
        }
    }

    /// The UI could not apply the command `seq` of `conn` and never will (it was held too long, or
    /// past the cap): it counts as lost, and is otherwise settled like an applied one (the mark
    /// moves past it, the applet is told), since a resend after a restart would come too late to
    /// mean anything.
    pub fn discarded(&self, conn: ConnId, seq: u64) {
        self.shared.lost.fetch_add(1, Ordering::Relaxed);
        self.applied(conn, seq);
    }

    /// Commands that never arrived (the holes in the sequence numbers seen) or that the UI
    /// discarded unapplied.
    pub fn lost(&self) -> u64 {
        self.shared.lost.load(Ordering::Relaxed)
    }

    /// Events dropped because their connection stopped reading (each such connection is cut).
    /// Only the tests read it; outside them each cut shows in the warning line, with the count of
    /// events that were unread.
    #[cfg(test)]
    pub fn events_dropped(&self) -> u64 {
        self.shared.events_dropped.load(Ordering::Relaxed)
    }

    /// How many connections are subscribed to `topic`.
    pub fn subscribers(&self, topic: Topic) -> usize {
        lock(&self.shared.conns)
            .values()
            .filter(|out| lock(&out.subs).contains(&topic))
            .count()
    }
}

/// The handle of the server the shell runs, for services that are not part of the UI.
static CURRENT: RwLock<Option<ServerHandle>> = RwLock::new(None);

/// Set once the server is up (for services); `None` before that.
pub fn handle() -> Option<ServerHandle> {
    CURRENT
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// Keeps a handle in [`CURRENT`] for as long as the server runs.
struct Published(Arc<Shared>);

impl Published {
    fn new(handle: &ServerHandle) -> Self {
        *CURRENT.write().unwrap_or_else(PoisonError::into_inner) = Some(handle.clone());
        Self(handle.shared.clone())
    }
}

impl Drop for Published {
    fn drop(&mut self) {
        let mut current = CURRENT.write().unwrap_or_else(PoisonError::into_inner);
        if current
            .as_ref()
            .is_some_and(|handle| Arc::ptr_eq(&handle.shared, &self.0))
        {
            *current = None;
        }
    }
}

/// The server as an iced subscription: binds the shell's socket (the one systemd activated, or one
/// of its own) and serves it for as long as the subscription lives.
pub fn subscription() -> Subscription<ServerEvent> {
    struct ServerSub;
    Subscription::run_with(std::any::TypeId::of::<ServerSub>(), |_| {
        stream::channel(EVENTS_CAPACITY, |output: Sender<ServerEvent>| async move {
            match bind() {
                Ok(listener) => serve_inner(listener, output, true).await,
                Err(err) => tracing::error!("the shell cannot listen for applets: {err}"),
            }
            // Ending the stream would only make iced start it again, in a loop.
            futures::future::pending::<()>().await;
        })
    })
}

fn bind() -> io::Result<UnixListener> {
    let listener = activation::listener()?;
    listener.set_nonblocking(true)?;
    UnixListener::from_std(listener)
}

/// The accept loop over `listener`, for tests and for `subscription`.
pub async fn serve(listener: UnixListener, events: Sender<ServerEvent>) {
    serve_inner(listener, events, false).await;
}

async fn serve_inner(listener: UnixListener, mut events: Sender<ServerEvent>, publish: bool) {
    let marks_path = marks_path(&listener);
    let stored = match marks_path.clone() {
        Some(path) => tokio::task::spawn_blocking(move || load_marks(&path))
            .await
            .unwrap_or_else(|err| {
                tracing::error!("reading the applied-commands marks failed: {err}");
                Vec::new()
            }),
        None => Vec::new(),
    };
    let shared = Arc::new(Shared::new(Marks::new(stored)));
    let handle = ServerHandle {
        shared: shared.clone(),
    };
    let _published = publish.then(|| Published::new(&handle));
    if events.send(ServerEvent::Ready(handle)).await.is_err() {
        return;
    }
    // Dropping the sets (when this future is dropped) aborts the marks' writer and every connection.
    let mut background = JoinSet::new();
    background.spawn({
        let shared = shared.clone();
        async move { persist_loop(&shared.marks, marks_path).await }
    });
    let mut conns = JoinSet::new();
    let mut next_id = 0u32;
    let mut accept_failing = false;
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    accept_failing = false;
                    next_id = next_id.wrapping_add(1);
                    conns.spawn(connection(stream, ConnId(next_id), shared.clone(), events.clone()));
                }
                Err(err) => {
                    // One warning per streak: the retry would otherwise log 20 lines a second.
                    if std::mem::replace(&mut accept_failing, true) {
                        tracing::debug!("socket accept error: {err}");
                    } else {
                        tracing::warn!("socket accept error: {err}");
                    }
                    tokio::time::sleep(ACCEPT_RETRY).await;
                }
            },
            Some(done) = conns.join_next(), if !conns.is_empty() => {
                if let Err(err) = done {
                    tracing::error!("a connection task failed: {err}");
                }
            }
        }
    }
}

/// Reads whole frames off a socket.
struct FrameReader {
    half: OwnedReadHalf,
    decoder: Decoder,
    buf: Vec<u8>,
}

/// What the reader found: a frame, or the `seq` of one this build does not understand.
type Incoming = Result<Frame<AppletCmd>, u64>;

impl FrameReader {
    fn new(half: OwnedReadHalf) -> Self {
        Self {
            half,
            decoder: Decoder::default(),
            buf: vec![0; READ_CHUNK],
        }
    }

    /// The next frame; `None` when the peer closed the connection.
    async fn next(&mut self) -> io::Result<Option<Incoming>> {
        loop {
            let parsed = self
                .decoder
                .next::<AppletCmd>()
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            if let Some(item) = parsed {
                return Ok(Some(item));
            }
            let read = self.half.read(&mut self.buf).await?;
            if read == 0 {
                return Ok(None);
            }
            self.decoder.push(&self.buf[..read]);
        }
    }
}

/// Monotonic clock, in microseconds (the `sent_us` of frames).
pub(super) fn now_us() -> u64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `clock_gettime` only writes a `timespec` through the pointer, which is valid.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) } != 0 {
        return 0;
    }
    (now.tv_sec as u64) * 1_000_000 + (now.tv_nsec as u64) / 1_000
}

/// Bytes this socket wrote that the other side has not read yet.
fn unread_bytes(fd: RawFd) -> usize {
    static WARNED: AtomicBool = AtomicBool::new(false);
    let mut unread: libc::c_int = 0;
    // SAFETY: TIOCOUTQ writes one `c_int` through the pointer, which `unread` provides; `fd` is the
    // descriptor of a socket the caller holds open.
    let result = unsafe { libc::ioctl(fd, libc::TIOCOUTQ, &mut unread as *mut libc::c_int) };
    if result < 0 {
        if !WARNED.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                "cannot tell what a connection has not read ({}): feeds are written without coalescing",
                io::Error::last_os_error()
            );
        }
        return 0;
    }
    unread.max(0) as usize
}

async fn write_event(
    half: &mut OwnedWriteHalf,
    seq: &mut u64,
    event: ShellEvent,
) -> io::Result<()> {
    *seq += 1;
    let frame = Frame {
        seq: *seq,
        sent_us: now_us(),
        body: event,
    };
    match encode(&frame) {
        Ok(bytes) => half.write_all(&bytes).await,
        Err(err) => {
            tracing::error!("event {} not sent: {err}", frame.seq);
            Ok(())
        }
    }
}

async fn connection(
    stream: UnixStream,
    id: ConnId,
    shared: Arc<Shared>,
    mut events: Sender<ServerEvent>,
) {
    let (read_half, mut writer) = stream.into_split();
    let mut reader = FrameReader::new(read_half);

    let first = match tokio::time::timeout(HELLO_TIMEOUT, reader.next()).await {
        Ok(Ok(Some(first))) => first,
        Ok(Ok(None)) => return tracing::debug!("connection {} closed before its Hello", id.0),
        Ok(Err(err)) => return tracing::warn!("connection {}: no usable Hello: {err}", id.0),
        Err(_) => return tracing::warn!("connection {} sent no Hello in time", id.0),
    };
    let hello = match first {
        Ok(Frame {
            body: AppletCmd::Hello(hello),
            ..
        }) => hello,
        Ok(Frame { seq, .. }) | Err(seq) => {
            return tracing::warn!(
                "connection {}: the first frame (seq {seq}) is not a Hello",
                id.0
            );
        }
    };

    if hello.version != PROTO_VERSION {
        tracing::warn!(
            "{:?} applet (pid {}) speaks protocol {}, this shell {PROTO_VERSION}: told to leave",
            hello.client,
            hello.pid,
            hello.version
        );
        let told = write_event(
            &mut writer,
            &mut 0,
            ShellEvent::Incompatible {
                shell_version: PROTO_VERSION,
            },
        )
        .await;
        if let Err(err) = told.and(writer.shutdown().await) {
            tracing::debug!(
                "connection {}: the applet left before it was told: {err}",
                id.0
            );
        }
        return;
    }

    let identity = Identity::of(&hello);
    let out = Arc::new(ConnOut::default());
    {
        let mut queue = lock(&out.queue);
        queue.events.push_back(ShellEvent::Welcome {
            version: PROTO_VERSION,
            shell_pid: std::process::id(),
        });
        // Right after the Welcome: what this identity already has applied, so the applet can forget
        // it (and not resend it) before anything else happens.
        if let Some(identity) = &identity {
            let (mark, generation) = shared.marks.join(identity);
            queue.confirm(mark, generation);
        }
    }
    if let Some(identity) = &identity {
        lock(&shared.awaiting).insert(
            id,
            Awaiting {
                identity: identity.clone(),
                inflight: 0,
                closed: false,
            },
        );
    }
    lock(&shared.conns).insert(id, out.clone());

    if (events.send(ServerEvent::Connected { conn: id, hello }))
        .await
        .is_ok()
    {
        // The reading decides when the connection ends: at the EOF (or a read error, or the UI
        // gone). A failed write only stops the writing: an applet that sent its command and left
        // without reading (the one-shot `ctl`) makes the Welcome fail with EPIPE or ECONNRESET
        // while its frames are still unread, and those must all reach the UI. The cut of a reader
        // that stalled works the same way: it `shutdown`s the socket (this task owns it), which
        // fails the write and gives the reader its EOF, so the reading ends by itself at a frame
        // boundary; it is never cancelled, as it may be handing a command to the UI.
        let fd = writer.as_ref().as_raw_fd();
        let write = async {
            if let Err(err) = write_loop(writer, &out, &shared.marks).await {
                if matches!(
                    err.kind(),
                    io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                ) {
                    tracing::debug!(
                        "connection {}: the applet stopped reading ({err}); reading on until it closes",
                        id.0
                    );
                } else {
                    tracing::warn!(
                        "connection {}: writing stopped ({err}); reading on until it closes",
                        id.0
                    );
                }
            }
            std::future::pending::<io::Result<()>>().await
        };
        let cut = async {
            out.cut.notified().await;
            // SAFETY: `fd` is this connection's socket, held open by `reader` and the writer until
            // this select ends; `shutdown` only changes its state and does not close it.
            if unsafe { libc::shutdown(fd, libc::SHUT_RDWR) } != 0 {
                tracing::debug!(
                    "connection {}: cutting it failed: {}",
                    id.0,
                    io::Error::last_os_error()
                );
            }
            std::future::pending::<io::Result<()>>().await
        };
        let ended = tokio::select! {
            read = read_loop(&mut reader, &out, &shared, id, identity.as_ref(), &mut events) => read,
            never = write => never,
            never = cut => never,
        };
        tracing::debug!("connection {} ended: {ended:?}", id.0);
    }
    if let Some(identity) = &identity {
        shared.marks.leave(identity);
    }
    lock(&shared.conns).remove(&id);
    {
        let mut awaiting = lock(&shared.awaiting);
        if let Some(entry) = awaiting.get_mut(&id) {
            entry.closed = true;
            if entry.inflight == 0 {
                awaiting.remove(&id);
            }
        }
    }
    // The receiver may be gone already (the shell is stopping); nobody is left to tell.
    let _ = events.send(ServerEvent::Gone { conn: id }).await;
}

/// Whether the command with `seq` from `identity` is new. One at or below what the UI already has
/// is a resend: dropped, and the applet told again what is really applied so it stops resending
/// what is. A hole above it is commands that never arrived: counted.
fn is_new(shared: &Shared, out: &ConnOut, id: ConnId, identity: &Identity, seq: u64) -> bool {
    match shared.marks.admit(identity, seq) {
        Admission::Duplicate {
            delivered,
            mark,
            generation,
        } => {
            tracing::debug!(
                "connection {}: seq {seq} already delivered (up to {delivered}, applied {mark}), dropped",
                id.0
            );
            lock(&out.queue).confirm(mark, generation);
            out.wake.notify_one();
            false
        }
        Admission::New { missing } => {
            if missing > 0 {
                shared.lost.fetch_add(missing, Ordering::Relaxed);
                tracing::warn!(
                    "connection {}: {missing} command(s) never arrived (before seq {seq})",
                    id.0
                );
            }
            true
        }
    }
}

/// A command the UI never sees (one this build does not understand) is consumed on arrival: the mark
/// moves and an `Ack` is queued (it leaves once the mark is on disk).
fn consume(shared: &Shared, out: &ConnOut, identity: Option<&Identity>, seq: u64) {
    if let Some(identity) = identity {
        let (mark, generation) = shared.marks.advance(identity, seq);
        lock(&out.queue).confirm(mark, generation);
        out.wake.notify_one();
    }
}

/// The applet subscribed to `topics`: hands it the last state of each, the one kept for its
/// connection first, else the global one, unless a newer feed is already waiting to be written.
fn replay(shared: &Shared, out: &ConnOut, topics: &[Topic]) {
    let latest = lock(&shared.latest);
    {
        let mut queue = lock(&out.queue);
        for topic in topics {
            let last = queue.last.get(topic).or_else(|| latest.get(topic)).cloned();
            if let Some(feed) = last {
                queue.feeds.insert(*topic, feed);
            }
        }
    }
    drop(latest);
    out.wake.notify_one();
}

/// Reads commands until the applet closes the connection (or the UI is gone).
async fn read_loop(
    reader: &mut FrameReader,
    out: &ConnOut,
    shared: &Shared,
    id: ConnId,
    identity: Option<&Identity>,
    events: &mut Sender<ServerEvent>,
) -> io::Result<()> {
    let mut unknown_logged = false;
    while let Some(item) = reader.next().await? {
        if matches!(
            &item,
            Ok(Frame {
                body: AppletCmd::Hello(_),
                ..
            })
        ) {
            tracing::warn!("connection {}: a second Hello was ignored", id.0);
            continue;
        }
        let seq = match &item {
            Ok(frame) => frame.seq,
            Err(seq) => *seq,
        };
        if let Some(identity) = identity
            && !is_new(shared, out, id, identity, seq)
        {
            continue;
        }
        match item {
            Err(seq) => {
                // An applet newer than this shell: skipped, one warning per connection. Consumed all
                // the same: no resend would make this shell understand it.
                if unknown_logged {
                    tracing::debug!("connection {}: command seq {seq} skipped (unknown)", id.0);
                } else {
                    tracing::warn!("connection {}: command seq {seq} skipped (unknown)", id.0);
                    unknown_logged = true;
                }
                consume(shared, out, identity, seq);
            }
            Ok(frame) => {
                if let AppletCmd::Subscribe(topics) = &frame.body {
                    *lock(&out.subs) = topics.iter().copied().collect();
                    replay(shared, out, topics);
                }
                // The UI confirms it with `ServerHandle::applied`; only then does the mark move.
                if identity.is_some()
                    && let Some(entry) = lock(&shared.awaiting).get_mut(&id)
                {
                    entry.inflight += 1;
                }
                if events
                    .send(ServerEvent::Cmd { conn: id, frame })
                    .await
                    .is_err()
                {
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

/// The connection's only writer: events as they come, an `Ack` once the mark behind it is on disk,
/// feeds only once the applet has read what was written before (otherwise the newest one waits,
/// replaced by any newer).
async fn write_loop(mut half: OwnedWriteHalf, out: &ConnOut, marks: &Marks) -> io::Result<()> {
    let fd = half.as_ref().as_raw_fd();
    let mut seq = 0;
    let mut retry = FEED_RETRY_FIRST;
    let mut persisted = marks.persisted.subscribe();
    loop {
        let durable = *persisted.borrow_and_update();
        let (events, feeds_waiting, ack, ack_waiting) = {
            let mut queue = lock(&out.queue);
            let ack = match queue.ack {
                Some((upto, generation)) if generation <= durable => {
                    queue.ack = None;
                    Some(upto)
                }
                _ => None,
            };
            (
                std::mem::take(&mut queue.events),
                !queue.feeds.is_empty(),
                ack,
                queue.ack.is_some(),
            )
        };
        for event in events {
            write_event(&mut half, &mut seq, event).await?;
        }
        if let Some(upto) = ack {
            write_event(&mut half, &mut seq, ShellEvent::Ack { upto }).await?;
        }
        if feeds_waiting && unread_bytes(fd) == 0 {
            retry = FEED_RETRY_FIRST;
            let feeds = std::mem::take(&mut lock(&out.queue).feeds);
            for (topic, (rev, body)) in feeds {
                write_event(&mut half, &mut seq, ShellEvent::Feed { topic, rev, body }).await?;
            }
        } else if feeds_waiting {
            tokio::select! {
                _ = tokio::time::sleep(retry) => {}
                _ = out.wake.notified() => {}
                _ = persisted.changed() => {}
            }
            retry = (retry * 2).min(FEED_RETRY_MAX);
        } else {
            retry = FEED_RETRY_FIRST;
            // `notify_one` keeps a permit when nobody waits, so nothing queued meanwhile is missed.
            if ack_waiting {
                tokio::select! {
                    _ = out.wake.notified() => {}
                    _ = persisted.changed() => {}
                }
            } else {
                out.wake.notified().await;
            }
        }
    }
}

#[cfg(test)]
pub(super) mod test_support {
    //! Helpers shared by the server's and the client's tests.
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use futures::StreamExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{UnixListener, UnixStream};
    use tokio::task::JoinHandle;

    use super::*;
    use crate::shell::activation;
    use crate::shell::proto::{Client, Decoder, PROTO_VERSION, encode};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    pub const WAIT: Duration = Duration::from_secs(10);

    /// A unique temporary directory, removed (best effort, errors ignored) when dropped.
    pub struct TempDir(PathBuf);

    impl TempDir {
        pub fn new(tag: &str) -> Self {
            Self(std::env::temp_dir().join(format!(
                "ct-shell-{tag}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            )))
        }

        pub fn sock(&self) -> PathBuf {
            self.0.join("shell.sock")
        }

        pub fn marks_file(&self) -> PathBuf {
            self.0.join("applied.json")
        }

        /// What the shell has on disk as applied for `client` on `output` (this process's pid).
        pub fn persisted_mark(&self, client: Client, output: &str) -> Option<u64> {
            let text = std::fs::read_to_string(self.marks_file()).ok()?;
            let json: serde_json::Value = serde_json::from_str(&text).ok()?;
            json["entries"].as_array()?.iter().find_map(|entry| {
                let same = entry["client"] == serde_json::json!(client)
                    && entry["output"] == output
                    && entry["pid"] == std::process::id();
                same.then(|| entry["mark"].as_u64()).flatten()
            })
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Bound like systemd's socket: nobody accepts yet.
    pub fn listener(path: &Path) -> UnixListener {
        let std_listener = activation::listener_at(path).unwrap();
        std_listener.set_nonblocking(true).unwrap();
        UnixListener::from_std(std_listener).unwrap()
    }

    pub fn hello(client: Client, output: &str) -> Hello {
        Hello {
            version: PROTO_VERSION,
            client,
            output: output.into(),
            pid: std::process::id(),
            env: vec![],
        }
    }

    /// Polls `condition` until it holds; panics naming `what` after [`WAIT`].
    pub async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
        let started = tokio::time::Instant::now();
        while !condition() {
            assert!(started.elapsed() < WAIT, "timed out waiting for: {what}");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    pub struct Server {
        serve: JoinHandle<()>,
        drain: JoinHandle<()>,
        seen: Arc<Mutex<Vec<ServerEvent>>>,
    }

    /// A server whose UI drain confirms every command as soon as it has seen it, as the shell does.
    pub fn start(listener: UnixListener) -> Server {
        start_with(listener, true)
    }

    /// A server whose UI drain never confirms: the test calls `ServerHandle::applied` itself.
    pub fn start_unconfirmed(listener: UnixListener) -> Server {
        start_with(listener, false)
    }

    fn start_with(listener: UnixListener, confirm: bool) -> Server {
        let (tx, mut rx) = futures::channel::mpsc::channel(64);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let drain = tokio::spawn(async move {
            let mut handle = None;
            while let Some(event) = rx.next().await {
                match &event {
                    ServerEvent::Ready(ready) => handle = Some(ready.clone()),
                    ServerEvent::Cmd { conn, frame } if confirm => {
                        if let Some(handle) = &handle {
                            handle.applied(*conn, frame.seq);
                        }
                    }
                    _ => {}
                }
                sink.lock().unwrap().push(event);
            }
        });
        let serve = tokio::spawn(serve(listener, tx));
        Server { serve, drain, seen }
    }

    impl Server {
        pub fn events(&self) -> Vec<ServerEvent> {
            self.seen.lock().unwrap().clone()
        }

        pub async fn wait_for(&self, what: &str, check: impl Fn(&[ServerEvent]) -> bool) {
            wait_until(what, || check(&self.seen.lock().unwrap())).await;
        }

        pub async fn handle(&self) -> ServerHandle {
            self.wait_for("Ready", |events| {
                events.iter().any(|e| matches!(e, ServerEvent::Ready(_)))
            })
            .await;
            self.events()
                .into_iter()
                .find_map(|e| match e {
                    ServerEvent::Ready(handle) => Some(handle),
                    _ => None,
                })
                .unwrap()
        }

        /// The commands seen so far, in arrival order (the `Hello` is not among them).
        pub fn cmds(&self) -> Vec<Frame<AppletCmd>> {
            self.events()
                .into_iter()
                .filter_map(|e| match e {
                    ServerEvent::Cmd { frame, .. } => Some(frame),
                    _ => None,
                })
                .collect()
        }

        /// Stops the accept loop and every connection, and waits until the listener is closed.
        pub async fn stop(mut self) {
            self.serve.abort();
            let _ = (&mut self.serve).await;
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.serve.abort();
            self.drain.abort();
        }
    }

    pub async fn write_raw(stream: &mut UnixStream, seq: u64, body: AppletCmd) {
        let bytes = encode(&Frame {
            seq,
            sent_us: 0,
            body,
        })
        .unwrap();
        stream.write_all(&bytes).await.unwrap();
    }

    pub enum Read {
        Frame(Frame<ShellEvent>),
        Eof,
        Quiet,
    }

    /// Next event from the shell on a raw connection; `Quiet` when nothing comes within `within`.
    pub async fn read_raw(
        stream: &mut UnixStream,
        decoder: &mut Decoder,
        within: Duration,
    ) -> Read {
        let read = async {
            loop {
                if let Some(item) = decoder.next::<ShellEvent>().unwrap() {
                    return Read::Frame(item.unwrap());
                }
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap();
                if n == 0 {
                    return Read::Eof;
                }
                decoder.push(&buf[..n]);
            }
        };
        tokio::time::timeout(within, read)
            .await
            .unwrap_or(Read::Quiet)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;
    use tokio::net::UnixStream;

    use super::test_support::*;
    use super::*;
    use crate::shell::proto::{Client, Decoder, PROTO_VERSION};

    // Review focus 2 (counting side): a hole in the sequence numbers is a command that never arrived.
    #[tokio::test]
    async fn a_gap_in_seq_is_counted_as_lost() {
        let dir = TempDir::new("gap");
        let server = start(listener(&dir.sock()));
        let handle = server.handle().await;
        let mut raw = UnixStream::connect(dir.sock()).await.unwrap();
        // The Hello is seq 0, outside the numbering of commands, which starts at 1.
        write_raw(
            &mut raw,
            0,
            AppletCmd::Hello(hello(Client::Taskbar, "DP-1")),
        )
        .await;
        write_raw(&mut raw, 1, AppletCmd::Ping).await;
        write_raw(&mut raw, 4, AppletCmd::Ping).await;
        server
            .wait_for("the command with seq 4", |events| {
                events
                    .iter()
                    .any(|e| matches!(e, ServerEvent::Cmd { frame, .. } if frame.seq == 4))
            })
            .await;
        assert_eq!(handle.lost(), 2);
    }

    // Review focus 1: an applet of another version is told so, and the connection closes.
    #[tokio::test]
    async fn a_client_of_another_version_is_told_to_leave() {
        let dir = TempDir::new("version");
        let server = start(listener(&dir.sock()));
        let mut raw = UnixStream::connect(dir.sock()).await.unwrap();
        let mut old = hello(Client::Taskbar, "DP-1");
        old.version = 0;
        write_raw(&mut raw, 0, AppletCmd::Hello(old)).await;
        let mut decoder = Decoder::default();
        match read_raw(&mut raw, &mut decoder, WAIT).await {
            Read::Frame(frame) => assert_eq!(
                frame.body,
                ShellEvent::Incompatible {
                    shell_version: PROTO_VERSION
                }
            ),
            Read::Eof => panic!("the connection closed without a word"),
            Read::Quiet => panic!("no answer to the Hello"),
        }
        assert!(matches!(
            read_raw(&mut raw, &mut decoder, WAIT).await,
            Read::Eof
        ));
        assert!(
            !server
                .events()
                .iter()
                .any(|e| matches!(e, ServerEvent::Connected { .. })),
            "an incompatible applet must never be announced as connected"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn a_slow_subscriber_only_gets_the_newest_feed() {
        let dir = TempDir::new("slow");
        let server = start(listener(&dir.sock()));
        let handle = server.handle().await;
        let mut raw = UnixStream::connect(dir.sock()).await.unwrap();
        write_raw(
            &mut raw,
            0,
            AppletCmd::Hello(hello(Client::Taskbar, "DP-1")),
        )
        .await;
        let mut decoder = Decoder::default();
        let Read::Frame(welcome) = read_raw(&mut raw, &mut decoder, WAIT).await else {
            panic!("no Welcome");
        };
        assert!(matches!(welcome.body, ShellEvent::Welcome { .. }));
        write_raw(&mut raw, 1, AppletCmd::Subscribe(vec![Topic::Sensors])).await;
        wait_until("the subscription", || {
            handle.subscribers(Topic::Sensors) == 1
        })
        .await;

        // The subscriber reads nothing while 100 revisions are published, with the writer free to run.
        for rev in 1..=100u64 {
            handle.publish(Topic::Sensors, rev, json!({ "rev": rev }));
            tokio::time::sleep(Duration::from_micros(300)).await;
        }

        let mut revs = Vec::new();
        loop {
            match read_raw(&mut raw, &mut decoder, Duration::from_millis(600)).await {
                Read::Frame(Frame {
                    body: ShellEvent::Feed { rev, .. },
                    ..
                }) => revs.push(rev),
                // What the shell confirms is not a feed; this reader only counts feeds.
                Read::Frame(Frame {
                    body: ShellEvent::Ack { .. },
                    ..
                }) => {}
                Read::Frame(other) => panic!("unexpected event {other:?}"),
                Read::Eof => panic!("the shell closed the connection"),
                Read::Quiet => break,
            }
        }
        assert!(
            revs.len() <= 2,
            "a slow reader got {} feeds: {revs:?}",
            revs.len()
        );
        assert_eq!(
            revs.last(),
            Some(&100),
            "the newest feed must arrive: {revs:?}"
        );
        assert!(revs.windows(2).all(|pair| pair[0] < pair[1]), "{revs:?}");
    }

    // RX.8 (version): protocol 1 applets (no confirmation, other numbering) are told to leave.
    #[tokio::test]
    async fn a_protocol_1_applet_is_told_the_shell_speaks_2_and_the_connection_closes() {
        let dir = TempDir::new("v1");
        let server = start(listener(&dir.sock()));
        let mut raw = UnixStream::connect(dir.sock()).await.unwrap();
        let mut old = hello(Client::Taskbar, "DP-1");
        old.version = 1;
        write_raw(&mut raw, 1, AppletCmd::Hello(old)).await;
        let mut decoder = Decoder::default();
        match read_raw(&mut raw, &mut decoder, WAIT).await {
            Read::Frame(frame) => {
                assert_eq!(frame.body, ShellEvent::Incompatible { shell_version: 2 })
            }
            Read::Eof => panic!("the connection closed without a word"),
            Read::Quiet => panic!("no answer to the Hello"),
        }
        assert!(matches!(
            read_raw(&mut raw, &mut decoder, WAIT).await,
            Read::Eof
        ));
        assert!(
            !server
                .events()
                .iter()
                .any(|e| matches!(e, ServerEvent::Connected { .. })),
            "an incompatible applet must never be announced as connected"
        );
    }

    async fn raw_applet(dir: &TempDir, output: &str) -> UnixStream {
        let mut raw = UnixStream::connect(dir.sock()).await.unwrap();
        write_raw(
            &mut raw,
            0,
            AppletCmd::Hello(hello(Client::Taskbar, output)),
        )
        .await;
        raw
    }

    fn activate(n: u64) -> AppletCmd {
        AppletCmd::Window(crate::shell::proto::WindowAction::Activate(n.to_string()))
    }

    /// The seqs of the commands the UI got, in order.
    fn seqs(server: &Server) -> Vec<u64> {
        server.cmds().iter().map(|f| f.seq).collect()
    }

    // Test 3(a): the same applet reconnects to the same shell and resends what it had not seen
    // confirmed: only the new one reaches the UI, and nothing is counted lost.
    #[tokio::test]
    async fn a_resent_command_is_not_applied_twice_by_the_same_shell() {
        let dir = TempDir::new("dup-same");
        let server = start(listener(&dir.sock()));
        let handle = server.handle().await;
        let mut first = raw_applet(&dir, "DP-1").await;
        for n in 1..=3 {
            write_raw(&mut first, n, activate(n)).await;
        }
        server
            .wait_for("the first three", |events| {
                events
                    .iter()
                    .filter(|e| matches!(e, ServerEvent::Cmd { .. }))
                    .count()
                    == 3
            })
            .await;
        drop(first);

        let mut second = raw_applet(&dir, "DP-1").await;
        for n in 2..=4 {
            write_raw(&mut second, n, activate(n)).await;
        }
        server
            .wait_for("the fourth", |events| {
                events
                    .iter()
                    .any(|e| matches!(e, ServerEvent::Cmd { frame, .. } if frame.seq == 4))
            })
            .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(seqs(&server), vec![1, 2, 3, 4], "2 and 3 applied once");
        assert_eq!(handle.lost(), 0);
    }

    // Test 3(b): a brand new shell (the old one was killed) knows the mark from the file.
    #[tokio::test]
    async fn a_resent_command_is_not_applied_twice_by_a_new_shell_either() {
        let dir = TempDir::new("dup-new");
        let first = start(listener(&dir.sock()));
        let mut raw = raw_applet(&dir, "DP-1").await;
        for n in 1..=3 {
            write_raw(&mut raw, n, activate(n)).await;
        }
        wait_until("the mark 3 on disk", || {
            dir.persisted_mark(Client::Taskbar, "DP-1") == Some(3)
        })
        .await;
        first.stop().await;
        drop(raw);

        let second = start(listener(&dir.sock()));
        let handle = second.handle().await;
        let mut raw = raw_applet(&dir, "DP-1").await;
        for n in 2..=4 {
            write_raw(&mut raw, n, activate(n)).await;
        }
        second
            .wait_for("the fourth", |events| {
                events
                    .iter()
                    .any(|e| matches!(e, ServerEvent::Cmd { frame, .. } if frame.seq == 4))
            })
            .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            seqs(&second),
            vec![4],
            "only what the old shell never applied"
        );
        assert_eq!(handle.lost(), 0);
    }

    // RX.2 / RX.5: after Welcome the applet hears what was already applied; each command is
    // confirmed only when the mark that covers it is on disk.
    #[tokio::test]
    async fn an_ack_follows_the_welcome_and_every_applied_command_once_durable() {
        let dir = TempDir::new("ack");
        let _server = start(listener(&dir.sock()));
        let mut raw = raw_applet(&dir, "DP-1").await;
        let mut decoder = Decoder::default();
        let Read::Frame(welcome) = read_raw(&mut raw, &mut decoder, WAIT).await else {
            panic!("no Welcome");
        };
        assert!(matches!(welcome.body, ShellEvent::Welcome { .. }));
        let Read::Frame(first) = read_raw(&mut raw, &mut decoder, WAIT).await else {
            panic!("no Ack after the Welcome");
        };
        assert_eq!(first.body, ShellEvent::Ack { upto: 0 });

        write_raw(&mut raw, 1, activate(1)).await;
        write_raw(&mut raw, 2, activate(2)).await;
        let mut upto = 0;
        while upto < 2 {
            let Read::Frame(frame) = read_raw(&mut raw, &mut decoder, WAIT).await else {
                panic!("no Ack for the commands");
            };
            let ShellEvent::Ack { upto: now } = frame.body else {
                panic!("unexpected event {frame:?}");
            };
            assert!(now > upto, "acks only move forward");
            assert_eq!(
                dir.persisted_mark(Client::Taskbar, "DP-1"),
                Some(now),
                "an Ack for {now} left before its mark was on disk"
            );
            upto = now;
        }
    }

    // RX.4: `ctl` is one-shot (Hello seq 1, command seq 2): no Ack, no mark, no gap counting.
    #[tokio::test]
    async fn a_ctl_connection_gets_no_ack_no_mark_and_no_gap_count() {
        let dir = TempDir::new("ctl");
        let server = start(listener(&dir.sock()));
        let handle = server.handle().await;
        let mut raw = UnixStream::connect(dir.sock()).await.unwrap();
        write_raw(&mut raw, 1, AppletCmd::Hello(hello(Client::Ctl, ""))).await;
        write_raw(&mut raw, 2, AppletCmd::Ping).await;
        write_raw(&mut raw, 9, AppletCmd::Ping).await;
        let mut decoder = Decoder::default();
        let Read::Frame(welcome) = read_raw(&mut raw, &mut decoder, WAIT).await else {
            panic!("no Welcome");
        };
        assert!(matches!(welcome.body, ShellEvent::Welcome { .. }));
        server
            .wait_for("both pings", |events| {
                events
                    .iter()
                    .filter(|e| matches!(e, ServerEvent::Cmd { .. }))
                    .count()
                    == 2
            })
            .await;
        assert!(matches!(
            read_raw(&mut raw, &mut decoder, Duration::from_millis(300)).await,
            Read::Quiet
        ));
        assert_eq!(handle.lost(), 0);
        assert_eq!(dir.persisted_mark(Client::Ctl, ""), None);
    }

    // RX.4: the mark belongs to (client, output, pid), not to the shell as a whole.
    #[tokio::test]
    async fn two_outputs_of_one_client_keep_separate_marks() {
        let dir = TempDir::new("identity");
        let server = start(listener(&dir.sock()));
        let handle = server.handle().await;
        let mut one = raw_applet(&dir, "DP-1").await;
        let mut two = raw_applet(&dir, "DP-2").await;
        for n in 1..=3 {
            write_raw(&mut one, n, activate(n)).await;
        }
        write_raw(&mut two, 1, activate(1)).await;
        server
            .wait_for("four commands", |events| {
                events
                    .iter()
                    .filter(|e| matches!(e, ServerEvent::Cmd { .. }))
                    .count()
                    == 4
            })
            .await;
        assert_eq!(handle.lost(), 0);
    }

    // RX.5: a marks file nobody can read is logged and the shell starts from nothing.
    #[tokio::test]
    async fn an_unreadable_marks_file_starts_empty_and_is_replaced() {
        let dir = TempDir::new("garbage");
        let bound = listener(&dir.sock());
        std::fs::write(dir.marks_file(), b"{ not json").unwrap();
        let server = start(bound);
        let handle = server.handle().await;
        let mut raw = raw_applet(&dir, "DP-1").await;
        write_raw(&mut raw, 1, activate(1)).await;
        server
            .wait_for("the command", |events| {
                events.iter().any(|e| matches!(e, ServerEvent::Cmd { .. }))
            })
            .await;
        wait_until("a readable marks file", || {
            dir.persisted_mark(Client::Taskbar, "DP-1") == Some(1)
        })
        .await;
        assert_eq!(handle.lost(), 0);
    }

    /// The connection of the applet that said `Hello` for `output`. Found by that name, never by
    /// arrival order: applets that connect together are announced in either order.
    async fn connection_of(server: &Server, output: &str) -> ConnId {
        let find = |events: &[ServerEvent]| {
            events.iter().find_map(|e| match e {
                ServerEvent::Connected { conn, hello } if hello.output == output => Some(*conn),
                _ => None,
            })
        };
        server
            .wait_for("the connection", |events| find(events).is_some())
            .await;
        find(&server.events()).unwrap()
    }

    /// Reads (skipping what is not a feed) until a feed arrives; `None` when none comes within `within`.
    async fn next_feed(
        raw: &mut UnixStream,
        decoder: &mut Decoder,
        within: Duration,
    ) -> Option<(Topic, u64, serde_json::Value)> {
        loop {
            match read_raw(raw, decoder, within).await {
                Read::Frame(Frame {
                    body: ShellEvent::Feed { topic, rev, body },
                    ..
                }) => return Some((topic, rev, body)),
                Read::Frame(Frame {
                    body: ShellEvent::Welcome { .. } | ShellEvent::Ack { .. },
                    ..
                }) => {}
                Read::Frame(other) => panic!("unexpected event {other:?}"),
                Read::Eof => panic!("the shell closed the connection"),
                Read::Quiet => return None,
            }
        }
    }

    // Item B (global): what was published before anyone listened reaches a new subscriber at once.
    #[tokio::test]
    async fn a_new_subscriber_gets_the_last_global_feed_without_waiting_for_a_change() {
        let dir = TempDir::new("replay-global");
        let server = start(listener(&dir.sock()));
        let handle = server.handle().await;
        handle.publish(Topic::Sensors, 4, json!({ "old": true }));
        handle.publish(Topic::Sensors, 5, json!({ "cpu": 12 }));
        let mut raw = raw_applet(&dir, "DP-1").await;
        let mut decoder = Decoder::default();
        assert_eq!(
            next_feed(&mut raw, &mut decoder, Duration::from_millis(300)).await,
            None,
            "nothing was subscribed yet"
        );
        write_raw(&mut raw, 1, AppletCmd::Subscribe(vec![Topic::Sensors])).await;
        assert_eq!(
            next_feed(&mut raw, &mut decoder, WAIT).await,
            Some((Topic::Sensors, 5, json!({ "cpu": 12 })))
        );
        // Only what it subscribed to: a topic with a last state it did not ask for stays away.
        handle.publish(Topic::Bar, 1, json!({ "bar": 1 }));
        write_raw(&mut raw, 2, AppletCmd::Subscribe(vec![Topic::Sensors])).await;
        let again = next_feed(&mut raw, &mut decoder, WAIT).await;
        assert_eq!(again, Some((Topic::Sensors, 5, json!({ "cpu": 12 }))));
        assert_eq!(
            next_feed(&mut raw, &mut decoder, Duration::from_millis(300)).await,
            None
        );
    }

    // Item B (per connection): the state `publish_to` kept for a connection arrives when it subscribes,
    // and wins over the global one of the same topic; another connection never sees it.
    #[tokio::test]
    async fn a_new_subscriber_gets_the_last_feed_published_to_its_connection() {
        let dir = TempDir::new("replay-conn");
        let server = start(listener(&dir.sock()));
        let handle = server.handle().await;
        let mut mine = raw_applet(&dir, "DP-1").await;
        let mut theirs = raw_applet(&dir, "DP-2").await;
        let conn = connection_of(&server, "DP-1").await;
        let other = connection_of(&server, "DP-2").await;
        assert_ne!(conn, other);
        // A connection that does not exist is a debug line, nothing more.
        handle.publish_to(ConnId(9999), Topic::Sensors, 1, json!({}));
        handle.publish(Topic::Sensors, 5, json!({ "who": "everyone" }));
        handle.publish_to(conn, Topic::Sensors, 7, json!({ "who": "me" }));
        let mut mine_decoder = Decoder::default();
        let mut theirs_decoder = Decoder::default();
        write_raw(&mut mine, 1, AppletCmd::Subscribe(vec![Topic::Sensors])).await;
        write_raw(&mut theirs, 1, AppletCmd::Subscribe(vec![Topic::Sensors])).await;
        assert_eq!(
            next_feed(&mut mine, &mut mine_decoder, WAIT).await,
            Some((Topic::Sensors, 7, json!({ "who": "me" })))
        );
        assert_eq!(
            next_feed(&mut mine, &mut mine_decoder, Duration::from_millis(300)).await,
            None,
            "one feed per topic: the global one is replaced, not added"
        );
        assert_eq!(
            next_feed(&mut theirs, &mut theirs_decoder, WAIT).await,
            Some((Topic::Sensors, 5, json!({ "who": "everyone" })))
        );
        assert_eq!(
            next_feed(&mut theirs, &mut theirs_decoder, Duration::from_millis(300)).await,
            None
        );
    }

    // Item A: `publish_to` is coalesced like `publish`, and only its connection hears it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn publish_to_is_coalesced_and_reaches_only_its_connection() {
        let dir = TempDir::new("publish-to");
        let server = start(listener(&dir.sock()));
        let handle = server.handle().await;
        let mut slow = raw_applet(&dir, "DP-1").await;
        let mut bystander = raw_applet(&dir, "DP-2").await;
        let conn = connection_of(&server, "DP-1").await;
        let mut decoder = Decoder::default();
        let mut bystander_decoder = Decoder::default();
        write_raw(&mut slow, 1, AppletCmd::Subscribe(vec![Topic::Central])).await;
        write_raw(
            &mut bystander,
            1,
            AppletCmd::Subscribe(vec![Topic::Central]),
        )
        .await;
        wait_until("both subscriptions", || {
            handle.subscribers(Topic::Central) == 2
        })
        .await;

        for rev in 1..=100u64 {
            handle.publish_to(conn, Topic::Central, rev, json!({ "rev": rev }));
            tokio::time::sleep(Duration::from_micros(300)).await;
        }

        let mut revs = Vec::new();
        while let Some((topic, rev, _)) =
            next_feed(&mut slow, &mut decoder, Duration::from_millis(600)).await
        {
            assert_eq!(topic, Topic::Central);
            revs.push(rev);
        }
        assert!(
            revs.len() <= 2,
            "a slow reader got {} feeds: {revs:?}",
            revs.len()
        );
        assert_eq!(revs.last(), Some(&100), "the newest must arrive: {revs:?}");
        assert!(revs.windows(2).all(|pair| pair[0] < pair[1]), "{revs:?}");
        assert_eq!(
            next_feed(
                &mut bystander,
                &mut bystander_decoder,
                Duration::from_millis(300)
            )
            .await,
            None,
            "a feed for one connection must not reach another"
        );
    }

    // Item C (1): a command handed to the UI but not yet applied is neither on disk nor confirmed;
    // once the UI says it applied it, both happen.
    #[tokio::test]
    async fn a_command_is_confirmed_and_persisted_only_after_the_ui_applied_it() {
        let dir = TempDir::new("applied-ack");
        let server = start_unconfirmed(listener(&dir.sock()));
        let handle = server.handle().await;
        let mut raw = raw_applet(&dir, "DP-1").await;
        let mut decoder = Decoder::default();
        let Read::Frame(welcome) = read_raw(&mut raw, &mut decoder, WAIT).await else {
            panic!("no Welcome");
        };
        assert!(matches!(welcome.body, ShellEvent::Welcome { .. }));
        let Read::Frame(first) = read_raw(&mut raw, &mut decoder, WAIT).await else {
            panic!("no Ack after the Welcome");
        };
        assert_eq!(first.body, ShellEvent::Ack { upto: 0 });

        write_raw(&mut raw, 1, activate(1)).await;
        server
            .wait_for("the command", |events| {
                events.iter().any(|e| matches!(e, ServerEvent::Cmd { .. }))
            })
            .await;
        assert!(
            matches!(
                read_raw(&mut raw, &mut decoder, Duration::from_millis(300)).await,
                Read::Quiet
            ),
            "an Ack left before the UI applied the command"
        );
        assert_eq!(dir.persisted_mark(Client::Taskbar, "DP-1"), None);

        let conn = connection_of(&server, "DP-1").await;
        handle.applied(conn, 1);
        let Read::Frame(ack) = read_raw(&mut raw, &mut decoder, WAIT).await else {
            panic!("no Ack after the UI applied the command");
        };
        assert_eq!(ack.body, ShellEvent::Ack { upto: 1 });
        assert_eq!(
            dir.persisted_mark(Client::Taskbar, "DP-1"),
            Some(1),
            "the Ack left before the mark was on disk"
        );
    }

    // A command the UI gave up on counts as lost, and is still settled: the mark moves and the
    // applet is told.
    #[tokio::test]
    async fn a_discarded_command_counts_as_lost_and_is_still_acknowledged() {
        let dir = TempDir::new("discarded");
        let server = start_unconfirmed(listener(&dir.sock()));
        let handle = server.handle().await;
        let mut raw = raw_applet(&dir, "DP-1").await;
        let mut decoder = Decoder::default();
        let Read::Frame(welcome) = read_raw(&mut raw, &mut decoder, WAIT).await else {
            panic!("no Welcome");
        };
        assert!(matches!(welcome.body, ShellEvent::Welcome { .. }));
        let Read::Frame(first) = read_raw(&mut raw, &mut decoder, WAIT).await else {
            panic!("no Ack after the Welcome");
        };
        assert_eq!(first.body, ShellEvent::Ack { upto: 0 });

        write_raw(&mut raw, 1, activate(1)).await;
        server
            .wait_for("the command", |events| {
                events.iter().any(|e| matches!(e, ServerEvent::Cmd { .. }))
            })
            .await;
        assert_eq!(handle.lost(), 0);

        let conn = connection_of(&server, "DP-1").await;
        handle.discarded(conn, 1);
        assert_eq!(handle.lost(), 1);
        let Read::Frame(ack) = read_raw(&mut raw, &mut decoder, WAIT).await else {
            panic!("no Ack after the UI discarded the command");
        };
        assert_eq!(ack.body, ShellEvent::Ack { upto: 1 });
    }

    // Item C (2): a resend that comes after the delivery and before the confirmation (the applet
    // reconnected) is not delivered again, and the late confirmation still moves the mark although
    // the connection that carried the command is gone.
    #[tokio::test]
    async fn a_resend_between_delivery_and_confirmation_is_not_delivered_again() {
        let dir = TempDir::new("applied-resend");
        let server = start_unconfirmed(listener(&dir.sock()));
        let handle = server.handle().await;
        let mut first = raw_applet(&dir, "DP-1").await;
        write_raw(&mut first, 1, activate(1)).await;
        server
            .wait_for("the command", |events| {
                events.iter().any(|e| matches!(e, ServerEvent::Cmd { .. }))
            })
            .await;
        let conn = connection_of(&server, "DP-1").await;
        drop(first);
        server
            .wait_for("the first connection to end", |events| {
                events
                    .iter()
                    .any(|e| matches!(e, ServerEvent::Gone { conn: gone } if *gone == conn))
            })
            .await;

        let mut second = raw_applet(&dir, "DP-1").await;
        let mut decoder = Decoder::default();
        write_raw(&mut second, 1, activate(1)).await;
        write_raw(&mut second, 2, activate(2)).await;
        server
            .wait_for("the second command", |events| {
                events
                    .iter()
                    .any(|e| matches!(e, ServerEvent::Cmd { frame, .. } if frame.seq == 2))
            })
            .await;
        assert_eq!(seqs(&server), vec![1, 2], "seq 1 delivered once");
        assert_eq!(handle.lost(), 0);
        assert_eq!(dir.persisted_mark(Client::Taskbar, "DP-1"), None);

        // The UI is late: it applies 1 for the connection that already left.
        handle.applied(conn, 1);
        wait_until("the mark 1 on disk", || {
            dir.persisted_mark(Client::Taskbar, "DP-1") == Some(1)
        })
        .await;
        // The resend of 1 was told "not yet" (the mark was 0), never "done".
        let mut upto = Vec::new();
        while let Read::Frame(frame) =
            read_raw(&mut second, &mut decoder, Duration::from_millis(300)).await
        {
            if let ShellEvent::Ack { upto: now } = frame.body {
                upto.push(now);
            }
        }
        assert!(upto.windows(2).all(|pair| pair[0] <= pair[1]), "{upto:?}");
        assert_eq!(upto.last(), Some(&1), "{upto:?}");
    }

    // Item C (3): the shell is killed between the delivery and the application. The new one knows
    // only the mark on disk, so the applet's resend of that command is delivered, once.
    #[tokio::test]
    async fn a_command_delivered_but_never_applied_is_delivered_again_by_a_new_shell() {
        let dir = TempDir::new("applied-kill");
        let first = start_unconfirmed(listener(&dir.sock()));
        let mut raw = raw_applet(&dir, "DP-1").await;
        for n in 1..=2 {
            write_raw(&mut raw, n, activate(n)).await;
        }
        first
            .wait_for("both commands", |events| {
                events
                    .iter()
                    .filter(|e| matches!(e, ServerEvent::Cmd { .. }))
                    .count()
                    == 2
            })
            .await;
        assert_eq!(dir.persisted_mark(Client::Taskbar, "DP-1"), None);
        first.stop().await;
        drop(raw);

        let second = start(listener(&dir.sock()));
        let handle = second.handle().await;
        let mut raw = raw_applet(&dir, "DP-1").await;
        for n in 1..=3 {
            write_raw(&mut raw, n, activate(n)).await;
        }
        second
            .wait_for("the third", |events| {
                events
                    .iter()
                    .any(|e| matches!(e, ServerEvent::Cmd { frame, .. } if frame.seq == 3))
            })
            .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(seqs(&second), vec![1, 2, 3], "each delivered once");
        assert_eq!(handle.lost(), 0);
        wait_until("the mark 3 on disk", || {
            dir.persisted_mark(Client::Taskbar, "DP-1") == Some(3)
        })
        .await;
    }

    // A one-shot sender (the `--menu` of Super) says Hello, sends its command and leaves without
    // reading a thing. The shell's answer finds the socket shut: the failed write must not take the
    // reading down with it, or the command, already received, never reaches the UI.
    async fn leaves_without_reading(client: Client) {
        let dir = TempDir::new("leaves");
        let server = start(listener(&dir.sock()));
        let mut raw = UnixStream::connect(dir.sock()).await.unwrap();
        write_raw(&mut raw, 1, AppletCmd::Hello(hello(client, "DP-1"))).await;
        write_raw(
            &mut raw,
            2,
            AppletCmd::Start(crate::shell::proto::StartAction::Toggle),
        )
        .await;
        drop(raw);
        server
            .wait_for("the connection to end", |events| {
                events.iter().any(|e| matches!(e, ServerEvent::Gone { .. }))
            })
            .await;
        let starts = server
            .cmds()
            .iter()
            .filter(|f| {
                matches!(
                    f.body,
                    AppletCmd::Start(crate::shell::proto::StartAction::Toggle)
                )
            })
            .count();
        assert_eq!(starts, 1, "the command reaches the UI exactly once");
    }

    /// Queues big replies for `conn` (whose applet reads nothing) until the server has dropped one
    /// because the queue hit its cap. A big reply fills the socket buffer, which is what keeps the
    /// writer stuck and lets the queue grow. Panics if that never happens.
    async fn send_until_dropped(handle: &ServerHandle, conn: ConnId) {
        for _ in 0..(EVENTS_OUT_CAP * 8) {
            if handle.events_dropped() > 0 {
                return;
            }
            handle.send(conn, ShellEvent::Report("x".repeat(64 * 1024)));
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(
            handle.events_dropped() > 0,
            "the queue of a stalled reader never hit its cap"
        );
    }

    /// Reads until the shell has closed the connection (EOF or a reset); false if it stays open.
    async fn is_closed_by_the_shell(raw: &mut UnixStream) -> bool {
        let drain = async {
            let mut buf = [0u8; 64 * 1024];
            loop {
                match tokio::io::AsyncReadExt::read(raw, &mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
            }
        };
        tokio::time::timeout(WAIT, drain).await.is_ok()
    }

    // G4 LOW 12: an applet that is alive but stopped reading must not make the shell queue its
    // replies without bound: past the cap the event is dropped (and counted) and the connection cut.
    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn a_connection_that_stops_reading_is_cut_and_its_events_are_counted() {
        let dir = TempDir::new("stalled");
        let server = start(listener(&dir.sock()));
        let handle = server.handle().await;
        let mut raw = raw_applet(&dir, "DP-1").await;
        let conn = connection_of(&server, "DP-1").await;
        assert_eq!(handle.events_dropped(), 0);

        send_until_dropped(&handle, conn).await;
        assert!(handle.events_dropped() >= 1);
        server
            .wait_for("the stalled connection to end", |events| {
                events
                    .iter()
                    .any(|e| matches!(e, ServerEvent::Gone { conn: gone } if *gone == conn))
            })
            .await;
        assert!(
            is_closed_by_the_shell(&mut raw).await,
            "the applet side must find the connection closed"
        );
    }

    // The cap is far above what an applet that reads can have pending: one that reads is never cut.
    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn a_reader_below_the_cap_is_not_cut() {
        let dir = TempDir::new("reader");
        let server = start(listener(&dir.sock()));
        let handle = server.handle().await;
        let mut raw = raw_applet(&dir, "DP-1").await;
        let conn = connection_of(&server, "DP-1").await;
        let mut decoder = Decoder::default();
        let Read::Frame(welcome) = read_raw(&mut raw, &mut decoder, WAIT).await else {
            panic!("no Welcome");
        };
        assert!(matches!(welcome.body, ShellEvent::Welcome { .. }));

        // One at a time, each read before the next is sent.
        let mut pongs = 0;
        for _ in 0..300 {
            handle.send(conn, ShellEvent::Pong);
            loop {
                match read_raw(&mut raw, &mut decoder, WAIT).await {
                    Read::Frame(Frame {
                        body: ShellEvent::Pong,
                        ..
                    }) => {
                        pongs += 1;
                        break;
                    }
                    // The Ack after the Welcome is not what is counted here.
                    Read::Frame(Frame {
                        body: ShellEvent::Ack { .. },
                        ..
                    }) => {}
                    Read::Frame(other) => panic!("unexpected event {other:?}"),
                    Read::Eof => panic!("the shell cut a connection that was reading"),
                    Read::Quiet => panic!("a Pong never arrived"),
                }
            }
        }
        // In bursts below the cap, with the reader reading only after each burst.
        for _ in 0..3 {
            for _ in 0..(EVENTS_OUT_CAP / 2) {
                handle.send(conn, ShellEvent::Pong);
            }
            for _ in 0..(EVENTS_OUT_CAP / 2) {
                match read_raw(&mut raw, &mut decoder, WAIT).await {
                    Read::Frame(Frame {
                        body: ShellEvent::Pong,
                        ..
                    }) => pongs += 1,
                    Read::Frame(Frame {
                        body: ShellEvent::Ack { .. },
                        ..
                    }) => {}
                    Read::Frame(other) => panic!("unexpected event {other:?}"),
                    Read::Eof => panic!("the shell cut a connection that was reading"),
                    Read::Quiet => panic!("a Pong never arrived"),
                }
            }
        }
        assert_eq!(pongs, 300 + 3 * (EVENTS_OUT_CAP / 2));
        assert_eq!(handle.events_dropped(), 0);
        assert!(
            !server
                .events()
                .iter()
                .any(|e| matches!(e, ServerEvent::Gone { .. })),
            "a reader below the cap must not be cut"
        );
    }

    // The cut stops the reading at a frame boundary, never in the middle of handing a command to
    // the UI: a command the shell already had is not lost, and the applet's resend is not a second
    // delivery.
    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn a_command_already_received_survives_the_cut() {
        let dir = TempDir::new("cut-cmd");
        let server = start_unconfirmed(listener(&dir.sock()));
        let handle = server.handle().await;
        let mut raw = raw_applet(&dir, "DP-1").await;
        write_raw(&mut raw, 1, activate(1)).await;
        server
            .wait_for("the command", |events| {
                events.iter().any(|e| matches!(e, ServerEvent::Cmd { .. }))
            })
            .await;
        let conn = connection_of(&server, "DP-1").await;

        send_until_dropped(&handle, conn).await;
        server
            .wait_for("the stalled connection to end", |events| {
                events
                    .iter()
                    .any(|e| matches!(e, ServerEvent::Gone { conn: gone } if *gone == conn))
            })
            .await;
        assert!(is_closed_by_the_shell(&mut raw).await);
        assert_eq!(seqs(&server), vec![1], "the command was handed to the UI once");

        // The UI applies it after the connection is gone; the applet is told on its next connection.
        handle.applied(conn, 1);
        let mut again = raw_applet(&dir, "DP-1").await;
        let mut decoder = Decoder::default();
        let Read::Frame(welcome) = read_raw(&mut again, &mut decoder, WAIT).await else {
            panic!("no Welcome");
        };
        assert!(matches!(welcome.body, ShellEvent::Welcome { .. }));
        let mut upto = None;
        while upto != Some(1) {
            match read_raw(&mut again, &mut decoder, WAIT).await {
                Read::Frame(Frame {
                    body: ShellEvent::Ack { upto: now },
                    ..
                }) => upto = Some(now),
                Read::Frame(other) => panic!("unexpected event {other:?}"),
                Read::Eof => panic!("the shell closed the new connection"),
                Read::Quiet => panic!("no Ack of the command after the reconnect: {upto:?}"),
            }
        }
        assert_eq!(handle.lost(), 0);
        assert_eq!(seqs(&server), vec![1]);
    }

    #[tokio::test]
    async fn a_ctl_that_leaves_without_reading_still_delivers_its_command_once() {
        leaves_without_reading(Client::Ctl).await;
    }

    #[tokio::test]
    async fn an_applet_that_leaves_without_reading_still_delivers_its_command_once() {
        leaves_without_reading(Client::Taskbar).await;
    }

    // The same race made deterministic: the sender shuts its reading side after the Hello, so the
    // Welcome fails at once, and only then sends its command and closes.
    #[tokio::test]
    async fn a_command_that_arrives_after_the_write_side_failed_is_still_delivered() {
        let dir = TempDir::new("write-failed");
        let server = start(listener(&dir.sock()));
        let mut raw = UnixStream::connect(dir.sock()).await.unwrap();
        write_raw(&mut raw, 1, AppletCmd::Hello(hello(Client::Ctl, ""))).await;
        let std_stream = raw.into_std().unwrap();
        std_stream.shutdown(std::net::Shutdown::Read).unwrap();
        let mut raw = UnixStream::from_std(std_stream).unwrap();
        server
            .wait_for("the connection to be announced", |events| {
                events
                    .iter()
                    .any(|e| matches!(e, ServerEvent::Connected { .. }))
            })
            .await;
        // Long enough for the Welcome to have failed.
        tokio::time::sleep(Duration::from_millis(150)).await;
        // With the old behaviour the shell has closed the socket by now: the write fails, and the
        // assertion below is what reports it.
        let frame = Frame {
            seq: 2,
            sent_us: 0,
            body: AppletCmd::Start(crate::shell::proto::StartAction::Toggle),
        };
        let _ = tokio::io::AsyncWriteExt::write_all(
            &mut raw,
            &crate::shell::proto::encode(&frame).unwrap(),
        )
        .await;
        server
            .wait_for("the command", |events| {
                events.iter().any(|e| matches!(e, ServerEvent::Cmd { .. }))
            })
            .await;
        drop(raw);
        server
            .wait_for("the connection to end", |events| {
                events.iter().any(|e| matches!(e, ServerEvent::Gone { .. }))
            })
            .await;
        assert_eq!(server.cmds().len(), 1);
    }
}
