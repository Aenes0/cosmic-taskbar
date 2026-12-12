// SPDX-License-Identifier: GPL-3.0-only

//! The clipboard's own process (`--clipboard`): the one client of the
//! compositor's data-control protocol. It writes down what's copied, keeps
//! all of the last copy's formats to offer them again once the app that
//! copied it is gone, and serves the applets over D-Bus.
//!
//! Two threads: the main one runs the Wayland loop; another the D-Bus side,
//! on a runtime of its own.

use std::{
    collections::HashMap,
    convert::Infallible,
    io::{ErrorKind, Write},
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::PathBuf,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use cosmic::cctk::{
    sctk::reexports::{
        calloop::{self, channel},
        calloop_wayland_source::WaylandSource,
        protocols::ext::data_control::v1::client::{
            ext_data_control_device_v1::{self, ExtDataControlDeviceV1},
            ext_data_control_manager_v1::ExtDataControlManagerV1,
            ext_data_control_offer_v1::{self, ExtDataControlOfferV1},
            ext_data_control_source_v1::{self, ExtDataControlSourceV1},
        },
    },
    wayland_client::{
        self, Connection, Dispatch, Proxy, QueueHandle,
        globals::{GlobalListContents, registry_queue_init},
        protocol::{wl_registry, wl_seat::WlSeat},
    },
};
use futures::{StreamExt, channel::oneshot};
use tokio::sync::Notify;
use zbus::object_server::{InterfaceRef, SignalEmitter};

use super::{
    IMAGE_TYPE, Store,
    keep::{self, Formats, HISTORY_MARK, Limits},
    reduce, thumbnail_bytes,
};

/// The service's name on the session bus.
pub const NAME: &str = "io.github.Aenes0.CosmicCentral.Clipboard";
/// Where it answers.
pub const PATH: &str = "/io/github/Aenes0/CosmicCentral/Clipboard";

/// What to do with something just put on the clipboard.
#[derive(Debug, PartialEq)]
pub enum Offer {
    /// Ours, from the history: nothing new.
    Ours,
    /// A password manager's: neither written down nor kept.
    Secret,
    /// Another app's: read in these formats, the primary one written down.
    Read { types: Vec<String>, primary: Option<String> },
}

/// The last copy's formats, to offer again when the clipboard empties.
#[derive(Default)]
pub struct Keeper {
    kept: Option<Formats>,
}

impl Keeper {
    pub fn offered(&mut self, types: &[String]) -> Offer {
        if keep::is_ours(types) {
            return Offer::Ours;
        }
        if keep::is_secret(types) {
            self.kept = None;
            return Offer::Secret;
        }
        let types = keep::readable(types);
        let primary = keep::primary(&types);
        Offer::Read { types, primary }
    }

    /// What was read of a copy; nothing read leaves the last one.
    pub fn received(&mut self, formats: Formats) {
        if !formats.is_empty() {
            self.kept = Some(formats);
        }
    }

    /// Copied again from the history.
    pub fn copied(&mut self, formats: Formats) {
        self.kept = Some(formats);
    }

    /// What to offer now that the clipboard is empty, marked ours.
    pub fn emptied(&self) -> Option<Formats> {
        let mut formats = self.kept.clone()?;
        formats.insert(HISTORY_MARK.to_string(), Arc::new(Vec::new()));
        Some(formats)
    }
}

/// The reads started, each numbered: only the newest one's result counts,
/// so a slow old copy doesn't land on a newer one.
#[derive(Default)]
struct Reads {
    newest: u64,
    pending: bool,
}

impl Reads {
    fn start(&mut self) -> u64 {
        self.newest += 1;
        self.pending = true;
        self.newest
    }

    /// Whether a result is the newest read's; an older one is dropped.
    fn finish(&mut self, read: u64) -> bool {
        let fresh = self.pending && read == self.newest;
        if fresh {
            self.pending = false;
        }
        fresh
    }

    fn pending(&self) -> bool {
        self.pending
    }

    /// Newer on the clipboard than what's being read: that's old already.
    fn supersede(&mut self) {
        self.newest += 1;
        self.pending = false;
    }
}

/// How long the clipboard stays empty before the last copy goes back on it.
/// Chromium and Electron empty it right before each copy: put back in that
/// gap, the last copy lands on the new one and the new one is lost.
const GRACE: Duration = Duration::from_millis(300);

/// Since when the clipboard is empty, while it stays so.
#[derive(Default)]
struct Emptied {
    since: Option<Instant>,
}

impl Emptied {
    fn cleared(&mut self, now: Instant) {
        self.since = Some(now);
    }

    fn filled(&mut self) {
        self.since = None;
    }

    /// Whether the last copy goes back now: empty for the whole grace, and
    /// no copy still read, for that one's the newest and comes first.
    fn due(&self, now: Instant, reading: bool) -> bool {
        !reading && self.since.is_some_and(|since| now.saturating_duration_since(since) >= GRACE)
    }
}

/// What a read back comes to.
struct Landed {
    /// What to write down: the copy was made, whichever read it is.
    record: Option<(String, Arc<Vec<u8>>)>,
    /// The newest read's: kept, and offered again if the clipboard emptied
    /// meanwhile. An older one isn't kept, so it never lands on a newer copy
    /// from the history nor on a password.
    fresh: bool,
}

fn land(reads: &mut Reads, keeper: &mut Keeper, read: Read) -> Landed {
    let fresh = reads.finish(read.read);
    let record = read.primary.and_then(|mime| {
        let bytes = read.formats.get(&mime)?.clone();
        Some((mime, bytes))
    });
    if fresh {
        keeper.received(read.formats);
    }
    Landed { record, fresh }
}

/// What a copy from the history puts on the clipboard: kept as the last
/// copy, and up to the top. None for an entry that's gone.
fn take(store: &Store, keeper: &mut Keeper, id: u64) -> Option<Formats> {
    let formats = store.get(id).as_ref().and_then(keep::entry_formats)?;
    keeper.copied(formats.clone());
    store.touch(id);
    Some(formats)
}

/// For the Wayland loop, from the D-Bus side.
pub enum Request {
    /// Put an entry on the clipboard; `done` once it's there.
    Copy { id: u64, done: oneshot::Sender<()> },
}

/// The history, over D-Bus.
pub struct Service {
    store: Arc<Store>,
    requests: channel::Sender<Request>,
}

#[zbus::interface(name = "io.github.Aenes0.CosmicCentral.Clipboard")]
impl Service {
    /// An unknown id (a stale panel) changes nothing.
    async fn copy(&self, id: u64, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) -> zbus::fdo::Result<()> {
        let (done, copied) = oneshot::channel();
        self.requests
            .send(Request::Copy { id, done })
            .map_err(|_| zbus::fdo::Error::Failed("the clipboard's Wayland loop is gone".into()))?;
        copied
            .await
            .map_err(|_| zbus::fdo::Error::Failed("the clipboard's Wayland loop is gone".into()))?;
        Self::changed(&emitter).await?;
        Ok(())
    }

    /// Pins an entry, or unpins it: the pinned stay through Clear and
    /// trimming. An unknown id changes nothing.
    async fn pin(&self, id: u64, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) -> zbus::fdo::Result<()> {
        self.store.pin(id);
        Self::changed(&emitter).await?;
        Ok(())
    }

    /// Removes an entry, pinned or not, with its picture. An unknown id
    /// changes nothing.
    async fn remove(&self, id: u64, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) -> zbus::fdo::Result<()> {
        self.store.remove(id);
        Self::changed(&emitter).await?;
        Ok(())
    }

    /// All but the pinned.
    async fn clear(&self, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) -> zbus::fdo::Result<()> {
        self.store.clear();
        Self::changed(&emitter).await?;
        Ok(())
    }

    /// The history changed: read it again.
    #[zbus(signal)]
    async fn changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

/// Takes the name and serves the history. Fails with `NameTaken` when
/// another service has it.
pub async fn serve(conn: zbus::connection::Builder<'_>, service: Service) -> zbus::Result<zbus::Connection> {
    conn.name(NAME)?
        .replace_existing_names(false)
        .serve_at(PATH, service)?
        .build()
        .await
}

/// The process, as a program of its own: runs the service till it ends, and
/// leaves with how it went. A second one leaves without touching the history
/// nor the clipboard: the name is taken first.
pub fn main() -> ! {
    match run(crate::shell::supervisor::Stop::default()) {
        Ok(()) => std::process::exit(0),
        Err(err) => {
            tracing::error!("{err}");
            std::process::exit(1);
        }
    }
}

/// The service, till `stop` is asked for (`Ok`) or something it can't go on
/// without is lost (`Err`, with why). The D-Bus thread is told to leave and
/// waited for on every way out, so the name is free again when this returns.
pub fn run(stop: crate::shell::supervisor::Stop) -> Result<(), String> {
    run_with(Arc::new(Store::user()), stop, bus)
}

/// The D-Bus thread's work, as `run_with` hands it over: the service, what to signal, where to tell
/// how taking the name went, when to leave, and the flag that ends the loop.
type BusWork = fn(Service, Arc<Notify>, std::sync::mpsc::Sender<Result<(), String>>, Arc<Notify>, Arc<AtomicBool>);

/// `run` over a store, with the D-Bus thread's work given (a test puts a failing one there).
fn run_with(store: Arc<Store>, stop: crate::shell::supervisor::Stop, bus: BusWork) -> Result<(), String> {
    let (requests, requested) = channel::channel::<Request>();
    // A Notify, not a channel: what's written down while a Changed is being
    // sent comes to one more Changed, which is all the applets need.
    let changed = Arc::new(Notify::new());
    let changes = changed.clone();
    let (named, naming) = std::sync::mpsc::channel::<Result<(), String>>();
    let service = Service { store: store.clone(), requests };
    let gone = Arc::new(AtomicBool::new(false));
    let leave = Arc::new(Notify::new());
    let thread = {
        let (leave, gone) = (leave.clone(), gone.clone());
        std::thread::spawn(move || {
            // A panic here is the service's to handle, not the process's: `named` and the `EndsAll` mark
            // are dropped on the way out, so the owner sees an error (before the name: `naming` breaks;
            // after: the loop sees `gone`) and the supervisor restarts the service.
            if let Err(why) = crate::shell::supervisor::contain(move || bus(service, changes, named, leave, gone)) {
                tracing::error!("clipboard: the D-Bus thread panicked: {why}");
            }
        })
    };
    let _bus = BusThread { leave, thread: Some(thread) };
    match naming.recv() {
        Ok(Ok(())) => {}
        Ok(Err(err)) => return Err(err),
        Err(_) => return Err("the clipboard's D-Bus thread stopped before taking its name".to_string()),
    }
    // Told once the file is written: the applets read it again then.
    let written = changed.clone();
    store.on_saved(move || written.notify_one());
    store.tidy();
    watch(store, requested, changed, &stop, &gone).map_err(|err| format!("the clipboard lost the compositor: {err}"))
}

/// The D-Bus thread, told to leave and waited for when dropped.
struct BusThread {
    leave: Arc<Notify>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for BusThread {
    fn drop(&mut self) {
        // A stored permit: the thread leaves even if it isn't waiting yet.
        self.leave.notify_one();
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::warn!("clipboard: the D-Bus thread panicked");
        }
    }
}

/// The D-Bus side: takes the name, tells how it went, then serves and
/// signals what the Wayland loop writes down.
fn bus(
    service: Service,
    changes: Arc<Notify>,
    named: std::sync::mpsc::Sender<Result<(), String>>,
    leave: Arc<Notify>,
    gone: Arc<AtomicBool>,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(err) => {
            _ = named.send(Err(format!("the clipboard's D-Bus runtime didn't start: {err}")));
            return;
        }
    };
    runtime.block_on(async move {
        let served = match zbus::connection::Builder::session() {
            Ok(builder) => serve(builder, service).await,
            Err(err) => Err(err),
        };
        let conn = match served {
            Ok(conn) => conn,
            Err(zbus::Error::NameTaken) => {
                _ = named.send(Err(format!("another clipboard service already runs: {NAME} is taken")));
                return;
            }
            Err(err) => {
                _ = named.send(Err(format!("the clipboard couldn't serve on the session bus: {err}")));
                return;
            }
        };
        let iface = match conn.object_server().interface::<_, Service>(PATH).await {
            Ok(iface) => iface,
            Err(err) => {
                _ = named.send(Err(format!("the clipboard's D-Bus interface is missing: {err}")));
                return;
            }
        };
        // From here on, this side ending in any way (the bus gone, a panic)
        // ends the service: the Wayland loop sees the flag.
        let _ends_all = EndsAll(gone);
        _ = named.send(Ok(()));
        tokio::select! {
            never = signal(&iface, &changes) => match never {},
            () = closed(&conn) => tracing::error!("clipboard: the session bus went away"),
            () = leave.notified() => {}
        }
    });
}

/// Dropped, by a return or a panic, once the name was ours: the Wayland loop
/// is told, and the service ends. Left running, the loop would go on writing
/// down copies while D-Bus activation starts a second service writing
/// alongside it.
struct EndsAll(Arc<AtomicBool>);

impl Drop for EndsAll {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Changed, each time the Wayland loop writes something down.
async fn signal(iface: &InterfaceRef<Service>, changes: &Notify) -> Infallible {
    loop {
        changes.notified().await;
        if let Err(err) = Service::changed(iface.signal_emitter()).await {
            tracing::warn!("clipboard: Changed not signalled: {err}");
        }
    }
}

/// Till the connection's socket closes: its message stream ends then. Each
/// message coming in wakes this once; no timer.
async fn closed(conn: &zbus::Connection) {
    let mut messages = zbus::MessageStream::from(conn);
    while let Some(message) = messages.next().await {
        if let Err(err) = message {
            tracing::error!("clipboard: the session bus connection broke: {err}");
            return;
        }
    }
}

/// Runs one send off the loop: a panic in it ends only that send.
fn write_out(mime: &str, sending: impl FnOnce() -> bool) {
    match crate::shell::supervisor::contain(sending) {
        Ok(true) => {}
        Ok(false) => tracing::debug!("clipboard: {mime} not sent whole"),
        Err(why) => tracing::warn!("clipboard: sending {mime} panicked: {why}"),
    }
}

/// Writes all of `bytes` to an app asking for a format, giving up when it
/// reads nothing for `idle`: one that never reads nor closes doesn't hold
/// the thread and the bytes forever. Whether it all went.
fn send(fd: OwnedFd, bytes: &[u8], idle: Duration) -> bool {
    // SAFETY: fcntl on a file descriptor owned by `fd`, alive for the calls.
    let nonblocking = unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        flags >= 0 && libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0
    };
    if !nonblocking {
        tracing::warn!("clipboard: can't make the pipe to send non-blocking, not sent");
        return false;
    }
    let timeout = i32::try_from(idle.as_millis()).unwrap_or(i32::MAX);
    let mut file = std::fs::File::from(fd);
    let mut rest = bytes;
    while !rest.is_empty() {
        match file.write(rest) {
            Ok(0) => return false,
            Ok(n) => rest = &rest[n..],
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                let mut fds = [libc::pollfd { fd: file.as_raw_fd(), events: libc::POLLOUT, revents: 0 }];
                // SAFETY: `fds` is a valid array of one pollfd, alive for the call.
                let ready = unsafe { libc::poll(fds.as_mut_ptr(), 1, timeout) };
                if ready == 0 {
                    return false;
                }
                if ready < 0 && std::io::Error::last_os_error().kind() != ErrorKind::Interrupted {
                    return false;
                }
            }
            // The app closed its end, or the pipe broke.
            Err(_) => return false,
        }
    }
    true
}

