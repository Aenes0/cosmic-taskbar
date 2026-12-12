use super::events::accepts_size;
use crate::shell::surfaces::Input;
use super::preview::Event;
use super::*;
use crate::shell::part::Timer;

impl cosmic::Application for StartMenu {
    type Message = Message;
    // One worker thread, not one per core: there is little to do.
    type Executor = cosmic::SingleThreadExecutor;
    /// Whether to open on the tools.
    type Flags = bool;
    const APP_ID: &'static str = APP_ID;

    fn init(mut core: app::Core, tools: bool) -> (Self, app::Task<Message>) {
        // No frosted glass: libcosmic would blur what is behind the whole
        // surface, the screen all over, not just the menu.
        core.set_auto_blur(Default::default());
        let mut menu = Self::build(core, false);
        let show = if tools { menu.show_tools() } else { menu.show() };
        // COSMIC_START_PREVIEW=recommended, power, user, tools-power or a category's
        // number opens there; any other text searches it: to see them
        // without clicking.
        match std::env::var("COSMIC_START_PREVIEW").as_deref() {
            Ok("recommended") => menu.page = Page::Recommended,
            Ok("tools-power") => {
                menu.tools = true;
                menu.power_open = true;
            }
            Ok("power") => menu.menu = Some(Target::Power),
            Ok("user") => menu.menu = Some(Target::User),
            Ok("grid") => menu.all_view = AllView::Grid,
            Ok("list") => menu.all_view = AllView::List,
            Ok(windows) if windows.starts_with("windows:") => {}
            Ok("end") => {
                let end = Task::perform(tokio::time::sleep(Duration::from_millis(400)), |()| {
                    cosmic::action::app(Message::Nothing)
                })
                .chain(cosmic::iced::runtime::widget::operation::snap_to_end(HOME.clone()));
                return (menu, Task::batch([show, end]));
            }
            Ok(query) if query.starts_with("uninstall:") => {
                menu.preview_uninstall = query.strip_prefix("uninstall:").map(str::to_owned);
            }
            Ok(query) if query.starts_with("group:") => {
                menu.menu = query.strip_prefix("group:").and_then(groups::GroupRef::parse).map(Target::Group);
            }
            Ok(query) => match query.parse::<usize>() {
                Ok(category) if category < groups::CATEGORIES => {
                    menu.menu = Some(Target::Group(groups::GroupRef::Category(category)));
                }
                Ok(_) => {}
                Err(_) => menu.query = query.to_owned(),
            },
            Err(_) => {}
        }
        (menu, show)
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
            Message::Toggle => {
                // If the Win+X tools menu is open (or just closed on focus loss),
                // switch directly into the main Start menu instead of dropping the click.
                if self.surface.is_some() && self.tools {
                    self.tools = false;
                    self.power_open = false;
                    self.ready = !self.apps.is_empty();
                    let apps = reload_apps(self.apps_rev);
                    let recents = Task::perform(
                        async { tokio::task::spawn_blocking(load_recents).await.unwrap_or_default() },
                        |recents| cosmic::action::app(Message::Recents(recents)),
                    );
                    WINDOWS_SHOWN.store(true, Ordering::Relaxed);
                    self.sync_pinned();
                    let windows = self.refresh_windows();
                    return Task::batch([apps, windows, recents, text_input::focus(SEARCH.clone())]);
                }
                match self.toggle_decision() {
                    ToggleAction::Hide => return self.hide(),
                    ToggleAction::Show => return self.show(),
                    ToggleAction::Reopen => {
                        self.closing = false;
                        self.anim_last = None;
                    }
                    // The click on the Start button that took the keyboard from
                    // the menu, and closed it, meant to close it.
                    ToggleAction::Ignore => {}
                }
                return Task::none();
            }
            Message::Hide => return self.hide(),
            Message::Tools => {
                if self.surface.is_some() && self.tools {
                    return self.hide();
                }
                // Right-clicking the Start button while Tools was open closed it via
                // focus loss right before the D-Bus call arrived: treat as toggle-close.
                if self.surface.is_none()
                    && self.last_was_tools
                    && self.hidden_at.elapsed() < CLICK_THAT_CLOSED
                {
                    return Task::none();
                }
                return self.show_tools();
            }
            Message::Tool(tool) => {
                if matches!(tool, crate::start::tools::Tool::PowerMenu) {
                    self.power_open = !self.power_open;
                    return Task::none();
                }
                // Search is this menu itself.
                if matches!(tool, crate::start::tools::Tool::Search) {
                    self.tools = false;
                    return text_input::focus(SEARCH.clone());
                }
                // The desktop is shown by the shell's window service, not by a program of its own.
                if matches!(tool, crate::start::tools::Tool::ShowDesktop) {
                    shell_feed::window_command(crate::shell::windows::Cmd::MinimizeAll);
                    return self.hide();
                }
                tool.run();
                return self.hide();
            }
            // Losing the keyboard as it opens is not someone leaving it.
            Message::Unfocused(id) => {
                if !accepts_size(self.surface, id) {
                    return Task::none();
                }
                // The polkit dialog takes the keyboard: it is not leaving.
                if self.uninstall_running() {
                    return Task::none();
                }
                // In the shell the machine decides: at once once settled, at the end of the
                // settling if no `Focused` came by then.
                if self.in_shell {
                    return self.drive(Input::Unfocused(Instant::now()));
                }
                if self.shown_at.elapsed() > crate::shared::tokens::FOCUS_SETTLING {
                    return self.hide();
                }
            }
            Message::Escape => {
                if self.uninstall_running() {
                    return Task::none();
                }
                if !self.resize.is_idle() {
                    self.resize_cancel();
                    return Task::none();
                }
                if !self.drag.is_idle() {
                    self.cancel_drag();
                    return Task::none();
                }
                if self.preview_active() {
                    self.preview_close();
                    return Task::none();
                }
                // As on Windows: a menu open closes first, then the search
                // empties, then the page goes back, then it all goes.
                if self.tools {
                    return self.hide();
                } else if self.menu.is_some() {
                    self.close_menu();
                } else if !self.query.is_empty() {
                    self.query.clear();
                    self.selected = 0;
                } else if self.page != Page::Home {
                    self.page = Page::Home;
                } else {
                    return self.hide();
                }
            }
            Message::Focus => return text_input::focus(SEARCH.clone()),
            Message::Focused(id) => {
                if accepts_size(self.surface, id) {
                    let focused = self.drive(Input::Focused(Instant::now()));
                    if !self.tools {
                        return Task::batch([focused, text_input::focus(focus_id(self.group_edit.is_some()))]);
                    }
                    return focused;
                }
            }
            // The compositor has the surface: only now does it count as open.
            Message::Opened(id) => {
                if accepts_size(self.surface, id) {
                    return self.drive(Input::Mapped(Instant::now()));
                }
            }
            Message::SurfaceTick => return self.drive(Input::Tick(Instant::now())),
            // Keys of every window reach every part: only this menu's own surface counts.
            Message::On(id, message) => {
                if accepts_size(self.surface, id) {
                    return cosmic::Application::update(self, *message);
                }
            }
            Message::GroupName(id, text) => self.group_edit = Some((id, text)),
            Message::GroupNameDone => self.commit_name(),
            Message::RenameGroup(id) => return self.edit_name(id),
            Message::DeleteGroup(id) => self.delete_group(id),
            Message::Resized(id, size) => {
                if accepts_size(self.surface, id) {
                    tracing::debug!(?size, "surface size");
                    self.room = size.height;
                    self.room_width = size.width;
                    self.refresh_metrics();
                    return self.preview(Event::Relayout);
                }
            }
            Message::AnimTick => {
                let now = Instant::now();
                let dt = self.anim_last.map_or(0.0, |t| (now - t).as_secs_f32());
                self.anim_last = Some(now);
                if self.closing {
                    self.anim.step(0.0, dt, crate::start::anim::CLOSE.0, crate::start::anim::CLOSE.1);
                    // Out of the screen but for a sliver of a few pixels.
                    if self.anim.pos < 0.01 {
                        return self.finish_hide();
                    }
                } else {
                    self.anim.step(1.0, dt, crate::start::anim::OPEN.0, crate::start::anim::OPEN.1);
                    if self.anim.settled(1.0) {
                        self.anim = crate::start::anim::Spring::new(1.0);
                    }
                }
            }
            Message::Ready => {
                self.try_ready();
            }
            Message::HideNow => {
                if self.closing {
                    return self.finish_hide();
                }
            }
            Message::Trim => {
                if self.surface.is_none() {
                    // SAFETY: only hands freed memory back to the system.
                    unsafe { libc::malloc_trim(0) };
                    super::trim::schedule();
                }
            }
            Message::Apps(rev, apps) => {
                self.apps_rev = Some(rev);
                if !self.drag.is_idle() {
                    // The targets point at the old list.
                    self.cancel_drag();
                }
                self.apps = apps;
                self.try_ready();
                // The theme or the apps changed: resolve anew.
                self.window_icons.clear();
                self.file_icons.clear();
                self.refill_window_icons();
                self.refill_file_icons();
                self.regroup_same_windows();
                self.selected = 0;
                self.forget_uninstalled();
                // The icons may have moved, or the key of a group changed.
                let relayout = self.preview(Event::Relayout);
                if let Some(id) = self.preview_uninstall.take() {
                    return Task::batch([self.ask_uninstall(id), relayout]);
                }
                return relayout;
            }
            Message::Recents(recents) => {
                self.recents = recents;
                self.recents_seen = true;
                self.refill_file_icons();
                self.try_ready();
                return self.remeasure();
            }
            Message::PinnedChanged(list) => self.pinned_from_shell(list),
            Message::AppsChanged => return reload_apps(self.apps_rev),
            Message::OpenPage(forward) => {
                self.preview_close();
                self.open_page(forward);
            }
            Message::Preview(ev) => return self.preview(ev),
            Message::PreviewMouse(id, ev) if accepts_size(self.surface, id) => return self.preview(ev),
            Message::PreviewMouse(..) => {}
            Message::PreviewRefresh => self.request_thumbs(),
            Message::Query(query) => {
                self.preview_close();
                self.cancel_drag();
                self.query = query;
                self.selected = 0;
                if !self.uninstall_running() {
                    self.close_menu();
                }
            }
            Message::TypeAhead(text) => {
                if self.tools {
                    return Task::none();
                }
                self.preview_close();
                self.cancel_drag();
                self.query.push_str(&text);
                self.selected = 0;
                return text_input::focus(SEARCH.clone());
            }
            Message::Move(step) => {
                let count = self.hits().len();
                if count > 0 {
                    self.selected =
                        (self.selected as i32 + step).rem_euclid(count as i32) as usize;
                }
            }
            Message::Submit => {
                if let Some(hit) = self.hits().get(self.selected).cloned() {
                    return self.open_hit(hit);
                }
            }
            Message::Page(page) => {
                self.preview_close();
                self.page = page;
                self.close_menu();
            }
            Message::ExpandPinned(expanded) => self.pinned_expanded = expanded,
            Message::NextView => {
                self.all_view = match self.all_view {
                    AllView::Category => AllView::Grid,
                    AllView::Grid => AllView::List,
                    AllView::List => AllView::Category,
                };
                self.prefs.all_view(self.all_view as u8);
            }
            Message::Launch(id) => {
                if let Some(i) = self.apps.iter().position(|a| a.id == id) {
                    return self.launch(i, None);
                }
            }
            Message::LaunchAction(id, exec) => {
                if let Some(i) = self.apps.iter().position(|a| a.id == id) {
                    return self.launch(i, Some(exec));
                }
            }
            Message::Activate(id) => return self.activate(id),
            Message::OpenGroupClick(key) => return self.group_click(&key),
            Message::CloseWindows(ids) => self.close_windows(ids),
            Message::CloseWindow(id) => {
                self.close_menu();
                shell_feed::window_command(crate::shell::windows::Cmd::Close(id));
            }
            Message::OpenFile(path) => {
                spawn("xdg-open", &[&path]);
                return self.hide();
            }
            Message::OpenLocation(path) => {
                let folder = Path::new(&path).parent().map(|p| p.to_string_lossy().into_owned());
                spawn("xdg-open", &[&folder.unwrap_or(path)]);
                return self.hide();
            }
            Message::Menu(target) => {
                self.preview_close();
                if self.uninstall_running() {
                    return Task::none();
                }
                self.commit_name();
                if !matches!(target, Some(Target::Uninstall(_))) {
                    self.uninstall = None;
                }
                self.menu = target;
                self.menu_anchor = None;
            }
            Message::DragArm(..) if !self.resize.is_idle() => {}
            Message::DragArm(source, point) => return self.arm_drag(source, point),
            Message::ResizeStart(edge) => {
                self.preview_close();
                self.resize_start(edge);
            }
            Message::ResizeMove(id, point) if accepts_size(self.surface, id) => {
                self.resize_moved(point);
                return self.preview(Event::Relayout);
            }
            Message::ResizeEnd(id) if accepts_size(self.surface, id) => self.resize_end(),
            Message::ResizeMove(..) | Message::ResizeEnd(_) => {}
            Message::ResizeReset => self.resize_reset(),
            Message::DragMove(id, point) if accepts_size(self.surface, id) => self.drag_moved(point),
            Message::DragRelease(id) if accepts_size(self.surface, id) => return self.drag_released(),
            Message::DragMove(..) | Message::DragRelease(_) => {}
            Message::DragTargets(generation, targets) => {
                if fresh(generation, self.drag_gen) && !self.drag.is_idle() {
                    self.drag_targets = targets;
                }
            }
            Message::DragTick => self.drag_tick(),
            Message::MenuFor(target, id) => {
                self.preview_close();
                if self.uninstall_running() {
                    return Task::none();
                }
                return anchor::find(id).map(move |r| cosmic::Action::App(Message::MenuAt(target.clone(), r)));
            }
            Message::MenuAt(target, anchor) => {
                self.preview_close();
                if self.uninstall_running() {
                    return Task::none();
                }
                self.commit_name();
                self.uninstall = None;
                self.menu = Some(target);
                tracing::debug!(?anchor, room_width = self.room_width, room = self.room, "menu anchor");
                self.menu_anchor = anchor;
            }
            Message::AskUninstall(id) => {
                self.preview_close();
                return self.ask_uninstall(id);
            }
            Message::UninstallPlan(id, result) => self.planned(&id, result),
            Message::ToggleDeleteData(on) => {
                if let Some(dialog) = &mut self.uninstall {
                    dialog.delete_data = on;
                }
            }
            Message::ConfirmUninstall => return self.confirm_uninstall(),
            Message::UninstallDone(result) => return self.uninstalled(result),
            Message::TogglePin(id) => {
                if let Some(i) = self.pinned.iter().position(|p| *p == id) {
                    self.pinned.remove(i);
                } else {
                    self.pinned.push(id);
                }
                self.save_pinned();
                self.close_menu();
            }
            Message::Spawn(program, args) => {
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                spawn(program, &args);
                // Settings runs once: a second run only tells the first,
                // which the compositor doesn't bring forward. So we do.
                if program == "cosmic-settings"
                    && let Some(window) = self
                        .windows
                        .iter()
                        .find(|w| w.app_id.eq_ignore_ascii_case("com.system76.CosmicSettings"))
                {
                    return self.activate(window.id.clone());
                }
                return self.hide();
            }
            Message::CopyText(value) => {
                // The text is an argument (after `--`, so that none is read as an option): the
                // launcher has no stdin to give. Off the UI thread, as it was.
                let copy = Task::future(async move {
                    crate::shared::spawn::command("wl-copy", &["--".to_owned(), value]);
                    cosmic::action::app(Message::Nothing)
                });
                return Task::batch([self.hide(), copy]);
            }
            Message::Nothing => {}
            Message::PreviewHot(id) => self.preview_hot = id,
        }
        Task::none()
    }

    fn subscription(&self) -> Subscription<Message> {
        let timers = self.timers();
        Subscription::batch([
            dbus_service(),
            // The shell's pins and apps while the menu shows; the windows are pushed by the shell.
            if self.surface.is_some() { shell_feed::feed_subscription() } else { Subscription::none() },
            self.resize_subscription(),
            if self.drag.is_idle() {
                Subscription::none()
            } else {
                // Sees the events the buttons took too, in window coordinates.
                event::listen_with(|event, _, window| match event {
                    iced::Event::Mouse(iced::mouse::Event::CursorMoved { position }) => {
                        pointer_stats::note(pointer_stats::Gesture::Drag, position);
                        Some(Message::DragMove(window, position))
                    }
                    iced::Event::Mouse(iced::mouse::Event::ButtonReleased(iced::mouse::Button::Left)) => {
                        Some(Message::DragRelease(window))
                    }
                    _ => None,
                })
            },
            if timers.contains(&Timer::Animation) {
                // The period follows the state: a frame of the slide, or the drag's dwell check.
                Subscription::batch([
                    if self.animating() {
                        cosmic::iced::time::every(Duration::from_millis(8)).map(|_| Message::AnimTick)
                    } else {
                        Subscription::none()
                    },
                    if self.drag.dwelling() {
                        cosmic::iced::time::every(Duration::from_millis(100)).map(|_| Message::DragTick)
                    } else {
                        Subscription::none()
                    },
                ])
            } else {
                Subscription::none()
            },
            event::listen_with(super::hosted::keys_with_their_window),
            event::listen_with(super::hosted::opened),
            self.preview_subscription(&timers),
        ])
    }

    fn view(&self) -> Element<'_, Message> {
        widget::text("").into()
    }

    fn view_window(&self, id: window::Id) -> Element<'_, Message> {
        if self.surface != Some(id) {
            return widget::text("").into();
        }
        let p = palette(&cosmic::theme::active());
        if self.tools {
            // Where the menu's left edge would be: by the Start button,
            // as near as the menu knows.
            let tools = widget::mouse_area(crate::start::tools::view(self.power_open, Message::Tool, p))
                .on_press(Message::Nothing);
            let column = widget::container(tools)
                .width(Length::Fixed(self.metrics.tools_width))
                .align_x(Alignment::Start);
            let placed = widget::container(column)
                .padding(MARGIN)
                .width(Length::Fill)
                .height(Length::Fill)
                .align_x(Alignment::Center)
                .align_y(if self.on_top { Alignment::Start } else { Alignment::End });
            let backdrop = widget::mouse_area(
                widget::container(widget::space::horizontal())
                    .width(Length::Fill)
                    .height(Length::Fill),
            )
            .on_press(Message::Hide)
            .on_right_press(Message::Hide);
            return iced::widget::stack(vec![backdrop.into(), placed.into()]).into();
        }
        // Not before its content is here: a menu that fills in as it slides
        // looks built in front of you. Until then, only what closes it.
        if !self.ready {
            return widget::mouse_area(
                widget::container(widget::space::horizontal())
                    .width(Length::Fill)
                    .height(Length::Fill),
            )
            .on_press(Message::Hide)
            .on_right_press(Message::Hide)
            .into();
        }
        let m = &self.metrics;
        let height = m.height;

        let body: Element<'_, Message> = if !self.query.trim().is_empty() {
            self.results(p)
        } else if self.page == Page::Recommended {
            self.recommended_page(p)
        } else {
            self.home(p)
        };
        let content = widget::column::with_children(vec![
            widget::container(self.search_bar(p))
                .padding([28.0, m.side, 16.0, m.side])
                .into(),
            widget::container(body).height(Length::Fill).into(),
            self.footer(p),
        ])
        .width(Length::Fixed(m.width))
        .height(Length::Fill);
        let mut layers: Vec<Element<'_, Message>> = vec![content.into()];
        if let Some(target) = &self.menu {
            layers.push(self.popup_menu(target, p, self.anchored().is_some()));
        }
        let menu = widget::container(iced::widget::stack(layers))
            .id(widget::Id::new(MENU_BODY))
            .width(Length::Fixed(m.width))
            .height(Length::Fixed(height))
            .class(theme::Container::custom(move |_| widget::container::Style {
                background: Some(Background::Color(p.bg)),
                text_color: Some(p.text),
                icon_color: Some(p.text),
                border: iced::Border {
                    radius: crate::shared::tokens::POPUP_RADIUS.into(),
                    width: crate::shared::tokens::HAIRLINE_WIDTH,
                    color: p.border,
                },
                shadow: crate::shared::tokens::popup_shadow(),
                ..Default::default()
            }));
        // Clicks on the menu stay there; anywhere else, they close it.
        let menu = widget::mouse_area(menu).on_press(Message::Nothing);

        let backdrop = widget::mouse_area(
            widget::container(widget::space::horizontal())
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .on_press(Message::Hide)
        .on_right_press(Message::Hide);
        // Once the surface's size is known the menu is set at its place plus
        // the slide; until then, where the layout puts it.
        let placed: Element<'_, Message> = if self.room_width > 0.0 && self.room > 0.0 {
            let at = self.menu_rect();
            // Short crisp glide (48 px) so the menu is visible on the very first frame.
            let travel = 48.0;
            let slide = crate::start::anim::slide_offset(self.anim.pos, travel) * if self.on_top { -1.0 } else { 1.0 };
            iced::widget::pin(menu).x(at.x).y(at.y + slide).into()
        } else {
            widget::container(menu)
                .padding(MARGIN)
                .width(Length::Fill)
                .height(Length::Fill)
                .align_x(Alignment::Center)
                .align_y(if self.on_top { Alignment::Start } else { Alignment::End })
                .into()
        };
        let backdrop = if self.drag.is_active() {
            backdrop.interaction(iced::mouse::Interaction::Grabbing)
        } else {
            backdrop
        };
        let mut root: Vec<Element<'_, Message>> = vec![backdrop.into(), placed.into(), self.resize_handles(id)];
        root.extend(self.preview_layer());
        if let Some((target, anchor)) = self.anchored() {
            root.push(self.anchored_popup(target, anchor, p));
        }
        if let Some((rect, hot)) = unpin_bar_at(&self.drag, &self.drag_targets) {
            root.push(
                iced::widget::pin(group_ui::unpin_bar(texts().unpin_bar, rect.width, hot, p))
                    .x(rect.x)
                    .y(rect.y)
                    .into(),
            );
        }
        root.extend(self.ghost());
        root.extend(self.resize_cover(id));
        iced::widget::stack(root).into()
    }
}

