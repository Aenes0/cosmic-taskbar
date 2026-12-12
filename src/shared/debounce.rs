// SPDX-License-Identifier: GPL-3.0-only

//! A value kept in memory and written to disk in groups.
//!
//! The value in memory is the truth: `Debounced::set` never touches the disk.
//! One writer thread per value saves the newest one when it is due, `QUIET`
//! after the last change but never later than `AT_MOST` after the first one
//! not saved yet, so a burst of changes is one write and a steady stream still
//! reaches the disk. `flush` saves at once, and dropping flushes: a service
//! that stops loses nothing.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// How long a value stays unchanged before it is written.
pub const QUIET: Duration = Duration::from_millis(500);
/// The longest a change waits for the disk, however many follow it.
pub const AT_MOST: Duration = Duration::from_secs(5);

/// When a value changed at `changed` (the first change not saved yet at
/// `first`) is due on disk: `QUIET` after the last change, never later than
/// `AT_MOST` after the first.
pub fn due(first: Instant, changed: Instant) -> Instant {
    (changed + QUIET).min(first + AT_MOST)
}

/// The lock, whether or not a thread panicked holding it: what the callers
/// keep behind these locks is whole at every unlock.
pub fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The first and the last change not saved yet.
#[derive(Clone, Copy)]
struct Unsaved {
    first: Instant,
    changed: Instant,
}

struct State<T> {
    value: T,
    unsaved: Option<Unsaved>,
    /// The last save failed: it is tried again at the next `set` or `flush`,
    /// not in a loop.
    parked: bool,
    /// A save is under way, with the lock let go.
    saving: bool,
    flush_asked: u64,
    flush_done: u64,
    stop: bool,
    /// The writer thread is gone (it did not start, or a `save` panicked).
    dead: bool,
}

struct Shared<T> {
    state: Mutex<State<T>>,
    /// To the writer: something changed.
    wake: Condvar,
    /// To a `flush`: the writer finished a round.
    done: Condvar,
    writes: AtomicU64,
    /// Told after each write that went to disk.
    saved: Mutex<Option<SavedHook>>,
}

type SavedHook = Arc<dyn Fn() + Send + Sync>;

/// A value on disk through a writer thread: see the module.
pub struct Debounced<T> {
    shared: Arc<Shared<T>>,
    writer: Option<JoinHandle<()>>,
}

impl<T: Clone + Send + 'static> Debounced<T> {
    /// `initial` is taken as what is on disk already: nothing is written until
    /// the first `set`. `save` runs on the writer thread, and writes by
    /// tmp + rename for a reader never to see half of it.
    pub fn new(initial: T, save: impl Fn(&T) -> std::io::Result<()> + Send + 'static) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                value: initial,
                unsaved: None,
                parked: false,
                saving: false,
                flush_asked: 0,
                flush_done: 0,
                stop: false,
                dead: false,
            }),
            wake: Condvar::new(),
            done: Condvar::new(),
            writes: AtomicU64::new(0),
            saved: Mutex::new(None),
        });
        let writer = {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("debounced-writer".into())
                .spawn(move || write_loop(&shared, &save))
                .map_err(|err| tracing::warn!("the writer thread did not start: {err}"))
                .ok()
        };
        if writer.is_none() {
            locked(&shared.state).dead = true;
        }
        Debounced { shared, writer }
    }

    /// The value now.
    pub fn get(&self) -> T {
        locked(&self.shared.state).value.clone()
    }

    /// Changes the value, in memory only: the disk follows when it is due.
    pub fn set(&self, value: T) {
        let now = Instant::now();
        let mut state = locked(&self.shared.state);
        state.value = value;
        state.parked = false;
        let first = state.unsaved.map_or(now, |unsaved| unsaved.first);
        state.unsaved = Some(Unsaved { first, changed: now });
        drop(state);
        self.shared.wake.notify_all();
    }

    /// The value is what is on disk already (it was just read from there):
    /// nothing is written for it.
    pub fn adopt(&self, value: T) {
        let mut state = locked(&self.shared.state);
        state.value = value;
        state.unsaved = None;
        state.parked = false;
    }

    /// Saves now what is not saved yet, and comes back when it is done (or
    /// failed: that is logged, and tried again at the next `set` or `flush`).
    /// Dropping does it too; asking is for a caller that must know it is done.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn flush(&self) {
        let mut state = locked(&self.shared.state);
        if state.unsaved.is_none() && !state.saving {
            return;
        }
        state.flush_asked += 1;
        let ticket = state.flush_asked;
        self.shared.wake.notify_all();
        while state.flush_done < ticket && !state.dead {
            state = self.shared.done.wait(state).unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// `hook` is called, on the writer thread and outside the lock of the
    /// value, after each write that went to disk (a flush's and the drop's
    /// too), never after one that failed. One hook only: this one replaces the
    /// one before.
    pub fn on_saved(&self, hook: impl Fn() + Send + Sync + 'static) {
        *locked(&self.shared.saved) = Some(Arc::new(hook));
    }

    /// How many times the disk was written.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn writes(&self) -> u64 {
        self.shared.writes.load(Ordering::Relaxed)
    }
}

