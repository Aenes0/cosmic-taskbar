// SPDX-License-Identifier: GPL-3.0-only

//! The system monitor: its own applet, by the same program, at the bar's
//! other end; a popup as tall as the screen in the Central's panels, with
//! the energy used, the CPU, the GPU, memory, drives, network, sensors,
//! processes and the system. On the bar, what the user picks.

mod chart;
mod dots;
pub(crate) mod config;
mod energy;
pub(crate) mod gpu_share;
mod panels;
pub(crate) mod sample;
pub(crate) mod texts;
pub(crate) mod weather;

use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};

use cosmic::{
    Element, Task, app,
    iced::{
        self, Alignment, Length, Limits, Subscription, event,
        platform_specific::shell::commands::layer_surface::destroy_layer_surface, window,
    },
    theme,
    widget::{self, button},
};

use chart::HISTORY;
use config::{BarItem, BarMode, CardMode, Panel, ProcSort, Settings};
use widget::segmented_button::{Entity, SingleSelectModel};
use sample::{Info, Reading};

use crate::shell::{
    client::{self, ClientEvent, ClientHandle},
    feed::sensors,
    proto::{AppletCmd, Client, Hello, PROTO_VERSION, PanelAction, PanelWhich, ShellEvent, Topic},
};

pub const APP_ID: &str = "io.github.Aenes0.CosmicCentral.Monitor";

/// As wide as the Central's, its mirror at the other end.
const WIDTH: f32 = crate::central::app::WIDTH;
const MAX_HEIGHT: f32 = crate::central::app::MAX_HEIGHT;
const SCREEN_MARGIN: f32 = 66.0;
/// How long an item past its limit stays on the bar after it's back under.
const OVER_LINGER: Duration = Duration::from_secs(10);
/// What of an item can be past its limit, and shows apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Part {
    Usage,
    Temp,
}

/// How an item's numbers sit on the bar.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Look {
    Normal,
    /// The power: smaller.
    Small,
    /// The network: smaller, one over the other.
    Stacked,
}

/// With the popup closed, how often the counting applet asks for the GPU's
/// energy counter; it counts all since, so nothing is lost between.
pub(crate) const GPU_ENERGY_EVERY: Duration = Duration::from_secs(60);
/// An applet on the bar that hears nothing of the sensors for this long (the shell is away or
/// stuck) shows no numbers, not old ones. Never under 15 s, nor under three readings of the bar's.
const FEED_TIMEOUT: Duration = Duration::from_secs(15);

/// How long without a reading before the applet's numbers go.
fn feed_timeout(poll_secs: u64) -> Duration {
    FEED_TIMEOUT.max(Duration::from_secs(3 * poll_secs.clamp(1, 30)))
}
/// How often the hosted monitor looks for the shell's reading it asked for as it opens, and for
/// how long.
const FRESH_LOOK: Duration = Duration::from_millis(40);
const FRESH_LIMIT: Duration = Duration::from_secs(3);
/// How often the weather is looked at: a file's date, mostly.
const WEATHER_TICK: Duration = Duration::from_secs(60);
/// After a failed reading, how long until the next try.
const WEATHER_RETRY: Duration = Duration::from_secs(5 * 60);

#[derive(Clone, Debug)]
pub enum Message {
    /// Time to look at the settings and at what the shell read.
    Tick,
    /// A reading of the sensors, from the shell.
    Reading(Box<Reading>),
    /// The hosted panel's wait is over: take the shell's newest reading, if it is new.
    Fresh,
    /// The shell's connection: its handle, and the sensors' feed.
    Shell(ClientEvent),
    /// The panel to open on this page (the preview's, a while after starting).
    OpenPanel(String),
    /// The hover's label on the bar: its popup made and taken away.
    Surface(cosmic::surface::Action<Message>),
    TogglePopup,
    PanelPress(window::Id),
    Closed(window::Id),
    Output(Option<String>, Option<i32>),
    ScreenHeight(Option<i32>),
    /// Into editing or out of it.
    Edit(bool),
    CycleCardMode(Panel),
    SetCardMode(Panel, CardMode),
    Shift(Panel, bool),
    ToggleBar(BarItem),
    BarMode(BarItem, Entity),
    /// The thermometer's setting chosen.
    ThermometerMode(Entity),
    ResetLayout,
    ToggleEnergySettings,
    TariffInput(String),
    RestInput(String),
    ResetEnergy,
    Sort(ProcSort),
    /// A program whose processes to end, asked first; none, not now.
    AskEnd(Option<String>),
    End(String),
    /// Time to look at the weather: what another applet wrote, or to read
    /// it again.
    WeatherTick,
    /// Read, or not; and whether it was tried (another applet may be at it).
    WeatherFetched(Option<Box<weather::Weather>>, bool),
    CycleWeatherMode,
    /// Into choosing a place, or out of it.
    EditPlace(bool),
    PlaceInput(String),
    SearchPlace,
    PlacesFound(Vec<weather::Place>),
    PickPlace(weather::Place),
    SettingsChanged,
    None,
}

/// A program's processes together, as Windows lists apps.
#[derive(Clone, Debug)]
pub struct Group {
    pub name: String,
    /// Percent of the whole CPU.
    pub cpu: f32,
    pub memory: u64,
    /// GPU utilization percent aggregated across PIDs.
    pub gpu_pct: f32,
    /// Dedicated GPU memory in MiB aggregated across PIDs.
    pub gpu_mem_mb: u64,
    pub pids: Vec<u32>,
    pub mine: bool,
}