impl StartMenu {
    /// The periodic wake-ups the menu needs right now; `subscription()` builds its time
    /// subscriptions from this list and from nothing else. None without a surface.
    pub fn timers(&self) -> Vec<Timer> {
        if self.surface.is_none() {
            return Vec::new();
        }
        let mut timers = Vec::with_capacity(2);
        // The slide in or out, or a drag pausing over a target: both are frames of the surface.
        if self.animating() || self.drag.dwelling() {
            timers.push(Timer::Animation);
        }
        if self.hover.is_shown() {
            timers.push(Timer::PreviewRefresh);
        }
        timers
    }

    /// Whether the surface is sliding in or out.
    fn animating(&self) -> bool {
        self.closing || (self.ready && !self.anim.settled(1.0))
    }
}

/// How long after a close started a Toggle still counts as the click that
/// closed it: pressing the Start button takes the keyboard from the open menu
/// (which closes it) and then, by D-Bus, asks to toggle.
const CLICK_THAT_CLOSED: Duration = Duration::from_millis(200);

#[derive(Debug, PartialEq, Eq)]
enum ToggleAction {
    Show,
    Hide,
    /// Pressed again while sliding out, a while after it started: it comes back.
    Reopen,
    /// The click that closed it, arriving after the fact.
    Ignore,
}

