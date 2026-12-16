//! The classic file list.
//!
//! * Listing happens on a worker thread; the UI never blocks on the disk.
//! * A non-recursive OS watcher (ReadDirectoryChangesW) marks the view dirty
//!   on any outside change; reloads are debounced and keep the selection.
//! * If the current folder vanishes, the view walks up to the nearest
//!   existing parent instead of breaking.

use crate::fsutil::{self, Entry};
use crate::plugin::{LinkEvent, Placement, View, ViewCtx, ViewFactory, ViewInit};
use crate::shortcuts::{Action, Shortcuts};
use crossbeam_channel::{Receiver, unbounded};
use eframe::egui::{self, Key, Modifiers, RichText, Sense};
use egui_extras::{Column, TableBuilder};
use notify::{RecursiveMode, Watcher};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum SortKey {
    Name,
    Size,
    Modified,
    Type,
}

struct ListResult {
    generation: u64,
    path: PathBuf,
    result: std::io::Result<Vec<Entry>>,
}

pub struct FilesView {
    ctx: egui::Context,
    path: PathBuf,
    entries: Vec<Entry>,
    /// Indices into `entries` after hidden/filter rules, in display order.
    visible: Vec<usize>,
    selected: HashSet<String>,
    cursor: Option<usize>,
    anchor: Option<usize>,
    sort: SortKey,
    sort_desc: bool,
    history: Vec<PathBuf>,
    hist_pos: usize,
    generation: u64,
    loading: Option<Receiver<ListResult>>,
    error: Option<String>,
    watcher: Option<notify::RecommendedWatcher>,
    dirty: Arc<AtomicBool>,
    last_reload: Instant,
    address_edit: Option<String>,
    filter: String,
    rename: Option<(String, String, bool)>, // (original, edited, focus requested)
    scroll_to: Option<usize>,
    type_ahead: (String, Instant),
    show_hidden: bool,
    /// Events/visits produced outside of `ui()` (no ctx there); flushed in `ui()`.
    outbox: Vec<LinkEvent>,
    pending_visit: Option<PathBuf>,
    pending_status: Option<String>,
    status_rx: Option<Receiver<String>>,
    /// Select this name once the next listing arrives (e.g. after "new folder").
    select_after_load: Option<(String, bool)>,
}

impl FilesView {
    pub fn new(ctx: egui::Context, path: PathBuf) -> Self {
        let mut v = Self {
            ctx,
            path: PathBuf::new(),
            entries: Vec::new(),
            visible: Vec::new(),
            selected: HashSet::new(),
            cursor: None,
            anchor: None,
            sort: SortKey::Name,
            sort_desc: false,
            history: Vec::new(),
            hist_pos: 0,
            generation: 0,
            loading: None,
            error: None,
            watcher: None,
            dirty: Arc::new(AtomicBool::new(false)),
            last_reload: Instant::now(),
            address_edit: None,
            filter: String::new(),
            rename: None,
            scroll_to: None,
            type_ahead: (String::new(), Instant::now()),
            show_hidden: false,
            outbox: Vec::new(),
            pending_visit: None,
            pending_status: None,
            status_rx: None,
            select_after_load: None,
        };
        v.go(fsutil::nearest_existing(&path), true, true);
        v
    }

    /// Navigate. `user` = initiated here (so it's broadcast to linked views).
    fn go(&mut self, path: PathBuf, push_history: bool, user: bool) {
        let path = if path.is_dir() { path } else { fsutil::nearest_existing(&path) };
        let same = fsutil::same_path(&path, &self.path);
        if !same {
            // Coming back up: pre-select the folder we came from.
            if let Some(child) = self.path.strip_prefix(&path).ok().and_then(|r| r.components().next()) {
                self.select_after_load = Some((child.as_os_str().to_string_lossy().into_owned(), false));
            }
            self.selected.clear();
            self.cursor = None;
            self.anchor = None;
            self.filter.clear();
            self.rename = None;
        }
        if push_history && !same {
            self.history.truncate(self.hist_pos + 1);
            self.history.push(path.clone());
            self.hist_pos = self.history.len() - 1;
        }
        self.path = path;
        self.watch();
        self.reload();
        if !same {
            self.pending_visit = Some(self.path.clone());
            if user {
                self.outbox.push(LinkEvent::Navigate(self.path.clone()));
            }
        }
    }

