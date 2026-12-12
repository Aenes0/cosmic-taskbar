use super::*;

/// How long the menu has to let go of the keyboard before a window is activated.
const ACTIVATE_DELAY: Duration = Duration::from_millis(60);

/// Starts a program and leaves it be: through the one launcher (a scope of its own, the session's
/// environment, collected when it ends).
pub(super) fn spawn(program: &str, args: &[&str]) {
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    crate::shared::spawn::command(program, &args);
}

/// This program, where it is now: after a reinstall the running one's file
/// is gone, and Linux names it "… (deleted)"; the new one is at that path.
pub fn self_exe() -> PathBuf {
    std::env::current_exe()
        .map(|exe| {
            let path = exe.to_string_lossy();
            PathBuf::from(path.strip_suffix(" (deleted)").unwrap_or(&path))
        })
        .unwrap_or_else(|_| PathBuf::from("cosmic-ext-applet-start"))
}

/// Starts a program apart from the panel: not on the applet's own Wayland socket, which the panel
/// passes down, but through the one launcher, in a scope of its own, to outlive the applet.
pub fn spawn_clean(program: &str, args: &[&str]) {
    spawn(program, args);
}

impl StartMenu {
    pub(super) fn launch(&mut self, index: usize, exec: Option<String>) -> app::Task<Message> {
        let app = &self.apps[index];
        let Some(exec) = exec.or_else(|| app.exec.clone()) else {
            return self.hide();
        };
        let id = app.id.clone();
        let terminal = app.terminal;
        self.launched.retain(|(launched, _)| *launched != id);
        self.launched.insert(0, (id.clone(), now()));
        self.launched.truncate(12);
        self.prefs.launched(&self.launched);
        // The app gets the session's environment, not this process's renderer or thread settings
        // (the launcher leaves those out), and its own scope.
        let launch = Task::perform(
            async move {
                crate::shared::spawn::desktop_exec(exec, Vec::new(), Some(id), terminal).await;
            },
            |()| cosmic::action::app(Message::Nothing),
        );
        Task::batch([self.hide(), launch])
    }

    /// Brings a window forward, the menu going first: it lets go of the keyboard before the window
    /// asks for it.
    pub(super) fn activate(&mut self, id: String) -> app::Task<Message> {
        let commands = crate::shell::state::get().win_cmds.clone();
        let activate = Task::future(async move {
            tokio::time::sleep(ACTIVATE_DELAY).await;
            shell_feed::send_to(&commands, crate::shell::windows::Cmd::Activate(id));
            cosmic::action::app(Message::Nothing)
        });
        Task::batch([self.hide(), activate])
    }
}
