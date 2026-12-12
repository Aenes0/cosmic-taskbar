// SPDX-License-Identifier: GPL-3.0-only

//! The minimal client (`cosmic-taskbar ctl <verb>`): for shortcuts and for
//! debugging. std only: no tokio, no iced, no logging set-up, so it starts
//! and ends in a few milliseconds.

use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::central::panels::place::{Request, Which};
use crate::shell::latency::Interaction;
use crate::shell::proto::{
    AppletCmd, Client, Decoder, Frame, Hello, PROTO_VERSION, PanelAction, PanelWhich, ShellEvent,
    Simulated, StartAction, SwitcherAction, encode,
};

/// How long to wait for the shell to take the connection.
pub const CONNECT_TIMEOUT: Duration = Duration::from_millis(1000);
/// How long to wait for the shell's answer.
pub const REPLY_TIMEOUT: Duration = Duration::from_millis(1000);
/// How long a command that wants no answer waits for the shell's first word before leaving.
const SETTLE_TIMEOUT: Duration = Duration::from_millis(200);

/// The line printed when the shell cannot be reached.
const SHELL_DOWN: &str =
    "cosmic-taskbar: shell fora do ar (systemctl --user status cosmic-taskbar-shell.socket)";
/// The line printed for a missing or unknown verb.
const USAGE: &str = "usage: cosmic-taskbar ctl ping|latencias [zerar]|metas|simular <previa|menu|iniciar|clique> [saída]|menu|ferramentas|fechar-menu|painel <central|monitor> <alternar|abrir <página>|fechar>|switcher <mostrar|voltar|visao|fechar> [saída]";
/// What the old programs that now are the shell's print (and exit 0 on) when they are called as before.
pub const NOW_IN_THE_SHELL: &str = "cosmic-taskbar: now part of the shell (cosmic-taskbar shell)";

/// The old command lines as commands: `--menu` is Start(Toggle) and `--tools` Start(Tools), by any
/// of the program's names (`cosmic-taskbar`, `cosmic-ext-applet-start`): the first argument says
/// it all, which is why the name is not looked at. Shortcuts (Super, Win+X) still run these.
pub fn legacy(_program: &str, args: &[String]) -> Option<AppletCmd> {
    match args.first().map(String::as_str) {
        Some("--menu") => Some(AppletCmd::Start(StartAction::Toggle)),
        Some("--tools") => Some(AppletCmd::Start(StartAction::Tools)),
        _ => None,
    }
}

/// What `ctl <verb>` asks of the shell, for the verbs that only send a command.
fn verb(name: &str) -> Option<AppletCmd> {
    match name {
        "menu" => Some(AppletCmd::Start(StartAction::Toggle)),
        "ferramentas" => Some(AppletCmd::Start(StartAction::Tools)),
        "fechar-menu" => Some(AppletCmd::Start(StartAction::Close)),
        _ => None,
    }
}

/// The shell's name for a panel.
fn panel_which(which: Which) -> PanelWhich {
    match which {
        Which::Central => PanelWhich::Central,
        Which::Monitor => PanelWhich::Monitor,
    }
}

/// `painel <central|monitor> <alternar|abrir <página>|fechar>` (the words after `painel`) as the
/// command it sends. Nothing else is accepted: no panel named, no action, an `abrir` without its
/// page, or words left over.
fn panel_verb(args: &[String]) -> Option<AppletCmd> {
    let which = panel_which(Which::parse(args.first()?)?);
    let action = match args.get(1)?.as_str() {
        "alternar" if args.len() == 2 => PanelAction::Toggle,
        "fechar" if args.len() == 2 => PanelAction::Close,
        "abrir" if args.len() == 3 && !args[2].is_empty() => PanelAction::Open(args[2].clone()),
        _ => return None,
    };
    Some(AppletCmd::Panel { which, action })
}

/// What the old `central --panels <qual> <saída> [página]` asks of the shell (`args` are the words
/// after `--panels`): the screen it names, and the command that opens the panel there, on its page
/// or toggled. `None` when no panel is named.
pub fn panels_request<S: AsRef<str>>(args: &[S]) -> Option<(String, AppletCmd)> {
    let Request { which, output, page } = Request::from_args(args)?;
    let which = panel_which(which);
    let action = match page {
        Some(page) => PanelAction::Open(page),
        None => PanelAction::Toggle,
    };
    Some((output, AppletCmd::Panel { which, action }))
}

/// `switcher <mostrar|voltar|visao|fechar> [saída]` (the words after `switcher`) as the command it
/// sends: `mostrar` opens the switcher forward and `voltar` backward, `visao` opens the window
/// overview and `fechar` closes whichever is open. The screen is the one named, or `active` (the
/// compositor's shortcut says which it is). Nothing else is accepted: no action, an unknown one,
/// words left over, or a screen given to `fechar`, which has none to use.
fn switcher_verb(args: &[String], active: &str) -> Option<AppletCmd> {
    let output = || args.get(1).map_or_else(|| active.to_owned(), Clone::clone);
    let action = match args.first()?.as_str() {
        "mostrar" if args.len() <= 2 => SwitcherAction::Show { reverse: false, output: output() },
        "voltar" if args.len() <= 2 => SwitcherAction::Show { reverse: true, output: output() },
        "visao" if args.len() <= 2 => SwitcherAction::Overview { output: output() },
        "fechar" if args.len() == 1 => SwitcherAction::Hide,
        _ => return None,
    };
    Some(AppletCmd::Switcher(action))
}

