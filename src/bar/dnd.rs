// SPDX-License-Identifier: GPL-3.0-only

//! Dragging on the bar: what a drop turns into for the shell. The bar never writes the favorites
//! itself; it says which ids go in which order (`Pin`) and the shell saves them. The rules are
//! those of the applet's old `DndData` / `DndDropFinished`, fixed here by tests.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use cosmic::{
    Task,
    applet::cosmic_panel_config::PanelAnchor,
    iced::{
        clipboard::mime::{AllowedMimeTypes, AsMimeTypes},
        runtime::dnd::peek_dnd,
        window,
    },
};
use url::Url;

use super::app::{Message, Taskbar};
use crate::shell::feed::taskbar::BarItem;
use crate::shell::proto::{AppletCmd, PinAction};

const MIME_TYPE: &str = "text/uri-list";
/// The gap between two icons of the favorites row, for the drop position.
const DIVIDER_SIZE: f32 = 4.0;

/// What is being dragged over the favorites: the id the drop pins or moves, the item to draw as
/// the preview of the position (when the app is known to this bar), and where it would land.
#[derive(Debug, Clone, Default)]
pub(super) struct DndOffer {
    pub(super) app: Option<String>,
    pub(super) item: Option<BarItem>,
    pub(super) preview_index: usize,
}

/// The `.desktop` file an icon carries while it is dragged (the `text/uri-list` of its path).
#[derive(Debug, Default, Clone)]
pub struct DndPathBuf(pub(super) PathBuf);

impl AllowedMimeTypes for DndPathBuf {
    fn allowed() -> Cow<'static, [String]> {
        Cow::Owned(vec![MIME_TYPE.to_string()])
    }
}

impl TryFrom<(Vec<u8>, String)> for DndPathBuf {
    type Error = anyhow::Error;

    fn try_from((data, mime_type): (Vec<u8>, String)) -> Result<Self, Self::Error> {
        if mime_type == MIME_TYPE {
            if let Some(p) = String::from_utf8(data)
                .ok()
                .and_then(|s| Url::from_str(&s).ok())
                .and_then(|u| u.to_file_path().ok())
            {
                Ok(DndPathBuf(p))
            } else {
                anyhow::bail!("Failed to parse.")
            }
        } else {
            anyhow::bail!("Invalid mime type.")
        }
    }
}

impl AsMimeTypes for DndPathBuf {
    fn available(&self) -> Cow<'static, [String]> {
        Cow::Owned(vec![MIME_TYPE.to_string()])
    }

    fn as_bytes(&self, _mime_type: &str) -> Option<Cow<'static, [u8]>> {
        Some(Cow::Owned(self.0.to_str()?.as_bytes().to_vec()))
    }
}

/// Where in the favorites a pointer at `pos_in_list` would drop: the index among the items, each
/// `item_size` long with `divider_size` between them. `existing_preview` is the index the
/// preview already has (the list is one longer then, and the index shifts past it).
pub(super) fn index_in_list(
    mut list_len: usize,
    item_size: f32,
    divider_size: f32,
    existing_preview: Option<usize>,
    pos_in_list: f32,
) -> usize {
    if existing_preview.is_some() {
        list_len += 1;
    }

    let index = if (list_len == 0) || (pos_in_list < item_size / 2.0) {
        0
    } else {
        let mut i = 1;
        let mut pos = item_size / 2.0;
        while i < list_len {
            let next_pos = pos + item_size + divider_size;
            if pos < pos_in_list && pos_in_list < next_pos {
                break;
            }
            pos = next_pos;
            i += 1;
        }
        i
    };

    if let Some(existing_preview) = existing_preview {
        if index >= existing_preview {
            index.saturating_sub(1)
        } else {
            index
        }
    } else {
        index
    }
}

/// The id the shell knows `item` by in the favorites: the one the config has when it is pinned,
/// the desktop entry id otherwise.
fn pin_id_of(item: &BarItem) -> String {
    if item.pinned {
        item.original_app_id.clone()
    } else {
        item.app_id.clone()
    }
}

/// The desktop entry id a dragged `.desktop` file stands for, without reading it: the path
/// relative to the last `applications/` folder with the `.desktop` cut off and `/` turned into
/// `-` (`.../applications/kde/foo.desktop` is `kde-foo`), or the file's name without `.desktop`
/// when it is not under such a folder. The rule of `DesktopEntry::from_path`, which the applet
/// used to run on the UI thread. Not a `.desktop` file → `None`.
pub fn desktop_id_of(path: &Path) -> Option<String> {
    const SUFFIX: &str = ".desktop";
    const FOLDER: &str = "/applications/";
    let text = path.to_str()?;
    let stem = text.strip_suffix(SUFFIX)?;
    let id = match stem.rsplit_once(FOLDER) {
        Some((_, entry)) => entry.replace('/', "-"),
        None => path.file_stem()?.to_str()?.to_owned(),
    };
    (!id.is_empty()).then_some(id)
}

