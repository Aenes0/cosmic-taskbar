// SPDX-License-Identifier: GPL-3.0-only

//! The log every part starts with: to stderr (the journal, under the panel or
//! a unit), filtered by `RUST_LOG` or a default, with chatty per-frame targets
//! kept at `warn` whatever `RUST_LOG` says.

use crate::shared::ratelimit::RateLimit;
use crate::shell::wl_health;
use tracing_log::NormalizeEvent;
use tracing_subscriber::{
    EnvFilter, fmt::MakeWriter, layer::SubscriberExt, util::SubscriberInitExt,
};

/// The filter: `rust_log` if it parses, else `default`; then every target of
/// `quiet` at `warn` at most.
pub fn env_filter(rust_log: Option<&str>, default: &str, quiet: &[&str]) -> EnvFilter {
    let base = rust_log
        .filter(|s| !s.trim().is_empty())
        .and_then(|s| EnvFilter::try_new(s).ok())
        .unwrap_or_else(|| EnvFilter::new(default));
    quiet
        .iter()
        .filter_map(|target| format!("{target}=warn").parse().ok())
        .fold(base, |filter, directive| filter.add_directive(directive))
}

/// Takes the `message` field of an event.
#[derive(Default)]
struct Message(String);

impl tracing::field::Visit for Message {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.0 = value.to_owned();
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

/// Calls `on_fatal` with the message of an event that says the main Wayland connection is dead
/// (see [`wl_health::is_fatal`]); every other event is left alone.
struct WaylandFatal<F>(F);

impl<S, F> tracing_subscriber::Layer<S> for WaylandFatal<F>
where
    S: tracing::Subscriber,
    F: Fn(&str) + Send + Sync + 'static,
{
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        // An event of the `log` crate carries the target "log": the real one is in the
        // normalized metadata.
        let normalized = event.normalized_metadata();
        let metadata = normalized.as_ref().unwrap_or_else(|| event.metadata());
        // Target and level first: the message is only formatted for the one target that can be
        // fatal, so the common event pays for two comparisons.
        if metadata.target() != wl_health::SCTK_TARGET || *metadata.level() != tracing::Level::ERROR
        {
            return;
        }
        let mut message = Message::default();
        event.record(&mut message);
        if wl_health::is_fatal(metadata.target(), *metadata.level(), &message.0) {
            (self.0)(&message.0);
        }
    }
}

/// The subscriber every part logs through: the level filter, the dead-connection check, the
/// writer, then the rate limit. The filter comes first so a line that is not going to be written
/// does not spend the budget of its message; the rate limit is the outermost layer, as it needs
/// to be to refuse an event for all the layers below it. The dead-connection check sits between
/// the filter and the writer: the rate limit never refuses the first event of a message, so the
/// check always sees the first error, and it runs before the writer (a layer's `on_event` runs
/// after those of the layers inside it) so that `on_fatal` can end the process without the
/// writer adding a line of its own.
fn subscriber<W, F>(
    filter: EnvFilter,
    rate_limit: RateLimit,
    writer: W,
    on_fatal: F,
) -> impl tracing::Subscriber + Send + Sync
where
    W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
    F: Fn(&str) + Send + Sync + 'static,
{
    tracing_subscriber::registry()
        .with(filter)
        .with(WaylandFatal(on_fatal))
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(writer)
                .log_internal_errors(false),
        )
        .with(rate_limit)
}

