//! Main window: toolbar, sidebar (favorites / recent / frequent / drives) and
//! the dock area holding all views (splits + tabs, drag & drop anywhere).

use crate::config::{Config, Theme, WindowState};
use crate::fsutil;
use crate::plugin::{AppRequest, EmptyView, LINK_GROUPS, Placement, Registry, View, ViewCtx, ViewInit, link_color, link_menu};
use crate::settings_page::{self, Section, SettingsPage, SettingsView};
use crate::shortcuts::{self, Action, Shortcuts};
use eframe::egui::{self, Color32, Id, RichText, WidgetText};
use egui_dock::tab_viewer::OnCloseResponse;
use egui_dock::{DockArea, DockState, NodeIndex, NodePath, TabViewer};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct Tab {
    pub id: u64,
    pub link: Option<u8>,
    pub view: Box<dyn View>,
}

#[derive(Serialize, Deserialize)]
struct SavedTab {
    kind: String,
    link: Option<u8>,
    state: serde_json::Value,
}

pub struct FileForgeApp {
    ctx: egui::Context,
    dock: DockState<Tab>,
    registry: Registry,
    config: Config,
    next_id: u64,
    status: Option<(String, Instant)>,
    drives: Arc<Mutex<Vec<crate::shell::Drive>>>,
    last_saved: String,
    last_save_check: Instant,
    shortcuts: Shortcuts,
    settings_page: SettingsPage,
    /// Terminal shells (label, id), looked up when the settings open.
    shells: Option<Vec<(String, Option<String>)>>,
    /// Folder of the folder view that was focused last.
    last_dir: PathBuf,
    /// "Delete .fileforge.json files" confirmation, while open.
    clean: Option<CleanDialog>,
    /// "Refresh tag list" / "Rename tag" dialog, while open.
    tag_tool: Option<TagTool>,
    /// Dark/light state last applied to the native title bar, with the
    /// Windows theme it was applied under.
    title_bar_dark: Option<(bool, Option<egui::Theme>)>,
    /// Frames drawn so far (the title bar is re-applied during the first ones).
    frames: u32,
}

/// Tools for the tag list in the sidebar. Both look through a folder and its
/// subfolders (your user folder by default) for `.fileforge.json` files.
pub(crate) enum TagToolKind {
    /// Replace the sidebar list with the tags found.
    Refresh,
    /// Rename a tag on every item that has it.
    Rename { old: String, new: String },
}

struct TagTool {
    kind: TagToolKind,
    dir: String,
    state: TagToolState,
}

enum TagToolState {
    /// Choosing folder (and new name).
    Setup,
    Scanning(crossbeam_channel::Receiver<Vec<PathBuf>>, Arc<std::sync::atomic::AtomicBool>),
    /// Rename: (items with the tag, files that mention it), waiting for OK.
    Confirm(usize, Vec<PathBuf>),
    Renaming(crossbeam_channel::Receiver<(usize, Vec<String>)>),
    Done(String),
}

/// Drag-and-drop payload while a sidebar favorite is being moved: its index.
struct FavoriteDrag(usize);

/// Finds, confirms and deletes the `.fileforge.json` files below a folder.
struct CleanDialog {
    dir: PathBuf,
    state: CleanState,
}

enum CleanState {
    Scanning(crossbeam_channel::Receiver<Vec<PathBuf>>),
    Ready(Vec<PathBuf>),
    Deleting(crossbeam_channel::Receiver<String>),
}

impl FileForgeApp {
    pub fn new(cc: &eframe::CreationContext<'_>, config: Config) -> Self {
        setup_style(&cc.egui_ctx);
        crate::jobs::set_ctx(&cc.egui_ctx);
        apply_theme(&cc.egui_ctx, config.settings.theme);
        let mut registry = Registry::default();
        crate::views::register_builtin(&mut registry, None);

        let drives = Arc::new(Mutex::new(Vec::new()));
        {
            let (d, ctx) = (drives.clone(), cc.egui_ctx.clone());
            std::thread::spawn(move || {
                *d.lock() = fsutil::drives();
                ctx.request_repaint();
            });
        }

        let mut app = Self {
            ctx: cc.egui_ctx.clone(),
            dock: DockState::new(vec![]),
            registry,
            config,
            next_id: 1,
            status: None,
            drives,
            last_saved: String::new(),
            last_save_check: Instant::now(),
            shortcuts: Shortcuts::load(),
            settings_page: SettingsPage::default(),
            shells: None,
            last_dir: fsutil::home_dir(),
            clean: None,
            tag_tool: None,
            title_bar_dark: None,
            frames: 0,
        };
        let restored = if app.config.settings.restore_session {
            app.restore_layout()
        } else {
            None
        };
        app.dock = restored.unwrap_or_else(|| app.default_layout());
        app
    }

    fn make_tab(&mut self, kind: &str, dir: &Path, extra: Option<String>) -> Option<Tab> {
        let extra = if kind == "terminal" {
            extra.or_else(|| self.config.default_shell.clone())
        } else {
            extra
        };
        let f = self.registry.get(kind)?;
        let view = f.create(ViewInit {
            dir: dir.to_path_buf(),
            extra,
            ctx: self.ctx.clone(),
        });
        self.next_id += 1;
        Some(Tab {
            id: self.next_id,
            link: None,
            view,
        })
    }

    fn default_layout(&mut self) -> DockState<Tab> {
        let home = fsutil::home_dir();
        let left = self.make_tab("files", &home, None).unwrap();
        let right = self.make_tab("files", &home, None).unwrap();
        let mut dock = DockState::new(vec![left]);
        dock.main_surface_mut().split_right(NodeIndex::root(), 0.5, vec![right]);
        dock
    }

    fn restore_layout(&mut self) -> Option<DockState<Tab>> {
        let saved: DockState<SavedTab> = serde_json::from_value(self.config.layout.clone()?).ok()?;
        let home = fsutil::home_dir();
        let mut next_id = self.next_id;
        let registry = &self.registry;
        let ctx = self.ctx.clone();
        let dock = saved.filter_map_tabs(|s| {
            let f = registry.get(&s.kind)?;
            next_id += 1;
            let view = f.restore(
                &s.state,
                ViewInit {
                    dir: home.clone(),
                    extra: None,
                    ctx: ctx.clone(),
                },
            );
            Some(Tab {
                id: next_id,
                link: s.link,
                view,
            })
        });
        self.next_id = next_id;
        (dock.iter_all_tabs().count() > 0).then_some(dock)
    }