impl<T> Drop for Debounced<T> {
    fn drop(&mut self) {
        locked(&self.shared.state).stop = true;
        self.shared.wake.notify_all();
        if let Some(writer) = self.writer.take() {
            _ = writer.join();
        }
    }
}

/// Tells whoever waits that the writer is gone, whichever way it ends.
struct Gone<'a, T>(&'a Shared<T>);

impl<T> Drop for Gone<'_, T> {
    fn drop(&mut self) {
        locked(&self.0.state).dead = true;
        self.0.done.notify_all();
    }
}

fn write_loop<T: Clone>(shared: &Shared<T>, save: &dyn Fn(&T) -> std::io::Result<()>) {
    let _gone = Gone(shared);
    let mut state = locked(&shared.state);
    loop {
        let asked = state.flush_asked;
        let forced = asked > state.flush_done || state.stop;
        let now = Instant::now();
        match state.unsaved {
            Some(unsaved) if forced || (!state.parked && due(unsaved.first, unsaved.changed) <= now) => {
                let snapshot = state.value.clone();
                state.unsaved = None;
                state.saving = true;
                drop(state);
                // A panic in `save` is a failed write like an `io::Error`: the writer lives on.
                let result = crate::shell::supervisor::contain(|| save(&snapshot))
                    .unwrap_or_else(|why| Err(std::io::Error::other(format!("save panicked: {why}"))));
                if result.is_ok() {
                    // Counted and told before the lock is taken again: whoever
                    // flushed is let go after the hook has run.
                    shared.writes.fetch_add(1, Ordering::Relaxed);
                    let hook = locked(&shared.saved).clone();
                    if let Some(hook) = hook {
                        hook();
                    }
                }
                state = locked(&shared.state);
                state.saving = false;
                match result {
                    Ok(()) => {}
                    Err(err) => {
                        tracing::warn!("a value was not written to disk: {err}");
                        // Still unsaved, from the first change that was.
                        state.unsaved = Some(match state.unsaved {
                            Some(newer) => Unsaved { first: unsaved.first, changed: newer.changed },
                            None => unsaved,
                        });
                        state.parked = true;
                    }
                }
                if forced {
                    state.flush_done = asked;
                    shared.done.notify_all();
                }
                if state.stop {
                    return;
                }
            }
            _ => {
                if forced {
                    state.flush_done = asked;
                    shared.done.notify_all();
                }
                if state.stop {
                    return;
                }
                state = match state.unsaved {
                    Some(unsaved) if !state.parked => {
                        let wait = due(unsaved.first, unsaved.changed).saturating_duration_since(now);
                        shared.wake.wait_timeout(state, wait).unwrap_or_else(std::sync::PoisonError::into_inner).0
                    }
                    _ => shared.wake.wait(state).unwrap_or_else(std::sync::PoisonError::into_inner),
                };
            }
        }
    }
}

/// The live states of a kind, one per directory: the stores of a directory
/// in one process share one, and it goes away with the last of them.
pub struct Registry<S> {
    slots: Mutex<Vec<(PathBuf, Arc<S>)>>,
}

impl<S> Registry<S> {
    pub const fn new() -> Self {
        Registry { slots: Mutex::new(Vec::new()) }
    }

    /// Reads the live state of `dir`, if there is one; never starts one.
    pub fn with_live<R>(&self, dir: &Path, read: impl FnOnce(&S) -> R) -> Option<R> {
        let slots = locked(&self.slots);
        slots.iter().find(|(path, _)| path == dir).map(|(_, state)| read(state))
    }

