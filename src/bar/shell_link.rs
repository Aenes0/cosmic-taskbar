// SPDX-License-Identifier: GPL-3.0-only

//! The bar's side of the conversation with the shell.
//!
//! The bar never decides when a preview opens or whether a menu is visible: it says what the
//! pointer did and the shell (see `shell::surfaces`) answers with surfaces. This module holds the
//! pure parts of that: the `Hello` the bar introduces itself with, how a pointer on an icon maps to
//! a command, and [`Link`], which keeps every command the bar issues before the connection exists
//! and hands them over, in order, when it does. Nothing is ever dropped here.

use cosmic::iced::core::mouse::Button;

use crate::bar::popups::proto::AnchorEdge;
use crate::shell::client::{self, ClientHandle};
use crate::shell::feed::taskbar::BarItem;
use crate::shell::proto::{
    AppletCmd, Client, Hello, Hover, LaunchRequest, MenuRequest, PROTO_VERSION, WindowAction,
};

/// Who the bar is, for the shell's `Hello`: this applet's output decides where its popups go.
pub fn hello(output: &str) -> Hello {
    Hello {
        version: PROTO_VERSION,
        client: Client::Taskbar,
        output: output.to_string(),
        pid: std::process::id(),
        env: client::own_env(),
    }
}

/// Pointer over an icon: with windows → `Hover(Some)`; without, or leaving → `Hover(None)`.
pub fn on_icon_hover(entered: bool, hover: Option<Hover>) -> AppletCmd {
    if entered {
        AppletCmd::Hover(hover)
    } else {
        AppletCmd::Hover(None)
    }
}

/// What the pointer on `item` says to the shell when it rests there: `None` without windows
/// (nothing to preview), otherwise the app, its icon and its windows, in the item's order.
pub fn hover_of(item: &BarItem, anchor: AnchorEdge, icon_center: f32) -> Option<Hover> {
    if item.windows.is_empty() {
        return None;
    }
    Some(Hover {
        anchor,
        icon_center,
        app_id: item.app_id.clone(),
        icon_name: item.icon_name.clone(),
        window_ids: item.windows.iter().map(|w| w.id.clone()).collect(),
    })
}

/// What a right click on `item` asks for: everything the menu shows comes from the item (the shell
/// already left out the windows of other screens).
pub fn menu_of(item: &BarItem, anchor: AnchorEdge, icon_center: f32) -> MenuRequest {
    MenuRequest {
        anchor,
        icon_center,
        app_id: item.app_id.clone(),
        original_app_id: item.original_app_id.clone(),
        app_name: item.name.clone(),
        icon_name: item.icon_name.clone(),
        exec: item.exec.clone(),
        terminal: item.terminal,
        is_pinned: item.pinned,
        actions: item.actions.clone(),
        window_ids: item.windows.iter().map(|w| w.id.clone()).collect(),
    }
}

/// What a click on `item` asks of the shell: left with no window → `Launch` (nothing without an
/// `Exec`); left with one → `Window(Toggle)`; left with several → `Preview` (of `hover`); middle →
/// `Launch` of a new window, or the menu when there is no `Exec`; right → `Menu`; any other button
/// → nothing.
pub fn click(
    item: &BarItem,
    button: Button,
    hover: Option<Hover>,
    menu: MenuRequest,
) -> Option<AppletCmd> {
    let launch = || {
        AppletCmd::Launch(LaunchRequest {
            app_id: item.app_id.clone(),
            action: None,
            gpu: None,
        })
    };
    match button {
        Button::Left => match item.windows.as_slice() {
            [] => item.exec.is_some().then(launch),
            [only] => Some(AppletCmd::Window(WindowAction::Toggle(only.id.clone()))),
            _ => hover.map(AppletCmd::Preview),
        },
        Button::Middle => Some(if item.exec.is_some() {
            launch()
        } else {
            AppletCmd::Menu(menu)
        }),
        Button::Right => Some(AppletCmd::Menu(menu)),
        _ => None,
    }
}

/// Where the bar's commands go: the shell connection, or a stand-in for it.
pub trait CmdSink {
    fn send(&self, cmd: AppletCmd);
}

