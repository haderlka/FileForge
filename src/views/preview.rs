//! File preview: text (with line virtualisation), Markdown (rendered), PDF,
//! images (zoom/pan, many formats), folder summary.
//! Link it to a file view and it follows the selection. Reloads when the
//! previewed file changes on disk.

use crate::fsutil;
use crate::plugin::{LinkEvent, View, ViewCtx, ViewFactory, ViewInit};
use crossbeam_channel::{Receiver, unbounded};
use eframe::egui::{self, RichText};
use notify::{RecursiveMode, Watcher};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const MAX_TEXT: usize = 2 * 1024 * 1024;
/// Larger images are scaled down to this (keeps zooming sharp, memory bounded).
const MAX_IMAGE_SIDE: u32 = 4096;

enum Loaded {
    Text {
        text: String,
        lines: Vec<(usize, usize)>,
        truncated: bool,
    },
    Image(egui::ColorImage, (u32, u32)),
    Pdf(super::pdf::PdfDoc),
    Dir {
        dirs: usize,
        files: usize,
        size: u64,
    },
    Info(String),
    Error(String),
}

enum Content {
    Empty,
    Loading,
    Text {
        text: String,
        lines: Vec<(usize, usize)>,
        truncated: bool,
    },
    Image {
        tex: egui::TextureHandle,
        orig: (u32, u32),
    },
    Pdf(super::pdf::PdfDoc),
    Dir {
        dirs: usize,
        files: usize,
        size: u64,
    },
    Info(String),
    Error(String),
}

pub struct PreviewView {
    ctx: egui::Context,
    path: Option<PathBuf>,
    content: Content,
    rx: Option<Receiver<(u64, Loaded)>>,
    generation: u64,
    watcher: Option<notify::RecommendedWatcher>,
    dirty: Arc<AtomicBool>,
    wrap: bool,
    /// Markdown: show the source instead of the rendered page.
    md_source: bool,
    md_cache: egui_commonmark::CommonMarkCache,
    /// Image zoom in screen pixels per image pixel; None = fit to the view.
    zoom: Option<f32>,
    /// Image offset from centred, in points.
    pan: egui::Vec2,
}

impl PreviewView {
    pub fn new(ctx: egui::Context, path: Option<PathBuf>) -> Self {
        let mut v = Self {
            ctx,
            path: None,
            content: Content::Empty,
            rx: None,
            generation: 0,
            watcher: None,
            dirty: Arc::new(AtomicBool::new(false)),
            wrap: false,
            md_source: false,
            md_cache: Default::default(),
            zoom: None,
            pan: egui::Vec2::ZERO,
        };
        if let Some(p) = path {
            v.show(p);
        }
        v
    }

    fn show(&mut self, p: PathBuf) {
        if self.path.as_ref() != Some(&p) {
            self.zoom = None; // new picture: start fitted
            self.pan = egui::Vec2::ZERO;
        }
        self.path = Some(p.clone());
        self.watch(&p);
        self.load();
    }

    fn watch(&mut self, p: &Path) {
        self.watcher = None;
        let dirty = self.dirty.clone();
        let ctx = self.ctx.clone();
        if let Ok(mut w) = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if res.is_ok() {
                dirty.store(true, Ordering::Relaxed);
                ctx.request_repaint_after(Duration::from_millis(150));
            }
        }) && w.watch(p, RecursiveMode::NonRecursive).is_ok()
        {
            self.watcher = Some(w);
        }
    }

    fn load(&mut self) {
        let Some(p) = self.path.clone() else { return };
        self.generation += 1;
        let generation = self.generation;
        let (tx, rx) = unbounded();
        let ctx = self.ctx.clone();
        let ctx2 = ctx.clone();
        std::thread::spawn(move || {
            let l = load(&p, &ctx2);
            let _ = tx.send((generation, l));
            ctx.request_repaint();
        });
        self.rx = Some(rx);
        if matches!(self.content, Content::Empty | Content::Error(_)) {
            self.content = Content::Loading;
        }
    }

    fn poll(&mut self) {
        let Some(rx) = &self.rx else { return };
        let Ok((g, l)) = rx.try_recv() else { return };
        self.rx = None;
        if g != self.generation {
            return;
        }
        self.content = match l {
            Loaded::Text { text, lines, truncated } => Content::Text { text, lines, truncated },
            Loaded::Image(img, orig) => {
                let tex = self.ctx.load_texture("preview", img, egui::TextureOptions::LINEAR);
                Content::Image { tex, orig }
            }
            Loaded::Pdf(doc) => Content::Pdf(doc),
            Loaded::Dir { dirs, files, size } => Content::Dir { dirs, files, size },
            Loaded::Info(s) => Content::Info(s),
            Loaded::Error(s) => Content::Error(s),
        };
    }
}

