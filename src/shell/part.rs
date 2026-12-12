// SPDX-License-Identifier: GPL-3.0-only

//! Hosting of parts: what the shell needs from each application it hosts.

/// A child's task as its host's (what `central/corner.rs::lift` did, for any pair of types).
pub fn lift<M: Send + 'static, P: Send + 'static>(
    task: cosmic::app::Task<M>,
    wrap: fn(M) -> P,
) -> cosmic::app::Task<P> {
    task.map(move |action| match action {
        cosmic::Action::App(message) => cosmic::Action::App(wrap(message)),
        cosmic::Action::Cosmic(action) => cosmic::Action::Cosmic(action),
        // libcosmic be7937d: surface actions carry the message type too.
        cosmic::Action::Surface(action) => cosmic::Action::Surface(action.map(wrap)),
        cosmic::Action::None => cosmic::Action::None,
    })
}

/// Whether `id` is among `mine` (a part's surfaces, not all of them necessarily open).
pub fn owns_any(mine: &[Option<cosmic::iced::window::Id>], id: cosmic::iced::window::Id) -> bool {
    mine.iter().any(|surface| *surface == Some(id))
}

/// A periodic wake-up a part asks for; `subscription()` builds its time subscriptions from `timers()`
/// and nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timer {
    /// An animation is running.
    Animation,
    /// The preview's thumbnails are refreshed while it is shown.
    PreviewRefresh,
    /// A toast on screen counts down.
    ToastExpiry,
    /// A clock is shown.
    // No part asks for it yet; the parts that match on `Timer` already name it.
    #[allow(dead_code)]
    Clock,
    /// The shell's systemd watchdog beat, every 10 s, draws nothing.
    Watchdog,
}

/// An application hosted by the shell.
pub trait Part: cosmic::Application {
    /// Whether `id` is one of this part's surfaces; events for any other id are not its business.
    fn owns(&self, id: cosmic::iced::window::Id) -> bool;
    /// Takes a fresh copy of the shell's core and applies over it what this part set on its own
    /// (app type, auto blur), so each part looks as it did alone.
    fn adopt_core(&mut self, core: &cosmic::app::Core);
    /// The shell's window snapshot changed; most parts do not care.
    fn windows_changed(
        &mut self,
        _snapshot: &std::sync::Arc<crate::shell::windows::Snapshot>,
    ) -> cosmic::app::Task<Self::Message> {
        cosmic::app::Task::none()
    }
    /// The picture of `window` changed; most parts do not care.
    fn thumb_changed(&mut self, _window: &str) -> cosmic::app::Task<Self::Message> {
        cosmic::app::Task::none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owns_any_finds_only_ids_in_the_list() {
        let a = cosmic::iced::window::Id::unique();
        let b = cosmic::iced::window::Id::unique();
        assert!(owns_any(&[None, Some(a)], a));
        assert!(!owns_any(&[None, Some(a)], b));
        assert!(!owns_any(&[], a));
    }
}