    /// The live state of `dir`, born by `open` when there is none.
    pub fn join(&self, dir: &Path, open: impl FnOnce() -> S) -> Arc<S> {
        let mut slots = locked(&self.slots);
        if let Some((_, state)) = slots.iter().find(|(path, _)| path == dir) {
            return state.clone();
        }
        let state = Arc::new(open());
        slots.push((dir.to_owned(), state.clone()));
        state
    }

    /// A holder lets go. The last one takes the state out, and it is dropped
    /// (its writes flushed) before anyone can start another for `dir`: a new
    /// one never reads a file that is about to be written.
    pub fn leave(&self, dir: &Path, state: Arc<S>) {
        let mut slots = locked(&self.slots);
        // The registry's own, and this holder's.
        if Arc::strong_count(&state) == 2
            && let Some(index) = slots.iter().position(|(path, _)| path == dir)
        {
            drop(slots.swap_remove(index));
        }
        drop(state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("shared-debounce-{name}-{}", std::process::id()));
        _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Writes the number by tmp + rename, as a store does.
    fn saver(file: PathBuf) -> impl Fn(&u32) -> std::io::Result<()> + Send + 'static {
        move |value| {
            let tmp = file.with_extension("tmp");
            std::fs::write(&tmp, value.to_string())?;
            std::fs::rename(&tmp, &file)
        }
    }