/// `simular <previa|menu|iniciar|clique> [saída]` (the words after `simular`) as the screen it
/// names (empty: the one the Hello says) and the command that asks the shell to simulate that
/// interaction. `iniciar` takes no screen of its own (the menu is the shell's), but accepts and
/// ignores one. Nothing else is accepted: no interaction, an unknown one, or words left over.
fn simulate_verb(args: &[String]) -> Option<(String, AppletCmd)> {
    if args.len() > 2 {
        return None;
    }
    let output = args.get(1).cloned().unwrap_or_default();
    let what = match args.first()?.as_str() {
        "previa" => Simulated::Preview {
            output: output.clone(),
        },
        "menu" => Simulated::Menu {
            output: output.clone(),
        },
        "iniciar" => Simulated::Start,
        "clique" => Simulated::Click {
            output: output.clone(),
        },
        _ => return None,
    };
    Some((output, AppletCmd::Simulate(what)))
}

/// What the old `cosmic-taskbar switcher --show|--reverse|--overview|--hide [--output <saída>]`
/// asks of the shell (`args` are the words after `switcher`): the screen the Hello says, and the
/// command. `None` when no action flag is given (that used to start the switcher's own process).
pub fn switcher_request(args: &[String]) -> Option<(String, AppletCmd)> {
    let action = crate::switcher::service::as_action(&crate::switcher::service::parse_cli_action(args)?);
    let output = match &action {
        SwitcherAction::Show { output, .. } | SwitcherAction::Overview { output } => output.clone(),
        _ => String::new(),
    };
    Some((output, AppletCmd::Switcher(action)))
}

/// `cosmic-taskbar switcher …`, forwarded to the shell, which is the switcher now: the request goes
/// out without waiting for an answer. With no action flag there is nothing to send: the part moved
/// into the shell, which is said, and that is not a failure.
pub fn switcher(args: &[String]) -> ExitCode {
    match switcher_request(args) {
        Some((output, cmd)) => fire_on(&output, cmd),
        None => {
            eprintln!("{NOW_IN_THE_SHELL}");
            ExitCode::SUCCESS
        }
    }
}

/// `central --panels …`, forwarded to the shell, which serves the panels now: the request goes
/// out as it came (on the screen it names) without waiting for an answer. Without a valid request
/// there is nothing to send, and that is not a failure.
pub fn panels<S: AsRef<str>>(args: &[S]) -> ExitCode {
    match panels_request(args) {
        Some((output, cmd)) => fire_on(&output, cmd),
        None => ExitCode::SUCCESS,
    }
}

/// `CLOCK_MONOTONIC` now, in microseconds (the clock of `Frame::sent_us`).
pub(crate) fn monotonic_us() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, writable timespec for the whole call.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    if rc != 0 {
        return 0;
    }
    (ts.tv_sec as u64) * 1_000_000 + (ts.tv_nsec as u64) / 1_000
}

/// This process's whole environment, the pairs that are valid UTF-8 (`std::env::vars` would panic on
/// the others, and the wire format has no room for them).
fn own_env() -> Vec<(String, String)> {
    std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect()
}

/// A timed-out read comes back as `WouldBlock` on Linux; callers get `TimedOut`.
fn timed_out(err: io::Error) -> io::Error {
    if err.kind() == io::ErrorKind::WouldBlock {
        io::Error::new(io::ErrorKind::TimedOut, "the shell did not answer in time")
    } else {
        err
    }
}

/// Connects within `CONNECT_TIMEOUT`. `UnixStream::connect` has no timeout of its own and blocks while
/// the listener's backlog is full, so it runs on a thread that is left behind when the time is up.
fn connect(path: &Path) -> io::Result<UnixStream> {
    let (tx, rx) = mpsc::channel();
    let path = path.to_path_buf();
    std::thread::Builder::new()
        .name("ctl-connect".into())
        .spawn(move || {
            let _ = tx.send(UnixStream::connect(path));
        })?;
    match rx.recv_timeout(CONNECT_TIMEOUT) {
        Ok(result) => result,
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the shell did not take the connection in time",
        )),
    }
}

/// After a command that wants no answer: closes the writing side (the shell reads to the EOF and
/// takes every frame) and waits for the shell's first word (the Welcome) or its EOF, at most
/// [`SETTLE_TIMEOUT`]. Leaving at once would hand the shell a connection already shut, whose
/// answer fails. Nothing here changes what the command returns: every failure is ignored.
fn settle(stream: &mut UnixStream) {
    let _ = stream.shutdown(Shutdown::Write);
    if stream.set_read_timeout(Some(SETTLE_TIMEOUT)).is_err() {
        return;
    }
    let mut buf = [0u8; 256];
    let _ = stream.read(&mut buf);
}

/// Sends Hello (client Ctl, output from COSMIC_ACTIVE_OUTPUT or "") then `cmd`; with `want_reply`
/// waits for the first event that is not Welcome.
pub fn send_once(path: &Path, cmd: AppletCmd, want_reply: bool) -> io::Result<Option<ShellEvent>> {
    send_on(path, &active_output(), cmd, want_reply)
}