impl StartMenu {
    /// What a Toggle does to the menu as it is now.
    fn toggle_decision(&self) -> ToggleAction {
        let since_close = if self.last_was_tools {
            CLICK_THAT_CLOSED
        } else {
            self.hidden_at.elapsed()
        };
        toggle_action(self.surface.is_some(), self.closing, since_close)
    }
}

/// What a Toggle does, given whether the menu is open, whether it is sliding
/// out, and how long ago it started to close.
fn toggle_action(open: bool, closing: bool, since_close: Duration) -> ToggleAction {
    match (open, closing) {
        (true, false) => ToggleAction::Hide,
        (true, true) if since_close < CLICK_THAT_CLOSED => ToggleAction::Ignore,
        (true, true) => ToggleAction::Reopen,
        (false, _) if since_close < CLICK_THAT_CLOSED => ToggleAction::Ignore,
        (false, _) => ToggleAction::Show,
    }
}

#[cfg(test)]
mod toggle_tests {
    use super::*;

    const SOON: Duration = Duration::from_millis(50);
    const LATER: Duration = Duration::from_millis(900);

    #[test]
    fn an_open_menu_is_hidden_by_a_toggle() {
        assert_eq!(toggle_action(true, false, LATER), ToggleAction::Hide);
    }

    #[test]
    fn the_start_button_click_that_closed_the_menu_does_not_reopen_it() {
        // Unfocused started the close; the button's Toggle arrives while it slides out.
        assert_eq!(toggle_action(true, true, SOON), ToggleAction::Ignore);
    }

