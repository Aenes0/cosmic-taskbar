//! One connection of each kind for the whole shell.
//!
//! With zbus' `tokio` feature the task that reads the socket lives on the tokio runtime that is
//! current when the connection is built. The supervised services (see `shell::supervisor`) run
//! on a runtime of their own that dies with every restart, which would take a cached connection
//! down with it. So the connections are built, and the name watchers run, on a runtime owned by
//! this module: one worker thread, never dropped.

use std::collections::BTreeSet;
use std::future::Future;
use std::sync::{Mutex, OnceLock, PoisonError};

use futures::StreamExt;
use tokio::sync::OnceCell;
use zbus::fdo::{DBusProxy, RequestNameFlags, RequestNameReply};

static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
/// Serialises the creation of [`RUNTIME`], so that a runtime that lost a race is never built (and
/// then dropped, which tokio forbids inside an async context).
static RUNTIME_INIT: Mutex<()> = Mutex::new(());
static SESSION: OnceCell<zbus::Connection> = OnceCell::const_new();
static SYSTEM: OnceCell<zbus::Connection> = OnceCell::const_new();
/// Well-known names that already have a watcher for `NameLost` / `NameAcquired`.
static WATCHED: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());

/// The runtime that owns the shell's D-Bus connections. A failure to build it is returned (and not
/// cached, so the next call tries again): the shell never panics or exits over it.
fn runtime() -> zbus::Result<&'static tokio::runtime::Runtime> {
    if let Some(runtime) = RUNTIME.get() {
        return Ok(runtime);
    }
    let _building = RUNTIME_INIT.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(runtime) = RUNTIME.get() {
        return Ok(runtime);
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("shell-dbus")
        .enable_all()
        .build()
        .map_err(|err| {
            zbus::Error::Failure(format!("could not start the shell's D-Bus runtime: {err}"))
        })?;
    Ok(RUNTIME.get_or_init(|| runtime))
}

/// Runs `work` on the D-Bus runtime and waits for it from whichever runtime asked.
async fn on_dbus_runtime<T, F>(work: F) -> zbus::Result<T>
where
    T: Send + 'static,
    F: Future<Output = zbus::Result<T>> + Send + 'static,
{
    match runtime()?.spawn(work).await {
        Ok(result) => result,
        Err(err) => Err(zbus::Error::Failure(format!(
            "the shell's D-Bus task did not finish: {err}"
        ))),
    }
}

/// The session-bus connection of the whole shell. A failure to connect is not cached.
pub async fn session() -> zbus::Result<zbus::Connection> {
    SESSION
        .get_or_try_init(|| on_dbus_runtime(async { zbus::Connection::session().await }))
        .await
        .cloned()
}

/// The system-bus connection of the whole shell. A failure to connect is not cached.
pub async fn system() -> zbus::Result<zbus::Connection> {
    SYSTEM
        .get_or_try_init(|| on_dbus_runtime(async { zbus::Connection::system().await }))
        .await
        .cloned()
}

/// Serves `iface` at `path` on the shared session connection and asks for `name`
/// (ReplaceExisting | AllowReplacement). Losing the name later is reported, never fatal.
///
/// Serving again at a `path` that already has an interface of this type (a service the supervisor
/// restarted) replaces the old one with the new one.
pub async fn serve<I: zbus::object_server::Interface>(
    name: &'static str,
    path: &'static str,
    iface: I,
) -> zbus::Result<()> {
    let conn = session().await?;
    let server = conn.object_server();

    // `at` takes the interface and drops it when the path is taken, so the old one goes first.
    match server.remove::<I, _>(path).await {
        Ok(_) | Err(zbus::Error::InterfaceNotFound) => {}
        Err(err) => return Err(err),
    }
    if !server.at(path, iface).await? {
        return Err(zbus::Error::Failure(format!(
            "{path} was taken again while serving {name}"
        )));
    }

    // The watcher must be subscribed before the name is requested, or the signal can be missed.
    watch_name(&conn, name).await;

    let flags = RequestNameFlags::ReplaceExisting | RequestNameFlags::AllowReplacement;
    match conn.request_name_with_flags(name, flags).await? {
        RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner => Ok(()),
        RequestNameReply::InQueue => {
            tracing::warn!(
                "{name} is owned by another process that does not allow replacement; queued for it"
            );
            Ok(())
        }
        RequestNameReply::Exists => Err(zbus::Error::NameTaken),
    }
}

