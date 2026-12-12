use super::load_icons::rasters_for;
use crate::shell::apps::AppIndex;
use super::*;

/// Reads the apps again, unless the shell's index is at the revision `known`. The index is taken
/// here, on the UI thread (a cheap handle, no I/O); the desktop entries are read off it.
pub(super) fn reload_apps(known: Option<u64>) -> app::Task<Message> {
    let index = crate::shell::state::get().apps.borrow().clone();
    if known == Some(index.rev) {
        return Task::none();
    }
    Task::perform(
        async move {
            tokio::task::spawn_blocking(move || (index.rev, load_apps(&index))).await.ok()
        },
        |apps| match apps {
            Some((rev, apps)) => cosmic::action::app(Message::Apps(rev, Arc::new(apps))),
            None => cosmic::action::none(),
        },
    )
}

/// Which of `texts().categories` an app goes in, by its desktop entry.
fn category_of(categories: &[&str]) -> usize {
    let has = |names: &[&str]| categories.iter().any(|c| names.iter().any(|n| c.eq_ignore_ascii_case(n)));
    if has(&["Game"]) {
        5
    } else if has(&["Development", "IDE"]) {
        6
    } else if has(&["Chat", "InstantMessaging", "Email", "IRCClient", "Telephony", "VideoConference", "Feed"]) {
        1
    } else if has(&["Office", "WordProcessor", "Spreadsheet", "Presentation", "Calendar", "ContactManagement", "TextEditor", "Viewer"]) {
        0
    } else if has(&["WebBrowser", "Network", "FileTransfer", "P2P"]) {
        2
    } else if has(&["Graphics", "2DGraphics", "3DGraphics", "Photography", "VectorGraphics", "RasterGraphics"]) {
        3
    } else if has(&["AudioVideo", "Audio", "Video", "Player", "Music", "Recorder"]) {
        4
    } else if has(&["System", "Settings", "PackageManager", "Monitor", "TerminalEmulator", "HardwareSettings"]) {
        7
    } else if has(&["Utility", "Accessories", "FileManager", "Archiving", "Compression"]) {
        8
    } else {
        9
    }
}

/// The user's photo, where AccountsService or `~/.face` keep it.
pub(super) fn avatar() -> Option<PathBuf> {
    let user = std::env::var("USER").unwrap_or_default();
    let home = std::env::var("HOME").unwrap_or_default();
    [
        PathBuf::from(format!("/var/lib/AccountsService/icons/{user}")),
        Path::new(&home).join(".face"),
    ]
    .into_iter()
    .find(|p| p.is_file())
}

/// Lower case, without accents, to find "configuracoes" in "Configurações".
pub(super) fn fold(text: &str) -> String {
    text.chars()
        .flat_map(char::to_lowercase)
        .map(|c| match c {
            'á' | 'à' | 'â' | 'ã' | 'ä' | 'å' => 'a',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'í' | 'ì' | 'î' | 'ï' => 'i',
            'ó' | 'ò' | 'ô' | 'õ' | 'ö' => 'o',
            'ú' | 'ù' | 'û' | 'ü' => 'u',
            'ç' => 'c',
            'ñ' => 'n',
            c => c,
        })
        .collect()
}

/// The languages to read names in, "pt_BR" then "pt": without the
/// ".UTF-8" that LANG has, which no desktop entry is translated to.
pub(super) fn locales() -> Vec<String> {
    let mut locales = Vec::new();
    let language = std::env::var("LANGUAGE").unwrap_or_default();
    let others = ["LC_ALL", "LC_MESSAGES", "LANG"].map(|v| std::env::var(v).unwrap_or_default());
    for locale in language.split(':').chain(others.iter().map(String::as_str)) {
        let locale = locale.split(['.', '@']).next().unwrap_or("");
        if locale.is_empty() || locale == "C" || locale == "POSIX" {
            continue;
        }
        for candidate in [locale, locale.split('_').next().unwrap_or(locale)] {
            if !locales.iter().any(|l| l == candidate) {
                locales.push(candidate.to_owned());
            }
        }
    }
    locales
}

pub(super) fn find_app<'a>(apps: &'a [AppEntry], id: &str) -> Option<&'a AppEntry> {
    let wanted = id.to_lowercase();
    apps.iter()
        .find(|a| a.id_lower == wanted)
        .or_else(|| apps.iter().find(|a| loosely(a, &wanted)))
}

