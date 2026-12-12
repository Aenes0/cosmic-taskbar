// SPDX-License-Identifier: GPL-3.0-only

//! The notifications' own process (`--notifications`): the one that listens
//! to the bus, keeps the history on disk, and serves the applets over D-Bus.
//! Each applet reads the file when told `Changed`, and asks for its changes
//! here, so they all show the same history. No timer: it wakes for a
//! notification, a request, or the bus going away.

use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::SystemTime,
};

use futures::StreamExt;
use zbus::{
    object_server::{InterfaceRef, SignalEmitter},
    zvariant::OwnedValue,
};

use crate::shell::supervisor::Stop;

use super::{Event, NAME, Notification, PATH, Store, apply, watch};

const FDO_NAME: &str = "org.freedesktop.Notifications";
const FDO_PATH: &str = "/org/freedesktop/Notifications";
const APPLET_PATH: &str = "/com/system76/NotificationsApplet";

/// Native `org.freedesktop.Notifications` server owned directly by
/// `central-notifications.service` — completely removes any dependency on
/// `cosmic-cosmetics` or the system `cosmic-notifications` daemon.
pub struct FdoNotifications {
    store: Arc<Store>,
    next_id: AtomicU32,
    history_iface: tokio::sync::OnceCell<InterfaceRef<Service>>,
}

impl FdoNotifications {
    fn new(store: Arc<Store>) -> Self {
        let start_id = store
            .load()
            .iter()
            .map(|n| n.id)
            .max()
            .unwrap_or(0)
            .saturating_add(1)
            .max(1);
        Self {
            store,
            next_id: AtomicU32::new(start_id),
            history_iface: tokio::sync::OnceCell::new(),
        }
    }