    fn serialize_layout(&self) -> Option<serde_json::Value> {
        let saved = self.dock.map_tabs(|t| SavedTab {
            kind: t.view.kind().into(),
            link: t.link,
            state: t.view.save_state(),
        });
        serde_json::to_value(&saved).ok()
    }

    /// Saves only when something actually changed.
    fn save_if_changed(&mut self) {
        self.config.layout = self.serialize_layout();
        let s = serde_json::to_string(&self.config).unwrap_or_default();
        if s != self.last_saved {
            self.config.save();
            self.last_saved = s;
        }
    }

    fn active_dir(&mut self) -> PathBuf {
        self.dock
            .find_active_focused()
            .and_then(|(_, t)| t.view.current_dir())
            .or_else(|| self.dock.iter_all_tabs().find_map(|(_, t)| t.view.current_dir()))
            .unwrap_or_else(fsutil::home_dir)
    }

    fn open_in_focused(&mut self, kind: &str, extra: Option<String>) {
        let dir = self.active_dir();
        self.open_tab_at(kind, &dir, extra);
    }

    /// New tab of `kind` at `dir` in the focused pane.
    fn open_tab_at(&mut self, kind: &str, dir: &Path, extra: Option<String>) {
        if let Some(t) = self.make_tab(kind, dir, extra) {
            if self.dock.iter_all_tabs().count() == 0 {
                self.dock = DockState::new(vec![t]);
            } else {
                self.dock.push_to_focused_leaf(t);
            }
        }
    }

    /// Opens the Settings tab, or brings it to the front if it is open already.
    fn open_settings(&mut self, section: Option<Section>) {
        if self.shells.is_none() {
            self.shells = Some(self.registry.get("terminal").map(|f| f.variants()).unwrap_or_default());
        }
        if let Some(path) = self.dock.find_tab_from(|t| t.view.kind() == "settings") {
            let _ = self.dock.set_active_tab(path);
            self.dock.set_focused_node_and_surface(path.node_path());
        } else {
            self.next_id += 1;
            let tab = Tab {
                id: self.next_id,
                link: None,
                view: Box::new(SettingsView),
            };
            if self.dock.iter_all_tabs().count() == 0 {
                self.dock = DockState::new(vec![tab]);
            } else {
                self.dock.push_to_focused_leaf(tab);
            }
        }
        self.settings_page.reveal(section);
    }