/// What an offer is offered as.
#[derive(Default)]
struct OfferData {
    types: Mutex<Vec<String>>,
}

/// A read's result, back on the loop.
struct Read {
    read: u64,
    primary: Option<String>,
    formats: Formats,
}

/// A picture ready to write down: reduced, with its thumbnail made.
struct Picture {
    png: Vec<u8>,
    thumbnail: Option<Vec<u8>>,
}

/// A read, and the work done on it off the loop, so what is left for the loop
/// is writing bytes down.
struct Back {
    read: Read,
    /// The primary format's picture, when that is a PNG. None for it: the
    /// `image` crate doesn't read it, so there is nothing to write down.
    picture: Option<Picture>,
}

impl Back {
    /// Reduces the picture and makes its thumbnail: slow for a big one, hence
    /// done on the reading thread.
    fn prepare(read: Read) -> Back {
        let picture = if read.primary.as_deref() == Some(IMAGE_TYPE) {
            read.formats.get(IMAGE_TYPE).and_then(|png| reduce::image(png)).map(|png| {
                let thumbnail = thumbnail_bytes(&png);
                Picture { png, thumbnail }
            })
        } else {
            None
        };
        Back { read, picture }
    }
}

struct State {
    manager: ExtDataControlManagerV1,
    device: Option<ExtDataControlDeviceV1>,
    /// What the clipboard has from us, while it's ours.
    sources: HashMap<wayland_client::backend::ObjectId, Formats>,
    conn: Connection,
    qh: QueueHandle<State>,
    keeper: Keeper,
    reads: Reads,
    /// The clipboard emptied: the last copy goes back once the grace is
    /// over, or once a copy still read then is back.
    emptied: Emptied,
    /// To wake up when the grace is over.
    timers: calloop::LoopHandle<'static, State>,
    store: Arc<Store>,
    changed: Arc<Notify>,
    results: channel::Sender<Back>,
    /// Why the loop can't go on, once the compositor says so.
    lost: Option<String>,
}

