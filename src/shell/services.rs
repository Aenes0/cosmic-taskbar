// SPDX-License-Identifier: GPL-3.0-only

//! The shell's background services, each under the supervisor: a panic or a lost bus name restarts
//! that service after a back-off and nothing else. They end together with the shell.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock, Mutex, RwLock};

use tokio::sync::{Notify, watch};

use super::supervisor::{self, Handle, Policy, Stop};
use super::{apps, capture, pinned, state, windows};

/// The supervised services' handles, kept for as long as the shell runs.
#[derive(Default)]
pub struct Services {
    handles: Vec<Handle>,
}

impl Services {
    /// Takes a service that is already running under the supervisor.
    pub fn add(&mut self, handle: Handle) {
        self.handles.push(handle);
    }

    /// Each service's name and how many times it was started again (the shell's own measurement
    /// sums them).
    pub fn restarts(&self) -> Vec<(&'static str, u32)> {
        self.handles
            .iter()
            .map(|handle| (handle.name(), handle.restarts()))
            .collect()
    }
}

impl Drop for Services {
    /// Every service is asked to end: the notifications' and the clipboard's history is written
    /// down only when their stores go away, so a clean exit keeps what was still waiting.
    fn drop(&mut self) {
        for handle in &self.handles {
            handle.stop();
        }
    }
}

/// Which windows' pictures arrived and have not been told to the UI yet. A set, so a window that
/// is captured twice before the UI looks is one message; the `Notify` wakes the one waiter.
pub struct ThumbNotes {
    pending: Mutex<HashSet<String>>,
    wake: Notify,
}

impl ThumbNotes {
    fn new() -> Self {
        Self {
            pending: Mutex::new(HashSet::new()),
            wake: Notify::new(),
        }
    }

    /// `window` has a new picture.
    pub fn note(&self, window: &str) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(window.to_owned());
        // A permit is kept when nobody waits: a note is never lost.
        self.wake.notify_one();
    }

    /// Everything noted since the last call.
    pub fn drain(&self) -> Vec<String> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *pending).into_iter().collect()
    }

    /// Returns after a `note` (at once when one is waiting).
    pub async fn noted(&self) {
        self.wake.notified().await;
    }
}

static THUMB_NOTES: LazyLock<ThumbNotes> = LazyLock::new(ThumbNotes::new);

/// The notes the windows' service makes and the shell's subscription reads.
pub fn thumb_notes() -> &'static ThumbNotes {
    &THUMB_NOTES
}

/// One answer of the capture worker. The window leaves the scheduler's "in flight" set whatever
/// the answer is, or it would never be asked for again; the picture is kept only when the
/// scheduler still shows that window (a hidden preview wants none, and a stale picture must not
/// come back), and `announce` is called only when the store took a new picture.
pub fn on_thumb(
    capture: &Mutex<capture::Scheduler<String>>,
    thumbs: &RwLock<capture::ThumbStore>,
    window: String,
    image: Option<image::RgbaImage>,
    announce: impl FnOnce(&str),
) {
    let keep = {
        let mut scheduler = capture.lock().unwrap_or_else(|e| e.into_inner());
        let generation = scheduler.generation();
        scheduler.done(&window, generation)
    };
    let Some(image) = image.filter(|_| keep) else {
        return;
    };
    let (w, h) = image.dimensions();
    let stored =
        thumbs
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .put(&window, w, h, image.into_raw());
    if stored {
        announce(&window);
    }
}

/// The shell's state, created once (`state::init`), and the services that feed it: "windows",
/// "apps" and "pinned".
fn start_shared(services: &mut Services) {
    let (windows_tx, windows_rx) = watch::channel(Arc::new(windows::Snapshot::default()));
    let (apps_tx, apps_rx) = watch::channel(apps::AppIndex::default());
    let (pinned_tx, pinned_rx) = watch::channel(pinned::Pinned::default());
    let (pin_edits_tx, pin_edits_rx) = std::sync::mpsc::channel();
    let win_cmds = windows::CmdTx::default();
    let thumbs = Arc::new(RwLock::new(capture::ThumbStore::new()));
    let scheduler = Arc::new(Mutex::new(capture::Scheduler::<String>::new()));

    state::init(state::Shared {
        windows: windows_rx,
        win_cmds: win_cmds.clone(),
        thumbs: thumbs.clone(),
        capture: scheduler.clone(),
        apps: apps_rx,
        pinned: pinned_rx,
        pin_edits: pin_edits_tx,
    });

    // The original sender stays in the closure, so the receivers never close between runs.
    services.add(supervisor::spawn(
        "windows",
        Policy::default(),
        move |stop: Stop| {
            let (thumbs, scheduler) = (thumbs.clone(), scheduler.clone());
            let thumb = move |window: String, image: Option<image::RgbaImage>| {
                on_thumb(&scheduler, &thumbs, window, image, |id| {
                    thumb_notes().note(id)
                });
            };
            windows::service(stop, windows_tx.clone(), win_cmds.clone(), thumb)
        },
    ));
    // The original sender stays in the closure here too.
    services.add(supervisor::spawn(
        "apps",
        Policy::default(),
        move |stop: Stop| apps::service(stop, apps_tx.clone()),
    ));
    // The pin edits' receiver outlives every run of the service (the supervisor runs it again
    // after a failure), so it waits in a mutex and the service borrows it.
    let pin_edits = Arc::new(Mutex::new(pin_edits_rx));
    services.add(supervisor::spawn(
        "pinned",
        Policy::default(),
        move |stop: Stop| {
            let edits = pin_edits.lock().unwrap_or_else(|e| e.into_inner());
            pinned::service(stop, pinned_tx.clone(), &edits)
        },
    ));
}