    /// Starts looking for `.fileforge.json` files below `dir`; the dialog
    /// then shows what was found and asks before deleting.
    fn start_clean(&mut self, dir: PathBuf) {
        let (tx, rx) = crossbeam_channel::bounded(1);
        let (d, ctx) = (dir.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(crate::meta::find_all(&d));
            ctx.request_repaint();
        });
        self.clean = Some(CleanDialog {
            dir,
            state: CleanState::Scanning(rx),
        });
    }

    fn clean_dialog(&mut self, ctx: &egui::Context) {
        let Some(dlg) = &mut self.clean else { return };
        match &dlg.state {
            CleanState::Scanning(rx) => {
                if let Ok(found) = rx.try_recv() {
                    dlg.state = CleanState::Ready(found);
                }
            }
            CleanState::Deleting(rx) => {
                if let Ok(msg) = rx.try_recv() {
                    self.status = Some((msg, Instant::now()));
                    self.clean = None;
                    return;
                }
            }
            CleanState::Ready(_) => {}
        }
        let name = crate::meta::FILE_NAME;
        let dir = dlg.dir.clone();
        let mut close = false;
        let mut delete: Option<Vec<PathBuf>> = None;
        let resp = egui::Modal::new(Id::unique("ff_clean_meta")).show(ctx, |ui| {
            ui.set_width(460.0);
            match &dlg.state {
                CleanState::Scanning(_) => {
                    ui.heading(format!("Looking for {name} files…"));
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(dir.display().to_string());
                    });
                    ui.add_space(8.0);
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                }
                CleanState::Ready(found) if found.is_empty() => {
                    ui.heading(format!("No {name} files found"));
                    ui.label(format!("There are none in {} or its subfolders.", dir.display()));
                    ui.add_space(8.0);
                    if ui.button("OK").clicked() {
                        close = true;
                    }
                }
                CleanState::Ready(found) => {
                    let n = found.len();
                    ui.heading(format!("⚠ Delete {n} {name} file(s)?"));
                    ui.label(format!("In {} and all its subfolders:", dir.display()));
                    egui::Frame::new()
                        .fill(ui.visuals().extreme_bg_color)
                        .inner_margin(6)
                        .show(ui, |ui| {
                            egui::ScrollArea::vertical()
                                .max_height(160.0)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    for f in found {
                                        let shown = f.strip_prefix(&dir).unwrap_or(f);
                                        ui.label(RichText::new(shown.display().to_string()).monospace().small());
                                    }
                                });
                        });
                    ui.add_space(6.0);
                    ui.label(RichText::new("All tags stored in these files will be lost.").strong());
                    ui.label(RichText::new("The files are moved to the Recycle Bin, so they can be restored from there if needed.").weak());
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        let red = ui.visuals().error_fg_color;
                        if ui
                            .add(egui::Button::new(RichText::new(format!("Delete {n} file(s)")).color(Color32::WHITE)).fill(red))
                            .clicked()
                        {
                            delete = Some(found.clone());
                        }
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                    });
                }
                CleanState::Deleting(_) => {
                    ui.heading(format!("Deleting {name} files…"));
                    ui.spinner();
                }
            }
        });
        let deleting = matches!(dlg.state, CleanState::Deleting(_));
        if resp.should_close() && !deleting {
            close = true;
        }
        if let Some(files) = delete {
            let (tx, rx) = crossbeam_channel::bounded(1);
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let n = files.len();
                let msg = match trash::delete_all(&files) {
                    Ok(()) => format!("Moved {n} {} file(s) to the Recycle Bin", crate::meta::FILE_NAME),
                    Err(e) => format!("Deleting tag files failed: {e}"),
                };
                let _ = tx.send(msg);
                ctx.request_repaint();
            });
            dlg.state = CleanState::Deleting(rx);
        } else if close {
            self.clean = None;
        }
    }

    pub(crate) fn open_tag_tool(&mut self, kind: TagToolKind) {
        self.tag_tool = Some(TagTool {
            kind,
            dir: fsutil::home_dir().to_string_lossy().into_owned(),
            state: TagToolState::Setup,
        });
    }

    fn tag_tool_dialog(&mut self, ctx: &egui::Context) {
        let Some(tool) = &mut self.tag_tool else { return };
        // Background results.
        match &tool.state {
            TagToolState::Scanning(rx, _) => {
                if let Ok(files) = rx.try_recv() {
                    tool.state = match &tool.kind {
                        TagToolKind::Refresh => {
                            let tags = crate::meta::collect_tags(&files);
                            let msg = format!(
                                "Found {} tag(s) in {} {} file(s). The sidebar now lists exactly these.",
                                tags.len(),
                                files.len(),
                                crate::meta::FILE_NAME
                            );
                            self.config.known_tags = tags;
                            TagToolState::Done(msg)
                        }
                        TagToolKind::Rename { old, .. } => {
                            let (items, hit) = crate::meta::count_tag(&files, old);
                            TagToolState::Confirm(items, hit)
                        }
                    };
                }
            }
            TagToolState::Renaming(rx) => {
                if let Ok((n, errors)) = rx.try_recv()
                    && let TagToolKind::Rename { old, new } = &tool.kind
                {
                    let new = new.trim().to_string();
                    self.config.known_tags.retain(|t| !t.eq_ignore_ascii_case(old));
                    self.config.remember_tags(std::slice::from_ref(&new));
                    let mut msg = format!("Renamed “{old}” to “{new}” on {n} item(s).");
                    if !errors.is_empty() {
                        msg += &format!("\n{} file(s) could not be changed: {}", errors.len(), errors.join("; "));
                    }
                    tool.state = TagToolState::Done(msg);
                }
            }
            _ => {}
        }

        let mut close = false;
        let mut start_scan = false;
        let mut start_rename: Option<Vec<PathBuf>> = None;
        let title = match &tool.kind {
            TagToolKind::Refresh => "Refresh tag list".to_string(),
            TagToolKind::Rename { old, .. } => format!("Rename tag “{old}”"),
        };
        let resp = egui::Modal::new(Id::unique("ff_tag_tool")).show(ctx, |ui| {
            ui.set_width(460.0);
            ui.heading(title);
            ui.add_space(4.0);
            match &mut tool.state {
                TagToolState::Setup => {
                    match &mut tool.kind {
                        TagToolKind::Refresh => {
                            ui.label("Replaces the tags in the sidebar with the tags used in this folder and all its subfolders.");
                        }
                        TagToolKind::Rename { new, .. } => {
                            ui.label("Renames the tag on every file and folder in this folder and all its subfolders.");
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.label("New name:");
                                ui.add(egui::TextEdit::singleline(new).desired_width(f32::INFINITY));
                            });
                        }
                    }
                    ui.horizontal(|ui| {
                        ui.label("Folder:");
                        ui.add(egui::TextEdit::singleline(&mut tool.dir).desired_width(f32::INFINITY));
                    });
                    let dir = fsutil::expand_input(&tool.dir);
                    let ready = dir.is_dir()
                        && match &tool.kind {
                            TagToolKind::Refresh => true,
                            TagToolKind::Rename { old, new } => !new.trim().is_empty() && new.trim() != old,
                        };
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        let label = match tool.kind {
                            TagToolKind::Refresh => "Refresh",
                            TagToolKind::Rename { .. } => "Find items…",
                        };
                        if ui.add_enabled(ready, egui::Button::new(label)).clicked() {
                            start_scan = true;
                        }
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                    });
                }
                TagToolState::Scanning(_, cancel) => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(format!("Looking for {} files in {}…", crate::meta::FILE_NAME, tool.dir));
                    });
                    ui.add_space(8.0);
                    if ui.button("Cancel").clicked() {
                        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                        close = true;
                    }
                }
                TagToolState::Confirm(items, files) => {
                    if let TagToolKind::Rename { old, new } = &tool.kind {
                        if *items == 0 {
                            ui.label(format!("No file or folder in {} has the tag “{old}”.", tool.dir));
                            ui.add_space(8.0);
                            if ui.button("OK").clicked() {
                                close = true;
                            }
                        } else {
                            ui.label(format!(
                                "Rename “{old}” to “{}” on {items} item(s) in {} folder(s)?",
                                new.trim(),
                                files.len()
                            ));
                            ui.label(RichText::new("Items that already have the new tag keep it once.").weak());
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                if ui.button("Rename").clicked() {
                                    start_rename = Some(files.clone());
                                }
                                if ui.button("Cancel").clicked() {
                                    close = true;
                                }
                            });
                        }
                    }
                }
                TagToolState::Renaming(_) => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Renaming…");
                    });
                }
                TagToolState::Done(msg) => {
                    ui.label(msg.as_str());
                    ui.add_space(8.0);
                    if ui.button("OK").clicked() {
                        close = true;
                    }
                }
            }
        });
        let busy = matches!(tool.state, TagToolState::Renaming(_));
        if resp.should_close() && !busy {
            if let TagToolState::Scanning(_, cancel) = &tool.state {
                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            close = true;
        }
        if start_scan {
            let dir = fsutil::expand_input(&tool.dir);
            let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (tx, rx) = crossbeam_channel::bounded(1);
            let (c, ctx2) = (cancel.clone(), ctx.clone());
            std::thread::spawn(move || {
                let _ = tx.send(crate::meta::find_all_cancellable(&dir, &c));
                ctx2.request_repaint();
            });
            tool.state = TagToolState::Scanning(rx, cancel);
        }
        if let Some(files) = start_rename
            && let TagToolKind::Rename { old, new } = &tool.kind
        {
            let (old, new) = (old.clone(), new.trim().to_string());
            let (tx, rx) = crossbeam_channel::bounded(1);
            let ctx2 = ctx.clone();
            std::thread::spawn(move || {
                let _ = tx.send(crate::meta::rename_tag_in(&files, &old, &new));
                ctx2.request_repaint();
            });
            tool.state = TagToolState::Renaming(rx);
        }
        if close {
            self.tag_tool = None;
        }
    }

    /// Sidebar click: send the folder to the active view, else the first file view.
    fn navigate_active(&mut self, p: PathBuf) {
        self.ctx.request_repaint();
        if let Some((_, t)) = self.dock.find_active_focused()
            && t.view.navigate(&p)
        {
            return;
        }
        for (_, t) in self.dock.iter_all_tabs_mut() {
            if t.view.kind() == "files" {
                t.view.navigate(&p);
                return;
            }
        }
        if let Some(t) = self.make_tab("files", &p, None) {
            self.dock.push_to_focused_leaf(t);
        }
    }

    fn close_active(&mut self) {
        let id = self.dock.find_active_focused().map(|(_, t)| t.id);
        if let Some(id) = id
            && let Some(path) = self.dock.find_tab_from(|t| t.id == id)
            && let Some(mut t) = self.dock.remove_tab(path)
        {
            t.view.on_close();
        }
    }

    /// Rebuilds the layout as 1/2/3/4 panes, keeping every open tab.
    fn apply_layout(&mut self, n: usize) {
        let mut tabs: Vec<Tab> = Vec::new();
        for (_, t) in self.dock.iter_all_tabs_mut() {
            tabs.push(std::mem::replace(
                t,
                Tab {
                    id: 0,
                    link: None,
                    view: Box::new(EmptyView),
                },
            ));
        }
        let home = tabs.iter().find_map(|t| t.view.current_dir()).unwrap_or_else(fsutil::home_dir);
        while tabs.len() < n {
            let t = self.make_tab("files", &home, None).unwrap();
            tabs.push(t);
        }
        let mut groups: Vec<Vec<Tab>> = (0..n).map(|_| Vec::new()).collect();
        for (i, t) in tabs.into_iter().enumerate() {
            groups[i % n].push(t);
        }
        let mut it = groups.into_iter();
        let mut dock = DockState::new(it.next().unwrap());
        let tree = dock.main_surface_mut();
        match n {
            2 => {
                tree.split_right(NodeIndex::root(), 0.5, it.next().unwrap());
            }
            3 => {
                let [_, r] = tree.split_right(NodeIndex::root(), 0.5, it.next().unwrap());
                tree.split_below(r, 0.5, it.next().unwrap());
            }
            4 => {
                let [l, r] = tree.split_right(NodeIndex::root(), 0.5, it.next().unwrap());
                tree.split_below(l, 0.5, it.next().unwrap());
                tree.split_below(r, 0.5, it.next().unwrap());
            }
            _ => {}
        }
        self.dock = dock;
    }

    fn process(&mut self, requests: Vec<AppRequest>, adds: Vec<(NodePath, String, Option<String>)>) {
        for req in requests {
            match req {
                AppRequest::Link { from, ev } => {
                    let sender = self
                        .dock
                        .iter_all_tabs()
                        .find(|(_, t)| t.id == from)
                        .map(|(_, t)| (t.link, t.view.kind()));
                    if let Some((Some(g), from_kind)) = sender {
                        for (_, t) in self.dock.iter_all_tabs_mut() {
                            if t.id != from && t.link == Some(g) {
                                t.view.on_link(from_kind, &ev);
                            }
                        }
                        self.ctx.request_repaint();
                    }
                }
                AppRequest::OpenView {
                    from,
                    kind,
                    dir,
                    extra,
                    placement,
                    link_with_source,
                } => {
                    let Some(mut tab) = self.make_tab(&kind, &dir, extra) else {
                        continue;
                    };
                    if link_with_source {
                        let used: Vec<u8> = self.dock.iter_all_tabs().filter_map(|(_, t)| t.link).collect();
                        let src_link = self.dock.iter_all_tabs().find(|(_, t)| t.id == from).and_then(|(_, t)| t.link);
                        let g = src_link.unwrap_or_else(|| (0..LINK_GROUPS.len() as u8).find(|g| !used.contains(g)).unwrap_or(0));
                        if let Some((_, t)) = self.dock.iter_all_tabs_mut().find(|(_, t)| t.id == from) {
                            t.link = Some(g);
                        }
                        tab.link = Some(g);
                    }
                    match self.dock.find_tab_from(|t| t.id == from) {
                        Some(path) => match placement {
                            Placement::Tab => {
                                if let Ok(leaf) = self.dock.leaf_mut(NodePath {
                                    surface: path.surface,
                                    node: path.node,
                                }) {
                                    leaf.append_tab(tab);
                                }
                            }
                            Placement::SplitRight => {
                                self.dock[path.surface].split_right(path.node, 0.5, vec![tab]);
                            }
                            Placement::SplitBelow => {
                                self.dock[path.surface].split_below(path.node, 0.6, vec![tab]);
                            }
                        },
                        None => self.dock.push_to_focused_leaf(tab),
                    }
                }
                AppRequest::Visited(p) => self.config.record_visit(&p),
                AppRequest::ToggleFavorite(p) => self.config.toggle_favorite(&p),
                AppRequest::Status(s) => self.status = Some((s, Instant::now())),
                AppRequest::CleanMeta(dir) => self.start_clean(dir),
                AppRequest::TagsSeen(tags) => self.config.remember_tags(&tags),
                AppRequest::SetColumns(c) => self.config.settings.file_columns = c,
            }
        }
        for (path, kind, extra) in adds {
            let dir = self
                .dock
                .leaf(path)
                .ok()
                .and_then(|l| l.tabs().iter().find_map(|t| t.view.current_dir()))
                .unwrap_or_else(fsutil::home_dir);
            if let Some(tab) = self.make_tab(&kind, &dir, extra)
                && let Ok(leaf) = self.dock.leaf_mut(path)
            {
                leaf.append_tab(tab);
            }
        }
    }

    /// App-wide shortcuts. Plain ones (Ctrl+T…) only fire when no text field
    /// or terminal has keyboard focus; Ctrl+Shift ones always fire.
    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if self.settings_page.shortcut_editor.is_capturing() {
            return; // keys are being recorded
        }
        let nothing_focused = ctx.memory(|m| m.focused().is_none());
        // Take matched key presses out of the input, so the view that gets
        // focus next (e.g. a just-opened terminal) doesn't also receive them.
        let sc = &self.shortcuts;
        let mut pressed: Vec<Action> = Vec::new();
        ctx.input_mut(|i| {
            i.events.retain(|e| {
                if let egui::Event::Key {
                    key,
                    pressed: true,
                    repeat,
                    modifiers,
                    ..
                } = e
                    && let Some(a) = sc.action_for(*key, *modifiers, true)
                    && (nothing_focused || shortcuts::Combo::from_event(*key, *modifiers).is_strong())
                {
                    if !*repeat {
                        pressed.push(a); // holding the keys doesn't repeat the action
                    }
                    return false;
                }
                true
            })
        });
        for a in pressed {
            match a {
                Action::NewTab => self.open_in_focused("files", None),
                Action::CloseTab => self.close_active(),
                Action::NewTerminal => self.open_in_focused("terminal", None),
                Action::NewSearch => self.open_in_focused("search", None),
                Action::Layout1 => self.apply_layout(1),
                Action::Layout2 => self.apply_layout(2),
                Action::Layout3 => self.apply_layout(3),
                Action::Layout4 => self.apply_layout(4),
                Action::OpenSettings => self.open_settings(None),
                _ => {}
            }
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.menu_button(RichText::new("FileForge ▾").strong(), |ui| self.app_menu(ui));
            ui.separator();
            ui.label(RichText::new("Layout").weak());
            for (n, label, tip) in [
                (1, "▣", "One pane"),
                (2, "◫", "Two side by side"),
                (3, "◧", "Three"),
                (4, "⊞", "Four, 2×2"),
            ] {
                if ui.button(label).on_hover_text(tip).clicked() {
                    self.apply_layout(n);
                }
            }
            ui.separator();
            let variants: Vec<(String, String, Option<String>)> = self
                .registry
                .all()
                .flat_map(|f| f.variants().into_iter().map(move |(l, e)| (l, f.kind().to_string(), e)))
                .collect();
            ui.menu_button("➕ Add view", |ui| {
                for (label, kind, extra) in &variants {
                    if ui.button(label).clicked() {
                        self.open_in_focused(kind, extra.clone());
                        ui.close();
                    }
                }
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let hint = self.shortcuts.hint(Action::OpenSettings);
                if ui
                    .add(egui::Button::new("⚙").frame(false))
                    .on_hover_text(if hint.is_empty() {
                        "Settings".to_string()
                    } else {
                        format!("Settings ({hint})")
                    })
                    .clicked()
                {
                    self.open_settings(None);
                }
                if let Some((s, t)) = &self.status
                    && t.elapsed() < Duration::from_secs(8)
                {
                    ui.separator();
                    // Truncated so long messages don't run over the buttons in a narrow window.
                    ui.add(egui::Label::new(RichText::new(s).color(Color32::from_rgb(120, 190, 255))).truncate())
                        .on_hover_text(s);
                }
            });
        });
    }

    /// The "FileForge ▾" menu, short like VS Code's gear menu: everything
    /// else is on the Settings page.
    fn app_menu(&mut self, ui: &mut egui::Ui) {
        ui.set_min_width(220.0);
        let hint = self.shortcuts.hint(Action::OpenSettings);
        if ui.add(egui::Button::new("⚙ Settings").shortcut_text(hint)).clicked() {
            self.open_settings(None);
            ui.close();
        }
        if ui.button("⌨ Keyboard Shortcuts").clicked() {
            self.open_settings(Some(Section::KeyboardShortcuts));
            ui.close();
        }
        if ui.button("📄 New File Types").clicked() {
            self.open_settings(Some(Section::NewFileTypes));
            ui.close();
        }
        ui.separator();
        ui.menu_button("🎨 Color Theme", |ui| {
            let st = &mut self.config.settings;
            for (t, label) in [(Theme::System, "System"), (Theme::Dark, "Dark"), (Theme::Light, "Light")] {
                if ui.selectable_label(st.theme == t, label).clicked() {
                    st.theme = t;
                    apply_theme(ui.ctx(), t);
                    ui.close();
                }
            }
        });
        ui.checkbox(&mut self.config.settings.show_sidebar, "Show sidebar");
    }

    /// Remembers window size/position (the normal, un-maximized one).
    fn track_window(&mut self, ctx: &egui::Context) {
        let vp = ctx.input(|i| i.viewport().clone());
        if vp.minimized == Some(true) {
            return;
        }
        let maximized = vp.maximized == Some(true);
        let mut w = self.config.window.unwrap_or(WindowState {
            x: 100.0,
            y: 100.0,
            width: 1280.0,
            height: 800.0,
            maximized,
        });
        w.maximized = maximized;
        if !maximized && let (Some(outer), Some(inner)) = (vp.outer_rect, vp.inner_rect) {
            w.x = outer.min.x;
            w.y = outer.min.y;
            w.width = inner.width();
            w.height = inner.height();
        }
        if self.config.window != Some(w) {
            self.config.window = Some(w);
        }
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        let mut nav: Option<PathBuf> = None;
        let mut open_tab: Option<PathBuf> = None;
        let mut unfav: Option<PathBuf> = None;
        let mut forget: Option<PathBuf> = None;
        let mut reorder: Option<(usize, usize)> = None;
        let mut search_tag: Option<String> = None;
        let mut forget_tag: Option<String> = None;
        let mut tag_tool: Option<TagToolKind> = None;

        let entry =
            |ui: &mut egui::Ui, p: &Path, icon: &str, nav: &mut Option<PathBuf>, open_tab: &mut Option<PathBuf>| -> egui::Response {
                let name = p
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| p.to_string_lossy().into_owned());
                let r = ui
                    .add(egui::Button::new(format!("{icon} {name}")).frame(false).truncate())
                    .on_hover_text(p.to_string_lossy());
                if r.clicked() {
                    *nav = Some(p.to_path_buf());
                }
                if r.middle_clicked() {
                    *open_tab = Some(p.to_path_buf());
                }
                r
            };

        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            let st = self.config.settings.clone();
            if st.show_favorites {
                egui::CollapsingHeader::new(RichText::new("★ Favorites").strong())
                    .default_open(true)
                    .show(ui, |ui| {
                        if self.config.favorites.is_empty() {
                            ui.label(RichText::new("Click ☆ in a file view to pin its folder here").small().weak());
                        }
                        let dragging = egui::DragAndDrop::payload::<FavoriteDrag>(ui.ctx()).map(|d| d.0);
                        for (i, p) in self.config.favorites.clone().into_iter().enumerate() {
                            let r = entry(ui, &p, "📁", &mut nav, &mut open_tab).interact(egui::Sense::drag());
                            if r.drag_started() {
                                egui::DragAndDrop::set_payload(ui.ctx(), FavoriteDrag(i));
                            }
                            if dragging == Some(i) {
                                // The item being moved: dimmed, with a grabbing hand.
                                ui.painter()
                                    .rect_filled(r.rect, 2.0, ui.visuals().widgets.hovered.bg_fill.gamma_multiply(0.5));
                                ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                            }
                            // Drop target: upper half = before this item, lower half = after it.
                            if r.dnd_hover_payload::<FavoriteDrag>().is_some()
                                && let Some(pos) = ui.ctx().pointer_latest_pos()
                            {
                                let before = pos.y < r.rect.center().y;
                                let y = if before { r.rect.top() } else { r.rect.bottom() };
                                ui.painter()
                                    .hline(r.rect.x_range(), y, egui::Stroke::new(2.0, ui.visuals().selection.stroke.color));
                                if let Some(from) = r.dnd_release_payload::<FavoriteDrag>() {
                                    reorder = Some((from.0, if before { i } else { i + 1 }));
                                }
                            }
                            r.context_menu(|ui| {
                                if ui.button("Open in new tab").clicked() {
                                    open_tab = Some(p.clone());
                                    ui.close();
                                }
                                if ui.button("Remove from favorites").clicked() {
                                    unfav = Some(p.clone());
                                    ui.close();
                                }
                            });
                        }
                    });
            }
            if st.tags_enabled && st.show_tags {
                egui::CollapsingHeader::new(RichText::new("🏷 Tags").strong())
                    .default_open(true)
                    .show(ui, |ui| {
                        if self.config.known_tags.is_empty() {
                            ui.label(RichText::new("Right-click an item → Tags… to add one").small().weak());
                        }
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(3.0, 3.0);
                            for t in &self.config.known_tags {
                                let r = crate::views::files::tag_chip(ui, t, t, false)
                                    .on_hover_text("Find everything with this tag in the current folder and its subfolders");
                                if r.clicked() {
                                    search_tag = Some(t.clone());
                                }
                                r.context_menu(|ui| {
                                    if ui.button("Search in current folder").clicked() {
                                        search_tag = Some(t.clone());
                                        ui.close();
                                    }
                                    if ui
                                        .button("Rename…")
                                        .on_hover_text("Rename it on all files and folders in a folder and its subfolders")
                                        .clicked()
                                    {
                                        tag_tool = Some(TagToolKind::Rename {
                                            old: t.clone(),
                                            new: t.clone(),
                                        });
                                        ui.close();
                                    }
                                    if ui.button("Refresh list from folder…").clicked() {
                                        tag_tool = Some(TagToolKind::Refresh);
                                        ui.close();
                                    }
                                    ui.separator();
                                    if ui
                                        .button("Remove from sidebar")
                                        .on_hover_text("Only hides it here; it comes back when FileForge sees the tag again")
                                        .clicked()
                                    {
                                        forget_tag = Some(t.clone());
                                        ui.close();
                                    }
                                });
                            }
                        });
                        if ui
                            .add(egui::Button::new(RichText::new("⟳ Refresh from folder…").small().weak()).frame(false))
                            .on_hover_text("Rebuild this list from the tags used in a folder and its subfolders")
                            .clicked()
                        {
                            tag_tool = Some(TagToolKind::Refresh);
                        }
                    });
            }
            if st.show_recent {
                egui::CollapsingHeader::new(RichText::new("🕘 Recent").strong())
                    .default_open(true)
                    .show(ui, |ui| {
                        for p in self.config.recent(st.recent_count) {
                            let r = entry(ui, &p, "📁", &mut nav, &mut open_tab);
                            r.context_menu(|ui| {
                                if ui.button("Open in new tab").clicked() {
                                    open_tab = Some(p.clone());
                                    ui.close();
                                }
                                if ui.button("Forget").clicked() {
                                    forget = Some(p.clone());
                                    ui.close();
                                }
                            });
                        }
                    });
            }
            if st.show_frequent {
                egui::CollapsingHeader::new(RichText::new("📈 Frequent").strong())
                    .default_open(true)
                    .show(ui, |ui| {
                        for p in self.config.frequent(st.frequent_count) {
                            let r = entry(ui, &p, "📁", &mut nav, &mut open_tab);
                            r.context_menu(|ui| {
                                if ui.button("Open in new tab").clicked() {
                                    open_tab = Some(p.clone());
                                    ui.close();
                                }
                                if ui.button("Forget").clicked() {
                                    forget = Some(p.clone());
                                    ui.close();
                                }
                            });
                        }
                    });
            }
            if st.show_this_pc {
                egui::CollapsingHeader::new(RichText::new("💽 This PC").strong())
                    .default_open(true)
                    .show(ui, |ui| {
                        if let Some(u) = directories::UserDirs::new() {
                            let mut places: Vec<(&str, PathBuf)> = vec![("🏠", u.home_dir().to_path_buf())];
                            for (icon, d) in [
                                ("🖥", u.desktop_dir()),
                                ("📄", u.document_dir()),
                                ("⬇", u.download_dir()),
                                ("🖼", u.picture_dir()),
                            ] {
                                if let Some(d) = d {
                                    places.push((icon, d.to_path_buf()));
                                }
                            }
                            for (icon, p) in places {
                                entry(ui, &p, icon, &mut nav, &mut open_tab);
                            }
                        }
                        for d in self.drives.lock().clone() {
                            let b = egui::Button::new(format!("{} {}", d.icon(), d.title())).frame(false).truncate();
                            let r = ui.add(b).on_hover_text(match d.kind {
                                crate::shell::DriveKind::Network => "Network drive",
                                crate::shell::DriveKind::Removable => "Removable drive",
                                crate::shell::DriveKind::Optical => "CD/DVD drive",
                                _ => "Drive",
                            });
                            if r.clicked() {
                                nav = Some(d.root.clone());
                            }
                            r.context_menu(|ui| {
                                if ui.button("Open in new tab").clicked() {
                                    open_tab = Some(d.root.clone());
                                    ui.close();
                                }
                            });
                        }
                    });
            }
        });

        if let Some(p) = nav {
            self.navigate_active(p);
        }
        if let Some(p) = open_tab
            && let Some(t) = self.make_tab("files", &p, None)
        {
            self.dock.push_to_focused_leaf(t);
        }
        if let Some(p) = unfav {
            self.config.toggle_favorite(&p);
        }
        if let Some((from, gap)) = reorder {
            self.config.move_favorite(from, gap);
        }
        if let Some(t) = search_tag {
            let dir = self.last_dir.clone();
            self.open_tab_at("search", &dir, Some(format!("#{t}")));
        }
        if let Some(t) = forget_tag {
            self.config.known_tags.retain(|k| k != &t);
        }
        if let Some(k) = tag_tool {
            self.open_tag_tool(k);
        }
        if let Some(p) = forget {
            self.config.visits.remove(&p);
        }
    }
}