/// The app of a window's `app_id`, if it has one.
pub(super) fn app_for_id<'a>(apps: &'a [AppEntry], app_id: &str) -> Option<&'a AppEntry> {
    if app_id.is_empty() { None } else { find_app(apps, app_id) }
}

/// The loose match of `find_app`: the window class, or an id ending in `.wanted`
/// (`wanted` in lower case).
fn loosely(app: &AppEntry, wanted: &str) -> bool {
    app.wm_class_lower.as_deref() == Some(wanted) || dotted_suffix(&app.id_lower, wanted)
}

/// Whether `hay` ends with `.wanted`, without building that text.
fn dotted_suffix(hay: &str, wanted: &str) -> bool {
    hay.ends_with(wanted)
        && hay.len() > wanted.len()
        && hay.as_bytes().get(hay.len() - wanted.len() - 1) == Some(&b'.')
}

/// Whether the pinned `item` is the app `app`, as `find_app` resolves it.
/// Whether a pinned entry is the same as `x`: the same text (a group too) or the same app.
pub(super) fn same_entry(apps: &[AppEntry], item: &str, x: &str) -> bool {
    item == x || same_app(apps, item, x)
}

fn same_app(apps: &[AppEntry], item: &str, app: &str) -> bool {
    find_app(apps, item).is_some_and(|a| a.id == app)
}

/// What the uninstall needs of an entry, read here, not in the view. `shadows` says another
/// folder has an entry of the same id.
fn uninstall_facts(de: &fde::DesktopEntry, shadows: bool) -> uninstall::DesktopFacts {
    uninstall::DesktopFacts {
        appid: de.appid.clone(),
        path: de.path.clone(),
        exec: de.exec().map(str::to_owned),
        flatpak_ref: de.flatpak().map(str::to_owned),
        flatpak_part_of: de.desktop_entry("X-Flatpak-Part-Of").map(str::to_owned),
        shadows_other_data_dir: shadows,
    }
}

/// Whether a folder of `dirs` other than the one holding `own` has a `<id>.desktop`: the first
/// folder shadows the others, and the uninstall must not take for its own what another one has.
fn shadowed_elsewhere(id: &str, own: &Path, dirs: &[PathBuf]) -> bool {
    let file = format!("{id}.desktop");
    dirs.iter().map(|dir| dir.join(&file)).any(|path| path != own && path.exists())
}

/// The menu's apps, from the shell's index: the entries it lists, read again for what only the
/// menu keeps (keywords, category, uninstall facts, the icon's rasters).
fn load_apps(index: &AppIndex) -> Vec<AppEntry> {
    let locales = locales();
    let started = now();
    let dirs: Vec<PathBuf> = fde::default_paths().collect();
    let mut apps: Vec<AppEntry> = index
        .entries
        .iter()
        .filter_map(|listed| {
            // Gone (or half written) since the index read it: the next index drops it.
            let de = desktop_entry::read(&listed.path, &locales).ok()?;
            let shadows = shadowed_elsewhere(de.id(), &listed.path, &dirs);
            Some(app_of(&de, shadows, &locales, started))
        })
        .collect();
    apps.sort_by(|a, b| a.folded_name.cmp(&b.folded_name));
    apps
}

