// SPDX-License-Identifier: GPL-3.0-only

//! The applet's side of the shell socket: one persistent connection, kept up by reconnecting.
//!
//! `run` owns the connection. Commands pass through an [`Outbox`] (latest-wins for hover and
//! geometry, discrete ones never lost). A frame written to the socket is kept until the shell's
//! `Ack` says it applied it, so a shell that dies with the frame unread does not take the command
//! with it: after a reconnect the outbox resends `Hello`, whatever was not confirmed (the shell drops
//! what it already applied), whatever was never written and the last state. The connection task is
//! the connection's only writer, and it asks the outbox for a frame only when the socket can take it.

use std::hash::{Hash, Hasher};
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use cosmic::iced::{Subscription, stream};
use futures::channel::mpsc::{Sender, TryRecvError, UnboundedReceiver, UnboundedSender, unbounded};
use futures::{SinkExt, StreamExt};
use tokio::net::UnixStream;

use super::activation;
use super::proto::{AppletCmd, Client, Decoder, Hello, ShellEvent};
use super::queue::{Outbox, Pushed};
use super::server::now_us;

/// Waits between attempts to reach the shell; the last one repeats.
pub const BACKOFF_MS: [u64; 5] = [50, 100, 200, 400, 800];
/// Bytes read from the socket at once.
const READ_CHUNK: usize = 16 * 1024;
/// Frames written per wake of the socket, so reading and new commands are not starved.
const FRAMES_PER_WAKE: usize = 64;
/// Events queued towards the UI before the connection task waits for it.
const EVENTS_CAPACITY: usize = 64;

/// What the connection tells the applet.
#[derive(Debug, Clone)]
pub enum ClientEvent {
    /// The task is running; the handle sends commands to the shell.
    Ready(ClientHandle),
    /// The shell read our `Hello` (it answered with `Welcome`).
    Up,
    /// The connection dropped (once per drop, after an `Up`).
    Down,
    /// Anything else the shell sent (its `Ack`s are the client's own and never show up here).
    Event(ShellEvent),
}

/// Sends commands to the shell from anywhere in the applet.
#[derive(Debug, Clone)]
pub struct ClientHandle {
    tx: UnboundedSender<AppletCmd>,
}

impl ClientHandle {
    /// Never blocks. Past this call the outbox owns the command; one it can no longer keep is logged.
    pub fn send(&self, cmd: AppletCmd) {
        if let Err(err) = self.tx.unbounded_send(cmd) {
            tracing::warn!(
                "the shell connection task is gone, command dropped: {:?}",
                err.into_inner()
            );
        }
    }
}

/// This process's environment for `Hello.env` (all of it; the shell filters). Entries that are not
/// valid UTF-8 are left out.
pub fn own_env() -> Vec<(String, String)> {
    std::env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}

/// The `Hello` as a subscription key: what tells one applet from another, not its environment.
struct HelloKey(Hello);

impl Hash for HelloKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.version.hash(state);
        self.0.client.hash(state);
        self.0.output.hash(state);
        self.0.pid.hash(state);
    }
}

/// The connection as an iced subscription. First event: `Ready` with the handle for commands.
/// An applet (not the `Ctl` tool) told `Incompatible` exits with code 0: `cosmic-panel` starts it
/// again, with the new binary.
pub fn subscription(hello: Hello) -> Subscription<ClientEvent> {
    Subscription::run_with(HelloKey(hello), |key| {
        let hello = key.0.clone();
        stream::channel(
            EVENTS_CAPACITY,
            move |mut output: Sender<ClientEvent>| async move {
                let (tx, cmds) = unbounded();
                if output
                    .send(ClientEvent::Ready(ClientHandle { tx }))
                    .await
                    .is_ok()
                {
                    let client = hello.client;
                    let path = activation::socket_path();
                    if connect_and_serve(path, hello, cmds, output).await == End::Incompatible
                        && client != Client::Ctl
                    {
                        tracing::warn!(
                            "this applet is older than the shell: leaving to be restarted"
                        );
                        // The one exit of the applet's side: the panel restarts it.
                        std::process::exit(0);
                    }
                }
                // Ending the stream would only make iced start it again, in a loop.
                futures::future::pending::<()>().await;
            },
        )
    })
}

