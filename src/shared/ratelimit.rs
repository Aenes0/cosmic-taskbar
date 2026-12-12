// SPDX-License-Identifier: GPL-3.0-only

//! Per-message rate limit for the log.
//!
//! A line that repeats more than [`PER_MINUTE`] times in a minute is a symptom, not information:
//! the first ones say what is wrong and the rest only fill the journal (one Wayland flush error
//! used to be written 6 915 times a day). [`Limiter`] is the pure counting; [`RateLimit`] is the
//! `tracing_subscriber` layer that applies it to every event of every mode, the events that come
//! from the `log` crate through `LogTracer` included.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use tracing::callsite::{Callsite, Identifier};
use tracing::dispatcher::{Dispatch, WeakDispatch};
use tracing::field::{FieldSet, Value};
use tracing::metadata::Kind;
use tracing::subscriber::Interest;
use tracing::{Event, Level, Metadata, Subscriber};
use tracing_subscriber::layer::{Context, Layer};

/// Lines of one message that pass in one window.
pub const PER_MINUTE: u32 = 10;
/// How long a message's budget lasts, counted from its first line.
pub const WINDOW: Duration = Duration::from_secs(60);
/// Messages tracked at once. Past it, new messages share one budget.
pub const MAX_KEYS: usize = 1024;
/// A full table is pruned at most this often: when every message is live, a scan per new
/// message would cost more than the lines it saves.
const PRUNE_EVERY: Duration = Duration::from_secs(1);
/// Target of the line that says how many were dropped.
const NOTICE_TARGET: &str = "cosmic_taskbar::ratelimit";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    PassWithSuppressed(u32),
    Drop,
}

/// The budget of one message: what passed and what was dropped since `start`.
#[derive(Clone, Copy)]
struct Window {
    start: Instant,
    passed: u32,
    dropped: u32,
}

impl Window {
    /// A window whose first line is the one being admitted.
    fn open(now: Instant) -> Self {
        Self {
            start: now,
            passed: 1,
            dropped: 0,
        }
    }

    fn admit(&mut self, now: Instant) -> Verdict {
        if now.saturating_duration_since(self.start) >= WINDOW {
            let dropped = self.dropped;
            *self = Self::open(now);
            return if dropped > 0 {
                Verdict::PassWithSuppressed(dropped)
            } else {
                Verdict::Pass
            };
        }
        if self.passed < PER_MINUTE {
            self.passed += 1;
            Verdict::Pass
        } else {
            self.dropped = self.dropped.saturating_add(1);
            Verdict::Drop
        }
    }

    fn expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.start) >= WINDOW
    }
}

/// Per key (a hash of target and message): the first [`PER_MINUTE`] lines in a minute pass and
/// the rest are dropped; the first line of the next minute passes carrying how many were dropped.
#[derive(Default)]
pub struct Limiter {
    windows: HashMap<u64, Window>,
    /// The shared budget of the messages that did not fit in the table. It never reports a count:
    /// the lines it drops are of many messages, and a number for them would name the wrong one.
    overflow: Option<Window>,
    last_prune: Option<Instant>,
}

impl Limiter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn check(&mut self, key: u64, now: Instant) -> Verdict {
        if let Some(window) = self.windows.get_mut(&key) {
            return window.admit(now);
        }
        if self.windows.len() >= MAX_KEYS {
            self.prune(now);
        }
        if self.windows.len() < MAX_KEYS {
            self.windows.insert(key, Window::open(now));
            return Verdict::Pass;
        }
        match &mut self.overflow {
            Some(window) => match window.admit(now) {
                Verdict::PassWithSuppressed(_) => Verdict::Pass,
                verdict => verdict,
            },
            None => {
                self.overflow = Some(Window::open(now));
                Verdict::Pass
            }
        }
    }

    /// Messages in the table (the shared overflow budget is not one).
    pub fn tracked(&self) -> usize {
        self.windows.len()
    }

    /// Drops the windows that ended. A message that was dropped in one of them and never came
    /// back loses its count: the table must not grow without bound for it.
    fn prune(&mut self, now: Instant) {
        if self
            .last_prune
            .is_some_and(|at| now.saturating_duration_since(at) < PRUNE_EVERY)
        {
            return;
        }
        self.last_prune = Some(now);
        self.windows.retain(|_, window| !window.expired(now));
    }
}

/// What the layer reads from an event: its message, and the target `log` gave it.
#[derive(Default)]
struct Rendered {
    message: Option<String>,
    /// The `log` crate's target: events that come from it have the fixed target `log`, and the
    /// real one is in this field.
    log_target: Option<String>,
}

impl tracing::field::Visit for Rendered {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        match field.name() {
            "message" => self.message = Some(value.to_owned()),
            "log.target" => self.log_target = Some(value.to_owned()),
            _ => {}
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = Some(format!("{value:?}"));
        }
    }
}