fn app_of(de: &fde::DesktopEntry, shadows: bool, locales: &[String], started: i64) -> AppEntry {
    let name = de.name(locales).map(|n| n.to_string()).unwrap_or_else(|| de.appid.clone());
    let mut haystack = vec![name.clone(), de.appid.clone()];
    haystack.extend(de.generic_name(locales).map(|g| g.to_string()));
    haystack.extend(de.comment(locales).map(|c| c.to_string()));
    haystack.extend(de.keywords(locales).unwrap_or_default().into_iter().map(|k| k.to_string()));
    haystack.extend(de.exec().map(|e| e.split_whitespace().next().unwrap_or("").to_string()));
    let icon = fde::IconSource::from_unknown(de.icon().unwrap_or(&de.appid)).as_cosmic_icon();
    let rasters = rasters_for(&icon);
    let actions = de
        .actions()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|action| {
            let name = de.action_entry_localized(action, "Name", locales)?;
            let exec = de.action_entry(action, "Exec")?;
            Some((name.to_string(), exec.to_string()))
        })
        .collect();
    let facts = uninstall_facts(de, shadows);
    let origin = uninstall::detect(&facts, &uninstall::RealFs);
    AppEntry {
        path: facts.path,
        flatpak_ref: facts.flatpak_ref,
        flatpak_part_of: facts.flatpak_part_of,
        shadows_other_data_dir: facts.shadows_other_data_dir,
        origin,
        id: de.appid.clone(),
        folded_name: fold(&name),
        haystack: fold(&haystack.join(" ")),
        name,
        id_lower: de.appid.to_lowercase(),
        wm_class_lower: de.startup_wm_class().map(str::to_lowercase),
        exec: de.exec().map(str::to_owned),
        terminal: de.terminal(),
        icon,
        rasters,
        actions,
        category: category_of(&de.categories().unwrap_or_default()),
        added: {
            let (created, modified) = file_times(&de.path);
            recent::pick_added(created, modified, started)
        },
    }
}

pub(super) fn config() -> Option<Config> {
    Config::new(APP_ID, 1).ok()
}

/// The groups as they are saved: the three lists (`Groups::to_stored`) and the id the next group gets.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct StoredGroups {
    pub stored: groups::Stored,
    pub next: u32,
}

impl StoredGroups {
    pub(super) fn of(g: &groups::Groups) -> Self {
        Self { stored: g.to_stored(), next: g.next }
    }
}

/// What to save of the groups, if anything: nothing while the saved ones could not be read (saving
/// would erase them).
fn groups_to_save(unreadable: bool, g: &groups::Groups) -> Option<StoredGroups> {
    (!unreadable).then(|| StoredGroups::of(g))
}

/// The four values the menu saves while it runs, as they are in memory. A value is `None` until it
/// is known: not on the disk and not set yet, so nothing is written for it.
#[derive(Clone, Debug, PartialEq, Default)]
pub(super) struct Prefs {
    /// The apps launched last, newest first, with when.
    pub launched: Option<Vec<(String, i64)>>,
    /// Which view of "All apps" (`AllView as u8`).
    pub all_view: Option<u8>,
    /// The size asked for, width and height.
    pub menu_size: Option<(u32, u32)>,
    /// The groups, as last changed in this run (`None`: not changed, so never written).
    pub groups: Option<StoredGroups>,
}