/// Sends the loop what the reading thread made of read number `read`. `work` decodes what an app
/// sent, so a panic in it must not leave the loop waiting: the loop gets that same read back with no
/// formats, which it counts and goes on from.
fn deliver(results: &channel::Sender<Back>, read: u64, work: impl FnOnce() -> Back) {
    let back = crate::shell::supervisor::contain(work).unwrap_or_else(|why| {
        tracing::warn!("clipboard: reading a copy panicked, the read comes back empty: {why}");
        Back { read: Read { read, primary: None, formats: Formats::new() }, picture: None }
    });
    _ = results.send(back);
}

/// The Wayland loop, till `stop` is asked for (`Ok`), the compositor goes
/// away or the D-Bus side does (`Err`).
fn watch(
    store: Arc<Store>,
    requests: channel::Channel<Request>,
    changed: Arc<Notify>,
    stop: &crate::shell::supervisor::Stop,
    bus_gone: &AtomicBool,
) -> Result<(), Box<dyn std::error::Error>> {
    // The compositor's own socket: not a WAYLAND_SOCKET handed down.
    let display = std::env::var("WAYLAND_DISPLAY")?;
    let path = if display.starts_with('/') {
        PathBuf::from(display)
    } else {
        PathBuf::from(std::env::var("XDG_RUNTIME_DIR")?).join(display)
    };
    let conn = Connection::from_socket(UnixStream::connect(path)?)?;
    let (globals, event_queue) = registry_queue_init::<State>(&conn)?;
    let qh = event_queue.handle();
    let manager: ExtDataControlManagerV1 = globals.bind(&qh, 1..=1, ())?;
    let seat: WlSeat = globals.bind(&qh, 1..=9, ())?;

    let mut event_loop = calloop::EventLoop::<'static, State>::try_new()?;
    let (results, read) = channel::channel::<Back>();
    let mut state = State {
        device: Some(manager.get_data_device(&seat, &qh, ())),
        manager,
        sources: HashMap::new(),
        conn: conn.clone(),
        qh,
        keeper: Keeper::default(),
        reads: Reads::default(),
        emptied: Emptied::default(),
        timers: event_loop.handle(),
        store,
        changed,
        results,
        lost: None,
    };
    WaylandSource::new(conn, event_queue)
        .insert(event_loop.handle())
        .map_err(|err| err.error)?;
    event_loop
        .handle()
        .insert_source(read, |event, (), state: &mut State| {
            if let channel::Event::Msg(back) = event {
                state.read_back(back);
            }
        })
        .map_err(|err| err.error)?;
    event_loop
        .handle()
        .insert_source(requests, |event, (), state: &mut State| {
            if let channel::Event::Msg(Request::Copy { id, done }) = event {
                if let Some(formats) = take(&state.store, &mut state.keeper, id) {
                    state.reads.supersede();
                    state.offer(formats);
                }
                _ = done.send(());
            }
        })
        .map_err(|err| err.error)?;
    loop {
        event_loop.dispatch(Some(Duration::from_millis(500)), &mut state)?;
        if let Some(why) = state.lost.take() {
            return Err(why.into());
        }
        if bus_gone.load(Ordering::SeqCst) {
            return Err("the clipboard's D-Bus side stopped, and the service with it".into());
        }
        if stop.requested() {
            return Ok(());
        }
    }
}