    #[test]
    fn pressing_again_a_while_into_the_slide_out_brings_it_back() {
        assert_eq!(toggle_action(true, true, LATER), ToggleAction::Reopen);
    }

    #[test]
    fn a_closed_menu_shows_unless_the_click_just_closed_it() {
        assert_eq!(toggle_action(false, false, LATER), ToggleAction::Show);
        assert_eq!(toggle_action(false, false, SOON), ToggleAction::Ignore);
    }
}

/// How long the menu waits for its content before it shows anyway.
pub(super) const CONTENT_WAIT: Duration = Duration::from_millis(300);

/// Whether the menu may start to show: the recent files have come and the
/// apps are there (their icons come with them), or it has waited long enough.
pub(super) fn content_ready(recents_seen: bool, apps_loaded: bool, waited: Duration) -> bool {
    (recents_seen && apps_loaded) || waited >= CONTENT_WAIT
}

#[cfg(test)]
mod ready_tests {
    use super::*;

    #[test]
    fn it_waits_for_both_the_recents_and_the_apps() {
        assert!(!content_ready(false, false, Duration::ZERO));
        assert!(!content_ready(true, false, Duration::from_millis(50)));
        assert!(!content_ready(false, true, Duration::from_millis(50)));
        assert!(content_ready(true, true, Duration::from_millis(5)));
    }