/// The screen the compositor's shortcut says is the active one, or "".
fn active_output() -> String {
    std::env::var("COSMIC_ACTIVE_OUTPUT").unwrap_or_default()
}

/// `send_once` for the screen `output` (the Hello's), which is where the shell applies a command
/// that depends on one; empty, the active screen's.
pub fn send_on(
    path: &Path,
    output: &str,
    cmd: AppletCmd,
    want_reply: bool,
) -> io::Result<Option<ShellEvent>> {
    let output = if output.is_empty() { active_output() } else { output.to_owned() };
    let mut stream = connect(path)?;
    stream.set_write_timeout(Some(REPLY_TIMEOUT))?;

    let hello = Hello {
        version: PROTO_VERSION,
        client: Client::Ctl,
        output,
        pid: std::process::id(),
        env: own_env(),
    };
    let mut out = Vec::new();
    for (seq, body) in [(1, AppletCmd::Hello(hello)), (2, cmd)] {
        let frame = Frame {
            seq,
            sent_us: monotonic_us(),
            body,
        };
        out.extend(encode(&frame).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?);
    }
    stream.write_all(&out).map_err(timed_out)?;
    if !want_reply {
        settle(&mut stream);
        return Ok(None);
    }

    let deadline = Instant::now() + REPLY_TIMEOUT;
    let mut decoder = Decoder::default();
    let mut buf = [0u8; 4096];
    loop {
        // A frame this build does not know is skipped, as everywhere else.
        while let Some(parsed) = decoder
            .next::<ShellEvent>()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
        {
            match parsed {
                Ok(Frame {
                    body: ShellEvent::Welcome { .. },
                    ..
                })
                | Err(_) => {}
                Ok(frame) => return Ok(Some(frame.body)),
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(timed_out(io::ErrorKind::WouldBlock.into()));
        }
        stream.set_read_timeout(Some(left))?;
        let n = stream.read(&mut buf).map_err(timed_out)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the shell closed the connection before answering",
            ));
        }
        decoder.push(&buf[..n]);
    }
}

/// What `main` runs for the minimal client: the old command lines (`--menu`, `--tools`, which are
/// `args[1]`) first, then the verbs that start at `args[from]`.
pub fn main(program: &str, args: &[String], from: usize) -> ExitCode {
    match legacy(program, args.get(1..).unwrap_or_default()) {
        Some(cmd) => fire(cmd),
        None => run(args.get(from..).unwrap_or_default()),
    }
}

/// `cosmic-taskbar ctl <verb> …`: "ping" prints `pong <µs>`; "latencias" prints the shell's latency
/// report (one `<name> n=<n> p95_ms=<x>` line per interaction, then `perdidos=<n>`); "latencias zerar"
/// makes the shell forget its samples and pending stamps and prints the emptied report; "metas" prints
/// it too and exits 1 when a p95 is over the spec's limit, one was never measured or a command was
/// lost; "simular <previa|menu|iniciar|clique> [saída]" asks the shell to perform that interaction
/// itself, to be measured, and does not wait; "menu", "ferramentas" and "fechar-menu" send the Start menu's command, "painel <central|monitor> <alternar|abrir <página>|fechar>" the
/// panels' and "switcher <mostrar|voltar|visao|fechar> [saída]" the window switcher's, and none waits. Unknown verb → usage, code 2. Shell out of reach →
/// "cosmic-taskbar: shell fora do ar (systemctl --user status cosmic-taskbar-shell.socket)", code 1.
pub fn run(args: &[String]) -> ExitCode {
    let first = args.first().map(String::as_str);
    if first == Some("ping") {
        return ping();
    }
    if first == Some("latencias") {
        return match &args[1..] {
            [] => latencies(),
            [word] if word == "zerar" => reset_latencies(),
            _ => {
                eprintln!("{USAGE}");
                ExitCode::from(2)
            }
        };
    }
    if first == Some("metas") {
        return goals();
    }
    if first == Some("simular") {
        return match simulate_verb(&args[1..]) {
            Some((output, cmd)) => fire_on(&output, cmd),
            None => {
                eprintln!("{USAGE}");
                ExitCode::from(2)
            }
        };
    }
    if first == Some("switcher") {
        return match switcher_verb(&args[1..], &active_output()) {
            Some(cmd) => fire(cmd),
            None => {
                eprintln!("{USAGE}");
                ExitCode::from(2)
            }
        };
    }
    if first == Some("painel") {
        return match panel_verb(&args[1..]) {
            Some(cmd) => fire(cmd),
            None => {
                eprintln!("{USAGE}");
                ExitCode::from(2)
            }
        };
    }
    match first.and_then(verb) {
        Some(cmd) => fire(cmd),
        None => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

/// Sends `cmd` and does not wait for an answer: a shortcut must be quick, and the shell acts on
/// what it was sent. The shell out of reach is said on one line, code 1.
fn fire(cmd: AppletCmd) -> ExitCode {
    fire_on("", cmd)
}

/// `fire` for the screen `output` (empty: the active one).
fn fire_on(output: &str, cmd: AppletCmd) -> ExitCode {
    match send_on(&crate::shell::activation::socket_path(), output, cmd, false) {
        Ok(_) => ExitCode::SUCCESS,
        Err(_) => {
            eprintln!("{SHELL_DOWN}");
            ExitCode::FAILURE
        }
    }
}

/// Round trip to the shell, measured here, printed in microseconds.
fn ping() -> ExitCode {
    let start = Instant::now();
    match send_once(
        &crate::shell::activation::socket_path(),
        AppletCmd::Ping,
        true,
    ) {
        Ok(Some(ShellEvent::Pong)) => {
            println!("pong {}", start.elapsed().as_micros());
            ExitCode::SUCCESS
        }
        Ok(Some(ShellEvent::Incompatible { shell_version })) => {
            eprintln!(
                "cosmic-taskbar: the shell speaks protocol {shell_version}, this program {PROTO_VERSION}"
            );
            ExitCode::FAILURE
        }
        Ok(other) => {
            eprintln!("cosmic-taskbar: unexpected answer from the shell: {other:?}");
            ExitCode::FAILURE
        }
        Err(_) => {
            eprintln!("{SHELL_DOWN}");
            ExitCode::FAILURE
        }
    }
}

/// Asks the shell for its latency report and returns its text.
fn latencies_on(path: &Path) -> io::Result<String> {
    report_on(path, AppletCmd::Latencies)
}

/// Asks the shell to forget its latency samples and returns the emptied report's text.
fn reset_latencies_on(path: &Path) -> io::Result<String> {
    report_on(path, AppletCmd::ResetLatencies)
}

/// Sends `cmd`, which the shell answers with a report, and returns the report's text.
fn report_on(path: &Path, cmd: AppletCmd) -> io::Result<String> {
    match send_once(path, cmd, true)? {
        Some(ShellEvent::Report(text)) => Ok(text),
        Some(ShellEvent::Incompatible { shell_version }) => Err(io::Error::other(format!(
            "the shell speaks protocol {shell_version}, this program {PROTO_VERSION}"
        ))),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected answer from the shell: {other:?}"),
        )),
    }
}

