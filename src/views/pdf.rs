//! PDF preview using the PDF renderer built into Windows 10/11
//! (`Windows.Data.Pdf`), so nothing extra has to be shipped.
//!
//! A worker thread owns the document and renders single pages on request.
//! The view only renders the pages that are on screen (plus a little ahead)
//! and drops textures of pages far away, so big PDFs stay cheap.

use crossbeam_channel::{Receiver, Sender, unbounded};
use eframe::egui::{self, RichText};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Rendered page widths are rounded to steps of this many pixels, so small
/// resizes don't re-render everything.
const WIDTH_STEP: u32 = 300;
const GAP: f32 = 10.0;

type PageResult = (usize, u32, Result<egui::ColorImage, String>);

pub struct PdfDoc {
    /// Page sizes in PDF points (width, height).
    sizes: Vec<(f32, f32)>,
    req: Sender<(usize, u32)>,
    resp: Receiver<PageResult>,
    /// page -> (texture, rendered width)
    pages: HashMap<usize, (egui::TextureHandle, u32)>,
    requested: HashSet<(usize, u32)>,
    errors: HashMap<usize, String>,
}

impl PdfDoc {
    /// Opens the file on a worker thread and waits for the page sizes.
    pub fn open(path: &Path, ctx: &egui::Context) -> Result<Self, String> {
        let (req_tx, req_rx) = unbounded::<(usize, u32)>();
        let (resp_tx, resp_rx) = unbounded::<PageResult>();
        let (sizes_tx, sizes_rx) = crossbeam_channel::bounded(1);
        let path = path.to_path_buf();
        let ctx = ctx.clone();
        std::thread::Builder::new()
            .name("pdf-render".into())
            .spawn(move || worker(&path, req_rx, resp_tx, sizes_tx, ctx))
            .map_err(|e| e.to_string())?;
        let sizes = sizes_rx.recv().map_err(|_| "PDF renderer stopped".to_string())??;
        Ok(Self {
            sizes,
            req: req_tx,
            resp: resp_rx,
            pages: HashMap::new(),
            requested: HashSet::new(),
            errors: HashMap::new(),
        })
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        // Take finished pages.
        while let Ok((page, width, img)) = self.resp.try_recv() {
            self.requested.remove(&(page, width));
            match img {
                Ok(img) => {
                    let tex = ui.ctx().load_texture(format!("pdf-page-{page}"), img, egui::TextureOptions::LINEAR);
                    self.pages.insert(page, (tex, width));
                }
                Err(e) => {
                    self.errors.insert(page, e);
                }
            }
        }

        ui.label(RichText::new(format!("{} pages", self.sizes.len())).small().weak());
        let avail_w = (ui.available_width() - 12.0).max(100.0);
        let ppp = ui.ctx().pixels_per_point();
        let want_w = (((avail_w * ppp) as u32).div_ceil(WIDTH_STEP) * WIDTH_STEP).clamp(WIDTH_STEP, 2400);
        let heights: Vec<f32> = self.sizes.iter().map(|(w, h)| avail_w * h / w.max(1.0)).collect();
        let total_h: f32 = heights.iter().sum::<f32>() + GAP * heights.len() as f32;

        egui::ScrollArea::vertical().auto_shrink(false).show_viewport(ui, |ui, viewport| {
            ui.set_height(total_h);
            ui.set_width(avail_w);
            let origin = ui.min_rect().min;
            // Render what's visible plus one screen ahead/behind; forget the rest.
            let near = viewport.expand2(egui::vec2(0.0, viewport.height()));
            let keep = viewport.expand2(egui::vec2(0.0, viewport.height() * 3.0));
            let mut y = 0.0;
            let mut drop = Vec::new();
            for (i, h) in heights.iter().enumerate() {
                let local = egui::Rect::from_min_size(egui::pos2(0.0, y), egui::vec2(avail_w, *h));
                y += h + GAP;
                if !keep.intersects(local) {
                    drop.push(i);
                    continue;
                }
                let rect = local.translate(origin.to_vec2());
                let have = self.pages.get(&i);
                if near.intersects(local)
                    && have.is_none_or(|(_, w)| *w != want_w)
                    && !self.errors.contains_key(&i)
                    && self.requested.insert((i, want_w))
                {
                    let _ = self.req.send((i, want_w));
                }
                if !viewport.intersects(local) {
                    continue;
                }
                let painter = ui.painter();
                match (self.pages.get(&i), self.errors.get(&i)) {
                    (Some((tex, _)), _) => {
                        painter.image(
                            tex.id(),
                            rect,
                            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                            egui::Color32::WHITE,
                        );
                    }
                    (None, err) => {
                        painter.rect_filled(rect, 2.0, ui.visuals().faint_bg_color);
                        let msg = err.map_or_else(|| format!("Page {}", i + 1), |e| format!("Page {}: {e}", i + 1));
                        painter.text(
                            rect.center(),
                            egui::Align2::CENTER_CENTER,
                            msg,
                            egui::FontId::proportional(13.0),
                            ui.visuals().weak_text_color(),
                        );
                    }
                }
                painter.rect_stroke(
                    rect,
                    2.0,
                    egui::Stroke::new(1.0, ui.visuals().widgets.noninteractive.bg_stroke.color),
                    egui::StrokeKind::Outside,
                );
            }
            for i in drop {
                self.pages.remove(&i);
            }
        });
    }
}