impl CmdSink for ClientHandle {
    fn send(&self, cmd: AppletCmd) {
        ClientHandle::send(self, cmd);
    }
}

/// The bar's commands towards the shell, kept in order until the connection task exists.
#[derive(Debug, Clone)]
pub struct Link<S> {
    sink: Option<S>,
    waiting: Vec<AppletCmd>,
}

impl<S> Default for Link<S> {
    fn default() -> Self {
        Self {
            sink: None,
            waiting: Vec::new(),
        }
    }
}

impl<S: CmdSink> Link<S> {
    /// Sends `cmd` now, or keeps it (after everything already waiting) until [`Link::ready`].
    pub fn send(&mut self, cmd: AppletCmd) {
        match &self.sink {
            Some(sink) => sink.send(cmd),
            None => self.waiting.push(cmd),
        }
    }

    /// The connection task exists: what waited goes first, in the order it was issued, then the
    /// sink takes over. A later `Ready` (the subscription restarted) replaces the sink; nothing
    /// waits by then.
    pub fn ready(&mut self, sink: S) {
        for cmd in self.waiting.drain(..) {
            sink.send(cmd);
        }
        self.sink = Some(sink);
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use futures::StreamExt;
    use futures::channel::mpsc::{UnboundedSender, unbounded};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::bar::popups::proto::AnchorEdge;
    use crate::shell::client::ClientEvent;
    use crate::shell::proto::{Decoder, Frame, MenuRequest, ShellEvent, WindowAction, encode};

    impl CmdSink for UnboundedSender<AppletCmd> {
        fn send(&self, cmd: AppletCmd) {
            if let Err(err) = self.unbounded_send(cmd) {
                panic!("the test's receiver is gone: {:?}", err.into_inner());
            }
        }
    }

    fn hover(app: &str) -> Hover {
        Hover {
            anchor: AnchorEdge::Bottom,
            icon_center: 10.0,
            app_id: app.into(),
            icon_name: app.into(),
            window_ids: vec!["w".into()],
        }
    }

    fn menu(app: &str) -> AppletCmd {
        AppletCmd::Menu(MenuRequest {
            anchor: AnchorEdge::Bottom,
            icon_center: 10.0,
            app_id: app.into(),
            original_app_id: app.into(),
            app_name: app.into(),
            icon_name: app.into(),
            exec: None,
            terminal: false,
            is_pinned: false,
            actions: vec![],
            window_ids: vec![],
        })
    }

    /// Discrete command number `n`: the kind rotates, the number rides in the identifier.
    fn numbered(n: usize) -> AppletCmd {
        match n % 3 {
            0 => menu(&n.to_string()),
            1 => AppletCmd::Preview(hover(&n.to_string())),
            _ => AppletCmd::Window(WindowAction::Activate(n.to_string())),
        }
    }

    /// The number a `numbered` command carries; `None` for anything else.
    fn number_of(cmd: &AppletCmd) -> Option<usize> {
        match cmd {
            AppletCmd::Menu(m) => m.app_id.parse().ok(),
            AppletCmd::Preview(h) => h.app_id.parse().ok(),
            AppletCmd::Window(WindowAction::Activate(id)) => id.parse().ok(),
            _ => None,
        }
    }

    use crate::shell::feed::taskbar::BarWin;

    fn win(id: &str) -> BarWin {
        BarWin {
            id: id.into(),
            title: format!("title of {id}"),
            active: false,
            minimized: false,
            focused: false,
        }
    }

    fn item(app: &str, windows: &[&str]) -> BarItem {
        BarItem {
            id: 7,
            app_id: app.into(),
            original_app_id: format!("{app}-original"),
            name: format!("{app} name"),
            icon_name: format!("{app}-icon"),
            icon: None,
            pinned: true,
            windows: windows.iter().map(|id| win(id)).collect(),
            count: None,
            progress: None,
            urgent: false,
            exec: Some(format!("{app} %U")),
            terminal: true,
            actions: vec![crate::bar::popups::proto::MenuAction {
                name: "New window".into(),
                exec: format!("{app} --new"),
                icon: None,
            }],
            path: None,
        }
    }

    fn launch(app: &str) -> AppletCmd {
        AppletCmd::Launch(LaunchRequest {
            app_id: app.into(),
            action: None,
            gpu: None,
        })
    }

    fn click_on(item: &BarItem, button: Button) -> Option<AppletCmd> {
        let hover = hover_of(item, AnchorEdge::Bottom, 10.0);
        let menu = menu_of(item, AnchorEdge::Bottom, 10.0);
        click(item, button, hover, menu)
    }

    #[test]
    fn a_left_click_launches_raises_or_previews_by_the_number_of_windows() {
        let none = item("files", &[]);
        assert_eq!(click_on(&none, Button::Left), Some(launch("files")));

        let mut no_exec = item("ghost", &[]);
        no_exec.exec = None;
        assert_eq!(
            click_on(&no_exec, Button::Left),
            None,
            "an app with neither window nor Exec does nothing, as today"
        );

        let one = item("files", &["w1"]);
        assert_eq!(
            click_on(&one, Button::Left),
            Some(AppletCmd::Window(WindowAction::Toggle("w1".into())))
        );

        let many = item("files", &["w1", "w2", "w3"]);
        assert_eq!(
            click_on(&many, Button::Left),
            Some(AppletCmd::Preview(
                hover_of(&many, AnchorEdge::Bottom, 10.0).unwrap()
            ))
        );
        // The group's preview is the hover the bar already holds, windows in the item's order.
        let Some(AppletCmd::Preview(preview)) = click_on(&many, Button::Left) else {
            panic!("a group click previews");
        };
        assert_eq!(preview.window_ids, ["w1", "w2", "w3"]);
    }

    #[test]
    fn a_middle_click_always_opens_a_new_window() {
        for windows in [&[][..], &["w1"][..], &["w1", "w2"][..]] {
            let it = item("files", windows);
            assert_eq!(
                click_on(&it, Button::Middle),
                Some(launch("files")),
                "{} windows",
                windows.len()
            );
        }
        // Without an Exec there is nothing to start: the menu opens instead, as today.
        let mut no_exec = item("ghost", &["w1"]);
        no_exec.exec = None;
        assert_eq!(
            click_on(&no_exec, Button::Middle),
            Some(AppletCmd::Menu(menu_of(&no_exec, AnchorEdge::Bottom, 10.0)))
        );
    }

    #[test]
    fn a_right_click_asks_for_the_menu_with_the_items_own_data() {
        let it = item("files", &["w1", "w2"]);
        let expected = MenuRequest {
            anchor: AnchorEdge::Left,
            icon_center: 33.5,
            app_id: "files".into(),
            original_app_id: "files-original".into(),
            app_name: "files name".into(),
            icon_name: "files-icon".into(),
            exec: Some("files %U".into()),
            terminal: true,
            is_pinned: true,
            actions: it.actions.clone(),
            window_ids: vec!["w1".into(), "w2".into()],
        };
        assert_eq!(menu_of(&it, AnchorEdge::Left, 33.5), expected);
        assert_eq!(
            click(
                &it,
                Button::Right,
                hover_of(&it, AnchorEdge::Left, 33.5),
                menu_of(&it, AnchorEdge::Left, 33.5)
            ),
            Some(AppletCmd::Menu(expected))
        );
        // Any other button asks for nothing.
        assert_eq!(click_on(&it, Button::Back), None);
    }

    #[test]
    fn an_item_without_windows_has_no_hover() {
        assert_eq!(hover_of(&item("files", &[]), AnchorEdge::Bottom, 10.0), None);
        let with = item("files", &["w1", "w2"]);
        assert_eq!(
            hover_of(&with, AnchorEdge::Top, 12.0),
            Some(Hover {
                anchor: AnchorEdge::Top,
                icon_center: 12.0,
                app_id: "files".into(),
                icon_name: "files-icon".into(),
                window_ids: vec!["w1".into(), "w2".into()],
            })
        );
    }

    #[test]
    fn the_hello_names_the_taskbar_and_its_screen() {
        let hello = hello("DP-3");
        assert_eq!(hello.client, Client::Taskbar);
        assert_eq!(hello.output, "DP-3");
        assert_eq!(hello.version, PROTO_VERSION);
        assert_eq!(hello.pid, std::process::id());
    }

    #[test]
    fn entering_an_app_with_windows_sends_its_hover_and_everything_else_clears_it() {
        let h = hover("a");
        assert_eq!(
            on_icon_hover(true, Some(h.clone())),
            AppletCmd::Hover(Some(h.clone()))
        );
        assert_eq!(on_icon_hover(true, None), AppletCmd::Hover(None));
        assert_eq!(on_icon_hover(false, Some(h)), AppletCmd::Hover(None));
        assert_eq!(on_icon_hover(false, None), AppletCmd::Hover(None));
    }

    #[test]
    fn commands_sent_before_the_shell_is_ready_wait_and_go_in_order() {
        const BURST: usize = 1000;
        let mut link: Link<UnboundedSender<AppletCmd>> = Link::default();
        for n in 0..BURST {
            link.send(numbered(n));
        }

        let (tx, mut rx) = unbounded();
        link.ready(tx);
        // Past the Ready the commands go straight through, still in order.
        link.send(numbered(BURST));

        let mut got = Vec::new();
        while let Ok(Some(cmd)) = rx.try_next() {
            got.push(number_of(&cmd).expect("a numbered command"));
        }
        let expected: Vec<usize> = (0..=BURST).collect();
        assert_eq!(
            got, expected,
            "every command once, in the order it was sent"
        );
        assert!(rx.try_next().is_err(), "and nothing more behind them");
    }

    // ---- the shell restarts in the middle of the burst ----

    /// A directory of its own for the socket; removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "ct-shell-link-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn sock(&self) -> PathBuf {
            self.0.join("shell.sock")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A shell that speaks protocol v2 as `shell::server` does: `Welcome` to the `Hello`, then an
    /// `Ack` with what this applet already had applied; every command with a seq above the mark is
    /// applied (written down) and acknowledged, every one at or below it is a resend of something
    /// already applied and is dropped. The mark outlives the shell (`applied.json` in the real
    /// one): the test hands the same one to every shell it starts.
    struct FakeShell {
        applied: Arc<Mutex<Vec<AppletCmd>>>,
        task: JoinHandle<()>,
    }

    impl FakeShell {
        fn start(path: &Path, mark: Arc<Mutex<u64>>) -> Self {
            let _ = std::fs::remove_file(path);
            let listener = UnixListener::bind(path).unwrap();
            let applied = Arc::new(Mutex::new(Vec::new()));
            let log = applied.clone();
            let task = tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let mut decoder = Decoder::default();
                    let mut buf = vec![0u8; 4096];
                    let mut out_seq = 0u64;
                    let mut frame_of = |body: ShellEvent| {
                        out_seq += 1;
                        encode(&Frame {
                            seq: out_seq,
                            sent_us: 0,
                            body,
                        })
                        .unwrap()
                    };
                    loop {
                        match stream.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => decoder.push(&buf[..n]),
                        }
                        let mut reply = Vec::new();
                        while let Ok(Some(Ok(frame))) = decoder.next::<AppletCmd>() {
                            if matches!(frame.body, AppletCmd::Hello(_)) {
                                reply.extend(frame_of(ShellEvent::Welcome {
                                    version: PROTO_VERSION,
                                    shell_pid: 1,
                                }));
                                let upto = *mark.lock().unwrap();
                                reply.extend(frame_of(ShellEvent::Ack { upto }));
                                log.lock().unwrap().push(frame.body);
                                continue;
                            }
                            let mut upto = mark.lock().unwrap();
                            if frame.seq <= *upto {
                                continue;
                            }
                            *upto = frame.seq;
                            log.lock().unwrap().push(frame.body);
                            reply.extend(frame_of(ShellEvent::Ack { upto: frame.seq }));
                        }
                        if !reply.is_empty() && stream.write_all(&reply).await.is_err() {
                            break;
                        }
                    }
                }
            });
            Self { applied, task }
        }

        /// What this shell applied, in order (resends of already applied commands left out).
        fn cmds(&self) -> Vec<AppletCmd> {
            self.applied.lock().unwrap().clone()
        }

        /// The numbers of the numbered commands applied so far, in the order they came.
        fn numbers(&self) -> Vec<usize> {
            self.cmds().iter().filter_map(number_of).collect()
        }

        /// The shell goes away: the listener and the connection are closed.
        fn stop(&self) {
            self.task.abort();
        }
    }

    /// Waits for `condition` for up to 10 s.
    async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn link_events(seen: &Arc<Mutex<Vec<ClientEvent>>>) -> Vec<&'static str> {
        seen.lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                ClientEvent::Up => Some("up"),
                ClientEvent::Down => Some("down"),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn when_the_shell_restarts_the_bar_loses_no_command() {
        const BEFORE_READY: usize = 200; // waits in the bar's own queue until the Ready
        const WHILE_DOWN: usize = 40; // fits the client's outbox: nothing may overflow
        const AFTER_UP: usize = 60;

        let dir = TempDir::new();
        // What this applet had applied, kept across shells as `applied.json` keeps it.
        let mark = Arc::new(Mutex::new(0u64));
        let first = FakeShell::start(&dir.sock(), mark.clone());

        // The connection task, as the subscription would run it.
        let (tx, cmds) = unbounded();
        let (events, mut rx) = futures::channel::mpsc::channel(64);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let drain = tokio::spawn(async move {
            while let Some(event) = rx.next().await {
                sink.lock().unwrap().push(event);
            }
        });
        let run = tokio::spawn(client::run(dir.sock(), hello("DP-3"), cmds, events));

        // The bar speaks before it has the handle: all of it waits, in order.
        let mut link: Link<UnboundedSender<AppletCmd>> = Link::default();
        link.send(AppletCmd::Hover(Some(hover("a"))));
        for n in 0..BEFORE_READY {
            link.send(numbered(n));
        }
        link.ready(tx);

        let first_batch: Vec<usize> = (0..BEFORE_READY).collect();
        wait_until("the first shell to read the first batch", || {
            first.numbers() == first_batch
        })
        .await;
        wait_until("the first Up", || link_events(&seen) == ["up"]).await;
        let first_cmds = first.cmds();
        assert!(matches!(first_cmds.first(), Some(AppletCmd::Hello(h)) if h.output == "DP-3"));
        assert!(first_cmds.contains(&AppletCmd::Hover(Some(hover("a")))));

        // The shell goes away (what it applied stays readable); the bar keeps talking, and the
        // newest hover changes.
        first.stop();
        wait_until("Down", || link_events(&seen) == ["up", "down"]).await;
        link.send(AppletCmd::Hover(Some(hover("b"))));
        for n in BEFORE_READY..BEFORE_READY + WHILE_DOWN {
            link.send(numbered(n));
        }

        // It comes back, and the burst goes on.
        let second = FakeShell::start(&dir.sock(), mark.clone());
        wait_until("Up again", || link_events(&seen) == ["up", "down", "up"]).await;
        for n in BEFORE_READY + WHILE_DOWN..BEFORE_READY + WHILE_DOWN + AFTER_UP {
            link.send(numbered(n));
        }

        let rest: Vec<usize> = (BEFORE_READY..BEFORE_READY + WHILE_DOWN + AFTER_UP).collect();
        wait_until("the second shell to read the rest", || {
            second.numbers() == rest
        })
        .await;
        // Long enough for a stray resend of an old command to show up.
        tokio::time::sleep(Duration::from_millis(200)).await;

        assert_eq!(
            first.numbers(),
            first_batch,
            "the first shell applied the first batch once, in order, and nothing after it"
        );
        assert_eq!(
            second.numbers(),
            rest,
            "each command arrived once, in order, and none was applied again"
        );
        let second_cmds = second.cmds();
        assert!(
            matches!(second_cmds.first(), Some(AppletCmd::Hello(h)) if h.output == "DP-3"),
            "the Hello went again on the second connection"
        );
        assert_eq!(
            second_cmds.get(1),
            Some(&AppletCmd::Hover(Some(hover("b")))),
            "and the newest hover right behind it"
        );
        assert_eq!(link_events(&seen), ["up", "down", "up"]);

        second.stop();
        run.abort();
        drain.abort();
    }
}