/// Sorts process groups by the requested column and direction (`asc`), with
/// deterministic tie-breakers.
pub(crate) fn sort_groups<'a>(groups: &mut [&'a Group], sort: ProcSort, asc: bool) {
    groups.sort_by(|a, b| {
        let ord = match sort {
            ProcSort::Cpu => a.cpu.total_cmp(&b.cpu).then_with(|| a.memory.cmp(&b.memory)),
            ProcSort::Ram => a.memory.cmp(&b.memory).then_with(|| a.cpu.total_cmp(&b.cpu)),
            ProcSort::Gpu => a
                .gpu_pct
                .total_cmp(&b.gpu_pct)
                .then_with(|| a.gpu_mem_mb.cmp(&b.gpu_mem_mb))
                .then_with(|| a.cpu.total_cmp(&b.cpu)),
            ProcSort::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
        };
        let directed = if asc { ord } else { ord.reverse() };
        directed.then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
}

/// Last sampling timestamp for each independently scheduled telemetry component.
#[derive(Clone, Debug, Default)]
pub(crate) struct ComponentTimers {
    pub cpu: Option<Instant>,
    pub gpu: Option<Instant>,
    pub ram: Option<Instant>,
    pub disk: Option<Instant>,
    pub net: Option<Instant>,
    pub procs: Option<Instant>,
}

impl ComponentTimers {
    pub(crate) fn is_due(last: Option<Instant>, now: Instant, interval_secs: u64) -> bool {
        match last {
            None => true,
            Some(at) => now.saturating_duration_since(at) >= Duration::from_secs(interval_secs.max(1)),
        }
    }

    pub(crate) fn due(
        &self,
        now: Instant,
        settings: &Settings,
        full: bool,
        want_procs: bool,
    ) -> (bool, bool, bool, bool, bool, bool) {
        let cpu = Self::is_due(self.cpu, now, settings.cpu_secs);
        let gpu = Self::is_due(self.gpu, now, settings.gpu_secs);
        let ram = Self::is_due(self.ram, now, settings.ram_secs);
        let disk = full && Self::is_due(self.disk, now, settings.disk_secs);
        let net = Self::is_due(self.net, now, settings.net_secs);
        let procs = want_procs && Self::is_due(self.procs, now, settings.procs_secs);
        (cpu, gpu, ram, disk, net, procs)
    }
}

/// What changed since the reading before.
#[derive(Clone, Debug, Default)]
pub struct Rates {
    pub cpu: f32,
    pub cores: Vec<f32>,
    pub cpu_watts: Option<f32>,
    pub gpu_watts: Option<f32>,
    /// Each drive's bytes read and written a second.
    pub disks: Vec<(String, f32, f32)>,
    pub read: f32,
    pub write: f32,
    pub down: f32,
    pub up: f32,
    pub groups: Vec<Group>,
}

#[derive(Default)]
pub struct History {
    pub cpu: VecDeque<f32>,
    pub gpu: VecDeque<f32>,
    pub memory: VecDeque<f32>,
    pub down: VecDeque<f32>,
    pub up: VecDeque<f32>,
    pub read: VecDeque<f32>,
    pub write: VecDeque<f32>,
    pub power: VecDeque<f32>,
}

/// A value to a chart's history, and those it missed while reading slower,
/// eased from the last: the chart's seconds stay seconds.
fn push(history: &mut VecDeque<f32>, value: f32, seconds: usize) {
    let last = history.back().copied().unwrap_or(value);
    let steps = seconds.clamp(1, HISTORY);
    for step in 1..=steps {
        history.push_back(last + (value - last) * step as f32 / steps as f32);
    }
    while history.len() > HISTORY {
        history.pop_front();
    }
}

#[derive(Default)]
pub struct Monitor {
    core: app::Core,
    popup: Option<window::Id>,
    editing: bool,
    pub(crate) settings: Settings,
    /// The settings changed on disk (the watch said so) and are not read yet: a reading waits
    /// for the edit page to close, and the watch is not running while the hosted panel is closed.
    settings_stale: bool,
    /// The revision of the shell's settings (`sensors::settings`) last adopted; 0 for none yet.
    settings_rev: u64,
    pub(crate) info: Info,
    pub(crate) now: Option<Reading>,
    pub(crate) rates: Rates,
    pub(crate) history: History,
    pub(crate) meter: energy::Meter,
    /// Who this applet is, for the shell's `Hello`; none when hosted (it is the shell's own).
    hello: Option<Hello>,
    /// The shell connection's handle, once it is up (an applet on the bar).
    shell: Option<ClientHandle>,
    /// When the shell's feed last brought a reading (an applet on the bar).
    fed_at: Option<Instant>,
    /// The shell's reading last taken (hosted): a reading is taken once.
    taken: Option<Arc<Reading>>,
    /// Last sampling instant per component, for fine-grained intervals.
    timers: ComponentTimers,
    /// Total CPU ticks when processes were last sampled.
    last_procs_cpu_total: Option<u64>,
    pub(crate) asking_end: Option<String>,
    pub(crate) energy_settings: bool,
    pub(crate) tariff_input: String,
    pub(crate) rest_input: String,
    screen_height: Option<i32>,
    screen_height_known: bool,
    /// Run by the panels' host, which owns the surface it shows on; else
    /// the bar's applet, which asks the host to show it.
    hosted: bool,
    closed_at: Option<Instant>,
    /// Each item with modes: its choice on the arranging.
    bar_models: Vec<(BarItem, SingleSelectModel)>,
    /// The thermometer's choices, the one set chosen.
    pub(crate) thermometer_model: SingleSelectModel,
    /// When each item's use and temperature were last past their limits.
    over_at: HashMap<(BarItem, Part), Instant>,
    /// The GPU's energy counter as last read, and when.
    gpu_energy: Option<(u64, Instant)>,
    pub(crate) weather: Option<weather::Weather>,
    /// When the written-down weather last changed, as last read.
    weather_seen: Option<std::time::SystemTime>,
    pub(crate) weather_fetching: bool,
    /// When reading it last failed, not to ask again and again offline.
    weather_failed_at: Option<Instant>,
    pub(crate) place_editing: bool,
    pub(crate) place_input: String,
    /// What a search found; none while not searched.
    pub(crate) place_results: Option<Vec<weather::Place>>,
    pub(crate) place_searching: bool,
}

/// The thermometer's choices, the one set chosen.
fn thermometer_model(settings: &Settings) -> SingleSelectModel {
    let mut model = SingleSelectModel::default();
    for mode in BarMode::ALL {
        let entity = model.insert().text(mode.name()).data(mode).id();
        if mode == settings.thermometer {
            model.activate(entity);
        }
    }
    model
}

/// The choices of each item with modes, the one set chosen.
fn bar_models(settings: &Settings) -> Vec<(BarItem, SingleSelectModel)> {
    BarItem::ALL
        .into_iter()
        .filter(|item| item.has_modes())
        .map(|item| {
            let mut model = SingleSelectModel::default();
            for mode in BarMode::ALL {
                let entity = model.insert().text(mode.name()).data(mode).id();
                if mode == settings.bar_mode(item) {
                    model.activate(entity);
                }
            }
            (item, model)
        })
        .collect()
}

impl Monitor {
    fn max_height(&self) -> f32 {
        self.screen_height
            .map_or(MAX_HEIGHT, |height| (height as f32 - SCREEN_MARGIN).max(480.0))
    }

    /// Whether the settings must be read now: they changed on disk (see `Message::SettingsChanged`)
    /// and the edit page is not open (it would lose what is being typed). Taking it clears it.
    fn take_settings_change(&mut self) -> bool {
        if self.editing || !self.settings_stale {
            return false;
        }
        self.settings_stale = false;
        true
    }

    /// Reloads Monitor settings after another process (the hosted panel or the Control Panel)
    /// modified them on disk: the `Config::watch` says so (`monitor_settings_subscription`), and
    /// nothing here looks at the disk to find out.
    fn settings_tick(&mut self) {
        if !self.take_settings_change() {
            return;
        }
        self.apply_settings(Settings::load());
    }

    /// The hosted monitor's way to the settings: the shell's sensors service reads them off the UI
    /// (it looks at the disk for another process' saves) and offers them with a revision; a new one
    /// is taken as it comes, the edit page open or not waiting for its close. Reads nothing.
    fn adopt_settings(&mut self, offered: Option<(u64, Arc<Settings>)>) {
        let Some((rev, settings)) = offered else {
            return;
        };
        if self.editing || rev == self.settings_rev {
            return;
        }
        self.settings_rev = rev;
        self.apply_settings(Settings::clone(&settings));
    }

    /// Puts `settings` in use: the bar's and the thermometer's choices, and the energy page's
    /// inputs when it is not being typed in.
    fn apply_settings(&mut self, settings: Settings) {
        self.settings = settings;
        self.bar_models = bar_models(&self.settings);
        self.thermometer_model = thermometer_model(&self.settings);
        if !self.energy_settings {
            self.tariff_input = self.settings.tariff.map(|t| decimal(t, 2)).unwrap_or_default();
            self.rest_input = if self.settings.rest_watts > 0.0 {
                decimal(self.settings.rest_watts, 0)
            } else {
                String::new()
            };
        }
    }

    /// The shell's newest reading, if this one has not taken it yet (the hosted monitor: the shell
    /// that hosts it keeps the one reading in this very process).
    fn take_latest(&mut self) {
        let Some(latest) = sensors::latest() else {
            return;
        };
        if self.taken.as_ref().is_some_and(|taken| Arc::ptr_eq(taken, &latest)) {
            return;
        }
        self.taken = Some(latest.clone());
        self.take(Reading::clone(&latest));
    }

    /// Waits (off the UI's thread, without reading anything) for the shell's first reading after
    /// `after`, so a panel just opened shows its numbers as they come, not at the next tick.
    fn await_fresh(after: Option<Arc<Reading>>) -> app::Task<Message> {
        Task::future(async move {
            let deadline = Instant::now() + FRESH_LIMIT;
            loop {
                let latest = sensors::latest();
                let fresh = match (&latest, &after) {
                    (Some(latest), Some(after)) => !Arc::ptr_eq(latest, after),
                    (Some(_), None) => true,
                    (None, _) => false,
                };
                if fresh || Instant::now() >= deadline {
                    return cosmic::action::app(Message::Fresh);
                }
                tokio::time::sleep(FRESH_LOOK).await;
            }
        })
    }

    /// The processes were changed here (one ended, their card turned on): the shell's sensors read
    /// them now, not at their next turn. Only the hosted panel shows them.
    fn refresh_processes(&self) {
        if self.hosted {
            sensors::refresh_processes();
        }
    }

    /// An applet on the bar asks the shell to do something with the panel.
    fn ask_shell(&self, action: PanelAction) {
        match &self.shell {
            Some(shell) => shell.send(AppletCmd::Panel { which: PanelWhich::Monitor, action }),
            None => tracing::warn!("the shell is not connected yet: the monitor panel's request is dropped"),
        }
    }

    /// Watts now: the CPU's and the GPU's, measured, and the rest, guessed.
    pub(crate) fn total_watts(&self) -> Option<f32> {
        let measured = [self.rates.cpu_watts, self.rates.gpu_watts];
        if measured.iter().all(Option::is_none) {
            return None;
        }
        Some(measured.iter().flatten().sum::<f32>() + self.settings.rest_watts as f32)
    }

    /// Whether an item shows on the bar now.
    fn on_bar(&self, item: BarItem) -> bool {
        if !item.has_modes() {
            return self.settings.shows_on_bar(item);
        }
        match self.settings.bar_mode(item) {
            BarMode::Never => false,
            BarMode::Always => true,
            BarMode::Over => self.lingers(item, Part::Usage) || self.lingers(item, Part::Temp),
        }
    }

    /// What another applet wrote down; and the weather read again when
    /// it's old or of another place, by one applet of the three.
    fn weather_tick(&mut self, force: bool) -> app::Task<Message> {
        let seen = weather::modified();
        if seen.is_some() && seen != self.weather_seen {
            if let Some(written) = weather::load() {
                self.weather = Some(written);
            }
            self.weather_seen = seen;
        }
        let place = config::weather_place();
        let now = chrono::Utc::now().timestamp();
        let stale_secs = (self.settings.weather_mins.clamp(5, 180) as i64) * 60;
        let due = force
            || self
                .weather
                .as_ref()
                .is_none_or(|w| w.place != place || w.is_stale_after(now, stale_secs));
        let resting = self.weather_failed_at.is_some_and(|at| at.elapsed() < WEATHER_RETRY);
        if !due || self.weather_fetching || (resting && !force) {
            return Task::none();
        }
        self.weather_fetching = true;
        Task::future(async move {
            let Some(lock) = weather::FetchLock::take() else {
                return cosmic::action::app(Message::WeatherFetched(None, false));
            };
            let fetched = weather::fetch(place).await;
            drop(lock);
            cosmic::action::app(Message::WeatherFetched(fetched.map(Box::new), true))
        })
    }

    /// Whether this part of an item was past its limit lately.
    fn lingers(&self, item: BarItem, part: Part) -> bool {
        self.over_at.get(&(item, part)).is_some_and(|at| at.elapsed() < OVER_LINGER)
    }

    /// Of an item with modes: whether its use, and its temperature, are past
    /// their limits now.
    fn past_limits(&self, item: BarItem) -> (bool, bool) {
        let usage = |percent: f32| percent >= config::USAGE_LIMIT;
        let temp = |t: Option<f32>| t.is_some_and(|t| t >= config::TEMP_LIMIT);
        let now = self.now.as_ref();
        match item {
            BarItem::Cpu => (usage(self.rates.cpu), temp(now.and_then(|n| panels::cpu_temp(&n.chips)))),
            BarItem::Gpu => now
                .and_then(|n| n.gpu.as_ref())
                .map_or((false, false), |gpu| (usage(gpu.usage), temp(gpu.temp))),
            BarItem::Memory => now.map_or((false, false), |n| {
                (usage(n.memory.used as f32 / n.memory.total.max(1) as f32 * 100.0), false)
            }),
            _ => (false, false),
        }
    }

    fn take(&mut self, mut new: Reading) {
        let Some(old) = self.now.take() else {
            let at = new.at;
            if new.sampled.cpu {
                self.timers.cpu = Some(at);
            }
            if new.sampled.gpu {
                self.timers.gpu = Some(at);
            }
            if new.sampled.ram {
                self.timers.ram = Some(at);
            }
            if new.sampled.disk {
                self.timers.disk = Some(at);
            }
            if new.sampled.net {
                self.timers.net = Some(at);
            }
            if new.sampled.procs {
                self.timers.procs = Some(at);
                self.last_procs_cpu_total = new.procs_cpu_total;
            }
            self.now = Some(new);
            return;
        };
        let dt = new.at.duration_since(old.at).as_secs_f32().max(0.001);
        let seconds = dt.round() as usize;
        // Start from last rates so components whose interval has not elapsed
        // keep their previously computed values untouched.
        let mut rates = self.rates.clone();
        let mut joules = 0.0f64;

        // CPU: all, then each thread, plus RAPL energy.
        if new.sampled.cpu {
            let dt_cpu = self
                .timers
                .cpu
                .map_or(dt, |t| new.at.duration_since(t).as_secs_f32().max(0.001));
            let busy = |a: &sample::CpuTimes, b: &sample::CpuTimes| {
                crate::shared::rates::busy_pct((a.busy, a.total), (b.busy, b.total))
            };
            if !old.cpu.is_empty() {
                let mut cpus = old.cpu.iter().zip(&new.cpu).map(|(a, b)| busy(a, b));
                rates.cpu = cpus.next().unwrap_or(0.0);
                rates.cores = cpus.collect();
            }
            if let (Some(a), Some(b)) = (&old.rapl, &new.rapl) {
                let used = crate::shared::rates::rapl_used_uj(a, b);
                joules += used as f64 / 1e6;
                rates.cpu_watts = Some(crate::shared::rates::uj_to_watts(used, dt_cpu));
            }
            self.timers.cpu = Some(new.at);
        } else {
            new.cpu = old.cpu;
            new.frequency = old.frequency;
            new.rapl = old.rapl;
            new.load = old.load;
            new.uptime = old.uptime;
            new.tasks = old.tasks;
        }

        // Sensors: merge fresh CPU sensors with cached drive/board sensors when
        // disk sensors were not due in this tick.
        if new.sampled.disk {
            // `chips(true)` already read every chip.
        } else if new.sampled.cpu {
            let cached_other = old
                .chips
                .into_iter()
                .filter(|c| !sample::CPU_CHIPS.contains(&c.kind.as_str()));
            new.chips.extend(cached_other);
        } else {
            new.chips = old.chips;
        }

        // GPU metrics & energy.
        if new.sampled.gpu {
            let dt_gpu = self
                .timers
                .gpu
                .map_or(dt, |t| new.at.duration_since(t).as_secs_f32().max(0.001));
            if let Some(gpu) = &new.gpu {
                rates.gpu_watts = gpu.watts;
                let guessed = f64::from(gpu.watts.unwrap_or(0.0)) * f64::from(dt_gpu.min(30.0));
                joules += match (self.gpu_energy, gpu.energy_mj) {
                    // All since it was last read.
                    (Some((a, _)), Some(b)) if b >= a => (b - a) as f64 / 1000.0,
                    // Not read this time: the next one counts this too.
                    (Some(_), None) => 0.0,
                    // The first, or after the driver restarted.
                    _ => guessed,
                };
                if let Some(b) = gpu.energy_mj {
                    self.gpu_energy = Some((b, Instant::now()));
                }
            } else {
                rates.gpu_watts = None;
            }
            self.timers.gpu = Some(new.at);
        } else {
            new.gpu = old.gpu;
        }

        // The rest, guessed; not for the time asleep.
        if rates.cpu_watts.is_some() || rates.gpu_watts.is_some() {
            joules += self.settings.rest_watts * f64::from(dt.min(30.0));
        }
        self.meter.add(joules, self.popup.is_some());

        // RAM.
        if new.sampled.ram {
            self.timers.ram = Some(new.at);
        } else {
            new.memory = old.memory;
        }

        // Drives.
        if new.sampled.disk {
            let dt_disk = self
                .timers
                .disk
                .map_or(dt, |t| new.at.duration_since(t).as_secs_f32().max(0.001));
            rates.read = 0.0;
            rates.write = 0.0;
            rates.disks.clear();
            for (name, read, written) in &new.disks {
                if let Some((_, r0, w0)) = old.disks.iter().find(|(n, ..)| n == name) {
                    let r = read.saturating_sub(*r0) as f32 * 512.0 / dt_disk;
                    let w = written.saturating_sub(*w0) as f32 * 512.0 / dt_disk;
                    rates.read += r;
                    rates.write += w;
                    rates.disks.push((name.clone(), r, w));
                }
            }
            self.timers.disk = Some(new.at);
        } else {
            new.disks = old.disks;
            new.mounts = old.mounts;
        }

        // Network.
        if new.sampled.net {
            let dt_net = self
                .timers
                .net
                .map_or(dt, |t| new.at.duration_since(t).as_secs_f32().max(0.001));
            if self.timers.net.is_some() {
                rates.down = new.net.0.saturating_sub(old.net.0) as f32 / dt_net;
                rates.up = new.net.1.saturating_sub(old.net.1) as f32 / dt_net;
            }
            self.timers.net = Some(new.at);
        } else {
            new.net = old.net;
            new.route = old.route;
        }

        // Processes, by program: their share of CPU, RAM and GPU.
        if new.sampled.procs {
            if let Some(procs) = &new.procs {
                let all_ticks = match (new.procs_cpu_total, self.last_procs_cpu_total) {
                    (Some(b), Some(a)) => b.saturating_sub(a),
                    _ => 0,
                };
                let mut groups: HashMap<&str, Group> = HashMap::new();
                for (pid, proc) in procs {
                    let before = old.procs.as_ref().and_then(|p| p.get(pid)).map_or(proc.ticks, |p| p.ticks);
                    let cpu = if all_ticks == 0 {
                        0.0
                    } else {
                        proc.ticks.saturating_sub(before) as f32 / all_ticks as f32 * 100.0
                    };
                    let group = groups.entry(&proc.name).or_insert_with(|| Group {
                        name: proc.name.clone(),
                        cpu: 0.0,
                        memory: 0,
                        gpu_pct: 0.0,
                        gpu_mem_mb: 0,
                        pids: Vec::new(),
                        mine: true,
                    });
                    group.cpu += cpu;
                    group.memory += proc.memory;
                    group.gpu_pct = (group.gpu_pct + proc.gpu_pct).min(100.0);
                    group.gpu_mem_mb += proc.gpu_mem_mb;
                    group.pids.push(*pid);
                    group.mine &= proc.mine;
                }
                rates.groups = groups.into_values().collect();
            }
            self.last_procs_cpu_total = new.procs_cpu_total;
            self.timers.procs = Some(new.at);
        } else {
            new.procs = old.procs;
        }

        // The charts.
        push(&mut self.history.cpu, rates.cpu, seconds);
        if let Some(gpu) = &new.gpu {
            push(&mut self.history.gpu, gpu.usage, seconds);
        }
        let memory = &new.memory;
        push(&mut self.history.memory, memory.used as f32 / memory.total.max(1) as f32 * 100.0, seconds);
        push(&mut self.history.down, rates.down, seconds);
        push(&mut self.history.up, rates.up, seconds);
        push(&mut self.history.read, rates.read, seconds);
        push(&mut self.history.write, rates.write, seconds);
        self.rates = rates;
        if let Some(watts) = self.total_watts() {
            push(&mut self.history.power, watts, seconds);
        }
        self.now = Some(new);
        for item in BarItem::ALL.into_iter().filter(|i| i.has_modes()) {
            let (usage, temp) = self.past_limits(item);
            for (part, past) in [(Part::Usage, usage), (Part::Temp, temp)] {
                if past {
                    self.over_at.insert((item, part), Instant::now());
                }
            }
        }
    }

    /// The panel no longer shows: the shell's sensors go back to the bar's pace.
    fn panel_closed(&self) {
        if self.hosted {
            sensors::set_panel_open(false);
        }
    }

    fn close_popup(&mut self) -> app::Task<Message> {
        self.editing = false;
        self.asking_end = None;
        self.panel_closed();
        match self.popup.take() {
            Some(id) => destroy_layer_surface(id),
            None => Task::none(),
        }
    }

    /// The panel, for the panels' host: never on the bar, reading only
    /// while it shows, and never the one counting the energy (it would
    /// count only then).
    pub(crate) fn hosted(core: app::Core) -> Self {
        let (mut monitor, _) = <Self as cosmic::Application>::init(core, ());
        monitor.hosted = true;
        // It is the shell's own: no connection to the shell, and what init asked for is not run.
        monitor.hello = None;
        monitor.weather_fetching = false;
        monitor.meter.watch_only();
        monitor
    }

    /// The host's surface it shows on, while it shows.
    pub(crate) fn surface(&self) -> Option<window::Id> {
        self.popup
    }

    /// Shows on the host's surface `id`, on a page (edit, place) or the
    /// main one, on a screen this tall. The numbers come after.
    pub(crate) fn show_hosted(&mut self, id: window::Id, page: Option<&str>, screen_height: Option<i32>) -> app::Task<Message> {
        if screen_height.is_some() {
            self.screen_height = screen_height;
            self.screen_height_known = true;
        }
        self.popup = Some(id);
        // The watch ran only while a panel was shown: what changed while none was comes from the
        // shell's service, which read it off the UI (this reads no disk).
        self.adopt_settings(sensors::settings());
        self.timers.disk = None;
        self.timers.procs = None;
        let page = page.map_or_else(Task::none, |page| self.turn_to(page));
        // Fresh numbers, and the processes, at once: the shell's sensors wake as the panel opens and
        // read all (a reading from before, made for the bar, is not taken as the first one).
        let before = sensors::latest();
        if self.now.is_none() {
            self.taken = before.clone();
        }
        sensors::set_panel_open(true);
        // The weather, if it's old.
        let weather = self.weather_tick(false);
        Task::batch([page, Self::await_fresh(before), weather])
    }

    /// Hides from the host's surface, and has it destroyed.
    pub(crate) fn close_hosted(&mut self) -> app::Task<Message> {
        self.close_popup()
    }

    /// Turns to the arranging (`edit`) or to choosing the weather's place
    /// (`place`, "Curitiba" searched, as for screenshots).
    pub(crate) fn turn_to(&mut self, page: &str) -> app::Task<Message> {
        match page {
            "edit" => {
                self.editing = true;
                self.asking_end = None;
                Task::none()
            }
            "place" => {
                self.place_editing = true;
                self.place_input = "Curitiba".into();
                self.place_results = None;
                self.place_searching = false;
                <Self as cosmic::Application>::update(self, Message::SearchPlace)
            }
            _ => Task::none(),
        }
    }
}

/// Watches `io.github.Aenes0.CosmicCentral.Monitor` so bar applets and the
/// hosted Monitor popup reload settings immediately when changed from the
/// Control Panel or another screen.
fn monitor_settings_subscription() -> Subscription<()> {
    Subscription::run_with("monitor-settings", |_| {
        cosmic::iced::stream::channel(4, |output: futures::channel::mpsc::Sender<()>| async move {
            let watcher = cosmic::cosmic_config::Config::new(APP_ID, 1)
                .ok()
                .and_then(|cfg| {
                    let output = std::sync::Mutex::new(output);
                    cfg.watch(move |_, _| {
                        if let Ok(mut tx) = output.lock() {
                            _ = tx.try_send(());
                        }
                    })
                    .ok()
                });
            futures::future::pending::<()>().await;
            drop(watcher);
        })
    })
}

fn popup_limits(max_height: f32) -> Limits {
    Limits::NONE
        .min_width(WIDTH)
        .max_width(WIDTH)
        .min_height(1.0)
        .max_height(max_height)
}

/// A number with the decimal mark the language uses.
pub(crate) fn decimal(value: f64, digits: usize) -> String {
    let text = format!("{value:.digits$}");
    if texts::texts().comma { text.replace('.', ",") } else { text }
}

/// Bytes in the unit that fits: 812 MB, 1,4 GB.
pub(crate) fn bytes(value: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = value;
    let mut unit = 0;
    while value >= 1000.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    let digits = if unit == 0 || value >= 100.0 { 0 } else if value >= 10.0 { 1 } else { 1 };
    format!("{} {}", decimal(value, digits), UNITS[unit])
}

/// Bytes a second, short for the bar: 1,2M, 34K; never more than three
/// digits, for the bar's room.
pub(crate) fn rate_short(value: f32) -> String {
    let value = f64::from(value);
    if value >= 1000.0 * 1024.0 {
        format!("{}M", decimal(value / 1024.0 / 1024.0, if value >= 10.0 * 1024.0 * 1024.0 { 0 } else { 1 }))
    } else if value >= 1024.0 {
        format!("{}K", decimal(value / 1024.0, 0))
    } else if value >= 1000.0 {
        "1K".to_owned()
    } else {
        format!("{}B", decimal(value, 0))
    }
}

/// Seconds as 3 d 4 h, or 4 h 12 min.
pub(crate) fn uptime(seconds: f64) -> String {
    let minutes = (seconds / 60.0) as u64;
    let (days, hours, minutes) = (minutes / 1440, minutes / 60 % 24, minutes % 60);
    if days > 0 {
        format!("{days} d {hours} h")
    } else if hours > 0 {
        format!("{hours} h {minutes} min")
    } else {
        format!("{minutes} min")
    }
}

impl cosmic::Application for Monitor {
    type Message = Message;
    type Executor = cosmic::SingleThreadExecutor;
    type Flags = ();
    const APP_ID: &'static str = APP_ID;

    fn init(mut core: app::Core, _flags: ()) -> (Self, app::Task<Message>) {
        // See-through, but no blur behind: the theme stays transparent while any
        // kind is set, and only layer surfaces, which there are none of here, blur.
        core.set_auto_blur(cosmic::core::Auto::System.into());
        let settings = Settings::load();
        let hello = Hello {
            version: PROTO_VERSION,
            client: Client::Monitor,
            output: core.applet.output_name.clone(),
            pid: std::process::id(),
            env: client::own_env(),
        };
        let mut monitor = Self {
            core,
            hello: Some(hello),
            tariff_input: settings.tariff.map(|t| decimal(t, 2)).unwrap_or_default(),
            rest_input: if settings.rest_watts > 0.0 { decimal(settings.rest_watts, 0) } else { String::new() },
            bar_models: bar_models(&settings),
            thermometer_model: thermometer_model(&settings),
            settings,
            info: sample::info(),
            ..Self::default()
        };
        // COSMIC_MONITOR_PREVIEW=1 opens the popup by itself, for screenshots;
        // =edit, on the arranging; =place, on choosing the weather's place. COSMIC_QS_PREVIEW_OUTPUT=DP-3 keeps it to
        // the panel on that screen.
        let on_output = std::env::var("COSMIC_QS_PREVIEW_OUTPUT").map_or(true, |output| {
            std::env::var("COSMIC_PANEL_OUTPUT").is_ok_and(|panel| panel == output)
        });
        let preview = std::env::var("COSMIC_MONITOR_PREVIEW").ok().filter(|_| on_output);
        monitor.editing = preview.as_deref() == Some("edit");
        // =place, on choosing where the weather is, "Curitiba" searched.
        if preview.as_deref() == Some("place") {
            monitor.place_editing = true;
            monitor.place_input = "Curitiba".into();
        }
        let task = match preview {
            // Shown by the shell's panels, on this bar's screen.
            Some(page) => Task::future(async move {
                tokio::time::sleep(Duration::from_millis(2500)).await;
                cosmic::action::app(Message::OpenPanel(page))
            }),
            None => Task::none(),
        };
        let weather = monitor.weather_tick(false);
        let search = if monitor.place_editing {
            Task::future(async { cosmic::action::app(Message::SearchPlace) })
        } else {
            Task::none()
        };
        (monitor, Task::batch([task, weather, search]))
    }

    fn core(&self) -> &app::Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut app::Core {
        &mut self.core
    }

    fn style(&self) -> Option<iced::theme::Style> {
        Some(cosmic::applet::style())
    }

    fn update(&mut self, message: Message) -> app::Task<Message> {
        match message {
            Message::Tick => {
                self.settings_tick();
                if self.hosted {
                    self.adopt_settings(sensors::settings());
                    self.take_latest();
                } else if self.now.is_some()
                    && self.fed_at.is_none_or(|at| at.elapsed() >= feed_timeout(self.settings.poll_secs))
                {
                    // Nothing from the shell for a while: no numbers rather than old ones.
                    self.now = None;
                    self.rates = Rates::default();
                    self.timers = ComponentTimers::default();
                }
            }
            Message::Reading(reading) => {
                self.fed_at = Some(Instant::now());
                self.take(*reading);
            }
            Message::Fresh => self.take_latest(),
            Message::Shell(ClientEvent::Ready(handle)) => {
                // The shell sends the sensors to who subscribes (again after a reconnect: the
                // connection resends it).
                handle.send(AppletCmd::Subscribe(vec![Topic::Sensors]));
                self.shell = Some(handle);
            }
            Message::Shell(ClientEvent::Up | ClientEvent::Down) => {}
            Message::Shell(ClientEvent::Event(ShellEvent::Feed {
                topic: Topic::Sensors,
                body,
                ..
            })) => match serde_json::from_value::<Reading>(body) {
                Ok(reading) => return self.update(Message::Reading(Box::new(reading))),
                Err(err) => tracing::warn!("a sensors reading from the shell was not understood: {err}"),
            },
            Message::Shell(ClientEvent::Event(_)) => {}
            Message::OpenPanel(page) => self.ask_shell(PanelAction::Open(page)),
            Message::Surface(action) => return cosmic::task::message(cosmic::Action::Surface(action)),
            Message::TogglePopup => {
                // On the bar, the host shows it; hosted, the host opens it.
                if !self.hosted {
                    self.ask_shell(PanelAction::Toggle);
                    return Task::none();
                }
                if self.popup.is_some() {
                    return self.close_popup();
                }
            }
            Message::PanelPress(id) => {
                let just_closed = self.closed_at.is_some_and(|at| at.elapsed() < Duration::from_millis(250));
                if Some(id) == self.core.main_window_id() && !just_closed {
                    return self.update(Message::TogglePopup);
                }
            }
            Message::Closed(id) => {
                if self.popup == Some(id) {
                    self.closed_at = Some(Instant::now());
                    self.popup = None;
                    self.panel_closed();
                    self.editing = false;
                    self.asking_end = None;
                }
            }
            Message::Output(name, height) => {
                let panel = std::env::var("COSMIC_PANEL_OUTPUT").unwrap_or_default();
                if name.as_deref() == Some(panel.as_str())
                    || (panel.is_empty() || panel == "all") && self.screen_height.is_none()
                {
                    if !self.screen_height_known {
                        self.screen_height = height;
                    }
                    if let Some(name) = name.filter(|_| !self.screen_height_known) {
                        return Task::future(async move {
                            cosmic::action::app(Message::ScreenHeight(crate::central::services::screen_height(name).await))
                        });
                    }
                }
            }
            Message::ScreenHeight(height) => {
                if height.is_some() {
                    self.screen_height = height;
                    self.screen_height_known = true;
                }
            }
            Message::Edit(on) => {
                if on {
                    crate::central::app::spawn_control_panel_section(Some("monitor"));
                    return self.close_hosted();
                }
                self.editing = false;
                self.asking_end = None;
                self.timers.procs = None;
                self.refresh_processes();
            }
            Message::CycleCardMode(panel) => {
                let next = self.settings.cycle_card_mode(panel);
                if panel == Panel::Processes && next != CardMode::Hidden {
                    self.timers.procs = None;
                    self.refresh_processes();
                }
            }
            Message::SetCardMode(panel, mode) => {
                self.settings.set_card_mode(panel, mode);
                if panel == Panel::Processes && mode != CardMode::Hidden {
                    self.timers.procs = None;
                    self.refresh_processes();
                }
            }
            Message::Shift(panel, down) => self.settings.shift(panel, down),
            Message::ToggleBar(item) => self.settings.toggle_bar(item),
            Message::BarMode(item, entity) => {
                if let Some((_, model)) = self.bar_models.iter_mut().find(|(i, _)| *i == item) {
                    model.activate(entity);
                    if let Some(mode) = model.data::<BarMode>(entity).copied() {
                        self.settings.set_bar_mode(item, mode);
                    }
                }
            }
            Message::ThermometerMode(entity) => {
                self.thermometer_model.activate(entity);
                if let Some(mode) = self.thermometer_model.data::<BarMode>(entity).copied() {
                    self.settings.set_thermometer(mode);
                }
            }
            Message::ResetLayout => {
                self.settings.reset();
                self.bar_models = bar_models(&self.settings);
                self.thermometer_model = thermometer_model(&self.settings);
            }
            Message::ToggleEnergySettings => self.energy_settings = !self.energy_settings,
            Message::TariffInput(text) => {
                let value = text.trim().replace(',', ".").parse::<f64>().ok();
                self.settings.set_tariff(value);
                self.tariff_input = text;
            }
            Message::RestInput(text) => {
                let value = text.trim().replace(',', ".").parse::<f64>().unwrap_or(0.0);
                self.settings.set_rest_watts(value);
                self.rest_input = text;
            }
            Message::ResetEnergy => self.meter.reset(),
            Message::Sort(sort) => self.settings.click_proc_sort(sort),
            Message::AskEnd(name) => self.asking_end = name,
            Message::End(name) => {
                self.asking_end = None;
                if let Some(group) = self.rates.groups.iter().find(|g| g.name == name) {
                    for pid in &group.pids {
                        sample::terminate(*pid);
                    }
                }
                self.timers.procs = None;
                self.refresh_processes();
            }
            Message::WeatherTick => return self.weather_tick(false),
            Message::WeatherFetched(fetched, tried) => {
                self.weather_fetching = false;
                match fetched {
                    Some(fetched) => {
                        self.weather = Some(*fetched);
                        self.weather_seen = weather::modified();
                        self.weather_failed_at = None;
                    }
                    None if tried => self.weather_failed_at = Some(Instant::now()),
                    // Another applet is at it: its file, at the next tick.
                    None => {}
                }
            }
            Message::CycleWeatherMode => {
                self.settings.cycle_weather_mode();
            }
            Message::EditPlace(editing) => {
                self.place_editing = editing;
                self.place_input.clear();
                self.place_results = None;
                self.place_searching = false;
            }
            Message::PlaceInput(text) => self.place_input = text,
            Message::SearchPlace => {
                let query = self.place_input.trim().to_owned();
                if query.is_empty() || self.place_searching {
                    return Task::none();
                }
                self.place_searching = true;
                return Task::future(async move {
                    cosmic::action::app(Message::PlacesFound(weather::place::search(query).await))
                });
            }
            Message::PlacesFound(places) => {
                self.place_searching = false;
                self.place_results = Some(places);
            }
            Message::PickPlace(place) => {
                config::set_weather_place(&place);
                self.place_editing = false;
                self.place_results = None;
                self.place_input.clear();
                self.weather_failed_at = None;
                return self.weather_tick(true);
            }
            Message::SettingsChanged => {
                self.settings_stale = true;
                self.settings_tick();
                return self.weather_tick(false);
            }
            Message::None => {}
        }
        Task::none()
    }

    fn subscription(&self) -> Subscription<Message> {
        // A second while looked at; configured interval (default 5s) while not,
        // for the bar and the energy, which counts all the time.
        let every = if self.popup.is_some() {
            Duration::from_secs(1)
        } else {
            Duration::from_secs(self.settings.poll_secs.clamp(1, 30))
        };
        // The sensors come from the shell, over its socket: an applet on the bar reads nothing itself.
        let shell = match &self.hello {
            Some(hello) if !self.hosted => client::subscription(hello.clone()).map(Message::Shell),
            _ => Subscription::none(),
        };
        Subscription::batch([
            shell,
            iced::time::every(every).map(|_| Message::Tick),
            iced::time::every(WEATHER_TICK).map(|_| Message::WeatherTick),
            monitor_settings_subscription().map(|()| Message::SettingsChanged),
            event::listen_with(|event, _, _| {
                use iced::event::wayland::{Event as Wayland, OutputEvent};
                match event {
                    iced::Event::PlatformSpecific(iced::event::PlatformSpecific::Wayland(Wayland::Output(
                        OutputEvent::Created(Some(info)) | OutputEvent::InfoUpdate(info),
                        _,
                    ))) => Some(Message::Output(info.name.clone(), info.logical_size.map(|(_, h)| h))),
                    _ => None,
                }
            }),
            event::listen_with(|event, _, id| match event {
                iced::Event::Mouse(iced::mouse::Event::ButtonPressed(iced::mouse::Button::Left)) => {
                    Some(Message::PanelPress(id))
                }
                _ => None,
            }),
        ])
    }

    fn view(&self) -> Element<'_, Message> {
        let applet = &self.core.applet;
        let size = applet.suggested_size(true).0;
        let (major, minor) = applet.suggested_padding(true);
        let horizontal = applet.is_horizontal();
        let now = self.now.as_ref();
        // Each item: its icon, in its color, and its numbers on one line, as
        // wide as the widest they can be (a template under each, unseen, in
        // the same font), so the bar doesn't shift or wrap as they change.
        // A number past its limit in amber; the power smaller, the network
        // too and stacked.
        let dark = theme::active().cosmic().is_dark;
        let item = |icon: widget::icon::Handle,
                    hue: chart::Hue,
                    parts: Vec<(String, &'static str, bool)>,
                    look: Look|
         -> Element<'_, Message> {
            let icon = widget::icon::icon(icon)
                .size(size)
                .class(theme::Svg::Custom(std::rc::Rc::new(move |theme| {
                    iced::widget::svg::Style { color: Some(hue.color(theme.cosmic().is_dark)) }
                })));
            let one_line = iced::widget::text::Wrapping::None;
            let text = |text: String| {
                if look == Look::Normal { applet.text(text) } else { widget::text::caption(text) }
            };
            let hot = |past: bool| {
                if past {
                    theme::Text::Color(chart::Hue::Warm.color(dark))
                } else {
                    theme::Text::Default
                }
            };
            let numbers = |number: String, widest: &str, past: bool| {
                iced::widget::stack(vec![
                    text(widest.to_owned())
                        .wrapping(one_line)
                        .class(theme::Text::Color(iced::Color::TRANSPARENT))
                        .into(),
                    text(number).wrapping(one_line).class(hot(past)).into(),
                ])
            };
            if horizontal && look == Look::Stacked {
                // Tight, so the two lines fit the bar.
                let lines: Vec<Element<'_, Message>> =
                    parts.into_iter().map(|(n, widest, past)| numbers(n, widest, past).into()).collect();
                return widget::row::with_children(vec![
                    icon.into(),
                    widget::column::with_children(lines).spacing(-2).into(),
                ])
                .spacing(4)
                .align_y(Alignment::Center)
                .into();
            }
            if horizontal {
                let mut row = widget::row::with_capacity(parts.len() + 1).push(icon);
                for (at, (number, widest, past)) in parts.into_iter().enumerate() {
                    // Between the numbers, a space of their own.
                    let space = if at > 0 { " " } else { "" };
                    row = row.push(numbers(format!("{space}{number}"), &format!("{space}{widest}"), past));
                }
                row.spacing(4).align_y(Alignment::Center).into()
            } else {
                let past = parts.iter().any(|(_, _, past)| *past);
                let numbers: Vec<String> = parts.into_iter().map(|(number, ..)| number).collect();
                widget::column::with_children(vec![
                    icon.into(),
                    widget::text::caption(numbers.join(" ")).wrapping(one_line).class(hot(past)).into(),
                ])
                .align_x(Alignment::Center)
                .into()
            }
        };
        let tinted = |icon: widget::icon::Handle, px: u16, hue: chart::Hue| {
            widget::icon::icon(icon).size(px).class(theme::Svg::Custom(std::rc::Rc::new(move |theme| {
                iced::widget::svg::Style { color: Some(hue.color(theme.cosmic().is_dark)) }
            })))
        };
        // An icon the height of a line of small text, for the power and the network.
        let small = ((f32::from(size) * 0.6).round() as u16).max(10);
        // A small icon and its number, as wide as the widest number can be.
        let inline = |icon: widget::icon::Handle, hue: chart::Hue, number: String, widest: &'static str| -> Element<'_, Message> {
            let one_line = iced::widget::text::Wrapping::None;
            widget::row::with_children(vec![
                tinted(icon, small, hue).into(),
                iced::widget::stack(vec![
                    widget::text::caption(widest)
                        .wrapping(one_line)
                        .class(theme::Text::Color(iced::Color::TRANSPARENT))
                        .into(),
                    widget::text::caption(number).wrapping(one_line).into(),
                ])
                .into(),
            ])
            .spacing(2)
            .align_y(Alignment::Center)
            .into()
        };
        // A use as five dots under its icon, the numbers on hover; the icon
        // amber past its limit.
        // `thermometer`: beside the icon, red or not (see `dots::thermometer`).
        let dotted = |icon: widget::icon::Handle,
                      hue: chart::Hue,
                      percent: f32,
                      past: bool,
                      thermometer: Option<bool>,
                      tip: String|
         -> Element<'_, Message> {
            let hue = if past { chart::Hue::Warm } else { hue };
            let mut top = widget::row::with_capacity(2).push(tinted(icon, size, hue));
            if let Some(red) = thermometer {
                let hue = if red { chart::Hue::Hot } else { chart::Hue::Fine };
                let mut thermometer = widget::icon::icon(panels::icon_thermometer()).size(small);
                if red {
                    thermometer = thermometer.class(theme::Svg::Custom(std::rc::Rc::new(move |theme| {
                        iced::widget::svg::Style { color: Some(hue.color(theme.cosmic().is_dark)) }
                    })));
                }
                top = top.push(thermometer);
            }
            let content = widget::column::with_children(vec![
                top.spacing(1).align_y(Alignment::End).into(),
                dots::view(percent, size, dark),
            ])
            .spacing(3)
            .align_x(Alignment::Center);
            applet
                .applet_tooltip::<Message>(content, tip, self.popup.is_some(), Message::Surface, None)
                .into()
        };
        let mut items: Vec<Element<'_, Message>> = Vec::new();
        for bar_item in BarItem::ALL {
            if !self.on_bar(bar_item) {
                continue;
            }
            let (usage_past, temp_past) = self.past_limits(bar_item);
            // Hot now or lately: the thermometer stays as long as the item would.
            let hot = temp_past || self.lingers(bar_item, Part::Temp);
            match bar_item {
                BarItem::Weather => {
                    if let Some(weather) = &self.weather {
                        let light = weather.light(chrono::Utc::now().timestamp());
                        let icon = weather::scene::Icon {
                            sky: weather.now.sky,
                            day: light.time != weather::scene::Time::Night,
                            size: f32::from(size),
                            moving: false,
                            on_panel: true,
                            moon: light.moon,
                            south: light.south,
                        }
                        .view();
                        let temp = format!("{:.0}°", weather.now.temp);
                        let one_line = iced::widget::text::Wrapping::None;
                        items.push(if horizontal {
                            widget::row::with_children(vec![
                                icon,
                                iced::widget::stack(vec![
                                    applet
                                        .text("-00°")
                                        .wrapping(one_line)
                                        .class(theme::Text::Color(iced::Color::TRANSPARENT))
                                        .into(),
                                    applet.text(temp).wrapping(one_line).into(),
                                ])
                                .into(),
                            ])
                            .spacing(4)
                            .align_y(Alignment::Center)
                            .into()
                        } else {
                            widget::column::with_children(vec![
                                icon,
                                widget::text::caption(temp).wrapping(one_line).into(),
                            ])
                            .align_x(Alignment::Center)
                            .into()
                        });
                    }
                }
                BarItem::Cpu => {
                    let temp = now.and_then(|n| panels::cpu_temp(&n.chips));
                    let thermometer = dots::thermometer(self.settings.thermometer, hot, temp.is_some());
                    items.push(dotted(
                        panels::icon_cpu(),
                        chart::Hue::Cpu,
                        self.rates.cpu,
                        usage_past || (temp_past && thermometer.is_none()),
                        thermometer,
                        dots::usage_tip("CPU", self.rates.cpu, temp),
                    ));
                }
                BarItem::Gpu => {
                    if let Some(gpu) = now.and_then(|n| n.gpu.as_ref()) {
                        let thermometer = dots::thermometer(self.settings.thermometer, hot, gpu.temp.is_some());
                        items.push(dotted(
                            panels::icon_gpu(),
                            chart::Hue::Gpu,
                            gpu.usage,
                            usage_past || (temp_past && thermometer.is_none()),
                            thermometer,
                            dots::usage_tip("GPU", gpu.usage, gpu.temp),
                        ));
                    }
                }
                BarItem::Memory => {
                    if let Some(memory) = now.map(|n| &n.memory) {
                        let percent = memory.used as f32 / memory.total.max(1) as f32 * 100.0;
                        let used = format!("{} GB", decimal(memory.used as f64 / 1024f64.powi(3), 1));
                        items.push(dotted(
                            panels::icon_memory(),
                            chart::Hue::Memory,
                            percent,
                            usage_past,
                            None,
                            dots::memory_tip(texts::texts().memory, percent, &used),
                        ));
                    }
                }
                BarItem::Power => {
                    if let Some(watts) = self.total_watts() {
                        items.push(if horizontal {
                            inline(panels::icon_bolt(), chart::Hue::Energy, format!("{watts:.0} W"), "0000 W")
                        } else {
                            item(panels::icon_bolt(), chart::Hue::Energy, vec![(format!("{watts:.0} W"), "0000 W", false)], Look::Small)
                        });
                    }
                }
                BarItem::Network => items.push(if horizontal {
                    // An arrow on each line instead of the big icon: narrower.
                    widget::column::with_children(vec![
                        inline(panels::icon_down(), chart::Hue::Download, rate_short(self.rates.down), "999K"),
                        inline(panels::icon_up(), chart::Hue::Upload, rate_short(self.rates.up), "999K"),
                    ])
                    .spacing(-2)
                    .into()
                } else {
                    item(
                        crate::central::tiles::icon("network-transmit-receive-symbolic"),
                        chart::Hue::Download,
                        vec![
                            (format!("↓{}", rate_short(self.rates.down)), "↓999K", false),
                            (format!("↑{}", rate_short(self.rates.up)), "↑999K", false),
                        ],
                        Look::Stacked,
                    )
                }),
            }
        }
        if items.is_empty() {
            items.push(
                widget::icon::icon(crate::central::tiles::icon("utilities-system-monitor-symbolic"))
                    .size(size)
                    .into(),
            );
        }
        let gap = 10;
        let content: Element<'_, Message> = if horizontal {
            widget::row::with_children(items).spacing(gap).align_y(Alignment::Center).into()
        } else {
            widget::column::with_children(items).spacing(gap).align_x(Alignment::Center).into()
        };
        // As tall as the bar, padding and all, the numbers centered in it: the
        // network's two lines take more than the icon's height, but not the
        // bar's, which they would otherwise stretch.
        let content = if horizontal {
            widget::container(content).center_y(Length::Fixed(f32::from(size + 2 * minor)))
        } else {
            widget::container(content).padding([0, minor])
        };
        let button = button::custom(content)
        .padding(if horizontal { [0, major] } else { [major, 0] })
        .class(theme::Button::AppletIcon)
        .on_press(Message::None);
        let mut limits = iced::Limits::NONE.min_width(1.0).min_height(1.0);
        if let Some(b) = applet.suggested_bounds {
            if b.width as i32 > 0 {
                limits = limits.max_width(b.width);
            }
            if b.height as i32 > 0 {
                limits = limits.max_height(b.height);
            }
        }
        applet.autosize_window(button).limits(limits).into()
    }

    fn view_window(&self, id: window::Id) -> Element<'_, Message> {
        if self.popup != Some(id) {
            return widget::text("").into();
        }
        crate::central::timing::viewed("monitor");
        let content = if self.editing { self.edit_view() } else { self.main_view() };
        // Within a popup's limits still, on the host's surface as big as
        // the screen: as tall as the screen allows.
        let limits = popup_limits(self.max_height());
        widget::container(widget::container(content).width(Length::Fixed(WIDTH)))
            .max_width(limits.max().width)
            .max_height(limits.max().height)
            .into()
    }

    fn on_close_requested(&self, id: window::Id) -> Option<Message> {
        Some(Message::Closed(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_changed_on_disk_are_read_once_and_not_while_editing() {
        let mut monitor = Monitor::default();
        // Nothing changed: nothing to read.
        assert!(!monitor.take_settings_change());

        // Changed while the edit page is open: kept for when it closes, not lost.
        monitor.settings_stale = true;
        monitor.editing = true;
        assert!(!monitor.take_settings_change());
        assert!(monitor.settings_stale);
        monitor.editing = false;
        assert!(monitor.take_settings_change());
        // Read: not read again until the watch says so.
        assert!(!monitor.take_settings_change());
    }

    fn offered(rev: u64, poll_secs: u64) -> Option<(u64, Arc<Settings>)> {
        Some((rev, Arc::new(Settings { poll_secs, ..Settings::default() })))
    }

    #[test]
    fn the_settings_the_shell_offers_are_adopted_when_their_revision_is_new() {
        let mut monitor = Monitor::default();
        monitor.adopt_settings(offered(5, 7));
        assert_eq!((monitor.settings_rev, monitor.settings.poll_secs), (5, 7));

        // The same revision again: not applied again (what the monitor changed since stays).
        monitor.settings.poll_secs = 9;
        monitor.adopt_settings(offered(5, 7));
        assert_eq!(monitor.settings.poll_secs, 9);

        // A newer one, or none at all.
        monitor.adopt_settings(offered(6, 11));
        assert_eq!((monitor.settings_rev, monitor.settings.poll_secs), (6, 11));
        monitor.adopt_settings(None);
        assert_eq!(monitor.settings.poll_secs, 11);
    }

    #[test]
    fn the_settings_the_shell_offers_wait_while_the_edit_page_is_open() {
        let mut monitor = Monitor::default();
        monitor.editing = true;
        monitor.adopt_settings(offered(3, 13));
        assert_eq!((monitor.settings_rev, monitor.settings.poll_secs), (0, Settings::default().poll_secs));
        // Closed: the next offer of the same revision is taken (it was never applied).
        monitor.editing = false;
        monitor.adopt_settings(offered(3, 13));
        assert_eq!((monitor.settings_rev, monitor.settings.poll_secs), (3, 13));
    }

    #[test]
    fn opening_the_hosted_panel_does_not_read_the_settings_from_disk() {
        // A value no config on this machine has: a read from disk would put the user's in its place.
        let mut monitor = hosted_for_test();
        monitor.settings.poll_secs = 77;
        let _tasks = monitor.show_hosted(window::Id::unique(), None, Some(1080));
        sensors::set_panel_open(false);
        assert_eq!(monitor.settings.poll_secs, 77);
        assert!(!monitor.settings_stale);
    }

    #[test]
    fn past_its_limit_the_item_shows_and_the_others_not() {
        let mut monitor = Monitor::default();
        monitor.over_at.insert((BarItem::Cpu, Part::Temp), Instant::now());

        assert!(monitor.on_bar(BarItem::Cpu));
        assert!(!monitor.on_bar(BarItem::Gpu));
    }

    #[test]
    fn a_part_hides_once_it_has_been_back_under_long_enough() {
        let mut monitor = Monitor::default();
        let long_ago = Instant::now() - OVER_LINGER - Duration::from_secs(1);
        monitor.over_at.insert((BarItem::Cpu, Part::Usage), long_ago);

        assert!(!monitor.on_bar(BarItem::Cpu));
    }

    #[test]
    fn always_shows_whatever_the_use() {
        let mut monitor = Monitor::default();
        monitor.settings.bar_modes.insert(BarItem::Cpu, BarMode::Always);

        assert!(monitor.on_bar(BarItem::Cpu));
    }

    #[test]
    fn sort_groups_orders_by_cpu_ram_gpu_and_case_insensitive_name() {
        let items = vec![
            Group { name: "zed".into(), cpu: 5.0, memory: 400, gpu_pct: 10.0, gpu_mem_mb: 256, pids: vec![1], mine: true },
            Group { name: "Alpha".into(), cpu: 25.0, memory: 100, gpu_pct: 0.0, gpu_mem_mb: 512, pids: vec![2], mine: true },
            Group { name: "blender".into(), cpu: 15.0, memory: 800, gpu_pct: 42.0, gpu_mem_mb: 1024, pids: vec![3], mine: true },
            Group { name: "chrome".into(), cpu: 15.0, memory: 600, gpu_pct: 0.0, gpu_mem_mb: 128, pids: vec![4], mine: true },
        ];

        let mut by_cpu: Vec<&Group> = items.iter().collect();
        sort_groups(&mut by_cpu, ProcSort::Cpu, false);
        let names: Vec<&str> = by_cpu.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, vec!["Alpha", "blender", "chrome", "zed"]);

        let mut by_ram: Vec<&Group> = items.iter().collect();
        sort_groups(&mut by_ram, ProcSort::Ram, false);
        let names: Vec<&str> = by_ram.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, vec!["blender", "chrome", "zed", "Alpha"]);

        let mut by_gpu: Vec<&Group> = items.iter().collect();
        sort_groups(&mut by_gpu, ProcSort::Gpu, false);
        let names: Vec<&str> = by_gpu.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, vec!["blender", "zed", "Alpha", "chrome"]);

        let mut by_name_asc: Vec<&Group> = items.iter().collect();
        sort_groups(&mut by_name_asc, ProcSort::Name, true);
        let names: Vec<&str> = by_name_asc.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, vec!["Alpha", "blender", "chrome", "zed"]);

        let mut by_name_desc: Vec<&Group> = items.iter().collect();
        sort_groups(&mut by_name_desc, ProcSort::Name, false);
        let names: Vec<&str> = by_name_desc.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, vec!["zed", "chrome", "blender", "Alpha"]);
    }

    #[test]
    fn component_timers_honor_per_component_intervals() {
        let mut settings = Settings::default();
        settings.cpu_secs = 1;
        settings.gpu_secs = 5;
        settings.ram_secs = 10;
        settings.disk_secs = 5;
        settings.net_secs = 2;
        settings.procs_secs = 10;

        let t0 = Instant::now();
        let timers = ComponentTimers {
            cpu: Some(t0),
            gpu: Some(t0),
            ram: Some(t0),
            disk: Some(t0),
            net: Some(t0),
            procs: Some(t0),
        };

        // At +2s: only CPU (1s) and Net (2s) are due.
        let (cpu, gpu, ram, disk, net, procs) =
            timers.due(t0 + Duration::from_secs(2), &settings, true, true);
        assert!(cpu);
        assert!(!gpu);
        assert!(!ram);
        assert!(!disk);
        assert!(net);
        assert!(!procs);

        // At +5s: CPU, GPU, Disk, Net are due; RAM and Procs still wait for 10s.
        let (cpu, gpu, ram, disk, net, procs) =
            timers.due(t0 + Duration::from_secs(5), &settings, true, true);
        assert!(cpu);
        assert!(gpu);
        assert!(!ram);
        assert!(disk);
        assert!(net);
        assert!(!procs);

        // With full=false and want_procs=false, disk and procs are never due.
        let (_, _, _, disk, _, procs) =
            timers.due(t0 + Duration::from_secs(30), &settings, false, false);
        assert!(!disk);
        assert!(!procs);
    }

    #[test]
    fn take_preserves_cached_values_when_component_not_sampled() {
        let mut monitor = Monitor::default();
        let t0 = Instant::now();
        let first = Reading {
            at: t0,
            sampled: sample::Sampled::default(),
            cpu: vec![sample::CpuTimes { busy: 100, total: 1000 }],
            frequency: Some((3500.0, 4200.0)),
            memory: sample::Memory { total: 64_000, used: 16_000, ..Default::default() },
            chips: Vec::new(),
            gpu: Some(sample::Gpu { name: "RTX".into(), usage: 25.0, ..Default::default() }),
            disks: Vec::new(),
            mounts: Vec::new(),
            net: (10_000, 5_000),
            route: Some(("eth0".into(), Some("192.168.1.2".into()))),
            rapl: None,
            load: [1.0, 0.5, 0.25],
            uptime: 3600.0,
            tasks: 200,
            procs: None,
            procs_cpu_total: None,
        };
        monitor.take(first);

        // Second tick: only CPU sampled; RAM, GPU, Net must keep previous values.
        let second = Reading {
            at: t0 + Duration::from_secs(1),
            sampled: sample::Sampled {
                cpu: true,
                gpu: false,
                ram: false,
                disk: false,
                net: false,
                procs: false,
            },
            cpu: vec![sample::CpuTimes { busy: 150, total: 1100 }],
            frequency: Some((3600.0, 4300.0)),
            memory: sample::Memory::default(),
            chips: Vec::new(),
            gpu: None,
            disks: Vec::new(),
            mounts: Vec::new(),
            net: (0, 0),
            route: None,
            rapl: None,
            load: [1.2, 0.6, 0.3],
            uptime: 3601.0,
            tasks: 201,
            procs: None,
            procs_cpu_total: None,
        };
        monitor.take(second);

        let now = monitor.now.as_ref().unwrap();
        assert!((monitor.rates.cpu - 50.0).abs() < 0.1);
        assert_eq!(now.memory.used, 16_000);
        assert_eq!(now.gpu.as_ref().unwrap().usage, 25.0);
        assert_eq!(now.net, (10_000, 5_000));
        assert_eq!(now.route.as_ref().unwrap().0, "eth0");
    }

    /// A Monitor as the panels' host makes it, with a real reading of this machine and the
    /// charts' history full, and without reading or writing the user's settings.
    fn hosted_for_test() -> Monitor {
        let mut monitor = Monitor { hosted: true, info: sample::info(), ..Monitor::default() };
        monitor.now = Some(sample::reading(sample::Depth {
            full: true,
            cpu: true,
            gpu_sample: false,
            ram: true,
            disk: true,
            net: true,
            procs: true,
            gpu_energy: false,
        }));
        for (n, history) in [
            &mut monitor.history.cpu,
            &mut monitor.history.gpu,
            &mut monitor.history.memory,
            &mut monitor.history.down,
            &mut monitor.history.up,
            &mut monitor.history.read,
            &mut monitor.history.write,
            &mut monitor.history.power,
        ]
        .into_iter()
        .enumerate()
        {
            history.extend((0..HISTORY).map(|i| ((i * (n + 3)) % 97) as f32));
        }
        monitor
    }

    /// MEASURE: what the Monitor's first mounting costs on the UI thread (the surface's
    /// confirmation window is `surfaces::CONFIRM`). Prints the numbers (`--nocapture`).
    #[test]
    fn measure_the_first_mount_of_the_monitor() {
        use crate::central::app::probe;
        // As the host's start-up does, off the UI thread (here, before the mounting).
        crate::central::services::build_symbol_index();
        let mut monitor = hosted_for_test();
        let id = window::Id::unique();
        let t = Instant::now();
        let _tasks = monitor.show_hosted(id, None, Some(1080));
        println!("MEASURE monitor: show_hosted() on the UI thread {:.1} ms", probe::ms(t));
        sensors::set_panel_open(false);
        probe::warm_fonts();
        let mut renderer = probe::renderer();
        let mut cache = cosmic::iced::runtime::user_interface::Cache::default();
        for n in 1..=3 {
            let (frame, next) =
                probe::frame(|| cosmic::Application::view_window(&monitor, id), &mut renderer, cache);
            cache = next;
            println!(
                "MEASURE monitor frame #{n}: view {:.1} ms, layout {:.1} ms, raster {:.1} ms = {:.1} ms",
                frame.view, frame.layout, frame.raster, frame.total()
            );
            // Only what does not depend on the machine: a frame that takes seconds is a defect.
            assert!(frame.total() < 5000.0, "the monitor's frame #{n} took {:.0} ms", frame.total());
        }
    }
}
