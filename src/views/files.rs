//! The classic file list.
//!
//! * Listing happens on a worker thread; the UI never blocks on the disk.
//! * A non-recursive OS watcher (ReadDirectoryChangesW) marks the view dirty
//!   on any outside change; reloads are debounced and keep the selection.
//! * If the current folder vanishes, the view walks up to the nearest
//!   existing parent instead of breaking.

use crate::config::{ColumnId, Columns, NewFileType};
use crate::fsutil::{self, Entry};
use crate::meta::{self, FolderMeta};
use crate::plugin::{FileDrag, LinkEvent, Placement, View, ViewCtx, ViewFactory, ViewInit};
use crate::shortcuts::{Action, Shortcuts};
use crate::{undo, zipfs};
use crossbeam_channel::{Receiver, unbounded};
use eframe::egui::{self, Key, Modifiers, RichText, Sense};
use egui_extras::{Column, TableBuilder};
use notify::{RecursiveMode, Watcher};
use std::collections::{HashMap, HashSet};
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
    /// If the folder can't be shown because it isn't there (any more): the
    /// nearest folder above it that is. Worked out on the worker thread,
    /// because checking can block on network paths.
    fallback: Option<PathBuf>,
    /// Only when tags are enabled: this folder's `.fileforge.json` and the own
    /// tags of each subfolder (stored inside that subfolder).
    tags: Option<TagLoad>,
}

/// A folder's metadata and the own tags of its subfolders (by name).
type TagLoad = (std::io::Result<FolderMeta>, HashMap<String, Vec<String>>);

/// The "Tags" dialog for the selected items.
struct TagEdit {
    /// (full path, is folder)
    items: Vec<(PathBuf, bool)>,
    input: String,
    /// Frames spent asking for keyboard focus (the menu that opened the
    /// dialog may still hold it for a frame or two).
    focus_frames: u8,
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
    /// Windows error code of `error` (to offer the right way out).
    error_code: Option<i32>,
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
    /// Folder of the linked folder view (copy/move target), refreshed every frame.
    linked_target: Option<PathBuf>,
    /// Folder row currently under a drag (drop target), if any.
    drop_hover: Option<PathBuf>,
    status_rx: Option<Receiver<String>>,
    /// Select this name once the next listing arrives (e.g. after "new folder").
    select_after_load: Option<(String, bool)>,
    /// Tags are enabled in the settings.
    tags_on: bool,
    /// This folder's metadata (tags of its files).
    meta: FolderMeta,
    /// Own tags of the subfolders, by name.
    dir_tags: HashMap<String, Vec<String>>,
    tag_edit: Option<TagEdit>,
    /// Last metadata error shown, so it isn't repeated on every reload.
    meta_error: Option<String>,
    /// Tags seen in this folder or just added, for the sidebar (flushed in `ui`).
    pending_tags: Vec<String>,
    /// A copy/move waiting for "Replace / Keep both / Skip".
    conflict: Option<PendingTransfer>,
    /// Inside a zip file or the share list of a network computer: nothing
    /// here can be renamed, deleted or added.
    read_only: bool,
    /// The folder watcher, made on a worker thread (opening a folder on a
    /// network share can take a while).
    watch_rx: Option<Receiver<(PathBuf, notify::RecommendedWatcher)>>,
    /// Explorer's right-click menu, shown once egui's own menu is gone.
    shell_menu: Option<ShellMenu>,
}

/// A request to show Explorer's right-click menu.
struct ShellMenu {
    /// Empty: the menu of the folder background.
    items: Vec<PathBuf>,
    /// Shift was held: include the extended entries ("Copy as path", ...).
    extended: bool,
    /// Frames to wait, so egui's own menu is no longer on screen.
    wait: u8,
}

/// A copy or move whose destination already has items with the same names.
struct PendingTransfer {
    paths: Vec<PathBuf>,
    target: PathBuf,
    cut: bool,
    /// The clashing names.
    names: Vec<String>,
    /// Pasted after Cut: empty the clipboard once it runs.
    clear_clip: bool,
    /// "Decide for each item": one row per clashing name.
    per_item: Option<Vec<ClashRow>>,
}

/// One clash in the per-item choice, like Explorer's: keep the new item, the
/// one already there, or both.
struct ClashRow {
    name: String,
    /// Size and date of the new item and of the one already there.
    new_info: String,
    old_info: String,
    /// Which of the two is newer: Some(true) = the new one.
    new_is_newer: Option<bool>,
    keep_new: bool,
    keep_old: bool,
}

impl ClashRow {
    fn new(src: &Path, existing: &Path) -> Self {
        let info = |p: &Path| {
            let md = std::fs::metadata(p).ok();
            let modified = md.as_ref().and_then(|m| m.modified().ok());
            let size = match &md {
                Some(m) if m.is_dir() => "Folder".to_string(),
                Some(m) => fsutil::format_size(m.len()),
                None => "?".to_string(),
            };
            (format!("{size} · {}", fsutil::format_time(modified)), modified)
        };
        let ((new_info, a), (old_info, b)) = (info(src), info(existing));
        ClashRow {
            name: existing.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            new_info,
            old_info,
            new_is_newer: a.zip(b).filter(|(a, b)| a != b).map(|(a, b)| a > b),
            keep_new: true,
            keep_old: false,
        }
    }