    fn watch(&mut self) {
        let dirty = self.dirty.clone();
        let ctx = self.ctx.clone();
        self.watcher = None; // drop the old one first (releases its handle)
        let w = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if res.is_ok() {
                dirty.store(true, Ordering::Relaxed);
                ctx.request_repaint_after(Duration::from_millis(60));
            }
        });
        if let Ok(mut w) = w
            && w.watch(&self.path, RecursiveMode::NonRecursive).is_ok()
        {
            self.watcher = Some(w);
        }
    }

    fn reload(&mut self) {
        self.generation += 1;
        self.last_reload = Instant::now();
        let (tx, rx) = unbounded();
        let generation = self.generation;
        let path = self.path.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let result = fsutil::list_dir(&path);
            let _ = tx.send(ListResult { generation, path, result });
            ctx.request_repaint();
        });
        self.loading = Some(rx);
    }

    fn poll_loading(&mut self) {
        let Some(rx) = &self.loading else { return };
        let Ok(res) = rx.try_recv() else { return };
        self.loading = None;
        if res.generation != self.generation {
            return;
        }
        match res.result {
            Ok(entries) => {
                self.error = None;
                let cursor_name = self.cursor.and_then(|c| self.visible.get(c)).map(|&i| self.entries[i].name.clone());
                self.entries = entries;
                self.sort_entries();
                self.rebuild_visible();
                // Keep selection across refresh; drop names that no longer exist.
                let names: HashSet<&str> = self.entries.iter().map(|e| e.name.as_str()).collect();
                self.selected.retain(|n| names.contains(n.as_str()));
                if let Some((name, rename)) = self.select_after_load.take() {
                    if let Some(pos) = self.visible_pos(&name) {
                        self.selected = HashSet::from([name.clone()]);
                        self.cursor = Some(pos);
                        self.anchor = Some(pos);
                        self.scroll_to = Some(pos);
                        if rename {
                            self.rename = Some((name.clone(), name, false));
                        }
                    }
                } else {
                    self.cursor = cursor_name.and_then(|n| self.visible_pos(&n));
                }
            }
            Err(e) => {
                if !res.path.is_dir() {
                    // Deleted / renamed / unplugged from outside: recover.
                    let up = fsutil::nearest_existing(&res.path);
                    self.pending_status = Some(format!("{} no longer exists — moved to {}", res.path.display(), up.display()));
                    self.go(up, true, true);
                } else {
                    self.error = Some(e.to_string());
                    self.entries.clear();
                    self.visible.clear();
                }
            }
        }
    }

    fn visible_pos(&self, name: &str) -> Option<usize> {
        self.visible.iter().position(|&i| self.entries[i].name == name)
    }

    fn sort_entries(&mut self) {
        let key = self.sort;
        let desc = self.sort_desc;
        self.entries.sort_by(|a, b| {
            let dirs = b.is_dir.cmp(&a.is_dir);
            if dirs != std::cmp::Ordering::Equal {
                return dirs;
            }
            let o = match key {
                SortKey::Name => fsutil::natural_cmp(&a.lower, &b.lower),
                SortKey::Size => a.size.cmp(&b.size),
                SortKey::Modified => a.modified.cmp(&b.modified),
                SortKey::Type => a.ext.cmp(&b.ext).then_with(|| fsutil::natural_cmp(&a.lower, &b.lower)),
            };
            if desc { o.reverse() } else { o }
        });
    }

    fn rebuild_visible(&mut self) {
        let f = self.filter.to_lowercase();
        let terms: Vec<&str> = f.split_whitespace().collect();
        self.visible = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| self.show_hidden || !e.hidden)
            .filter(|(_, e)| terms.iter().all(|t| e.lower.contains(t)))
            .map(|(i, _)| i)
            .collect();
        if let Some(c) = self.cursor
            && c >= self.visible.len()
        {
            self.cursor = self.visible.len().checked_sub(1);
        }
    }

    fn entry_at(&self, pos: usize) -> Option<&Entry> {
        self.visible.get(pos).map(|&i| &self.entries[i])
    }

    fn selected_paths(&self) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = self
            .visible
            .iter()
            .map(|&i| &self.entries[i])
            .filter(|e| self.selected.contains(&e.name))
            .map(|e| self.path.join(&e.name))
            .collect();
        if v.is_empty()
            && let Some(e) = self.cursor.and_then(|c| self.entry_at(c))
        {
            v.push(self.path.join(&e.name));
        }
        v
    }

    fn set_cursor(&mut self, pos: usize, extend: bool, toggle: bool) {
        if self.visible.is_empty() {
            return;
        }
        let pos = pos.min(self.visible.len() - 1);
        if extend {
            let a = self.anchor.unwrap_or(pos);
            let (lo, hi) = (a.min(pos), a.max(pos));
            self.selected = (lo..=hi).filter_map(|p| self.entry_at(p)).map(|e| e.name.clone()).collect();
        } else if toggle {
            let name = self.entry_at(pos).unwrap().name.clone();
            if !self.selected.remove(&name) {
                self.selected.insert(name);
            }
            self.anchor = Some(pos);
        } else {
            self.selected = HashSet::from([self.entry_at(pos).unwrap().name.clone()]);
            self.anchor = Some(pos);
        }
        self.cursor = Some(pos);
        self.scroll_to = Some(pos);
        let p = self.entry_at(pos).map(|e| self.path.join(&e.name));
        self.outbox.push(LinkEvent::Select(p));
    }

    fn open(&mut self, pos: usize) {
        let Some(e) = self.entry_at(pos) else { return };
        let p = self.path.join(&e.name);
        if e.is_dir {
            self.go(p, true, true);
        } else {
            fsutil::shell_open(&p, &self.ctx);
        }
    }

    fn up(&mut self) {
        if let Some(parent) = self.path.parent().map(Path::to_path_buf) {
            self.go(parent, true, true);
        }
    }

    fn back(&mut self) {
        if self.hist_pos > 0 {
            self.hist_pos -= 1;
            let p = self.history[self.hist_pos].clone();
            self.go(p, false, true);
        }
    }

    fn forward(&mut self) {
        if self.hist_pos + 1 < self.history.len() {
            self.hist_pos += 1;
            let p = self.history[self.hist_pos].clone();
            self.go(p, false, true);
        }
    }

    fn start_status_job(&mut self) -> impl FnOnce(String) + Send + 'static {
        let (tx, rx) = unbounded();
        self.status_rx = Some(rx);
        let ctx = self.ctx.clone();
        move |msg: String| {
            let _ = tx.send(msg);
            ctx.request_repaint();
        }
    }

    fn copy_selection(&mut self, cut: bool) {
        let paths = self.selected_paths();
        if paths.is_empty() {
            return;
        }
        let text = paths.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>().join("\n");
        self.ctx.copy_text(text);
        let n = paths.len();
        *fsutil::clipboard().lock().unwrap() = Some(fsutil::FileClip { paths, cut });
        self.pending_status = Some(format!("{} {n} item(s)", if cut { "Cut" } else { "Copied" }));
    }

    /// Paste the app clipboard; if the system clipboard holds paths from
    /// elsewhere (e.g. "Copy as path"), paste those.
    fn paste(&mut self, system_text: Option<&str>) {
        let mut clip = fsutil::clipboard().lock().unwrap().clone();
        if let Some(t) = system_text {
            let ours = clip
                .as_ref()
                .map(|c| c.paths.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>().join("\n"));
            if ours.as_deref() != Some(t.trim()) {
                let paths: Vec<PathBuf> = t
                    .lines()
                    .map(|l| PathBuf::from(l.trim().trim_matches('"')))
                    .filter(|p| p.is_absolute() && p.exists())
                    .collect();
                clip = if paths.is_empty() {
                    None
                } else {
                    Some(fsutil::FileClip { paths, cut: false })
                };
            }
        }
        let Some(clip) = clip else { return };
        if clip.cut {
            *fsutil::clipboard().lock().unwrap() = None;
        }
        let done = self.start_status_job();
        fsutil::paste_into(clip.paths, self.path.clone(), clip.cut, done);
    }

    fn delete_selection(&mut self) {
        let paths = self.selected_paths();
        if paths.is_empty() {
            return;
        }
        let done = self.start_status_job();
        fsutil::trash_paths(paths, done);
    }

    fn new_folder(&mut self) {
        let p = fsutil::unique_new_folder(&self.path);
        match std::fs::create_dir(&p) {
            Ok(()) => {
                let name = p.file_name().unwrap().to_string_lossy().into_owned();
                self.select_after_load = Some((name, true));
                self.reload();
            }
            Err(e) => self.pending_status = Some(format!("New folder failed: {e}")),
        }
    }

    fn commit_rename(&mut self) {
        let Some((orig, new, _)) = self.rename.take() else { return };
        let new = new.trim().to_string();
        if new.is_empty() || new == orig {
            return;
        }
        let from = self.path.join(&orig);
        let to = self.path.join(&new);
        match std::fs::rename(&from, &to) {
            Ok(()) => {
                self.select_after_load = Some((new, false));
                self.reload();
            }
            Err(e) => self.pending_status = Some(format!("Rename failed: {e}")),
        }
    }

    fn handle_keys(&mut self, ui: &egui::Ui, page: usize, sc: &Shortcuts) {
        let events = ui.input(|i| i.events.clone());
        let n = self.visible.len();
        for ev in events {
            match ev {
                egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers: m,
                    ..
                } => {
                    let cur = self.cursor;
                    // User-configurable actions first (shortcuts.json) ...
                    if let Some(action) = sc.action_for(key, m, false) {
                        match action {
                            Action::Open => {
                                if let Some(c) = cur {
                                    self.open(c)
                                }
                            }
                            Action::Back => self.back(),
                            Action::Forward => self.forward(),
                            Action::Up => self.up(),
                            Action::Refresh => self.reload(),
                            Action::Rename => {
                                if let Some(e) = cur.and_then(|c| self.entry_at(c)) {
                                    self.rename = Some((e.name.clone(), e.name.clone(), false));
                                }
                            }
                            Action::Delete => self.delete_selection(),
                            Action::SelectAll => {
                                self.selected = self.visible.iter().map(|&i| self.entries[i].name.clone()).collect();
                            }
                            Action::EditPath => self.address_edit = Some(self.path.to_string_lossy().into_owned()),
                            Action::NewFolder => self.new_folder(),
                            _ => {}
                        }
                        continue;
                    }
                    // ... then fixed list navigation (Shift extends the selection).
                    if m.ctrl || m.alt {
                        continue;
                    }
                    let ext = m.shift;
                    match key {
                        Key::ArrowDown => self.set_cursor(cur.map_or(0, |c| c + 1), ext, false),
                        Key::ArrowUp => self.set_cursor(cur.map_or(0, |c| c.saturating_sub(1)), ext, false),
                        Key::PageDown => self.set_cursor(cur.map_or(0, |c| c + page), ext, false),
                        Key::PageUp => self.set_cursor(cur.map_or(0, |c| c.saturating_sub(page)), ext, false),
                        Key::Home => self.set_cursor(0, ext, false),
                        Key::End if n > 0 => self.set_cursor(n - 1, ext, false),
                        Key::Escape => {
                            if !self.filter.is_empty() {
                                self.filter.clear();
                                self.rebuild_visible();
                            } else {
                                self.selected.clear();
                            }
                        }
                        _ => {}
                    }
                }
                egui::Event::Copy => self.copy_selection(false),
                egui::Event::Cut => self.copy_selection(true),
                egui::Event::Paste(t) => self.paste(Some(&t)),
                egui::Event::Text(t) => {
                    // Type-ahead: jump to the next entry starting with the typed prefix.
                    if self.type_ahead.1.elapsed() > Duration::from_millis(900) {
                        self.type_ahead.0.clear();
                    }
                    self.type_ahead.0.push_str(&t.to_lowercase());
                    self.type_ahead.1 = Instant::now();
                    let prefix = self.type_ahead.0.clone();
                    let start = if prefix.chars().count() == 1 {
                        self.cursor.map_or(0, |c| c + 1)
                    } else {
                        self.cursor.unwrap_or(0)
                    };
                    let found = (0..n)
                        .map(|k| (start + k) % n.max(1))
                        .find(|&p| self.entry_at(p).is_some_and(|e| e.lower.starts_with(&prefix)));
                    if let Some(p) = found {
                        self.set_cursor(p, false, false);
                    }
                }
                _ => {}
            }
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui, cx: &mut ViewCtx<'_>) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            if ui
                .add_enabled(self.hist_pos > 0, egui::Button::new("⏴").frame(false))
                .on_hover_text(with_hint("Back", cx.shortcuts, Action::Back))
                .clicked()
            {
                self.back();
            }
            if ui
                .add_enabled(self.hist_pos + 1 < self.history.len(), egui::Button::new("⏵").frame(false))
                .on_hover_text(with_hint("Forward", cx.shortcuts, Action::Forward))
                .clicked()
            {
                self.forward();
            }
            if ui
                .add_enabled(self.path.parent().is_some(), egui::Button::new("⏶").frame(false))
                .on_hover_text(with_hint("Parent folder", cx.shortcuts, Action::Up))
                .clicked()
            {
                self.up();
            }
            if ui
                .add(egui::Button::new("⟳").frame(false))
                .on_hover_text(with_hint("Refresh", cx.shortcuts, Action::Refresh))
                .clicked()
            {
                self.reload();
            }
            let fav = cx.config.is_favorite(&self.path);
            let star = if fav {
                RichText::new("★").color(egui::Color32::from_rgb(240, 200, 70))
            } else {
                RichText::new("☆")
            };
            if ui
                .add(egui::Button::new(star).frame(false))
                .on_hover_text("Toggle favorite")
                .clicked()
            {
                cx.toggle_favorite(&self.path.clone());
            }

            // Right side first so the address bar can take the remaining width.
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                cx.link_button(ui);
                let fr = ui.add(
                    egui::TextEdit::singleline(&mut self.filter)
                        .hint_text("🔍 Filter")
                        .desired_width(110.0),
                );
                if fr.changed() {
                    self.rebuild_visible();
                    self.cursor = if self.visible.is_empty() { None } else { Some(0) };
                }
                self.address_bar(ui);
            });
        });
    }

    fn address_bar(&mut self, ui: &mut egui::Ui) {
        let w = ui.available_width();
        if let Some(text) = &mut self.address_edit {
            let r = ui.add(egui::TextEdit::singleline(text).desired_width(w));
            if !r.has_focus() && !r.lost_focus() {
                r.request_focus();
            }
            if r.lost_focus() {
                let enter = ui.input(|i| i.key_pressed(Key::Enter));
                let target = fsutil::expand_input(text);
                self.address_edit = None;
                if enter {
                    if target.is_dir() {
                        self.go(target, true, true);
                    } else if target.is_file() {
                        fsutil::shell_open(&target, &self.ctx);
                    } else {
                        self.pending_status = Some(format!("Not found: {}", target.display()));
                    }
                }
            }
            return;
        }
        // Breadcrumbs; clicking the empty area switches to text editing.
        let frame = egui::Frame::new()
            .fill(ui.visuals().extreme_bg_color)
            .corner_radius(3.0)
            .inner_margin(egui::Margin::symmetric(4, 1));
        let resp = frame
            .show(ui, |ui| {
                ui.set_width(w - 10.0);
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    let comps: Vec<PathBuf> = self
                        .path
                        .ancestors()
                        .map(Path::to_path_buf)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect();
                    let mut nav = None;
                    let skip = comps.len().saturating_sub(6);
                    if skip > 0 {
                        ui.label("… ›");
                    }
                    for p in comps.iter().skip(skip) {
                        let name = p
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| p.to_string_lossy().trim_end_matches('\\').to_string());
                        if ui.add(egui::Button::new(name).frame(false)).clicked() {
                            nav = Some(p.clone());
                        }
                        ui.label(RichText::new(" › ").weak());
                    }
                    if let Some(p) = nav {
                        self.go(p, true, true);
                    }
                    ui.allocate_response(ui.available_size(), Sense::click())
                })
                .inner
            })
            .inner;
        if resp.clicked() {
            self.address_edit = Some(self.path.to_string_lossy().into_owned());
        }
    }

    fn table(&mut self, ui: &mut egui::Ui, cx: &mut ViewCtx<'_>, height: f32) -> Option<usize> {
        let sc = cx.shortcuts;
        let row_h = 22.0;
        let mut clicked: Option<(usize, Modifiers)> = None;
        let mut double: Option<usize> = None;
        let mut ctx_action: Option<(usize, CtxAction)> = None;
        let mut sort_click: Option<SortKey> = None;
        let scroll_to = self.scroll_to.take();
        let weak = ui.visuals().weak_text_color();

        let mut tb = TableBuilder::new(ui)
            .id_salt("files_table")
            .striped(true)
            .resizable(true)
            .sense(Sense::click())
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .min_scrolled_height(0.0)
            .max_scroll_height(height)
            .column(Column::remainder().at_least(120.0).clip(true))
            .column(Column::initial(80.0).at_least(40.0))
            .column(Column::initial(130.0).at_least(60.0))
            .column(Column::initial(60.0).at_least(30.0));
        if let Some(r) = scroll_to {
            tb = tb.scroll_to_row(r, None);
        }
        let arrow = |k: SortKey, s: &Self| {
            if s.sort == k {
                if s.sort_desc { " ⏷" } else { " ⏶" }
            } else {
                ""
            }
        };
        let headers = [
            (format!("Name{}", arrow(SortKey::Name, self)), SortKey::Name),
            (format!("Size{}", arrow(SortKey::Size, self)), SortKey::Size),
            (format!("Modified{}", arrow(SortKey::Modified, self)), SortKey::Modified),
            (format!("Type{}", arrow(SortKey::Type, self)), SortKey::Type),
        ];
        let rename_pos = self.rename.as_ref().and_then(|(o, _, _)| self.visible_pos(o));
        let mut rename_done: Option<bool> = None; // Some(true)=commit, Some(false)=cancel
        let mut page_rows = 20usize;

        tb.header(row_h, |mut h| {
            for (label, key) in &headers {
                h.col(|ui| {
                    if ui.add(egui::Button::new(RichText::new(label).strong()).frame(false)).clicked() {
                        sort_click = Some(*key);
                    }
                });
            }
        })
        .body(|body| {
            page_rows = (height / row_h) as usize;
            body.rows(row_h, self.visible.len(), |mut row| {
                let pos = row.index();
                let e = &self.entries[self.visible[pos]];
                let is_sel = self.selected.contains(&e.name);
                row.set_selected(is_sel);
                let dim = e.hidden;
                row.col(|ui| {
                    if rename_pos == Some(pos) {
                        let (_, text, focused) = self.rename.as_mut().unwrap();
                        let r = ui.add(egui::TextEdit::singleline(text).desired_width(f32::INFINITY));
                        if !*focused {
                            r.request_focus();
                            // Select the stem like Explorer does.
                            let stem_len = Path::new(text.as_str())
                                .file_stem()
                                .map(|s| s.to_string_lossy().chars().count())
                                .unwrap_or(0);
                            if let Some(mut st) = egui::TextEdit::load_state(ui.ctx(), r.id) {
                                let end = if e.is_dir { text.chars().count() } else { stem_len };
                                st.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                                    egui::text::CCursor::new(0),
                                    egui::text::CCursor::new(end),
                                )));
                                st.store(ui.ctx(), r.id);
                            }
                            *focused = true;
                        }
                        if r.lost_focus() {
                            rename_done = Some(!ui.input(|i| i.key_pressed(Key::Escape)));
                        }
                    } else {
                        let txt = format!("{}  {}", e.icon(), e.name);
                        let rt = if dim { RichText::new(txt).color(weak) } else { RichText::new(txt) };
                        ui.add(egui::Label::new(rt).truncate().selectable(false));
                    }
                });
                row.col(|ui| {
                    if !e.is_dir {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add(egui::Label::new(RichText::new(fsutil::format_size(e.size)).color(weak)).selectable(false));
                        });
                    }
                });
                row.col(|ui| {
                    ui.add(egui::Label::new(RichText::new(fsutil::format_time(e.modified)).color(weak)).selectable(false));
                });
                row.col(|ui| {
                    let t = if e.is_dir { "Folder".to_string() } else { e.ext.to_uppercase() };
                    ui.add(egui::Label::new(RichText::new(t).color(weak)).selectable(false).truncate());
                });
                let resp = row.response();
                if resp.double_clicked() {
                    double = Some(pos);
                } else if resp.clicked() {
                    clicked = Some((pos, resp.ctx.input(|i| i.modifiers)));
                }
                if resp.secondary_clicked() && !is_sel {
                    clicked = Some((pos, Modifiers::NONE));
                }
                resp.context_menu(|ui| {
                    if let Some(a) = item_menu(ui, e.is_dir, sc) {
                        ctx_action = Some((pos, a));
                        ui.close();
                    }
                });
            });
        });

        if let Some(k) = sort_click {
            if self.sort == k {
                self.sort_desc = !self.sort_desc;
            } else {
                self.sort = k;
                self.sort_desc = false;
            }
            self.sort_entries();
            self.rebuild_visible();
        }
        match rename_done {
            Some(true) => self.commit_rename(),
            Some(false) => self.rename = None,
            None => {}
        }
        if let Some((pos, m)) = clicked {
            self.set_cursor(pos, m.shift, m.command);
        }
        if let Some(pos) = double {
            self.open(pos);
        }
        if let Some((pos, a)) = ctx_action {
            self.run_action(pos, a, cx);
        }
        Some(page_rows.max(1))
    }

    fn run_action(&mut self, pos: usize, a: CtxAction, cx: &mut ViewCtx<'_>) {
        let Some(e) = self.entry_at(pos).cloned() else { return };
        let p = self.path.join(&e.name);
        let dir = if e.is_dir { p.clone() } else { self.path.clone() };
        match a {
            CtxAction::Open => self.open(pos),
            CtxAction::OpenNewTab => cx.open_view("files", &dir, None, Placement::Tab),
            CtxAction::OpenBeside => cx.open_view("files", &dir, None, Placement::SplitRight),
            CtxAction::Terminal => cx.open_view("terminal", &dir, None, Placement::SplitBelow),
            CtxAction::Preview => {
                cx.open_linked_view("preview", &dir, Some(p.to_string_lossy().into_owned()), Placement::SplitRight);
            }
            CtxAction::SearchHere => cx.open_view("search", &dir, None, Placement::Tab),
            CtxAction::CopyPath => {
                let paths = self.selected_paths();
                self.ctx
                    .copy_text(paths.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>().join("\n"));
            }
            CtxAction::Copy => self.copy_selection(false),
            CtxAction::Cut => self.copy_selection(true),
            CtxAction::Rename => self.rename = Some((e.name.clone(), e.name.clone(), false)),
            CtxAction::Delete => self.delete_selection(),
            CtxAction::Favorite => cx.toggle_favorite(&dir),
            CtxAction::Reveal => {
                let _ = std::process::Command::new("explorer")
                    .arg(format!("/select,{}", p.display()))
                    .spawn();
            }
        }
    }
}