struct Viewer<'a> {
    config: &'a mut Config,
    shortcuts: &'a mut Shortcuts,
    settings: &'a mut SettingsPage,
    settings_requests: &'a mut Vec<settings_page::Request>,
    shells: &'a [(String, Option<String>)],
    last_dir: &'a Path,
    requests: &'a mut Vec<AppRequest>,
    adds: &'a mut Vec<(NodePath, String, Option<String>)>,
    variants: &'a [(String, String, Option<String>)],
    active: Option<u64>,
    /// (tab id, link group, current folder) of every linked folder view,
    /// visible ones first.
    folder_peers: &'a [(u64, u8, PathBuf)],
}

impl TabViewer for Viewer<'_> {
    type Tab = Tab;

    fn id(&mut self, tab: &mut Tab) -> Id {
        Id::unique(("ff_tab", tab.id))
    }

    fn title(&mut self, tab: &mut Tab) -> WidgetText {
        let mut job = egui::text::LayoutJob::default();
        let font = egui::FontId::proportional(13.0);
        if let Some(c) = link_color(tab.link) {
            job.append("● ", 0.0, egui::TextFormat::simple(font.clone(), c));
        }
        job.append(&tab.view.title(), 0.0, egui::TextFormat::simple(font, Color32::PLACEHOLDER));
        job.into()
    }

    fn ui(&mut self, ui: &mut egui::Ui, tab: &mut Tab) {
        if tab.view.kind() == "settings" {
            let mut env = settings_page::Env {
                config: self.config,
                shortcuts: self.shortcuts,
                shells: self.shells,
                active_dir: self.last_dir,
                requests: self.settings_requests,
            };
            self.settings.ui(ui, &mut env);
            return;
        }
        let linked_folders = match tab.link {
            Some(g) => self
                .folder_peers
                .iter()
                .filter(|(id, pg, _)| *id != tab.id && *pg == g)
                .map(|(_, _, d)| d.clone())
                .collect(),
            None => Vec::new(),
        };
        let mut cx = ViewCtx {
            tab_id: tab.id,
            link: &mut tab.link,
            is_active: self.active == Some(tab.id),
            config: &*self.config,
            shortcuts: &*self.shortcuts,
            linked_folders,
            out: self.requests,
        };
        tab.view.ui(ui, &mut cx);
    }

    fn context_menu(&mut self, ui: &mut egui::Ui, tab: &mut Tab, _path: NodePath) {
        ui.label(RichText::new("Link group").weak());
        link_menu(ui, &mut tab.link);
    }

    fn on_close(&mut self, tab: &mut Tab) -> OnCloseResponse {
        tab.view.on_close();
        OnCloseResponse::Close
    }

    fn add_popup(&mut self, ui: &mut egui::Ui, path: NodePath) {
        ui.set_min_width(170.0);
        for (label, kind, extra) in self.variants {
            if ui.button(label).clicked() {
                self.adds.push((path, kind.clone(), extra.clone()));
            }
        }
    }

    fn scroll_bars(&self, _tab: &Tab) -> [bool; 2] {
        [false, false] // views manage their own scrolling (virtualised lists)
    }
}

