//! The menu as a part of the shell: how it is built, which surface is its own, and how that surface
//! is kept in step with the shell's machine of transient surfaces.

use super::*;
use crate::shell::{
    part::{Part, owns_any},
    state,
    surfaces::{self, Effect, Input, Kind, Surfaces, Token},
};

/// What the menu reads from the disk and the environment to be built; the rest of its state is
/// made from nothing, so the tests can build it without I/O (`StartMenu::idle_for_test`).
struct Loaded {
    menu_pref: Option<iced::Size>,
    persist_size: bool,
    launched: Vec<(String, i64)>,
    prefs: load::PrefStore,
    groups: groups::Groups,
    all_view: AllView,
    generic_icon: icon::Handle,
    generic_file_icon: icon::Handle,
    user: String,
    avatar: Option<PathBuf>,
    on_top: bool,
    preview_pending: Option<String>,
}

impl Loaded {
    fn read(in_shell: bool) -> Self {
        let saved = load::Prefs::read(config().as_ref());
        let (menu_pref, persist_size) = resize::initial_pref(
            std::env::var("COSMIC_START_MENU_SIZE").ok().as_deref(),
            saved.menu_size,
        );
        // The panel's edge is read here, once, and followed by a watch after it.
        load::follow_panel_anchor();
        Self {
            menu_pref,
            persist_size,
            launched: saved.launched.clone().unwrap_or_default(),
            groups: load_groups(),
            all_view: match saved.all_view {
                Some(1) => AllView::Grid,
                Some(2) => AllView::List,
                _ => AllView::Category,
            },
            generic_icon: named_icon(&["application-default", "application-x-executable"]),
            generic_file_icon: named_icon(&["text-x-generic", "application-octet-stream"]),
            user: user_name(),
            avatar: avatar(),
            on_top: panel_on_top(),
            prefs: load::PrefStore::on_disk(saved),
            // The environment's preview is for a menu run on its own.
            preview_pending: if in_shell { None } else { StartMenu::preview_request() },
        }
    }

    /// Nothing read: the defaults, and icons that are no lookup in the theme.
    #[cfg(test)]
    fn nothing() -> Self {
        Self {
            menu_pref: None,
            persist_size: true,
            launched: Vec::new(),
            prefs: load::PrefStore::nowhere(),
            groups: groups::Groups::default(),
            all_view: AllView::Category,
            generic_icon: icon::from_svg_bytes(Vec::new()),
            generic_file_icon: icon::from_svg_bytes(Vec::new()),
            user: String::new(),
            avatar: None,
            on_top: false,
            preview_pending: None,
        }
    }
}

/// Waits for the apps' index to publish its first revision. False when it will never come (the
/// index's sender is gone): said in the log, since the menu then opens without its apps loaded
/// ahead and reads them at the first opening.
async fn first_index_published(mut index: tokio::sync::watch::Receiver<crate::shell::apps::AppIndex>) -> bool {
    match index.wait_for(|published| published.rev > 0).await {
        Ok(_) => true,
        Err(err) => {
            tracing::warn!("the menu's apps are not read ahead: the apps' index is gone ({err})");
            false
        }
    }
}

/// `work` in a blocking thread; if that thread panics or is cancelled, the log says so and the
/// result is empty (the menu opens without `what`).
async fn blocking_or_default<T: Default + Send + 'static>(
    what: &str,
    work: impl FnOnce() -> T + Send + 'static,
) -> T {
    match tokio::task::spawn_blocking(work).await {
        Ok(done) => done,
        Err(err) => {
            tracing::warn!("{what} are not read ahead: the reading did not finish ({err})");
            T::default()
        }
    }
}

impl StartMenu {
    /// The menu as a part of the shell: built closed (the shell opens it by a command on its
    /// socket), and its surface's focus, confirmation and vanished screen decided by the machine.
    pub fn hosted(mut core: app::Core) -> Self {
        // No frosted glass: libcosmic would blur what is behind the whole surface.
        core.set_auto_blur(Default::default());
        Self::build(core, true)
    }

    /// What the first opening would wait for, done once from the start of the shell: the apps are
    /// read and the recent files listed, off the UI thread, and come to the menu as the messages it
    /// already has for them. `show` then finds the apps in memory and is ready at once, instead of
    /// waiting `CONTENT_WAIT` for a reading that takes longer than that. Call it after the shell's
    /// state exists (`state::init`).
    ///
    /// Once, and nothing after it: no timer, no watch of the menu's own. The apps' service
    /// publishes its first index a moment after it starts, so the reading waits for that one
    /// publication (a single await) and is then the menu's usual `reload_apps`, in a blocking
    /// thread.
    pub fn prewarm() -> app::Task<Message> {
        let index = state::get().apps.clone();
        let first_index = Task::future(first_index_published(index));
        let apps = first_index.then(|published| {
            if published {
                reload_apps(None)
            } else {
                Task::none()
            }
        });
        let recents = Task::perform(
            blocking_or_default("the recent files", load_recents),
            |recents| cosmic::action::app(Message::Recents(recents)),
        );
        Task::batch([apps, recents])
    }

    /// The menu's state, closed. `in_shell` says whether the shell hosts it (see `surfaces`).
    pub(super) fn build(core: app::Core, in_shell: bool) -> Self {
        pointer_stats::init_from_env();
        Self::assemble(core, in_shell, Loaded::read(in_shell))
    }

    /// The menu closed, with nothing read from the disk or the environment (no config, no icon theme,
    /// no user database): for the tests of what it asks of the shell.
    #[cfg(test)]
    pub(super) fn idle_for_test() -> Self {
        Self::assemble(app::Core::default(), true, Loaded::nothing())
    }