    async fn emit_changed(&self) {
        if let Some(iface) = self.history_iface.get() {
            announce(iface).await;
        }
    }
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl FdoNotifications {
    fn get_capabilities(&self) -> Vec<String> {
        vec![
            "actions".into(),
            "action-icons".into(),
            "body".into(),
            "body-markup".into(),
            "icon-static".into(),
            "persistence".into(),
            "sound".into(),
        ]
    }

    fn get_server_information(&self) -> (String, String, String, String) {
        (
            "cosmic-taskbar".into(),
            "Aenes0".into(),
            "0.1.0".into(),
            "1.2".into(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &self,
        app_name: String,
        replaces_id: u32,
        app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        hints: HashMap<String, OwnedValue>,
        expire_timeout: i32,
    ) -> u32 {
        let id = if replaces_id != 0 {
            replaces_id
        } else {
            self.next_id.fetch_add(1, Ordering::Relaxed)
        };
        let hint_str = |key: &str| {
            hints
                .get(key)
                .and_then(|v| String::try_from(v.clone()).ok())
        };
        let hint_i32 = |key: &str| {
            hints
                .get(key)
                .and_then(|v| i32::try_from(v.clone()).ok())
                .unwrap_or(0)
        };
        // Centered OSD pills (e.g. logi-osd CapsLock/NumLock/FnLock/backlight/host switch):
        // emitted directly to `central --panels` via D-Bus signal and never stored in history.
        if hint_str("x-estilo").as_deref() == Some("osd") {
            if let Some(hist) = self.history_iface.get() {
                let tone = hint_str("x-tom").unwrap_or_else(|| "normal".to_owned());
                let dots_on = hint_i32("x-pontos");
                let dots_total = hint_i32("x-pontos-total");
                let effective_body = if !body.is_empty() {
                    body.clone()
                } else if dots_total == 0 && hints.contains_key("value") {
                    format!("{}%", hint_i32("value").clamp(0, 100))
                } else {
                    String::new()
                };
                let timeout_ms = if expire_timeout > 0 { expire_timeout } else { 1400 };
                _ = Service::osd(
                    hist.signal_emitter(),
                    &app_icon,
                    &summary,
                    &effective_body,
                    &tone,
                    dots_on,
                    dots_total,
                    timeout_ms,
                )
                .await;
            }
            return id;
        }
        if !watch::skip_in_history(&hints) {
            let hint = hint_str;
            let original = hint("image-path")
                .map(|p| p.strip_prefix("file://").unwrap_or(&p).to_owned())
                .filter(|p| p.starts_with('/') && Path::new(p).is_file());
            let image_path = match original {
                Some(original) => thumbnail_in_background(original).await,
                None => None,
            };
            let notification = Notification {
                id,
                icon: watch::app_icon(
                    &app_name,
                    hint("desktop-entry").as_deref(),
                    &app_icon,
                    hint("image-path").as_deref(),
                ),
                app: watch::cap(app_name, watch::SHORT),
                summary: watch::cap(summary, watch::SHORT),
                body: watch::cap(watch::plain(&body), watch::BODY),
                actions: actions
                    .chunks(2)
                    .filter_map(|pair| match pair {
                        [key, label] => Some((
                            watch::cap(key.clone(), watch::SHORT),
                            watch::cap(label.clone(), watch::SHORT),
                        )),
                        _ => None,
                    })
                    .take(watch::ACTIONS)
                    .collect(),
                image_path,
                time: SystemTime::now(),
                restored: false,
                seen: false,
            };
            if self.store.update(|list| apply(list, Event::New(notification))).1 {
                self.emit_changed().await;
            }
            if !crate::central::services::DO_NOT_DISTURB.get()
                && let Some(sound_name) = hint("sound-name").filter(|s| !s.is_empty())
            {
                play_sound(&sound_name);
            }
        }
        id
    }

    async fn close_notification(
        &self,
        id: u32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        if self.store.update(|list| apply(list, Event::Closed(id))).1 {
            self.emit_changed().await;
        }
        Self::notification_closed(&emitter, id, 3).await?;
        Ok(())
    }

    #[zbus(signal)]
    async fn notification_closed(
        emitter: &SignalEmitter<'_>,
        id: u32,
        reason: u32,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn action_invoked(
        emitter: &SignalEmitter<'_>,
        id: u32,
        action_key: &str,
    ) -> zbus::Result<()>;
}

/// Compatibility interface so `notifications::invoke(id, action)` (used by
/// both our Central panel and floating toasts) emits `ActionInvoked` on
/// `org.freedesktop.Notifications` (waking `notify-send --wait`, e.g. `print-recorte`).
struct AppletCompat {
    store: Arc<Store>,
    fdo_iface: tokio::sync::OnceCell<InterfaceRef<FdoNotifications>>,
    history_iface: tokio::sync::OnceCell<InterfaceRef<Service>>,
}

#[zbus::interface(name = "com.system76.NotificationsApplet")]
impl AppletCompat {
    async fn invoke_action(&self, id: u32, action: &str) -> zbus::fdo::Result<()> {
        if let Some(fdo) = self.fdo_iface.get() {
            _ = FdoNotifications::action_invoked(fdo.signal_emitter(), id, action).await;
            _ = FdoNotifications::notification_closed(fdo.signal_emitter(), id, 2).await;
        }
        if self.store.update(|list| apply(list, Event::Closed(id))).1
            && let Some(hist) = self.history_iface.get()
        {
            announce(hist).await;
        }
        Ok(())
    }
}

/// Where the toast thumbnails live, inside the user's cache.
pub const TOAST_THUMBS_DIR: &str = "toast-thumbs";
/// How many thumbnails are kept; the oldest go first.
pub const TOAST_THUMBS_KEEP: usize = 32;

fn thumbs_dir() -> Option<PathBuf> {
    let cache = match std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME")?).join(".cache"),
    };
    Some(cache.join(crate::central::APP_ID).join(TOAST_THUMBS_DIR))
}

/// The picture of a toast, reduced off the service's thread. Anything that goes wrong is said and
/// the toast simply has no picture.
async fn thumbnail_in_background(original: String) -> Option<String> {
    let Some(dir) = thumbs_dir() else {
        tracing::warn!("no cache directory for the toast picture of {original}");
        return None;
    };
    let stored = blocking_picture(move || store_thumbnail(&dir, Path::new(&original))).await?;
    Some(stored.to_string_lossy().into_owned())
}

/// Runs the picture work on the blocking pool. It decodes a file someone else made, so a panic in it
/// (or the task failing otherwise) is said and the toast has no picture: it never goes further.
async fn blocking_picture(work: impl FnOnce() -> Option<PathBuf> + Send + 'static) -> Option<PathBuf> {
    match tokio::task::spawn_blocking(|| crate::shell::supervisor::contain(work)).await {
        Ok(Ok(stored)) => stored,
        Ok(Err(why)) => {
            tracing::warn!("the toast picture work panicked: {why}");
            None
        }
        Err(error) => {
            tracing::warn!("the toast picture task failed: {error}");
            None
        }
    }
}

/// The thumbnail of `original` inside `dir` (made if it is not there yet), named after the file's
/// path, size and modification time so the same picture is only reduced once.
fn store_thumbnail(dir: &Path, original: &Path) -> Option<PathBuf> {
    let meta = std::fs::metadata(original)
        .map_err(|error| tracing::warn!("cannot stat the toast picture {}: {error}", original.display()))
        .ok()?;
    let mut hasher = DefaultHasher::new();
    original.hash(&mut hasher);
    meta.len().hash(&mut hasher);
    meta.modified().ok().hash(&mut hasher);
    let target = dir.join(format!("{:016x}.png", hasher.finish()));
    if target.is_file() {
        touch(&target);
        return Some(target);
    }
    let bytes = std::fs::read(original)
        .map_err(|error| tracing::warn!("cannot read the toast picture {}: {error}", original.display()))
        .ok()?;
    let Some((width, height, rgba)) = super::toast::thumbnail(&bytes) else {
        tracing::warn!("the toast picture {} is not an image", original.display());
        return None;
    };
    let written = std::fs::create_dir_all(dir).map_err(|e| e.to_string()).and_then(|()| {
        let picture = image::RgbaImage::from_raw(width, height, rgba).ok_or("bad thumbnail size")?;
        let partial = target.with_extension("part");
        picture.save_with_format(&partial, image::ImageFormat::Png).map_err(|e| e.to_string())?;
        std::fs::rename(&partial, &target).map_err(|e| e.to_string())
    });
    if let Err(error) = written {
        tracing::warn!("cannot store the toast thumbnail in {}: {error}", dir.display());
        return None;
    }
    prune(dir, TOAST_THUMBS_KEEP);
    Some(target)
}

/// Marks a reused thumbnail as new, so the pruning (by age) does not take the latest one away.
fn touch(file: &Path) {
    let renewed = std::fs::File::options()
        .write(true)
        .open(file)
        .and_then(|f| f.set_modified(SystemTime::now()));
    if let Err(error) = renewed {
        tracing::warn!("cannot renew the toast thumbnail {}: {error}", file.display());
    }
}

/// Keeps the `keep` newest files of `dir` and deletes the rest.
fn prune(dir: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut files: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok().filter(|m| m.is_file())?;
            Some((meta.modified().ok()?, entry.path()))
        })
        .collect();
    if files.len() <= keep {
        return;
    }
    files.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, old) in files.into_iter().skip(keep) {
        if let Err(error) = std::fs::remove_file(&old) {
            tracing::warn!("cannot prune the toast thumbnail {}: {error}", old.display());
        }
    }
}

