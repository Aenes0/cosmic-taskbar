// SPDX-License-Identifier: GPL-3.0-only

//! The shell's one sampler of the system's sensors: the supervised service "sensors". It reads
//! /proc, /sys and the GPU's driver on a thread of its own, as often as somebody looks (the
//! monitor's panel, hosted in the shell, or an applet on a bar subscribed to `Topic::Sensors`),
//! keeps the last reading for the hosted monitor (`latest`) and publishes it to the subscribers.
//! The applets no longer read anything: they show what arrives.
//!
//! What to read at each wake is decided per component, by the monitor's own settings, as the
//! applet used to: each component at its own interval, the drives only while the panel shows, the
//! processes only while it shows and their card is not hidden, the GPU's energy counter now and
//! then (`GPU_ENERGY_EVERY`) for whichever applet counts the energy.
//!
//! One thing is read whoever is looking: the GPU, every `GPU_SHARE_EVERY` at the most, shared with
//! the control panel through `gpu_share` (the panel cannot tell whether the monitor is watched).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

use crate::central::monitor::config::{self, CardMode, Panel, Settings};
use crate::central::monitor::sample::{self, Depth, Reading};
use crate::central::monitor::{ComponentTimers, GPU_ENERGY_EVERY, gpu_share};
use crate::shell::proto::Topic;
use crate::shell::server;
use crate::shell::services::Services;
use crate::shell::supervisor::{self, Policy, Stop};

/// How often the panel's numbers are read.
const PANEL_EVERY: Duration = Duration::from_secs(1);
/// The longest the service sleeps at a time: it looks at the stop flag, at who subscribed and at
/// a settings change between sleeps.
const MAX_SLEEP: Duration = Duration::from_secs(1);
/// The GPU is shared with the control panel (`gpu_share`) at least this often, whoever is looking:
/// the panel has no way to ask whether the monitor is watched, and what it finds older than
/// `gpu_share::MAX_AGE` it takes for no reading. It is what the panels' host used to do.
const GPU_SHARE_EVERY: Duration = Duration::from_secs(5);
/// A reading that takes longer than this is given up (a driver, /proc); what it was reading is
/// left to finish alone.
const READ_LIMIT: Duration = Duration::from_secs(5);

/// Test only: the next reading panics on its thread, as a driver bug would.
#[cfg(test)]
static PANIC_NEXT_READING: AtomicBool = AtomicBool::new(false);

/// Whether the monitor's panel shows (told by the hosted monitor).
static PANEL_OPEN: AtomicBool = AtomicBool::new(false);
/// The processes are wanted at once (the panel changed them: one ended, their card turned on).
static PROCESSES_NOW: AtomicBool = AtomicBool::new(false);
/// The feed's revision: grows with each reading, across the service's restarts.
static REV: AtomicU64 = AtomicU64::new(0);
/// The shell's one reading, as last made.
static LATEST: Mutex<Option<Arc<Reading>>> = Mutex::new(None);
/// The monitor's settings as the service last read them, with a revision that grows only when their
/// content changes: what the hosted monitor adopts, so it reads no disk to find out.
static SETTINGS: Mutex<Option<(u64, Arc<Settings>)>> = Mutex::new(None);
static WAKE: Wake = Wake {
    woken: Mutex::new(false),
    signal: Condvar::new(),
};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Wakes the service ahead of its interval, without losing a wake that comes while it works.
struct Wake {
    woken: Mutex<bool>,
    signal: Condvar,
}

impl Wake {
    fn notify(&self) {
        *lock(&self.woken) = true;
        self.signal.notify_all();
    }

    /// Sleeps up to `limit`, less if woken (or woken already since the last sleep).
    fn sleep(&self, limit: Duration) {
        let guard = lock(&self.woken);
        let (mut woken, _) = self
            .signal
            .wait_timeout_while(guard, limit, |woken| !*woken)
            .unwrap_or_else(PoisonError::into_inner);
        *woken = false;
    }
}

/// How often to read (apart from the GPU's share, `gpu_share_depth`): 1 s while the monitor's panel shows; else the settings' `poll_secs` (1..=30, 5 by
/// default) when some applet subscribed; `None` (do not read at all) with no panel and no subscriber.
pub fn interval(panel_open: bool, subscribers: usize, poll_secs: u64) -> Option<Duration> {
    if panel_open {
        Some(PANEL_EVERY)
    } else if subscribers > 0 {
        Some(Duration::from_secs(poll_secs.clamp(1, 30)))
    } else {
        None
    }
}

