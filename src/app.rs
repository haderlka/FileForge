//! Main window: toolbar, sidebar (favorites / recent / frequent / drives) and
//! the dock area holding all views (splits + tabs, drag & drop anywhere).

use crate::config::{Config, Theme, WindowState};
use crate::fsutil;
use crate::plugin::{AppRequest, EmptyView, LINK_GROUPS, Placement, Registry, View, ViewCtx, ViewInit, link_color, link_menu};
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
    drives: Arc<Mutex<Vec<PathBuf>>>,
    last_saved: String,
    last_save_check: Instant,
    shortcuts: Shortcuts,
    shortcut_editor: shortcuts::Editor,
    new_types_editor: crate::new_types_editor::Editor,
    /// Dark/light state last applied to the native title bar.
    title_bar_dark: Option<bool>,
}

impl FileForgeApp {
    pub fn new(cc: &eframe::CreationContext<'_>, config: Config) -> Self {
        setup_style(&cc.egui_ctx);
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
            shortcut_editor: shortcuts::Editor::default(),
            new_types_editor: Default::default(),
            title_bar_dark: None,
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
        if self.shortcut_editor.open {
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
                if let Some((s, t)) = &self.status
                    && t.elapsed() < Duration::from_secs(8)
                {
                    ui.separator();
                    ui.label(RichText::new(s).color(Color32::from_rgb(120, 190, 255)));
                }
            });
        });
    }

    /// The "FileForge ▾" menu: all settings. Changes apply immediately and are
    /// saved with the rest of the state.
    fn app_menu(&mut self, ui: &mut egui::Ui) {
        ui.set_min_width(240.0);
        let st = &mut self.config.settings;

        ui.label(RichText::new("Sidebar").weak());
        ui.checkbox(&mut st.show_sidebar, "Show sidebar");
        ui.add_enabled_ui(st.show_sidebar, |ui| {
            ui.checkbox(&mut st.show_favorites, "★ Favorites");
            ui.checkbox(&mut st.show_recent, "🕘 Recent folders");
            if st.show_recent {
                ui.add(egui::Slider::new(&mut st.recent_count, 3..=30).text("shown"));
            }
            ui.checkbox(&mut st.show_frequent, "📈 Frequent folders");
            if st.show_frequent {
                ui.add(egui::Slider::new(&mut st.frequent_count, 3..=30).text("shown"));
            }
            ui.checkbox(&mut st.show_this_pc, "💽 This PC (user folders, drives)");
        });

        ui.separator();
        ui.label(RichText::new("Files").weak());
        ui.checkbox(&mut self.config.show_hidden, "Show hidden & system files");

        ui.separator();
        ui.label(RichText::new("Appearance").weak());
        let before = st.theme;
        ui.horizontal(|ui| {
            ui.selectable_value(&mut st.theme, Theme::System, "System");
            ui.selectable_value(&mut st.theme, Theme::Dark, "Dark");
            ui.selectable_value(&mut st.theme, Theme::Light, "Light");
        });
        if st.theme != before {
            apply_theme(ui.ctx(), st.theme);
        }

        ui.separator();
        ui.label(RichText::new("Terminal").weak());
        let shells: Vec<(String, Option<String>)> = self.registry.get("terminal").map(|f| f.variants()).unwrap_or_default();
        let current = shells
            .iter()
            .find(|(_, id)| id.is_some() && *id == self.config.default_shell)
            .map(|(l, _)| l.clone())
            .unwrap_or_else(|| shells.first().map(|(l, _)| l.clone()).unwrap_or_default());
        egui::ComboBox::from_label("Default shell")
            .selected_text(current)
            .show_ui(ui, |ui| {
                for (label, id) in &shells {
                    ui.selectable_value(&mut self.config.default_shell, id.clone(), label);
                }
            });

        ui.separator();
        if ui.button("⌨ Keyboard shortcuts…").clicked() {
            self.shortcut_editor.open = true;
            ui.close();
        }
        if ui
            .button("📄 New file types…")
            .on_hover_text("Edit the file types under New ▸ in the right-click menu")
            .clicked()
        {
            self.new_types_editor.open = true;
            ui.close();
        }

        ui.separator();
        ui.label(RichText::new("Startup").weak());
        ui.checkbox(
            &mut self.config.settings.restore_session,
            "Reopen last session (views, tabs, folders)",
        );

        ui.separator();
        if ui.button("Clear recent & frequent history").clicked() {
            self.config.visits.clear();
            ui.close();
        }
        if ui
            .button("Open settings folder")
            .on_hover_text(Config::file().map(|f| f.display().to_string()).unwrap_or_default())
            .clicked()
        {
            self.save_if_changed();
            if let Some(dir) = Config::file().and_then(|f| f.parent().map(Path::to_path_buf)) {
                self.open_tab_at("files", &dir, None);
            }
            ui.close();
        }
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
                        for p in self.config.favorites.clone() {
                            let r = entry(ui, &p, "📁", &mut nav, &mut open_tab);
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
                            let label = d.to_string_lossy().trim_end_matches('\\').to_string();
                            if ui.add(egui::Button::new(format!("💽 {label}")).frame(false)).clicked() {
                                nav = Some(d.clone());
                            }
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
        if let Some(p) = forget {
            self.config.visits.remove(&p);
        }
    }
}

struct Viewer<'a> {
    config: &'a Config,
    shortcuts: &'a Shortcuts,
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
            config: self.config,
            shortcuts: self.shortcuts,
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
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // Keep the Windows title bar in step with the theme (also when
        // "System" follows a Windows dark/light switch). The first frame
        // runs before the window is shown, so there is no white flash.
        let dark = ui.visuals().dark_mode;
        if self.title_bar_dark != Some(dark) {
            self.title_bar_dark = Some(dark);
            fsutil::set_title_bar_dark(frame, dark);
            ctx.send_viewport_cmd(egui::ViewportCommand::Icon(Some(app_icon(dark))));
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
            let mut viewer = Viewer {
                folder_peers: &folder_peers,
                shortcuts: &self.shortcuts,
                config: &self.config,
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
        self.shortcut_editor.show(&ctx, &mut self.shortcuts);
        self.new_types_editor.show(&ctx, &mut self.config.settings.new_file_types);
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