fn is_markdown(p: &Path) -> bool {
    p.extension()
        .is_some_and(|e| matches!(e.to_string_lossy().to_lowercase().as_str(), "md" | "markdown" | "mdown" | "mkd"))
}

fn load(p: &Path, ctx: &egui::Context) -> Loaded {
    // Zip files show what they hold; files inside one are extracted to a
    // temporary folder first (up to a size that makes sense for a preview).
    let in_zip = crate::zipfs::is_inside(p);
    if in_zip && !crate::zipfs::is_folder(p) {
        const MAX_EXTRACT: u64 = 256 * 1024 * 1024;
        return match crate::zipfs::total_size(p) {
            Ok((size, _)) if size > MAX_EXTRACT => {
                Loaded::Error(format!("{} inside a zip file: too big to preview", fsutil::format_size(size)))
            }
            _ => match crate::zipfs::extract_to_temp(p) {
                Ok(tmp) => load(&tmp, ctx),
                Err(e) => Loaded::Error(e.to_string()),
            },
        };
    }
    if in_zip || crate::zipfs::is_zip_file(p) || p.is_dir() {
        return match fsutil::list_dir(p) {
            Ok(es) => Loaded::Dir {
                dirs: es.iter().filter(|e| e.is_dir).count(),
                files: es.iter().filter(|e| !e.is_dir).count(),
                size: es.iter().map(|e| e.size).sum(),
            },
            Err(e) => Loaded::Error(fsutil::describe_error(&e)),
        };
    }
    let md = match std::fs::metadata(p) {
        Ok(m) => m,
        Err(e) => return Loaded::Error(fsutil::describe_error(&e)),
    };
    let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if ext == "pdf" {
        return match super::pdf::PdfDoc::open(p, ctx) {
            Ok(doc) => Loaded::Pdf(doc),
            Err(e) => Loaded::Error(e),
        };
    }
    if super::imaging::is_image(p) {
        return match super::imaging::decode(p, MAX_IMAGE_SIDE) {
            Ok((img, orig)) => Loaded::Image(img, orig),
            Err(e) => Loaded::Error(e),
        };
    }
    let mut buf = Vec::with_capacity(md.len().min(MAX_TEXT as u64) as usize);
    match std::fs::File::open(p) {
        Ok(f) => {
            if let Err(e) = f.take(MAX_TEXT as u64).read_to_end(&mut buf) {
                return Loaded::Error(e.to_string());
            }
        }
        Err(e) => return Loaded::Error(e.to_string()),
    }
    let sniff = &buf[..buf.len().min(8000)];
    if sniff.contains(&0) && !is_utf16(sniff) {
        return Loaded::Info(format!(
            "Binary file\n\nSize: {}\nModified: {}",
            fsutil::format_size(md.len()),
            fsutil::format_time(md.modified().ok())
        ));
    }
    let text = if is_utf16(sniff) {
        let u: Vec<u16> = buf[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&u)
    } else {
        String::from_utf8_lossy(buf.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&buf)).into_owned()
    };
    let mut lines = Vec::new();
    let mut start = 0;
    for (i, b) in text.bytes().enumerate() {
        if b == b'\n' {
            let end = if i > start && text.as_bytes()[i - 1] == b'\r' { i - 1 } else { i };
            lines.push((start, end));
            start = i + 1;
        }
    }
    lines.push((start, text.len()));
    Loaded::Text {
        text,
        lines,
        truncated: md.len() as usize > MAX_TEXT,
    }
}

fn is_utf16(b: &[u8]) -> bool {
    b.len() >= 2 && b[0] == 0xFF && b[1] == 0xFE
}