/// Registers the supervised service "sensors": `sample::reading(depth)` at `interval` (subscribers from
/// `server::handle().subscribers(Topic::Sensors)`), kept as the shell's one reading (`latest()`) and
/// published as Topic::Sensors with a growing rev.
pub fn start(services: &mut Services) {
    services.add(supervisor::spawn("sensors", Policy::default(), run));
}

/// The shell's last reading, whole (with the processes, if they were read); `None` before the first.
pub fn latest() -> Option<Arc<Reading>> {
    lock(&LATEST).clone()
}

/// The monitor's settings as the service last read them (off the UI), with their revision; `None`
/// until its first start. The revision grows only when the content changes.
pub fn settings() -> Option<(u64, Arc<Settings>)> {
    lock(&SETTINGS).clone()
}

/// Puts `settings` in `slot` unless it already holds the same content; a new content gets the next
/// revision.
fn offer_settings(slot: &Mutex<Option<(u64, Arc<Settings>)>>, settings: &Settings) {
    let mut held = lock(slot);
    let rev = match held.as_ref() {
        Some((_, current)) if **current == *settings => return,
        Some((rev, _)) => rev + 1,
        None => 1,
    };
    *held = Some((rev, Arc::new(settings.clone())));
}

/// The hosted monitor tells whether its panel shows: it is read every second, the drives and the
/// processes too, and the service wakes at once when it opens, not when the bar's turn comes.
pub fn set_panel_open(open: bool) {
    PANEL_OPEN.store(open, Ordering::SeqCst);
    WAKE.notify();
}

/// The processes are wanted fresh now, not when their interval is up.
pub fn refresh_processes() {
    PROCESSES_NOW.store(true, Ordering::SeqCst);
    WAKE.notify();
}

fn subscribers() -> usize {
    server::handle().map_or(0, |handle| handle.subscribers(Topic::Sensors))
}

/// What to read now, by the settings: each component when its own interval is up, the drives and the
/// processes only with the panel showing (the processes also with their card not hidden); `everything`
/// reads every component that can be read at all, as for a first reading, a new subscriber or the panel
/// just opening. `energy_due`: the GPU's energy counter is asked for too. `None`: nothing is due.
fn plan(
    timers: &ComponentTimers,
    settings: &Settings,
    now: Instant,
    panel_open: bool,
    everything: bool,
    energy_due: bool,
) -> Option<Depth> {
    let full = panel_open;
    let want_procs = panel_open && settings.card_mode(Panel::Processes) != CardMode::Hidden;
    let (mut cpu, mut gpu_sample, mut ram, mut disk, mut net, mut procs) =
        timers.due(now, settings, full, want_procs);
    if everything {
        cpu = true;
        gpu_sample = true;
        ram = true;
        disk = full;
        net = true;
        procs = want_procs;
    }
    // The energy counter comes with a GPU reading.
    if energy_due {
        gpu_sample = true;
    }
    if !cpu && !gpu_sample && !ram && !disk && !net && !procs {
        return None;
    }
    Some(Depth {
        full,
        cpu,
        gpu_sample,
        ram,
        disk,
        net,
        procs,
        gpu_energy: energy_due,
        // Ignored by `reading` (the service is the one who asks the driver).
    })
}

/// The reading that keeps the GPU shared: the GPU alone, when the last share is `GPU_SHARE_EVERY` old
/// (or there was none); `None` while it is recent. Nothing else is read.
fn gpu_share_depth(shared_at: Option<Instant>, now: Instant) -> Option<Depth> {
    let due = shared_at.is_none_or(|at| now.saturating_duration_since(at) >= GPU_SHARE_EVERY);
    due.then_some(Depth {
        full: false,
        cpu: false,
        gpu_sample: true,
        ram: false,
        disk: false,
        net: false,
        procs: false,
        gpu_energy: false,
        // Ignored by `reading` (the service is the one who asks the driver).
    })
}

/// What the service remembers between wakes.
struct Sampler {
    settings: Settings,
    settings_seen: Option<std::time::SystemTime>,
    timers: ComponentTimers,
    /// When the GPU's energy counter was last read.
    energy_at: Option<Instant>,
    last_read: Option<Instant>,
    /// When the GPU was last shared with the control panel (or tried to be).
    gpu_shared_at: Option<Instant>,
    subscribers_seen: usize,
    panel_was_open: bool,
}