#[derive(Clone, Copy)]
enum CtxAction {
    Open,
    OpenNewTab,
    OpenBeside,
    Terminal,
    Preview,
    SearchHere,
    CopyPath,
    Copy,
    Cut,
    Rename,
    Delete,
    Favorite,
    Reveal,
}

fn item_menu(ui: &mut egui::Ui, is_dir: bool, sc: &Shortcuts) -> Option<CtxAction> {
    let mut items: Vec<Option<(&str, String, CtxAction)>> = vec![Some(("Open", String::new(), CtxAction::Open))];
    if is_dir {
        items.push(Some(("Open in new tab", String::new(), CtxAction::OpenNewTab)));
        items.push(Some(("Open beside", String::new(), CtxAction::OpenBeside)));
        items.push(Some(("Add/remove favorite", String::new(), CtxAction::Favorite)));
    }
    items.extend([
        Some(("Preview (linked)", String::new(), CtxAction::Preview)),
        Some(("Terminal here", String::new(), CtxAction::Terminal)),
        Some(("Search here", String::new(), CtxAction::SearchHere)),
        None,
        Some(("Copy", "Ctrl+C".to_string(), CtxAction::Copy)),
        Some(("Cut", "Ctrl+X".to_string(), CtxAction::Cut)),
        Some(("Copy path", String::new(), CtxAction::CopyPath)),
        Some(("Rename", sc.hint(Action::Rename), CtxAction::Rename)),
        Some(("Delete", sc.hint(Action::Delete), CtxAction::Delete)),
        None,
        Some(("Show in Explorer", String::new(), CtxAction::Reveal)),
    ]);
    let mut r = None;
    for item in items {
        match item {
            Some((label, hint, a)) => {
                if menu_item(ui, label, &hint).clicked() {
                    r = Some(a);
                }
            }
            None => {
                ui.separator();
            }
        }
    }
    r
}

