// SPDX-License-Identifier: GPL-3.0-only

//! Socket protocol between the shell and its applets.
//!
//! Wire format: a `u32` little-endian length, then that many bytes of
//! `serde_json`. Every message is a [`Frame`] carrying a sequence number and a
//! monotonic send timestamp. An applet numbers its commands 1, 2, 3... for the
//! life of the process (its `Hello` is seq 0, outside that stream); the shell
//! confirms them with [`ShellEvent::Ack`] and drops any it already applied, so
//! a command is neither lost nor applied twice across a shell restart. Frames over [`MAX_FRAME`] are refused, and a frame
//! whose JSON is valid but names a variant this build does not know is reported
//! to the caller (as its `seq`) instead of tearing the connection down, so an
//! old applet and a new shell (or the reverse) can coexist across an update.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::bar::popups::proto::{AnchorEdge, MenuAction};

/// Version announced in `Hello` / `Welcome`.
pub const PROTO_VERSION: u16 = 2;
/// Largest accepted frame body, in bytes.
pub const MAX_FRAME: usize = 1 << 20;

/// Size of the length prefix.
const HEADER_LEN: usize = 4;

/// One message on the wire.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Frame<T> {
    pub seq: u64,
    /// `CLOCK_MONOTONIC` at send time, in microseconds.
    pub sent_us: u64,
    pub body: T,
}

/// Why a frame could not be encoded or decoded.
#[derive(Debug, Clone, PartialEq)]
pub enum ProtoError {
    /// Body length (declared or actual) above [`MAX_FRAME`].
    TooLarge(usize),
    /// The body is not usable JSON.
    Json(String),
}

impl std::fmt::Display for ProtoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge(n) => write!(f, "frame of {n} bytes exceeds the {MAX_FRAME} byte limit"),
            Self::Json(msg) => write!(f, "invalid frame JSON: {msg}"),
        }
    }
}

impl std::error::Error for ProtoError {}

/// Serialize a frame with its length prefix.
pub fn encode<T: Serialize>(frame: &Frame<T>) -> Result<Vec<u8>, ProtoError> {
    let body = serde_json::to_vec(frame).map_err(|e| ProtoError::Json(e.to_string()))?;
    if body.len() > MAX_FRAME {
        return Err(ProtoError::TooLarge(body.len()));
    }
    // `body.len() <= MAX_FRAME` (1 MiB), so it always fits in a u32.
    let mut out = Vec::with_capacity(HEADER_LEN + body.len());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

/// Reassembles frames from an arbitrary byte stream.
#[derive(Default)]
pub struct Decoder {
    /// Bytes received that do not yet form a whole frame (plus any whole ones
    /// not yet taken).
    buf: Vec<u8>,
}

impl Decoder {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Next whole frame. A frame whose JSON is valid but names an unknown
    /// variant (or has an unknown shape) yields `Ok(Some(Err(seq)))`: the frame
    /// is consumed and the caller skips it with one log line, never fatal.
    /// `Ok(None)` means more bytes are needed. A declared length above
    /// [`MAX_FRAME`] is refused as soon as the 4 length bytes are in, before
    /// any of the body is buffered or waited for.
    pub fn next<T: DeserializeOwned>(
        &mut self,
    ) -> Result<Option<Result<Frame<T>, u64>>, ProtoError> {
        let Some(header) = self.buf.first_chunk::<HEADER_LEN>() else {
            return Ok(None);
        };
        let len = u32::from_le_bytes(*header) as usize;
        if len > MAX_FRAME {
            return Err(ProtoError::TooLarge(len));
        }
        let end = HEADER_LEN + len;
        if self.buf.len() < end {
            return Ok(None);
        }
        let parsed = parse_body::<T>(&self.buf[HEADER_LEN..end]);
        // The frame is consumed even when it is unknown or malformed, so the
        // stream stays aligned on the next frame.
        self.buf.drain(..end);
        parsed.map(Some)
    }
}

fn parse_body<T: DeserializeOwned>(body: &[u8]) -> Result<Result<Frame<T>, u64>, ProtoError> {
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|e| ProtoError::Json(e.to_string()))?;
    let seq = value.get("seq").and_then(serde_json::Value::as_u64);
    match serde_json::from_value::<Frame<T>>(value) {
        Ok(frame) => Ok(Ok(frame)),
        Err(e) => match seq {
            Some(seq) => Ok(Err(seq)),
            None => Err(ProtoError::Json(e.to_string())),
        },
    }
}

/// Which kind of applet is on the other end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Client {
    Taskbar,
    Start,
    Corner,
    Monitor,
    Ctl,
}

/// First message of every applet connection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hello {
    pub version: u16,
    pub client: Client,
    pub output: String,
    pub pid: u32,
    pub env: Vec<(String, String)>,
}

