//! The view/plugin API.
//!
//! Every pane in FileForge (file list, preview, terminal, search, ...) is a
//! [`View`] created by a [`ViewFactory`]. Built-in views use exactly the same
//! API a third-party plugin would: implement the two traits and call
//! [`Registry::register`] (see `views::register_builtin`).
//!
//! Views never talk to each other directly. They emit [`LinkEvent`]s through
//! [`ViewCtx::emit`]; the app forwards them to every other view in the same
//! link group (the coloured dot on a tab), together with the sender's kind,
//! so each view decides what a link means for it. Built-in rules:
//!
//! * folder view <-> terminal / search: follow each other's folder
//! * folder view -> preview: the preview shows the selected file
//! * folder view <-> folder view: no mirroring; they become each other's
//!   target for "copy/move to linked folder view" ([`ViewCtx::linked_folders`])

use crate::config::Config;
use eframe::egui::{self, Color32};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub enum LinkEvent {
    /// The sender's current folder changed.
    Navigate(PathBuf),
    /// The sender's selected item changed (e.g. drives a linked preview).
    Select(Option<PathBuf>),
}

/// Drag-and-drop payload for files dragged inside FileForge
/// (`egui::DragAndDrop`). Any view can accept it.
#[derive(Clone, Debug)]
pub struct FileDrag {
    pub paths: Vec<PathBuf>,
    /// Folder the items come from.
    pub src_dir: PathBuf,
}

impl FileDrag {
    /// Explorer's rule: move within the same drive, copy across drives;
    /// holding Ctrl forces copy, Shift forces move. Returns true for move.
    pub fn is_move(&self, dest: &Path, m: egui::Modifiers) -> bool {
        // Items in a zip file can only be copied out (extracted).
        if m.ctrl || crate::zipfs::is_zip_file(&self.src_dir) || crate::zipfs::is_inside(&self.src_dir) {
            return false;
        }
        if m.shift {
            return true;
        }
        let root = |p: &Path| p.components().next().map(|c| c.as_os_str().to_string_lossy().to_lowercase());
        root(&self.src_dir) == root(dest)
    }

    /// Whether dropping into `dest` makes sense (not into its own folder or
    /// into one of the dragged folders).
    pub fn accepts(&self, dest: &Path) -> bool {
        !crate::fsutil::same_path(&self.src_dir, dest) && !self.paths.iter().any(|p| dest.starts_with(p))
    }
}

pub const LINK_GROUPS: [(&str, Color32); 4] = [
    ("Red", Color32::from_rgb(235, 87, 87)),
    ("Green", Color32::from_rgb(80, 200, 120)),
    ("Blue", Color32::from_rgb(86, 156, 245)),
    ("Yellow", Color32::from_rgb(240, 200, 70)),
];

pub fn link_color(g: Option<u8>) -> Option<Color32> {
    g.and_then(|g| LINK_GROUPS.get(g as usize)).map(|(_, c)| *c)
}

/// Where a newly opened view should go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    /// New tab next to the requesting view.
    Tab,
    /// Split the requesting view's area and put it to the right.
    SplitRight,
    /// Split the requesting view's area and put it below.
    SplitBelow,
}

/// Requests from a view to the host app.
pub enum AppRequest {
    Link {
        from: u64,
        ev: LinkEvent,
    },
    OpenView {
        from: u64,
        kind: String,
        dir: PathBuf,
        extra: Option<String>,
        placement: Placement,
        link_with_source: bool,
    },
    Visited(PathBuf),
    ToggleFavorite(PathBuf),
    Status(String),
    /// Ask to delete every `.fileforge.json` in this folder and below
    /// (the app confirms first).
    CleanMeta(PathBuf),
    /// Tags this view saw or added (listed in the sidebar).
    TagsSeen(Vec<String>),
    /// New column order/visibility for all file views.
    SetColumns(crate::config::Columns),
}

/// Everything a view gets to see of the app while drawing.
pub struct ViewCtx<'a> {
    pub tab_id: u64,
    pub link: &'a mut Option<u8>,
    /// True if this view has keyboard focus at the app level (last clicked).
    pub is_active: bool,
    pub config: &'a Config,
    /// User-configurable key bindings (see `shortcuts.rs`).
    pub shortcuts: &'a crate::shortcuts::Shortcuts,
    /// Current folders of the other folder views in this view's link group,
    /// visible ones (active tab of their pane) first.
    pub linked_folders: Vec<PathBuf>,
    pub(crate) out: &'a mut Vec<AppRequest>,
}

