//! Recursive name search, streamed while it runs, using a parallel
//! directory walker (all CPU cores). No index yet: see README for the plan.
//!
//! Query syntax (space separated, all terms must match, case-insensitive):
//!   `report 2024`     substring terms
//!   `*.rs` / `a?c`    wildcard on the whole name
//!   `ext:rs,toml`     extension filter
//!   `type:dir` / `type:file`
//!   `#tax`            items with a tag starting with "tax" (needs tags enabled);
//!                     only the `.fileforge.json` files on the way are read

use crate::fsutil;
use crate::plugin::{LinkEvent, Placement, View, ViewCtx, ViewFactory, ViewInit};
use eframe::egui::{self, RichText, Sense};
use ignore::{WalkBuilder, WalkState};
use parking_lot::Mutex;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const MAX_HITS: usize = 200_000;

#[derive(Clone)]
struct Hit {
    path: PathBuf,
    is_dir: bool,
}

enum Term {
    Sub(String),
    Glob(Vec<char>),
    Ext(Vec<String>),
    Dirs,
    Files,
}

struct Matcher {
    terms: Vec<Term>,
    /// `#tag` terms (lowercase, without the #).
    tags: Vec<String>,
}

impl Matcher {
    fn parse(q: &str) -> Self {
        let tags = q
            .split_whitespace()
            .filter_map(|t| t.strip_prefix('#'))
            .filter(|t| !t.is_empty())
            .map(str::to_lowercase)
            .collect();
        let terms = q
            .split_whitespace()
            .filter(|t| !t.starts_with('#'))
            .map(|t| {
                let tl = t.to_lowercase();
                if let Some(e) = tl.strip_prefix("ext:") {
                    Term::Ext(e.split(',').map(|s| s.trim_start_matches('.').to_string()).collect())
                } else if tl == "type:dir" || tl == "type:folder" {
                    Term::Dirs
                } else if tl == "type:file" {
                    Term::Files
                } else if tl.contains('*') || tl.contains('?') {
                    Term::Glob(tl.chars().collect())
                } else {
                    Term::Sub(tl)
                }
            })
            .collect();
        Self { terms, tags }
    }

    /// Every `#tag` term matches the start of one of `tags`.
    fn tags_match(&self, tags: &[String]) -> bool {
        self.tags
            .iter()
            .all(|want| tags.iter().any(|t| t.to_lowercase().starts_with(want.as_str())))
    }

    /// Tag search: the matching items listed in one `.fileforge.json`
    /// (`file`), i.e. the folder itself and files in it.
    fn tag_hits(&self, file: &Path) -> Vec<Hit> {
        let Some(dir) = file.parent() else { return Vec::new() };
        let Ok(m) = crate::meta::load(dir) else { return Vec::new() };
        let mut out = Vec::new();
        let dir_name = dir.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        if self.tags_match(&m.own.tags) && self.is_match(&dir_name, true) {
            out.push(Hit {
                path: dir.to_path_buf(),
                is_dir: true,
            });
        }
        for (name, item) in &m.entries {
            let path = dir.join(name);
            if self.tags_match(&item.tags) && path.is_file() && self.is_match(&name.to_lowercase(), false) {
                out.push(Hit { path, is_dir: false });
            }
        }
        out
    }

    fn is_match(&self, name_lower: &str, is_dir: bool) -> bool {
        self.terms.iter().all(|t| match t {
            Term::Sub(s) => name_lower.contains(s.as_str()),
            Term::Glob(g) => glob(g, &name_lower.chars().collect::<Vec<_>>()),
            Term::Ext(es) => !is_dir && es.iter().any(|e| name_lower.rsplit_once('.').is_some_and(|(_, x)| x == e)),
            Term::Dirs => is_dir,
            Term::Files => !is_dir,
        })
    }
}