#[cfg(windows)]
fn worker(
    path: &Path,
    req: Receiver<(usize, u32)>,
    resp: Sender<PageResult>,
    sizes_tx: Sender<Result<Vec<(f32, f32)>, String>>,
    ctx: egui::Context,
) {
    use windows::Data::Pdf::{PdfDocument, PdfPageRenderOptions};
    use windows::Storage::StorageFile;
    use windows::Storage::Streams::{DataReader, InMemoryRandomAccessStream};
    use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
    use windows::core::HSTRING;

    // SAFETY: plain WinRT initialisation for this thread.
    let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
    let open = || -> windows::core::Result<PdfDocument> {
        let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(path.as_os_str()))?.join()?;
        PdfDocument::LoadFromFileAsync(&file)?.join()
    };
    let doc = match open() {
        Ok(d) => d,
        Err(e) => {
            let msg = if e.code().0 as u32 == 0x8007_052B {
                "This PDF is password protected".to_string()
            } else {
                format!("Cannot open PDF: {}", e.message())
            };
            let _ = sizes_tx.send(Err(msg));
            return;
        }
    };
    let sizes = (|| -> windows::core::Result<Vec<(f32, f32)>> {
        (0..doc.PageCount()?)
            .map(|i| {
                let s = doc.GetPage(i)?.Size()?;
                Ok((s.Width, s.Height))
            })
            .collect()
    })();
    match sizes {
        Ok(s) => {
            let _ = sizes_tx.send(Ok(s));
        }
        Err(e) => {
            let _ = sizes_tx.send(Err(format!("Cannot read PDF: {}", e.message())));
            return;
        }
    }

    // Windows multiplies DestinationWidth by the display scaling (e.g. 1.4 at
    // 140 %). Learn that factor from the first render and ask for less.
    let scale = std::cell::Cell::new(1.0f32);
    let render = |page: usize, width: u32| -> Result<egui::ColorImage, String> {
        let dest = ((width as f32 / scale.get()).round() as u32).max(16);
        let png = (|| -> windows::core::Result<Vec<u8>> {
            let p = doc.GetPage(page as u32)?;
            let opts = PdfPageRenderOptions::new()?;
            opts.SetDestinationWidth(dest)?;
            let stream = InMemoryRandomAccessStream::new()?;
            p.RenderWithOptionsToStreamAsync(&stream, &opts)?.join()?;
            let size = stream.Size()? as u32;
            let reader = DataReader::CreateDataReader(&stream.GetInputStreamAt(0)?)?;
            reader.LoadAsync(size)?.join()?;
            let mut buf = vec![0u8; size as usize];
            reader.ReadBytes(&mut buf)?;
            Ok(buf)
        })()
        .map_err(|e| e.message().to_string())?;
        let img = image::load_from_memory(&png).map_err(|e| e.to_string())?.to_rgba8();
        scale.set(img.width() as f32 / dest as f32);
        Ok(egui::ColorImage::from_rgba_unmultiplied(
            [img.width() as usize, img.height() as usize],
            img.as_raw(),
        ))
    };

    // Serve requests until the view is gone (channel closed). Newest first:
    // when scrolling fast, what's on screen now matters most.
    while let Ok(first) = req.recv() {
        let mut queue = vec![first];
        queue.extend(req.try_iter());
        for (page, width) in queue.into_iter().rev() {
            if resp.send((page, width, render(page, width))).is_err() {
                return;
            }
            ctx.request_repaint();
        }
    }
}

#[cfg(not(windows))]
fn worker(
    _path: &Path,
    _req: Receiver<(usize, u32)>,
    _resp: Sender<PageResult>,
    sizes_tx: Sender<Result<Vec<(f32, f32)>, String>>,
    _ctx: egui::Context,
) {
    let _ = sizes_tx.send(Err("PDF preview needs Windows".into()));
}

#[cfg(test)]
mod tests {
    /// Needs Windows' PDF renderer and a sample file, so it only runs on demand:
    /// FILEFORGE_TEST_PDF=some.pdf cargo test pdf_renders -- --ignored
    #[test]
    #[ignore]
    fn pdf_renders() {
        let path = std::env::var("FILEFORGE_TEST_PDF").expect("set FILEFORGE_TEST_PDF");
        let ctx = eframe::egui::Context::default();
        let doc = super::PdfDoc::open(std::path::Path::new(&path), &ctx).expect("opens");
        assert!(!doc.sizes.is_empty());
        // Twice: the first render calibrates for the display scaling.
        doc.req.send((0, 600)).unwrap();
        doc.resp
            .recv_timeout(std::time::Duration::from_secs(20))
            .unwrap()
            .2
            .expect("renders");
        doc.req.send((1, 600)).unwrap();
        let (page, width, img) = doc.resp.recv_timeout(std::time::Duration::from_secs(20)).unwrap();
        let img = img.expect("renders");
        assert_eq!((page, width), (1, 600));
        assert!(img.resolution()[0].abs_diff(600) <= 2, "width {}", img.resolution()[0]);
        // Page 2 is landscape (842 x 595 pt).
        assert!(img.resolution()[0] > img.resolution()[1]);
        eprintln!("pages {:?}, page 2 rendered at {:?}", doc.sizes, img.resolution());
    }
}