    #[test]
    fn it_does_not_wait_for_ever() {
        assert!(content_ready(false, false, CONTENT_WAIT));
        assert!(content_ready(false, true, Duration::from_secs(2)));
    }
}

/// What the shell's machine closing the menu's surface leaves behind: the next Super must open.
#[cfg(test)]
mod after_a_machine_close_tests {
    use super::*;
    use crate::shell::surfaces::{Kind, START_CONFIRM};

    /// A hosted menu with a surface it has just asked for (as `show` does), and a runtime for the
    /// machine's timers.
    fn asked(kind: Kind) -> (StartMenu, window::Id) {
        let mut menu = StartMenu::hosted(app::Core::default());
        let id = window::Id::unique();
        menu.surface = Some(id);
        menu.tools = kind == Kind::Tools;
        let _ = menu.opened(kind);
        (menu, id)
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
    }

    // The compositor never mapped it: the machine drops it after the confirmation wait, which is
    // the menu closing itself, not a click that closed it. Whoever presses Super again right after
    // (nothing showed) must get the menu, not the "click that closed it" guard.
    #[test]
    fn the_next_toggle_opens_after_the_machine_dropped_an_unmapped_surface() {
        let runtime = runtime();
        let _in_runtime = runtime.enter();
        for kind in [Kind::Start, Kind::Tools] {
            let (mut menu, _) = asked(kind);
            let _ = menu.drive(Input::Tick(
                Instant::now() + START_CONFIRM + Duration::from_millis(1),
            ));
            assert!(
                menu.surface.is_none(),
                "{kind:?}: the machine's Close hides the menu"
            );
            assert!(menu.surfaces.shown().is_none(), "{kind:?}");
            assert_eq!(menu.toggle_decision(), ToggleAction::Show, "{kind:?}");
        }
    }