    /// Both = keep both, only the new one = replace, only the old one (or
    /// neither) = skip.
    fn choice(&self) -> fsutil::Conflict {
        match (self.keep_new, self.keep_old) {
            (true, true) => fsutil::Conflict::KeepBoth,
            (true, false) => fsutil::Conflict::Replace,
            _ => fsutil::Conflict::Skip,
        }
    }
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
            error_code: None,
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
            linked_target: None,
            drop_hover: None,
            status_rx: None,
            select_after_load: None,
            tags_on: false,
            meta: FolderMeta::default(),
            dir_tags: HashMap::new(),
            tag_edit: None,
            conflict: None,
            meta_error: None,
            pending_tags: Vec::new(),
            read_only: false,
            watch_rx: None,
            shell_menu: None,
        };
        v.go(path, true, true);
        v
    }

    /// Navigate. `user` = initiated here (so it's broadcast to linked views).
    ///
    /// Nothing here touches the disk: a dead network drive must not freeze
    /// the window. The listing thread finds out whether the folder is there
    /// and, if not, moves on to the nearest folder above it.
    fn go(&mut self, path: PathBuf, push_history: bool, user: bool) {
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
        self.read_only = fsutil::unc_server(&self.path).is_some()
            || self
                .path
                .ancestors()
                .any(|a| a.extension().is_some_and(|e| e.eq_ignore_ascii_case("zip")))
                && (zipfs::is_zip_file(&self.path) || zipfs::is_inside(&self.path));
        if !same {
            self.watch();
        }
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
        // Inside a zip, watch the zip file; a network computer's share list isn't watched.
        let target = match zipfs::split(&self.path) {
            Some((zip, _)) => zip,
            None if fsutil::unc_server(&self.path).is_some() => return,
            None => self.path.clone(),
        };
        let (tx, rx) = unbounded();
        self.watch_rx = Some(rx);
        let path = self.path.clone();
        std::thread::spawn(move || {
            let repaint = ctx.clone();
            let w = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                if res.is_ok() {
                    dirty.store(true, Ordering::Relaxed);
                    ctx.request_repaint_after(Duration::from_millis(60));
                }
            });
            if let Ok(mut w) = w
                && w.watch(&target, RecursiveMode::NonRecursive).is_ok()
            {
                let _ = tx.send((path, w));
                repaint.request_repaint();
            }
        });
    }

    fn reload(&mut self) {
        self.generation += 1;
        self.last_reload = Instant::now();
        let (tx, rx) = unbounded();
        let generation = self.generation;
        let path = self.path.clone();
        let ctx = self.ctx.clone();
        let tags_on = self.tags_on;
        std::thread::spawn(move || {
            let result = fsutil::list_dir(&path);
            let in_zip = zipfs::is_inside(&path) || zipfs::is_zip_file(&path);
            let tags = match (&result, tags_on) {
                (Ok(entries), true) if !in_zip && fsutil::unc_server(&path).is_none() => Some(load_tags(&path, entries)),
                _ => None,
            };
            let fallback = match &result {
                Err(_) if !fsutil::is_folder(&path) => Some(fsutil::nearest_existing(&path)),
                _ => None,
            };
            let _ = tx.send(ListResult {
                generation,
                path,
                result,
                fallback,
                tags,
            });
            ctx.request_repaint();
        });
        self.loading = Some(rx);
    }

    /// Tags of a listed item.
    fn item_tags(&self, e: &Entry) -> &[String] {
        if !self.tags_on {
            return &[];
        }
        if e.is_dir {
            self.dir_tags.get(&e.name).map_or(&[], Vec::as_slice)
        } else {
            self.meta.tags(&e.name)
        }
    }

    /// Re-reads the tags after an edit made here (the watcher reload comes later).
    fn refresh_tags(&mut self, edited_dirs: &[PathBuf]) {
        match meta::load(&self.path) {
            Ok(m) => self.meta = m,
            Err(e) => self.pending_status = Some(format!("Tags: {e}")),
        }
        for d in edited_dirs.iter().filter(|d| !fsutil::same_path(d, &self.path)) {
            if let Some(name) = d.file_name().map(|n| n.to_string_lossy().into_owned()) {
                match meta::tags_of(d, true) {
                    Ok(t) if !t.is_empty() => {
                        self.dir_tags.insert(name, t);
                    }
                    _ => {
                        self.dir_tags.remove(&name);
                    }
                }
            }
        }
        self.rebuild_visible();
    }

    fn open_tag_editor(&mut self) {
        let items: Vec<(PathBuf, bool)> = self
            .selected_paths()
            .into_iter()
            .filter(|p| p.file_name().is_some_and(|n| n != meta::FILE_NAME))
            .map(|p| {
                let is_dir = p.is_dir();
                (p, is_dir)
            })
            .collect();
        if !items.is_empty() {
            self.tag_edit = Some(TagEdit {
                items,
                input: String::new(),
                focus_frames: 0,
            });
        }
    }

    /// Current tags of an item in the tag dialog.
    fn tags_for_path(&self, p: &Path, is_dir: bool) -> Vec<String> {
        let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if is_dir && fsutil::same_path(p, &self.path) {
            self.meta.own.tags.clone() // this folder itself
        } else if is_dir {
            self.dir_tags.get(&name).cloned().unwrap_or_default()
        } else {
            self.meta.tags(&name).to_vec()
        }
    }

    /// Every tag used in this folder, for suggestions.
    fn folder_tags(&self) -> Vec<String> {
        let all = self
            .meta
            .entries
            .values()
            .flat_map(|m| m.tags.iter())
            .chain(self.dir_tags.values().flatten())
            .chain(self.meta.own.tags.iter())
            .cloned();
        let mut v = meta::normalize(all);
        v.sort_by_key(|t| t.to_lowercase());
        v
    }

    fn tag_dialog(&mut self, ctx: &egui::Context) {
        let Some(edit) = &mut self.tag_edit else { return };
        let items = edit.items.clone();
        let n = items.len();
        let current: Vec<Vec<String>> = items.iter().map(|(p, d)| self.tags_for_path(p, *d)).collect();
        // Tags in display order with how many of the items have them.
        let mut counts: Vec<(String, usize)> = Vec::new();
        for t in current.iter().flatten() {
            match counts.iter_mut().find(|(c, _)| c.eq_ignore_ascii_case(t)) {
                Some((_, k)) => *k += 1,
                None => counts.push((t.clone(), 1)),
            }
        }
        let suggestions: Vec<String> = self
            .folder_tags()
            .into_iter()
            .filter(|t| !counts.iter().any(|(c, k)| c.eq_ignore_ascii_case(t) && *k == n))
            .collect();
        let title = match items.as_slice() {
            [(p, _)] => format!("Tags of “{}”", p.file_name().unwrap_or_default().to_string_lossy()),
            _ => format!("Tags of {n} items"),
        };

        let mut add: Vec<String> = Vec::new();
        let mut remove: Option<String> = None;
        let mut close = false;
        let edit = self.tag_edit.as_mut().unwrap();
        let resp = egui::Modal::new(egui::Id::unique(("ff_tag_dialog", &self.path))).show(ctx, |ui| {
            ui.set_width(380.0);
            ui.heading(title);
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                if counts.is_empty() {
                    ui.label(RichText::new("No tags yet").weak());
                }
                for (t, k) in &counts {
                    let label = if *k < n { format!("{t} ({k}/{n})") } else { t.clone() };
                    if tag_chip(ui, &label, t, true)
                        .on_hover_text(if *k < n {
                            "Click ✕ to remove from all. Only some of the selected items have this tag."
                        } else {
                            "Click to remove"
                        })
                        .clicked()
                    {
                        remove = Some(t.clone());
                    }
                    if *k < n && ui.small_button("+").on_hover_text("Add to all selected items").clicked() {
                        add.push(t.clone());
                    }
                }
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let add_clicked = ui
                    .with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let b = ui.add_enabled(!edit.input.trim().is_empty(), egui::Button::new("Add"));
                        let r = ui.add(
                            egui::TextEdit::singleline(&mut edit.input)
                                .hint_text("New tag (commas for several)")
                                .desired_width(ui.available_width()),
                        );
                        if !r.has_focus() && edit.focus_frames < 10 {
                            r.request_focus();
                            edit.focus_frames += 1;
                        } else if r.has_focus() {
                            edit.focus_frames = 10;
                        }
                        let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                        if enter {
                            r.request_focus();
                        }
                        enter || b.clicked()
                    })
                    .inner;
                if add_clicked {
                    add.extend(edit.input.split(',').map(str::to_string));
                    edit.input.clear();
                }
            });
            if !suggestions.is_empty() {
                ui.add_space(6.0);
                ui.label(RichText::new("Used in this folder").small().weak());
                ui.horizontal_wrapped(|ui| {
                    for t in &suggestions {
                        if tag_chip(ui, t, t, false).on_hover_text("Click to add").clicked() {
                            add.push(t.clone());
                        }
                    }
                });
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("Saved in {} (hidden) in the folder", meta::FILE_NAME))
                        .small()
                        .weak(),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Done").clicked() {
                        close = true;
                    }
                });
            });
        });
        let escape = ctx.input(|i| i.key_pressed(Key::Escape));
        if resp.should_close() {
            close = true;
        }
        // Done or a click outside keeps what was typed but not yet added; Esc drops it.
        if close && !escape {
            add.extend(edit.input.split(',').map(str::to_string));
        }

        let add = meta::normalize(add);
        if !add.is_empty() || remove.is_some() {
            let mut errors = Vec::new();
            for (p, is_dir) in &items {
                let res = meta::edit_tags(p, *is_dir, |tags| {
                    if let Some(r) = &remove {
                        tags.retain(|t| !t.eq_ignore_ascii_case(r));
                    }
                    tags.extend(add.iter().cloned());
                });
                if let Err(e) = res {
                    errors.push(e.to_string());
                }
            }
            if let Some(e) = errors.first() {
                self.pending_status = Some(format!("Could not save tags: {e}"));
            }
            let dirs: Vec<PathBuf> = items.iter().filter(|(_, d)| *d).map(|(p, _)| p.clone()).collect();
            self.refresh_tags(&dirs);
            self.pending_tags.extend(add);
        }
        if close {
            self.tag_edit = None;
        }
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
                match res.tags {
                    Some((folder, dirs)) => {
                        match folder {
                            Ok(m) => {
                                self.meta = m;
                                self.meta_error = None;
                            }
                            Err(e) => {
                                self.meta = FolderMeta::default();
                                let msg = format!("Tags can't be read: {e}");
                                if self.meta_error.as_ref() != Some(&msg) {
                                    self.pending_status = Some(msg.clone());
                                    self.meta_error = Some(msg);
                                }
                            }
                        }
                        self.dir_tags = dirs;
                        self.pending_tags = self.folder_tags();
                    }
                    None => {
                        self.meta = FolderMeta::default();
                        self.dir_tags.clear();
                    }
                }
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
                if let Some(up) = res.fallback {
                    // Deleted / renamed / unplugged from outside, or typed wrong: recover.
                    self.pending_status = Some(format!("{} isn't there — showing {}", res.path.display(), up.display()));
                    self.go(up, true, true);
                } else {
                    self.error = Some(fsutil::describe_error(&e));
                    self.error_code = e.raw_os_error();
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
        // "#tax" matches items with a tag starting with "tax"; other words match the name.
        let matches = |e: &Entry, t: &str| match t.strip_prefix('#') {
            Some(tag) if self.tags_on => self.item_tags(e).iter().any(|x| x.to_lowercase().starts_with(tag)),
            _ => e.lower.contains(t),
        };
        self.visible = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| self.show_hidden || !e.hidden)
            .filter(|(_, e)| terms.iter().all(|t| matches(e, t)))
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
        if e.is_dir || (e.ext == "zip" && !self.read_only) {
            // Folders, and zip files (shown like folders).
            self.go(p, true, true);
        } else if zipfs::is_inside(&p) {
            // Inside a zip: extract to a temporary folder, then open.
            let ctx = self.ctx.clone();
            std::thread::spawn(move || match zipfs::extract_to_temp(&p) {
                Ok(tmp) => fsutil::shell_open(&tmp, &ctx),
                Err(e) => fsutil::report(format!("Could not extract {}: {e}", p.display())),
            });
        } else {
            fsutil::shell_open(&p, &self.ctx);
        }
    }

    fn up(&mut self) {
        if let Some(parent) = fsutil::parent_dir(&self.path) {
            self.go(parent, true, true);
        }
    }

    /// Refuses changes inside a zip or a server's share list, with a hint.
    fn refuse_read_only(&mut self) -> bool {
        if self.read_only {
            self.pending_status = Some(if fsutil::unc_server(&self.path).is_some() {
                "This is the list of a computer's shared folders: open a share to work with files".into()
            } else {
                "Zip files are read-only here: copy or drag items out to extract them".into()
            });
        }
        self.read_only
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
        let cut = cut && !self.read_only; // nothing can be moved out of a zip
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
        if self.refuse_read_only() {
            return;
        }
        self.start_transfer(clip.paths, self.path.clone(), clip.cut, clip.cut);
    }

    /// Copy or move the selection into the linked folder view's folder.
    fn transfer_to_linked(&mut self, cut: bool) {
        let Some(target) = self.linked_target.clone() else {
            self.pending_status = Some("No linked folder view: give another folder view the same 🔗 colour to copy/move into it".into());
            return;
        };
        if fsutil::same_path(&target, &self.path) {
            self.pending_status = Some("The linked folder view shows this same folder".into());
            return;
        }
        let paths = self.selected_paths();
        if paths.is_empty() {
            return;
        }
        self.transfer(paths, target, cut && !self.read_only);
    }

    /// The whole view is a drop target for its current folder; folder rows
    /// (handled in `table`) take precedence. Also draws the "Move 3 items to
    /// X" label next to the pointer while something is dragged over this view.
    fn drop_zone(&mut self, ui: &egui::Ui, view_rect: egui::Rect) {
        let Some(drag) = egui::DragAndDrop::payload::<FileDrag>(&self.ctx) else {
            self.drop_hover = None;
            return;
        };
        let Some(pos) = self.ctx.pointer_latest_pos().filter(|p| view_rect.contains(*p)) else {
            return;
        };
        let dest = self.drop_hover.clone().unwrap_or_else(|| self.path.clone());
        if !drag.accepts(&dest) || self.read_only {
            return;
        }
        if self.drop_hover.is_none() {
            // Dropping on the folder itself: outline the whole view.
            ui.painter().rect_stroke(
                view_rect.shrink(1.0),
                4.0,
                egui::Stroke::new(2.0, ui.visuals().selection.stroke.color),
                egui::StrokeKind::Inside,
            );
            if ui.input(|i| i.pointer.any_released()) {
                self.accept_drop(&drag, dest);
                return;
            }
        }
        let m = ui.input(|i| i.modifiers);
        let verb = if drag.is_move(&dest, m) { "Move" } else { "Copy" };
        let what = match drag.paths.as_slice() {
            [one] => format!("“{}”", one.file_name().unwrap_or_default().to_string_lossy()),
            many => format!("{} items", many.len()),
        };
        let to = dest
            .file_name()
            .map_or_else(|| dest.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned());
        egui::Area::new(egui::Id::unique("ff_drag_label"))
            .order(egui::Order::Tooltip)
            .fixed_pos(pos + egui::vec2(16.0, 12.0))
            .interactable(false)
            .show(&self.ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.label(format!("{verb} {what} to “{to}”"));
                    ui.label(RichText::new("Ctrl = copy · Shift = move · Esc = cancel").weak().small());
                });
            });
    }

    /// Files dropped on this view: into `dest` (this folder or a subfolder).
    fn accept_drop(&mut self, drag: &FileDrag, dest: PathBuf) {
        egui::DragAndDrop::clear_payload(&self.ctx); // handled; no other view takes it too
        if !drag.accepts(&dest) || self.refuse_read_only() {
            return;
        }
        let cut = drag.is_move(&dest, self.ctx.input(|i| i.modifiers));
        self.transfer(drag.paths.clone(), dest, cut);
    }

    /// Background copy/move with a status message when done.
    fn transfer(&mut self, paths: Vec<PathBuf>, target: PathBuf, cut: bool) {
        self.start_transfer(paths, target, cut, false);
    }

    /// Runs the copy/move at once, or first asks what to do with items whose
    /// names are already in `target` (like Explorer).
    fn start_transfer(&mut self, paths: Vec<PathBuf>, target: PathBuf, cut: bool, clear_clip: bool) {
        let p = PendingTransfer {
            names: fsutil::conflicts(&paths, &target),
            paths,
            target,
            cut,
            clear_clip,
            per_item: None,
        };
        if p.names.is_empty() {
            self.run_transfer(p, Default::default());
        } else {
            self.conflict = Some(p);
        }
    }

    fn run_transfer(&mut self, p: PendingTransfer, choices: HashMap<String, fsutil::Conflict>) {
        if p.clear_clip {
            *fsutil::clipboard().lock().unwrap() = None;
        }
        let done = self.start_status_job();
        fsutil::paste_into(p.paths, p.target, p.cut, self.tags_on, choices, done);
    }

    /// "Replace or keep both?" for a pending copy/move.
    fn conflict_dialog(&mut self, ctx: &egui::Context) {
        let Some(p) = &mut self.conflict else { return };
        // Some(choices) = run, Some(None) = cancel.
        let mut result: Option<Option<HashMap<String, fsutil::Conflict>>> = None;
        let mut back = false;
        let all = |names: &[String], c| names.iter().map(|n| (n.clone(), c)).collect::<HashMap<_, _>>();
        let verb = if p.cut { "Move" } else { "Copy" };
        let folder_name = |d: &Path| {
            d.file_name()
                .map_or_else(|| d.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned())
        };
        let to = folder_name(&p.target);
        let n = p.names.len();
        let resp = egui::Modal::new(egui::Id::unique("ff_conflict")).show(ctx, |ui| {
            let full_width = |ui: &egui::Ui| egui::vec2(ui.available_width(), 0.0);
            match &mut p.per_item {
                None => {
                    ui.set_width(440.0);
                    ui.heading(match n {
                        1 => "An item with this name already exists".to_string(),
                        n => format!("{n} items with these names already exist"),
                    });
                    ui.add_space(4.0);
                    ui.label(format!("“{to}” already contains:"));
                    const SHOWN: usize = 8;
                    for name in p.names.iter().take(SHOWN) {
                        ui.label(RichText::new(format!("   {name}")).monospace());
                    }
                    if n > SHOWN {
                        ui.label(RichText::new(format!("   … and {} more", n - SHOWN)).weak());
                    }
                    ui.add_space(8.0);
                    let any_dir = p.names.iter().any(|name| p.target.join(name).is_dir());
                    let replace = egui::Button::new(if n == 1 { "Replace the item" } else { "Replace the items" }).min_size(full_width(ui));
                    if ui
                        .add(replace)
                        .on_hover_text(if any_dir {
                            "Files are overwritten. Folders are merged: files inside them with the same name are overwritten."
                        } else {
                            "The files in the destination are overwritten."
                        })
                        .clicked()
                    {
                        result = Some(Some(all(&p.names, fsutil::Conflict::Replace)));
                    }
                    if ui
                        .add(egui::Button::new(format!("{verb}, keep both")).min_size(full_width(ui)))
                        .on_hover_text("Gives the new items a free name, like “Report - Copy.docx”")
                        .clicked()
                    {
                        result = Some(Some(all(&p.names, fsutil::Conflict::KeepBoth)));
                    }
                    if ui
                        .add(egui::Button::new(if n == 1 { "Skip it" } else { "Skip these" }).min_size(full_width(ui)))
                        .on_hover_text("Only the other items are copied or moved")
                        .clicked()
                    {
                        result = Some(Some(all(&p.names, fsutil::Conflict::Skip)));
                    }
                    if ui
                        .add(egui::Button::new("Let me decide for each item…").min_size(full_width(ui)))
                        .on_hover_text("Compare each pair by size and date, and choose which to keep")
                        .clicked()
                    {
                        let rows = p
                            .names
                            .iter()
                            .filter_map(|name| {
                                let src = p
                                    .paths
                                    .iter()
                                    .find(|s| s.file_name().is_some_and(|f| f.to_string_lossy() == *name))?;
                                Some(ClashRow::new(src, &p.target.join(name)))
                            })
                            .collect();
                        p.per_item = Some(rows);
                    }
                    ui.add_space(4.0);
                    if ui.button("Cancel").clicked() {
                        result = Some(None);
                    }
                }
                Some(rows) => {
                    ui.set_width(620.0);
                    ui.heading(format!("Which items do you want to keep? ({n})"));
                    ui.label(
                        RichText::new(
                            "Tick both to keep both (the new one gets a name like “x - Copy.txt”). \
                             Only the new one replaces the old one; only the old one skips it. \
                             Folders that are replaced are merged.",
                        )
                        .weak(),
                    );
                    ui.add_space(6.0);
                    let from = p.paths.first().and_then(|s| s.parent()).map(folder_name).unwrap_or_default();
                    let col = (ui.available_width() - 16.0) / 2.0;
                    // Header: tick or untick a whole side.
                    ui.horizontal(|ui| {
                        for (new_side, label) in [(true, format!("From “{from}”")), (false, format!("Already in “{to}”"))] {
                            let mut on = rows.iter().all(|r| if new_side { r.keep_new } else { r.keep_old });
                            ui.allocate_ui(egui::vec2(col, 20.0), |ui| {
                                if ui.checkbox(&mut on, RichText::new(label).strong()).changed() {
                                    for r in rows.iter_mut() {
                                        *(if new_side { &mut r.keep_new } else { &mut r.keep_old }) = on;
                                    }
                                }
                            });
                        }
                    });
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .max_height(360.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            for r in rows.iter_mut() {
                                ui.label(RichText::new(&r.name).strong());
                                ui.horizontal(|ui| {
                                    let sides = [(true, r.new_info.clone()), (false, r.old_info.clone())];
                                    for (new_side, info) in sides {
                                        let newer = r.new_is_newer == Some(new_side);
                                        let text = if newer { format!("{info}  (newer)") } else { info };
                                        let v = if new_side { &mut r.keep_new } else { &mut r.keep_old };
                                        ui.allocate_ui(egui::vec2(col, 20.0), |ui| ui.checkbox(v, text));
                                    }
                                });
                                ui.add_space(4.0);
                            }
                        });
                    ui.separator();
                    let count = |c| rows.iter().filter(|r| r.choice() == c).count();
                    let (rep, both, skip) = (
                        count(fsutil::Conflict::Replace),
                        count(fsutil::Conflict::KeepBoth),
                        count(fsutil::Conflict::Skip),
                    );
                    ui.label(RichText::new(format!("{rep} replaced · {both} kept both · {skip} skipped")).weak());
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if ui.button("Continue").clicked() {
                            result = Some(Some(rows.iter().map(|r| (r.name.clone(), r.choice())).collect()));
                        }
                        if ui.button("Back").clicked() {
                            back = true;
                        }
                        if ui.button("Cancel").clicked() {
                            result = Some(None);
                        }
                    });
                }
            }
        });
        if back {
            p.per_item = None;
        }
        if resp.should_close() && result.is_none() {
            result = Some(None);
        }
        if let Some(r) = result
            && let Some(p) = self.conflict.take()
            && let Some(choices) = r
        {
            self.run_transfer(p, choices);
        }
    }

    fn delete_selection(&mut self) {
        let paths = self.selected_paths();
        if paths.is_empty() || self.refuse_read_only() {
            return;
        }
        let done = self.start_status_job();
        fsutil::trash_paths(paths, self.tags_on, done);
    }

    fn new_folder(&mut self) {
        if self.refuse_read_only() {
            return;
        }
        let p = fsutil::unique_new_folder(&self.path);
        match std::fs::create_dir(&p) {
            Ok(()) => {
                let name = p.file_name().unwrap().to_string_lossy().into_owned();
                undo::push(undo::Undo::Created { paths: vec![p] });
                self.select_after_load = Some((name, true));
                self.reload();
            }
            Err(e) => self.pending_status = Some(format!("New folder failed: {}", fsutil::describe_error(&e))),
        }
    }

    /// New file of the given "New ▸" type, selected and ready to rename.
    fn new_file(&mut self, t: &NewFileType) {
        if self.refuse_read_only() {
            return;
        }
        match fsutil::create_new_file(&self.path, t) {
            Ok(p) => {
                let name = p.file_name().unwrap().to_string_lossy().into_owned();
                undo::push(undo::Undo::Created { paths: vec![p] });
                self.select_after_load = Some((name, true));
                self.reload();
            }
            Err(e) => self.pending_status = Some(format!("Create failed: {}", fsutil::describe_error(&e))),
        }
    }

    /// Starts renaming the item at `pos` in place.
    fn start_rename(&mut self, pos: usize) {
        if self.refuse_read_only() {
            return;
        }
        if let Some(e) = self.entry_at(pos) {
            self.rename = Some((e.name.clone(), e.name.clone(), false));
        }
    }

    /// "Extract here": everything in the zip file at `zip` into a new folder
    /// named after it, next to it.
    fn extract_here(&mut self, zip: &Path) {
        let entries = match zipfs::list(zip, "") {
            Ok(e) => e,
            Err(e) => {
                self.pending_status = Some(format!("Can't read {}: {e}", zip.display()));
                return;
            }
        };
        let stem = zip
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Extracted".into());
        let folder = fsutil::unique_new_name(&self.path, &stem);
        if let Err(e) = std::fs::create_dir(&folder) {
            self.pending_status = Some(format!("Can't create {}: {}", folder.display(), fsutil::describe_error(&e)));
            return;
        }
        undo::push(undo::Undo::Created {
            paths: vec![folder.clone()],
        });
        let paths = entries.iter().map(|e| zip.join(&e.name)).collect();
        self.transfer(paths, folder, false);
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
                undo::push(undo::Undo::Rename {
                    from: from.clone(),
                    to: to.clone(),
                });
                if self.tags_on
                    && to.is_file()
                    && let Err(e) = meta::rename_entry(&self.path, &orig, &new)
                {
                    self.pending_status = Some(format!("Renamed, but its tags could not be updated: {e}"));
                }
                self.select_after_load = Some((new, false));
                self.reload();
            }
            Err(e) => self.pending_status = Some(format!("Rename failed: {}", fsutil::describe_error(&e))),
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
                                if let Some(c) = cur {
                                    self.start_rename(c);
                                }
                            }
                            Action::Undo => undo::undo_last(self.tags_on),
                            Action::Delete => self.delete_selection(),
                            Action::SelectAll => {
                                self.selected = self.visible.iter().map(|&i| self.entries[i].name.clone()).collect();
                            }
                            Action::EditPath => self.address_edit = Some(self.path.to_string_lossy().into_owned()),
                            Action::NewFolder => self.new_folder(),
                            Action::EditTags if self.tags_on && self.tag_edit.is_none() && !self.refuse_read_only() => {
                                self.open_tag_editor()
                            }
                            Action::CopyToLinked => self.transfer_to_linked(false),
                            Action::MoveToLinked => self.transfer_to_linked(true),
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
                        .hint_text(if self.tags_on { "🔍 Filter, #tag" } else { "🔍 Filter" })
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
        let w = ui.available_width().max(60.0);
        if let Some(text) = &mut self.address_edit {
            let r = ui.add(egui::TextEdit::singleline(text).desired_width(w));
            if !r.has_focus() && !r.lost_focus() {
                // First frame in edit mode: focus and select everything, like Explorer.
                r.request_focus();
                if let Some(mut st) = egui::TextEdit::load_state(ui.ctx(), r.id) {
                    st.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                        egui::text::CCursor::new(0),
                        egui::text::CCursor::new(text.chars().count()),
                    )));
                    st.store(ui.ctx(), r.id);
                }
            }
            if r.lost_focus() {
                let enter = ui.input(|i| i.key_pressed(Key::Enter));
                let target = fsutil::expand_input(text);
                self.address_edit = None;
                if enter {
                    if fsutil::is_folder(&target) {
                        self.go(target, true, true);
                    } else if target.is_file() {
                        fsutil::shell_open(&target, &self.ctx);
                    } else {
                        let why = match std::fs::metadata(&target) {
                            Err(e) if e.kind() != std::io::ErrorKind::NotFound => fsutil::describe_error(&e),
                            _ => "not found".into(),
                        };
                        self.pending_status = Some(format!("{}: {why}", target.display()));
                    }
                }
            }
            return;
        }

        // Breadcrumbs: as many trailing folders as fit, the rest behind "…".
        // Some empty space is always left over; clicking it edits the path.
        let comps: Vec<PathBuf> = fsutil::ancestors(&self.path);
        let crumb_name = |p: &Path| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.to_string_lossy().trim_end_matches('\\').to_string())
        };
        let font = egui::TextStyle::Button.resolve(ui.style());
        let pad = ui.spacing().button_padding.x * 2.0;
        let text_w = |ui: &egui::Ui, s: &str| {
            ui.painter()
                .layout_no_wrap(s.to_owned(), font.clone(), egui::Color32::WHITE)
                .size()
                .x
        };
        let sep_w = text_w(ui, " › ");
        let more_w = text_w(ui, "…") + pad + sep_w;
        let min_free = 48.0; // always-clickable space for switching to text mode
        let inner_w = w - 10.0; // frame margins
        let budget = inner_w - min_free;
        let mut used = 0.0;
        let mut first_shown = comps.len();
        for (i, p) in comps.iter().enumerate().rev() {
            let cw = text_w(ui, &crumb_name(p)) + pad + sep_w;
            let reserve = if i > 0 { more_w } else { 0.0 };
            if first_shown < comps.len() && used + cw + reserve > budget {
                break;
            }
            used += cw;
            first_shown = i;
        }

        let frame = egui::Frame::new()
            .fill(ui.visuals().extreme_bg_color)
            .corner_radius(3.0)
            .inner_margin(egui::Margin::symmetric(4, 1));
        let mut nav = None;
        let resp = frame
            .show(ui, |ui| {
                ui.set_width(inner_w);
                ui.set_max_width(inner_w);
                // Never paint outside the bar, even if one folder name alone is too long.
                ui.set_clip_rect(ui.max_rect().intersect(ui.clip_rect()));
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    if first_shown > 0 {
                        ui.menu_button("…", |ui| {
                            for p in comps[..first_shown].iter().rev() {
                                if ui.button(format!("📁 {}", crumb_name(p))).clicked() {
                                    nav = Some(p.clone());
                                    ui.close();
                                }
                            }
                        })
                        .response
                        .on_hover_text("Hidden parent folders");
                        ui.label(RichText::new(" › ").weak());
                    }
                    for p in &comps[first_shown..] {
                        let name = crumb_name(p);
                        if ui
                            .add(egui::Button::new(name).frame(false).truncate())
                            .on_hover_text(p.to_string_lossy())
                            .clicked()
                        {
                            nav = Some(p.clone());
                        }
                        ui.label(RichText::new(" › ").weak());
                    }
                    let free = ui.available_size().max(egui::vec2(0.0, ui.spacing().interact_size.y));
                    ui.allocate_response(free, Sense::click()).on_hover_cursor(egui::CursorIcon::Text)
                })
                .inner
            })
            .inner;
        if let Some(p) = nav {
            self.go(p, true, true);
        } else if resp.clicked() {
            self.address_edit = Some(self.path.to_string_lossy().into_owned());
        }
    }

    fn table(&mut self, ui: &mut egui::Ui, cx: &mut ViewCtx<'_>, height: f32) -> Option<usize> {
        let sc = cx.shortcuts;
        let new_types = &cx.config.settings.new_file_types;
        let linked_name = self.linked_target.as_ref().filter(|t| !fsutil::same_path(t, &self.path)).map(|t| {
            t.file_name()
                .map_or_else(|| t.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned())
        });
        let row_h = 22.0;
        let mut clicked: Option<(usize, Modifiers)> = None;
        let mut double: Option<usize> = None;
        let mut ctx_action: Option<(usize, CtxAction)> = None;
        let mut shell_click: Option<usize> = None;
        let read_only = self.read_only;
        let mut sort_click: Option<SortKey> = None;
        let scroll_to = self.scroll_to.take();
        let weak = ui.visuals().weak_text_color();
        let tags_on = self.tags_on;
        let (folder_meta, dir_tags) = (&self.meta, &self.dir_tags);

        let columns = cx.config.settings.file_columns.clone();
        let shown = columns.shown(tags_on);
        // Widths are kept per arrangement, so a moved column keeps sensible widths.
        let mut tb = TableBuilder::new(ui)
            .id_salt(("files_table", &shown))
            .striped(true)
            .resizable(true)
            .sense(Sense::click_and_drag())
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .min_scrolled_height(0.0)
            .max_scroll_height(height);
        for id in &shown {
            tb = tb.column(match id {
                ColumnId::Name => Column::remainder().at_least(120.0).clip(true),
                ColumnId::Tags => Column::initial(150.0).at_least(40.0).clip(true),
                ColumnId::Size => Column::initial(80.0).at_least(40.0),
                ColumnId::Modified => Column::initial(130.0).at_least(60.0),
                ColumnId::Type => Column::initial(60.0).at_least(30.0),
            });
        }
        if let Some(r) = scroll_to {
            tb = tb.scroll_to_row(r, None);
        }
        let headers: Vec<(ColumnId, String, Option<SortKey>)> = shown
            .iter()
            .map(|&id| {
                let key = sort_key(id);
                let arrow = match key {
                    Some(k) if k == self.sort => {
                        if self.sort_desc {
                            " ⏷"
                        } else {
                            " ⏶"
                        }
                    }
                    _ => "",
                };
                (id, format!("{}{arrow}", id.label()), key)
            })
            .collect();
        let mut header_cells: Vec<(ColumnId, egui::Rect)> = Vec::new();
        let mut column_drag: Option<ColumnId> = None;
        let mut new_columns: Option<Columns> = None;
        let rename_pos = self.rename.as_ref().and_then(|(o, _, _)| self.visible_pos(o));
        let mut drag_start: Option<usize> = None;
        let mut drop_hover: Option<PathBuf> = None;
        let mut dropped: Option<(Arc<FileDrag>, PathBuf)> = None;
        let mut rename_done: Option<bool> = None; // Some(true)=commit, Some(false)=cancel
        let mut page_rows = 20usize;

        tb.header(row_h, |mut h| {
            for (id, label, key) in &headers {
                let (rect, resp) = h.col(|ui| {
                    ui.add(egui::Label::new(RichText::new(label).strong()).selectable(false).truncate());
                });
                header_cells.push((*id, rect));
                let resp = resp.on_hover_text(match id {
                    ColumnId::Tags => "Drag to move · right-click to show/hide columns · type #tag in the filter box to filter",
                    _ => "Click to sort · drag to move · right-click to show/hide columns",
                });
                if resp.clicked()
                    && let Some(k) = key
                {
                    sort_click = Some(*k);
                }
                if resp.drag_started() {
                    column_drag = Some(*id);
                }
                resp.context_menu(|ui| {
                    if let Some(c) = columns_menu(ui, &columns, tags_on) {
                        new_columns = Some(c);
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
                for id in &shown {
                    match id {
                        ColumnId::Name => {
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
                        }
                        ColumnId::Tags => {
                            let tags: &[String] = if e.is_dir {
                                dir_tags.get(&e.name).map_or(&[], Vec::as_slice)
                            } else {
                                folder_meta.tags(&e.name)
                            };
                            row.col(|ui| {
                                ui.spacing_mut().item_spacing.x = 3.0;
                                for t in tags {
                                    tag_label(ui, t);
                                }
                            });
                        }
                        ColumnId::Size => {
                            row.col(|ui| {
                                if !e.is_dir {
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        ui.add(egui::Label::new(RichText::new(fsutil::format_size(e.size)).color(weak)).selectable(false));
                                    });
                                }
                            });
                        }
                        ColumnId::Modified => {
                            row.col(|ui| {
                                ui.add(egui::Label::new(RichText::new(fsutil::format_time(e.modified)).color(weak)).selectable(false));
                            });
                        }
                        ColumnId::Type => {
                            row.col(|ui| {
                                let t = if e.is_dir { "Folder".to_string() } else { e.ext.to_uppercase() };
                                ui.add(egui::Label::new(RichText::new(t).color(weak)).selectable(false).truncate());
                            });
                        }
                    }
                }
                let resp = row.response();
                if resp.drag_started() {
                    drag_start = Some(pos);
                }
                // Folder rows accept files dragged from anywhere in the app.
                if e.is_dir
                    && let Some(drag) = resp.dnd_hover_payload::<FileDrag>()
                {
                    let dest = self.path.join(&e.name);
                    if drag.accepts(&dest) {
                        drop_hover = Some(dest.clone());
                        resp.ctx.layer_painter(resp.layer_id).rect_stroke(
                            resp.rect.shrink(1.0),
                            3.0,
                            egui::Stroke::new(2.0, resp.ctx.global_style().visuals.selection.stroke.color),
                            egui::StrokeKind::Inside,
                        );
                        if let Some(drag) = resp.dnd_release_payload::<FileDrag>() {
                            dropped = Some((drag, dest));
                        }
                    }
                }
                if resp.double_clicked() {
                    double = Some(pos);
                } else if resp.clicked() {
                    clicked = Some((pos, resp.ctx.input(|i| i.modifiers)));
                }
                if resp.secondary_clicked() && !is_sel {
                    clicked = Some((pos, Modifiers::NONE));
                }
                // Shift+right-click: straight to Explorer's menu with its extended entries.
                if resp.secondary_clicked() && resp.ctx.input(|i| i.modifiers.shift) {
                    shell_click = Some(pos);
                } else {
                    resp.context_menu(|ui| {
                        let kind = ItemKind {
                            is_dir: e.is_dir,
                            is_zip: e.ext == "zip" && !read_only,
                            read_only,
                        };
                        if let Some(a) = item_menu(ui, kind, sc, new_types, linked_name.as_deref(), tags_on) {
                            ctx_action = Some((pos, a));
                            ui.close();
                        }
                    });
                }
            });
        });

        // Moving a column: a line shows where it goes; release to drop it there.
        if let Some(id) = column_drag {
            egui::DragAndDrop::set_payload(&self.ctx, ColumnDrag(id));
        }
        if let Some(drag) = egui::DragAndDrop::payload::<ColumnDrag>(&self.ctx)
            && let Some(pos) = self.ctx.pointer_latest_pos()
        {
            self.ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
            let target = header_cells
                .iter()
                .enumerate()
                .find(|(_, (_, r))| r.contains(pos))
                .map(|(i, (id, r))| {
                    if pos.x < r.center().x {
                        (Some(*id), r.left())
                    } else {
                        (header_cells.get(i + 1).map(|(n, _)| *n), r.right())
                    }
                });
            if let Some((before, x)) = target {
                let y = header_cells.first().map_or(0.0..=0.0, |(_, r)| r.y_range().into());
                ui.painter()
                    .vline(x, y, egui::Stroke::new(2.0, ui.visuals().selection.stroke.color));
                if self.ctx.input(|i| i.pointer.any_released()) {
                    let mut c = columns.clone();
                    c.move_column(drag.0, before);
                    new_columns = Some(c);
                }
            }
        }
        if let Some(c) = new_columns {
            cx.set_columns(c);
        }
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
        if shell_click.is_some() {
            self.request_shell_menu(self.selected_paths(), true);
        }
        if let Some(pos) = drag_start {
            // Dragging an unselected row drags just that row, like Explorer.
            if let Some(e) = self.entry_at(pos)
                && !self.selected.contains(&e.name)
            {
                self.set_cursor(pos, false, false);
            }
            let paths = self.selected_paths();
            if !paths.is_empty() {
                egui::DragAndDrop::set_payload(
                    &self.ctx,
                    FileDrag {
                        paths,
                        src_dir: self.path.clone(),
                    },
                );
            }
        }
        self.drop_hover = drop_hover;
        if let Some((drag, dest)) = dropped {
            self.accept_drop(&drag, dest);
        }
        Some(page_rows.max(1))
    }

    /// Why the folder can't be shown, with ways out: retry, go up, or let
    /// Explorer try (it can ask for permission to open protected folders).
    fn error_panel(&mut self, ui: &mut egui::Ui, err: &str, height: f32) {
        let mut action = None;
        ui.allocate_ui(egui::vec2(ui.available_width(), height), |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space((height / 3.0).min(120.0));
                ui.colored_label(ui.visuals().error_fg_color, format!("⚠ This folder can't be shown: {err}"));
                ui.add_space(4.0);
                let hint = match self.error_code {
                    Some(5) => Some(
                        "Your Windows account has no permission to read it. Explorer can ask for administrator \
                         permission and give your account access.",
                    ),
                    Some(53 | 67 | 64 | 1222) => Some("Check that the computer or NAS is on and connected, then try again."),
                    Some(86 | 1326 | 1219 | 1272) => {
                        Some("Open the share once in Explorer to sign in; FileForge then uses that connection.")
                    }
                    Some(206 | 111 | 3) => Some(
                        "Paths over 260 characters need long paths turned on in Windows \
                         (Group Policy “Enable Win32 long paths”, or LongPathsEnabled in the registry).",
                    ),
                    _ => None,
                };
                if let Some(h) = hint {
                    ui.label(RichText::new(h).weak());
                }
                ui.add_space(8.0);
                // Wrapped so the buttons stay visible in a narrow pane.
                ui.horizontal_wrapped(|ui| {
                    // Centre the buttons.
                    ui.add_space((ui.available_width() - 330.0).max(0.0) / 2.0);
                    if ui.button("⟳ Try again").clicked() {
                        action = Some(0);
                    }
                    if fsutil::parent_dir(&self.path).is_some() && ui.button("⏶ Parent folder").clicked() {
                        action = Some(1);
                    }
                    if ui
                        .button("Open in Explorer")
                        .on_hover_text("Explorer can ask for permission or a network sign-in")
                        .clicked()
                    {
                        action = Some(2);
                    }
                });
            });
        });
        match action {
            Some(0) => self.reload(),
            Some(1) => self.up(),
            Some(2) => {
                let _ = std::process::Command::new("explorer").arg(fsutil::plain_path(&self.path)).spawn();
            }
            _ => {}
        }
    }

    /// Shows Explorer's right-click menu for `items` (empty: the folder
    /// background) after egui's own menu has gone.
    fn request_shell_menu(&mut self, items: Vec<PathBuf>, extended: bool) {
        self.shell_menu = Some(ShellMenu { items, extended, wait: 2 });
        self.ctx.request_repaint();
    }

    /// Runs a waiting [`ShellMenu`] request once its frames are up.
    fn poll_shell_menu(&mut self) {
        let Some(req) = &mut self.shell_menu else { return };
        if req.wait > 0 {
            req.wait -= 1;
            self.ctx.request_repaint();
            return;
        }
        let req = self.shell_menu.take().unwrap();
        match crate::shell::context_menu(&self.path, &req.items, req.extended) {
            // Rename and delete stay in FileForge: in place, and undoable.
            Ok(Some(verb)) if verb == "rename" => {
                if let Some(pos) = req
                    .items
                    .first()
                    .and_then(|p| p.file_name())
                    .and_then(|n| self.visible_pos(&n.to_string_lossy()))
                {
                    self.start_rename(pos);
                }
            }
            Ok(Some(verb)) if verb == "delete" => self.delete_selection(),
            Ok(_) => {}
            Err(e) => self.pending_status = Some(format!("The Windows menu is not available here: {e}")),
        }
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
            CtxAction::New(NewItem::Folder) => self.new_folder(),
            CtxAction::New(NewItem::File(k)) => {
                if let Some(t) = cx.config.settings.new_file_types.get(k) {
                    self.new_file(t);
                }
            }
            CtxAction::CopyToLinked => self.transfer_to_linked(false),
            CtxAction::MoveToLinked => self.transfer_to_linked(true),
            CtxAction::Tags => self.open_tag_editor(),
            CtxAction::Rename => self.start_rename(pos),
            CtxAction::Delete => self.delete_selection(),
            CtxAction::ExtractHere => self.extract_here(&p),
            CtxAction::ShellMenu => {
                let extended = self.ctx.input(|i| i.modifiers.shift);
                self.request_shell_menu(self.selected_paths(), extended);
            }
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
enum NewItem {
    Folder,
    File(usize),
}

/// The "New ▸" submenu: folder + the file types from the settings.
fn new_menu(ui: &mut egui::Ui, sc: &Shortcuts, types: &[NewFileType]) -> Option<NewItem> {
    let mut r = None;
    ui.menu_button("New", |ui| {
        if menu_item(ui, "📁 Folder", &sc.hint(Action::NewFolder)).clicked() {
            r = Some(NewItem::Folder);
            ui.close();
        }
        if !types.is_empty() {
            ui.separator();
        }
        for (i, t) in types.iter().enumerate().filter(|(_, t)| t.problem().is_none()) {
            let ext = Path::new(t.file_name.trim())
                .extension()
                .map(|e| format!(".{}", e.to_string_lossy()))
                .unwrap_or_default();
            if ui.add(egui::Button::new(format!("📄 {}", t.label)).shortcut_text(ext)).clicked() {
                r = Some(NewItem::File(i));
                ui.close();
            }
        }
    });
    r
}

#[derive(Clone, Copy)]
enum CtxAction {
    New(NewItem),
    Open,
    OpenNewTab,
    OpenBeside,
    Terminal,
    Preview,
    SearchHere,
    CopyPath,
    Copy,
    Cut,
    CopyToLinked,
    MoveToLinked,
    Tags,
    Rename,
    Delete,
    Favorite,
    Reveal,
    ExtractHere,
    ShellMenu,
}

/// What was right-clicked, for [`item_menu`].
#[derive(Clone, Copy)]
struct ItemKind {
    is_dir: bool,
    /// A zip file (opened like a folder).
    is_zip: bool,
    /// Inside a zip file or a server's share list: nothing can change.
    read_only: bool,
}

/// `linked`: name of the linked folder view's folder, if there is one.
fn item_menu(
    ui: &mut egui::Ui,
    kind: ItemKind,
    sc: &Shortcuts,
    types: &[NewFileType],
    linked: Option<&str>,
    tags_on: bool,
) -> Option<CtxAction> {
    let s = |x: &str| x.to_string();
    let writable = !kind.read_only;
    let mut items: Vec<Option<(String, String, CtxAction)>> = vec![Some((s("Open"), String::new(), CtxAction::Open))];
    if kind.is_dir || kind.is_zip {
        items.push(Some((s("Open in new tab"), String::new(), CtxAction::OpenNewTab)));
        items.push(Some((s("Open beside"), String::new(), CtxAction::OpenBeside)));
        items.push(Some((s("Add/remove favorite"), String::new(), CtxAction::Favorite)));
    }
    if kind.is_zip {
        items.push(Some((s("Extract here"), String::new(), CtxAction::ExtractHere)));
    }
    items.extend([
        Some((s("Preview (linked)"), String::new(), CtxAction::Preview)),
        Some((s("Terminal here"), String::new(), CtxAction::Terminal)),
        Some((s("Search here"), String::new(), CtxAction::SearchHere)),
        None,
        Some((s("Copy"), s("Ctrl+C"), CtxAction::Copy)),
    ]);
    if writable {
        items.push(Some((s("Cut"), s("Ctrl+X"), CtxAction::Cut)));
    }
    if let Some(name) = linked {
        items.push(Some((
            format!("Copy to “{name}”"),
            sc.hint(Action::CopyToLinked),
            CtxAction::CopyToLinked,
        )));
        if writable {
            items.push(Some((
                format!("Move to “{name}”"),
                sc.hint(Action::MoveToLinked),
                CtxAction::MoveToLinked,
            )));
        }
    }
    if tags_on && writable {
        items.push(Some((s("Tags…"), sc.hint(Action::EditTags), CtxAction::Tags)));
    }
    items.push(Some((s("Copy path"), String::new(), CtxAction::CopyPath)));
    if writable {
        items.push(Some((s("Rename"), sc.hint(Action::Rename), CtxAction::Rename)));
        items.push(Some((s("Delete"), sc.hint(Action::Delete), CtxAction::Delete)));
    }
    items.extend([
        None,
        Some((s("Show in Explorer"), String::new(), CtxAction::Reveal)),
        Some((s("Show more options"), s("Shift+right-click"), CtxAction::ShellMenu)),
    ]);
    let mut r = None;
    if writable {
        r = new_menu(ui, sc, types).map(CtxAction::New);
        ui.separator();
    }
    for item in items {
        match item {
            Some((label, hint, a)) => {
                if menu_item(ui, &label, &hint).clicked() {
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
        if self.tags_on != cx.config.settings.tags_enabled {
            self.tags_on = cx.config.settings.tags_enabled;
            self.tag_edit = None;
            self.meta_error = None;
            self.reload();
        }
        self.linked_target = cx.linked_folders.first().cloned();
        self.poll_loading();
        if let Some(rx) = &self.watch_rx
            && let Ok((path, w)) = rx.try_recv()
        {
            self.watch_rx = None;
            if fsutil::same_path(&path, &self.path) {
                self.watcher = Some(w);
            }
        }
        self.poll_shell_menu();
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

        let view_rect = ui.max_rect();
        self.toolbar(ui, cx);
        ui.add_space(2.0);

        // Background: context menu for the folder itself.
        let bg = ui.interact(ui.available_rect_before_wrap(), ui.scope_id().with("bg"), Sense::click());
        let mut bg_action = None;
        let sc = cx.shortcuts;
        let mut bg_new: Option<NewItem> = None;
        let read_only = self.read_only;
        let shift_click = bg.secondary_clicked() && ui.input(|i| i.modifiers.shift);
        if shift_click {
            bg_action = Some(9);
        }
        let undo_label = undo::peek_label();
        let menu = |ui: &mut egui::Ui| {
            if !read_only {
                bg_new = new_menu(ui, sc, &cx.config.settings.new_file_types);
            }
            let has_clip = fsutil::clipboard().lock().unwrap().is_some();
            if ui
                .add_enabled(has_clip && !read_only, egui::Button::new("Paste").shortcut_text("Ctrl+V"))
                .clicked()
            {
                bg_action = Some(1);
                ui.close();
            }
            let undo_text = undo_label.clone().unwrap_or_else(|| "Undo".into());
            if ui
                .add_enabled(
                    undo_label.is_some(),
                    egui::Button::new(undo_text).shortcut_text(sc.hint(Action::Undo)),
                )
                .clicked()
            {
                bg_action = Some(8);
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
            if cx.config.settings.tags_enabled && !read_only {
                ui.separator();
                if ui.button("Tags of this folder…").clicked() {
                    bg_action = Some(6);
                    ui.close();
                }
            }
            ui.separator();
            if !read_only
                && ui
                    .button(format!("Delete {} files here…", meta::FILE_NAME))
                    .on_hover_text("Find and delete FileForge's data files in this folder and all its subfolders (asks first)")
                    .clicked()
            {
                bg_action = Some(7);
                ui.close();
            }
            if menu_item(ui, "Show more options", "Shift+right-click").clicked() {
                bg_action = Some(9);
                ui.close();
            }
        };
        if !shift_click {
            bg.context_menu(menu);
        }
        match bg_new {
            Some(NewItem::Folder) => self.new_folder(),
            Some(NewItem::File(k)) => {
                if let Some(t) = cx.config.settings.new_file_types.get(k) {
                    self.new_file(t);
                }
            }
            None => {}
        }
        let dir = self.path.clone();
        match bg_action {
            Some(1) => self.paste(None),
            Some(2) => cx.open_view("terminal", &dir, None, Placement::SplitBelow),
            Some(3) => cx.open_view("search", &dir, None, Placement::Tab),
            Some(4) => self.reload(),
            Some(5) => self.ctx.copy_text(dir.to_string_lossy().into_owned()),
            Some(6) => {
                self.tag_edit = Some(TagEdit {
                    items: vec![(dir.clone(), true)],
                    input: String::new(),
                    focus_frames: 0,
                });
            }
            Some(7) => cx.clean_meta(&dir),
            Some(8) => undo::undo_last(self.tags_on),
            Some(9) => {
                let extended = shift_click || ui.input(|i| i.modifiers.shift);
                self.request_shell_menu(Vec::new(), extended);
            }
            _ => {}
        }

        let status_h = 20.0;
        let table_h = (ui.available_height() - status_h - 4.0).max(40.0);
        let page = if let Some(err) = self.error.clone() {
            self.error_panel(ui, &err, table_h);
            10
        } else {
            self.table(ui, cx, table_h).unwrap_or(10)
        };

        self.drop_zone(ui, view_rect);
        self.tag_dialog(&ui.ctx().clone());
        self.conflict_dialog(&ui.ctx().clone());

        // Keyboard only when this view is active and nobody else has focus.
        let nobody_focused = ui.memory(|m| m.focused().is_none());
        if cx.is_active
            && nobody_focused
            && self.rename.is_none()
            && self.address_edit.is_none()
            && self.tag_edit.is_none()
            && self.conflict.is_none()
        {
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
            if self.tags_on && !self.meta.own.tags.is_empty() {
                ui.separator();
                ui.spacing_mut().item_spacing.x = 3.0;
                ui.label(RichText::new("This folder:").small().weak());
                for t in &self.meta.own.tags {
                    tag_label(ui, t);
                }
            }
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
        if !self.pending_tags.is_empty() {
            cx.tags_seen(std::mem::take(&mut self.pending_tags));
        }
    }

    fn on_link(&mut self, from_kind: &str, ev: &LinkEvent) {
        if from_kind == "files" {
            // Two linked folder views don't mirror each other; they are copy/move
            // targets for each other instead (see ViewCtx::linked_folders).
            return;
        }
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

/// Drag-and-drop payload while a column header is being moved.
struct ColumnDrag(ColumnId);

fn sort_key(id: ColumnId) -> Option<SortKey> {
    match id {
        ColumnId::Name => Some(SortKey::Name),
        ColumnId::Size => Some(SortKey::Size),
        ColumnId::Modified => Some(SortKey::Modified),
        ColumnId::Type => Some(SortKey::Type),
        ColumnId::Tags => None,
    }
}

/// Right-click on a column header, like Explorer: tick the columns to show.
fn columns_menu(ui: &mut egui::Ui, columns: &Columns, tags_on: bool) -> Option<Columns> {
    let mut out = None;
    let current = columns.normalized();
    for c in &current.0 {
        if c.id == ColumnId::Tags && !tags_on {
            continue;
        }
        let mut visible = c.visible;
        let r = ui.add_enabled(c.id != ColumnId::Name, egui::Checkbox::new(&mut visible, c.id.label()));
        if r.changed() {
            let mut n = current.clone();
            n.set_visible(c.id, visible);
            out = Some(n);
        }
    }
    ui.separator();
    if ui.button("Reset columns").clicked() {
        out = Some(Columns::default());
        ui.close();
    }
    out
}

/// Worker-thread part of a listing with tags on: reads this folder's
/// metadata (fixing up files renamed outside FileForge) and the own tags of
/// every subfolder.
fn load_tags(dir: &Path, entries: &[Entry]) -> TagLoad {
    let listing: Vec<(String, bool, u64, Option<u64>)> = entries
        .iter()
        .map(|e| (e.name.clone(), e.is_dir, e.size, meta::unix_secs(e.modified)))
        .collect();
    let folder = meta::update(dir, |m| {
        let changed = m.reconcile(&listing);
        (changed, m.clone())
    });
    let dirs = entries
        .iter()
        .filter(|e| e.is_dir)
        .filter_map(|e| {
            let tags = meta::load(&dir.join(&e.name)).ok()?.own.tags;
            (!tags.is_empty()).then(|| (e.name.clone(), tags))
        })
        .collect();
    (folder, dirs)
}

/// Colours of a tag (fill, outline, text); they follow the tag's name.
fn chip_colors(ui: &egui::Ui, tag: &str) -> (egui::Color32, egui::Color32, egui::Color32) {
    const HUES: [(u8, u8, u8); 8] = [
        (86, 156, 245),
        (80, 200, 120),
        (235, 87, 87),
        (240, 200, 70),
        (180, 120, 240),
        (60, 190, 200),
        (240, 140, 60),
        (220, 100, 170),
    ];
    let h = tag
        .to_lowercase()
        .bytes()
        .fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
    let (r, g, b) = HUES[h as usize % HUES.len()];
    let base = egui::Color32::from_rgb(r, g, b);
    let text = if ui.visuals().dark_mode {
        base.lerp_to_gamma(egui::Color32::WHITE, 0.45)
    } else {
        base.lerp_to_gamma(egui::Color32::BLACK, 0.45)
    };
    (base.gamma_multiply(0.22), base.gamma_multiply(0.6), text)
}

/// A clickable tag (in the tag dialog). With `removable` it shows a ✕.
pub(crate) fn tag_chip(ui: &mut egui::Ui, label: &str, tag: &str, removable: bool) -> egui::Response {
    let (fill, stroke, text) = chip_colors(ui, tag);
    let label = if removable { format!("{label}  ✕") } else { label.to_string() };
    let button = egui::Button::new(RichText::new(label).small().color(text))
        .fill(fill)
        .stroke(egui::Stroke::new(1.0, stroke))
        .corner_radius(8.0)
        .min_size(egui::vec2(0.0, 16.0));
    ui.add(button)
}

/// A tag for display only (clicks go to whatever is behind it, e.g. the row).
fn tag_label(ui: &mut egui::Ui, tag: &str) {
    let (fill, stroke, text) = chip_colors(ui, tag);
    egui::Frame::new()
        .fill(fill)
        .stroke(egui::Stroke::new(1.0, stroke))
        .corner_radius(8.0)
        .inner_margin(egui::Margin::symmetric(5, 0))
        .show(ui, |ui| {
            ui.add(egui::Label::new(RichText::new(tag).small().color(text)).selectable(false));
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clash_row_ticks_map_to_choices() {
        let dir = std::env::temp_dir().join(format!("ff_clashrow_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (dir.join("a.txt"), dir.join("b.txt"));
        std::fs::write(&a, "12345").unwrap();
        std::fs::write(&b, "1").unwrap();
        let mut r = ClashRow::new(&a, &b);
        assert_eq!(r.name, "b.txt");
        assert!(r.new_info.starts_with("5 B"), "{}", r.new_info);
        assert_eq!(r.choice(), fsutil::Conflict::Replace, "default: the new one replaces the old one");
        r.keep_old = true;
        assert_eq!(r.choice(), fsutil::Conflict::KeepBoth);
        r.keep_new = false;
        assert_eq!(r.choice(), fsutil::Conflict::Skip);
        r.keep_old = false;
        assert_eq!(r.choice(), fsutil::Conflict::Skip);
        std::fs::remove_dir_all(&dir).unwrap();
    }
    use crate::config::Config;

    /// Drives the real view headlessly: select a file, open the tag dialog,
    /// type a tag and press Enter.
    #[test]
    fn adding_a_tag_in_the_dialog_saves_it() {
        let dir = std::env::temp_dir().join(format!("ff_tagdlg_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "x").unwrap();

        let ctx = egui::Context::default();
        let mut config = Config::default();
        config.settings.tags_enabled = true;
        let shortcuts = Shortcuts::default();
        let mut view = FilesView::new(ctx.clone(), dir.clone());
        let frame = |view: &mut FilesView, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                events,
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 600.0))),
                ..Default::default()
            };
            let mut out = Vec::new();
            let mut full = ctx.run_ui(raw, |ui| {
                let mut link = None;
                let mut cx = ViewCtx {
                    tab_id: 1,
                    link: &mut link,
                    is_active: true,
                    config: &config,
                    shortcuts: &shortcuts,
                    linked_folders: Vec::new(),
                    out: &mut out,
                };
                view.ui(ui, &mut cx);
            });
            full.textures_delta.clear();
            out
        };
        for _ in 0..50 {
            frame(&mut view, vec![]);
            if view.loading.is_none() && !view.entries.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        view.selected = HashSet::from(["a.txt".to_string()]);
        view.open_tag_editor();
        assert!(view.tag_edit.is_some());
        frame(&mut view, vec![]);
        frame(&mut view, vec![egui::Event::Text("work".into())]);
        assert_eq!(view.tag_edit.as_ref().unwrap().input, "work", "typing reaches the field");
        let enter = |pressed| egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        frame(&mut view, vec![enter(true)]);
        frame(&mut view, vec![enter(false)]);
        assert_eq!(meta::tags_of(&dir.join("a.txt"), false).unwrap(), ["work"]);
        assert!(view.tag_edit.is_some(), "Enter keeps the dialog open for more tags");

        // Typed but not added with Enter: clicking outside the dialog still saves it.
        frame(&mut view, vec![egui::Event::Text("later".into())]);
        let corner = egui::pos2(5.0, 5.0);
        let click = |pressed| egui::Event::PointerButton {
            pos: corner,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        frame(&mut view, vec![egui::Event::PointerMoved(corner), click(true)]);
        frame(&mut view, vec![click(false)]);
        frame(&mut view, vec![]);
        assert!(view.tag_edit.is_none(), "clicking outside closes the dialog");
        assert_eq!(meta::tags_of(&dir.join("a.txt"), false).unwrap(), ["work", "later"]);

        // Esc closes without adding what was typed.
        view.open_tag_editor();
        frame(&mut view, vec![]);
        frame(&mut view, vec![egui::Event::Text("nope".into())]);
        let esc = egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        frame(&mut view, vec![esc]);
        assert!(view.tag_edit.is_none());
        assert_eq!(meta::tags_of(&dir.join("a.txt"), false).unwrap(), ["work", "later"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