/// Iterative wildcard match (`*`, `?`) with backtracking on the last star.
fn glob(p: &[char], s: &[char]) -> bool {
    let (mut pi, mut si, mut star, mut mark) = (0, 0, None, 0);
    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = si;
            pi += 1;
        } else if let Some(st) = star {
            pi = st + 1;
            mark += 1;
            si = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

struct Job {
    cancel: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    scanned: Arc<AtomicUsize>,
    hits: Arc<Mutex<Vec<Hit>>>,
    started: Instant,
    finished_in: Arc<Mutex<Option<Duration>>>,
}

pub struct SearchView {
    ctx: egui::Context,
    root: PathBuf,
    query: String,
    job: Option<Job>,
    dirty_at: Option<Instant>,
    selected: Option<usize>,
    focus_query: bool,
}

impl SearchView {
    pub fn new(ctx: egui::Context, root: PathBuf) -> Self {
        Self {
            ctx,
            root,
            query: String::new(),
            job: None,
            dirty_at: None,
            selected: None,
            focus_query: true,
        }
    }

    fn start(&mut self) {
        if let Some(j) = self.job.take() {
            j.cancel.store(true, Ordering::Relaxed);
        }
        self.selected = None;
        if self.query.trim().is_empty() {
            return;
        }
        let matcher = Arc::new(Matcher::parse(&self.query));
        let job = Job {
            cancel: Arc::new(AtomicBool::new(false)),
            done: Arc::new(AtomicBool::new(false)),
            scanned: Arc::new(AtomicUsize::new(0)),
            hits: Arc::new(Mutex::new(Vec::new())),
            started: Instant::now(),
            finished_in: Arc::new(Mutex::new(None)),
        };
        let (cancel, done, scanned, hits, fin) = (
            job.cancel.clone(),
            job.done.clone(),
            job.scanned.clone(),
            job.hits.clone(),
            job.finished_in.clone(),
        );
        let root = self.root.clone();
        let ctx = self.ctx.clone();
        let started = job.started;
        std::thread::spawn(move || {
            let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(12);
            WalkBuilder::new(&root)
                .standard_filters(false)
                .follow_links(false)
                .threads(threads)
                .build_parallel()
                .run(|| {
                    let (cancel, scanned, hits, matcher) = (cancel.clone(), scanned.clone(), hits.clone(), matcher.clone());
                    let mut local = 0usize;
                    Box::new(move |res| {
                        if cancel.load(Ordering::Relaxed) {
                            return WalkState::Quit;
                        }
                        local += 1;
                        if local == 512 {
                            scanned.fetch_add(local, Ordering::Relaxed);
                            local = 0;
                        }
                        let Ok(e) = res else { return WalkState::Continue };
                        if e.depth() == 0 {
                            return WalkState::Continue;
                        }
                        let is_dir = e.file_type().is_some_and(|t| t.is_dir());
                        if !matcher.tags.is_empty() {
                            // Tag search: only the metadata files matter.
                            if !is_dir && e.file_name() == crate::meta::FILE_NAME {
                                let found = matcher.tag_hits(e.path());
                                let mut h = hits.lock();
                                h.extend(found);
                                if h.len() >= MAX_HITS {
                                    return WalkState::Quit;
                                }
                            }
                            return WalkState::Continue;
                        }
                        let name = e.file_name().to_string_lossy().to_lowercase();
                        if matcher.is_match(&name, is_dir) {
                            let mut h = hits.lock();
                            if h.len() >= MAX_HITS {
                                return WalkState::Quit;
                            }
                            h.push(Hit {
                                path: e.into_path(),
                                is_dir,
                            });
                        }
                        WalkState::Continue
                    })
                });
            *fin.lock() = Some(started.elapsed());
            done.store(true, Ordering::Relaxed);
            ctx.request_repaint();
        });
        self.job = Some(job);
    }

    fn hit(&self, i: usize) -> Option<Hit> {
        self.job.as_ref().and_then(|j| j.hits.lock().get(i).cloned())
    }

    fn activate(&mut self, i: usize, cx: &mut ViewCtx<'_>) {
        let Some(h) = self.hit(i) else { return };
        if h.is_dir {
            if cx.link.is_some() {
                cx.emit(LinkEvent::Navigate(h.path.clone()));
            } else {
                cx.open_view("files", &h.path, None, Placement::Tab);
            }
        } else {
            fsutil::shell_open(&h.path, &self.ctx);
        }
    }
}

impl View for SearchView {
    fn kind(&self) -> &'static str {
        "search"
    }

    fn title(&self) -> String {
        if self.query.is_empty() {
            "🔍 Search".into()
        } else {
            format!("🔍 {}", self.query)
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, cx: &mut ViewCtx<'_>) {
        // Search-as-you-type with a short debounce.
        if let Some(t) = self.dirty_at {
            if t.elapsed() >= Duration::from_millis(150) {
                self.dirty_at = None;
                self.start();
            } else {
                ui.ctx().request_repaint_after(Duration::from_millis(150));
            }
        }

        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                cx.link_button(ui);
                if ui
                    .button("🏠")
                    .on_hover_text("Search from your home folder (or link this view to follow a file view's folder)")
                    .clicked()
                {
                    self.root = fsutil::home_dir();
                    self.dirty_at = Some(Instant::now());
                }
                let r = ui.add(
                    egui::TextEdit::singleline(&mut self.query)
                        .hint_text("Search names…  e.g.  report *.pdf   ext:rs   type:dir   #tag")
                        .desired_width(ui.available_width()),
                );
                if self.focus_query {
                    r.request_focus();
                    self.focus_query = false;
                }
                if r.changed() {
                    self.dirty_at = Some(Instant::now());
                }
                if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    self.dirty_at = None;
                    self.start();
                }
            });
        });
        let root_label = format!("in {}", self.root.display());
        let (count, status) = match &self.job {
            Some(j) => {
                let n = j.hits.lock().len();
                let scanned = j.scanned.load(Ordering::Relaxed);
                let s = if j.done.load(Ordering::Relaxed) {
                    let t = j.finished_in.lock().unwrap_or_default();
                    format!("{n} found · {scanned}+ scanned · {:.2}s", t.as_secs_f32())
                } else {
                    ui.ctx().request_repaint_after(Duration::from_millis(100));
                    format!("{n} found · {scanned} scanned… · {:.1}s", j.started.elapsed().as_secs_f32())
                };
                (n, s)
            }
            None => (0, String::new()),
        };
        ui.horizontal(|ui| {
            ui.label(RichText::new(root_label).small().weak());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.job.as_ref().is_some_and(|j| !j.done.load(Ordering::Relaxed))
                    && ui.small_button("Stop").clicked()
                    && let Some(j) = &self.job
                {
                    j.cancel.store(true, Ordering::Relaxed);
                }
                ui.label(RichText::new(status).small());
            });
        });
        ui.separator();

        let row_h = 20.0;
        let mut clicked = None;
        let mut double = None;
        let mut menu_action: Option<(usize, u8)> = None;
        let weak = ui.visuals().weak_text_color();
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show_rows(ui, row_h, count, |ui, range| {
                let hits: Vec<Hit> = match &self.job {
                    Some(j) => {
                        let h = j.hits.lock();
                        h[range.start.min(h.len())..range.end.min(h.len())].to_vec()
                    }
                    None => vec![],
                };
                for (k, h) in hits.iter().enumerate() {
                    let i = range.start + k;
                    let name = h.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let parent = h.path.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
                    let icon = if h.is_dir { "📁" } else { "📄" };
                    let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), row_h), Sense::click());
                    if self.selected == Some(i) {
                        ui.painter().rect_filled(rect, 2.0, ui.visuals().selection.bg_fill);
                    } else if resp.hovered() {
                        ui.painter().rect_filled(rect, 2.0, ui.visuals().widgets.hovered.weak_bg_fill);
                    }
                    let mut job = egui::text::LayoutJob::default();
                    let fid = egui::TextStyle::Body.resolve(ui.style());
                    job.append(
                        &format!("{icon}  {name}"),
                        0.0,
                        egui::TextFormat::simple(fid.clone(), ui.visuals().text_color()),
                    );
                    job.append(&format!("   {parent}"), 0.0, egui::TextFormat::simple(fid, weak));
                    job.wrap.max_width = rect.width() - 8.0;
                    job.wrap.max_rows = 1;
                    job.wrap.break_anywhere = true;
                    let galley = ui.fonts_mut(|f| f.layout_job(job));
                    ui.painter().galley(
                        rect.left_center() + egui::vec2(4.0, -galley.size().y / 2.0),
                        galley,
                        ui.visuals().text_color(),
                    );
                    if resp.double_clicked() {
                        double = Some(i);
                    } else if resp.clicked() || resp.secondary_clicked() {
                        clicked = Some(i);
                    }
                    resp.context_menu(|ui| {
                        for (a, label) in [
                            (0u8, "Open"),
                            (1, "Show in folder (linked view)"),
                            (2, "Open folder in new tab"),
                            (3, "Copy path"),
                        ] {
                            if ui.button(label).clicked() {
                                menu_action = Some((i, a));
                                ui.close();
                            }
                        }
                    });
                }
            });
        if let Some(i) = clicked {
            self.selected = Some(i);
            if let Some(h) = self.hit(i) {
                cx.emit(LinkEvent::Select(Some(h.path)));
            }
        }
        if let Some(i) = double {
            self.activate(i, cx);
        }
        if let Some((i, a)) = menu_action
            && let Some(h) = self.hit(i)
        {
            let folder = if h.is_dir {
                h.path.clone()
            } else {
                h.path.parent().map(Path::to_path_buf).unwrap_or_default()
            };
            match a {
                0 => self.activate(i, cx),
                1 => cx.emit(LinkEvent::Select(Some(h.path.clone()))),
                2 => cx.open_view("files", &folder, None, Placement::Tab),
                _ => self.ctx.copy_text(h.path.to_string_lossy().into_owned()),
            }
        }
    }

    fn on_link(&mut self, _from_kind: &str, ev: &LinkEvent) {
        if let LinkEvent::Navigate(p) = ev
            && !fsutil::same_path(p, &self.root)
        {
            self.root = p.clone();
            if !self.query.trim().is_empty() {
                self.dirty_at = Some(Instant::now());
                self.ctx.request_repaint();
            }
        }
    }

    fn navigate(&mut self, path: &Path) -> bool {
        self.root = path.to_path_buf();
        self.dirty_at = Some(Instant::now());
        true
    }

    fn current_dir(&self) -> Option<PathBuf> {
        Some(self.root.clone())
    }

    fn save_state(&self) -> serde_json::Value {
        serde_json::json!({ "root": self.root, "query": self.query })
    }

    fn on_close(&mut self) {
        if let Some(j) = &self.job {
            j.cancel.store(true, Ordering::Relaxed);
        }
    }
}