impl Sampler {
    fn new() -> Self {
        let settings = Settings::load();
        offer_settings(&SETTINGS, &settings);
        Self {
            settings,
            settings_seen: config::modified(),
            timers: ComponentTimers::default(),
            energy_at: None,
            last_read: None,
            gpu_shared_at: None,
            subscribers_seen: 0,
            panel_was_open: false,
        }
    }

    /// Takes up what another process saved of the monitor's settings; the processes are read again
    /// at once (their card may be showing now).
    fn settings_tick(&mut self) {
        let seen = config::modified();
        if seen.is_some() && seen != self.settings_seen {
            self.settings_seen = seen;
            self.settings = Settings::load();
            offer_settings(&SETTINGS, &self.settings);
            self.timers.procs = None;
        }
    }

    /// The control panel's GPU: when the last share is old, reads the GPU alone and shares it, without
    /// touching the shell's reading, the feed or the components' timers. Tried again in
    /// `GPU_SHARE_EVERY` if the reading fails.
    fn keep_gpu_shared(&mut self) {
        let now = Instant::now();
        let Some(depth) = gpu_share_depth(self.gpu_shared_at, now) else {
            return;
        };
        self.gpu_shared_at = Some(now);
        if let Some(gpu) = read_bounded(depth).and_then(|reading| reading.gpu) {
            gpu_share::publish(&gpu);
        }
    }

    /// One wake: reads if it is time (or something asked for it), and publishes.
    fn wake(&mut self, panel_open: bool, subscribers: usize) {
        let grew = subscribers > self.subscribers_seen;
        let opened = panel_open && !self.panel_was_open;
        self.subscribers_seen = subscribers;
        self.panel_was_open = panel_open;
        let Some(every) = interval(panel_open, subscribers, self.settings.poll_secs) else {
            self.last_read = None;
            self.keep_gpu_shared();
            WAKE.sleep(MAX_SLEEP);
            return;
        };
        let processes_now = PROCESSES_NOW.load(Ordering::SeqCst);
        let remaining = self.last_read.map(|at| every.saturating_sub(at.elapsed()));
        if remaining.is_some_and(|left| !left.is_zero()) && !grew && !opened && !processes_now {
            self.keep_gpu_shared();
            WAKE.sleep(remaining.unwrap_or(MAX_SLEEP).min(MAX_SLEEP));
            return;
        }
        self.settings_tick();
        if opened || processes_now {
            // The panel wants the drives and the processes as it opens, not at their next turn.
            PROCESSES_NOW.store(false, Ordering::SeqCst);
            self.timers.disk = None;
            self.timers.procs = None;
        }
        let now = Instant::now();
        self.last_read = Some(now);
        let first = self.timers.cpu.is_none() && self.timers.net.is_none();
        let energy_due = subscribers > 0
            && self
                .energy_at
                .is_none_or(|at| at.elapsed() >= GPU_ENERGY_EVERY);
        let everything = first || grew || opened;
        let Some(depth) = plan(
            &self.timers,
            &self.settings,
            now,
            panel_open,
            everything,
            energy_due,
        ) else {
            return;
        };
        let Some(reading) = read_bounded(depth) else {
            return;
        };
        let sampled = reading.sampled;
        let at = reading.at;
        if reading.gpu.is_some() {
            self.gpu_shared_at = Some(Instant::now());
        }
        if sampled.cpu {
            self.timers.cpu = Some(at);
        }
        if sampled.gpu {
            self.timers.gpu = Some(at);
        }
        if sampled.ram {
            self.timers.ram = Some(at);
        }
        if sampled.disk {
            self.timers.disk = Some(at);
        }
        if sampled.net {
            self.timers.net = Some(at);
        }
        if sampled.procs {
            self.timers.procs = Some(at);
        }
        if depth.gpu_energy {
            self.energy_at = Some(Instant::now());
        }
        publish(reading, subscribers);
    }
}

/// The service: wakes at the interval the panel and the subscribers ask for, until stopped.
fn run(stop: Stop) -> Result<(), String> {
    let mut sampler = Sampler::new();
    while !stop.requested() {
        sampler.wake(PANEL_OPEN.load(Ordering::SeqCst), subscribers());
    }
    Ok(())
}