impl State {
    /// Puts these formats on the clipboard, as the copying app would.
    fn offer(&mut self, formats: Formats) {
        let source = self.manager.create_data_source(&self.qh, ());
        for mime in formats.keys() {
            source.offer(mime.clone());
        }
        self.sources.insert(source.id(), formats);
        if let Some(device) = &self.device {
            device.set_selection(Some(&source));
        }
        self.emptied.filled();
        self.flush();
    }

    fn flush(&self) {
        if let Err(err) = self.conn.flush() {
            tracing::warn!("clipboard: the compositor's connection didn't flush: {err}");
        }
    }

    /// Reads all of an offer's formats at once, off the loop: the app
    /// sending them may take its time.
    fn read(&mut self, offer: &ExtDataControlOfferV1, types: Vec<String>, primary: Option<String>) {
        let mut pipes = Vec::with_capacity(types.len());
        for mime in types {
            let (reader, writer) = match std::io::pipe() {
                Ok(pipe) => pipe,
                Err(err) => {
                    tracing::warn!("clipboard: no pipe to read {mime}: {err}");
                    continue;
                }
            };
            offer.receive(mime.clone(), writer.as_fd());
            pipes.push((mime, reader));
        }
        if pipes.is_empty() {
            return;
        }
        self.flush();
        let read = self.reads.start();
        let results = self.results.clone();
        std::thread::spawn(move || {
            deliver(&results, read, move || {
                let formats = keep::read_all(pipes, primary.as_deref(), &Limits::default());
                Back::prepare(Read { read, primary, formats })
            });
        });
    }