/// A feed an applet can subscribe to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Topic {
    Bar,
    Central,
    Sensors,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hover {
    pub anchor: AnchorEdge,
    pub icon_center: f32,
    pub app_id: String,
    pub icon_name: String,
    pub window_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MenuRequest {
    pub anchor: AnchorEdge,
    pub icon_center: f32,
    pub app_id: String,
    pub original_app_id: String,
    pub app_name: String,
    pub icon_name: String,
    pub exec: Option<String>,
    pub terminal: bool,
    pub is_pinned: bool,
    pub actions: Vec<MenuAction>,
    pub window_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Geometry {
    pub icon_px: u16,
    pub scale: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StartAction {
    Toggle,
    Tools,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PanelWhich {
    Central,
    Monitor,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PanelAction {
    Toggle,
    Open(String),
    Close,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SwitcherAction {
    Show { reverse: bool, output: String },
    Overview { output: String },
    Cycle(i32),
    Release,
    Hide,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum WindowAction {
    Activate(String),
    Toggle(String),
    Minimize(String),
    Close(String),
    CloseMany(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LaunchRequest {
    pub app_id: String,
    pub action: Option<String>,
    pub gpu: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PinAction {
    PinBar(String),
    UnpinBar(String),
    ReorderBar(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum TrayAction {
    Activate(usize),
    Secondary(usize),
    Scroll(usize, i32),
}

/// What the "show desktop" button asks of the shell: hide every window (the shell remembers
/// which), or bring those back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DesktopAction {
    Hide,
    Restore,
}

/// What the button asks for on its own output: peek (the pointer rested on it), unpeek (it
/// left), hide (a click) or restore (the next click).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShowDesktopAction {
    Peek,
    Unpeek,
    Hide,
    Restore,
}

/// What `ctl simular` asks the shell to do as an applet would, to measure it (only a `Client::Ctl`
/// may ask). An empty `output` is the screen of the asking connection's Hello.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Simulated {
    Preview { output: String },
    Menu { output: String },
    Start,
    Click { output: String },
}

/// Applet to shell.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AppletCmd {
    Hello(Hello),
    Ping,
    Subscribe(Vec<Topic>),
    // Latest wins:
    Geometry(Geometry),
    Hover(Option<Hover>),
    // Discrete:
    Preview(Hover),
    Menu(MenuRequest),
    Dismiss,
    Start(StartAction),
    Panel {
        which: PanelWhich,
        action: PanelAction,
    },
    Switcher(SwitcherAction),
    Window(WindowAction),
    Launch(LaunchRequest),
    Pin(PinAction),
    ShowDesktop(DesktopAction),
    Tray(TrayAction),
    /// The latency report (`ctl latencias`): answered with [`ShellEvent::Report`].
    Latencies,
    /// An interaction the shell performs itself, to measure it (`ctl simular`); only from `Ctl`.
    Simulate(Simulated),
    /// "Show desktop" on one output only (the button's own): a peek while the pointer rests on
    /// it, or what a click pins.
    ShowDesktopOn {
        action: ShowDesktopAction,
        output: String,
    },
    /// Forget the latency samples and the pending stamps (`ctl latencias zerar`), so a measurement starts clean;
    /// answered with [`ShellEvent::Report`] (the emptied report). Only from `Ctl`.
    ResetLatencies,
}

/// Shell to applet.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ShellEvent {
    Welcome {
        version: u16,
        shell_pid: u32,
    },
    Incompatible {
        shell_version: u16,
    },
    Pong,
    /// Every command of this applet identity with a `seq` up to `upto` has been handed to the
    /// shell's UI and the mark is durable: the applet may forget them. Sent to every applet but
    /// `Ctl`, right after `Welcome` (with what an earlier connection or shell already applied) and
    /// then coalesced (only the newest pending one) as commands are applied.
    Ack {
        upto: u64,
    },
    Feed {
        topic: Topic,
        rev: u64,
        body: serde_json::Value,
    },
    /// The answer to [`AppletCmd::Latencies`]: the report's lines, for the connection that asked.
    Report(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_survives_the_wire() {
        let f = Frame {
            seq: 7,
            sent_us: 1,
            body: AppletCmd::Start(StartAction::Tools),
        };
        let mut d = Decoder::default();
        d.push(&encode(&f).unwrap());
        assert_eq!(d.next::<AppletCmd>().unwrap(), Some(Ok(f)));
        assert_eq!(d.next::<AppletCmd>().unwrap(), None);
    }

    #[test]
    fn an_ack_survives_the_wire() {
        let f = Frame {
            seq: 3,
            sent_us: 9,
            body: ShellEvent::Ack { upto: 41 },
        };
        let mut d = Decoder::default();
        d.push(&encode(&f).unwrap());
        assert_eq!(d.next::<ShellEvent>().unwrap(), Some(Ok(f)));
    }

    #[test]
    fn frames_split_at_any_byte_still_come_out_whole_and_in_order() {
        let a = encode(&Frame {
            seq: 1,
            sent_us: 0,
            body: AppletCmd::Ping,
        })
        .unwrap();
        let b = encode(&Frame {
            seq: 2,
            sent_us: 0,
            body: AppletCmd::Dismiss,
        })
        .unwrap();
        let all = [a, b].concat();
        for cut in 0..all.len() {
            let mut d = Decoder::default();
            d.push(&all[..cut]);
            d.push(&all[cut..]);
            let seqs: Vec<u64> = std::iter::from_fn(|| d.next::<AppletCmd>().unwrap())
                .map(|f| f.unwrap().seq)
                .collect();
            assert_eq!(seqs, vec![1, 2], "cut at {cut}");
        }
    }

    #[test]
    fn a_frame_over_the_limit_is_refused_before_it_is_buffered() {
        let mut d = Decoder::default();
        d.push(&((MAX_FRAME as u32 + 1).to_le_bytes()));
        assert_eq!(
            d.next::<AppletCmd>(),
            Err(ProtoError::TooLarge(MAX_FRAME + 1))
        );
    }

    // Review focus 1: a command this version does not know is skipped, never fatal.
    #[test]
    fn a_command_this_version_does_not_know_is_skipped_not_fatal() {
        let raw = br#"{"seq":9,"sent_us":0,"body":{"FromTheFuture":{"x":1}}}"#;
        let mut wire = (raw.len() as u32).to_le_bytes().to_vec();
        wire.extend_from_slice(raw);
        wire.extend(
            encode(&Frame {
                seq: 10,
                sent_us: 0,
                body: AppletCmd::Ping,
            })
            .unwrap(),
        );
        let mut d = Decoder::default();
        d.push(&wire);
        assert_eq!(d.next::<AppletCmd>().unwrap(), Some(Err(9)));
        assert_eq!(d.next::<AppletCmd>().unwrap().unwrap().unwrap().seq, 10);
    }

    #[test]
    fn garbage_that_is_not_json_is_an_error() {
        let mut d = Decoder::default();
        d.push(&3u32.to_le_bytes());
        d.push(b"\xff\xff\xff");
        assert!(matches!(d.next::<AppletCmd>(), Err(ProtoError::Json(_))));
    }

    #[test]
    fn a_show_desktop_command_survives_the_wire() {
        let f = Frame {
            seq: 4,
            sent_us: 2,
            body: AppletCmd::ShowDesktop(DesktopAction::Restore),
        };
        let mut d = Decoder::default();
        d.push(&encode(&f).unwrap());
        assert_eq!(d.next::<AppletCmd>().unwrap(), Some(Ok(f)));
    }

    #[test]
    fn a_per_output_show_desktop_command_survives_the_wire() {
        for action in [
            ShowDesktopAction::Peek,
            ShowDesktopAction::Unpeek,
            ShowDesktopAction::Hide,
            ShowDesktopAction::Restore,
        ] {
            let f = Frame {
                seq: 7,
                sent_us: 3,
                body: AppletCmd::ShowDesktopOn { action, output: "DP-3".to_owned() },
            };
            let mut d = Decoder::default();
            d.push(&encode(&f).unwrap());
            assert_eq!(d.next::<AppletCmd>().unwrap(), Some(Ok(f)));
        }
    }

    #[test]
    fn the_measurement_messages_roundtrip() {
        let ask = Frame {
            seq: 5,
            sent_us: 11,
            body: AppletCmd::Latencies,
        };
        let report = Frame {
            seq: 6,
            sent_us: 12,
            body: ShellEvent::Report("previa n=3 p95_ms=12\nperdidos=0".to_owned()),
        };
        let mut d = Decoder::default();
        d.push(&encode(&ask).unwrap());
        assert_eq!(d.next::<AppletCmd>().unwrap(), Some(Ok(ask)));
        let mut d = Decoder::default();
        d.push(&encode(&report).unwrap());
        assert_eq!(d.next::<ShellEvent>().unwrap(), Some(Ok(report)));
    }

    #[test]
    fn the_latency_reset_survives_the_wire() {
        let f = Frame {
            seq: 8,
            sent_us: 13,
            body: AppletCmd::ResetLatencies,
        };
        let mut d = Decoder::default();
        d.push(&encode(&f).unwrap());
        assert_eq!(d.next::<AppletCmd>().unwrap(), Some(Ok(f)));
        assert_eq!(d.next::<AppletCmd>().unwrap(), None);
    }
}