/// Every background service of the shell, each under the supervisor: "clipboard",
/// "notifications", "logi", "windows", "apps", "pinned", "janitor" and "selfmeasure"; later tasks add theirs to this one function.
pub fn start_all() -> Services {
    let mut services = Services::default();
    start_shared(&mut services);
    services.add(supervisor::spawn(
        "janitor",
        Policy::default(),
        super::janitor::service,
    ));
    services.add(supervisor::spawn(
        "clipboard",
        Policy::default(),
        crate::central::clipboard::service::run,
    ));
    services.add(supervisor::spawn(
        "notifications",
        Policy::default(),
        crate::central::notifications::service::run,
    ));
    services.add(supervisor::spawn(
        "logi",
        Policy::default(),
        crate::logi::run_supervised,
    ));
    services.add(supervisor::spawn(
        "selfmeasure",
        Policy::default(),
        super::selfmeasure::service,
    ));
    super::feed::sensors::start(&mut services);
    super::feed::central::start(&mut services);
    services
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::supervisor::{self, Policy, Stop};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, Instant};

    /// Polls `condition` until it holds or `within` passes: a fixed sleep is flaky under load.
    fn eventually(within: Duration, condition: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + within;
        loop {
            if condition() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn quick() -> Policy {
        Policy {
            min: Duration::from_millis(10),
            max: Duration::from_millis(100),
            reset_after: Duration::from_secs(60),
        }
    }

    fn picture(shade: u8) -> image::RgbaImage {
        image::RgbaImage::from_pixel(2, 2, image::Rgba([shade, 0, 0, 255]))
    }

    /// A scheduler that has handed out `ids` (in flight and shown), with an empty store.
    fn shown(
        ids: &[&str],
    ) -> (
        Mutex<capture::Scheduler<String>>,
        RwLock<capture::ThumbStore>,
    ) {
        let mut scheduler = capture::Scheduler::<String>::new();
        let ids: Vec<String> = ids.iter().map(|id| (*id).to_owned()).collect();
        assert_eq!(scheduler.show(&ids, Instant::now()), ids);
        (
            Mutex::new(scheduler),
            RwLock::new(capture::ThumbStore::new()),
        )
    }

    /// Whether the scheduler would hand `id` out again, a long time from now: it does so only when
    /// the window is no longer in flight.
    fn free_to_capture(scheduler: &Mutex<capture::Scheduler<String>>, id: &str) -> bool {
        let later = Instant::now() + Duration::from_secs(3600);
        scheduler.lock().unwrap().show(&[id.to_owned()], later) == [id.to_owned()]
    }

    #[test]
    fn a_picture_is_stored_and_announced_once_and_the_window_is_no_longer_in_flight() {
        let (scheduler, thumbs) = shown(&["w1"]);
        let announced = Mutex::new(Vec::new());
        on_thumb(&scheduler, &thumbs, "w1".into(), Some(picture(10)), |id| {
            announced.lock().unwrap().push(id.to_owned());
        });
        assert_eq!(*announced.lock().unwrap(), ["w1"]);
        assert!(thumbs.read().unwrap().get("w1").is_some());
        assert!(
            free_to_capture(&scheduler, "w1"),
            "the window stayed in flight"
        );
    }

    #[test]
    fn the_same_picture_again_is_kept_but_not_announced() {
        let (scheduler, thumbs) = shown(&["w1"]);
        let announced = Mutex::new(0);
        for _ in 0..2 {
            on_thumb(&scheduler, &thumbs, "w1".into(), Some(picture(10)), |_| {
                *announced.lock().unwrap() += 1;
            });
        }
        assert_eq!(*announced.lock().unwrap(), 1, "the store had it already");
        assert!(thumbs.read().unwrap().get("w1").is_some());
    }

    #[test]
    fn a_picture_that_arrives_after_the_window_was_hidden_is_dropped_and_the_window_freed() {
        let (scheduler, thumbs) = shown(&["w1"]);
        scheduler.lock().unwrap().hide();
        let announced = Mutex::new(0);
        on_thumb(&scheduler, &thumbs, "w1".into(), Some(picture(10)), |_| {
            *announced.lock().unwrap() += 1;
        });
        assert_eq!(*announced.lock().unwrap(), 0);
        assert!(
            thumbs.read().unwrap().get("w1").is_none(),
            "a stale picture was kept"
        );
        assert!(
            free_to_capture(&scheduler, "w1"),
            "the window stayed in flight"
        );
    }

    #[test]
    fn a_failed_capture_only_frees_the_window() {
        let (scheduler, thumbs) = shown(&["w1"]);
        let announced = Mutex::new(0);
        on_thumb(&scheduler, &thumbs, "w1".into(), None, |_| {
            *announced.lock().unwrap() += 1
        });
        assert_eq!(*announced.lock().unwrap(), 0);
        assert!(thumbs.read().unwrap().get("w1").is_none());
        assert!(
            free_to_capture(&scheduler, "w1"),
            "the window stayed in flight"
        );
    }

    #[test]
    fn a_poisoned_lock_does_not_stop_the_pictures() {
        let (scheduler, thumbs) = shown(&["w1"]);
        let scheduler = Arc::new(scheduler);
        let poisoner = scheduler.clone();
        let _ = std::thread::spawn(move || {
            let _held = poisoner.lock().unwrap();
            panic!("poisoned on purpose");
        })
        .join();
        let announced = Mutex::new(0);
        on_thumb(&scheduler, &thumbs, "w1".into(), Some(picture(1)), |_| {
            *announced.lock().unwrap() += 1
        });
        assert_eq!(*announced.lock().unwrap(), 1);
    }

    #[test]
    fn notes_are_coalesced_and_never_lost() {
        let notes = ThumbNotes::new();
        notes.note("w1");
        notes.note("w1");
        notes.note("w2");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        // A note made before anyone waits still wakes the waiter.
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(2), notes.noted())
                .await
                .expect("the note was lost");
        });
        let mut drained = notes.drain();
        drained.sort();
        assert_eq!(drained, ["w1", "w2"]);
        assert!(notes.drain().is_empty());
    }

    #[test]
    fn losing_a_bus_name_restarts_the_service_and_nothing_else() {
        let mut services = Services::default();

        // A service that loses its bus name twice, then holds it until it is stopped.
        let runs = Arc::new(AtomicU32::new(0));
        let counted = runs.clone();
        services.add(supervisor::spawn(
            "name-loser",
            quick(),
            move |stop: Stop| {
                if counted.fetch_add(1, Ordering::SeqCst) < 2 {
                    return Err("name lost".to_owned());
                }
                while !stop.requested() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(())
            },
        ));

        // Another service, in the same registry, that only has to run once.
        let steady_runs = Arc::new(AtomicU32::new(0));
        let steady_counted = steady_runs.clone();
        services.add(supervisor::spawn("steady", quick(), move |stop: Stop| {
            steady_counted.fetch_add(1, Ordering::SeqCst);
            while !stop.requested() {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        }));

        assert!(
            eventually(Duration::from_secs(2), || {
                services.restarts().contains(&("name-loser", 2))
            }),
            "the failing service did not come back twice: {:?}",
            services.restarts()
        );
        // Past the time it would take a wrongly restarted service to run again.
        std::thread::sleep(Duration::from_millis(200));

        let restarts = services.restarts();
        assert!(restarts.contains(&("name-loser", 2)), "{restarts:?}");
        assert!(restarts.contains(&("steady", 0)), "{restarts:?}");
        assert_eq!(runs.load(Ordering::SeqCst), 3, "twice lost, once held");
        assert_eq!(
            steady_runs.load(Ordering::SeqCst),
            1,
            "the other service must not notice"
        );
    }

    #[test]
    fn dropping_the_registry_stops_every_service() {
        let mut services = Services::default();
        let ended = Arc::new(AtomicU32::new(0));
        for name in ["a", "b"] {
            let ended = ended.clone();
            services.add(supervisor::spawn(name, quick(), move |stop: Stop| {
                while !stop.requested() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                ended.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }));
        }
        assert_eq!(services.restarts().len(), 2);
        drop(services);
        assert!(
            eventually(Duration::from_secs(2), || ended.load(Ordering::SeqCst) == 2),
            "both services must be asked to stop"
        );
    }
}