    // The guard is for the click on the Start button that took the keyboard (a real close).
    #[test]
    fn a_focus_loss_close_still_swallows_the_click_that_caused_it() {
        let runtime = runtime();
        let _in_runtime = runtime.enter();
        let (mut menu, _) = asked(Kind::Start);
        let now = Instant::now();
        let _ = menu.drive(Input::Mapped(now));
        let _ = menu.drive(Input::Unfocused(now + Duration::from_millis(300)));
        assert!(menu.surface.is_none(), "the focus loss closes the menu");
        assert_eq!(menu.toggle_decision(), ToggleAction::Ignore);
    }

    // The `Opened` of a surface already dropped finds no surface of that id: it must neither map
    // the next surface (which would never be dropped if it fails to map) nor do anything at all.
    #[test]
    fn a_late_opened_of_a_dropped_surface_is_ignored() {
        let runtime = runtime();
        let _in_runtime = runtime.enter();
        let (mut menu, old) = asked(Kind::Start);
        let _ = menu.drive(Input::Tick(
            Instant::now() + START_CONFIRM + Duration::from_millis(1),
        ));
        assert!(menu.surface.is_none());
        let _ = cosmic::Application::update(&mut menu, Message::Opened(old));
        assert!(!menu.surfaces.mapped(), "nothing to map");

        // The next Super: a new surface, another id. The old one's late `Opened` is not its own.
        let new = window::Id::unique();
        menu.surface = Some(new);
        let _ = menu.opened(Kind::Start);
        let _ = cosmic::Application::update(&mut menu, Message::Opened(old));
        assert!(
            !menu.surfaces.mapped(),
            "an old surface's Opened must not map the new one"
        );
        let _ = cosmic::Application::update(&mut menu, Message::Opened(new));
        assert!(menu.surfaces.mapped());
    }
}
