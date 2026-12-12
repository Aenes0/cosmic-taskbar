//! Supervision of the shell's background services: a panic is caught and the service is started
//! again after an exponential back-off, so one failing service never takes the process down.

use std::cell::Cell;
use std::panic::{AssertUnwindSafe, UnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// How often a back-off wait looks at the stop flag.
const WAIT_SLICE: Duration = Duration::from_millis(25);
/// How often `Stop::wait` looks at the stop flag.
const STOP_POLL: Duration = Duration::from_millis(250);

thread_local! {
    /// Set on the threads `spawn` creates: a panic there is caught, so it must not end the process.
    static SUPERVISED: Cell<bool> = const { Cell::new(false) };
}

/// Restart timing of a supervised service.
pub struct Policy {
    pub min: Duration,
    pub max: Duration,
    pub reset_after: Duration,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            min: Duration::from_millis(250),
            max: Duration::from_secs(30),
            reset_after: Duration::from_secs(60),
        }
    }
}

/// `min * 2^(failures-1)`, capped at `max`; 0 failures → `Duration::ZERO`.
pub fn backoff(policy: &Policy, consecutive_failures: u32) -> Duration {
    if consecutive_failures == 0 {
        return Duration::ZERO;
    }
    // 2^31 already exceeds any sane cap; clamping the exponent keeps the shift and the product defined.
    let factor = 1u32 << (consecutive_failures - 1).min(31);
    policy.min.saturating_mul(factor).min(policy.max)
}

/// How one run of a service ended.
#[derive(Debug, PartialEq)]
pub enum Exit {
    Finished,
    Failed(String),
    Panicked(String),
}

impl Exit {
    /// Human-readable reason, for the restart log line.
    fn describe(&self) -> String {
        match self {
            Exit::Finished => "returned".to_string(),
            Exit::Failed(why) => format!("failed: {why}"),
            Exit::Panicked(why) => format!("panicked: {why}"),
        }
    }
}