fn play_sound(name: &str) {
    let candidates = [
        format!("/usr/share/sounds/freedesktop/stereo/{name}.oga"),
        format!("/usr/share/sounds/freedesktop/stereo/{name}.ogg"),
        format!("/usr/share/sounds/freedesktop/stereo/{name}.wav"),
        "/usr/share/sounds/freedesktop/stereo/message.oga".to_owned(),
    ];
    let Some(file) = candidates.into_iter().find(|p| std::path::Path::new(p).is_file()) else {
        return;
    };
    if let Ok(child) = std::process::Command::new("pw-play")
        .arg(&file)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        crate::shared::spawn::reap(child);
    }
}

/// What the applets talk to.
pub struct Service {
    store: Arc<Store>,
}

#[zbus::interface(name = "io.github.Aenes0.CosmicCentral.Notifications")]
impl Service {
    /// Drop one entry of the history, the live one or the restored one.
    async fn remove(
        &self,
        id: u32,
        restored: bool,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        if self.store.update(|list| super::remove(list, id, restored)).1 {
            Self::changed(&emitter).await?;
        }
        Ok(())
    }

    /// Empty the history. The applet closes the live ones on the daemon.
    async fn clear(&self, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) -> zbus::fdo::Result<()> {
        if self.store.update(|list| _ = super::clear(list)).1 {
            Self::changed(&emitter).await?;
        }
        Ok(())
    }