/// The connection task against `path`, for tests and for `subscription`. Returns when the handle is
/// dropped, the UI is gone, or the shell said `Incompatible` (it never reconnects after that).
pub async fn run(
    path: PathBuf,
    hello: Hello,
    cmds: UnboundedReceiver<AppletCmd>,
    events: Sender<ClientEvent>,
) {
    connect_and_serve(path, hello, cmds, events).await;
}

/// Why `connect_and_serve` returned.
#[derive(Debug, PartialEq, Eq)]
enum End {
    /// The shell speaks another protocol version.
    Incompatible,
    /// Nobody is left to send commands or to read events.
    Shutdown,
}

/// Why one connection ended.
enum Exit {
    Dropped,
    Incompatible,
    Shutdown,
}

/// What the connection task keeps across connections.
struct Link {
    outbox: Outbox,
    cmds: UnboundedReceiver<AppletCmd>,
    events: Sender<ClientEvent>,
    /// Some frame of the connection in hand was handed out by the outbox: a new connection must
    /// resend the state.
    handed_out: bool,
    /// `Up` was sent and `Down` has not been yet.
    up: bool,
    /// Failures in a row since the last `Up`.
    failures: usize,
}

async fn connect_and_serve(
    path: PathBuf,
    hello: Hello,
    cmds: UnboundedReceiver<AppletCmd>,
    events: Sender<ClientEvent>,
) -> End {
    let mut link = Link {
        outbox: Outbox::new(hello),
        cmds,
        events,
        handed_out: false,
        up: false,
        failures: 0,
    };
    loop {
        match UnixStream::connect(&path).await {
            Ok(stream) => {
                if link.handed_out {
                    link.outbox.on_reconnect();
                    link.handed_out = false;
                }
                let exit = link.session(stream).await;
                if link.up {
                    link.up = false;
                    tracing::warn!("the shell closed the connection: reconnecting");
                    if !link.emit(ClientEvent::Down).await {
                        return End::Shutdown;
                    }
                }
                match exit {
                    Exit::Incompatible => return End::Incompatible,
                    Exit::Shutdown => return End::Shutdown,
                    Exit::Dropped => {}
                }
            }
            Err(err) => {
                // Once per streak: the retries go on every 800 ms for as long as the shell is down.
                if link.failures == 0 {
                    tracing::warn!(
                        "cannot reach the shell at {}: {err}; retrying",
                        path.display()
                    );
                } else {
                    tracing::debug!("cannot reach the shell at {}: {err}", path.display());
                }
            }
        }
        let wait = BACKOFF_MS[link.failures.min(BACKOFF_MS.len() - 1)];
        link.failures += 1;
        if !link.pause(Duration::from_millis(wait)).await {
            return End::Shutdown;
        }
    }
}

impl Link {
    /// Hands `event` to the applet; `false` when nobody listens any more.
    async fn emit(&mut self, event: ClientEvent) -> bool {
        self.events.send(event).await.is_ok()
    }

    fn push(&mut self, cmd: AppletCmd) {
        if let Pushed::Overflow(dropped) = self.outbox.push(cmd) {
            tracing::error!(
                "the outbox is full ({} given up so far): the oldest held command was dropped: {dropped:?}",
                self.outbox.dropped()
            );
        }
    }