    /// A read back: written down, and kept only if it's the newest. A
    /// picture comes reduced and with its thumbnail (made on the reading
    /// thread): the loop only writes the bytes down.
    fn read_back(&mut self, back: Back) {
        let Back { read, picture } = back;
        let landed = land(&mut self.reads, &mut self.keeper, read);
        let recorded = match (landed.record, picture) {
            (Some((mime, _)), Some(picture)) if mime == IMAGE_TYPE => {
                self.store.record_picture(&picture.png, picture.thumbnail.as_deref())
            }
            (Some((mime, _)), None) if mime == IMAGE_TYPE => None,
            (Some((mime, bytes)), _) => self.store.record(&mime, &bytes),
            (None, _) => None,
        };
        if recorded.is_some() {
            self.changed.notify_one();
        }
        if landed.fresh {
            self.offer_kept_if_due();
        }
    }

    /// The clipboard emptied: the last copy goes back if it stays empty for
    /// the grace, not in the gap an app leaves right before copying.
    fn clipboard_emptied(&mut self) {
        self.emptied.cleared(Instant::now());
        let timer = calloop::timer::Timer::from_duration(GRACE);
        let inserted = self.timers.insert_source(timer, |_, (), state: &mut State| {
            state.offer_kept_if_due();
            calloop::timer::TimeoutAction::Drop
        });
        if let Err(err) = inserted {
            tracing::warn!("clipboard: no timer to put the last copy back: {err}");
        }
    }

    /// The last copy goes back, if the clipboard stayed empty long enough.
    fn offer_kept_if_due(&mut self) {
        if !self.emptied.due(Instant::now(), self.reads.pending()) {
            return;
        }
        match self.keeper.emptied() {
            Some(formats) => self.offer(formats),
            None => self.emptied.filled(),
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(_: &mut Self, _: &WlSeat, _: <WlSeat as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<ExtDataControlManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ExtDataControlManagerV1,
        _: <ExtDataControlManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtDataControlDeviceV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_device_v1::Event::Selection { id: Some(offer) } => {
                state.emptied.filled();
                let types = offer
                    .data::<OfferData>()
                    .map(|data| data.types.lock().unwrap_or_else(PoisonError::into_inner).clone())
                    .unwrap_or_default();
                match state.keeper.offered(&types) {
                    Offer::Read { types, primary } if !types.is_empty() => state.read(&offer, types, primary),
                    Offer::Secret => state.reads.supersede(),
                    Offer::Read { .. } | Offer::Ours => {}
                }
                offer.destroy();
            }
            ext_data_control_device_v1::Event::Selection { id: None } => state.clipboard_emptied(),
            ext_data_control_device_v1::Event::Finished => {
                state.lost = Some("the compositor took the seat's data device away".to_string());
            }
            // The primary selection (middle click) isn't kept; its offer is
            // let go all the same, not to pile up.
            ext_data_control_device_v1::Event::PrimarySelection { id: Some(offer) } => offer.destroy(),
            _ => {}
        }
    }

    wayland_client::event_created_child!(State, ExtDataControlDeviceV1, [
        ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, OfferData::default()),
    ]);
}