    /// Everything in the history was shown: none counts as new.
    async fn seen(&self, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) -> zbus::fdo::Result<()> {
        if self.store.update(|list| super::mark_seen(list)).1 {
            Self::changed(&emitter).await?;
        }
        Ok(())
    }

    /// The history on disk changed.
    #[zbus(signal)]
    async fn changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    /// A transient centered OSD pill (e.g. `logi-osd` keyboard/device status).
    #[allow(clippy::too_many_arguments)]
    #[zbus(signal)]
    async fn osd(
        emitter: &SignalEmitter<'_>,
        icon: &str,
        summary: &str,
        body: &str,
        tone: &str,
        dots_on: i32,
        dots_total: i32,
        timeout_ms: i32,
    ) -> zbus::Result<()>;
}

/// Takes the name and serves the history. Fails with `NameTaken` when another
/// service already runs.
pub async fn serve(conn: zbus::connection::Builder<'_>, service: Service) -> zbus::Result<zbus::Connection> {
    conn.name(NAME)?
        .replace_existing_names(false)
        .serve_at(PATH, service)?
        .build()
        .await
}

/// The old entry point: the process ends here, whatever the reason.
pub fn main() -> ! {
    match run(Stop::default()) {
        Ok(()) => std::process::exit(0),
        Err(reason) => {
            tracing::error!("{reason}");
            eprintln!("{reason}");
            std::process::exit(1);
        }
    }
}

/// The supervised service: `Ok` only when asked to stop; any other end is an
/// `Err` with the reason, and the supervisor starts it again.
pub fn run(stop: Stop) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("the notifications' runtime didn't start: {err}"))?;
    runtime.block_on(async {
        let builder = zbus::connection::Builder::session()
            .map_err(|err| format!("the notifications couldn't serve on the session bus: {err}"))?;
        serve_on(builder, Arc::new(Store::user()), &stop).await
    })
}

/// Serves on the bus the builder points at till `stop` is asked (`Ok`), or
/// till the service ends on its own (`Err`: why).
async fn serve_on(
    builder: zbus::connection::Builder<'_>,
    store: Arc<Store>,
    stop: &Stop,
) -> Result<(), String> {
    tokio::select! {
        biased;
        () = stop.wait() => Ok(()),
        reason = follow(builder, store) => Err(reason),
    }
}