/// What dropping `id` at `index` among the favorites (`pinned`, in the bar's order, the
/// `original_app_id` of the pinned items) asks of the shell: the new order is `pinned` without
/// `id`, with `id` put at `index` (past the end counts as the end). An app that was not pinned is
/// pinned first, because the shell's `ReorderBar` keeps only ids already pinned.
pub fn drop_cmds(pinned: &[String], id: &str, index: usize) -> Vec<AppletCmd> {
    let mut order: Vec<String> = pinned.iter().filter(|p| *p != id).cloned().collect();
    order.insert(index.min(order.len()), id.to_owned());
    let mut cmds = Vec::with_capacity(2);
    if !pinned.iter().any(|p| p == id) {
        cmds.push(AppletCmd::Pin(PinAction::PinBar(id.to_owned())));
    }
    cmds.push(AppletCmd::Pin(PinAction::ReorderBar(order)));
    cmds
}

impl Taskbar {
    /// Where along the bar the pointer is, for the drop position.
    fn pointer_along_bar(&self, x: f64, y: f64) -> f32 {
        match self.core.applet.anchor {
            PanelAnchor::Top | PanelAnchor::Bottom => x as f32,
            PanelAnchor::Left | PanelAnchor::Right => y as f32,
        }
    }

    /// How long one icon's slot is along the bar.
    fn slot_len(&self) -> f32 {
        let applet = &self.core.applet;
        f32::from(applet.suggested_size(false).0 + 2 * applet.suggested_padding(false).0)
    }

    /// The item of this bar a dragged `.desktop` stands for, by its entry id.
    fn item_of_entry(&self, id: &str) -> Option<&BarItem> {
        self.state
            .items
            .iter()
            .find(|item| item.app_id == id || item.original_app_id == id)
    }

