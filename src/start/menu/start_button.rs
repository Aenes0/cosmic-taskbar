use super::*;
use crate::shell::{
    client::{self, ClientEvent, ClientHandle},
    proto::{AppletCmd, Client, Hello, PROTO_VERSION, StartAction},
};

/// The panel's button: four squares, as Windows has it. A click opens the
/// menu, or closes it; a right click, the tools' menu (Win+X), by it: commands to the shell, on
/// its socket.
pub struct StartButton {
    core: app::Core,
    popup: Option<window::Id>,
    power_open: bool,
    /// The taskbar's zoom under the pointer and hop on a click.
    zoom: crate::shared::button_zoom::ButtonZoom,
    /// Who this applet says it is to the shell: the connection's key.
    hello: Hello,
    /// Sends commands to the shell, once the connection's task is running.
    shell: Option<ClientHandle>,
}

#[derive(Clone, Debug)]
pub enum ButtonMessage {
    Click,
    RightClick,
    Tool(crate::start::tools::Tool),
    Closed(window::Id),
    /// The pointer entered or left one of its surfaces.
    Pointer(window::Id, bool),
    ZoomTick,
    /// What the shell connection says.
    Shell(ClientEvent),
}

impl cosmic::Application for StartButton {
    type Message = ButtonMessage;
    type Executor = cosmic::SingleThreadExecutor;
    type Flags = ();
    const APP_ID: &'static str = crate::start::APP_ID;

    fn init(mut core: app::Core, _flags: ()) -> (Self, app::Task<ButtonMessage>) {
        core.set_auto_blur(Default::default());
        let hello = Hello {
            version: PROTO_VERSION,
            client: Client::Start,
            output: core.applet.output_name.clone(),
            pid: std::process::id(),
            env: client::own_env(),
        };
        let button = Self { core, popup: None, power_open: false, zoom: Default::default(), hello, shell: None };
        (button, Task::none())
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

    fn update(&mut self, message: ButtonMessage) -> app::Task<ButtonMessage> {
        match message {
            ButtonMessage::Click => {
                self.zoom.press();
                self.tell(StartAction::Toggle);
                return self.close();
            }
            ButtonMessage::RightClick => {
                self.zoom.press();
                // The Win+X tools menu opens on the shell's layer surface, not in a popup of the panel.
                self.tell(StartAction::Tools);
                return self.close();
            }
            ButtonMessage::Tool(tool) => {
                if matches!(tool, crate::start::tools::Tool::PowerMenu) {
                    self.power_open = !self.power_open;
                    return Task::none();
                }
                // Search is the menu itself.
                if matches!(tool, crate::start::tools::Tool::Search) {
                    self.tell(StartAction::Toggle);
                } else {
                    tool.run();
                }
                return self.close();
            }
            ButtonMessage::Shell(ClientEvent::Ready(handle)) => self.shell = Some(handle),
            // The connection keeps itself up, and the commands wait in its outbox meanwhile.
            ButtonMessage::Shell(_) => {}
            ButtonMessage::Closed(id) => {
                if self.popup == Some(id) {
                    self.popup = None;
                }
            }
            ButtonMessage::Pointer(id, entering) => {
                // Only the button's own surface, not a popup of it.
                if self.core.main_window_id() == Some(id) {
                    self.zoom.hover(entering);
                }
            }
            ButtonMessage::ZoomTick => self.zoom.tick(),
        }
        Task::none()
    }

    fn subscription(&self) -> Subscription<ButtonMessage> {
        Subscription::batch([
            client::subscription(self.hello.clone()).map(ButtonMessage::Shell),
            self.zoom.frames().map(|_| ButtonMessage::ZoomTick),
            crate::shared::button_zoom::ButtonZoom::pointer().map(|(id, entered)| ButtonMessage::Pointer(id, entered)),
        ])
    }

    fn view(&self) -> Element<'_, ButtonMessage> {
        let applet = &self.core.applet;
        let (major, minor) = applet.suggested_padding(true);
        let size = applet.suggested_size(true).0 as f32;
        let square = (size - 2.0) / 2.0;
        let tile = || {
            widget::container(widget::space::horizontal())
                .width(Length::Fixed(square))
                .height(Length::Fixed(square))
                .class(theme::Container::custom(|theme| widget::container::Style {
                    background: Some(Background::Color(theme.cosmic().accent_color().into())),
                    border: iced::Border {
                        radius: crate::shared::design::tokens::RADIUS_INDICATOR.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                }))
        };
        let logo = widget::column::with_children(vec![
            widget::row::with_children(vec![tile().into(), tile().into()]).spacing(2).into(),
            widget::row::with_children(vec![tile().into(), tile().into()]).spacing(2).into(),
        ])
        .spacing(2);
        let horizontal = applet.is_horizontal();
        // The button's smaller side: the icon must fit it whichever way the panel runs.
        let cell = size + 2.0 * f32::from(minor.min(major));
        let logo = self.zoom.view(logo, size, cell);
        let button = button::custom(logo)
            .padding(if horizontal { [minor, major] } else { [major, minor] })
            .class(theme::Button::AppletIcon)
            .on_press_down(ButtonMessage::Click);
        applet
            .autosize_window(widget::mouse_area(button).on_right_press(ButtonMessage::RightClick))
            .into()
    }

    fn view_window(&self, id: window::Id) -> Element<'_, ButtonMessage> {
        if self.popup != Some(id) {
            return widget::text("").into();
        }
        let p = palette(&cosmic::theme::active());
        cosmic::widget::autosize::autosize(
            crate::start::tools::view(self.power_open, ButtonMessage::Tool, p),
            cosmic::widget::Id::new("start-tools-autosize"),
        )
        .into()
    }

    fn on_close_requested(&self, id: window::Id) -> Option<ButtonMessage> {
        Some(ButtonMessage::Closed(id))
    }
}

impl StartButton {
    /// A command for the menu, to the shell.
    fn tell(&self, action: StartAction) {
        match &self.shell {
            Some(shell) => shell.send(AppletCmd::Start(action)),
            None => tracing::warn!("the shell connection is not up yet: {action:?} dropped"),
        }
    }

    fn close(&mut self) -> app::Task<ButtonMessage> {
        match self.popup.take() {
            Some(id) => cosmic::iced::platform_specific::shell::commands::popup::destroy_popup(id),
            None => Task::none(),
        }
    }
}