/// One value to write to the disk, under its key.
pub(super) enum Pref<'a> {
    Launched(&'a [(String, i64)]),
    AllView(u8),
    MenuSize((u32, u32)),
    /// The four keys of the groups: `groups`, `group_of`, `group_order`, `group_next`.
    Groups(&'a StoredGroups),
}

impl Prefs {
    /// What the disk has: the values a reading of it gave.
    pub(super) fn read(config: Option<&Config>) -> Self {
        let Some(config) = config else { return Self::default() };
        Self {
            launched: config.get("launched").ok(),
            all_view: config.get("all_view").ok(),
            menu_size: config.get("menu_size").ok(),
            groups: None,
        }
    }
}

/// Writes to the disk what in `next` is not in `last` (what was written before, or read at the
/// start), and takes each value as written when it was. The first failure is returned, with the
/// values after it, and the one that failed, still to write at the next time.
fn write_changed(
    last: &std::sync::Mutex<Prefs>,
    next: &Prefs,
    write: &dyn Fn(Pref) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let mut last = crate::shared::debounce::locked(last);
    if let Some(list) = next.launched.as_ref().filter(|n| last.launched.as_ref() != Some(*n)) {
        write(Pref::Launched(list))?;
        last.launched = Some(list.clone());
    }
    if let Some(view) = next.all_view.filter(|n| last.all_view != Some(*n)) {
        write(Pref::AllView(view))?;
        last.all_view = Some(view);
    }
    if let Some(size) = next.menu_size.filter(|n| last.menu_size != Some(*n)) {
        write(Pref::MenuSize(size))?;
        last.menu_size = Some(size);
    }
    if let Some(groups) = next.groups.as_ref().filter(|n| last.groups.as_ref() != Some(*n)) {
        write(Pref::Groups(groups))?;
        last.groups = Some(groups.clone());
    }
    Ok(())
}

/// The menu's saved values, kept in memory and written off the UI thread (`Debounced`: a burst of
/// changes is one write, and dropping the menu writes what is left). Only the keys that changed
/// are written, with the same value and key as ever.
pub(super) struct PrefStore(crate::shared::debounce::Debounced<Prefs>);

impl PrefStore {
    /// `initial` is what the disk has now; `write` puts one value on the disk, on the writer thread.
    pub(super) fn new(
        initial: Prefs,
        write: impl Fn(Pref) -> std::io::Result<()> + Send + 'static,
    ) -> Self {
        let last = std::sync::Mutex::new(initial.clone());
        Self(crate::shared::debounce::Debounced::new(initial, move |next| {
            write_changed(&last, next, &write)
        }))
    }

    /// The store on the menu's own config, opened by the writer thread when it has to write.
    pub(super) fn on_disk(initial: Prefs) -> Self {
        Self::new(initial, |pref| {
            let config = config().ok_or_else(|| std::io::Error::other("the menu's config cannot be opened"))?;
            match pref {
                Pref::Launched(list) => config.set("launched", list),
                Pref::AllView(view) => config.set("all_view", view),
                Pref::MenuSize(size) => config.set("menu_size", size),
                Pref::Groups(g) => {
                    let (user, place, order) = g.stored.clone();
                    config
                        .set("groups", user)
                        .and(config.set("group_of", place))
                        .and(config.set("group_order", order))
                        .and(config.set("group_next", g.next))
                }
            }
            .map_err(std::io::Error::other)
        })
    }

    /// A store that writes nowhere, for a menu built without I/O.
    #[cfg(test)]
    pub(super) fn nowhere() -> Self {
        Self::new(Prefs::default(), |_| Ok(()))
    }

    pub(super) fn launched(&self, list: &[(String, i64)]) {
        self.change(|prefs| prefs.launched = Some(list.to_vec()));
    }

    pub(super) fn all_view(&self, view: u8) {
        self.change(|prefs| prefs.all_view = Some(view));
    }

    pub(super) fn menu_size(&self, size: (u32, u32)) {
        self.change(|prefs| prefs.menu_size = Some(size));
    }

    /// Saves the groups, unless the saved ones could not be read (then nothing changes).
    pub(super) fn groups(&self, g: &groups::Groups) {
        let Some(stored) = groups_to_save(GROUPS_UNREADABLE.load(Ordering::Relaxed), g) else { return };
        self.change(|prefs| prefs.groups = Some(stored));
    }

    /// The values now, as the disk will have them.
    #[cfg(test)]
    pub(super) fn current(&self) -> Prefs {
        self.0.get()
    }

    fn change(&self, edit: impl FnOnce(&mut Prefs)) {
        let mut prefs = self.0.get();
        edit(&mut prefs);
        self.0.set(prefs);
    }
}

/// What the menu kept when it was part of the Central, the first time.
pub fn migrate() {
    let Some(new) = config() else { return };
    if new.get::<Vec<String>>("pinned").is_ok() {
        return;
    }
    let Ok(old) = Config::new("io.github.Aenes0.CosmicCentral.Start", 1) else { return };
    if let Ok(pinned) = old.get::<Vec<String>>("pinned") {
        _ = new.set("pinned", pinned);
    }
    if let Ok(launched) = old.get::<Vec<(String, i64)>>("launched") {
        _ = new.set("launched", launched);
    }
    if let Ok(view) = old.get::<u8>("all_view") {
        _ = new.set("all_view", view);
    }
}

/// The user's groups, where the apps are and their order, as saved.
pub(super) fn load_groups() -> groups::Groups {
    let Some(c) = config() else {
        return groups::Groups::default();
    };
    let user = c.get::<Vec<(u32, String)>>("groups");
    let place = c.get::<Vec<(String, String)>>("group_of");
    let order = c.get::<Vec<(String, Vec<String>)>>("group_order");
    let next = c.get::<u32>("group_next");
    let readable = [
        readable(&user),
        readable(&place),
        readable(&order),
        readable(&next),
    ];
    if readable.contains(&false) {
        // What is saved may be fine and only unread: never write over it.
        tracing::warn!("cannot read the saved groups: they are kept as they are, not saved over");
        GROUPS_UNREADABLE.store(true, Ordering::Relaxed);
    }
    groups::Groups::from_stored(
        user.unwrap_or_default(),
        place.unwrap_or_default(),
        order.unwrap_or_default(),
    )
    .with_next(next.unwrap_or_default())
}

/// Set when the groups saved could not be read: saving would erase them.
static GROUPS_UNREADABLE: AtomicBool = AtomicBool::new(false);

/// Whether a key was read, or is only not there yet (both are fine).
fn readable<T>(read: &Result<T, cosmic::cosmic_config::Error>) -> bool {
    use cosmic::cosmic_config::Error;
    match read {
        Ok(_) | Err(Error::NotFound | Error::NoConfigDirectory) => true,
        Err(Error::GetKey(_, io)) => io.kind() == std::io::ErrorKind::NotFound,
        Err(_) => false,
    }
}

/// Whether the panel is at the top, for the menu to open from there: what the last reading of its
/// anchor said (`follow_panel_anchor`). Memory only, for the UI thread to ask.
pub(super) fn panel_on_top() -> bool {
    PANEL_ON_TOP.load(Ordering::Relaxed)
}

static PANEL_ON_TOP: AtomicBool = AtomicBool::new(false);
static PANEL_WATCH: std::sync::Once = std::sync::Once::new();

/// The panel's settings: the place of the anchor file is `<dir>/anchor`.
const PANEL_CONFIG: &str = "com.system76.CosmicPanel.Panel";

/// Whether an anchor file's text says the panel is at the top.
fn anchor_is_top(text: &str) -> bool {
    text.trim() == "Top"
}

/// The directory of the panel's settings, for `PANEL_CONFIG` version 1.
fn panel_dir() -> PathBuf {
    let config = std::env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|_| std::env::var("HOME").map(|h| Path::new(&h).join(".config")))
        .unwrap_or_default();
    config.join("cosmic").join(PANEL_CONFIG).join("v1")
}