impl eframe::App for FileForgeApp {
    #[cfg(windows)]
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        crate::clip::translate_keys(&mut raw_input.events);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // Keep the Windows title bar in step with the theme. winit paints it in
        // the Windows app theme when it shows the window and again whenever
        // Windows broadcasts a settings change, overwriting ours. So it is
        // applied on the first frames (before and after the window appears),
        // whenever the theme changes, and whenever Windows reports a theme.
        let dark = ui.visuals().dark_mode;
        let system = ctx.input(|i| i.raw.system_theme);
        let state = Some((dark, system));
        self.frames = self.frames.saturating_add(1);
        if self.title_bar_dark != state || self.frames <= 30 {
            if self.title_bar_dark.map(|(d, _)| d) != Some(dark) {
                ctx.send_viewport_cmd(egui::ViewportCommand::Icon(Some(app_icon(dark))));
            }
            self.title_bar_dark = state;
            fsutil::set_title_bar_dark(frame, dark);
        }
        if self.frames <= 30 {
            // egui only draws when something happens: keep the first frames
            // coming (about 1.5 s) so the window is surely shown by the last one.
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        #[cfg(windows)]
        {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(h) = frame.window_handle()
                && let RawWindowHandle::Win32(w) = h.as_raw()
            {
                crate::shell::set_main_window(w.hwnd.get());
            }
        }
        self.handle_shortcuts(&ctx);
        self.track_window(&ctx);

        egui::Panel::top("toolbar").show(ui, |ui| {
            ui.add_space(2.0);
            self.toolbar(ui);
            ui.add_space(2.0);
        });
        if self.config.settings.show_sidebar {
            let w = egui::Panel::left("sidebar")
                .resizable(true)
                .default_size(self.config.settings.sidebar_width)
                .size_range(120.0..=400.0)
                .show(ui, |ui| self.sidebar(ui))
                .response
                .rect
                .width();
            if (w - self.config.settings.sidebar_width).abs() > 0.5 {
                self.config.settings.sidebar_width = w;
            }
        }

        let active = self.dock.find_active_focused().map(|(_, t)| t.id);
        if let Some(d) = self.dock.find_active_focused().and_then(|(_, t)| t.view.current_dir()) {
            self.last_dir = d;
        }
        let mut settings_requests = Vec::new();
        self.settings_page.drawn = false;
        let variants: Vec<(String, String, Option<String>)> = self
            .registry
            .all()
            .flat_map(|f| f.variants().into_iter().map(move |(l, e)| (l, f.kind().to_string(), e)))
            .collect();
        let mut requests = Vec::new();
        let mut adds = Vec::new();
        egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| {
            if self.dock.iter_all_tabs().count() == 0 {
                ui.centered_and_justified(|ui| {
                    if ui.button("No views open — click to open a file view").clicked() {
                        self.dock = DockState::new(vec![]);
                        let home = fsutil::home_dir();
                        if let Some(t) = self.make_tab("files", &home, None) {
                            self.dock = DockState::new(vec![t]);
                        }
                    }
                });
                return;
            }
            let mut style = egui_dock::Style::from_egui(ui.style().as_ref());
            style.tab_bar.height = 28.0;
            let folder_peers = folder_peers(&self.dock);
            let shells = self.shells.clone().unwrap_or_default();
            let mut viewer = Viewer {
                folder_peers: &folder_peers,
                shortcuts: &mut self.shortcuts,
                config: &mut self.config,
                settings: &mut self.settings_page,
                settings_requests: &mut settings_requests,
                shells: &shells,
                last_dir: &self.last_dir,
                requests: &mut requests,
                adds: &mut adds,
                variants: &variants,
                active,
            };
            DockArea::new(&mut self.dock)
                .style(style)
                .show_add_buttons(true)
                .show_add_popup(true)
                .show_leaf_collapse_buttons(false)
                .show_leaf_close_all_buttons(false)
                .show_inside(ui, &mut viewer);

            // Thin accent frame around the active view when there are several panes.
            if self.dock.main_surface().num_tabs() > 1
                && let Some((rect, _)) = self.dock.find_active_focused()
            {
                ui.painter()
                    .rect_stroke(rect, 0.0, (1.0, ui.visuals().selection.bg_fill), egui::StrokeKind::Inside);
            }
        });
        self.process(requests, adds);
        if !self.settings_page.drawn {
            self.settings_page.shortcut_editor.cancel_capture(); // page not visible
        }
        for r in settings_requests {
            match r {
                settings_page::Request::ApplyTheme(t) => apply_theme(&ctx, t),
                settings_page::Request::CleanMeta(dir) => self.start_clean(dir),
                settings_page::Request::TagTool(k) => self.open_tag_tool(k),
                settings_page::Request::OpenSettingsFolder => {
                    self.save_if_changed();
                    if let Some(dir) = Config::file().and_then(|f| f.parent().map(Path::to_path_buf)) {
                        self.open_tab_at("files", &dir, None);
                    }
                }
            }
        }
        self.clean_dialog(&ctx);
        self.tag_tool_dialog(&ctx);
        crate::jobs::window(&ctx);
        if let Some(msg) = fsutil::take_reports().pop() {
            self.status = Some((msg, Instant::now()));
        }