    pub(super) fn update_dnd(&mut self, message: Message) -> Task<cosmic::Action<Message>> {
        match message {
            Message::StartDrag(id) => {
                if let Some(item) = self.item(id).cloned() {
                    self.dnd_source = Some((window::Id::unique(), item));
                }
            }
            Message::DragFinished => {
                self.dnd_source = None;
                self.dnd_offer = None;
            }
            Message::DndEnter(x, y) => {
                let index = index_in_list(
                    self.pinned_count(),
                    self.slot_len(),
                    DIVIDER_SIZE,
                    None,
                    self.pointer_along_bar(x, y),
                );
                let mut offer = DndOffer {
                    preview_index: index,
                    ..DndOffer::default()
                };
                if let Some((_, item)) = self.dnd_source.as_ref() {
                    offer.app = Some(pin_id_of(item));
                    offer.item = Some(item.clone());
                    self.dnd_offer = Some(offer);
                } else {
                    self.dnd_offer = Some(offer);
                    return peek_dnd::<DndPathBuf>()
                        .map(Message::DndData)
                        .map(cosmic::Action::App);
                }
            }
            Message::DndMotion(x, y) => {
                let index = index_in_list(
                    self.pinned_count(),
                    self.slot_len(),
                    DIVIDER_SIZE,
                    self.dnd_offer.as_ref().map(|o| o.preview_index),
                    self.pointer_along_bar(x, y),
                );
                if let Some(offer) = self.dnd_offer.as_mut() {
                    offer.preview_index = index;
                }
            }
            Message::DndLeave => {
                self.dnd_offer = None;
            }
            Message::DndData(path) => {
                let Some(path) = path else {
                    tracing::error!("Couldn't peek at hovered path.");
                    return Task::none();
                };
                if self.dnd_offer.is_none() {
                    return Task::none();
                }
                let Some(id) = desktop_id_of(&path.0) else {
                    tracing::warn!(path = %path.0.display(), "a dragged file is not a desktop entry");
                    return Task::none();
                };
                let known = self.item_of_entry(&id).cloned();
                if let Some(offer) = self.dnd_offer.as_mut() {
                    offer.app = Some(known.as_ref().map_or(id, pin_id_of));
                    offer.item = known;
                }
            }
            Message::DndDropFinished => {
                // The data came with the enter; without it there is nothing to do.
                let Some(offer) = self.dnd_offer.take() else {
                    return Task::none();
                };
                let Some(id) = offer.app else {
                    return Task::none();
                };
                // An icon of this bar that cannot be started was never pinnable by dragging.
                if self
                    .dnd_source
                    .as_ref()
                    .is_some_and(|(_, item)| item.exec.is_none())
                {
                    return Task::none();
                }
                let pinned = self.pinned_ids();
                for cmd in drop_cmds(&pinned, &id, offer.preview_index) {
                    self.shell.send(cmd);
                }
            }
            _ => {}
        }
        Task::none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn a_desktop_file_names_its_entry_id() {
        let id = |p: &str| desktop_id_of(Path::new(p));
        assert_eq!(id("/usr/share/applications/firefox.desktop").as_deref(), Some("firefox"));
        assert_eq!(
            id("/home/u/.local/share/applications/org.gnome.Nautilus.desktop").as_deref(),
            Some("org.gnome.Nautilus")
        );
        assert_eq!(
            id("/var/lib/flatpak/exports/share/applications/com.valve.Steam.desktop").as_deref(),
            Some("com.valve.Steam")
        );
        assert_eq!(
            id("/usr/share/applications/kde/foo.desktop").as_deref(),
            Some("kde-foo"),
            "a subfolder of applications/ joins the id with a dash"
        );
        assert_eq!(id("/tmp/dropped.desktop").as_deref(), Some("dropped"));
        assert_eq!(id("/tmp/notes.txt"), None);
        assert_eq!(id("/usr/share/applications/firefox"), None);
        assert_eq!(id("/usr/share/applications/.desktop"), None);
    }

    #[test]
    fn dropping_an_app_that_is_not_pinned_pins_it_and_then_puts_it_in_place() {
        let cmds = drop_cmds(&ids(&["a", "b", "c"]), "d", 1);
        assert_eq!(
            cmds,
            vec![
                AppletCmd::Pin(PinAction::PinBar("d".into())),
                AppletCmd::Pin(PinAction::ReorderBar(ids(&["a", "d", "b", "c"]))),
            ]
        );
        // Past the end: at the end.
        let cmds = drop_cmds(&ids(&["a"]), "d", 9);
        assert_eq!(
            cmds,
            vec![
                AppletCmd::Pin(PinAction::PinBar("d".into())),
                AppletCmd::Pin(PinAction::ReorderBar(ids(&["a", "d"]))),
            ]
        );
        // No favorites at all.
        let cmds = drop_cmds(&[], "d", 0);
        assert_eq!(
            cmds,
            vec![
                AppletCmd::Pin(PinAction::PinBar("d".into())),
                AppletCmd::Pin(PinAction::ReorderBar(ids(&["d"]))),
            ]
        );
    }

    #[test]
    fn dropping_a_pinned_app_only_reorders_counting_from_the_list_without_it() {
        let pinned = ids(&["a", "b", "c"]);
        assert_eq!(
            drop_cmds(&pinned, "c", 0),
            vec![AppletCmd::Pin(PinAction::ReorderBar(ids(&["c", "a", "b"])))]
        );
        assert_eq!(
            drop_cmds(&pinned, "a", 1),
            vec![AppletCmd::Pin(PinAction::ReorderBar(ids(&["b", "a", "c"])))]
        );
        assert_eq!(
            drop_cmds(&pinned, "a", 9),
            vec![AppletCmd::Pin(PinAction::ReorderBar(ids(&["b", "c", "a"])))]
        );
        assert_eq!(
            drop_cmds(&pinned, "b", 1),
            vec![AppletCmd::Pin(PinAction::ReorderBar(ids(&["a", "b", "c"])))],
            "dropped where it was: the same order"
        );
    }

    #[test]
    fn the_drop_position_follows_the_pointer_along_the_icons() {
        // Three icons of 40 px with 4 px between them.
        assert_eq!(index_in_list(3, 40.0, 4.0, None, 5.0), 0, "before the first icon's middle");
        assert_eq!(index_in_list(3, 40.0, 4.0, None, 30.0), 1);
        assert_eq!(index_in_list(3, 40.0, 4.0, None, 70.0), 2);
        assert_eq!(index_in_list(3, 40.0, 4.0, None, 400.0), 3, "past the end");
        assert_eq!(index_in_list(0, 40.0, 4.0, None, 400.0), 0, "no icons at all");
        // With a preview already at 1 the list is one longer, and past it the index drops by one.
        assert_eq!(index_in_list(3, 40.0, 4.0, Some(1), 400.0), 3);
        assert_eq!(index_in_list(3, 40.0, 4.0, Some(1), 5.0), 0);
    }

    #[test]
    fn a_dragged_item_is_pinned_by_the_id_the_config_has() {
        let item = |pinned: bool| BarItem {
            id: 1,
            app_id: "org.mozilla.firefox".into(),
            original_app_id: "firefox".into(),
            name: "Firefox".into(),
            icon_name: "firefox".into(),
            icon: None,
            pinned,
            windows: vec![],
            count: None,
            progress: None,
            urgent: false,
            exec: Some("firefox".into()),
            terminal: false,
            actions: vec![],
            path: None,
        };
        assert_eq!(pin_id_of(&item(true)), "firefox", "pinned: the config's own spelling");
        assert_eq!(pin_id_of(&item(false)), "org.mozilla.firefox", "running only: the entry id");
    }
}
