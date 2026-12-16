//! File preview: text (with line virtualisation), images, folder summary.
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
const MAX_IMAGE_SIDE: u32 = 2048;

enum Loaded {
    Text {
        text: String,
        lines: Vec<(usize, usize)>,
        truncated: bool,
    },
    Image(egui::ColorImage, (u32, u32)),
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
        };
        if let Some(p) = path {
            v.show(p);
        }
        v
    }

    fn show(&mut self, p: PathBuf) {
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
        std::thread::spawn(move || {
            let l = load(&p);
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
            Loaded::Dir { dirs, files, size } => Content::Dir { dirs, files, size },
            Loaded::Info(s) => Content::Info(s),
            Loaded::Error(s) => Content::Error(s),
        };
    }
}

fn load(p: &Path) -> Loaded {
    let md = match std::fs::metadata(p) {
        Ok(m) => m,
        Err(e) => return Loaded::Error(e.to_string()),
    };
    if md.is_dir() {
        return match fsutil::list_dir(p) {
            Ok(es) => Loaded::Dir {
                dirs: es.iter().filter(|e| e.is_dir).count(),
                files: es.iter().filter(|e| !e.is_dir).count(),
                size: es.iter().map(|e| e.size).sum(),
            },
            Err(e) => Loaded::Error(e.to_string()),
        };
    }
    let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "ico") {
        return match image::open(p) {
            Ok(img) => {
                let orig = (img.width(), img.height());
                let img = if img.width() > MAX_IMAGE_SIDE || img.height() > MAX_IMAGE_SIDE {
                    img.thumbnail(MAX_IMAGE_SIDE, MAX_IMAGE_SIDE)
                } else {
                    img
                };
                let rgba = img.to_rgba8();
                let size = [rgba.width() as usize, rgba.height() as usize];
                Loaded::Image(egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()), orig)
            }
            Err(e) => Loaded::Error(format!("Cannot decode image: {e}")),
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
                if matches!(self.content, Content::Text { .. }) {
                    ui.toggle_value(&mut self.wrap, "↩").on_hover_text("Wrap lines");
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

        match &self.content {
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
                ui.label(s);
            }
            Content::Dir { dirs, files, size } => {
                ui.label(format!(
                    "📁 Folder\n\n{dirs} folders, {files} files\n{} in files (not recursive)",
                    fsutil::format_size(*size)
                ));
            }
            Content::Image { tex, orig } => {
                let avail = ui.available_size();
                let ts = tex.resolution_vec2();
                let scale = (avail.x / ts.x).min(avail.y / ts.y).min(1.0);
                ui.label(RichText::new(format!("{} × {} px", orig.0, orig.1)).small().weak());
                ui.centered_and_justified(|ui| {
                    ui.add(egui::Image::new((tex.id(), ts * scale)));
                });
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

    fn on_link(&mut self, ev: &LinkEvent) {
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