/// Reads the anchor in `dir`: a file that is not there, or cannot be read, is not "top".
fn read_anchor(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join("anchor")).is_ok_and(|text| anchor_is_top(&text))
}

/// Reads the panel's anchor once, now, and keeps `panel_on_top` right after: a watcher of the
/// panel's settings, on a thread of its own, rereads when the anchor changes. Called once, when
/// the menu is built (a later call does nothing).
pub(super) fn follow_panel_anchor() {
    PANEL_WATCH.call_once(|| {
        let dir = panel_dir();
        PANEL_ON_TOP.store(read_anchor(&dir), Ordering::Relaxed);
        let started = std::thread::Builder::new().name("panel-anchor".into()).spawn(move || {
            let reread = dir.clone();
            let watcher = Config::new(PANEL_CONFIG, 1).ok().and_then(|config| {
                config
                    .watch(move |_, keys| {
                        if keys.iter().any(|key| key == "anchor") {
                            PANEL_ON_TOP.store(read_anchor(&reread), Ordering::Relaxed);
                        }
                    })
                    .map_err(|err| tracing::warn!("cannot watch the panel's anchor: {err}"))
                    .ok()
            });
            // A change between the first reading and the watch is not lost.
            PANEL_ON_TOP.store(read_anchor(&dir), Ordering::Relaxed);
            // The watcher lives as long as this thread, which has nothing else to do.
            let _watcher = watcher;
            loop {
                std::thread::park();
            }
        });
        if let Err(err) = started {
            tracing::warn!("the panel's anchor is not watched: {err}");
        }
    });
}

/// The user's full name, as the system has it, else the login.
pub(super) fn user_name() -> String {
    // SAFETY: getpwuid returns a pointer into static storage, read at once.
    let full = unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if pw.is_null() || (*pw).pw_gecos.is_null() {
            None
        } else {
            std::ffi::CStr::from_ptr((*pw).pw_gecos)
                .to_str()
                .ok()
                .map(|g| g.split(',').next().unwrap_or("").trim().to_owned())
                .filter(|g| !g.is_empty())
        }
    };
    full.or_else(|| std::env::var("USER").ok()).unwrap_or_default()
}