        if self.last_save_check.elapsed() > Duration::from_secs(5) {
            self.last_save_check = Instant::now();
            self.save_if_changed();
            if self.shortcuts.reload_if_changed() {
                self.status = Some(("Keyboard shortcuts reloaded from shortcuts.json".into(), Instant::now()));
            }
        }
    }

    fn on_exit(&mut self) {
        self.save_if_changed();
    }
}

fn setup_style(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
    let fdir = Path::new(&windir).join("Fonts");
    let mut load = |key: &str, files: &[&str], family: egui::FontFamily, front: bool| {
        for f in files {
            if let Ok(bytes) = std::fs::read(fdir.join(f)) {
                fonts.font_data.insert(key.into(), Arc::new(egui::FontData::from_owned(bytes)));
                let fam = fonts.families.entry(family.clone()).or_default();
                if front {
                    fam.insert(0, key.into());
                } else {
                    fam.push(key.into());
                }
                return;
            }
        }
    };
    load("ui", &["segoeui.ttf"], egui::FontFamily::Proportional, true);
    load("mono", &["CascadiaMono.ttf", "consola.ttf"], egui::FontFamily::Monospace, true);
    // Fallbacks for symbols / box drawing / CJK in names.
    load("sym", &["seguisym.ttf"], egui::FontFamily::Proportional, false);
    load("sym", &["seguisym.ttf"], egui::FontFamily::Monospace, false);
    load(
        "cjk",
        &["YuGothR.ttc", "msyh.ttc", "malgun.ttf"],
        egui::FontFamily::Proportional,
        false,
    );
    ctx.set_fonts(fonts);

    ctx.global_style_mut(|s| {
        s.spacing.item_spacing = egui::vec2(6.0, 3.0);
        s.spacing.button_padding = egui::vec2(6.0, 2.0);
        s.interaction.tooltip_delay = 0.4;
    });
}