impl Dispatch<ExtDataControlOfferV1, OfferData> for State {
    fn event(
        _: &mut Self,
        _: &ExtDataControlOfferV1,
        event: ext_data_control_offer_v1::Event,
        data: &OfferData,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_data_control_offer_v1::Event::Offer { mime_type } = event {
            data.types.lock().unwrap_or_else(PoisonError::into_inner).push(mime_type);
        }
    }
}

impl Dispatch<ExtDataControlSourceV1, ()> for State {
    fn event(
        state: &mut Self,
        source: &ExtDataControlSourceV1,
        event: ext_data_control_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let id = source.id();
        match event {
            ext_data_control_source_v1::Event::Send { mime_type, fd } => {
                if let Some(bytes) = state.sources.get(&id).and_then(|formats| formats.get(&mime_type)).cloned() {
                    // Written off the loop: the other end reads at its pace.
                    std::thread::spawn(move || {
                        write_out(&mime_type, || send(fd, &bytes, Limits::default().idle));
                    });
                }
            }
            ext_data_control_source_v1::Event::Cancelled => {
                state.sources.remove(&id);
                source.destroy();
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, sync::Arc, time::Duration};

    use futures::StreamExt;
    use zbus::connection::Builder;

    use super::*;
    use crate::central::clipboard::{
        Store,
        keep::{HISTORY_MARK, SECRET_HINT},
        testbus,
    };

    #[zbus::proxy(
        interface = "io.github.Aenes0.CosmicCentral.Clipboard",
        default_service = "io.github.Aenes0.CosmicCentral.Clipboard",
        default_path = "/io/github/Aenes0/CosmicCentral/Clipboard"
    )]
    trait Clipboard {
        fn copy(&self, id: u64) -> zbus::Result<()>;
        fn pin(&self, id: u64) -> zbus::Result<()>;
        fn remove(&self, id: u64) -> zbus::Result<()>;
        fn clear(&self) -> zbus::Result<()>;
        #[zbus(signal)]
        fn changed(&self) -> zbus::Result<()>;
    }