/// The shell's latency report, or the exit code to leave with after saying why there is none.
fn fetch_report() -> Result<String, ExitCode> {
    match latencies_on(&crate::shell::activation::socket_path()) {
        Ok(text) => Ok(text),
        Err(err)
            if err.kind() == io::ErrorKind::InvalidData || err.kind() == io::ErrorKind::Other =>
        {
            eprintln!("cosmic-taskbar: {err}");
            Err(ExitCode::FAILURE)
        }
        Err(_) => {
            eprintln!("{SHELL_DOWN}");
            Err(ExitCode::FAILURE)
        }
    }
}

/// `ctl latencias`: the report on stdout.
fn latencies() -> ExitCode {
    match fetch_report() {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(code) => code,
    }
}

/// `ctl latencias zerar`: the shell forgets its samples; the emptied report on stdout. A shell that
/// does not answer in time may predate this verb (it skips the command it does not know).
fn reset_latencies() -> ExitCode {
    match reset_latencies_on(&crate::shell::activation::socket_path()) {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(err) if err.kind() == io::ErrorKind::TimedOut => {
            eprintln!(
                "cosmic-taskbar: o shell não respondeu a tempo; ele pode ser anterior a este verbo (reinicie-o)"
            );
            ExitCode::FAILURE
        }
        Err(err)
            if err.kind() == io::ErrorKind::InvalidData || err.kind() == io::ErrorKind::Other =>
        {
            eprintln!("cosmic-taskbar: {err}");
            ExitCode::FAILURE
        }
        Err(_) => {
            eprintln!("{SHELL_DOWN}");
            ExitCode::FAILURE
        }
    }
}

/// What a report says: the p95 of the previews, menus, Start openings and clicks (`None`: no
/// samples), and the commands lost.
type Report = (
    Option<Duration>,
    Option<Duration>,
    Option<Duration>,
    Option<Duration>,
    u64,
);

/// Reads a latency report back (`<name> n=<n> p95_ms=<x|->` per interaction, then
/// `perdidos=<n>`, the format of `latency::Recorder::report`). `None` when a line is not of that
/// form or an interaction (or the lost count) is missing.
fn read_report(text: &str) -> Option<Report> {
    const ORDER: [Interaction; 4] = [
        Interaction::Preview,
        Interaction::Menu,
        Interaction::Start,
        Interaction::Click,
    ];
    let mut p95: [Option<Option<Duration>>; 4] = [None; 4];
    let mut lost = None;
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if let Some(count) = line.strip_prefix("perdidos=") {
            lost = Some(count.parse().ok()?);
            continue;
        }
        let mut words = line.split_whitespace();
        let name = words.next()?;
        let slot = ORDER.iter().position(|what| what.name() == name)?;
        let value = words.find_map(|word| word.strip_prefix("p95_ms="))?;
        p95[slot] = Some(match value {
            "-" => None,
            ms => Some(Duration::from_millis(ms.parse().ok()?)),
        });
    }
    Some((p95[0]?, p95[1]?, p95[2]?, p95[3]?, lost?))
}