pub struct SearchFactory;

impl ViewFactory for SearchFactory {
    fn kind(&self) -> &'static str {
        "search"
    }
    fn display_name(&self) -> String {
        "Search".into()
    }
    fn icon(&self) -> &'static str {
        "🔍"
    }
    /// `extra` is a query to run right away (e.g. "#tax" from the sidebar).
    fn create(&self, init: ViewInit) -> Box<dyn View> {
        let mut v = SearchView::new(init.ctx, init.dir);
        if let Some(q) = init.extra.filter(|q| !q.trim().is_empty()) {
            v.query = q;
            v.focus_query = false;
            v.start();
        }
        Box::new(v)
    }
    fn restore(&self, state: &serde_json::Value, init: ViewInit) -> Box<dyn View> {
        let root = state
            .get("root")
            .and_then(|p| p.as_str())
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .unwrap_or(init.dir);
        let mut v = SearchView::new(init.ctx, root);
        v.query = state.get("query").and_then(|q| q.as_str()).unwrap_or_default().to_string();
        v.focus_query = false;
        Box::new(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn matching() {
        let m = Matcher::parse("*.rs main");
        assert!(m.is_match("main.rs", false));
        assert!(!m.is_match("main.rsx", false));
        let m = Matcher::parse("ext:pdf,docx type:file");
        assert!(m.is_match("a.pdf", false));
        assert!(!m.is_match("a.pdf", true));
        assert!(Matcher::parse("a?c").is_match("abc", false));
    }

    #[test]
    fn tag_search_reads_metadata_files() {
        let root = std::env::temp_dir().join(format!("ff_tagsearch_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sub = root.join("Taxes 2025");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("invoice.pdf"), "x").unwrap();
        std::fs::write(sub.join("photo.jpg"), "x").unwrap();
        crate::meta::edit_tags(&sub.join("invoice.pdf"), false, |t| t.push("Tax".into())).unwrap();
        crate::meta::edit_tags(&sub.join("photo.jpg"), false, |t| t.push("holiday".into())).unwrap();
        crate::meta::edit_tags(&sub, true, |t| t.push("taxes".into())).unwrap();
        let file = crate::meta::file_in(&sub);

        let names = |q: &str| {
            let mut v: Vec<String> = Matcher::parse(q)
                .tag_hits(&file)
                .into_iter()
                .map(|h| h.path.file_name().unwrap().to_string_lossy().into_owned())
                .collect();
            v.sort();
            v
        };
        assert_eq!(names("#tax"), ["Taxes 2025", "invoice.pdf"], "prefix, case-insensitive");
        assert_eq!(names("#tax type:file"), ["invoice.pdf"]);
        assert_eq!(names("#tax ext:jpg"), Vec::<String>::new());
        assert_eq!(names("#holiday photo"), ["photo.jpg"]);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