fn rendered(event: &Event<'_>) -> Rendered {
    let mut fields = Rendered::default();
    event.record(&mut fields);
    fields
}

/// The rendered message of `event`, empty if it has none.
#[cfg(test)]
fn message_of(event: &Event<'_>) -> String {
    rendered(event).message.unwrap_or_default()
}

/// The key of an event: its target and rendered message. An event with no message is told
/// apart by its call site, since there is nothing else that tells two of them apart.
fn key_of(event: &Event<'_>, target: &str, message: Option<&str>) -> u64 {
    let mut hasher = DefaultHasher::new();
    target.hash(&mut hasher);
    match message {
        Some(message) => message.hash(&mut hasher),
        None => event.metadata().callsite().hash(&mut hasher),
    }
    hasher.finish()
}

/// The call site of the notice. Built by hand because the notice must reach the subscriber
/// through its `Dispatch`: an event emitted by a macro from inside a layer callback is
/// discarded whenever a scoped dispatcher is in use (tracing's guard against recursion).
struct NoticeSite;

static NOTICE_SITE: NoticeSite = NoticeSite;

static NOTICE_META: Metadata<'static> = Metadata::new(
    "suppressed",
    NOTICE_TARGET,
    Level::WARN,
    Some(file!()),
    Some(line!()),
    Some(module_path!()),
    FieldSet::new(&["message"], Identifier(&NOTICE_SITE)),
    Kind::EVENT,
);

impl Callsite for NoticeSite {
    fn set_interest(&self, _: Interest) {}

    fn metadata(&self) -> &Metadata<'_> {
        &NOTICE_META
    }
}

type Clock = Box<dyn Fn() -> Instant + Send + Sync>;

/// The layer: an event that goes over its message's budget is refused for every layer of the
/// subscriber (`event_enabled`), so one `RateLimit` covers the whole log. Install it as the
/// outermost layer; the level filter runs before it (an event the filter turns down never gets
/// here), so a line that was not going to be written does not spend the budget.
pub struct RateLimit {
    state: Mutex<Limiter>,
    clock: Clock,
    /// The subscriber's own handle, to send the notice through; weak so the layer does not keep
    /// its owner alive.
    dispatch: OnceLock<WeakDispatch>,
}

impl RateLimit {
    pub fn new() -> Self {
        Self::with_clock(Box::new(Instant::now))
    }

    pub fn with_clock(clock: Clock) -> Self {
        Self {
            state: Mutex::new(Limiter::new()),
            clock,
            dispatch: OnceLock::new(),
        }
    }

    /// Tells, as its own event, how many lines of `message` were dropped. Called with no lock
    /// held: the event comes back into [`Layer::event_enabled`] and takes the lock itself.
    fn announce(&self, dropped: u32, target: &str, message: &str) {
        let Some(dispatch) = self.dispatch.get().and_then(WeakDispatch::upgrade) else {
            return;
        };
        if !dispatch.enabled(&NOTICE_META) {
            return;
        }
        let Some(field) = NOTICE_META.fields().field("message") else {
            return;
        };
        let text = format!(
            "{dropped} identical lines suppressed in the last minute: [{target}] {message}"
        );
        let args = format_args!("{text}");
        let values = [(&field, Some(&args as &dyn Value))];
        dispatch.event(&Event::new(
            &NOTICE_META,
            &NOTICE_META.fields().value_set(&values),
        ));
    }
}

impl Default for RateLimit {
    fn default() -> Self {
        Self::new()
    }
}

impl<S: Subscriber> Layer<S> for RateLimit {
    fn on_register_dispatch(&self, subscriber: &Dispatch) {
        let _ = self.dispatch.set(subscriber.downgrade());
    }