    #[test]
    fn a_burst_of_changes_is_one_write() {
        let file = scratch("burst").join("value");
        let debounced = Debounced::new(0u32, saver(file.clone()));

        for i in 1..=100 {
            debounced.set(i);
            std::thread::sleep(Duration::from_micros(500));
        }
        std::thread::sleep(Duration::from_millis(700));

        assert_eq!(debounced.writes(), 1);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "100");
        assert_eq!(debounced.get(), 100);
    }

    #[test]
    fn a_steady_stream_still_reaches_the_disk() {
        let first = Instant::now();
        assert_eq!(due(first, first + Duration::from_secs(10)), first + AT_MOST);
        // A quiet value is due QUIET after its change.
        assert_eq!(due(first, first), first + QUIET);
        assert_eq!(due(first, first + Duration::from_secs(1)), first + Duration::from_secs(1) + QUIET);
    }

    #[test]
    fn flush_saves_now() {
        let file = scratch("flush").join("value");
        let debounced = Debounced::new(0u32, saver(file.clone()));
        debounced.set(7);
        assert!(!file.exists());

        debounced.flush();

        assert_eq!(std::fs::read_to_string(&file).unwrap(), "7");
        assert_eq!(debounced.writes(), 1);
        // Nothing left to save.
        debounced.flush();
        assert_eq!(debounced.writes(), 1);
    }

    #[test]
    fn set_does_not_read_the_disk() {
        let file = scratch("no-read").join("value");
        let debounced = Debounced::new(0u32, saver(file.clone()));
        debounced.set(1);
        std::fs::write(&file, "from outside").unwrap();
        std::fs::remove_file(&file).unwrap();

        debounced.set(2);

        assert_eq!(debounced.get(), 2);
        assert!(!file.exists());
        assert_eq!(debounced.writes(), 0);
    }

    #[test]
    fn dropping_flushes() {
        let file = scratch("drop").join("value");
        let debounced = Debounced::new(0u32, saver(file.clone()));
        debounced.set(9);

        drop(debounced);

        assert_eq!(std::fs::read_to_string(&file).unwrap(), "9");
    }

    #[test]
    fn a_failed_save_stays_unsaved_and_is_tried_again_at_the_next_flush() {
        let file = scratch("fails").join("value");
        let failing = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let save = {
            let (file, failing) = (file.clone(), failing.clone());
            move |value: &u32| {
                if failing.load(Ordering::Relaxed) {
                    return Err(std::io::Error::other("disk full"));
                }
                std::fs::write(&file, value.to_string())
            }
        };
        let debounced = Debounced::new(0u32, save);
        debounced.set(3);

        debounced.flush();
        assert_eq!(debounced.writes(), 0);
        // No loop: it is left alone until something asks.
        std::thread::sleep(Duration::from_millis(700));
        assert_eq!(debounced.writes(), 0);

        failing.store(false, Ordering::Relaxed);
        debounced.flush();

        assert_eq!(debounced.writes(), 1);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "3");
    }

    #[test]
    fn adopt_takes_a_value_as_saved() {
        let file = scratch("adopt").join("value");
        let debounced = Debounced::new(0u32, saver(file.clone()));

        debounced.adopt(5);
        debounced.flush();

        assert_eq!(debounced.get(), 5);
        assert_eq!(debounced.writes(), 0);
        assert!(!file.exists());
    }

    #[test]
    fn the_last_holder_takes_the_state_out_and_flushes_it() {
        let file = scratch("registry").join("value");
        let registry: Registry<Debounced<u32>> = Registry::new();
        let dir = Path::new("/somewhere");
        let a = registry.join(dir, || Debounced::new(0, saver(file.clone())));
        let b = registry.join(dir, || unreachable!("one is alive"));
        assert!(Arc::ptr_eq(&a, &b));
        a.set(4);

        registry.leave(dir, a);
        assert_eq!(registry.with_live(dir, |d| d.get()), Some(4));
        assert!(!file.exists());
        registry.leave(dir, b);

        assert_eq!(registry.with_live(dir, |d| d.get()), None);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "4");
    }

    #[test]
    fn the_saved_hook_runs_after_each_write_that_went_to_disk() {
        let file = scratch("hook").join("value");
        let failing = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let save = {
            let (file, failing) = (file.clone(), failing.clone());
            move |value: &u32| {
                if failing.load(Ordering::Relaxed) {
                    return Err(std::io::Error::other("disk full"));
                }
                std::fs::write(&file, value.to_string())
            }
        };
        let debounced = Debounced::new(0u32, save);
        // What the file said each time the hook ran.
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let hook = |tag: &'static str| {
            let (seen, file) = (seen.clone(), file.clone());
            move || {
                let text = std::fs::read_to_string(&file).unwrap_or_default();
                seen.lock().unwrap().push(format!("{tag}{text}"));
            }
        };
        debounced.on_saved(hook("first:"));

        // A burst: one write, one call, and the file already has the last value.
        for i in 1..=50 {
            debounced.set(i);
        }
        std::thread::sleep(Duration::from_millis(700));
        assert_eq!(*seen.lock().unwrap(), ["first:50"]);

        // A save that fails does not call it.
        failing.store(true, Ordering::Relaxed);
        debounced.set(51);
        debounced.flush();
        assert_eq!(seen.lock().unwrap().len(), 1);

        // Another hook replaces the first one, and flush counts too.
        debounced.on_saved(hook("second:"));
        failing.store(false, Ordering::Relaxed);
        debounced.flush();
        assert_eq!(*seen.lock().unwrap(), ["first:50", "second:51"]);

        // And so does the drop.
        debounced.set(52);
        drop(debounced);
        assert_eq!(*seen.lock().unwrap(), ["first:50", "second:51", "second:52"]);
    }

    /// A `save` that panics on the writer thread (under the real hook, which ends the process for an
    /// unsupervised thread) counts as a failed write: the writer lives on and `flush` comes back.
    #[test]
    fn a_save_that_panics_is_a_failed_write_and_the_writer_lives_on() {
        assert!(crate::shell::supervisor::survives_with_hook(
            "shared::debounce::tests::a_save_that_panics_is_a_failed_write_and_the_writer_lives_on",
            || {
                let file = scratch("panics").join("value");
                let calls = Arc::new(AtomicU64::new(0));
                let save = {
                    let (file, calls) = (file.clone(), calls.clone());
                    move |value: &u32| {
                        if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                            panic!("save blew up");
                        }
                        std::fs::write(&file, value.to_string())
                    }
                };
                let debounced = Debounced::new(0u32, save);
                debounced.set(8);

                // The panicking save is a failure: flush returns, nothing reached the disk.
                debounced.flush();
                assert_eq!(debounced.writes(), 0);
                assert!(!file.exists());
                assert!(!locked(&debounced.shared.state).dead, "the writer must still be alive");

                // The writer saves the next time it is asked, with the value that was never written.
                debounced.flush();
                assert_eq!(debounced.writes(), 1);
                assert_eq!(std::fs::read_to_string(&file).unwrap(), "8");
                assert_eq!(calls.load(Ordering::SeqCst), 2);
            },
        ));
    }
}