#[cfg(test)]
pub(in crate::start::menu) mod tests {
    use super::*;

    pub(in crate::start::menu) fn entry(id: &str, wm_class: Option<&str>) -> AppEntry {
        AppEntry {
            id: id.to_owned(),
            id_lower: id.to_lowercase(),
            name: String::new(),
            wm_class_lower: wm_class.map(str::to_lowercase),
            exec: None,
            terminal: false,
            icon: icon::from_name("x").handle(),
            rasters: AppRasters::default(),
            haystack: String::new(),
            folded_name: String::new(),
            actions: Vec::new(),
            category: 0,
            added: 0,
            path: PathBuf::new(),
            flatpak_ref: None,
            flatpak_part_of: None,
            shadows_other_data_dir: false,
            origin: uninstall::Origin::LooseDesktop,
        }
    }

    fn old_find_app<'a>(apps: &'a [AppEntry], id: &str) -> Option<&'a AppEntry> {
        let wanted = id.to_lowercase();
        apps.iter().find(|a| a.id.to_lowercase() == wanted).or_else(|| {
            apps.iter().find(|a| {
                a.wm_class_lower.as_deref().is_some_and(|c| c == wanted)
                    || a.id.to_lowercase().ends_with(&format!(".{wanted}"))
            })
        })
    }

    fn old_app_for_window<'a>(apps: &'a [AppEntry], app_id: &str) -> Option<&'a AppEntry> {
        let wanted = app_id.to_lowercase();
        if wanted.is_empty() {
            return None;
        }
        apps.iter().find(|a| a.id.to_lowercase() == wanted).or_else(|| {
            apps.iter().find(|a| {
                a.wm_class_lower.as_deref().is_some_and(|c| c == wanted)
                    || a.id.to_lowercase().rsplit('.').next() == Some(wanted.as_str())
                    || a.id.to_lowercase().ends_with(&format!(".{wanted}"))
            })
        })
    }

    #[test]
    fn the_loose_match_is_class_or_suffix_in_any_case() {
        assert!(loosely(&entry("org.gnome.Calculator", None), "calculator"));
        assert!(loosely(&entry("x.y", Some("Firefox")), "firefox"));
        assert!(!loosely(&entry("org.gnome.Calculator", None), "gnome"));
        assert!(!loosely(&entry("calculator", None), "calculator"));
    }

    #[test]
    fn dotted_suffix_matches_the_formatted_form() {
        let pairs = [
            ("org.gnome.calculator", "calculator"),
            ("calculator", "calculator"),
            ("acalculator", "calculator"),
            ("org.exemplo.configurações", "configurações"),
            ("x.ção", "ção"),
            ("xção", "ção"),
            ("", ""),
            ("abc", ""),
            ("abc.", ""),
            (".abc", "abc"),
            ("abc", "abc."),
        ];
        for (h, w) in pairs {
            assert_eq!(dotted_suffix(h, w), h.ends_with(&format!(".{w}")), "{h:?} {w:?}");
        }
    }

    #[test]
    fn find_app_and_app_for_window_match_the_old_ones() {
        let apps = [
            entry("org.gnome.Calculator", None),
            entry("firefox", Some("Firefox")),
            entry("acalculator", None),
            entry("com.Exemplo.Configurações", None),
            entry("steam_app_1", None),
            entry("x.y", Some("Navegador")),
        ];
        let queries = [
            "org.gnome.Calculator", "ORG.GNOME.CALCULATOR", "firefox", "FIREFOX", "navegador", "calculator",
            "Calculator", "configurações", "CONFIGURAÇÕES", "gnome", "org", "alculator", "acalculator", "", "y",
            "x.y", "nada",
        ];
        for q in queries {
            let id = |a: Option<&AppEntry>| a.map(|a| a.id.clone());
            assert_eq!(id(find_app(&apps, q)), id(old_find_app(&apps, q)), "find_app {q:?}");
            assert_eq!(id(app_for_id(&apps, q)), id(old_app_for_window(&apps, q)), "app_for_id {q:?}");
        }
        let id = |q| find_app(&apps, q).map(|a| a.id.as_str());
        assert_eq!(id("calculator"), Some("org.gnome.Calculator"));
        assert_eq!(id("acalculator"), Some("acalculator"));
        assert_eq!(id("gnome"), None);
        assert_eq!(id("navegador"), Some("x.y"));
    }

    #[test]
    fn the_same_group_is_not_pinned_twice() {
        assert!(same_entry(&[], "group:cat:games", "group:cat:games"));
        assert!(!same_entry(&[], "group:cat:games", "group:cat:social"));
    }

    #[test]
    fn a_missing_key_is_readable_a_broken_one_is_not() {
        use cosmic::cosmic_config::Error;
        let io = |k| std::io::Error::from(k);
        assert!(readable::<u32>(&Ok(1)));
        assert!(readable::<u32>(&Err(Error::NotFound)));
        assert!(readable::<u32>(&Err(Error::GetKey("k".into(), io(std::io::ErrorKind::NotFound)))));
        assert!(!readable::<u32>(&Err(Error::GetKey("k".into(), io(std::io::ErrorKind::InvalidData)))));
        assert!(!readable::<u32>(&Err(Error::Io(io(std::io::ErrorKind::PermissionDenied)))));
    }

    /// A folder of its own under the temp dir, for a test to put files in.
    fn temp_folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("start-menu-load-{}-{name}", std::process::id()));
        _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn an_entry_is_shadowed_only_by_the_same_id_in_another_folder() {
        let (first, second) = (temp_folder("first"), temp_folder("second"));
        let (mine, theirs) = (first.join("app.desktop"), second.join("app.desktop"));
        std::fs::write(&mine, "").unwrap();
        let dirs = [first.clone(), second.clone()];
        // Alone in its folder, nothing shadows it.
        assert!(!shadowed_elsewhere("app", &mine, &dirs));
        // The same id in the other folder does, from either side.
        std::fs::write(&theirs, "").unwrap();
        assert!(shadowed_elsewhere("app", &mine, &dirs));
        assert!(shadowed_elsewhere("app", &theirs, &dirs));
        // Another id does not.
        assert!(!shadowed_elsewhere("other", &first.join("other.desktop"), &dirs));
        _ = std::fs::remove_dir_all(first);
        _ = std::fs::remove_dir_all(second);
    }

    #[test]
    fn a_key_with_no_system_default_directory_is_readable() {
        // `Config::get` falls back to `get_system_default` when the local key
        // is absent; with no /usr/share/cosmic/<id> (the normal case) that
        // yields `NoConfigDirectory`, which just means "not configured yet".
        use cosmic::cosmic_config::Error;
        assert!(readable::<u32>(&Err(Error::NoConfigDirectory)));
    }
}