    /// The menu's state from what was read: no I/O here.
    fn assemble(core: app::Core, in_shell: bool, loaded: Loaded) -> Self {
        let Loaded {
            menu_pref,
            persist_size,
            launched,
            prefs,
            groups,
            all_view,
            generic_icon,
            generic_file_icon,
            user,
            avatar,
            on_top,
            preview_pending,
        } = loaded;
        let first = resize::effective(menu_pref, resize::limits(0.0, 0.0));
        Self {
            core,
            surface: None,
            shown_at: Instant::now(),
            room: 0.0,
            room_width: 0.0,
            metrics: metrics::metrics(first.width, first.height),
            menu_anchor: None,
            open_offset: 0,
            open_active: None,
            open_groups: Vec::new(),
            drag: drag::Drag::Idle,
            drag_fresh: false,
            drag_targets: Vec::new(),
            drag_gen: 0,
            group_edit: None,
            hidden_at: Instant::now() - Duration::from_secs(1),
            anim: crate::start::anim::Spring::new(0.0),
            anim_last: None,
            closing: false,
            ready: false,
            recents_seen: false,
            apps_rev: None,
            apps: Arc::default(),
            recents: Vec::new(),
            window_icons: Default::default(),
            file_icons: Default::default(),
            generic_icon,
            generic_file_icon,
            launched,
            prefs,
            windows: Vec::new(),
            window_order: Vec::new(),
            preview_hot: None,
            hover: preview::Hover::default(),
            // The environment's preview is for a menu run on its own.
            preview_pending,
            // The shell's, read when the menu shows (see `shell_feed`).
            pinned: Vec::new(),
            groups,
            pinned_expanded: false,
            all_view,
            query: String::new(),
            selected: 0,
            page: Page::Home,
            menu: None,
            uninstall: None,
            last_uninstalled: None,
            preview_uninstall: None,
            user,
            avatar,
            on_top,
            menu_pref,
            pref_before: None,
            resize: resize::Resize::Idle,
            persist_size,
            tools: false,
            last_was_tools: false,
            power_open: false,
            in_shell,
            surfaces: Surfaces::default(),
            surface_seq: 0,
        }
    }

    /// A new surface of `kind` was just created: the machine is told, once, so that the next
    /// command for the same surface is a toggle and an unconfirmed surface is dropped.
    pub(super) fn opened(&mut self, kind: Kind) -> app::Task<Message> {
        if !self.in_shell {
            return Task::none();
        }
        self.surface_seq += 1;
        let asked = surfaces::Request {
            kind,
            token: Token { conn: 0, seq: self.surface_seq },
            output: String::new(),
            key: "start".to_owned(),
        };
        // Whatever it still held of an earlier surface is gone.
        self.forget_surface();
        self.drive(Input::Show(asked, Instant::now()))
    }

    /// The surface is going (or gone) on the menu's own account: the machine forgets it, so the next
    /// `Show` opens instead of toggling it closed. The `Close` it answers with is what is already
    /// being done.
    pub(super) fn forget_surface(&mut self) {
        if self.in_shell {
            _ = self.surfaces.step(Input::Hide {
                conn: 0,
                upto: u64::MAX,
                kind: None,
                at: Instant::now(),
            });
        }
    }

    /// Feeds the machine (hosted only) and does what it asks.
    pub(super) fn drive(&mut self, input: Input) -> app::Task<Message> {
        if !self.in_shell {
            return Task::none();
        }
        let mut tasks = Vec::new();
        let effects = self.surfaces.step(input);
        // A surface the compositor never mapped was dropped by the machine: nobody saw it, so
        // nobody clicked it closed.
        let never_mapped = effects
            .iter()
            .any(|e| matches!(e, Effect::Log(line) if *line == surfaces::NEVER_CONFIRMED));
        for effect in effects {
            match effect {
                Effect::Wake(at) => tasks.push(Task::perform(
                    tokio::time::sleep_until(at.into()),
                    |()| cosmic::action::app(Message::SurfaceTick),
                )),
                Effect::Close => {
                    tasks.push(self.hide());
                    if never_mapped {
                        // The next Super opens the menu at once: the guard against "the click that
                        // closed it" (`CLICK_THAT_CLOSED`) is for a menu that was on the screen.
                        self.hidden_at = Instant::now()
                            .checked_sub(Duration::from_secs(1))
                            .unwrap_or_else(Instant::now);
                    }
                }
                Effect::Log(line) => tracing::debug!("the menu's surface: {line}"),
                // The menu creates its surface and dismisses the others itself.
                Effect::Open(_)
                | Effect::DismissOthers
                | Effect::Prewarm(_)
                | Effect::Retarget(_)
                | Effect::Reveal => {}
            }
        }
        Task::batch(tasks)
    }
}

impl Part for StartMenu {
    fn owns(&self, id: window::Id) -> bool {
        owns_any(&[self.surface], id)
    }

    fn adopt_core(&mut self, core: &app::Core) {
        self.core = core.clone();
        self.core.set_auto_blur(Default::default());
    }

    /// The shell's windows changed: the strip and the groups follow (a hidden menu reads them when
    /// it shows).
    fn windows_changed(&mut self, snapshot: &Arc<crate::shell::windows::Snapshot>) -> app::Task<Message> {
        self.snapshot_changed(snapshot)
    }

    /// A picture of the shell's store changed. The preview draws it from the store, so the update
    /// that carries this call is all the redraw it needs.
    fn thumb_changed(&mut self, _window: &str) -> app::Task<Message> {
        Task::none()
    }
}

/// What the events mean to the menu, the keys of the keyboard with the window they came from.
pub(super) fn keys_with_their_window(
    event: iced::Event,
    status: event::Status,
    window: window::Id,
) -> Option<Message> {
    match super::events::window_event(event, status, window)? {
        message @ (Message::Escape | Message::Move(_) | Message::TypeAhead(_)) => {
            Some(Message::On(window, Box::new(message)))
        }
        message => Some(message),
    }
}