    fn t(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn formats(pairs: &[(&str, &[u8])]) -> Formats {
        pairs.iter().map(|(mime, bytes)| (mime.to_string(), Arc::new(bytes.to_vec()))).collect()
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("central-service-{name}-{}", std::process::id()));
        _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_secret_clears_what_was_kept() {
        let mut keeper = Keeper { kept: Some(formats(&[("text/plain", b"a")])) };

        assert_eq!(keeper.offered(&t(&["text/plain", SECRET_HINT])), Offer::Secret);

        assert_eq!(keeper.emptied(), None);
    }

    #[test]
    fn our_own_offer_changes_nothing() {
        let kept = formats(&[("text/plain", b"a")]);
        let mut keeper = Keeper { kept: Some(kept.clone()) };

        assert_eq!(keeper.offered(&t(&["text/plain", HISTORY_MARK])), Offer::Ours);

        assert_eq!(keeper.kept, Some(kept));
    }

    #[test]
    fn another_offer_is_read_in_its_readable_formats() {
        let mut keeper = Keeper::default();

        assert_eq!(
            keeper.offered(&t(&["TARGETS", "text/html", "UTF8_STRING"])),
            Offer::Read { types: t(&["text/html", "UTF8_STRING"]), primary: Some("UTF8_STRING".to_string()) }
        );
    }

    #[test]
    fn an_empty_read_keeps_the_last_copy() {
        let a = formats(&[("text/plain", b"a")]);
        let mut keeper = Keeper::default();
        keeper.received(a.clone());

        keeper.received(Formats::new());

        assert_eq!(keeper.kept, Some(a));
    }

    #[test]
    fn copy_again_is_what_comes_back() {
        let mut keeper = Keeper::default();
        keeper.received(formats(&[("text/plain", b"a"), ("text/html", b"<b>a</b>")]));

        keeper.copied(formats(&[("text/plain", b"b")]));

        let back = keeper.emptied().unwrap();
        assert_eq!(back.len(), 2);
        assert_eq!(back["text/plain"].as_slice(), b"b");
        assert!(back.contains_key(HISTORY_MARK));
    }

    #[test]
    fn only_the_newest_read_counts() {
        let mut reads = Reads::default();
        let old = reads.start();
        let new = reads.start();

        assert!(!reads.finish(old));
        assert!(reads.pending());
        assert!(reads.finish(new));
        assert!(!reads.pending());

        let superseded = reads.start();
        reads.supersede();
        assert!(!reads.pending());
        assert!(!reads.finish(superseded));
    }

    fn read_of(read: u64, bytes: &[u8]) -> Read {
        Read { read, primary: Some("text/plain".to_string()), formats: formats(&[("text/plain", bytes)]) }
    }

    #[test]
    fn a_read_overtaken_by_a_copy_is_written_down_but_not_kept() {
        let mut reads = Reads::default();
        let mut keeper = Keeper::default();
        let old = reads.start();
        // A copy from the history while `old` is still read.
        keeper.copied(formats(&[("text/plain", b"from history")]));
        reads.supersede();

        let landed = land(&mut reads, &mut keeper, read_of(old, b"copied"));

        let (mime, bytes) = landed.record.expect("the copy is written down");
        assert_eq!(mime, "text/plain");
        assert_eq!(bytes.as_slice(), b"copied");
        assert!(!landed.fresh);
        assert_eq!(keeper.emptied().unwrap()["text/plain"].as_slice(), b"from history");
    }

    #[test]
    fn a_read_overtaken_by_a_password_is_not_kept_over_it() {
        let mut reads = Reads::default();
        let mut keeper = Keeper::default();
        let old = reads.start();
        assert_eq!(keeper.offered(&t(&["text/plain", SECRET_HINT])), Offer::Secret);
        reads.supersede();

        let landed = land(&mut reads, &mut keeper, read_of(old, b"before the password"));

        assert!(landed.record.is_some());
        assert!(!landed.fresh);
        assert_eq!(keeper.emptied(), None);
    }

    #[test]
    fn the_newest_read_is_written_down_and_kept() {
        let mut reads = Reads::default();
        let mut keeper = Keeper::default();
        let read = reads.start();

        let landed = land(&mut reads, &mut keeper, read_of(read, b"a"));

        assert!(landed.record.is_some());
        assert!(landed.fresh);
        assert_eq!(keeper.emptied().unwrap()["text/plain"].as_slice(), b"a");
    }

    #[test]
    fn cleared_right_before_a_copy_puts_nothing_back() {
        // Chromium and Electron empty the clipboard, then copy.
        let start = std::time::Instant::now();
        let mut emptied = Emptied::default();
        emptied.cleared(start);

        emptied.filled();

        assert!(!emptied.due(start + GRACE * 4, false));
    }

    #[test]
    fn empty_for_the_whole_grace_puts_the_last_copy_back() {
        let start = std::time::Instant::now();
        let mut emptied = Emptied::default();
        emptied.cleared(start);

        assert!(!emptied.due(start, false));
        assert!(!emptied.due(start + GRACE - Duration::from_millis(1), false));
        assert!(emptied.due(start + GRACE, false));
    }

    #[test]
    fn a_copy_still_read_comes_before_the_last_one() {
        let start = std::time::Instant::now();
        let mut emptied = Emptied::default();
        emptied.cleared(start);

        assert!(!emptied.due(start + GRACE * 4, true));
    }

    #[test]
    fn never_emptied_puts_nothing_back() {
        let start = std::time::Instant::now();

        assert!(!Emptied::default().due(start + GRACE * 4, false));
    }

    #[test]
    fn a_reader_that_never_reads_is_given_up() {
        let (reader, writer) = std::io::pipe().unwrap();
        let bytes = vec![7u8; 1024 * 1024];
        let started = std::time::Instant::now();

        let sent = send(OwnedFd::from(writer), &bytes, Duration::from_millis(200));

        assert!(!sent);
        assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
        drop(reader);
    }

    #[test]
    fn a_reader_gets_all_of_it() {
        use std::io::Read as _;
        let (mut reader, writer) = std::io::pipe().unwrap();
        let bytes: Vec<u8> = (0..300_000u32).map(|i| i as u8).collect();
        let reading = std::thread::spawn(move || {
            let mut got = Vec::new();
            reader.read_to_end(&mut got).unwrap();
            got
        });

        assert!(send(OwnedFd::from(writer), &bytes, Duration::from_millis(200)));

        assert_eq!(reading.join().unwrap(), bytes);
    }

    #[tokio::test]
    async fn the_bus_going_away_is_noticed() {
        let Some(bus) = testbus::Bus::start() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let service = Service {
            store: Arc::new(Store::at(scratch("gone"))),
            requests: calloop::channel::channel::<Request>().0,
        };
        let conn = serve(Builder::address(bus.address()).unwrap(), service).await.unwrap();

        drop(bus);

        tokio::time::timeout(Duration::from_secs(5), closed(&conn)).await.expect("the bus closing went unnoticed");
    }

    #[test]
    fn a_copy_from_the_history_is_kept_and_goes_to_the_top() {
        let store = Store::at(scratch("take"));
        store.record("text/plain", b"one").unwrap();
        store.record("text/plain", b"two").unwrap();
        let one = store.load()[1].id;
        let mut keeper = Keeper::default();

        let formats = take(&store, &mut keeper, one).unwrap();

        assert_eq!(formats["text/plain"].as_slice(), b"one");
        assert_eq!(keeper.kept, Some(formats));
        assert_eq!(store.load()[0].id, one);
        assert!(take(&store, &mut keeper, 12345).is_none());
    }

    /// The next Changed signal, or a failure after a while.
    async fn next_change(changes: &mut ChangedStream) {
        tokio::time::timeout(Duration::from_secs(5), changes.next())
            .await
            .expect("no Changed signal")
            .expect("signal stream ended");
    }

    #[tokio::test]
    async fn methods_write_the_file_and_signal_changed() {
        let Some(bus) = testbus::Bus::start() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let store = Arc::new(Store::at(scratch("methods")));
        store.record("text/plain", b"one").unwrap();
        store.record("text/plain", b"two").unwrap();
        let (two, one) = (store.load()[0].id, store.load()[1].id);
        let (requests, channel) = calloop::channel::channel::<Request>();
        let _server = serve(Builder::address(bus.address()).unwrap(), Service { store: store.clone(), requests })
            .await
            .unwrap();
        let client = Builder::address(bus.address()).unwrap().build().await.unwrap();
        let proxy = ClipboardProxy::new(&client).await.unwrap();
        let mut changes = proxy.receive_changed().await.unwrap();

        proxy.pin(one).await.unwrap();
        proxy.remove(two).await.unwrap();

        let entries = store.load();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, one);
        assert!(entries[0].pinned);
        next_change(&mut changes).await;
        next_change(&mut changes).await;

        // A copy goes to the Wayland loop: a thread stands for it here.
        store.record("text/plain", b"three").unwrap();
        let looping = {
            let store = store.clone();
            std::thread::spawn(move || {
                let Ok(Request::Copy { id, done }) = channel.recv() else {
                    panic!("no copy requested");
                };
                let taken = take(&store, &mut Keeper::default(), id).is_some();
                _ = done.send(());
                taken
            })
        };
        proxy.copy(one).await.unwrap();

        assert!(looping.join().unwrap());
        assert_eq!(store.load()[0].id, one);
        next_change(&mut changes).await;
    }