#[cfg(test)]
mod prefs_tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// A store whose writes land in a list instead of the disk.
    fn recording(initial: Prefs) -> (PrefStore, Arc<Mutex<Vec<String>>>) {
        let written = Arc::new(Mutex::new(Vec::new()));
        let sink = written.clone();
        let store = PrefStore::new(initial, move |pref| {
            let line = match pref {
                Pref::Launched(list) => format!("launched={list:?}"),
                Pref::AllView(view) => format!("all_view={view}"),
                Pref::MenuSize(size) => format!("menu_size={size:?}"),
                Pref::Groups(g) => format!("groups={:?} next={}", g.stored, g.next),
            };
            sink.lock().unwrap().push(line);
            Ok(())
        });
        (store, written)
    }

    #[test]
    fn nothing_is_written_while_the_store_is_only_asked_or_changed_back() {
        let on_disk = Prefs { all_view: Some(1), ..Prefs::default() };
        let (store, written) = recording(on_disk);
        store.all_view(1);
        drop(store);
        assert!(written.lock().unwrap().is_empty());
    }

    #[test]
    fn a_burst_of_changes_is_one_write_of_the_last_one_made_when_the_store_is_dropped() {
        let (store, written) = recording(Prefs::default());
        for view in [1, 2, 0, 2] {
            store.all_view(view);
        }
        assert_eq!(store.current().all_view, Some(2));
        drop(store);
        assert_eq!(*written.lock().unwrap(), ["all_view=2"]);
    }

    #[test]
    fn only_the_keys_that_changed_are_written_with_their_own_values() {
        let on_disk = Prefs {
            launched: Some(vec![("a".into(), 1)]),
            all_view: Some(0),
            menu_size: Some((800, 600)),
            ..Prefs::default()
        };
        let (store, written) = recording(on_disk);
        store.launched(&[("b".into(), 7), ("a".into(), 1)]);
        store.menu_size((900, 700));
        drop(store);
        assert_eq!(
            *written.lock().unwrap(),
            ["launched=[(\"b\", 7), (\"a\", 1)]", "menu_size=(900, 700)"]
        );
    }

    /// Groups with one user group of the given name, and the id the next one gets.
    fn named_groups(name: &str) -> groups::Groups {
        groups::Groups::from_stored(vec![(3, name.to_string())], Vec::new(), Vec::new()).with_next(9)
    }

    #[test]
    fn changed_groups_are_written_with_the_stored_lists_and_next_when_the_store_is_dropped() {
        let (store, written) = recording(Prefs::default());
        let g = named_groups("Work");
        store.groups(&g);
        assert_eq!(store.current().groups, Some(StoredGroups::of(&g)));
        drop(store);
        let (user, place, order) = g.to_stored();
        assert_eq!(
            *written.lock().unwrap(),
            [format!("groups={:?} next=9", (user, place, order))]
        );
    }

    #[test]
    fn groups_equal_to_the_last_written_are_not_written_again() {
        let g = named_groups("Work");
        let on_disk = Prefs { groups: Some(StoredGroups::of(&g)), ..Prefs::default() };
        let (store, written) = recording(on_disk);
        store.groups(&g);
        store.0.flush();
        assert!(written.lock().unwrap().is_empty());
        store.groups(&named_groups("Play"));
        store.0.flush();
        store.groups(&named_groups("Play"));
        drop(store);
        assert_eq!(written.lock().unwrap().len(), 1);
    }

    #[test]
    fn groups_that_could_not_be_read_are_never_scheduled_for_saving() {
        let g = named_groups("Work");
        assert_eq!(groups_to_save(true, &g), None);
        assert_eq!(groups_to_save(false, &g), Some(StoredGroups::of(&g)));
    }

    #[test]
    fn a_groups_write_that_fails_is_tried_again_at_the_next_flush() {
        let attempts = Arc::new(Mutex::new(0u32));
        let sink = attempts.clone();
        let store = PrefStore::new(Prefs::default(), move |pref| {
            let Pref::Groups(_) = pref else { return Ok(()) };
            let mut n = sink.lock().unwrap();
            *n += 1;
            if *n == 1 { Err(std::io::Error::other("disk full")) } else { Ok(()) }
        });
        store.groups(&named_groups("Work"));
        store.0.flush();
        store.groups(&named_groups("Work"));
        drop(store);
        assert_eq!(*attempts.lock().unwrap(), 2);
    }

    #[test]
    fn a_write_that_fails_is_tried_again_at_the_next_flush_and_loses_nothing() {
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let sink = attempts.clone();
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let failing = fail.clone();
        let store = PrefStore::new(Prefs::default(), move |pref| {
            let Pref::MenuSize(size) = pref else { return Ok(()) };
            sink.lock().unwrap().push(size);
            if failing.load(Ordering::SeqCst) {
                Err(std::io::Error::other("disk full"))
            } else {
                Ok(())
            }
        });
        store.menu_size((900, 700));
        store.0.flush();
        fail.store(false, Ordering::SeqCst);
        store.menu_size((900, 700));
        drop(store);
        assert_eq!(*attempts.lock().unwrap(), [(900, 700), (900, 700)]);
    }

    #[test]
    fn the_panel_anchor_is_top_only_when_it_says_top() {
        assert!(anchor_is_top("Top"));
        assert!(anchor_is_top("Top\n"));
        assert!(!anchor_is_top("Bottom"));
        assert!(!anchor_is_top(""));
        assert!(!anchor_is_top("Topmost"));
    }

    #[test]
    fn the_anchor_is_read_from_the_panels_directory_and_a_missing_one_is_not_top() {
        let dir = std::env::temp_dir().join(format!("cosmic-start-anchor-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!read_anchor(&dir));
        std::fs::write(dir.join("anchor"), "Top").unwrap();
        assert!(read_anchor(&dir));
        std::fs::write(dir.join("anchor"), "Left").unwrap();
        assert!(!read_anchor(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