    /// Waits `wait` while taking in the commands that come; `false` when the handle was dropped.
    async fn pause(&mut self, wait: Duration) -> bool {
        let sleep = tokio::time::sleep(wait);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                () = &mut sleep => return true,
                cmd = self.cmds.next() => match cmd {
                    Some(cmd) => self.push(cmd),
                    None => return false,
                },
            }
        }
    }

    /// One connection, until it ends. Reads, writes and takes in commands in this one task.
    async fn session(&mut self, stream: UnixStream) -> Exit {
        let mut decoder = Decoder::default();
        let mut buf = vec![0u8; READ_CHUNK];
        // The frame being written, and how much of it already is.
        let mut inflight: Vec<u8> = Vec::new();
        let mut written = 0usize;
        // The handle was dropped: flush what is queued, then end.
        let mut closing = false;
        loop {
            // What is waiting goes into the outbox first, so a newer hover replaces an older one
            // still unsent instead of both being written. Only while the outbox has room (what is
            // written but not yet confirmed counts): the rest waits in the channel (back-pressure) so
            // a burst never overflows a live connection.
            while !closing && self.outbox.has_room() {
                match self.cmds.try_recv() {
                    Ok(cmd) => self.push(cmd),
                    Err(TryRecvError::Closed) => closing = true,
                    Err(TryRecvError::Empty) => break,
                }
            }
            let room = self.outbox.has_room();
            let want_write = !inflight.is_empty() || self.outbox.len() > 0;
            if closing && !want_write {
                return Exit::Shutdown;
            }
            tokio::select! {
                ready = stream.readable() => {
                    if let Err(err) = ready {
                        tracing::debug!("shell connection: {err}");
                        return Exit::Dropped;
                    }
                    if let Some(exit) = self.read_some(&stream, &mut decoder, &mut buf).await {
                        return exit;
                    }
                }
                cmd = self.cmds.next(), if !closing && room => match cmd {
                    Some(cmd) => self.push(cmd),
                    None => closing = true,
                },
                ready = stream.writable(), if want_write => {
                    if let Err(err) = ready.and_then(|()| self.write_some(&stream, &mut inflight, &mut written)) {
                        tracing::debug!("shell connection: {err}");
                        return Exit::Dropped;
                    }
                }
            }
        }
    }

    /// Reads what is there and handles every whole event; `Some` when the connection is over.
    async fn read_some(
        &mut self,
        stream: &UnixStream,
        decoder: &mut Decoder,
        buf: &mut [u8],
    ) -> Option<Exit> {
        match stream.try_read(buf) {
            Ok(0) => return Some(Exit::Dropped),
            Ok(read) => decoder.push(&buf[..read]),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => return None,
            Err(err) => {
                tracing::debug!("shell connection: {err}");
                return Some(Exit::Dropped);
            }
        }
        loop {
            match decoder.next::<ShellEvent>() {
                Ok(Some(Ok(frame))) => {
                    if let Some(exit) = self.on_event(frame.body).await {
                        return Some(exit);
                    }
                }
                // A shell newer than this applet: skipped, never fatal.
                Ok(Some(Err(seq))) => {
                    tracing::debug!("event seq {seq} from the shell skipped (unknown)");
                }
                Ok(None) => return None,
                Err(err) => {
                    tracing::warn!("the shell sent something unreadable: {err}");
                    return Some(Exit::Dropped);
                }
            }
        }
    }

    async fn on_event(&mut self, event: ShellEvent) -> Option<Exit> {
        if let ShellEvent::Ack { upto } = event {
            // The client's own business: nothing up to `upto` needs resending.
            self.outbox.ack(upto);
            return None;
        }
        let announced = match &event {
            ShellEvent::Welcome { .. } if !self.up => {
                self.up = true;
                self.failures = 0;
                self.emit(ClientEvent::Up).await
            }
            ShellEvent::Incompatible { shell_version } => {
                tracing::warn!("the shell speaks protocol {shell_version}, this applet another");
                let told = self.emit(ClientEvent::Event(event)).await;
                return Some(if told {
                    Exit::Incompatible
                } else {
                    Exit::Shutdown
                });
            }
            _ => true,
        };
        if announced && self.emit(ClientEvent::Event(event)).await {
            None
        } else {
            Some(Exit::Shutdown)
        }
    }

    /// Writes while the socket takes bytes; asks the outbox for a frame only when it can be written.
    fn write_some(
        &mut self,
        stream: &UnixStream,
        inflight: &mut Vec<u8>,
        written: &mut usize,
    ) -> io::Result<()> {
        for _ in 0..FRAMES_PER_WAKE {
            if inflight.is_empty() {
                let Some(frame) = self.outbox.next(now_us()) else {
                    return Ok(());
                };
                self.handed_out = true;
                match super::proto::encode(&frame) {
                    Ok(bytes) => {
                        *inflight = bytes;
                        *written = 0;
                    }
                    Err(err) => {
                        tracing::error!("command seq {} not sent: {err}", frame.seq);
                        continue;
                    }
                }
            }
            match stream.try_write(&inflight[*written..]) {
                Ok(n) => *written += n,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(err) => return Err(err),
            }
            if *written < inflight.len() {
                // The kernel buffer is full: wait until the socket is writable again.
                return Ok(());
            }
            inflight.clear();
            *written = 0;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use futures::StreamExt;
    use futures::channel::mpsc::{UnboundedSender, unbounded};
    use tokio::task::JoinHandle;

    use super::*;
    use crate::bar::popups::proto::AnchorEdge;
    use crate::shell::proto::{Client, Geometry, Hover, MenuRequest, StartAction, WindowAction};
    use crate::shell::server::test_support::*;
    use crate::shell::server::{ServerEvent, ServerHandle};

    /// A running `client::run` whose events pile up in `seen`.
    struct Applet {
        tx: UnboundedSender<AppletCmd>,
        seen: Arc<Mutex<Vec<ClientEvent>>>,
        run: JoinHandle<()>,
        drain: JoinHandle<()>,
    }

    fn applet(path: PathBuf) -> Applet {
        let (tx, cmds) = unbounded();
        let (events, mut rx) = futures::channel::mpsc::channel(64);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let drain = tokio::spawn(async move {
            while let Some(event) = rx.next().await {
                sink.lock().unwrap().push(event);
            }
        });
        let run = tokio::spawn(run(path, hello(Client::Taskbar, "DP-1"), cmds, events));
        Applet {
            tx,
            seen,
            run,
            drain,
        }
    }

    impl Applet {
        fn send(&self, cmd: AppletCmd) {
            self.tx.unbounded_send(cmd).unwrap();
        }

        /// `Up` and `Down` so far, in order.
        fn link(&self) -> Vec<&'static str> {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .filter_map(|e| match e {
                    ClientEvent::Up => Some("up"),
                    ClientEvent::Down => Some("down"),
                    _ => None,
                })
                .collect()
        }
    }

    impl Drop for Applet {
        fn drop(&mut self) {
            self.run.abort();
            self.drain.abort();
        }
    }

    fn hover(app: &str) -> Hover {
        Hover {
            anchor: AnchorEdge::Bottom,
            icon_center: 10.0,
            app_id: app.into(),
            icon_name: app.into(),
            window_ids: vec![],
        }
    }

    fn menu() -> AppletCmd {
        AppletCmd::Menu(MenuRequest {
            anchor: AnchorEdge::Bottom,
            icon_center: 10.0,
            app_id: "a".into(),
            original_app_id: "a".into(),
            app_name: "A".into(),
            icon_name: "a".into(),
            exec: None,
            terminal: false,
            is_pinned: false,
            actions: vec![],
            window_ids: vec![],
        })
    }

    fn bodies(server: &crate::shell::server::test_support::Server) -> Vec<AppletCmd> {
        server.cmds().into_iter().map(|frame| frame.body).collect()
    }

    #[tokio::test]
    async fn frames_arrive_in_the_order_they_were_sent() {
        let dir = TempDir::new("order");
        let server = start(listener(&dir.sock()));
        let applet = applet(dir.sock());

        // 1 000 mixed commands in one burst, without waiting for the server: even ones are discrete,
        // odd ones are "latest wins" hovers.
        const TOTAL: usize = 1000;
        for i in 0..TOTAL {
            if i % 2 == 0 {
                applet.send(AppletCmd::Window(WindowAction::Activate(i.to_string())));
            } else {
                applet.send(AppletCmd::Hover(Some(hover(&i.to_string()))));
            }
        }
        let last_hover = (TOTAL - 1).to_string();
        // The whole burst now fits in the outbox, so every hover but the last collapses into the
        // place of the first one, ahead of the discretes: the last hover alone no longer says that
        // everything arrived. Wait for it and for the last discrete.
        let last_discrete = (TOTAL - 2).to_string();
        server
            .wait_for("the last hover and the last discrete", |events| {
                let delivered = |wanted: &dyn Fn(&AppletCmd) -> bool| {
                    events.iter().any(|e| {
                        matches!(e, ServerEvent::Cmd { frame, .. } if wanted(&frame.body))
                    })
                };
                delivered(&|body| {
                    matches!(body, AppletCmd::Hover(Some(h)) if h.app_id == last_hover)
                }) && delivered(&|body| {
                    matches!(body, AppletCmd::Window(WindowAction::Activate(id)) if *id == last_discrete)
                })
            })
            .await;

        let frames = server.cmds();
        assert!(
            frames.windows(2).all(|pair| pair[0].seq < pair[1].seq),
            "seqs must be strictly increasing"
        );
        let activated: Vec<usize> = frames
            .iter()
            .filter_map(|f| match &f.body {
                AppletCmd::Window(WindowAction::Activate(id)) => id.parse().ok(),
                _ => None,
            })
            .collect();
        let expected: Vec<usize> = (0..TOTAL).step_by(2).collect();
        assert_eq!(
            activated, expected,
            "no discrete command lost, none out of order"
        );
    }

    #[tokio::test]
    async fn a_client_that_connects_before_anyone_accepts_loses_nothing() {
        let dir = TempDir::new("early");
        // Bound, as systemd does before the shell is up, but nobody accepts yet.
        let bound = listener(&dir.sock());
        let applet = applet(dir.sock());
        applet.send(AppletCmd::Start(StartAction::Toggle));
        applet.send(AppletCmd::Window(WindowAction::Activate("w1".into())));
        applet.send(AppletCmd::Dismiss);
        tokio::time::sleep(Duration::from_millis(100)).await;

        let server = start(bound);
        server
            .wait_for("the three commands", |events| {
                events
                    .iter()
                    .filter(|e| matches!(e, ServerEvent::Cmd { .. }))
                    .count()
                    >= 3
            })
            .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(matches!(
            server.events().iter().find(|e| matches!(e, ServerEvent::Connected { .. })),
            Some(ServerEvent::Connected { hello, .. }) if hello.client == Client::Taskbar
        ));
        assert_eq!(
            bodies(&server),
            vec![
                AppletCmd::Start(StartAction::Toggle),
                AppletCmd::Window(WindowAction::Activate("w1".into())),
                AppletCmd::Dismiss,
            ]
        );
        let seqs: Vec<u64> = server.cmds().iter().map(|f| f.seq).collect();
        assert_eq!(seqs, vec![1, 2, 3], "Hello is seq 0, outside the numbering");
    }

    // Review focus 2: the shell restarts in the middle of an interaction.
    #[tokio::test]
    async fn when_the_server_goes_away_the_client_reconnects_and_resends_its_state() {
        let dir = TempDir::new("reconnect");
        let first = start(listener(&dir.sock()));
        let applet = applet(dir.sock());
        let geometry = AppletCmd::Geometry(Geometry {
            icon_px: 32,
            scale: 1.0,
        });
        applet.send(geometry.clone());
        applet.send(AppletCmd::Hover(Some(hover("A"))));
        applet.send(menu());
        first
            .wait_for("everything delivered to the first shell", |events| {
                events.iter().any(|e| {
                    matches!(e, ServerEvent::Cmd { frame, .. } if matches!(frame.body, AppletCmd::Menu(_)))
                })
            })
            .await;
        wait_until("the first Up", || applet.link() == ["up"]).await;
        // The Menu (seq 3) is applied and its mark is durable: the Ack is on its way to the applet.
        wait_until("the Menu confirmed", || {
            dir.persisted_mark(Client::Taskbar, "DP-1") == Some(3)
        })
        .await;

        first.stop().await;
        wait_until("Down", || applet.link() == ["up", "down"]).await;

        let second = start(listener(&dir.sock()));
        wait_until("Up again", || applet.link() == ["up", "down", "up"]).await;
        second
            .wait_for("the resent state", |events| {
                events
                    .iter()
                    .filter(|e| matches!(e, ServerEvent::Cmd { .. }))
                    .count()
                    >= 2
            })
            .await;
        // Long enough for a stray Menu to show up if the client resent it.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(matches!(
            second.events().iter().find(|e| matches!(e, ServerEvent::Connected { .. })),
            Some(ServerEvent::Connected { hello, .. }) if hello.client == Client::Taskbar
        ));
        assert_eq!(
            bodies(&second),
            vec![geometry, AppletCmd::Hover(Some(hover("A")))],
            "Hello, Geometry and Hover(A), and no second Menu"
        );
        assert_eq!(applet.link(), ["up", "down", "up"]);
    }

    #[tokio::test]
    async fn a_ping_is_answered() {
        let dir = TempDir::new("ping");
        let server = start(listener(&dir.sock()));
        let handle: ServerHandle = server.handle().await;
        let applet = applet(dir.sock());
        applet.send(AppletCmd::Ping);

        // Acting as the shell: the server hands the Ping up, the shell answers it.
        server
            .wait_for("the Ping", |events| {
                events.iter().any(|e| {
                    matches!(e, ServerEvent::Cmd { frame, .. } if frame.body == AppletCmd::Ping)
                })
            })
            .await;
        let conn = server
            .events()
            .into_iter()
            .find_map(|e| match e {
                ServerEvent::Cmd { conn, .. } => Some(conn),
                _ => None,
            })
            .unwrap();
        handle.send(conn, ShellEvent::Pong);

        wait_until("the Pong", || {
            applet
                .seen
                .lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e, ClientEvent::Event(ShellEvent::Pong)))
        })
        .await;
        assert_eq!(applet.link(), ["up"]);
    }

    fn activate(n: usize) -> AppletCmd {
        AppletCmd::Window(WindowAction::Activate(n.to_string()))
    }

    /// The `n` of every `Window(Activate(n))` the shell got, in arrival order.
    fn activated(server: &crate::shell::server::test_support::Server) -> Vec<usize> {
        server
            .cmds()
            .iter()
            .filter_map(|f| match &f.body {
                AppletCmd::Window(WindowAction::Activate(n)) => n.parse().ok(),
                _ => None,
            })
            .collect()
    }

    fn sees_no_ack(applet: &Applet) -> bool {
        !applet
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, ClientEvent::Event(ShellEvent::Ack { .. })))
    }

    // Test 1: the shell dies with frames written to its socket and never read. Nothing the first
    // shell applied comes back, everything the dead one never read is applied once, in order.
    #[tokio::test]
    async fn commands_written_to_a_shell_that_died_unread_reach_the_next_one_once() {
        let dir = TempDir::new("dead-shell");
        let a = start(listener(&dir.sock()));
        let applet = applet(dir.sock());
        for n in 0..3 {
            applet.send(activate(n));
        }
        wait_until("the mark 3 on disk", || {
            dir.persisted_mark(Client::Taskbar, "DP-1") == Some(3)
        })
        .await;
        a.stop().await;
        wait_until("Down", || applet.link() == ["up", "down"]).await;

        // A shell that is starting: the socket takes the connection and the bytes, nobody reads.
        let b = listener(&dir.sock());
        for n in 3..10 {
            applet.send(activate(n));
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(b); // killed without ever reading

        let c = start(listener(&dir.sock()));
        let handle = c.handle().await;
        c.wait_for("the seven commands", |events| {
            events
                .iter()
                .filter(|e| matches!(e, ServerEvent::Cmd { .. }))
                .count()
                >= 7
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            activated(&c),
            (3..10).collect::<Vec<_>>(),
            "exactly the unread ones, once, in order, and none of what the first shell applied"
        );
        assert_eq!(handle.lost(), 0);
        assert!(sees_no_ack(&applet), "an Ack is the client's own business");
    }

    // Test 2: the shell is away while 5000 commands arrive. The outbox keeps the newest 4096; the
    // others are not silent: the shell counts the hole.
    #[tokio::test]
    async fn five_thousand_commands_with_the_shell_away_are_applied_or_counted() {
        let dir = TempDir::new("flood");
        let a = start(listener(&dir.sock()));
        let applet = applet(dir.sock());
        applet.send(activate(100_000));
        wait_until("the mark 1 on disk", || {
            dir.persisted_mark(Client::Taskbar, "DP-1") == Some(1)
        })
        .await;
        a.stop().await;
        wait_until("Down", || applet.link() == ["up", "down"]).await;

        for n in 0..5000 {
            applet.send(activate(n));
        }
        // All of it goes into the outbox while nobody answers.
        tokio::time::sleep(Duration::from_millis(700)).await;

        let c = start(listener(&dir.sock()));
        let handle = c.handle().await;
        c.wait_for("4096 commands", |events| {
            events
                .iter()
                .filter(|e| matches!(e, ServerEvent::Cmd { .. }))
                .count()
                >= 4096
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let got = activated(&c);
        assert_eq!(got.len(), 4096);
        assert_eq!(got, (904..5000).collect::<Vec<_>>(), "the newest, in order");
        assert!(c.cmds().windows(2).all(|pair| pair[0].seq < pair[1].seq));
        assert_eq!(handle.lost(), 904);
        assert_eq!(
            got.len() as u64 + handle.lost(),
            5000,
            "none vanishes uncounted"
        );
    }
}