impl ViewCtx<'_> {
    /// Broadcast to the other views of this view's link group.
    pub fn emit(&mut self, ev: LinkEvent) {
        if self.link.is_some() {
            self.out.push(AppRequest::Link { from: self.tab_id, ev });
        }
    }
    pub fn open_view(&mut self, kind: &str, dir: &Path, extra: Option<String>, placement: Placement) {
        self.out.push(AppRequest::OpenView {
            from: self.tab_id,
            kind: kind.into(),
            dir: dir.into(),
            extra,
            placement,
            link_with_source: false,
        });
    }
    /// Opens a view that is automatically linked with this one.
    pub fn open_linked_view(&mut self, kind: &str, dir: &Path, extra: Option<String>, placement: Placement) {
        self.out.push(AppRequest::OpenView {
            from: self.tab_id,
            kind: kind.into(),
            dir: dir.into(),
            extra,
            placement,
            link_with_source: true,
        });
    }
    pub fn visited(&mut self, p: &Path) {
        self.out.push(AppRequest::Visited(p.to_path_buf()));
    }
    pub fn toggle_favorite(&mut self, p: &Path) {
        self.out.push(AppRequest::ToggleFavorite(p.to_path_buf()));
    }
    pub fn status(&mut self, s: impl Into<String>) {
        self.out.push(AppRequest::Status(s.into()));
    }
    pub fn tags_seen(&mut self, tags: Vec<String>) {
        if !tags.is_empty() {
            self.out.push(AppRequest::TagsSeen(tags));
        }
    }
    pub fn set_columns(&mut self, c: crate::config::Columns) {
        self.out.push(AppRequest::SetColumns(c));
    }
    pub fn clean_meta(&mut self, dir: &Path) {
        self.out.push(AppRequest::CleanMeta(dir.to_path_buf()));
    }

    /// Small coloured button to choose this view's link group.
    pub fn link_button(&mut self, ui: &mut egui::Ui) {
        let (txt, col) = match link_color(*self.link) {
            Some(c) => ("🔗", c),
            None => ("🔗", ui.visuals().weak_text_color()),
        };
        let link = &mut *self.link;
        ui.menu_button(egui::RichText::new(txt).color(col), |ui| link_menu(ui, link))
            .response
            .on_hover_text(
                "Link this view with others of the same colour.\n\
                 Folder + terminal/search: follow each other's folder.\n\
                 Folder + preview: the preview shows the selected file.\n\
                 Folder + folder: copy/move targets for each other (Ctrl+Shift+C / Ctrl+Shift+M).",
            );
    }
}

pub fn link_menu(ui: &mut egui::Ui, link: &mut Option<u8>) {
    if ui.selectable_label(link.is_none(), "Not linked").clicked() {
        *link = None;
        ui.close();
    }
    for (i, (name, col)) in LINK_GROUPS.iter().enumerate() {
        let txt = egui::RichText::new(format!("● {name}")).color(*col);
        if ui.selectable_label(*link == Some(i as u8), txt).clicked() {
            *link = Some(i as u8);
            ui.close();
        }
    }
}

pub trait View {
    /// Must match the factory's kind.
    fn kind(&self) -> &'static str;
    fn title(&self) -> String;
    fn ui(&mut self, ui: &mut egui::Ui, cx: &mut ViewCtx<'_>);

    /// An event from another view in the same link group. Must NOT echo it
    /// back (the app prevents direct loops, but chains are your business).
    ///
    /// `from_kind` is the sender's [`View::kind`], so a view can react
    /// differently depending on what it is linked with.
    fn on_link(&mut self, _from_kind: &str, _ev: &LinkEvent) {}
    /// "Go to this folder" from the sidebar. Return false if unsupported.
    fn navigate(&mut self, _path: &Path) -> bool {
        false
    }
    fn current_dir(&self) -> Option<PathBuf> {
        None
    }
    /// State persisted across restarts (layout is saved separately).
    fn save_state(&self) -> serde_json::Value {
        serde_json::Value::Null
    }
    fn on_close(&mut self) {}
}

pub struct ViewInit {
    pub dir: PathBuf,
    pub extra: Option<String>,
    pub ctx: egui::Context,
}

pub trait ViewFactory {
    fn kind(&self) -> &'static str;
    fn display_name(&self) -> String;
    fn icon(&self) -> &'static str;
    /// Variants offered in the "+" menu, e.g. one per installed shell.
    /// Returns (label, extra) pairs; default is one plain entry.
    fn variants(&self) -> Vec<(String, Option<String>)> {
        vec![(format!("{} {}", self.icon(), self.display_name()), None)]
    }
    fn create(&self, init: ViewInit) -> Box<dyn View>;
    fn restore(&self, _state: &serde_json::Value, init: ViewInit) -> Box<dyn View> {
        self.create(init)
    }
}

#[derive(Default)]
pub struct Registry {
    factories: Vec<Box<dyn ViewFactory>>,
}

impl Registry {
    pub fn register(&mut self, f: Box<dyn ViewFactory>) {
        self.factories.retain(|x| x.kind() != f.kind());
        self.factories.push(f);
    }
    pub fn get(&self, kind: &str) -> Option<&dyn ViewFactory> {
        self.factories.iter().find(|f| f.kind() == kind).map(|b| b.as_ref())
    }
    pub fn all(&self) -> impl Iterator<Item = &dyn ViewFactory> {
        self.factories.iter().map(|b| b.as_ref())
    }
}

/// Placeholder used while tabs are moved between layouts.
pub struct EmptyView;
impl View for EmptyView {
    fn kind(&self) -> &'static str {
        "empty"
    }
    fn title(&self) -> String {
        String::new()
    }
    fn ui(&mut self, _ui: &mut egui::Ui, _cx: &mut ViewCtx<'_>) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drag(src: &str, items: &[&str]) -> FileDrag {
        FileDrag {
            paths: items.iter().map(|i| Path::new(src).join(i)).collect(),
            src_dir: src.into(),
        }
    }

    #[test]
    fn move_or_copy_like_explorer() {
        let d = drag(r"C:\a", &["f.txt"]);
        let none = egui::Modifiers::NONE;
        assert!(d.is_move(Path::new(r"C:\b"), none), "same drive moves");
        assert!(!d.is_move(Path::new(r"D:\b"), none), "other drive copies");
        assert!(!d.is_move(Path::new(r"C:\b"), egui::Modifiers::CTRL), "Ctrl copies");
        assert!(d.is_move(Path::new(r"D:\b"), egui::Modifiers::SHIFT), "Shift moves");
    }

    #[test]
    fn drop_targets() {
        let d = drag(r"C:\a", &["sub", "f.txt"]);
        assert!(d.accepts(Path::new(r"C:\b")));
        assert!(!d.accepts(Path::new(r"C:\a")), "own folder");
        assert!(!d.accepts(Path::new(r"C:\a\sub")), "into itself");
        assert!(!d.accepts(Path::new(r"C:\a\sub\deeper")), "into its own child");
    }
}