/// Every linked folder view as (tab id, link group, folder), the ones that are
/// the shown tab of their pane first (those are the obvious copy/move targets).
fn folder_peers(dock: &DockState<Tab>) -> Vec<(u64, u8, PathBuf)> {
    let mut v: Vec<(bool, u64, u8, PathBuf)> = Vec::new();
    for (_, leaf) in dock.iter_leaves() {
        for (i, t) in leaf.tabs.iter().enumerate() {
            if let (Some(g), "files", Some(dir)) = (t.link, t.view.kind(), t.view.current_dir()) {
                v.push((i == leaf.active.0, t.id, g, dir));
            }
        }
    }
    v.sort_by_key(|(shown, ..)| !*shown);
    v.into_iter().map(|(_, id, g, d)| (id, g, d)).collect()
}

/// The window/taskbar icon: white folder on black for dark mode, inverted for light.
pub fn app_icon(dark: bool) -> Arc<egui::IconData> {
    let png: &[u8] = if dark {
        include_bytes!("../assets/icon_dark.png")
    } else {
        include_bytes!("../assets/icon_light.png")
    };
    Arc::new(eframe::icon_data::from_png_bytes(png).expect("bundled icon is a valid PNG"))
}

fn apply_theme(ctx: &egui::Context, t: Theme) {
    ctx.set_theme(match t {
        Theme::System => egui::ThemePreference::System,
        Theme::Dark => egui::ThemePreference::Dark,
        Theme::Light => egui::ThemePreference::Light,
    });
}