/// The reading, made on a thread of its own at idle priority and given up if it takes too long (a
/// driver or /proc that hangs); without the processes if reading them failed.
fn read_bounded(depth: Depth) -> Option<Reading> {
    read_once(depth).or_else(|| {
        depth
            .procs
            .then(|| {
                read_once(Depth {
                    procs: false,
                    ..depth
                })
            })
            .flatten()
    })
}

fn read_once(depth: Depth) -> Option<Reading> {
    let (done, result) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("sensors-read".into())
        .spawn(move || {
            idle_priority();
            // A panic in a driver's or /proc's reader is "no reading", told at once (not after `READ_LIMIT`).
            let reading = supervisor::contain(|| {
                #[cfg(test)]
                if PANIC_NEXT_READING.swap(false, Ordering::SeqCst) {
                    panic!("injected panic in a sensors reading");
                }
                sample::reading(depth)
            })
            .map_err(|why| tracing::warn!("a sensors reading panicked: {why}"))
            .ok();
            _ = done.send(reading);
        });
    if let Err(err) = spawned {
        tracing::warn!("no thread for a sensors reading: {err}");
        return None;
    }
    match result.recv_timeout(READ_LIMIT) {
        Ok(reading) => reading,
        Err(_) => {
            tracing::warn!("a sensors reading took over {READ_LIMIT:?}: given up");
            None
        }
    }
}

/// The calling thread runs only when nothing else would (SCHED_IDLE); if that is refused, at the
/// lowest niceness. Never undone: the thread is this reading's alone.
fn idle_priority() {
    let param = libc::sched_param { sched_priority: 0 };
    // SAFETY: 0 is the calling thread; the parameter is valid for SCHED_IDLE.
    if unsafe { libc::sched_setscheduler(0, libc::SCHED_IDLE, &param) } != 0 {
        // SAFETY: a thread's own niceness, by its id.
        unsafe { libc::setpriority(libc::PRIO_PROCESS, libc::gettid() as libc::id_t, 19) };
    }
}

/// Keeps `reading` as the shell's one, shares its GPU part with the control panel (`gpu_share`) and
/// sends it to the applets subscribed. The applets get it without the processes: only the hosted
/// panel shows them, and it takes them from `latest()`.
fn publish(mut reading: Reading, subscribers: usize) {
    if let Some(gpu) = &reading.gpu {
        gpu_share::publish(gpu);
    }
    let body = (subscribers > 0).then(|| feed_body(&mut reading));
    let rev = REV.fetch_add(1, Ordering::SeqCst) + 1;
    *lock(&LATEST) = Some(Arc::new(reading));
    let (Some(body), Some(handle)) = (body, server::handle()) else {
        return;
    };
    match body {
        Ok(body) => handle.publish(Topic::Sensors, rev, body),
        Err(err) => tracing::warn!("a sensors reading could not be sent: {err}"),
    }
}