impl View for FilesView {
    fn kind(&self) -> &'static str {
        "files"
    }

    fn title(&self) -> String {
        let name = self
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.to_string_lossy().into_owned());
        format!("📁 {name}")
    }

    fn ui(&mut self, ui: &mut egui::Ui, cx: &mut ViewCtx<'_>) {
        if self.show_hidden != cx.config.show_hidden {
            self.show_hidden = cx.config.show_hidden;
            self.rebuild_visible();
        }
        self.poll_loading();
        if let Some(rx) = &self.status_rx
            && let Ok(msg) = rx.try_recv()
        {
            self.pending_status = Some(msg);
            self.status_rx = None;
            self.reload();
        }
        // Debounced reload on outside changes.
        if self.dirty.load(Ordering::Relaxed) {
            if self.last_reload.elapsed() > Duration::from_millis(120) && self.loading.is_none() {
                self.dirty.store(false, Ordering::Relaxed);
                self.reload();
            } else {
                ui.ctx().request_repaint_after(Duration::from_millis(120));
            }
        }

        self.toolbar(ui, cx);
        ui.add_space(2.0);

        // Background: context menu for the folder itself.
        let bg = ui.interact(ui.available_rect_before_wrap(), ui.scope_id().with("bg"), Sense::click());
        let mut bg_action = None;
        let sc = cx.shortcuts;
        bg.context_menu(|ui| {
            if menu_item(ui, "New folder", &sc.hint(Action::NewFolder)).clicked() {
                bg_action = Some(0);
                ui.close();
            }
            let has_clip = fsutil::clipboard().lock().unwrap().is_some();
            if ui
                .add_enabled(has_clip, egui::Button::new("Paste").shortcut_text("Ctrl+V"))
                .clicked()
            {
                bg_action = Some(1);
                ui.close();
            }
            if ui.button("Terminal here").clicked() {
                bg_action = Some(2);
                ui.close();
            }
            if ui.button("Search here").clicked() {
                bg_action = Some(3);
                ui.close();
            }
            if menu_item(ui, "Refresh", &sc.hint(Action::Refresh)).clicked() {
                bg_action = Some(4);
                ui.close();
            }
            if ui.button("Copy folder path").clicked() {
                bg_action = Some(5);
                ui.close();
            }
        });
        let dir = self.path.clone();
        match bg_action {
            Some(0) => self.new_folder(),
            Some(1) => self.paste(None),
            Some(2) => cx.open_view("terminal", &dir, None, Placement::SplitBelow),
            Some(3) => cx.open_view("search", &dir, None, Placement::Tab),
            Some(4) => self.reload(),
            Some(5) => self.ctx.copy_text(dir.to_string_lossy().into_owned()),
            _ => {}
        }

        let status_h = 20.0;
        let table_h = (ui.available_height() - status_h - 4.0).max(40.0);
        let page = if let Some(err) = self.error.clone() {
            ui.allocate_ui(egui::vec2(ui.available_width(), table_h), |ui| {
                ui.centered_and_justified(|ui| ui.colored_label(ui.visuals().error_fg_color, format!("⚠ {err}")));
            });
            10
        } else {
            self.table(ui, cx, table_h).unwrap_or(10)
        };

        // Keyboard only when this view is active and nobody else has focus.
        let nobody_focused = ui.memory(|m| m.focused().is_none());
        if cx.is_active && nobody_focused && self.rename.is_none() && self.address_edit.is_none() {
            self.handle_keys(ui, page, cx.shortcuts);
        }

        // Status bar.
        ui.horizontal(|ui| {
            let sel = self.selected.len();
            let total_sel: u64 = self
                .entries
                .iter()
                .filter(|e| self.selected.contains(&e.name))
                .map(|e| e.size)
                .sum();
            let mut s = format!("{} items", self.visible.len());
            if self.visible.len() != self.entries.len() {
                s += &format!(" ({} hidden/filtered)", self.entries.len() - self.visible.len());
            }
            if sel > 0 {
                s += &format!(" · {sel} selected ({})", fsutil::format_size(total_sel));
            }
            if self.loading.is_some() {
                s += " · loading…";
            }
            ui.label(RichText::new(s).small().weak());
        });

        // Flush deferred requests.
        for ev in self.outbox.drain(..) {
            cx.emit(ev);
        }
        if let Some(p) = self.pending_visit.take() {
            cx.visited(&p);
        }
        if let Some(s) = self.pending_status.take() {
            cx.status(s);
        }
    }

    fn on_link(&mut self, ev: &LinkEvent) {
        match ev {
            LinkEvent::Navigate(p) => {
                if !fsutil::same_path(p, &self.path) && p.is_dir() {
                    self.go(p.clone(), true, false);
                }
            }
            LinkEvent::Select(Some(p)) => {
                // A linked search/preview selected something: reveal it here.
                if let Some(parent) = p.parent() {
                    let name = p.file_name().map(|n| n.to_string_lossy().into_owned());
                    if !fsutil::same_path(parent, &self.path) {
                        self.go(parent.to_path_buf(), true, false);
                    }
                    if let Some(name) = name {
                        if let Some(pos) = self.visible_pos(&name) {
                            self.selected = HashSet::from([name]);
                            self.cursor = Some(pos);
                            self.scroll_to = Some(pos);
                        } else {
                            self.select_after_load = Some((name, false));
                        }
                    }
                }
            }
            LinkEvent::Select(None) => {}
        }
    }

    fn navigate(&mut self, path: &Path) -> bool {
        self.go(path.to_path_buf(), true, true);
        true
    }

    fn current_dir(&self) -> Option<PathBuf> {
        Some(self.path.clone())
    }

    fn save_state(&self) -> serde_json::Value {
        serde_json::json!({ "path": self.path, "sort": self.sort, "desc": self.sort_desc })
    }
}