/// `ctl metas`: the report on stdout, and the exit code says whether the spec's limits are met.
fn goals() -> ExitCode {
    let text = match fetch_report() {
        Ok(text) => text,
        Err(code) => return code,
    };
    println!("{text}");
    let Some((preview, menu, start, click, lost)) = read_report(&text) else {
        eprintln!("cosmic-taskbar: relatório de latências ilegível");
        return ExitCode::FAILURE;
    };
    let missed = crate::shell::app::misses(preview, menu, start, click, lost);
    if missed.is_empty() {
        return ExitCode::SUCCESS;
    }
    eprintln!("metas não atingidas: {}", missed.join(", "));
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::proto::{Client, Decoder, Frame, Hello, PROTO_VERSION, encode};
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Instant;

    /// A directory of its own under the system's temporary one, removed when dropped.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or_default();
            let dir = std::env::temp_dir().join(format!(
                "ctl-test-{}-{}-{nanos}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn socket(&self) -> PathBuf {
            self.0.join("shell.sock")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn frame<T>(seq: u64, body: T) -> Frame<T> {
        Frame {
            seq,
            sent_us: 0,
            body,
        }
    }

    /// Reads from `stream` until the Hello and the command are both decoded (the Hello carries the
    /// whole environment, so it can span several reads).
    fn read_two_frames(stream: &mut UnixStream) -> Vec<AppletCmd> {
        let mut decoder = Decoder::default();
        let mut got = Vec::new();
        let mut buf = [0u8; 4096];
        while got.len() < 2 {
            let n = stream.read(&mut buf).unwrap();
            assert!(n > 0, "the client hung up before sending both frames");
            decoder.push(&buf[..n]);
            while let Some(parsed) = decoder.next::<AppletCmd>().unwrap() {
                got.push(parsed.unwrap().body);
            }
        }
        got
    }

    #[test]
    fn a_ping_gets_its_pong() {
        let dir = TempDir::new();
        let listener = UnixListener::bind(dir.socket()).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            // Reads the Hello and the Ping before answering, as the shell does.
            let got = read_two_frames(&mut stream);
            let welcome = ShellEvent::Welcome {
                version: PROTO_VERSION,
                shell_pid: 1,
            };
            stream
                .write_all(&encode(&frame(1, welcome)).unwrap())
                .unwrap();
            stream
                .write_all(&encode(&frame(2, ShellEvent::Pong)).unwrap())
                .unwrap();
            got
        });

        let reply = send_once(&dir.socket(), AppletCmd::Ping, true).unwrap();
        assert_eq!(reply, Some(ShellEvent::Pong));

        let got = server.join().unwrap();
        match &got[0] {
            AppletCmd::Hello(Hello {
                version,
                client,
                pid,
                ..
            }) => {
                assert_eq!(*version, PROTO_VERSION);
                assert_eq!(*client, Client::Ctl);
                assert_eq!(*pid, std::process::id());
            }
            other => panic!("the first frame must be the Hello, got {other:?}"),
        }
        assert_eq!(got[1], AppletCmd::Ping);
    }

    #[test]
    fn latencias_gets_the_report() {
        let dir = TempDir::new();
        let listener = UnixListener::bind(dir.socket()).unwrap();
        let text = "previa n=2 p95_ms=130\nperdidos=0".to_owned();
        let sent = text.clone();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let got = read_two_frames(&mut stream);
            let welcome = ShellEvent::Welcome {
                version: PROTO_VERSION,
                shell_pid: 1,
            };
            stream
                .write_all(&encode(&frame(1, welcome)).unwrap())
                .unwrap();
            stream
                .write_all(&encode(&frame(2, ShellEvent::Report(sent))).unwrap())
                .unwrap();
            got
        });

        assert_eq!(latencies_on(&dir.socket()).unwrap(), text);
        let got = server.join().unwrap();
        assert_eq!(got[1], AppletCmd::Latencies);

        // An answer that is not a report is an error, not an empty text.
        let dir = TempDir::new();
        let listener = UnixListener::bind(dir.socket()).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_two_frames(&mut stream);
            stream
                .write_all(&encode(&frame(2, ShellEvent::Pong)).unwrap())
                .unwrap();
        });
        assert!(latencies_on(&dir.socket()).is_err());
        server.join().unwrap();
    }

    #[test]
    fn latencias_zerar_sends_the_reset_and_prints_the_report() {
        let dir = TempDir::new();
        let listener = UnixListener::bind(dir.socket()).unwrap();
        let text = "previa n=0 p95_ms=-\nperdidos=3".to_owned();
        let sent = text.clone();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let got = read_two_frames(&mut stream);
            let welcome = ShellEvent::Welcome {
                version: PROTO_VERSION,
                shell_pid: 1,
            };
            stream
                .write_all(&encode(&frame(1, welcome)).unwrap())
                .unwrap();
            stream
                .write_all(&encode(&frame(2, ShellEvent::Report(sent))).unwrap())
                .unwrap();
            got
        });

        assert_eq!(reset_latencies_on(&dir.socket()).unwrap(), text);
        let got = server.join().unwrap();
        assert_eq!(got[1], AppletCmd::ResetLatencies);

        // An answer that is not a report is an error, not an empty text.
        let dir = TempDir::new();
        let listener = UnixListener::bind(dir.socket()).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_two_frames(&mut stream);
            stream
                .write_all(&encode(&frame(2, ShellEvent::Pong)).unwrap())
                .unwrap();
        });
        assert!(reset_latencies_on(&dir.socket()).is_err());
        server.join().unwrap();
    }

    #[test]
    fn latencias_with_something_other_than_zerar_is_refused_without_connecting() {
        assert_eq!(run(&words(&["latencias", "girar"])), ExitCode::from(2));
        assert_eq!(run(&words(&["latencias", "zerar", "extra"])), ExitCode::from(2));
    }

    #[test]
    fn no_shell_is_an_error_within_the_timeout_not_a_hang() {
        let slack = Duration::from_millis(200);

        // No socket at all.
        let dir = TempDir::new();
        let start = Instant::now();
        let result = send_once(&dir.socket(), AppletCmd::Ping, true);
        assert!(
            result.is_err(),
            "no socket must be an error, got {result:?}"
        );
        assert!(
            start.elapsed() < CONNECT_TIMEOUT + slack,
            "took {:?}",
            start.elapsed()
        );

        // A listener that takes the connection and never answers.
        let listener = UnixListener::bind(dir.socket()).unwrap();
        let (hold_tx, hold_rx) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let _ = hold_rx.recv();
            drop(stream);
        });
        let start = Instant::now();
        let err = send_once(&dir.socket(), AppletCmd::Ping, true).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err:?}");
        assert!(
            start.elapsed() < REPLY_TIMEOUT + slack,
            "took {:?}",
            start.elapsed()
        );
        hold_tx.send(()).unwrap();
        server.join().unwrap();

        // A shell that hangs up before answering is an error too, not a loop.
        let dir = TempDir::new();
        let listener = UnixListener::bind(dir.socket()).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            // Closes only after reading everything the client sent: closing with unread data would
            // reset the connection instead of ending it.
            read_two_frames(&mut stream);
        });
        let err = send_once(&dir.socket(), AppletCmd::Ping, true).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof, "{err:?}");
        server.join().unwrap();
    }

    #[test]
    fn the_old_command_lines_still_mean_the_same() {
        assert_eq!(
            legacy("/x/cosmic-taskbar", &["--menu".into()]),
            Some(AppletCmd::Start(StartAction::Toggle))
        );
        assert_eq!(
            legacy("/x/cosmic-ext-applet-start", &["--tools".into()]),
            Some(AppletCmd::Start(StartAction::Tools))
        );
        assert_eq!(legacy("/x/cosmic-taskbar", &["taskbar".into()]), None);
    }

    #[test]
    fn the_verbs_that_send_a_command_name_the_menus_commands() {
        assert_eq!(verb("menu"), Some(AppletCmd::Start(StartAction::Toggle)));
        assert_eq!(verb("ferramentas"), Some(AppletCmd::Start(StartAction::Tools)));
        assert_eq!(verb("fechar-menu"), Some(AppletCmd::Start(StartAction::Close)));
        assert_eq!(verb("ping"), None);
        assert_eq!(verb("frobnicate"), None);
    }

    #[test]
    fn the_report_is_read_back() {
        use crate::shell::latency::Recorder;
        let ms = |n| Some(Duration::from_millis(n));
        let mut rec = Recorder::default();
        rec.record(Interaction::Preview, Duration::from_millis(130));
        rec.record(Interaction::Click, Duration::from_millis(42));
        assert_eq!(
            read_report(&rec.report(3)),
            Some((ms(130), None, None, ms(42), 3))
        );
        assert_eq!(
            read_report(&Recorder::default().report(0)),
            Some((None, None, None, None, 0))
        );

        // Unreadable: nothing, text that is not a report, an interaction missing, no lost count,
        // a p95 that is not a number.
        assert_eq!(read_report(""), None);
        assert_eq!(read_report("nonsense"), None);
        assert_eq!(read_report("previa n=1 p95_ms=1\nperdidos=0"), None);
        let full = Recorder::default().report(0);
        assert_eq!(read_report(full.trim_end_matches("perdidos=0")), None);
        assert_eq!(
            read_report(&full.replace("menu n=0 p95_ms=-", "menu n=0 p95_ms=x")),
            None
        );

        // The simulation verb names the interaction, and the screen that goes with it.
        let sim = |args: &[&str]| simulate_verb(&words(args));
        let simulated =
            |output: &str, what: Simulated| Some((output.to_owned(), AppletCmd::Simulate(what)));
        let preview = Simulated::Preview {
            output: "DP-3".to_owned(),
        };
        assert_eq!(sim(&["previa", "DP-3"]), simulated("DP-3", preview));
        let menu = Simulated::Menu {
            output: String::new(),
        };
        assert_eq!(sim(&["menu"]), simulated("", menu));
        let click = Simulated::Click {
            output: "DP-1".to_owned(),
        };
        assert_eq!(sim(&["clique", "DP-1"]), simulated("DP-1", click));
        assert_eq!(sim(&["iniciar"]), simulated("", Simulated::Start));
        assert_eq!(sim(&[]), None);
        assert_eq!(sim(&["girar"]), None);
        assert_eq!(sim(&["previa", "DP-3", "extra"]), None);
    }

    #[test]
    fn a_command_fired_arrives_after_the_hello_without_waiting_for_an_answer() {
        let dir = TempDir::new();
        let listener = UnixListener::bind(dir.socket()).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_two_frames(&mut stream)
        });
        let start = Instant::now();
        let reply = send_once(
            &dir.socket(),
            AppletCmd::Start(StartAction::Toggle),
            false,
        )
        .unwrap();
        assert_eq!(reply, None);
        assert!(start.elapsed() < REPLY_TIMEOUT, "it waited: {:?}", start.elapsed());
        let got = server.join().unwrap();
        assert!(matches!(got[0], AppletCmd::Hello(_)));
        assert_eq!(got[1], AppletCmd::Start(StartAction::Toggle));
    }

    // A fired command does not leave at once: it half-closes (so the shell reads to the EOF) and
    // waits briefly for the shell's first word, which is the sign the connection was taken.
    #[test]
    fn a_fired_command_waits_for_the_shells_welcome_before_leaving() {
        let dir = TempDir::new();
        let listener = UnixListener::bind(dir.socket()).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let got = read_two_frames(&mut stream);
            std::thread::sleep(Duration::from_millis(100));
            let welcome = ShellEvent::Welcome {
                version: PROTO_VERSION,
                shell_pid: 1,
            };
            let _ = stream.write_all(&encode(&frame(1, welcome)).unwrap());
            got
        });
        let start = Instant::now();
        send_once(&dir.socket(), AppletCmd::Start(StartAction::Toggle), false).unwrap();
        let waited = start.elapsed();
        assert!(
            waited >= Duration::from_millis(90),
            "it left before the Welcome: {waited:?}"
        );
        assert!(
            waited < Duration::from_millis(600),
            "it waited too long: {waited:?}"
        );
        server.join().unwrap();
    }

    // A shell that takes the command and says nothing is waited for only a moment, and it sees the
    // sender's EOF (the half-close) meanwhile.
    #[test]
    fn a_fired_command_stops_waiting_for_a_silent_shell_and_has_closed_its_writing_side() {
        let dir = TempDir::new();
        let listener = UnixListener::bind(dir.socket()).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let got = read_two_frames(&mut stream);
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut buf = [0u8; 64];
            // Never answers: only listens for the EOF.
            let eof_after = stream.read(&mut buf).map(|n| n == 0).unwrap_or(false);
            let eof_at = Instant::now();
            // Silent still: the socket stays open well past the sender's wait.
            std::thread::sleep(Duration::from_millis(700));
            (got, eof_after, eof_at)
        });
        let start = Instant::now();
        send_once(&dir.socket(), AppletCmd::Start(StartAction::Toggle), false).unwrap();
        let waited = start.elapsed();
        let left_at = Instant::now();
        assert!(
            waited >= Duration::from_millis(150),
            "it did not wait for the shell: {waited:?}"
        );
        assert!(
            waited < Duration::from_millis(600),
            "it waited too long: {waited:?}"
        );
        let (got, eof, eof_at) = server.join().unwrap();
        assert_eq!(got[1], AppletCmd::Start(StartAction::Toggle));
        assert!(eof, "the shell must read an EOF after the command");
        assert!(
            eof_at < left_at,
            "the EOF must come while the sender still waits, not when it leaves"
        );
    }

    fn words(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    #[test]
    fn the_panel_verb_says_which_panel_and_what_to_do() {
        assert_eq!(
            panel_verb(&words(&["central", "alternar"])),
            Some(AppletCmd::Panel { which: PanelWhich::Central, action: PanelAction::Toggle })
        );
        assert_eq!(
            panel_verb(&words(&["monitor", "fechar"])),
            Some(AppletCmd::Panel { which: PanelWhich::Monitor, action: PanelAction::Close })
        );
        assert_eq!(
            panel_verb(&words(&["central", "abrir", "audio"])),
            Some(AppletCmd::Panel {
                which: PanelWhich::Central,
                action: PanelAction::Open("audio".into())
            })
        );
        // Anything short of a whole request is refused, and so is what is left over.
        for wrong in [
            &[][..],
            &["central"],
            &["painel"],
            &["tela", "alternar"],
            &["central", "abrir"],
            &["central", "abrir", ""],
            &["central", "abrir", "audio", "extra"],
            &["central", "alternar", "extra"],
            &["monitor", "fechar", "extra"],
            &["monitor", "girar"],
        ] {
            assert_eq!(panel_verb(&words(wrong)), None, "{wrong:?}");
        }
    }

    #[test]
    fn the_old_panels_command_line_becomes_a_panel_command_on_its_screen() {
        assert_eq!(
            panels_request(&["central", "DP-3"]),
            Some(("DP-3".to_owned(), AppletCmd::Panel {
                which: PanelWhich::Central,
                action: PanelAction::Toggle
            }))
        );
        assert_eq!(
            panels_request(&["monitor", "HDMI-A-1", "gpu"]),
            Some(("HDMI-A-1".to_owned(), AppletCmd::Panel {
                which: PanelWhich::Monitor,
                action: PanelAction::Open("gpu".into())
            }))
        );
        // No screen named: the active one, which the Hello says.
        assert_eq!(
            panels_request(&["central"]),
            Some((String::new(), AppletCmd::Panel {
                which: PanelWhich::Central,
                action: PanelAction::Toggle
            }))
        );
        // No valid request: nothing to send (and `panels` then succeeds without connecting).
        assert_eq!(panels_request::<&str>(&[]), None);
        assert_eq!(panels_request(&["--verbose"]), None);
        assert_eq!(panels_request(&["nothing", "DP-3"]), None);
        assert_eq!(panels::<&str>(&[]), ExitCode::SUCCESS);
    }

    #[test]
    fn a_command_is_sent_from_the_screen_it_is_asked_for() {
        let dir = TempDir::new();
        let listener = UnixListener::bind(dir.socket()).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_two_frames(&mut stream)
        });
        let cmd = AppletCmd::Panel { which: PanelWhich::Central, action: PanelAction::Toggle };
        send_on(&dir.socket(), "DP-3", cmd.clone(), false).unwrap();
        let got = server.join().unwrap();
        match &got[0] {
            AppletCmd::Hello(hello) => assert_eq!(hello.output, "DP-3"),
            other => panic!("the first frame must be the Hello, got {other:?}"),
        }
        assert_eq!(got[1], cmd);
    }

    #[test]
    fn the_switcher_verb_names_the_switchers_action_and_its_screen() {
        assert_eq!(
            switcher_verb(&words(&["mostrar", "DP-1"]), "HDMI-A-1"),
            Some(AppletCmd::Switcher(SwitcherAction::Show { reverse: false, output: "DP-1".into() }))
        );
        assert_eq!(
            switcher_verb(&words(&["voltar", "DP-1"]), "HDMI-A-1"),
            Some(AppletCmd::Switcher(SwitcherAction::Show { reverse: true, output: "DP-1".into() }))
        );
        assert_eq!(
            switcher_verb(&words(&["visao", "DP-2"]), "HDMI-A-1"),
            Some(AppletCmd::Switcher(SwitcherAction::Overview { output: "DP-2".into() }))
        );
        assert_eq!(
            switcher_verb(&words(&["fechar"]), "HDMI-A-1"),
            Some(AppletCmd::Switcher(SwitcherAction::Hide))
        );
        // No screen named: the active one, as the shortcut's environment says it.
        assert_eq!(
            switcher_verb(&words(&["mostrar"]), "DP-3"),
            Some(AppletCmd::Switcher(SwitcherAction::Show { reverse: false, output: "DP-3".into() }))
        );
        assert_eq!(
            switcher_verb(&words(&["voltar"]), "DP-3"),
            Some(AppletCmd::Switcher(SwitcherAction::Show { reverse: true, output: "DP-3".into() }))
        );
        assert_eq!(
            switcher_verb(&words(&["visao"]), "DP-3"),
            Some(AppletCmd::Switcher(SwitcherAction::Overview { output: "DP-3".into() }))
        );
        // Nothing else is a request: no action, an unknown one, or words left over.
        for wrong in [&[][..], &["abrir"], &["girar", "DP-1"], &["mostrar", "DP-1", "extra"], &["fechar", "DP-1"]] {
            assert_eq!(switcher_verb(&words(wrong), "DP-3"), None, "{wrong:?}");
        }
    }

    #[test]
    fn the_old_switcher_command_line_becomes_a_switcher_command_on_its_screen() {
        assert_eq!(
            switcher_request(&words(&["--show", "--output", "DP-1"])),
            Some(("DP-1".to_owned(), AppletCmd::Switcher(SwitcherAction::Show {
                reverse: false,
                output: "DP-1".into()
            })))
        );
        assert_eq!(
            switcher_request(&words(&["--reverse", "--output", "HDMI-A-1"])),
            Some(("HDMI-A-1".to_owned(), AppletCmd::Switcher(SwitcherAction::Show {
                reverse: true,
                output: "HDMI-A-1".into()
            })))
        );
        assert_eq!(
            switcher_request(&words(&["--overview", "--output", "DP-2"])),
            Some(("DP-2".to_owned(), AppletCmd::Switcher(SwitcherAction::Overview {
                output: "DP-2".into()
            })))
        );
        // Closing names no screen: the Hello's is the active one.
        assert_eq!(
            switcher_request(&words(&["--hide"])),
            Some((String::new(), AppletCmd::Switcher(SwitcherAction::Hide)))
        );
        // No action flag: nothing to send; `switcher` then only says the part moved, and succeeds.
        assert_eq!(switcher_request(&[]), None);
        assert_eq!(switcher_request(&words(&["--output", "DP-1"])), None);
        assert_eq!(switcher(&[]), ExitCode::SUCCESS);
    }

    #[test]
    fn a_switcher_verb_that_is_not_whole_is_refused_without_connecting() {
        assert_eq!(run(&words(&["switcher"])), ExitCode::from(2));
        assert_eq!(run(&words(&["switcher", "girar"])), ExitCode::from(2));
        assert_eq!(run(&words(&["switcher", "mostrar", "DP-1", "extra"])), ExitCode::from(2));
    }

    #[test]
    fn an_unknown_verb_is_refused() {
        assert_eq!(run(&["frobnicate".into()]), ExitCode::from(2));
        assert_eq!(run(&[]), ExitCode::from(2));
        // A panel verb that is not whole is refused the same way, without connecting.
        assert_eq!(run(&["painel".into()]), ExitCode::from(2));
        // So is a simulation that is not whole.
        assert_eq!(run(&["simular".into()]), ExitCode::from(2));
        assert_eq!(run(&["simular".into(), "girar".into()]), ExitCode::from(2));
        assert_eq!(run(&["painel".into(), "central".into(), "abrir".into()]), ExitCode::from(2));
    }
}