/// Serves and follows the bus till one of them ends: why it ended.
/// Owns `org.freedesktop.Notifications` natively (replacing `cosmic-cosmetics`
/// / stock `cosmic-notifications`), falling back to passive bus monitoring only
/// if another non-replaceable daemon holds the name.
async fn follow(builder: zbus::connection::Builder<'_>, store: Arc<Store>) -> String {
    let fdo = FdoNotifications::new(store.clone());
    let applet_compat = AppletCompat {
        store: store.clone(),
        fdo_iface: tokio::sync::OnceCell::new(),
        history_iface: tokio::sync::OnceCell::new(),
    };
    let served = builder
        .name(NAME)
        .and_then(|b| b.replace_existing_names(false).serve_at(PATH, Service { store: store.clone() }))
        .and_then(|b| b.serve_at(FDO_PATH, fdo))
        .and_then(|b| b.serve_at(APPLET_PATH, applet_compat))
        .map(|b| b.build());
    let conn = match served {
        Ok(fut) => match fut.await {
            Ok(conn) => conn,
            Err(zbus::Error::NameTaken) => {
                return format!("another notifications service already runs: {NAME} is taken");
            }
            Err(err) => return format!("the notifications couldn't serve on the session bus: {err}"),
        },
        Err(err) => return format!("the notifications couldn't serve on the session bus: {err}"),
    };
    let iface = match conn.object_server().interface::<_, Service>(PATH).await {
        Ok(iface) => iface,
        Err(err) => return format!("the notifications' D-Bus interface is missing: {err}"),
    };
    let fdo_iface = conn.object_server().interface::<_, FdoNotifications>(FDO_PATH).await.ok();
    if let Some(ref fdo_ref) = fdo_iface {
        _ = fdo_ref.get().await.history_iface.set(iface.clone());
    }
    if let Ok(compat_ref) = conn.object_server().interface::<_, AppletCompat>(APPLET_PATH).await {
        let compat = compat_ref.get().await;
        if let Some(ref fdo_ref) = fdo_iface {
            _ = compat.fdo_iface.set(fdo_ref.clone());
        }
        _ = compat.history_iface.set(iface.clone());
    }

    // Request `org.freedesktop.Notifications` (replacing any legacy daemon like cosmic-cosmetics).
    let flags = zbus::fdo::RequestNameFlags::ReplaceExisting
        | zbus::fdo::RequestNameFlags::AllowReplacement
        | zbus::fdo::RequestNameFlags::DoNotQueue;
    let dbus = zbus::fdo::DBusProxy::new(&conn).await.ok();
    // Subscribed before asking: the name can't be lost unseen.
    let name_lost = match &dbus {
        Some(dbus) => dbus.receive_name_lost().await.ok(),
        None => None,
    };
    let owns_fdo = match &dbus {
        Some(dbus) => match dbus.request_name(FDO_NAME.try_into().unwrap(), flags).await {
            Ok(zbus::fdo::RequestNameReply::PrimaryOwner | zbus::fdo::RequestNameReply::AlreadyOwner) => {
                tracing::info!("owned {FDO_NAME} natively (zero external notification daemon needed)");
                true
            }
            Ok(reply) => {
                tracing::warn!("could not own {FDO_NAME} ({reply:?}); falling back to bus monitor");
                false
            }
            Err(err) => {
                tracing::warn!("request_name({FDO_NAME}) failed: {err}; falling back to bus monitor");
                false
            }
        },
        None => false,
    };

    // What's on disk is from an earlier run: restored, its popups are gone.
    store.change(|list| {
        super::revive(list);
        watch::tidy(list);
    });
    announce(&iface).await;

    // The history reaches its file a moment after the change (grouped writes): the applets that
    // read the file are told again once it is there. The hook runs on the writer thread, perhaps
    // with the registry's lock taken, so it only wakes a task here; that one signals.
    let saved = Arc::new(tokio::sync::Notify::new());
    let wake = saved.clone();
    store.on_saved(move || wake.notify_one());
    let announcing = announce_when_saved(&iface, &saved);
    futures::pin_mut!(announcing);

    let mut gone = Box::pin(closed(&conn));
    if owns_fdo {
        let lost = fdo_name_lost(name_lost);
        futures::pin_mut!(lost);
        return tokio::select! {
            () = &mut gone => "the session bus went away".to_owned(),
            reason = &mut lost => reason,
            never = &mut announcing => match never {},
        };
    }

    // Fallback: passive monitor if another daemon refused replacement.
    let events = match watch::events().await {
        Ok(events) => events,
        Err(err) => return format!("cannot watch notifications on the bus: {err}"),
    };
    futures::pin_mut!(events);
    loop {
        tokio::select! {
            event = events.next() => match event {
                Some(event) => {
                    if store.update(|list| apply(list, event)).1 {
                        announce(&iface).await;
                    }
                }
                None => return "the notifications stream on the bus ended".to_owned(),
            },
            () = &mut gone => return "the session bus went away".to_owned(),
            never = &mut announcing => match never {},
        }
    }
}

/// `Changed` again each time the history is written to its file, for as long as it is polled.
async fn announce_when_saved(iface: &InterfaceRef<Service>, saved: &tokio::sync::Notify) -> std::convert::Infallible {
    loop {
        saved.notified().await;
        announce(iface).await;
    }
}