    fn event_enabled(&self, event: &Event<'_>, _: Context<'_, S>) -> bool {
        let fields = rendered(event);
        let target = fields
            .log_target
            .as_deref()
            .unwrap_or_else(|| event.metadata().target());
        let key = key_of(event, target, fields.message.as_deref());
        let now = (self.clock)();
        // The lock covers only the counting; nothing is emitted while it is held.
        let verdict = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .check(key, now);
        match verdict {
            Verdict::Pass => true,
            Verdict::Drop => false,
            Verdict::PassWithSuppressed(dropped) => {
                // A notice is never announced in turn: its own count would need a notice, and so on.
                if event.metadata().target() != NOTICE_TARGET {
                    let message = fields
                        .message
                        .as_deref()
                        .unwrap_or_else(|| event.metadata().name());
                    self.announce(dropped, target, message);
                }
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tracing_subscriber::layer::SubscriberExt;

    const SEC: Duration = Duration::from_secs(1);
    const NOTICE_TARGET: &str = "cosmic_taskbar::ratelimit";

    #[test]
    fn the_eleventh_line_in_a_minute_is_dropped() {
        let mut limiter = Limiter::new();
        let t = Instant::now();
        for _ in 0..PER_MINUTE {
            assert_eq!(limiter.check(1, t), Verdict::Pass);
        }
        assert_eq!(limiter.check(1, t), Verdict::Drop);
        // The window runs from the first line: still the same minute 59 s later, a new one at 60 s.
        assert_eq!(limiter.check(1, t + 59 * SEC), Verdict::Drop);
        assert_eq!(
            limiter.check(1, t + 60 * SEC),
            Verdict::PassWithSuppressed(2)
        );
    }

    #[test]
    fn the_next_minute_says_how_many_were_dropped() {
        let mut limiter = Limiter::new();
        let t = Instant::now();
        for _ in 0..15 {
            limiter.check(7, t);
        }
        assert_eq!(
            limiter.check(7, t + 61 * SEC),
            Verdict::PassWithSuppressed(5)
        );
        // The count is told once: the minute after that starts clean.
        assert_eq!(limiter.check(7, t + 62 * SEC), Verdict::Pass);
    }

    #[test]
    fn a_quiet_minute_passes_without_a_count() {
        let mut limiter = Limiter::new();
        let t = Instant::now();
        assert_eq!(limiter.check(7, t), Verdict::Pass);
        assert_eq!(limiter.check(7, t + 61 * SEC), Verdict::Pass);
    }

    #[test]
    fn different_messages_do_not_share_a_budget() {
        let mut limiter = Limiter::new();
        let t = Instant::now();
        for _ in 0..50 {
            limiter.check(1, t);
        }
        assert_eq!(limiter.check(1, t), Verdict::Drop);
        for _ in 0..PER_MINUTE {
            assert_eq!(limiter.check(2, t), Verdict::Pass);
        }
    }

    #[test]
    fn ten_thousand_calls_over_ten_minutes_pass_at_most_ten_per_minute_and_account_for_every_call()
    {
        let mut limiter = Limiter::new();
        let t = Instant::now();
        let mut passed_per_minute = [0u32; 11];
        let mut passed_calls = 0u64;
        let mut reported_suppressed = 0u64;
        // 10 000 calls, 60 ms apart: exactly 1 000 per simulated minute.
        for i in 0..10_000u64 {
            let verdict = limiter.check(42, t + Duration::from_millis(60 * i));
            let minute = (i / 1_000) as usize;
            match verdict {
                Verdict::Pass => {
                    passed_per_minute[minute] += 1;
                    passed_calls += 1;
                }
                Verdict::PassWithSuppressed(n) => {
                    passed_per_minute[minute] += 1;
                    passed_calls += 1;
                    reported_suppressed += u64::from(n);
                }
                Verdict::Drop => {}
            }
        }
        // One call in minute 11 flushes the count of the last window.
        match limiter.check(42, t + 10 * 60 * SEC + SEC) {
            Verdict::PassWithSuppressed(n) => {
                passed_calls += 1;
                reported_suppressed += u64::from(n);
            }
            other => panic!("expected the last count, got {other:?}"),
        }
        assert!(
            passed_per_minute.iter().all(|&n| n <= PER_MINUTE),
            "{passed_per_minute:?}"
        );
        assert_eq!(passed_calls + reported_suppressed, 10_001);
    }

    #[test]
    fn ten_thousand_different_messages_never_grow_the_table_past_its_ceiling() {
        let mut limiter = Limiter::new();
        let t = Instant::now();
        let mut passed = 0;
        for key in 0..10_000u64 {
            if limiter.check(key, t) != Verdict::Drop {
                passed += 1;
            }
            assert!(limiter.tracked() <= MAX_KEYS);
        }
        // Past the ceiling, new messages share one budget instead of getting a fresh one each.
        assert!(passed <= MAX_KEYS + PER_MINUTE as usize, "{passed}");
        // A minute later the stale windows are pruned and the table is usable again.
        assert_eq!(limiter.check(99_999, t + 61 * SEC), Verdict::Pass);
        assert!(limiter.tracked() <= 2, "{}", limiter.tracked());
    }

    type Line = (String, String);

    #[derive(Clone, Default)]
    struct Lines(Arc<Mutex<Vec<Line>>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Lines {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            self.0.lock().unwrap().push((
                event.metadata().target().to_string(),
                super::message_of(event),
            ));
        }
    }

    /// Runs `emit` under the real layer with a clock the test moves, and returns every line
    /// that came out. A deadlock fails the test after 10 s instead of hanging the suite.
    fn lines_with_clock(emit: impl FnOnce(&dyn Fn(Duration)) + Send + 'static) -> Vec<Line> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let now = Arc::new(Mutex::new(Instant::now()));
            let clock_now = now.clone();
            let layer = RateLimit::with_clock(Box::new(move || *clock_now.lock().unwrap()));
            let lines = Lines::default();
            let subscriber = tracing_subscriber::registry()
                .with(lines.clone())
                .with(layer);
            let advance = move |by: Duration| *now.lock().unwrap() += by;
            tracing::subscriber::with_default(subscriber, || emit(&advance));
            let _ = tx.send(lines.0.lock().unwrap().clone());
        });
        rx.recv_timeout(Duration::from_secs(10))
            .expect("deadlock or panic in the rate limit")
    }

    fn on_target<'a>(lines: &'a [Line], target: &str) -> Vec<&'a Line> {
        lines.iter().filter(|(t, _)| t == target).collect()
    }

    #[test]
    fn ten_thousand_identical_errors_through_the_subscriber_make_at_most_ten_lines() {
        let lines = lines_with_clock(|_| {
            for _ in 0..10_000 {
                tracing::error!(target: "wl", "Error trying to flush the wayland display");
            }
        });
        assert_eq!(on_target(&lines, "wl").len(), PER_MINUTE as usize);
        assert!(on_target(&lines, NOTICE_TARGET).is_empty(), "{lines:?}");
    }

    #[test]
    fn the_suppressed_count_is_told_once_in_its_own_line_and_nothing_deadlocks() {
        let lines = lines_with_clock(|advance| {
            for _ in 0..25 {
                tracing::error!(target: "wl", "boom");
            }
            advance(61 * SEC);
            tracing::error!(target: "wl", "boom");
        });
        assert_eq!(on_target(&lines, "wl").len(), 11);
        let notices = on_target(&lines, NOTICE_TARGET);
        assert_eq!(notices.len(), 1, "{lines:?}");
        assert_eq!(
            notices[0].1,
            "15 identical lines suppressed in the last minute: [wl] boom"
        );
    }

    #[test]
    fn a_notice_never_starts_another_notice() {
        let lines = lines_with_clock(|advance| {
            // Make the notice's own line one that was suppressed 15 times: when it comes out it
            // is itself a "pass with suppressed" and must not announce itself in turn.
            let notice = "15 identical lines suppressed in the last minute: [wl] boom";
            for _ in 0..25 {
                tracing::warn!(target: "cosmic_taskbar::ratelimit", "{notice}");
                tracing::error!(target: "wl", "boom");
            }
            advance(61 * SEC);
            tracing::error!(target: "wl", "boom");
        });
        let notices = on_target(&lines, NOTICE_TARGET);
        // 10 pre-loaded lines plus the real notice; no second-level one.
        assert_eq!(notices.len(), 11, "{notices:?}");
        assert!(
            notices
                .iter()
                .all(|(_, m)| !m.contains("[cosmic_taskbar::ratelimit]")),
            "{notices:?}"
        );
    }

    #[test]
    fn events_without_a_message_are_keyed_by_call_site() {
        let lines = lines_with_clock(|_| {
            for i in 0..20 {
                tracing::warn!(target: "wl", n = i);
            }
            for i in 0..20 {
                tracing::warn!(target: "wl", n = i);
            }
        });
        assert_eq!(on_target(&lines, "wl").len(), 2 * PER_MINUTE as usize);
    }

    #[test]
    fn the_same_message_on_two_targets_has_two_budgets() {
        let lines = lines_with_clock(|_| {
            for _ in 0..25 {
                tracing::error!(target: "a", "boom");
                tracing::error!(target: "b", "boom");
            }
        });
        assert_eq!(on_target(&lines, "a").len(), PER_MINUTE as usize);
        assert_eq!(on_target(&lines, "b").len(), PER_MINUTE as usize);
    }

    #[test]
    fn lines_from_the_log_crate_are_keyed_by_the_target_the_log_crate_gave_them() {
        let lines = lines_with_clock(|_| {
            // What `LogTracer` does with every record of the `log` crate (the Wayland flush error
            // of `calloop-wayland-source` comes this way): the event's own target is always "log".
            for target in ["calloop_wayland_source", "another_crate"] {
                for _ in 0..25 {
                    tracing_log::format_trace(
                        &tracing_log::log::Record::builder()
                            .level(tracing_log::log::Level::Error)
                            .target(target)
                            .args(format_args!("Error trying to flush the wayland display"))
                            .build(),
                    )
                    .expect("format_trace never fails");
                }
            }
        });
        // Two budgets, one per crate: were the key the event's own target, there would be one.
        assert_eq!(
            on_target(&lines, "log").len(),
            2 * PER_MINUTE as usize,
            "{lines:?}"
        );
    }
}