/// Picture with zoom (wheel, about the pointer), pan (drag) and
/// fit / actual-size toggle (double-click).
fn image_view(ui: &mut egui::Ui, tex: &egui::TextureHandle, orig: (u32, u32), zoom: &mut Option<f32>, pan: &mut egui::Vec2) {
    let ppp = ui.ctx().pixels_per_point();
    let ts = tex.resolution_vec2(); // texture pixels (may be scaled down from orig)
    let down = orig.0 as f32 / ts.x.max(1.0); // original pixels per texture pixel
    let (rect, resp) = ui.allocate_exact_size(ui.available_size(), egui::Sense::click_and_drag());
    // Points per texture pixel for a given zoom (screen pixels per original pixel).
    let pts = |z: f32| z * down / ppp;
    let fit_zoom = ((rect.width() / ts.x).min(rect.height() / ts.y) * ppp / down).min(1.0);
    let mut z = zoom.unwrap_or(fit_zoom);

    if resp.hovered() {
        let scroll = ui.input(|i| i.smooth_scroll_delta.y + i.zoom_delta().ln() * 200.0);
        if scroll != 0.0 {
            let new_z = (z * (scroll / 200.0).exp()).clamp(fit_zoom.min(0.05), 32.0);
            // Keep the point under the pointer still.
            if let Some(p) = resp.hover_pos() {
                let c = rect.center() + *pan;
                *pan += (p - c) * (1.0 - new_z / z);
            }
            z = new_z;
            *zoom = Some(z);
        }
    }
    if resp.dragged() {
        *pan += resp.drag_delta();
        if zoom.is_none() {
            *zoom = Some(z);
        }
    }
    if resp.double_clicked() {
        if zoom.is_none() {
            *zoom = Some(1.0);
            // Zoom in on the clicked spot (it stays under the pointer).
            if let Some(p) = resp.interact_pointer_pos() {
                *pan = (p - rect.center()) * (1.0 - 1.0 / z);
            }
        } else {
            *zoom = None;
            *pan = egui::Vec2::ZERO;
        }
        z = zoom.unwrap_or(fit_zoom);
    }
    if zoom.is_none() {
        *pan = egui::Vec2::ZERO;
    }

    let size = ts * pts(z);
    // Don't let the picture be dragged out of sight.
    let max_pan = ((size - rect.size()) * 0.5).max(egui::Vec2::ZERO) + rect.size() * 0.25;
    *pan = pan.clamp(-max_pan, max_pan);
    let img_rect = egui::Rect::from_center_size(rect.center() + *pan, size);
    let painter = ui.painter_at(rect);
    // Checkerboard behind transparent pictures.
    let cell = 10.0;
    let (a, b) = if ui.visuals().dark_mode {
        (egui::Color32::from_gray(42), egui::Color32::from_gray(54))
    } else {
        (egui::Color32::from_gray(235), egui::Color32::from_gray(250))
    };
    let board = img_rect.intersect(rect);
    painter.rect_filled(board, 0.0, a);
    let (mut y, mut row) = (img_rect.top(), 0);
    while y < board.bottom() {
        let mut x = img_rect.left() + if row % 2 == 1 { cell } else { 0.0 };
        while x < board.right() {
            let r = egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(cell, cell)).intersect(board);
            if r.is_positive() {
                painter.rect_filled(r, 0.0, b);
            }
            x += cell * 2.0;
        }
        y += cell;
        row += 1;
    }
    let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
    painter.image(tex.id(), img_rect, uv, egui::Color32::WHITE);
    // Size and zoom, bottom left.
    let info = format!("{} × {} px · {:.0} %", orig.0, orig.1, z * 100.0);
    let galley = painter.layout_no_wrap(info, egui::FontId::proportional(11.0), ui.visuals().text_color());
    let at = rect.left_bottom() + egui::vec2(6.0, -6.0 - galley.size().y);
    painter.rect_filled(
        egui::Rect::from_min_size(at, galley.size()).expand(3.0),
        3.0,
        ui.visuals().extreme_bg_color.gamma_multiply(0.85),
    );
    painter.galley(at, galley, egui::Color32::PLACEHOLDER);
    if resp.hovered() {
        ui.ctx().set_cursor_icon(if resp.dragged() {
            egui::CursorIcon::Grabbing
        } else {
            egui::CursorIcon::Grab
        });
    }
}