/// `reading` as the feed carries it: without the processes, which are left in it as they were.
fn feed_body(reading: &mut Reading) -> serde_json::Result<serde_json::Value> {
    let procs = reading.procs.take();
    let procs_cpu_total = reading.procs_cpu_total.take();
    let sampled_procs = std::mem::replace(&mut reading.sampled.procs, false);
    let body = serde_json::to_value(&*reading);
    reading.procs = procs;
    reading.procs_cpu_total = procs_cpu_total;
    reading.sampled.procs = sampled_procs;
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::central::monitor::sample::{
        Chip, CpuTimes, Gpu, Memory, Mount, Proc, Sampled, Temp,
    };
    use std::collections::HashMap;

    #[test]
    fn the_settings_offered_grow_a_revision_only_when_their_content_changes() {
        let slot: Mutex<Option<(u64, Arc<Settings>)>> = Mutex::new(None);
        let mut settings = Settings::default();
        offer_settings(&slot, &settings);
        let first = lock(&slot).clone().expect("the first offer is kept");
        assert_eq!(first.0, 1);

        // The same content (a file saved with the same values): the same revision, the same Arc.
        offer_settings(&slot, &settings.clone());
        let same = lock(&slot).clone().expect("kept");
        assert_eq!(same.0, 1);
        assert!(Arc::ptr_eq(&first.1, &same.1));

        settings.poll_secs = settings.poll_secs + 3;
        offer_settings(&slot, &settings);
        let changed = lock(&slot).clone().expect("kept");
        assert_eq!(changed.0, 2);
        assert_eq!(changed.1.poll_secs, settings.poll_secs);
    }

    #[test]
    fn nobody_watching_nothing_is_read() {
        assert_eq!(interval(false, 0, 5), None);
    }

    #[test]
    fn the_panel_reads_every_second_and_the_bar_as_the_settings_say() {
        assert_eq!(interval(true, 0, 5), Some(Duration::from_secs(1)));
        assert_eq!(interval(false, 3, 5), Some(Duration::from_secs(5)));
        assert_eq!(interval(false, 1, 0), Some(Duration::from_secs(1)));
        assert_eq!(interval(false, 1, 99), Some(Duration::from_secs(30)));
    }

    fn filled() -> Reading {
        let mut procs = HashMap::new();
        procs.insert(
            4242,
            Proc {
                name: "firefox".into(),
                ticks: 99,
                memory: 1 << 20,
                gpu_pct: 12.5,
                gpu_mem_mb: 300,
                mine: true,
            },
        );
        Reading {
            at: Instant::now(),
            sampled: Sampled {
                cpu: true,
                gpu: true,
                ram: false,
                disk: true,
                net: false,
                procs: true,
            },
            cpu: vec![
                CpuTimes {
                    busy: 10,
                    total: 100,
                },
                CpuTimes { busy: 5, total: 50 },
            ],
            frequency: Some((3600.5, 5100.25)),
            memory: Memory {
                total: 32 << 30,
                used: 12 << 30,
                cache: 4 << 30,
                swap_total: 8 << 30,
                swap_used: 1 << 20,
                zram: Some((1 << 30, 1 << 28)),
            },
            chips: vec![Chip {
                kind: "nvme".into(),
                model: "Some SSD".into(),
                disk: Some("nvme0n1".into()),
                temps: vec![Temp {
                    label: "Composite".into(),
                    celsius: 41.5,
                    critical: Some(84.85),
                }],
                fans: vec![("fan1".into(), 600)],
            }],
            gpu: Some(Gpu {
                name: "RTX".into(),
                usage: 33.0,
                vram_used: 1 << 30,
                vram_total: 12 << 30,
                temp: Some(51.0),
                watts: Some(19.5),
                watts_limit: Some(250.0),
                clock: Some(1800),
                fan: Some(30),
                energy_mj: Some(123_456_789),
            }),
            disks: vec![("nvme0n1".into(), 1000, 2000)],
            mounts: vec![Mount {
                path: "/".into(),
                device: "/dev/nvme0n1p2".into(),
                total: 1 << 40,
                used: 1 << 39,
            }],
            net: (111, 222),
            route: Some(("enp5s0".into(), Some("192.168.0.2".into()))),
            rapl: Some(vec![(1_000_000, 262_143_328_850)]),
            load: [0.5, 0.75, 1.25],
            uptime: 12345.5,
            tasks: 777,
            procs: Some(procs),
            procs_cpu_total: Some(987_654),
        }
    }

    #[test]
    fn a_reading_survives_the_feed() {
        let sent = filled();
        let body = serde_json::to_value(&sent).expect("a reading is serializable");
        let got: Reading = serde_json::from_value(body).expect("and comes back");
        // The arrival time is the receiver's own; everything else equal, field by field.
        assert_eq!(format!("{:?}", got.sampled), format!("{:?}", sent.sampled));
        assert_eq!(format!("{:?}", got.cpu), format!("{:?}", sent.cpu));
        assert_eq!(got.frequency, sent.frequency);
        assert_eq!(format!("{:?}", got.memory), format!("{:?}", sent.memory));
        assert_eq!(format!("{:?}", got.chips), format!("{:?}", sent.chips));
        assert_eq!(format!("{:?}", got.gpu), format!("{:?}", sent.gpu));
        assert_eq!(got.disks, sent.disks);
        assert_eq!(format!("{:?}", got.mounts), format!("{:?}", sent.mounts));
        assert_eq!(got.net, sent.net);
        assert_eq!(got.route, sent.route);
        assert_eq!(got.rapl, sent.rapl);
        assert_eq!(got.load, sent.load);
        assert_eq!(got.uptime, sent.uptime);
        assert_eq!(got.tasks, sent.tasks);
        assert_eq!(format!("{:?}", got.procs), format!("{:?}", sent.procs));
        assert_eq!(got.procs_cpu_total, sent.procs_cpu_total);
    }

    fn settled(at: Instant) -> ComponentTimers {
        ComponentTimers {
            cpu: Some(at),
            gpu: Some(at),
            ram: Some(at),
            disk: Some(at),
            net: Some(at),
            procs: Some(at),
        }
    }

    #[test]
    fn nothing_due_reads_nothing_and_the_bar_never_reads_drives_or_processes() {
        let settings = Settings::default();
        let t0 = Instant::now();
        // Just read: nothing is due yet.
        assert!(plan(&settled(t0), &settings, t0, false, false, false).is_none());
        // Long after, with no panel: the bar's components, but neither drives nor processes.
        let later = t0 + Duration::from_secs(60);
        let depth = plan(&settled(t0), &settings, later, false, false, false).expect("due");
        assert!(depth.cpu && depth.ram && depth.net && depth.gpu_sample);
        assert!(!depth.full && !depth.disk && !depth.procs);
        // Even asked for everything, as for a new subscriber.
        let depth = plan(
            &ComponentTimers::default(),
            &settings,
            later,
            false,
            true,
            false,
        )
        .expect("due");
        assert!(depth.cpu && depth.ram && depth.net && depth.gpu_sample);
        assert!(!depth.disk && !depth.procs);
    }

    #[test]
    fn the_panel_reads_the_drives_and_the_processes_unless_their_card_is_hidden() {
        let mut settings = Settings::default();
        let t0 = Instant::now();
        let depth = plan(
            &ComponentTimers::default(),
            &settings,
            t0,
            true,
            true,
            false,
        )
        .expect("due");
        assert!(depth.full && depth.disk && depth.procs);
        // In memory only: `set_card_mode` would save the user's real settings.
        settings
            .card_modes
            .insert(Panel::Processes, CardMode::Hidden);
        let depth = plan(
            &ComponentTimers::default(),
            &settings,
            t0,
            true,
            true,
            false,
        )
        .expect("due");
        assert!(depth.disk && !depth.procs);
    }

    #[test]
    fn the_energy_counter_brings_a_gpu_reading_even_when_the_gpu_is_not_due() {
        let settings = Settings::default();
        let t0 = Instant::now();
        let depth = plan(&settled(t0), &settings, t0, false, false, true).expect("energy is due");
        assert!(depth.gpu_sample && depth.gpu_energy);
        assert!(!depth.cpu && !depth.ram && !depth.net);
    }

    #[test]
    fn the_gpu_is_shared_at_least_every_five_seconds_even_with_nobody_watching() {
        let t0 = Instant::now();
        // Nothing shared yet: due at once, by a reading of the GPU alone.
        let depth = gpu_share_depth(None, t0).expect("never shared: due");
        assert!(depth.gpu_sample);
        assert!(!depth.full && !depth.cpu && !depth.ram && !depth.disk && !depth.net);
        assert!(!depth.procs && !depth.gpu_energy);
        // Just shared, or 4.9 s ago: not yet.
        assert!(gpu_share_depth(Some(t0), t0).is_none());
        let almost = t0 + GPU_SHARE_EVERY - Duration::from_millis(100);
        assert!(gpu_share_depth(Some(t0), almost).is_none());
        // 5 s ago (and after): due.
        assert!(gpu_share_depth(Some(t0), t0 + GPU_SHARE_EVERY).is_some());
        assert!(gpu_share_depth(Some(t0), t0 + Duration::from_secs(60)).is_some());
    }

    #[test]
    fn the_gpu_share_stays_inside_what_the_control_panel_accepts() {
        // gpu.json older than MAX_AGE is no reading for the control panel; a sleep of up to
        // MAX_SLEEP between looks must still keep the share younger than that.
        assert!(GPU_SHARE_EVERY + MAX_SLEEP < gpu_share::MAX_AGE);
    }

    #[test]
    fn a_panic_in_the_reading_thread_is_no_reading_at_once_and_the_process_goes_on() {
        assert!(supervisor::survives_with_hook(
            "shell::feed::sensors::tests::a_panic_in_the_reading_thread_is_no_reading_at_once_and_the_process_goes_on",
            || {
                let depth = Depth {
                    full: false,
                    cpu: false,
                    gpu_sample: false,
                    ram: false,
                    disk: false,
                    net: false,
                    procs: false,
                    gpu_energy: false,
                };
                PANIC_NEXT_READING.store(true, Ordering::SeqCst);
                let started = Instant::now();
                assert!(read_once(depth).is_none());
                assert!(started.elapsed() < READ_LIMIT / 2, "waited {:?}", started.elapsed());
                assert!(!PANIC_NEXT_READING.load(Ordering::SeqCst), "the panic was not injected");
            },
        ));
    }
}