/// Runs `service` once, turning a panic into `Exit::Panicked` with the panic message.
pub fn run_once(service: impl FnOnce() -> Result<(), String> + UnwindSafe) -> Exit {
    match catch_unwind(service) {
        Ok(Ok(())) => Exit::Finished,
        Ok(Err(why)) => Exit::Failed(why),
        Err(payload) => Exit::Panicked(panic_message(payload.as_ref())),
    }
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

/// Cooperative stop signal shared with a supervised service.
#[derive(Clone, Default)]
pub struct Stop(Arc<AtomicBool>);

impl Stop {
    pub fn requested(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// Resolves once a stop was requested; polls every 250 ms.
    pub async fn wait(&self) {
        while !self.requested() {
            tokio::time::sleep(STOP_POLL).await;
        }
    }

    fn request(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

pub struct Handle {
    stop: Stop,
    restarts: Arc<AtomicU32>,
    name: &'static str,
    #[cfg(test)]
    thread: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Handle {
    /// Asks the service to end; it is not started again.
    pub fn stop(&self) {
        self.stop.request();
    }

    /// How many times the service was started again (runs - 1).
    pub fn restarts(&self) -> u32 {
        self.restarts.load(Ordering::SeqCst)
    }

    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Waits for the supervising thread to end (it ends once stopped).
    #[cfg(test)]
    fn join(&self) {
        let thread = self.thread.lock().ok().and_then(|mut slot| slot.take());
        if let Some(thread) = thread {
            let _ = thread.join();
        }
    }
}

/// A named thread that runs `service` again, after `backoff`, every time it returns or panics, until
/// stopped; a run longer than `reset_after` zeroes the failure count. Each restart logs name and reason.
pub fn spawn(
    name: &'static str,
    policy: Policy,
    service: impl Fn(Stop) -> Result<(), String> + Send + Sync + 'static,
) -> Handle {
    let stop = Stop::default();
    let restarts = Arc::new(AtomicU32::new(0));
    let (thread_stop, thread_restarts) = (stop.clone(), restarts.clone());
    let spawned = std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || supervise(name, &policy, &service, &thread_stop, &thread_restarts));
    let _thread = match spawned {
        Ok(thread) => Some(thread),
        Err(err) => {
            tracing::error!("cannot start the supervised thread {name}: {err}");
            None
        }
    };
    Handle {
        stop,
        restarts,
        name,
        #[cfg(test)]
        thread: std::sync::Mutex::new(_thread),
    }
}

/// Body of the supervising thread: run, wait, run again, until stopped.
fn supervise(
    name: &'static str,
    policy: &Policy,
    service: &(impl Fn(Stop) -> Result<(), String> + Send + Sync),
    stop: &Stop,
    restarts: &AtomicU32,
) {
    SUPERVISED.with(|supervised| supervised.set(true));
    let mut failures = 0u32;
    loop {
        let started = Instant::now();
        let exit = run_once(AssertUnwindSafe(|| service(stop.clone())));
        if stop.requested() {
            return;
        }
        if started.elapsed() >= policy.reset_after {
            failures = 0;
        }
        failures = failures.saturating_add(1);
        let wait = backoff(policy, failures);
        tracing::warn!("service {name} {}; restarting in {wait:?}", exit.describe());
        if !sleep_unless_stopped(stop, wait) {
            return;
        }
        restarts.fetch_add(1, Ordering::SeqCst);
    }
}

/// Sleeps `total` in short slices; `false` when a stop was requested before the time was up.
fn sleep_unless_stopped(stop: &Stop, total: Duration) -> bool {
    let deadline = Instant::now() + total;
    loop {
        if stop.requested() {
            return false;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        std::thread::sleep(left.min(WAIT_SLICE));
    }
}

/// Marks the calling thread as supervised (a panic there is handled by its owner, so the hook must not
/// abort the process). For threads a supervised service starts itself, which `spawn` doesn't create.
pub fn mark_supervised() {
    SUPERVISED.with(|s| s.set(true));
}

/// Whether a panic must end the process: yes, unless the panicking thread is a supervised one.
pub fn must_abort(supervised: bool) -> bool {
    !supervised
}

/// Default hook (prints where), then `std::process::abort()` when `must_abort`. Called first in `main`
/// for every mode: outside the shell no thread is supervised, so a panic still ends the process as today.
pub fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default_hook(info);
        if must_abort(SUPERVISED.with(Cell::get)) {
            std::process::abort();
        }
    }));
}

/// Puts the thread's previous `SUPERVISED` mark back when dropped (also while unwinding).
struct MarkGuard {
    previous: bool,
}

impl Drop for MarkGuard {
    fn drop(&mut self) {
        SUPERVISED.with(|s| s.set(self.previous));
    }
}

/// Runs `work` on the calling thread as a supervised one — a panic there is caught (the hook does not end
/// the process) and returned as `Err(message)`. The thread's previous mark is restored afterwards, so a
/// pool thread (tokio `spawn_blocking`) is not left marked.
pub fn contain<R>(work: impl FnOnce() -> R) -> Result<R, String> {
    // The hook runs before unwinding, so the mark is still set when the hook decides.
    let _restore = MarkGuard { previous: SUPERVISED.with(|s| s.replace(true)) };
    catch_unwind(AssertUnwindSafe(work)).map_err(|payload| panic_message(payload.as_ref()))
}

/// Test harness: runs `scenario` in a child copy of the test binary with the real panic hook installed
/// and says whether the child ended normally (an abort from the hook, or a failed assertion, is `false`).
/// `test_path` is the full test name (e.g. "shell::supervisor::tests::x"). In the child (env
/// `SUPERVISOR_HOOKED_CHILD` == test_path) it installs the hook, runs `scenario` and returns `true`.
#[cfg(test)]
pub(crate) fn survives_with_hook(test_path: &str, scenario: impl FnOnce()) -> bool {
    const CHILD_ENV: &str = "SUPERVISOR_HOOKED_CHILD";
    if std::env::var(CHILD_ENV).is_ok_and(|value| value == test_path) {
        install_panic_hook();
        scenario();
        return true;
    }
    let exe = std::env::current_exe().expect("the test binary has a path");
    let output = std::process::Command::new(exe)
        .args([test_path, "--exact", "--test-threads=1", "--nocapture"])
        .env(CHILD_ENV, test_path)
        .output()
        .expect("the child test binary starts");
    // A wrong `test_path` runs 0 tests and still exits 0: insist the child really ran the one test.
    output.status.success() && String::from_utf8_lossy(&output.stdout).contains("test result: ok. 1 passed")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;
    use std::time::Instant;

    #[test]
    fn a_marked_thread_is_supervised() {
        let marked = std::thread::spawn(|| {
            let before = SUPERVISED.with(Cell::get);
            mark_supervised();
            (before, SUPERVISED.with(Cell::get))
        })
        .join()
        .unwrap();
        assert_eq!(marked, (false, true));
        assert!(!SUPERVISED.with(Cell::get), "the calling test thread must stay unsupervised");
    }

    #[test]
    fn the_wait_doubles_up_to_the_cap() {
        let p = Policy::default();
        assert_eq!(backoff(&p, 0), Duration::ZERO);
        assert_eq!(backoff(&p, 1), Duration::from_millis(250));
        assert_eq!(backoff(&p, 3), Duration::from_secs(1));
        assert_eq!(backoff(&p, 40), Duration::from_secs(30));
    }

    #[test]
    fn a_panic_is_caught_and_named() {
        assert_eq!(run_once(|| Ok(())), Exit::Finished);
        assert_eq!(run_once(|| Err("no bus".into())), Exit::Failed("no bus".into()));
        assert!(matches!(run_once(|| panic!("boom")), Exit::Panicked(why) if why.contains("boom")));
    }

    #[test]
    fn a_service_that_keeps_falling_is_restarted_with_growing_waits_not_in_a_spin() {
        let runs = Arc::new(AtomicU32::new(0));
        let counter = runs.clone();
        let policy = Policy {
            min: Duration::from_millis(10),
            max: Duration::from_millis(40),
            reset_after: Duration::from_secs(60),
        };
        let handle = spawn("falling", policy, move |_stop| {
            counter.fetch_add(1, Ordering::SeqCst);
            panic!("always falls");
        });
        std::thread::sleep(Duration::from_millis(200));
        handle.stop();
        handle.join();
        let total = runs.load(Ordering::SeqCst);
        assert!((3..=8).contains(&total), "runs after 200 ms: {total}");
        assert_eq!(handle.restarts(), total - 1);
        assert_eq!(handle.name(), "falling");
    }

    #[test]
    fn stopping_ends_it_and_it_is_not_started_again() {
        let runs = Arc::new(AtomicU32::new(0));
        let counter = runs.clone();
        let policy = Policy {
            min: Duration::from_millis(10),
            max: Duration::from_millis(40),
            reset_after: Duration::from_secs(60),
        };
        let handle = spawn("stoppable", policy, move |stop| {
            counter.fetch_add(1, Ordering::SeqCst);
            while !stop.requested() {
                std::thread::sleep(Duration::from_millis(2));
            }
            Ok(())
        });
        std::thread::sleep(Duration::from_millis(30));
        let started = Instant::now();
        handle.stop();
        handle.join();
        assert!(started.elapsed() < Duration::from_millis(500), "stop must be prompt");
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(handle.restarts(), 0);
    }

    #[test]
    fn only_an_unsupervised_panic_ends_the_process() {
        assert!(must_abort(false));
        assert!(!must_abort(true));
    }

    #[test]
    fn contain_turns_a_panic_into_an_error_and_restores_the_mark() {
        let outcome = std::thread::spawn(|| {
            let before = SUPERVISED.with(Cell::get);
            let result = contain(|| {
                assert!(SUPERVISED.with(Cell::get), "the work must run marked as supervised");
                panic!("boom");
            });
            (before, result, SUPERVISED.with(Cell::get))
        })
        .join()
        .unwrap();
        let (before, result, after) = outcome;
        assert!(!before, "a fresh thread starts unmarked");
        assert!(matches!(&result, Err(message) if message.contains("boom")), "got {result:?}");
        assert!(!after, "the previous mark must be restored");
        assert_eq!(contain(|| 7), Ok(7));
    }

    #[test]
    fn with_the_hook_a_contained_panic_in_a_child_thread_keeps_the_process() {
        assert!(survives_with_hook(
            "shell::supervisor::tests::with_the_hook_a_contained_panic_in_a_child_thread_keeps_the_process",
            || {
                let joined = std::thread::spawn(|| contain(|| panic!("child"))).join();
                assert!(matches!(joined, Ok(Err(_))), "the panic must come back as an Err");
            }
        ));
    }

    #[test]
    fn with_the_hook_an_uncontained_panic_in_a_child_thread_ends_the_process() {
        assert!(!survives_with_hook(
            "shell::supervisor::tests::with_the_hook_an_uncontained_panic_in_a_child_thread_ends_the_process",
            || {
                let _ = std::thread::spawn(|| panic!("raw")).join();
            }
        ));
    }

    #[test]
    fn a_wrong_test_path_is_not_taken_as_survival() {
        assert!(!survives_with_hook("shell::supervisor::tests::no_such_test", || {}));
    }
}