    #[tokio::test]
    async fn a_second_service_cannot_take_the_name() {
        let Some(bus) = testbus::Bus::start() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let service = || Service {
            store: Arc::new(Store::at(scratch("second"))),
            requests: calloop::channel::channel::<Request>().0,
        };
        let _first = serve(Builder::address(bus.address()).unwrap(), service()).await.unwrap();

        let second = serve(Builder::address(bus.address()).unwrap(), service()).await;

        assert!(matches!(second, Err(zbus::Error::NameTaken)), "{second:?}");
    }

    #[test]
    fn a_panic_before_the_bus_thread_takes_the_name_is_an_error_not_a_hang() {
        assert!(crate::shell::supervisor::survives_with_hook(
            "central::clipboard::service::tests::a_panic_before_the_bus_thread_takes_the_name_is_an_error_not_a_hang",
            || {
                let store = Arc::new(Store::at(scratch("bus-panics")));

                let result = run_with(store, crate::shell::supervisor::Stop::default(), |_, _, _, _, _| {
                    panic!("injected: the bus thread falls before taking the name")
                });

                assert!(
                    matches!(&result, Err(why) if why.contains("stopped before taking its name")),
                    "the service must end with an error its supervisor restarts on: {result:?}"
                );
            }
        ));
    }

    #[test]
    fn a_panic_decoding_a_read_gives_the_loop_that_read_back_empty() {
        assert!(crate::shell::supervisor::survives_with_hook(
            "central::clipboard::service::tests::a_panic_decoding_a_read_gives_the_loop_that_read_back_empty",
            || {
                let (results, back) = calloop::channel::channel::<Back>();
                let mut reads = Reads::default();
                let mut keeper = Keeper::default();
                let first = reads.start();
                let sender = results.clone();
                std::thread::spawn(move || deliver(&sender, first, || panic!("injected: the decoder falls")))
                    .join()
                    .expect("the panic must stay inside the reading thread");

                let got = recv_within(&back).expect("the loop must get a result for that read");

                assert_eq!(got.read.read, first);
                assert!(got.read.formats.is_empty());
                assert!(got.picture.is_none());
                let landed = land(&mut reads, &mut keeper, got.read);
                assert!(landed.fresh, "the empty result still settles the pending read");
                assert!(!reads.pending());

                // The next read goes through as always.
                let second = reads.start();
                let sender = results.clone();
                std::thread::spawn(move || deliver(&sender, second, || Back { read: read_of(second, b"next"), picture: None }))
                    .join()
                    .unwrap();
                let got = recv_within(&back).expect("the next read must arrive");
                let landed = land(&mut reads, &mut keeper, got.read);
                assert!(landed.fresh);
                assert_eq!(landed.record.expect("the next copy is written down").1.as_slice(), b"next");
            }
        ));
    }

    /// The next thing the reading thread sent, or none after a while.
    fn recv_within(back: &calloop::channel::Channel<Back>) -> Option<Back> {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if let Ok(got) = back.try_recv() {
                return Some(got);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    }

    #[test]
    fn a_panic_sending_to_an_app_ends_only_that_send() {
        assert!(crate::shell::supervisor::survives_with_hook(
            "central::clipboard::service::tests::a_panic_sending_to_an_app_ends_only_that_send",
            || {
                let sending = std::thread::spawn(|| write_out("text/plain", || panic!("injected: the send falls")));

                assert!(sending.join().is_ok(), "the panic must not leave the sending thread");

                // The next send on another thread runs as usual.
                let (mut reader, writer) = std::io::pipe().unwrap();
                let next = std::thread::spawn(move || {
                    write_out("text/plain", || send(OwnedFd::from(writer), b"ok", Duration::from_millis(200)));
                });
                let mut got = String::new();
                std::io::Read::read_to_string(&mut reader, &mut got).unwrap();
                next.join().unwrap();
                assert_eq!(got, "ok");
            }
        ));
    }

    #[test]
    fn only_the_old_entry_point_ends_the_process() {
        let src = include_str!("service.rs");
        assert_eq!(src.matches("process::exit(").count(), 2 + 1); // the two in `main`, and this line
    }
}