pub struct FilesFactory;

impl ViewFactory for FilesFactory {
    fn kind(&self) -> &'static str {
        "files"
    }
    fn display_name(&self) -> String {
        "Files".into()
    }
    fn icon(&self) -> &'static str {
        "📁"
    }
    fn create(&self, init: ViewInit) -> Box<dyn View> {
        Box::new(FilesView::new(init.ctx, init.dir))
    }
    fn restore(&self, state: &serde_json::Value, init: ViewInit) -> Box<dyn View> {
        let path = state.get("path").and_then(|p| p.as_str()).map(PathBuf::from).unwrap_or(init.dir);
        let mut v = FilesView::new(init.ctx, path);
        if let Some(s) = state.get("sort").and_then(|s| serde_json::from_value(s.clone()).ok()) {
            v.sort = s;
        }
        v.sort_desc = state.get("desc").and_then(|d| d.as_bool()).unwrap_or(false);
        Box::new(v)
    }
}

fn with_hint(label: &str, sc: &Shortcuts, a: Action) -> String {
    match sc.hint(a) {
        h if h.is_empty() => label.to_string(),
        h => format!("{label} ({h})"),
    }
}

/// Menu entry with its (configurable) shortcut right-aligned.
fn menu_item(ui: &mut egui::Ui, label: &str, shortcut: &str) -> egui::Response {
    ui.add(egui::Button::new(label).shortcut_text(shortcut))
}
