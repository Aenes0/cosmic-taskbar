//! Transient-surface state machine: the single place that decides which popup (preview, context
//! menu, tools, start menu, panel, tray) exists, when it is revealed and when it goes away.
//!
//! Pure and synchronous: no I/O, no clock, no runtime. The caller feeds [`Input`]s stamped with
//! the instant they happened and executes the returned [`Effect`]s; every deadline the machine
//! waits for is announced with an [`Effect::Wake`], and the caller answers it with an
//! [`Input::Tick`] at (or after) that instant.
//!
//! At most one surface exists at a time. A surface that was requested counts as "open" only once
//! it is mapped; one that never maps is dropped after [`CONFIRM`] ([`START_CONFIRM`] for the
//! start and tools menus, [`PANEL_CONFIRM`] for the panels), so no state stays "open"
//! without a real surface behind it.

use std::time::{Duration, Instant};

/// How long the pointer rests on an icon before the preview is revealed.
pub const HOVER_OPEN: Duration = Duration::from_millis(280);
/// How long a preview survives after the pointer left the icon (and the preview itself).
pub const HIDE_GRACE: Duration = Duration::from_millis(240);
/// Window after mapping in which a focus loss is still the compositor settling.
pub const SETTLING: Duration = crate::shared::tokens::FOCUS_SETTLING;
/// How long a requested surface may stay unmapped before it is dropped.
pub const CONFIRM: Duration = Duration::from_millis(400);
/// The same for the start menu and the tools menu: their first assembly (icons, SVG) runs on the
/// UI thread and takes about half a second, so the compositor's `Opened` is only handled after
/// [`CONFIRM`] has passed; dropping them then closes a menu that is about to show.
pub const START_CONFIRM: Duration = Duration::from_millis(1500);
/// The same for the Central and the Monitor panels: their first assembly (icons, SVG, the
/// layout of a screen's worth of tiles) runs on the UI thread, with the rest of the shell, and
/// `Opened` can be handled after [`CONFIRM`]; dropping them then is a false close.
pub const PANEL_CONFIRM: Duration = Duration::from_millis(1500);
/// What the machine logs when it drops a surface the compositor never mapped.
pub const NEVER_CONFIRMED: &str = "surface never confirmed";

/// Whether these effects close a surface the compositor never mapped. Nobody clicked that
/// surface away, so the host must not remember it as "the click that closed it".
pub fn dropped_unmapped(effects: &[Effect]) -> bool {
    effects.contains(&Effect::Log(NEVER_CONFIRMED))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Preview,
    Menu,
    Tools,
    Start,
    Panel,
    Tray,
}

impl Kind {
    /// Kinds that take the keyboard, so losing focus means "dismissed".
    fn takes_keyboard(self) -> bool {
        self != Kind::Preview
    }

    /// How long this kind may stay unmapped before it is dropped.
    fn confirm(self) -> Duration {
        match self {
            Kind::Start | Kind::Tools => START_CONFIRM,
            Kind::Panel => PANEL_CONFIRM,
            _ => CONFIRM,
        }
    }

    /// Kinds that dismiss every other transient surface when they open.
    fn dismisses_others(self) -> bool {
        matches!(self, Kind::Menu | Kind::Tools | Kind::Start | Kind::Panel)
    }
}

/// Identifies who asked and when: `seq` grows per connection, so a late `Hide` can tell it is
/// older than the surface it would close.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token {
    pub conn: u32,
    pub seq: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub kind: Kind,
    pub token: Token,
    pub output: String,
    pub key: String,
}

