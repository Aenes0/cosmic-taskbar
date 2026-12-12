use super::*;

const BUS_NAME: &str = "io.github.Aenes0.CosmicStart";
const BUS_PATH: &str = "/io/github/Aenes0/CosmicStart";

/// The old D-Bus interface, kept for the shortcuts and scripts that still call it: what it is
/// asked becomes the menu's own message, as a command on the shell's socket does.
struct Service(mpsc::Sender<Message>);

#[zbus::interface(name = "io.github.Aenes0.CosmicStart")]
impl Service {
    async fn toggle(&self) {
        _ = self.0.clone().send(Message::Toggle).await;
    }

    async fn tools(&self) {
        _ = self.0.clone().send(Message::Tools).await;
    }

    async fn close(&self) {
        _ = self.0.clone().send(Message::Hide).await;
    }
}

/// Serves the interface on the shell's session connection. A name that cannot be had is logged, not
/// fatal: the socket is the way in now, and nothing here ever ends the process.
pub(super) fn dbus_service() -> Subscription<Message> {
    struct Bus;
    Subscription::run_with(std::any::TypeId::of::<Bus>(), |_| {
        stream::channel(4, |output: mpsc::Sender<Message>| async move {
            if let Err(err) = crate::shell::dbus::serve(BUS_NAME, BUS_PATH, Service(output)).await {
                tracing::error!("cannot serve the start menu on D-Bus: {err}");
            }
            // The object server keeps the interface (and its sender); ending the stream would
            // only make iced start it again, in a loop.
            futures::future::pending::<()>().await;
        })
    })
}