/// Till `org.freedesktop.Notifications` is taken from this connection (a
/// daemon that replaces it): why. Pends forever when the signal can't be
/// followed; the bus going away still ends the service then.
async fn fdo_name_lost(stream: Option<zbus::fdo::NameLostStream>) -> String {
    let Some(mut stream) = stream else {
        return std::future::pending().await;
    };
    while let Some(signal) = stream.next().await {
        match signal.args() {
            Ok(args) if args.name == FDO_NAME => return format!("name lost: {FDO_NAME}"),
            Ok(_) => {}
            Err(err) => tracing::warn!("notifications: a NameLost signal wasn't read: {err}"),
        }
    }
    std::future::pending().await
}

/// `Changed`, to every applet listening.
async fn announce(iface: &InterfaceRef<Service>) {
    if let Err(err) = Service::changed(iface.signal_emitter()).await {
        tracing::warn!("notifications: Changed not signalled: {err}");
    }
}

/// Till the connection's socket closes: its message stream ends then. Each
/// message coming in wakes this once; no timer.
async fn closed(conn: &zbus::Connection) {
    let mut messages = zbus::MessageStream::from(conn);
    while let Some(message) = messages.next().await {
        if let Err(err) = message {
            tracing::error!("notifications: the session bus connection broke: {err}");
            return;
        }
    }
}

/// A D-Bus of its own, for the tests: the session's isn't touched, and with no
/// service directories configured, nothing installed gets activated.
#[cfg(test)]
pub(super) mod testbus {
    use std::{
        io::{BufRead, BufReader},
        path::{Path, PathBuf},
        process::{Child, ChildStdout, Command, Stdio},
        sync::atomic::{AtomicUsize, Ordering},
    };

    const DAEMON: &str = "/usr/bin/dbus-daemon";

    /// No `<standard_session_servicedirs/>`: no service can be activated.
    const CONFIG: &str = "<busconfig><type>session</type><listen>unix:tmpdir=/tmp</listen><auth>EXTERNAL</auth>\
        <policy context=\"default\"><allow send_destination=\"*\" eavesdrop=\"true\"/>\
        <allow eavesdrop=\"true\"/><allow own=\"*\"/></policy></busconfig>";

    static COUNT: AtomicUsize = AtomicUsize::new(0);

    /// The bus, running while this lives.
    pub struct Bus {
        child: Child,
        address: String,
        config: PathBuf,
        // Held open: the daemon isn't written to a closed pipe.
        _stdout: BufReader<ChildStdout>,
    }