impl Request {
    /// Same menu asked again: what the toggle compares (the token is not part of the identity).
    fn same_surface(&self, other: &Request) -> bool {
        self.kind == other.kind && self.key == other.key && self.output == other.output
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    /// The pointer rests on an icon.
    Intent(Request, Instant),
    /// Open now.
    Show(Request, Instant),
    Hide {
        conn: u32,
        upto: u64,
        kind: Option<Kind>,
        at: Instant,
    },
    Mapped(Instant),
    Unfocused(Instant),
    Focused(Instant),
    /// The pointer entered (`true`) or left (`false`) the preview surface itself.
    Inside(bool, Instant),
    Tick(Instant),
    OutputGone(String),
    ConnGone(u32),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Create the preview surface hidden, so revealing it is instant.
    Prewarm(Request),
    Open(Request),
    /// Point the existing surface at another request.
    Retarget(Request),
    Reveal,
    Close,
    DismissOthers,
    /// Send an `Input::Tick` at (or after) this instant.
    Wake(Instant),
    Log(&'static str),
}

/// The one surface that currently exists, and everything pending on it.
#[derive(Debug)]
struct Current {
    req: Request,
    requested: Instant,
    mapped: Option<Instant>,
    /// Previews only: the surface is visible.
    revealed: bool,
    reveal_at: Option<Instant>,
    hide_at: Option<Instant>,
    /// An `Unfocused` arrived inside the settling window and no `Focused` followed yet.
    unfocus_pending: bool,
}

impl Current {
    fn new(req: Request, at: Instant) -> Self {
        Self {
            req,
            requested: at,
            mapped: None,
            revealed: false,
            reveal_at: None,
            hide_at: None,
            unfocus_pending: false,
        }
    }

    /// Every instant this surface is waiting for.
    fn deadlines(&self) -> Vec<Instant> {
        let mut out = Vec::with_capacity(4);
        if self.mapped.is_none() {
            out.push(self.requested + self.req.kind.confirm());
        }
        if let (true, Some(mapped)) = (self.unfocus_pending, self.mapped) {
            out.push(mapped + SETTLING);
        }
        out.extend(self.reveal_at);
        out.extend(self.hide_at);
        out
    }
}

#[derive(Default)]
pub struct Surfaces {
    cur: Option<Current>,
    /// The pointer is on the preview surface.
    inside: bool,
    /// Deadlines a `Wake` was already emitted for.
    announced: Vec<Instant>,
}

impl Surfaces {
    pub fn step(&mut self, input: Input) -> Vec<Effect> {
        let mut fx = Vec::new();
        match input {
            Input::Intent(req, at) => self.intent(req, at, &mut fx),
            Input::Show(req, at) => self.show(req, at, &mut fx),
            Input::Hide {
                conn,
                upto,
                kind,
                at,
            } => self.hide(conn, upto, kind, at, &mut fx),
            Input::Mapped(at) => {
                if let Some(c) = self.cur.as_mut() {
                    c.mapped.get_or_insert(at);
                }
            }
            Input::Unfocused(at) => self.unfocused(at, &mut fx),
            Input::Focused(_) => {
                if let Some(c) = self.cur.as_mut() {
                    c.unfocus_pending = false;
                }
            }
            Input::Inside(inside, at) => self.inside(inside, at),
            Input::Tick(now) => {
                if !self.tick(now, &mut fx) {
                    // A tick with nothing due is a stale wake: harmless, silent.
                    return fx;
                }
            }
            Input::OutputGone(output) => {
                if self.cur.as_ref().is_some_and(|c| c.req.output == output) {
                    self.close(&mut fx);
                }
            }
            Input::ConnGone(conn) => {
                if self.cur.as_ref().is_some_and(|c| c.req.token.conn == conn) {
                    self.close(&mut fx);
                }
            }
        }
        self.announce(&mut fx);
        fx
    }

    /// The surface that was requested and not yet closed (it may still be unmapped).
    pub fn shown(&self) -> Option<&Request> {
        self.cur.as_ref().map(|c| &c.req)
    }

    /// The compositor confirmed the surface exists.
    pub fn mapped(&self) -> bool {
        self.cur.as_ref().is_some_and(|c| c.mapped.is_some())
    }

    fn close(&mut self, fx: &mut Vec<Effect>) {
        fx.push(Effect::Close);
        self.cur = None;
        self.inside = false;
    }

    fn prewarm(&mut self, req: Request, at: Instant, fx: &mut Vec<Effect>) {
        fx.push(Effect::Prewarm(req.clone()));
        let mut cur = Current::new(req, at);
        cur.reveal_at = Some(at + HOVER_OPEN);
        self.cur = Some(cur);
        self.inside = false;
    }

    fn intent(&mut self, req: Request, at: Instant, fx: &mut Vec<Effect>) {
        if req.kind != Kind::Preview {
            fx.push(Effect::Log("intent for a surface that is not a preview"));
            return;
        }
        let Some(c) = self.cur.as_mut() else {
            self.prewarm(req, at, fx);
            return;
        };
        if c.req.kind != Kind::Preview {
            // A menu, panel or tray is up (or being confirmed): the pointer resting on an icon
            // is not a request for a preview.
            return;
        }
        // Any newer intent withdraws a pending hide.
        c.hide_at = None;
        if c.req.output != req.output {
            self.close(fx);
            self.prewarm(req, at, fx);
        } else if c.req.key == req.key {
            // Same icon: keep the clock (re-arm it only if a Hide cancelled it), and remember
            // the newest token so an older Hide still in flight cannot close what the pointer
            // just asked for again.
            c.req.token = req.token;
            if !c.revealed && c.reveal_at.is_none() {
                c.reveal_at = Some(at + HOVER_OPEN);
            }
        } else {
            c.req = req.clone();
            if !c.revealed {
                c.reveal_at = Some(at + HOVER_OPEN);
            }
            fx.push(Effect::Retarget(req));
        }
    }

    fn show(&mut self, req: Request, at: Instant, fx: &mut Vec<Effect>) {
        if let Some(c) = self.cur.as_mut()
            && req.kind == Kind::Preview
            && c.req.same_surface(&req)
        {
            // Clicking the group of the preview that is up never closes it (the toggle by
            // visibility is for menus). The click wants it now: a pending hide is off, the
            // hover's clock no longer applies, and the newest token keeps an older `Hide` still
            // in flight from closing what was just asked for.
            c.req.token = req.token;
            c.hide_at = None;
            if !c.revealed {
                c.reveal_at = Some(at);
            }
            return;
        }
        if let Some(c) = &self.cur {
            // A preview never displaces a menu, panel or tray (mapped or confirming).
            if req.kind == Kind::Preview && c.req.kind != Kind::Preview {
                return;
            }
            if c.req.same_surface(&req) {
                // Toggle by what is really visible: not mapped yet means the first ask is still
                // on its way, so this one is a repeat and changes nothing.
                if c.mapped.is_some() {
                    self.close(fx);
                }
                return;
            }
            self.close(fx);
        }
        fx.push(Effect::Open(req.clone()));
        if req.kind.dismisses_others() {
            fx.push(Effect::DismissOthers);
        }
        let mut cur = Current::new(req.clone(), at);
        cur.revealed = req.kind == Kind::Preview;
        self.cur = Some(cur);
    }

    fn hide(
        &mut self,
        conn: u32,
        upto: u64,
        kind: Option<Kind>,
        at: Instant,
        fx: &mut Vec<Effect>,
    ) {
        let Some(c) = self.cur.as_mut() else { return };
        let ours = c.req.token.conn == conn
            && c.req.token.seq <= upto
            && kind.is_none_or(|k| k == c.req.kind);
        if !ours {
            tracing::debug!(
                "surfaces: hide ignored, not for the current surface (conn {conn} upto {upto} \
                 kind {kind:?}; current conn {} seq {} kind {:?})",
                c.req.token.conn,
                c.req.token.seq,
                c.req.kind
            );
            return;
        }
        if c.req.kind != Kind::Preview {
            self.close(fx);
            return;
        }
        if self.inside {
            tracing::debug!("surfaces: hide ignored, the pointer is on the preview");
        } else {
            if c.hide_at.is_none() {
                tracing::debug!("surfaces: hide scheduled in {HIDE_GRACE:?}");
            }
            // The pointer left before the reveal: never show it (no flash). The surface stays
            // for the grace, so a quick return can reuse it.
            if !c.revealed {
                c.reveal_at = None;
            }
            c.hide_at.get_or_insert(at + HIDE_GRACE);
        }
    }

    fn unfocused(&mut self, at: Instant, fx: &mut Vec<Effect>) {
        let Some(c) = self.cur.as_mut() else { return };
        let Some(mapped) = c.mapped else { return };
        if !c.req.kind.takes_keyboard() {
            return;
        }
        if at >= mapped + SETTLING {
            self.close(fx);
        } else {
            c.unfocus_pending = true;
        }
    }

    fn inside(&mut self, inside: bool, at: Instant) {
        let Some(c) = self.cur.as_mut() else { return };
        if c.req.kind != Kind::Preview {
            return;
        }
        if inside {
            self.inside = true;
            c.hide_at = None;
        } else if self.inside {
            self.inside = false;
            c.hide_at.get_or_insert(at + HIDE_GRACE);
        }
    }

    /// Handles every deadline that is due. Returns whether anything was due.
    fn tick(&mut self, now: Instant, fx: &mut Vec<Effect>) -> bool {
        let Some(c) = self.cur.as_mut() else {
            return false;
        };
        if c.mapped.is_none() && now >= c.requested + c.req.kind.confirm() {
            fx.push(Effect::Close);
            fx.push(Effect::Log(NEVER_CONFIRMED));
            self.cur = None;
            self.inside = false;
            return true;
        }
        let unfocus_due = c.unfocus_pending && c.mapped.is_some_and(|m| now >= m + SETTLING);
        let hide_due = c.hide_at.is_some_and(|h| now >= h);
        if unfocus_due || hide_due {
            tracing::debug!(
                "surfaces: closed by {}",
                if hide_due { "hide" } else { "unfocus" }
            );
            self.close(fx);
            return true;
        }
        if c.reveal_at.is_some_and(|r| now >= r) {
            c.reveal_at = None;
            c.revealed = true;
            fx.push(Effect::Reveal);
            return true;
        }
        false
    }

    /// Emits one `Wake`: the earliest pending deadline that was not announced yet.
    fn announce(&mut self, fx: &mut Vec<Effect>) {
        let pending = self
            .cur
            .as_ref()
            .map(Current::deadlines)
            .unwrap_or_default();
        self.announced.retain(|a| pending.contains(a));
        let next = pending
            .into_iter()
            .filter(|d| !self.announced.contains(d))
            .min();
        if let Some(at) = next {
            self.announced.push(at);
            fx.push(Effect::Wake(at));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::OnceLock;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// `t(n)`: the instant `n` ms after a fixed base. Nothing here ever sleeps.
    fn t(n: u64) -> Instant {
        static BASE: OnceLock<Instant> = OnceLock::new();
        *BASE.get_or_init(Instant::now) + ms(n)
    }

    fn req(kind: Kind, conn: u32, seq: u64, output: &str, key: &str) -> Request {
        let token = Token { conn, seq };
        let (output, key) = (output.to_string(), key.to_string());
        Request {
            kind,
            token,
            output,
            key,
        }
    }

    fn menu(seq: u64) -> Request {
        req(Kind::Menu, 1, seq, "DP-1", "app-a")
    }

    fn preview(seq: u64, key: &str) -> Request {
        req(Kind::Preview, 1, seq, "DP-1", key)
    }

    // Inputs, with the time in ms after the base.
    fn show(s: &mut Surfaces, r: &Request, at: u64) -> Vec<Effect> {
        s.step(Input::Show(r.clone(), t(at)))
    }

    fn intent(s: &mut Surfaces, r: &Request, at: u64) -> Vec<Effect> {
        s.step(Input::Intent(r.clone(), t(at)))
    }

    fn hide(s: &mut Surfaces, conn: u32, upto: u64, kind: Option<Kind>, at: u64) -> Vec<Effect> {
        s.step(Input::Hide {
            conn,
            upto,
            kind,
            at: t(at),
        })
    }

    macro_rules! stamped {
        ($($f:ident => $v:ident),*) => {$(
            fn $f(s: &mut Surfaces, at: u64) -> Vec<Effect> { s.step(Input::$v(t(at))) }
        )*};
    }
    stamped!(mapped => Mapped, tick => Tick, unfocused => Unfocused, focused => Focused);

    fn inside(s: &mut Surfaces, yes: bool, at: u64) -> Vec<Effect> {
        s.step(Input::Inside(yes, t(at)))
    }

    // Expected effects.
    fn wake(at: u64) -> Vec<Effect> {
        vec![Effect::Wake(t(at))]
    }
    fn closed() -> Vec<Effect> {
        vec![Effect::Close]
    }
    fn dropped() -> Vec<Effect> {
        vec![Effect::Close, Effect::Log("surface never confirmed")]
    }

    fn opened(r: &Request, at: u64) -> Vec<Effect> {
        let mut v = vec![Effect::Open(r.clone())];
        if matches!(r.kind, Kind::Menu | Kind::Tools | Kind::Start | Kind::Panel) {
            v.push(Effect::DismissOthers);
        }
        v.push(Effect::Wake(t(at) + r.kind.confirm()));
        v
    }

    fn replaced(r: &Request, at: u64) -> Vec<Effect> {
        [closed(), opened(r, at)].concat()
    }

    fn prewarmed(r: &Request, at: u64) -> Vec<Effect> {
        vec![Effect::Prewarm(r.clone()), Effect::Wake(t(at) + HOVER_OPEN)]
    }

    /// Menu shown and mapped at `at`: where every menu test starts.
    fn open_menu(s: &mut Surfaces, r: &Request, at: u64) {
        assert_eq!(show(s, r, at), opened(r, at));
        assert!(mapped(s, at).is_empty());
    }

    /// A fresh machine with `r` up and mapped at 0 ms.
    fn up(r: &Request) -> Surfaces {
        let mut s = Surfaces::default();
        open_menu(&mut s, r, 0);
        s
    }

    /// A fresh machine with `r` revealed at 280 ms.
    fn live(r: &Request) -> Surfaces {
        let mut s = Surfaces::default();
        revealed_preview(&mut s, r, 0);
        s
    }

    /// Preview asked at `at`, mapped 10 ms later, revealed at `at + 280`.
    fn revealed_preview(s: &mut Surfaces, r: &Request, at: u64) {
        assert_eq!(intent(s, r, at), prewarmed(r, at));
        assert!(mapped(s, at + 10).is_empty());
        assert_eq!(tick(s, at + 280), vec![Effect::Reveal]);
    }

    #[test]
    fn a_late_hide_does_not_close_a_newer_menu() {
        let mut s = Surfaces::default();
        let m = menu(10);
        open_menu(&mut s, &m, 0);

        // seq 9 < 10 is older than the menu: the late Hide closes nothing.
        assert!(hide(&mut s, 1, 9, None, 20).is_empty());
        assert_eq!(s.shown(), Some(&m));
        assert!(s.mapped());
        // Wrong kind never closes, even with a fresh enough seq.
        assert!(hide(&mut s, 1, 10, Some(Kind::Preview), 30).is_empty());
        assert!(hide(&mut s, 1, 10, Some(Kind::Tools), 30).is_empty());
        assert_eq!(s.shown(), Some(&m));
        // A confirmed menu has no confirmation deadline left.
        assert!(tick(&mut s, 400).is_empty());
        assert_eq!(s.shown(), Some(&m));
        // upto == seq closes it, with the matching kind.
        assert_eq!(hide(&mut s, 1, 10, Some(Kind::Menu), 40), closed());
        assert_eq!(s.shown(), None);
        assert!(!s.mapped());

        // upto == seq, upto > seq and no kind filter all close.
        for upto in [10, 11, u64::MAX] {
            let mut s = up(&menu(10));
            assert_eq!(hide(&mut s, 1, upto, None, 5), closed());
            assert_eq!(s.shown(), None);
        }
    }

    #[test]
    fn a_hide_from_another_applet_closes_nothing() {
        let mut s = Surfaces::default();
        // Nothing shown: nothing to close.
        assert!(hide(&mut s, 1, u64::MAX, None, 0).is_empty());

        let m = menu(10);
        open_menu(&mut s, &m, 0);
        assert!(hide(&mut s, 2, u64::MAX, None, 10).is_empty());
        assert!(hide(&mut s, 0, u64::MAX, Some(Kind::Menu), 10).is_empty());
        assert_eq!(s.shown(), Some(&m));
        assert!(s.mapped());
        // The owner still can.
        assert_eq!(hide(&mut s, 1, u64::MAX, None, 20), closed());
        assert_eq!(s.shown(), None);
    }

    #[test]
    fn an_early_unfocus_closes_once_settled_if_focus_never_came() {
        assert_eq!(SETTLING, ms(150));
        assert_eq!(CONFIRM, ms(400));
        let mut s = up(&menu(1));

        assert_eq!(unfocused(&mut s, 50), wake(150));
        // Still shown, and a repeated Unfocused does not announce the same wake again.
        assert!(s.shown().is_some());
        assert!(unfocused(&mut s, 60).is_empty());
        // A tick before the deadline does nothing.
        assert!(tick(&mut s, 149).is_empty());
        assert!(s.shown().is_some());
        assert_eq!(tick(&mut s, 150), closed());
        assert_eq!(s.shown(), None);
        // Neither a late Focused nor a stale Tick brings anything back.
        assert!(focused(&mut s, 160).is_empty());
        assert!(tick(&mut s, 400).is_empty());
        assert_eq!(s.shown(), None);
    }

    #[test]
    fn an_early_unfocus_followed_by_focus_keeps_it_open() {
        let m = menu(1);
        let mut s = up(&m);

        assert_eq!(unfocused(&mut s, 50), wake(150));
        assert!(focused(&mut s, 100).is_empty());
        // The Wake that was already scheduled finds nothing to do.
        assert!(tick(&mut s, 150).is_empty());
        assert!(tick(&mut s, 500).is_empty());
        assert_eq!(s.shown(), Some(&m));
        // The focus is gone for real later: after settling it closes at once.
        assert_eq!(unfocused(&mut s, 600), closed());
        assert_eq!(s.shown(), None);

        // A preview never reacts to focus changes.
        let mut s = Surfaces::default();
        let p = preview(1, "app-a");
        revealed_preview(&mut s, &p, 0);
        assert!(unfocused(&mut s, 1000).is_empty());
        assert!(tick(&mut s, 2000).is_empty());
        assert_eq!(s.shown(), Some(&p));
    }

    #[test]
    fn a_late_unfocus_closes_at_once() {
        let mut s = up(&menu(1));
        // Exactly at the settling mark counts as settled.
        assert_eq!(unfocused(&mut s, 150), closed());
        assert_eq!(s.shown(), None);

        // Same for every kind that takes the keyboard.
        for kind in [Kind::Tools, Kind::Start, Kind::Panel, Kind::Tray] {
            let mut s = Surfaces::default();
            let r = req(kind, 1, 1, "DP-1", "k");
            assert!(
                show(&mut s, &r, 0).contains(&Effect::Open(r.clone())),
                "{kind:?}"
            );
            mapped(&mut s, 0);
            assert_eq!(unfocused(&mut s, 151), closed(), "{kind:?}");
            assert_eq!(s.shown(), None);
        }

        // Unfocused without a mapped surface is ignored: nothing to lose focus.
        let mut s = Surfaces::default();
        assert!(unfocused(&mut s, 0).is_empty());
        show(&mut s, &menu(1), 0);
        assert!(unfocused(&mut s, 10).is_empty());
        assert!(unfocused(&mut s, 300).is_empty());
        assert!(s.shown().is_some());
        assert!(!s.mapped());
    }

    #[test]
    fn a_menu_that_never_maps_is_dropped_and_previews_work_again() {
        let mut s = Surfaces::default();
        let m = menu(1);
        assert_eq!(show(&mut s, &m, 0), opened(&m, 0));
        assert_eq!(s.shown(), Some(&m));
        assert!(!s.mapped());
        assert!(tick(&mut s, 399).is_empty());
        assert_eq!(s.shown(), Some(&m));

        assert_eq!(tick(&mut s, 400), dropped());
        assert_eq!(s.shown(), None);
        // A stale Mapped for the dropped surface does not make it exist.
        assert!(mapped(&mut s, 500).is_empty());
        assert!(!s.mapped());
        assert_eq!(s.shown(), None);

        let p = preview(2, "app-b");
        assert_eq!(intent(&mut s, &p, 600), prewarmed(&p, 600));
        assert_eq!(s.shown(), Some(&p));
    }

    #[test]
    fn a_preview_is_ignored_only_while_a_menu_is_up_or_confirming() {
        let mut s = Surfaces::default();
        let m = menu(1);
        let p = preview(2, "app-b");
        show(&mut s, &m, 0);
        // Confirming (requested, not mapped yet): neither an intent nor a Show gets in.
        assert!(intent(&mut s, &p, 100).is_empty());
        assert!(show(&mut s, &p, 110).is_empty());
        mapped(&mut s, 200);
        // Mapped, even long after the confirmation window.
        assert!(intent(&mut s, &p, 300).is_empty());
        assert!(intent(&mut s, &p, 5000).is_empty());
        assert!(show(&mut s, &p, 5100).is_empty());
        assert_eq!(s.shown(), Some(&m));
        assert!(tick(&mut s, 6000).is_empty());
        assert_eq!(s.shown(), Some(&m));

        // Once the menu is gone the preview is accepted again.
        assert_eq!(hide(&mut s, 1, 1, None, 7000), closed());
        assert_eq!(intent(&mut s, &p, 7100), prewarmed(&p, 7100));

        // Every other transient kind blocks previews the same way, including the tray.
        for kind in [Kind::Tools, Kind::Start, Kind::Panel, Kind::Tray] {
            let mut s = Surfaces::default();
            show(&mut s, &req(kind, 1, 1, "DP-1", "k"), 0);
            mapped(&mut s, 10);
            assert!(intent(&mut s, &p, 20).is_empty(), "{kind:?}");
            assert!(show(&mut s, &p, 30).is_empty(), "{kind:?}");
            assert_eq!(s.shown().map(|r| r.kind), Some(kind));
        }
    }

    #[test]
    fn the_same_menu_asked_again_toggles_only_when_really_visible() {
        let mut s = Surfaces::default();
        let m = menu(10);
        assert_eq!(show(&mut s, &m, 0), opened(&m, 0));
        // Asked again before it mapped: no second surface, and it is not closed either.
        assert!(show(&mut s, &menu(11), 30).is_empty());
        assert!(show(&mut s, &menu(12), 60).is_empty());
        assert_eq!(s.shown(), Some(&m));
        assert!(!s.mapped());

        mapped(&mut s, 80);
        // Visible now: the same ask is a toggle.
        assert_eq!(show(&mut s, &menu(13), 500), closed());
        assert_eq!(s.shown(), None);
        assert!(!s.mapped());
        // And a third one opens it again.
        let again = menu(14);
        assert_eq!(show(&mut s, &again, 900), opened(&again, 900));
        assert_eq!(s.shown(), Some(&again));

        // A different key or another screen is a different menu: it replaces, never toggles.
        mapped(&mut s, 910);
        let other_key = req(Kind::Menu, 1, 15, "DP-1", "app-b");
        assert_eq!(show(&mut s, &other_key, 1000), replaced(&other_key, 1000));
        assert!(!s.mapped());
        mapped(&mut s, 1010);
        let other_output = req(Kind::Menu, 1, 16, "DP-2", "app-b");
        assert_eq!(
            show(&mut s, &other_output, 1200),
            replaced(&other_output, 1200)
        );
        assert_eq!(s.shown(), Some(&other_output));
    }

    #[test]
    fn clicking_the_group_never_closes_its_preview() {
        let p = preview(5, "app-a");
        let click = preview(6, "app-a");

        // Before the 280 ms: the click reveals it on the spot, never closes it, and the clock
        // of the hover no longer applies.
        let mut s = Surfaces::default();
        assert_eq!(intent(&mut s, &p, 0), prewarmed(&p, 0));
        mapped(&mut s, 30);
        assert_eq!(show(&mut s, &click, 100), wake(100));
        assert_eq!(tick(&mut s, 100), vec![Effect::Reveal]);
        assert!(tick(&mut s, 280).is_empty());
        assert_eq!(s.shown(), Some(&click));
        assert!(s.mapped());

        // Already revealed: the click changes nothing and closes nothing, however often it comes.
        let mut s = live(&p);
        assert!(show(&mut s, &click, 400).is_empty());
        assert!(show(&mut s, &preview(7, "app-a"), 500).is_empty());
        assert!(tick(&mut s, 2000).is_empty());
        assert_eq!(s.shown().map(|r| r.token.seq), Some(7));

        // The pointer already left (a Hide is pending): the click cancels it, and the Hide that
        // was older than the click no longer applies either.
        let mut s = live(&p);
        assert_eq!(hide(&mut s, 1, 5, None, 300), wake(540));
        assert!(show(&mut s, &click, 400).is_empty());
        assert!(tick(&mut s, 540).is_empty());
        assert!(hide(&mut s, 1, 5, None, 800).is_empty());
        assert!(tick(&mut s, 1200).is_empty());
        assert_eq!(s.shown(), Some(&click));
    }

    #[test]
    fn a_preview_reveals_280_ms_after_the_pointer_rests() {
        assert_eq!(HOVER_OPEN, ms(280));
        assert_eq!(HIDE_GRACE, ms(240));
        let mut s = Surfaces::default();
        let p = preview(1, "app-a");
        assert_eq!(intent(&mut s, &p, 0), prewarmed(&p, 0));
        mapped(&mut s, 30);
        // The same icon again does not restart the clock.
        assert!(intent(&mut s, &p, 100).is_empty());
        assert!(tick(&mut s, 279).is_empty());
        assert_eq!(tick(&mut s, 280), vec![Effect::Reveal]);
        // Revealed once only.
        assert!(tick(&mut s, 281).is_empty());
        assert!(tick(&mut s, 2000).is_empty());
        assert_eq!(s.shown(), Some(&p));

        // Never confirmed: revealed on time, then dropped at CONFIRM.
        let mut s = Surfaces::default();
        intent(&mut s, &p, 0);
        assert_eq!(
            tick(&mut s, 280),
            vec![Effect::Reveal, Effect::Wake(t(400))]
        );
        assert_eq!(tick(&mut s, 400), dropped());
        assert_eq!(s.shown(), None);

        // A late tick that finds the confirmation window already gone only closes.
        let mut s = Surfaces::default();
        intent(&mut s, &p, 0);
        assert_eq!(tick(&mut s, 900), dropped());
    }

    #[test]
    fn gliding_to_another_app_on_the_same_screen_retargets_the_surface() {
        let mut s = Surfaces::default();
        let a = preview(1, "app-a");
        revealed_preview(&mut s, &a, 0);

        // Revealed: retarget on the spot, no new delay, no new Wake.
        let b = preview(2, "app-b");
        assert_eq!(intent(&mut s, &b, 400), vec![Effect::Retarget(b.clone())]);
        assert_eq!(s.shown(), Some(&b));
        assert!(s.mapped());
        assert!(tick(&mut s, 700).is_empty());

        // Another screen: the old surface goes, a new one warms up.
        let c = req(Kind::Preview, 1, 3, "DP-2", "app-c");
        assert_eq!(
            intent(&mut s, &c, 800),
            [closed(), prewarmed(&c, 800)].concat()
        );
        assert_eq!(s.shown(), Some(&c));
        assert!(!s.mapped());

        // Not revealed yet: retarget too, but the clock restarts.
        let mut s = Surfaces::default();
        intent(&mut s, &a, 0);
        mapped(&mut s, 10);
        assert_eq!(
            intent(&mut s, &b, 100),
            vec![Effect::Retarget(b.clone()), Effect::Wake(t(380))]
        );
        assert!(tick(&mut s, 280).is_empty());
        assert_eq!(tick(&mut s, 380), vec![Effect::Reveal]);
        assert_eq!(s.shown(), Some(&b));
    }

    #[test]
    fn leaving_hides_after_the_grace_unless_the_pointer_is_on_the_preview() {
        let p = preview(5, "app-a");
        let pv = Some(Kind::Preview);

        // The pointer rested only 100 ms: it never reveals (no flash), it closes after the grace.
        let mut s = Surfaces::default();
        assert_eq!(intent(&mut s, &p, 0), prewarmed(&p, 0));
        mapped(&mut s, 10);
        assert_eq!(hide(&mut s, 1, 5, pv, 100), wake(340));
        assert!(tick(&mut s, 280).is_empty());
        assert_eq!(s.shown(), Some(&p));
        assert_eq!(tick(&mut s, 340), closed());
        assert_eq!(s.shown(), None);

        // Revealed: the pointer leaves the icon, Close only after HIDE_GRACE.
        let mut s = live(&p);
        assert_eq!(hide(&mut s, 1, 5, pv, 300), wake(540));
        assert!(tick(&mut s, 539).is_empty());
        assert_eq!(s.shown(), Some(&p));
        assert_eq!(tick(&mut s, 540), closed());
        assert_eq!(s.shown(), None);

        // Wrong kind, other connection or an older seq never start the grace.
        let mut s = live(&p);
        assert!(hide(&mut s, 1, 5, Some(Kind::Menu), 300).is_empty());
        assert!(hide(&mut s, 2, u64::MAX, None, 300).is_empty());
        assert!(hide(&mut s, 1, 4, None, 300).is_empty());
        assert!(tick(&mut s, 1300).is_empty());
        assert_eq!(s.shown(), Some(&p));

        // The pointer is on the preview: the Hide is ignored, however late the tick.
        let mut s = live(&p);
        assert!(inside(&mut s, true, 290).is_empty());
        assert!(hide(&mut s, 1, 5, None, 300).is_empty());
        assert!(tick(&mut s, 1300).is_empty());
        assert_eq!(s.shown(), Some(&p));
        // Leaving the preview itself starts the grace.
        assert_eq!(inside(&mut s, false, 2300), wake(2540));
        assert_eq!(tick(&mut s, 2540), closed());
        assert_eq!(s.shown(), None);

        // Entering the preview while a hide is pending cancels it.
        let mut s = live(&p);
        assert_eq!(hide(&mut s, 1, 5, None, 300), wake(540));
        // A repeated Hide does not push the deadline back or re-announce it.
        assert!(hide(&mut s, 1, 5, None, 400).is_empty());
        assert!(inside(&mut s, true, 420).is_empty());
        assert!(tick(&mut s, 540).is_empty());
        assert_eq!(s.shown(), Some(&p));
        // Inside(false) without ever having been inside schedules nothing.
        let mut s = live(&p);
        assert!(inside(&mut s, false, 300).is_empty());
        assert!(tick(&mut s, 1300).is_empty());
        assert_eq!(s.shown(), Some(&p));
    }

    #[test]
    fn a_new_intent_during_the_grace_cancels_the_hide() {
        let p = preview(5, "app-a");

        let mut s = live(&p);
        assert_eq!(hide(&mut s, 1, 5, None, 300), wake(540));
        // Same icon again: nothing to open, but the hide is off.
        assert!(intent(&mut s, &preview(6, "app-a"), 400).is_empty());
        assert!(tick(&mut s, 540).is_empty());
        assert_eq!(s.shown().map(|r| r.key.as_str()), Some("app-a"));
        // The Hide that was older than that Intent (upto 5 < seq 6) no longer applies.
        assert!(hide(&mut s, 1, 5, None, 800).is_empty());
        assert!(tick(&mut s, 1200).is_empty());
        assert_eq!(s.shown().map(|r| r.token.seq), Some(6));

        // Another icon during the grace: retarget, and the hide is off too.
        let mut s = live(&p);
        hide(&mut s, 1, 5, None, 300);
        let b = preview(7, "app-b");
        assert_eq!(intent(&mut s, &b, 400), vec![Effect::Retarget(b.clone())]);
        assert!(tick(&mut s, 540).is_empty());
        assert_eq!(s.shown(), Some(&b));

        // A Show that replaces the preview also drops the pending hide.
        let mut s = live(&p);
        hide(&mut s, 1, 5, None, 300);
        let m = menu(8);
        assert_eq!(show(&mut s, &m, 350), replaced(&m, 350));
        mapped(&mut s, 355);
        assert!(tick(&mut s, 540).is_empty());
        assert_eq!(s.shown(), Some(&m));

        // Not revealed yet: the hide had cancelled the reveal, so a new intent (same icon or
        // another) arms it again, 280 ms after itself.
        for key in ["app-a", "app-b"] {
            let mut s = Surfaces::default();
            intent(&mut s, &p, 0);
            mapped(&mut s, 10);
            assert_eq!(hide(&mut s, 1, 5, None, 100), wake(340));
            let q = preview(6, key);
            let mut want = if key == "app-b" {
                vec![Effect::Retarget(q.clone())]
            } else {
                vec![]
            };
            want.push(Effect::Wake(t(480)));
            assert_eq!(intent(&mut s, &q, 200), want, "{key}");
            assert!(tick(&mut s, 340).is_empty(), "{key}");
            assert_eq!(s.shown(), Some(&q));
            assert_eq!(tick(&mut s, 480), vec![Effect::Reveal], "{key}");
            assert!(tick(&mut s, 900).is_empty(), "{key}");
        }
    }

    #[test]
    fn a_screen_that_goes_takes_its_surface_and_a_connection_that_drops_takes_its_own() {
        let gone = |s: &mut Surfaces, o: &str| s.step(Input::OutputGone(o.into()));
        let mut s = Surfaces::default();
        // Nothing shown: nothing happens.
        assert!(gone(&mut s, "DP-1").is_empty());
        assert!(s.step(Input::ConnGone(1)).is_empty());

        let m = menu(1);
        open_menu(&mut s, &m, 0);
        // Another screen / another connection: untouched.
        assert!(gone(&mut s, "DP-2").is_empty());
        assert!(gone(&mut s, "dp-1").is_empty());
        assert!(s.step(Input::ConnGone(2)).is_empty());
        assert_eq!(s.shown(), Some(&m));
        assert!(s.mapped());
        // Its own screen.
        assert_eq!(gone(&mut s, "DP-1"), closed());
        assert_eq!(s.shown(), None);

        // Its own connection.
        open_menu(&mut s, &m, 1000);
        assert_eq!(s.step(Input::ConnGone(1)), closed());
        assert_eq!(s.shown(), None);

        // A pending unfocus dies with the surface: the old Wake closes nothing new.
        open_menu(&mut s, &m, 2000);
        assert_eq!(unfocused(&mut s, 2050), wake(2150));
        assert_eq!(s.step(Input::ConnGone(1)), closed());
        assert!(tick(&mut s, 2150).is_empty());

        // Previews belong to their connection and screen too.
        let p = req(Kind::Preview, 3, 1, "DP-2", "app-a");
        revealed_preview(&mut s, &p, 3000);
        assert!(s.step(Input::ConnGone(1)).is_empty());
        assert_eq!(s.step(Input::ConnGone(3)), closed());
        revealed_preview(&mut s, &p, 4000);
        assert_eq!(gone(&mut s, "DP-2"), closed());
        assert_eq!(s.shown(), None);
    }

    #[test]
    fn opening_a_menu_dismisses_the_others() {
        for kind in [Kind::Menu, Kind::Tools, Kind::Start, Kind::Panel] {
            let mut s = Surfaces::default();
            let r = req(kind, 1, 1, "DP-1", "k");
            let confirm = match kind {
                Kind::Tools | Kind::Start => START_CONFIRM,
                Kind::Panel => PANEL_CONFIRM,
                _ => CONFIRM,
            };
            let want = vec![
                Effect::Open(r.clone()),
                Effect::DismissOthers,
                Effect::Wake(t(0) + confirm),
            ];
            assert_eq!(show(&mut s, &r, 0), want, "{kind:?}");
        }
        // The tray and a preview open without dismissing anything.
        for kind in [Kind::Tray, Kind::Preview] {
            let mut s = Surfaces::default();
            let r = req(kind, 1, 1, "DP-1", "k");
            let want = vec![Effect::Open(r.clone()), Effect::Wake(t(0) + CONFIRM)];
            assert_eq!(show(&mut s, &r, 0), want, "{kind:?}");
        }
        // Opening a menu over a revealed preview replaces it, and dismisses the rest.
        let mut s = Surfaces::default();
        revealed_preview(&mut s, &preview(1, "app-a"), 0);
        let m = menu(2);
        let want = vec![
            Effect::Close,
            Effect::Open(m.clone()),
            Effect::DismissOthers,
            Effect::Wake(t(400) + CONFIRM),
        ];
        assert_eq!(show(&mut s, &m, 400), want);
        assert_eq!(s.shown(), Some(&m));
        assert!(!s.mapped());
    }

    // The start menu's first assembly takes about half a second on the UI thread: its `Opened`
    // comes after the old 400 ms mark. Dropping it then is the false Close that made Super "not
    // open" and, when it opened, late.
    #[test]
    fn a_start_menu_mapped_at_500_ms_is_not_closed() {
        assert_eq!(START_CONFIRM, ms(1500));
        for kind in [Kind::Start, Kind::Tools] {
            let mut s = Surfaces::default();
            let r = req(kind, 1, 1, "DP-1", "start");
            assert_eq!(show(&mut s, &r, 0), opened(&r, 0), "{kind:?}");
            // The Tick for the old deadline finds nothing to drop.
            assert!(tick(&mut s, 400).is_empty(), "{kind:?}");
            assert_eq!(s.shown(), Some(&r), "{kind:?}");
            assert!(mapped(&mut s, 500).is_empty(), "{kind:?}");
            assert!(s.mapped(), "{kind:?}");
            // Mapped: no confirmation deadline is left.
            assert!(tick(&mut s, 1500).is_empty(), "{kind:?}");
            assert_eq!(s.shown(), Some(&r), "{kind:?}");
        }
    }

    #[test]
    fn a_start_menu_that_never_maps_is_dropped_at_1500_ms() {
        for kind in [Kind::Start, Kind::Tools] {
            let mut s = Surfaces::default();
            let r = req(kind, 1, 1, "DP-1", "start");
            assert_eq!(show(&mut s, &r, 0), opened(&r, 0), "{kind:?}");
            assert!(tick(&mut s, 1499).is_empty(), "{kind:?}");
            assert_eq!(s.shown(), Some(&r), "{kind:?}");
            assert_eq!(tick(&mut s, 1500), dropped(), "{kind:?}");
            assert_eq!(s.shown(), None, "{kind:?}");
        }
    }

    // The panels' first assembly (Central, Monitor) runs on the UI thread too: its `Opened` can
    // come after the old 400 ms mark, and dropping it then swallows the click that follows.
    #[test]
    fn a_panel_mapped_at_500_ms_is_not_closed() {
        assert_eq!(PANEL_CONFIRM, ms(1500));
        let mut s = Surfaces::default();
        let r = req(Kind::Panel, 1, 1, "DP-1", "central");
        assert_eq!(show(&mut s, &r, 0), opened(&r, 0));
        assert!(tick(&mut s, 400).is_empty());
        assert_eq!(s.shown(), Some(&r));
        assert!(mapped(&mut s, 500).is_empty());
        assert!(s.mapped());
        assert!(tick(&mut s, 1500).is_empty());
        assert_eq!(s.shown(), Some(&r));
    }

    #[test]
    fn a_panel_that_never_maps_is_dropped_at_1500_ms() {
        let mut s = Surfaces::default();
        let r = req(Kind::Panel, 1, 1, "DP-1", "monitor");
        assert_eq!(show(&mut s, &r, 0), opened(&r, 0));
        assert!(tick(&mut s, 1499).is_empty());
        assert_eq!(s.shown(), Some(&r));
        assert_eq!(tick(&mut s, 1500), dropped());
        assert_eq!(s.shown(), None);
    }

    // What the host asks to tell a timeout from a click: only the first is "nobody's".
    #[test]
    fn only_a_drop_of_an_unmapped_surface_is_dropped_unmapped() {
        let mut s = Surfaces::default();
        let r = req(Kind::Panel, 1, 1, "DP-1", "central");
        show(&mut s, &r, 0);
        assert!(dropped_unmapped(&tick(&mut s, 1500)));

        // A mapped panel that loses the keyboard after settling: someone left it.
        let mut s = Surfaces::default();
        show(&mut s, &r, 0);
        mapped(&mut s, 100);
        let fx = unfocused(&mut s, 800);
        assert!(fx.contains(&Effect::Close), "{fx:?}");
        assert!(!dropped_unmapped(&fx));
        // A hide from the host, and no effects at all.
        let mut s = Surfaces::default();
        show(&mut s, &r, 0);
        assert!(!dropped_unmapped(&hide(&mut s, 1, u64::MAX, None, 50)));
        assert!(!dropped_unmapped(&[]));
    }

    // The long wait is the start menu's and the panels' alone.
    #[test]
    fn the_other_kinds_are_still_dropped_at_400_ms() {
        for kind in [Kind::Preview, Kind::Menu, Kind::Tray] {
            let mut s = Surfaces::default();
            let r = req(kind, 1, 1, "DP-1", "k");
            let at_open = show(&mut s, &r, 0);
            assert_eq!(at_open.last(), Some(&Effect::Wake(t(400))), "{kind:?}");
            assert!(tick(&mut s, 399).is_empty(), "{kind:?}");
            assert_eq!(tick(&mut s, 400), dropped(), "{kind:?}");
            assert_eq!(s.shown(), None, "{kind:?}");
        }
    }
}