/// Reports `NameLost` / `NameAcquired` for `name`, once per name. Never ends the shell; a failure
/// to subscribe only means no reports (and the next `serve` of the name tries again).
async fn watch_name(conn: &zbus::Connection, name: &'static str) {
    if !WATCHED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(name)
    {
        return;
    }
    let subscribed = async {
        let bus = DBusProxy::new(conn).await?;
        let lost = bus.receive_name_lost_with_args(&[(0, name)]).await?;
        let acquired = bus.receive_name_acquired_with_args(&[(0, name)]).await?;
        zbus::Result::Ok((lost, acquired))
    }
    .await;
    let (mut lost, mut acquired) = match subscribed {
        Ok(streams) => streams,
        Err(err) => {
            tracing::warn!("cannot watch the ownership of {name}: {err}");
            unwatch(name);
            return;
        }
    };
    let spawned = runtime().map(|runtime| {
        runtime.spawn(async move {
            loop {
                tokio::select! {
                    Some(_) = lost.next() => tracing::warn!("lost the bus name {name}"),
                    Some(_) = acquired.next() => tracing::info!("acquired the bus name {name}"),
                    else => break,
                }
            }
            unwatch(name);
        })
    });
    if let Err(err) = spawned {
        tracing::warn!("cannot watch the ownership of {name}: {err}");
        unwatch(name);
    }
}

fn unwatch(name: &'static str) {
    WATCHED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(name);
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_PATH: &str = "/io/github/Aenes0/CosmicTaskbar/Test";
    const TEST_INTERFACE: &str = "io.github.Aenes0.CosmicTaskbar.Test";

    struct Probe(u32);

    #[zbus::interface(name = "io.github.Aenes0.CosmicTaskbar.Test")]
    impl Probe {
        fn value(&self) -> u32 {
            self.0
        }
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a current-thread runtime")
    }

    #[test]
    #[ignore = "needs a session bus"]
    fn the_session_connection_outlives_the_runtime_that_asked_first() {
        let first = runtime();
        let name = first
            .block_on(async { session().await.map(|c| c.unique_name().cloned()) })
            .expect("the session bus");
        drop(first);

        let second = runtime();
        second.block_on(async {
            let conn = session().await.expect("the session bus, again");
            assert_eq!(conn.unique_name().cloned(), name);
            let id = zbus::fdo::DBusProxy::new(&conn)
                .await
                .expect("a bus proxy")
                .get_id()
                .await
                .expect("a call over the cached connection, after its first runtime is gone");
            assert!(!id.is_empty());
        });
    }

    #[test]
    #[ignore = "needs a session bus"]
    fn serving_again_replaces_the_old_interface() {
        let name: &'static str =
            Box::leak(format!("{TEST_INTERFACE}.p{}", std::process::id()).into_boxed_str());
        let rt = runtime();
        rt.block_on(async {
            serve(name, TEST_PATH, Probe(1))
                .await
                .expect("the first serve");
            serve(name, TEST_PATH, Probe(2))
                .await
                .expect("the second serve");

            let other = zbus::Connection::session()
                .await
                .expect("another connection");
            let reply = other
                .call_method(Some(name), TEST_PATH, Some(TEST_INTERFACE), "Value", &())
                .await
                .expect("a call to the served interface");
            let value: u32 = reply.body().deserialize().expect("a u32 reply");
            assert_eq!(value, 2);
        });
    }
}