    impl Bus {
        /// None when there's no dbus-daemon: the test is skipped.
        pub fn start() -> Option<Bus> {
            if !Path::new(DAEMON).exists() {
                return None;
            }
            let config = std::env::temp_dir().join(format!(
                "central-notifications-bus-{}-{}.conf",
                std::process::id(),
                COUNT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::write(&config, CONFIG).expect("the bus's config wasn't written");
            let mut child = Command::new(DAEMON)
                .arg(format!("--config-file={}", config.display()))
                .args(["--nofork", "--print-address"])
                .stdout(Stdio::piped())
                .spawn()
                .expect("dbus-daemon didn't start");
            let mut stdout = BufReader::new(child.stdout.take().expect("dbus-daemon's stdout"));
            let mut address = String::new();
            stdout.read_line(&mut address).expect("dbus-daemon's address");
            let address = address.trim().to_string();
            assert!(!address.is_empty(), "dbus-daemon printed no address");
            Some(Bus { child, address, config, _stdout: stdout })
        }

        pub fn address(&self) -> &str {
            &self.address
        }
    }

    impl Drop for Bus {
        fn drop(&mut self) {
            _ = self.child.kill();
            _ = self.child.wait();
            _ = std::fs::remove_file(&self.config);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, time::Duration};

    use zbus::connection::Builder;

    use super::{super::{Action, HistoryProxy, Notification, request}, *};

    #[test]
    fn a_panic_making_a_toast_picture_leaves_the_toast_without_one() {
        assert!(crate::shell::supervisor::survives_with_hook(
            "central::notifications::service::tests::a_panic_making_a_toast_picture_leaves_the_toast_without_one",
            || {
                let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();

                let (panicked, fine) = runtime.block_on(async {
                    let panicked = blocking_picture(|| panic!("injected: the decoder falls")).await;
                    let fine = blocking_picture(|| Some(PathBuf::from("/a/thumb.png"))).await;
                    (panicked, fine)
                });

                assert_eq!(panicked, None, "a panic is a toast without a picture");
                assert_eq!(fine, Some(PathBuf::from("/a/thumb.png")), "the next picture is made as usual");
            }
        ));
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("central-notifications-{name}-{}", std::process::id()));
        _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn note(id: u32, restored: bool) -> Notification {
        Notification {
            id,
            app: "app".to_owned(),
            icon: String::new(),
            summary: format!("summary {id}"),
            body: String::new(),
            actions: Vec::new(),
            image_path: None,
            time: std::time::SystemTime::UNIX_EPOCH,
            restored,
            seen: false,
        }
    }

    /// The next Changed signal, or a failure after a while.
    async fn next_change<S: futures::Stream + Unpin>(changes: &mut S) {
        tokio::time::timeout(Duration::from_secs(5), changes.next())
            .await
            .expect("no Changed signal")
            .expect("signal stream ended");
    }

    #[tokio::test]
    async fn methods_write_the_file_and_signal_changed() {
        let Some(bus) = testbus::Bus::start() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let store = Arc::new(Store::at(scratch("methods")));
        store.change(|list| *list = vec![note(1, false), note(2, true), note(3, false)]);
        let _server = serve(Builder::address(bus.address()).unwrap(), Service { store: store.clone() })
            .await
            .unwrap();
        let client = Builder::address(bus.address()).unwrap().build().await.unwrap();
        let proxy = HistoryProxy::new(&client).await.unwrap();
        let mut changes = proxy.receive_changed().await.unwrap();

        proxy.seen().await.unwrap();
        assert!(store.load().iter().all(|n| n.seen));
        next_change(&mut changes).await;

        proxy.remove(2, true).await.unwrap();
        let ids: Vec<u32> = store.load().iter().map(|n| n.id).collect();
        assert_eq!(ids, [1, 3]);
        next_change(&mut changes).await;

        proxy.remove(1, false).await.unwrap();
        let ids: Vec<u32> = store.load().iter().map(|n| n.id).collect();
        assert_eq!(ids, [3]);
        next_change(&mut changes).await;

        proxy.clear().await.unwrap();
        assert!(store.load().is_empty());
        next_change(&mut changes).await;
    }

    #[tokio::test]
    async fn remove_keeps_the_other_kind_with_the_same_id() {
        let Some(bus) = testbus::Bus::start() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let store = Arc::new(Store::at(scratch("samekey")));
        store.change(|list| *list = vec![note(7, false), note(7, true)]);
        let _server = serve(Builder::address(bus.address()).unwrap(), Service { store: store.clone() })
            .await
            .unwrap();
        let client = Builder::address(bus.address()).unwrap().build().await.unwrap();

        request(&client, Action::Remove(7, true)).await.unwrap();

        let left = store.load();
        assert_eq!(left.len(), 1);
        assert!(!left[0].restored);
    }

    #[tokio::test]
    async fn a_second_service_cannot_take_the_name() {
        let Some(bus) = testbus::Bus::start() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let service = || Service { store: Arc::new(Store::at(scratch("second"))) };
        let _first = serve(Builder::address(bus.address()).unwrap(), service()).await.unwrap();

        let second = serve(Builder::address(bus.address()).unwrap(), service()).await;

        assert!(matches!(second, Err(zbus::Error::NameTaken)), "{second:?}");
    }

    #[tokio::test]
    async fn a_request_without_the_service_is_an_error() {
        let Some(bus) = testbus::Bus::start() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let client = Builder::address(bus.address()).unwrap().build().await.unwrap();

        let asked = request(&client, Action::Seen).await;

        assert!(asked.is_err(), "{asked:?}");
    }

    fn big_png(path: &Path) {
        image::RgbaImage::from_pixel(1600, 900, image::Rgba([10, 120, 200, 255])).save(path).unwrap();
    }

    #[test]
    fn a_toast_image_is_stored_as_a_small_png() {
        let dir = scratch("thumbs");
        let original = dir.join("shot.png");
        big_png(&original);
        let cache = dir.join("cache");

        let stored = store_thumbnail(&cache, &original).expect("a picture is stored");

        assert_eq!(stored.extension().and_then(|e| e.to_str()), Some("png"));
        assert!(stored.starts_with(&cache));
        let (w, h) = image::image_dimensions(&stored).unwrap();
        assert!(w.max(h) <= crate::central::notifications::toast::TOAST_IMAGE_SIDE, "{w}x{h}");
        let long_ago = SystemTime::now() - Duration::from_secs(3600);
        std::fs::File::options().write(true).open(&stored).unwrap().set_modified(long_ago).unwrap();
        let before = SystemTime::now();
        assert_eq!(store_thumbnail(&cache, &original), Some(stored.clone()));
        assert!(std::fs::metadata(&stored).unwrap().modified().unwrap() >= before, "a reused thumbnail is new");
        assert!(store_thumbnail(&cache, &dir.join("missing.png")).is_none());
        _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_thumbnail_cache_keeps_only_the_newest() {
        let dir = scratch("prune");
        let keep = 3;
        let base = SystemTime::now() - Duration::from_secs(1000);
        for n in 0..keep + 4 {
            let file = std::fs::File::create(dir.join(format!("{n}.png"))).unwrap();
            file.set_modified(base + Duration::from_secs(n as u64)).unwrap();
        }

        prune(&dir, keep);

        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["4.png", "5.png", "6.png"]);
        _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_old_entry_point_ends_the_process() {
        let src = include_str!("service.rs");
        assert_eq!(src.matches("process::exit(").count(), 2 + 1); // the two in `main`, and this line
    }

    /// A stop already asked, got the way the supervisor hands it out.
    fn asked_stop() -> Stop {
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = crate::shell::supervisor::spawn("notifications-test", Default::default(), move |stop| {
            tx.send(stop).ok();
            Ok(())
        });
        let stop = rx.recv_timeout(Duration::from_secs(5)).expect("the service wasn't started");
        handle.stop();
        assert!(stop.requested());
        stop
    }

    #[tokio::test]
    async fn it_leaves_when_asked() {
        let Some(bus) = testbus::Bus::start() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let store = Arc::new(Store::at(scratch("asked")));
        let stop = asked_stop();

        let ended = tokio::time::timeout(
            Duration::from_secs(1),
            serve_on(Builder::address(bus.address()).unwrap(), store, &stop),
        )
        .await
        .expect("it didn't leave when asked");

        assert_eq!(ended, Ok(()));
    }

    #[tokio::test]
    async fn losing_the_fdo_name_is_an_error_not_an_exit() {
        let Some(bus) = testbus::Bus::start() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let store = Arc::new(Store::at(scratch("lost")));
        let stop = Stop::default();
        let thief = async {
            let client = Builder::address(bus.address()).unwrap().build().await.unwrap();
            let dbus = zbus::fdo::DBusProxy::new(&client).await.unwrap();
            let name: zbus::names::BusName = FDO_NAME.try_into().unwrap();
            // Wait till the service owns it: else the thief would take it first.
            let deadline = std::time::Instant::now() + Duration::from_secs(4);
            while dbus.get_name_owner(name.clone()).await.is_err() {
                assert!(std::time::Instant::now() < deadline, "the service never owned {FDO_NAME}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let flags = zbus::fdo::RequestNameFlags::ReplaceExisting | zbus::fdo::RequestNameFlags::DoNotQueue;
            let reply = dbus.request_name(FDO_NAME.try_into().unwrap(), flags).await.unwrap();
            assert_eq!(reply, zbus::fdo::RequestNameReply::PrimaryOwner);
            client
        };

        let (ended, _client) = tokio::join!(
            tokio::time::timeout(
                Duration::from_secs(5),
                serve_on(Builder::address(bus.address()).unwrap(), store, &stop),
            ),
            thief,
        );

        let ended = ended.expect("the service didn't notice losing the name");
        let reason = ended.expect_err("losing the name isn't a clean end");
        assert!(reason.starts_with("name lost"), "{reason}");
    }
}