/// A layer surface's first configure (`Opened`): the compositor has it.
pub(super) fn opened(event: iced::Event, _: event::Status, window: window::Id) -> Option<Message> {
    matches!(event, iced::Event::Window(window::Event::Opened { .. })).then_some(Message::Opened(window))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(named: Named) -> iced::Event {
        iced::Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Named(named),
            modified_key: Key::Named(named),
            physical_key: keyboard::key::Physical::Unidentified(keyboard::key::NativeCode::Unidentified),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::default(),
            text: None,
            repeat: false,
        })
    }

    /// How many log events `body` made on this thread.
    fn logged(body: impl FnOnce()) -> usize {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tracing_subscriber::layer::SubscriberExt;
        struct Count(Arc<AtomicUsize>);
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Count {
            fn on_event(&self, _: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let count = Arc::new(AtomicUsize::new(0));
        let subscriber = tracing_subscriber::registry().with(Count(count.clone()));
        tracing::subscriber::with_default(subscriber, body);
        count.load(Ordering::SeqCst)
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap()
    }

    #[test]
    fn the_prewarm_says_so_when_the_apps_index_is_gone() {
        let (tx, rx) = tokio::sync::watch::channel(crate::shell::apps::AppIndex::default());
        drop(tx);
        let runtime = runtime();
        let mut published = true;
        let events = logged(|| published = runtime.block_on(first_index_published(rx)));
        assert!(!published);
        assert_eq!(events, 1);
    }

    #[test]
    fn the_prewarm_says_nothing_when_the_apps_index_publishes() {
        let (tx, rx) = tokio::sync::watch::channel(crate::shell::apps::AppIndex::default());
        let mut next = crate::shell::apps::AppIndex::default();
        next.rev = 1;
        tx.send_replace(next);
        let runtime = runtime();
        let mut published = false;
        let events = logged(|| published = runtime.block_on(first_index_published(rx)));
        assert!(published);
        assert_eq!(events, 0);
    }

    #[test]
    fn a_reading_that_panics_is_logged_and_comes_back_empty() {
        let runtime = runtime();
        let mut got = vec![1];
        let events = logged(|| {
            got = runtime.block_on(blocking_or_default("things", || -> Vec<u8> { panic!("boom") }));
        });
        assert!(got.is_empty());
        assert_eq!(events, 1);
        let mut got = Vec::new();
        let events = logged(|| got = runtime.block_on(blocking_or_default("things", || vec![7u8])));
        assert_eq!(got, [7]);
        assert_eq!(events, 0);
    }

    #[test]
    fn the_view_and_the_apps_used_are_kept_in_memory_for_the_writer() {
        let runtime = runtime();
        let _in_runtime = runtime.enter();
        let mut menu = StartMenu::idle_for_test();
        let _ = cosmic::Application::update(&mut menu, Message::NextView);
        assert_eq!(menu.prefs.current().all_view, Some(1));
        let mut app = load::tests::entry("org.example.App", None);
        app.exec = Some("true".to_owned());
        menu.apps = Arc::new(vec![app]);
        let _ = menu.launch(0, None);
        let used = menu.prefs.current().launched.unwrap_or_default();
        assert_eq!(used.len(), 1);
        assert_eq!(used[0].0, "org.example.App");
    }

    #[test]
    fn a_key_comes_with_the_window_it_was_pressed_on() {
        let id = window::Id::unique();
        for (named, inner) in [(Named::Escape, "Escape"), (Named::ArrowDown, "Move(1)"), (Named::ArrowUp, "Move(-1)")] {
            match keys_with_their_window(key(named), event::Status::Ignored, id) {
                Some(Message::On(on, message)) => {
                    assert_eq!(on, id);
                    assert_eq!(format!("{message:?}"), inner);
                }
                other => panic!("{named:?} gave {other:?}"),
            }
        }
    }

    #[test]
    fn the_events_that_carry_their_window_already_are_not_wrapped() {
        let (id, size) = (window::Id::unique(), iced::Size::new(800.0, 600.0));
        let opened = iced::Event::Window(window::Event::Opened { position: None, size });
        assert!(matches!(
            keys_with_their_window(opened, event::Status::Ignored, id),
            Some(Message::Resized(w, s)) if w == id && s == size
        ));
    }

    #[test]
    fn only_a_first_configure_means_the_surface_is_mapped() {
        let (id, size) = (window::Id::unique(), iced::Size::new(800.0, 600.0));
        let opened = iced::Event::Window(window::Event::Opened { position: None, size });
        let resized = iced::Event::Window(window::Event::Resized(size));
        assert!(matches!(opened_of(opened, id), Some(Message::Opened(w)) if w == id));
        assert!(opened_of(resized, id).is_none());
    }

    fn opened_of(event: iced::Event, id: window::Id) -> Option<Message> {
        opened(event, event::Status::Ignored, id)
    }

    #[test]
    fn the_machine_is_told_of_each_new_surface_and_forgets_it_when_it_goes() {
        // The machine's deadlines are timers: they need a runtime to be made in.
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let _in_runtime = runtime.enter();
        let mut menu = StartMenu::hosted(app::Core::default());
        assert!(menu.surfaces.shown().is_none());

        let _ = menu.opened(Kind::Start);
        assert_eq!(menu.surfaces.shown().map(|r| (r.kind, r.token.seq)), Some((Kind::Start, 1)));

        // Another surface with none closed in between: the machine is cleared first, so this is
        // not a repeat of the same surface that would toggle the new one closed.
        let _ = menu.opened(Kind::Tools);
        assert_eq!(menu.surfaces.shown().map(|r| (r.kind, r.token.seq)), Some((Kind::Tools, 2)));

        menu.forget_surface();
        assert!(menu.surfaces.shown().is_none());
    }

    #[test]
    fn a_menu_run_on_its_own_never_feeds_the_machine() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let _in_runtime = runtime.enter();
        let mut menu = StartMenu::build(app::Core::default(), false);
        let _ = menu.opened(Kind::Start);
        assert!(menu.surfaces.shown().is_none());
    }

    /// The first opening: what it waits for and what the prewarm does of it, with the shell's state
    /// (the apps' index) of the fixtures in `fixture_index`, or of the host in `host_index`.
    mod prewarm {
        use super::*;
        use crate::shell::{
            apps::{AppEntry as ShellApp, AppIndex},
            capture, pinned, state, windows,
        };
        use crate::start::menu::application::{CONTENT_WAIT, content_ready};
        use cosmic::iced::runtime::user_interface::{Cache, UserInterface};
        use futures::StreamExt;
        use std::sync::{Mutex, MutexGuard, OnceLock};
        use tokio::sync::watch;

        /// The shell's state is a global of the process: it is made once here, and the tests that
        /// publish their own index take turns (`state`).
        struct Held {
            apps: watch::Sender<AppIndex>,
            _windows: watch::Sender<Arc<windows::Snapshot>>,
            _pinned: watch::Sender<pinned::Pinned>,
            _edits: Mutex<std::sync::mpsc::Receiver<pinned::Edit>>,
        }
        static HELD: OnceLock<Held> = OnceLock::new();
        static TURN: Mutex<()> = Mutex::new(());

        /// The state with `index` published as the apps'; the guard keeps the other tests out.
        fn state(index: AppIndex) -> MutexGuard<'static, ()> {
            let turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
            let held = HELD.get_or_init(|| {
                let (apps_tx, apps_rx) = watch::channel(AppIndex::default());
                let (windows_tx, windows_rx) =
                    watch::channel(Arc::new(windows::Snapshot::default()));
                let (pinned_tx, pinned_rx) = watch::channel(pinned::Pinned::default());
                let (edits_tx, edits_rx) = std::sync::mpsc::channel();
                state::init(state::Shared {
                    windows: windows_rx,
                    win_cmds: windows::CmdTx::default(),
                    thumbs: Arc::new(std::sync::RwLock::new(capture::ThumbStore::new())),
                    capture: Arc::new(std::sync::Mutex::new(capture::Scheduler::<String>::new())),
                    apps: apps_rx,
                    pinned: pinned_rx,
                    pin_edits: edits_tx,
                });
                Held {
                    apps: apps_tx,
                    _windows: windows_tx,
                    _pinned: pinned_tx,
                    _edits: Mutex::new(edits_rx),
                }
            });
            held.apps.send_replace(index);
            turn
        }

        fn publish(index: AppIndex) {
            if let Some(held) = HELD.get() {
                held.apps.send_replace(index);
            }
        }

        fn shell_app(id: &str, name: &str, path: PathBuf) -> ShellApp {
            ShellApp {
                id: id.to_owned(),
                name: name.to_owned(),
                icon: id.to_owned(),
                exec: Some("true".to_owned()),
                terminal: false,
                actions: Vec::new(),
                wm_class: None,
                path,
                prefers_discrete_gpu: false,
            }
        }

        /// Three desktop entries written to a folder of their own.
        fn fixture_index(rev: u64, tag: &str) -> (AppIndex, PathBuf) {
            let dir = std::env::temp_dir().join(format!("prewarm-{}-{tag}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("fixture folder");
            let entries = ["alpha", "beta", "gamma"]
                .map(|id| {
                    let path = dir.join(format!("{id}.desktop"));
                    let text = format!("[Desktop Entry]\nType=Application\nName=App {id}\nExec=true\nIcon={id}-fixture\n");
                    std::fs::write(&path, text).expect("fixture entry");
                    shell_app(id, &format!("App {id}"), path)
                })
                .to_vec();
            (
                AppIndex {
                    rev,
                    entries: Arc::new(entries),
                },
                dir,
            )
        }

        /// The desktop entries of this machine, as the shell's index lists them.
        fn host_index() -> AppIndex {
            let locales = locales();
            let mut seen = std::collections::HashSet::new();
            // The entries of the application folders (one level: enough to measure with).
            let mut entries: Vec<ShellApp> = cosmic::desktop::fde::default_paths()
                .filter_map(|dir| std::fs::read_dir(dir).ok())
                .flat_map(|dir| dir.flatten().map(|file| file.path()))
                .filter(|path| path.extension().is_some_and(|ext| ext == "desktop"))
                .filter_map(|path| desktop_entry::read(&path, &locales).ok())
                .filter(|de| seen.insert(de.id().to_owned()))
                .filter(|de| !de.hidden() && !de.no_display() && de.exec().is_some())
                .map(|de| {
                    let name = de
                        .name(&locales)
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| de.appid.clone());
                    ShellApp {
                        icon: de.icon().unwrap_or(&de.appid).to_owned(),
                        ..shell_app(&de.appid, &name, de.path.clone())
                    }
                })
                .collect();
            entries.sort_by_cached_key(|e| (e.name.to_lowercase(), e.id.clone()));
            AppIndex {
                rev: 1,
                entries: Arc::new(entries),
            }
        }

        fn runtime() -> tokio::runtime::Runtime {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("runtime")
        }

        /// Every message the task sends before it ends.
        fn run(rt: &tokio::runtime::Runtime, task: app::Task<Message>) -> Vec<Message> {
            let Some(mut stream) = cosmic::iced::runtime::task::into_stream(task) else {
                return Vec::new();
            };
            rt.block_on(async move {
                let mut out = Vec::new();
                while let Some(action) = stream.next().await {
                    if let cosmic::iced::runtime::Action::Output(cosmic::Action::App(message)) =
                        action
                    {
                        out.push(message);
                    }
                }
                out
            })
        }

        fn ms(since: Instant) -> f64 {
            since.elapsed().as_secs_f64() * 1000.0
        }

        fn new_renderer() -> cosmic::Renderer {
            cosmic::Renderer::Secondary(iced_tiny_skia::Renderer::new(
                iced::Font::default(),
                iced::Pixels(14.0),
            ))
        }

        /// One frame of the menu's surface drawn by tiny-skia, with what each step took (ms).
        struct Drawn {
            view: f64,
            layout: f64,
            raster: f64,
            cache: Cache,
            pixels: Vec<u8>,
        }

        const WIDTH: u32 = 1920;
        const HEIGHT: u32 = 1080;

        fn draw_frame(
            menu: &StartMenu,
            id: window::Id,
            renderer: &mut cosmic::Renderer,
            cache: Cache,
        ) -> Drawn {
            let bounds = iced::Size::new(WIDTH as f32, HEIGHT as f32);
            let t = Instant::now();
            let element = cosmic::Application::view_window(menu, id);
            let view = ms(t);
            let t = Instant::now();
            let mut ui = UserInterface::build(element, bounds, cache, renderer);
            let layout = ms(t);
            let style = iced::advanced::renderer::Style {
                icon_color: iced::Color::WHITE,
                text_color: iced::Color::WHITE,
                scale_factor: 1.0,
            };
            ui.draw(
                renderer,
                &cosmic::Theme::dark(),
                &style,
                iced::mouse::Cursor::Unavailable,
            );
            let cosmic::Renderer::Secondary(inner) = renderer else {
                unreachable!("tiny-skia")
            };
            let mut pixmap = resvg::tiny_skia::Pixmap::new(WIDTH, HEIGHT).expect("pixmap");
            let mut mask = resvg::tiny_skia::Mask::new(WIDTH, HEIGHT).expect("mask");
            let viewport = iced_tiny_skia::graphics::Viewport::with_physical_size(
                iced::Size::new(WIDTH, HEIGHT),
                1.0,
            );
            let t = Instant::now();
            inner.draw(
                &mut pixmap.as_mut(),
                &mut mask,
                &viewport,
                &[iced::Rectangle::with_size(bounds)],
                iced::Color::TRANSPARENT,
            );
            Drawn {
                view,
                layout,
                raster: ms(t),
                cache: ui.into_cache(),
                pixels: pixmap.data().to_vec(),
            }
        }

        /// The apps as they are but for the rasters: the shell would draw the original handles.
        fn without_rasters(apps: &[AppEntry]) -> Vec<AppEntry> {
            apps.iter()
                .map(|a| AppEntry {
                    rasters: AppRasters::default(),
                    ..a.clone()
                })
                .collect()
        }

        /// A menu with the apps of its prewarm, shown, 1920 x 1080, every app pinned.
        fn shown_menu(rt: &tokio::runtime::Runtime) -> (StartMenu, window::Id) {
            let mut menu = prewarmed(rt);
            let _ = menu.show();
            let id = menu.surface.expect("shown");
            let _ = cosmic::Application::update(
                &mut menu,
                Message::Resized(id, iced::Size::new(WIDTH as f32, HEIGHT as f32)),
            );
            menu.pinned = menu.apps.iter().map(|a| a.id.clone()).collect();
            (menu, id)
        }

        /// The size in pixels of a raster handle, None for anything else.
        fn raster_size(handle: &Option<icon::Handle>) -> Option<(u32, u32)> {
            match &handle.as_ref()?.data {
                icon::Data::Image(cosmic::iced::core::image::Handle::Rgba { width, height, .. }) => {
                    Some((*width, *height))
                }
                _ => None,
            }
        }

        /// Three entries; the icons of the first two are files: an SVG and a 128 px PNG.
        fn fixture_with_icon_files(rev: u64, tag: &str) -> (AppIndex, PathBuf) {
            let (index, dir) = fixture_index(rev, tag);
            let svg = dir.join("alpha.svg");
            std::fs::write(
                &svg,
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64"><defs><linearGradient id="g" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stop-color="#e53935"/><stop offset="1" stop-color="#1e88e5"/></linearGradient></defs><circle cx="32" cy="32" r="26" fill="url(#g)"/></svg>"##,
            )
            .expect("fixture svg");
            let png = dir.join("beta.png");
            image::RgbaImage::from_fn(128, 128, |x, y| {
                let (fx, fy) = (x as f32 / 128.0, y as f32 / 128.0);
                let edge = ((0.45 - ((fx - 0.5).powi(2) + (fy - 0.5).powi(2)).sqrt()) * 128.0).clamp(0.0, 1.0);
                image::Rgba([(fx * 255.0) as u8, (fy * 255.0) as u8, 200, (edge * 255.0) as u8])
            })
            .save(&png)
            .expect("fixture png");
            for (id, icon) in [("alpha", svg.display().to_string()), ("beta", png.display().to_string())] {
                let path = dir.join(format!("{id}.desktop"));
                let text = format!("[Desktop Entry]\nType=Application\nName=App {id}\nExec=true\nIcon={icon}\n");
                std::fs::write(path, text).expect("fixture entry");
            }
            (index, dir)
        }

        #[test]
        fn after_the_prewarm_the_apps_hold_their_icons_already_rasterized() {
            let rt = runtime();
            let _rt = rt.enter();
            let (index, dir) = fixture_with_icon_files(11, "rasters");
            let _turn = state(index);
            assert!(
                !crate::start::backend::is_cpu(),
                "the shell draws with wgpu: the rasters must not depend on the CPU renderer"
            );
            let menu = prewarmed(&rt);
            let sizes = |id: &str| {
                let app = menu.apps.iter().find(|a| a.id == id).expect("app of the fixture");
                (raster_size(&app.rasters.big), raster_size(&app.rasters.small))
            };
            assert_eq!(sizes("alpha"), (Some((41, 41)), Some((28, 28))), "the SVG");
            assert_eq!(sizes("beta"), (Some((44, 44)), Some((28, 28))), "the 128 px PNG");
            let _ = std::fs::remove_dir_all(dir);
        }

        /// The first frame with the rasters the pool prepared must be the one the original handles
        /// draw (tiny-skia as the stand-in of the renderer: it draws a raster as wgpu does, at 1:1
        /// at scale 1, and the originals through the stock SVG and PNG paths).
        #[test]
        fn the_first_frame_with_the_prepared_rasters_looks_like_the_one_with_the_originals() {
            let rt = runtime();
            let _rt = rt.enter();
            let (index, dir) = fixture_with_icon_files(12, "pixels");
            let _turn = state(index);
            let (mut menu, id) = shown_menu(&rt);
            let blank = {
                let (mut menu, id) = shown_menu(&rt);
                for a in Arc::make_mut(&mut menu.apps).iter_mut() {
                    a.icon = icon::from_svg_bytes(Vec::new());
                    a.rasters = AppRasters::default();
                }
                draw_frame(&menu, id, &mut new_renderer(), Cache::default()).pixels
            };
            for view in [AllView::Category, AllView::List] {
                menu.all_view = view;
                let prepared = draw_frame(&menu, id, &mut new_renderer(), Cache::default()).pixels;
                let stripped = Arc::new(without_rasters(&menu.apps));
            let held = std::mem::replace(&mut menu.apps, stripped);
                let original = draw_frame(&menu, id, &mut new_renderer(), Cache::default()).pixels;
                menu.apps = held;
                let worst = |a: &[u8], b: &[u8]| {
                    a.iter().zip(b).map(|(p, q)| p.abs_diff(*q)).max().unwrap_or(0)
                };
                let differing = |a: &[u8], b: &[u8], by: u8| {
                    a.chunks_exact(4)
                        .zip(b.chunks_exact(4))
                        .filter(|(p, q)| worst(p, q) > by)
                        .count()
                };
                let inked = differing(&original, &blank, 8);
                println!(
                    "MEASURE visual {view:?}: icon pixels in the scene {inked}, prepared vs original: worst channel diff {}, pixels over 8: {}",
                    worst(&prepared, &original),
                    differing(&prepared, &original, 8)
                );
                assert!(inked > 1000, "{view:?}: the icons are in the scene");
                assert_eq!(
                    differing(&prepared, &original, 8),
                    0,
                    "{view:?}: the prepared rasters draw the icons as the originals do"
                );
            }
            let _ = std::fs::remove_dir_all(dir);
        }

        /// The recent files' icons are looked up in the theme by the pool, with the list itself;
        /// the UI thread only picks them up.
        #[test]
        fn the_recent_files_icons_are_resolved_off_the_ui_thread() {
            let recent = |name: &str| RecentFile {
                path: format!("/nowhere/{name}"),
                name: name.to_owned(),
                icons: vec!["text-x-generic".to_owned(), "application-octet-stream".to_owned()],
                when: 1,
            };
            let rt = runtime();
            let _rt = rt.enter();
            let (index, dir) = fixture_index(13, "recents");
            let _turn = state(index);
            let recents = vec![recent("a.txt"), recent("b.txt")];

            // Characterization: with nothing prepared the UI thread would resolve them itself.
            let mut menu = StartMenu::hosted(app::Core::default());
            load_icons::forget_file_icons();
            let before = load_icons::ui_file_icon_lookups();
            let _ = cosmic::Application::update(&mut menu, Message::Recents(recents.clone()));
            assert!(
                load_icons::ui_file_icon_lookups() > before,
                "the counter sees a lookup made on the UI thread"
            );

            // What the pool does with the list, then the message the menu gets.
            let mut menu = StartMenu::hosted(app::Core::default());
            load_icons::forget_file_icons();
            load_icons::prepare_file_icons(&recents, named_icon);
            let before = load_icons::ui_file_icon_lookups();
            let _ = cosmic::Application::update(&mut menu, Message::Recents(recents.clone()));
            assert_eq!(
                load_icons::ui_file_icon_lookups(),
                before,
                "the icons were prepared: the UI thread looks nothing up"
            );
            assert!(recents.iter().all(|f| menu.file_icons.get(&f.path).is_some()));
            let _ = std::fs::remove_dir_all(dir);
        }

        /// What the prewarm brings of the recent files comes with their icons prepared.
        #[test]
        fn the_prewarm_prepares_the_icons_of_the_recent_files_it_lists() {
            let rt = runtime();
            let _rt = rt.enter();
            let (index, dir) = fixture_index(14, "prewarm-recents");
            let _turn = state(index);
            load_icons::forget_file_icons();
            let mut menu = StartMenu::hosted(app::Core::default());
            let before = load_icons::ui_file_icon_lookups();
            for message in run(&rt, StartMenu::prewarm()) {
                let _ = cosmic::Application::update(&mut menu, message);
            }
            assert_eq!(
                load_icons::ui_file_icon_lookups(),
                before,
                "the files of this machine were listed and their icons resolved by the pool"
            );
            let _ = std::fs::remove_dir_all(dir);
        }

        /// A menu as the shell makes it, with what the prewarm gave it.
        fn prewarmed(rt: &tokio::runtime::Runtime) -> StartMenu {
            let mut menu = StartMenu::hosted(app::Core::default());
            for message in run(rt, StartMenu::prewarm()) {
                let _ = cosmic::Application::update(&mut menu, message);
            }
            menu
        }

        #[test]
        fn without_the_prewarm_the_first_show_waits_for_its_content() {
            let rt = runtime();
            let _rt = rt.enter();
            let (index, dir) = fixture_index(1, "cold");
            let _turn = state(index);
            let mut menu = StartMenu::hosted(app::Core::default());
            let _ = menu.show();
            assert!(
                !menu.ready,
                "nothing is loaded: the menu is not ready until its content comes or {CONTENT_WAIT:?} pass"
            );
            assert!(menu.apps.is_empty());
            assert!(!content_ready(
                menu.recents_seen,
                !menu.apps.is_empty(),
                menu.shown_at.elapsed()
            ));
            let _ = std::fs::remove_dir_all(dir);
        }

        #[test]
        fn after_the_prewarm_the_first_show_is_ready_and_asks_for_no_reading_of_the_apps() {
            let rt = runtime();
            let _rt = rt.enter();
            let (index, dir) = fixture_index(7, "warm");
            let _turn = state(index);
            let mut menu = StartMenu::hosted(app::Core::default());
            let mut delivered = Vec::new();
            for message in run(&rt, StartMenu::prewarm()) {
                delivered.push(format!("{message:?}").chars().take(8).collect::<String>());
                // Hidden, the menu asks of the shell nothing for what the prewarm brings.
                let asked = cosmic::Application::update(&mut menu, message);
                assert!(
                    run(&rt, asked).is_empty(),
                    "a hidden menu has nothing to do with the prewarm's results"
                );
            }
            assert!(
                delivered.iter().any(|m| m.starts_with("Apps")),
                "apps came: {delivered:?}"
            );
            assert!(
                delivered.iter().any(|m| m.starts_with("Recents")),
                "recents came: {delivered:?}"
            );
            assert_eq!(menu.apps_rev, Some(7));
            assert_eq!(menu.apps.len(), 3);
            assert!(menu.recents_seen);

            let _ = menu.show();
            assert!(
                menu.ready,
                "the apps are in memory: the first show needs no wait"
            );
            // The index is the one the menu has: `show` does not read it again.
            assert!(run(&rt, reload_apps(menu.apps_rev)).is_empty());
            let _ = std::fs::remove_dir_all(dir);
        }

        #[test]
        fn the_prewarm_waits_for_the_first_index_of_the_shell_and_then_reads_it() {
            let rt = runtime();
            let _rt = rt.enter();
            // The apps' service has not published yet: the index is the empty one at revision 0.
            let _turn = state(AppIndex::default());
            let (index, dir) = fixture_index(3, "late");
            let Some(mut stream) = cosmic::iced::runtime::task::into_stream(StartMenu::prewarm())
            else {
                panic!("the prewarm has work to do");
            };
            let mut apps_of = |within: Duration| {
                rt.block_on(async {
                    let deadline = tokio::time::Instant::now() + within;
                    loop {
                        match tokio::time::timeout_at(deadline, stream.next()).await {
                            Ok(Some(cosmic::iced::runtime::Action::Output(
                                cosmic::Action::App(Message::Apps(rev, apps)),
                            ))) => {
                                return Some((rev, apps.len()));
                            }
                            Ok(Some(_)) => {}
                            Ok(None) | Err(_) => return None,
                        }
                    }
                })
            };
            assert_eq!(
                apps_of(Duration::from_millis(250)),
                None,
                "nothing to read before the first index"
            );
            publish(index);
            assert_eq!(apps_of(Duration::from_secs(10)), Some((3, 3)));
            let _ = std::fs::remove_dir_all(dir);
        }

        /// MEASURE: where the first opening spends its time, on the apps of this machine. Prints
        /// the numbers (`--nocapture`); asserts only what does not depend on the machine.
        #[test]
        fn first_open_timings_on_the_apps_of_this_machine() {
            let rt = runtime();
            let _rt = rt.enter();
            let index = host_index();
            let count = index.entries.len();
            let _turn = state(index);
            println!("MEASURE apps of this machine: {count}");

            // Before: what `show` finds on the first opening.
            let mut cold = StartMenu::hosted(app::Core::default());
            let t = Instant::now();
            let _ = cold.show();
            println!(
                "MEASURE before: show() on the UI thread {:.1} ms, ready={}, waits up to {CONTENT_WAIT:?}",
                ms(t),
                cold.ready
            );
            assert!(!cold.ready || count == 0);

            // The reading the first opening used to wait for, off the UI thread.
            let t = Instant::now();
            let mut menu = StartMenu::hosted(app::Core::default());
            let messages = run(&rt, StartMenu::prewarm());
            println!(
                "MEASURE prewarm: apps + recents ready off the UI thread after {:.1} ms (before, the first opening waited for this: {CONTENT_WAIT:?} then the rest)",
                ms(t)
            );
            for message in messages {
                let label = format!("{message:?}").chars().take(8).collect::<String>();
                let t = Instant::now();
                let _ = cosmic::Application::update(&mut menu, message);
                println!(
                    "MEASURE prewarm: update({label}) on the UI thread, at the start: {:.1} ms",
                    ms(t)
                );
            }
            let t = Instant::now();
            let _ = menu.show();
            println!(
                "MEASURE after: show() on the UI thread {:.1} ms, ready={}",
                ms(t),
                menu.ready
            );
            assert!(menu.ready || count == 0);

            // What is left of the first frame (tiny-skia stands for the renderer).
            let id = menu.surface.expect("shown");
            let _ = cosmic::Application::update(
                &mut menu,
                Message::Resized(id, iced::Size::new(1920.0, 1080.0)),
            );
            menu.pinned = menu.apps.iter().take(12).map(|a| a.id.clone()).collect();
            // The fonts are the process's: a text of its own warms them, as the bar's does in the shell.
            {
                let mut other = new_renderer();
                let text: cosmic::Element<'_, ()> = widget::text("Aplicativos fixados").into();
                let mut ui = UserInterface::build(
                    text,
                    iced::Size::new(400.0, 100.0),
                    Cache::default(),
                    &mut other,
                );
                let style = iced::advanced::renderer::Style {
                    icon_color: iced::Color::WHITE,
                    text_color: iced::Color::WHITE,
                    scale_factor: 1.0,
                };
                ui.draw(
                    &mut other,
                    &cosmic::Theme::dark(),
                    &style,
                    iced::mouse::Cursor::Unavailable,
                );
            }
            let mut renderer = new_renderer();
            let mut cache = Cache::default();
            for n in 1..=2 {
                let drawn = draw_frame(&menu, id, &mut renderer, cache);
                cache = drawn.cache;
                println!(
                    "MEASURE frame #{n} (icons already rasterized off the UI thread): view {:.1} ms, layout {:.1} ms, raster {:.1} ms",
                    drawn.view, drawn.layout, drawn.raster
                );
            }
            // The same first frame with the icons' original handles (what the shell drew before
            // the pool prepared the rasters): the PNG and the SVG are decoded in the layout.
            let stripped = Arc::new(without_rasters(&menu.apps));
            let held = std::mem::replace(&mut menu.apps, stripped);
            let drawn = draw_frame(&menu, id, &mut new_renderer(), Cache::default());
            println!(
                "MEASURE frame with the original handles, new renderer (before): view {:.1} ms, layout {:.1} ms, raster {:.1} ms",
                drawn.view, drawn.layout, drawn.raster
            );
            menu.apps = held;
            // What the recent files' icons (still decoded in the layout) and the rest cost of it.
            let recents = std::mem::take(&mut menu.recents);
            let drawn = draw_frame(&menu, id, &mut new_renderer(), Cache::default());
            println!(
                "MEASURE frame with the rasters and no recent files, new renderer: view {:.1} ms, layout {:.1} ms, raster {:.1} ms ({} recent files)",
                drawn.view, drawn.layout, drawn.raster, recents.len()
            );
            menu.recents = recents;
            for a in Arc::make_mut(&mut menu.apps).iter_mut() {
                a.icon = icon::from_svg_bytes(Vec::new());
                a.rasters = AppRasters::default();
            }
            let drawn = draw_frame(&menu, id, &mut new_renderer(), Cache::default());
            println!(
                "MEASURE frame without icons, new renderer: view {:.1} ms, layout {:.1} ms, raster {:.1} ms",
                drawn.view, drawn.layout, drawn.raster
            );
        }
    }

    /// What the menu asks of the shell's clock, with nothing shown and then with each thing that
    /// wakes it.
    mod timers {
        use super::*;
        use crate::shell::part::Timer;

        /// A menu with a surface, past its opening, the animation settled.
        fn open_menu() -> StartMenu {
            let mut menu = StartMenu::idle_for_test();
            menu.surface = Some(window::Id::unique());
            menu.ready = true;
            menu.anim = crate::start::anim::Spring::new(1.0);
            menu
        }

        fn shown_preview() -> preview::Hover {
            let mut hover = preview::Hover::default();
            let ctx = preview::Ctx { blocked: false, bounds: iced::Rectangle::default(), count: |_: &str| 1 };
            preview::step(&mut hover, preview::Event::ClickGroup("app".to_owned()), &ctx);
            assert!(hover.is_shown(), "the test's preview must be shown");
            hover
        }

        fn dwelling_drag() -> drag::Drag {
            drag::Drag::Dragging {
                source: drag::Source::Pinned(0),
                at: iced::Point::ORIGIN,
                over: None,
                hover: Some((drag::Slot::End, Instant::now())),
            }
        }

        #[test]
        fn with_nothing_shown_the_menu_asks_for_no_timer() {
            assert!(StartMenu::idle_for_test().timers().is_empty());
        }

        #[test]
        fn an_open_menu_at_rest_asks_for_no_timer() {
            assert!(open_menu().timers().is_empty());
        }

        #[test]
        fn without_a_surface_nothing_ticks_whatever_the_rest_of_the_state_says() {
            let mut menu = StartMenu::idle_for_test();
            menu.closing = true;
            menu.hover = shown_preview();
            menu.drag = dwelling_drag();
            assert!(menu.timers().is_empty());
        }

        #[test]
        fn a_menu_sliding_out_asks_for_the_animation() {
            let mut menu = open_menu();
            menu.closing = true;
            assert_eq!(menu.timers(), vec![Timer::Animation]);
        }

        #[test]
        fn a_menu_opening_asks_for_the_animation_until_it_settles() {
            let mut menu = open_menu();
            menu.anim = crate::start::anim::Spring::new(0.0);
            assert_eq!(menu.timers(), vec![Timer::Animation]);
            menu.anim = crate::start::anim::Spring::new(1.0);
            assert!(menu.timers().is_empty());
        }

        #[test]
        fn a_menu_not_yet_ready_does_not_animate() {
            let mut menu = open_menu();
            menu.ready = false;
            menu.anim = crate::start::anim::Spring::new(0.0);
            assert!(menu.timers().is_empty());
        }

        #[test]
        fn a_drag_pausing_over_a_target_asks_for_the_animation() {
            let mut menu = open_menu();
            menu.drag = dwelling_drag();
            assert_eq!(menu.timers(), vec![Timer::Animation]);
        }

        #[test]
        fn a_shown_preview_is_the_only_reason_for_its_refresh() {
            let mut menu = open_menu();
            assert!(!menu.timers().contains(&Timer::PreviewRefresh));
            menu.hover = shown_preview();
            assert_eq!(menu.timers(), vec![Timer::PreviewRefresh]);
        }
    }
}