/// Starts the log for this process. A write that fails is dropped: told on
/// stderr, if that is what failed, it would abort the program. A line that repeats more than
/// ten times a minute is cut off (see `ratelimit`), the `log` crate's lines included. The error
/// of a dead Wayland connection ends the process on the spot (see `wl_health`).
pub fn init(default: &str, quiet: &[&str]) {
    let rust_log = std::env::var("RUST_LOG").ok();
    subscriber(
        env_filter(rust_log.as_deref(), default, quiet),
        RateLimit::new(),
        std::io::stderr,
        |message| wl_health::connection_failed(message),
    )
    .init();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tracing_subscriber::layer::SubscriberExt;

    struct Counter(Arc<AtomicUsize>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Counter {
        fn on_event(&self, _: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn count(filter: EnvFilter, emit: impl FnOnce()) -> usize {
        let n = Arc::new(AtomicUsize::new(0));
        let subscriber = tracing_subscriber::registry()
            .with(filter)
            .with(Counter(n.clone()));
        tracing::subscriber::with_default(subscriber, emit);
        n.load(Ordering::SeqCst)
    }

    #[test]
    fn without_rust_log_the_default_applies() {
        let n = count(env_filter(None, "warn,mine=info", &[]), || {
            tracing::info!(target: "mine", "counted");
            tracing::debug!(target: "mine", "not counted");
            tracing::info!(target: "other", "not counted");
            tracing::warn!(target: "other", "counted");
        });
        assert_eq!(n, 2);
    }

    #[test]
    fn quiet_targets_stay_at_warn_even_with_rust_log_debug() {
        let n = count(
            env_filter(Some("debug"), "warn", &["noisy", "sctk"]),
            || {
                tracing::debug!(target: "noisy", "not counted");
                tracing::info!(target: "sctk", "not counted");
                tracing::warn!(target: "noisy", "counted");
                tracing::debug!(target: "mine", "counted");
            },
        );
        assert_eq!(n, 2);
    }

    #[test]
    fn a_rust_log_that_does_not_parse_falls_back_to_the_default() {
        let n = count(
            env_filter(Some("=+=nonsense[["), "warn,mine=info", &[]),
            || {
                tracing::info!(target: "mine", "counted");
                tracing::info!(target: "other", "not counted");
            },
        );
        assert_eq!(n, 1);
    }

    #[test]
    fn the_start_menu_default_still_drops_usvg_warnings() {
        let n = count(
            env_filter(None, "warn,cosmic_taskbar=info,usvg=error", &[]),
            || {
                tracing::warn!(target: "usvg::parser::svgtree", "not counted");
                tracing::error!(target: "usvg::parser::svgtree", "counted");
                tracing::warn!(target: "cosmic_taskbar::start", "counted");
            },
        );
        assert_eq!(n, 2);
    }

    /// What reaches the writer when `emit` runs under the subscriber `init` builds, with the
    /// clock stopped: a counter placed after the real layers sees only what they let through.
    fn count_through_init_stack(filter: EnvFilter, emit: impl FnOnce()) -> usize {
        let n = Arc::new(AtomicUsize::new(0));
        let now = std::time::Instant::now();
        let rate_limit = RateLimit::with_clock(Box::new(move || now));
        let subscriber =
            subscriber(filter, rate_limit, std::io::sink, |_: &str| {}).with(Counter(n.clone()));
        tracing::subscriber::with_default(subscriber, emit);
        n.load(Ordering::SeqCst)
    }

    #[test]
    fn a_thousand_identical_errors_log_ten_lines() {
        let n = count_through_init_stack(env_filter(None, "warn", &[]), || {
            for _ in 0..1_000 {
                tracing::error!(target: "wl", "Error trying to flush the wayland display");
            }
        });
        assert_eq!(n, 10);
    }

    const SCTK_IO: &str =
        "SCTK dispatch error: underlying IO error: Invalid argument (os error 22)";
    const SCTK_PIPE: &str = "SCTK dispatch error: underlying IO error: Broken pipe (os error 32)";

    type Seen = Arc<std::sync::Mutex<Vec<String>>>;

    /// The messages `on_fatal` got when `emit` ran under the subscriber `init` builds, with the
    /// clock stopped and the writer thrown away.
    fn fatal_through_init_stack(filter: EnvFilter, emit: impl FnOnce()) -> Vec<String> {
        let seen = Seen::default();
        let sink = seen.clone();
        let now = std::time::Instant::now();
        let rate_limit = RateLimit::with_clock(Box::new(move || now));
        let subscriber = subscriber(filter, rate_limit, std::io::sink, move |message: &str| {
            sink.lock().unwrap().push(message.to_owned());
        });
        tracing::subscriber::with_default(subscriber, emit);
        let seen = seen.lock().unwrap().clone();
        seen
    }

    #[test]
    fn a_log_crate_error_of_the_sctk_target_is_fatal() {
        let seen = fatal_through_init_stack(env_filter(None, "warn", &[]), || {
            tracing_log::format_trace(
                &tracing_log::log::Record::builder()
                    .args(format_args!("{SCTK_IO}"))
                    .level(tracing_log::log::Level::Error)
                    .target(wl_health::SCTK_TARGET)
                    .build(),
            )
            .unwrap();
        });
        assert_eq!(seen, vec![SCTK_IO.to_owned()]);
    }

    #[test]
    fn a_tracing_error_of_the_sctk_target_is_fatal() {
        let seen = fatal_through_init_stack(env_filter(None, "warn", &[]), || {
            tracing::error!(
                target: "iced_winit::platform_specific::wayland::event_loop",
                "SCTK dispatch error: underlying IO error: Broken pipe (os error 32)"
            );
        });
        assert_eq!(seen, vec![SCTK_PIPE.to_owned()]);
    }

    #[test]
    fn a_warning_or_an_error_of_another_target_is_not_fatal() {
        let seen = fatal_through_init_stack(env_filter(None, "warn", &[]), || {
            tracing::warn!(target: "iced_winit::platform_specific::wayland::event_loop", "{SCTK_PIPE}");
            tracing::error!(target: "cosmic_taskbar::shell::app", "{SCTK_PIPE}");
            tracing::error!(
                target: "iced_winit::platform_specific::wayland::event_loop",
                "SCTK failed to send Control::AboutToWait. x"
            );
            tracing_log::format_trace(
                &tracing_log::log::Record::builder()
                    .args(format_args!("{SCTK_PIPE}"))
                    .level(tracing_log::log::Level::Error)
                    .target("cosmic_taskbar::shell::app")
                    .build(),
            )
            .unwrap();
        });
        assert!(seen.is_empty(), "{seen:?}");
    }

    #[test]
    fn the_rate_limit_does_not_hide_the_first_fatal_error() {
        let seen = fatal_through_init_stack(env_filter(None, "warn", &[]), || {
            for _ in 0..1_000 {
                tracing::error!(target: "iced_winit::platform_specific::wayland::event_loop", "{SCTK_IO}");
            }
        });
        assert!(!seen.is_empty());
        assert_eq!(seen[0], SCTK_IO);
    }

    #[test]
    fn a_level_the_filter_turns_down_does_not_spend_the_budget() {
        let n = count_through_init_stack(env_filter(None, "warn", &[]), || {
            // Same target and text as the warnings below: if the rate limit ran before the
            // filter, these would use up the ten and no warning would get through.
            for _ in 0..50 {
                tracing::debug!(target: "wl", "same text");
            }
            for _ in 0..10 {
                tracing::warn!(target: "wl", "same text");
            }
        });
        assert_eq!(n, 10);
    }
}