impl View for PreviewView {
    fn kind(&self) -> &'static str {
        "preview"
    }

    fn title(&self) -> String {
        match &self.path {
            Some(p) => format!("👁 {}", p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()),
            None => "👁 Preview".into(),
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, cx: &mut ViewCtx<'_>) {
        self.poll();
        if self.dirty.swap(false, Ordering::Relaxed) {
            self.load();
        }
        ui.horizontal(|ui| {
            let label = self
                .path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| "Link me to a file view to preview its selection".into());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                cx.link_button(ui);
                let md = self.path.as_deref().is_some_and(is_markdown);
                if matches!(self.content, Content::Text { .. }) {
                    if md {
                        ui.toggle_value(&mut self.md_source, "</>").on_hover_text("Show Markdown source");
                    }
                    if !md || self.md_source {
                        ui.toggle_value(&mut self.wrap, "↩").on_hover_text("Wrap lines");
                    }
                }
                if matches!(self.content, Content::Image { .. }) {
                    let fit = self.zoom.is_none();
                    if ui
                        .selectable_label(fit, "Fit")
                        .on_hover_text("Fit to view (double-click the picture)")
                        .clicked()
                    {
                        self.zoom = None;
                        self.pan = egui::Vec2::ZERO;
                    }
                    if ui
                        .selectable_label(self.zoom == Some(1.0), "1:1")
                        .on_hover_text("Actual pixels")
                        .clicked()
                    {
                        self.zoom = Some(1.0);
                        self.pan = egui::Vec2::ZERO;
                    }
                }
                if let Some(path) = &self.path
                    && ui
                        .add(egui::Button::new("↗").frame(false))
                        .on_hover_text("Open with default app")
                        .clicked()
                {
                    fsutil::shell_open(path, &self.ctx);
                }
                ui.add(egui::Label::new(RichText::new(label).weak()).truncate());
            });
        });
        ui.separator();

        let md = self.path.as_deref().is_some_and(is_markdown);
        match &mut self.content {
            Content::Pdf(doc) => doc.ui(ui),
            Content::Text { text, .. } if md && !self.md_source => {
                egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                    egui_commonmark::CommonMarkViewer::new().show(ui, &mut self.md_cache, text);
                });
            }
            Content::Empty => {
                ui.centered_and_justified(|ui| ui.label(RichText::new("Nothing selected").weak()));
            }
            Content::Loading => {
                ui.centered_and_justified(|ui| ui.spinner());
            }
            Content::Error(e) => {
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
            Content::Info(s) => {
                ui.label(s.as_str());
            }
            Content::Dir { dirs, files, size } => {
                ui.label(format!(
                    "📁 Folder\n\n{dirs} folders, {files} files\n{} in files (not recursive)",
                    fsutil::format_size(*size)
                ));
            }
            Content::Image { tex, orig } => {
                image_view(ui, tex, *orig, &mut self.zoom, &mut self.pan);
            }
            Content::Text { text, lines, truncated } => {
                if *truncated {
                    ui.label(RichText::new("Showing first 2 MB").small().weak());
                }
                let font = egui::TextStyle::Monospace.resolve(ui.style());
                let row_h = ui.fonts_mut(|f| f.row_height(&font));
                let gutter = format!("{}", lines.len()).len();
                if self.wrap {
                    egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                        ui.add(egui::Label::new(RichText::new(text.as_str()).monospace()).wrap());
                    });
                } else {
                    egui::ScrollArea::both()
                        .auto_shrink(false)
                        .show_rows(ui, row_h, lines.len(), |ui, range| {
                            for i in range {
                                let (s, e) = lines[i];
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 8.0;
                                    ui.label(RichText::new(format!("{:>gutter$}", i + 1)).monospace().weak());
                                    ui.add(egui::Label::new(RichText::new(&text[s..e]).monospace()).extend());
                                });
                            }
                        });
                }
            }
        }
    }

    fn on_link(&mut self, _from_kind: &str, ev: &LinkEvent) {
        if let LinkEvent::Select(Some(p)) = ev
            && self.path.as_deref() != Some(p.as_path())
        {
            self.show(p.clone());
        }
    }

    fn save_state(&self) -> serde_json::Value {
        serde_json::json!({ "path": self.path })
    }
}

pub struct PreviewFactory;

impl ViewFactory for PreviewFactory {
    fn kind(&self) -> &'static str {
        "preview"
    }
    fn display_name(&self) -> String {
        "Preview".into()
    }
    fn icon(&self) -> &'static str {
        "👁"
    }
    fn create(&self, init: ViewInit) -> Box<dyn View> {
        Box::new(PreviewView::new(init.ctx, init.extra.map(PathBuf::from)))
    }
    fn restore(&self, state: &serde_json::Value, init: ViewInit) -> Box<dyn View> {
        let p = state.get("path").and_then(|p| p.as_str()).map(PathBuf::from).filter(|p| p.exists());
        Box::new(PreviewView::new(init.ctx, p))
    }
}
