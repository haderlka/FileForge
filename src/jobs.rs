//! Long-running file operations (copy, move, delete, undo) and the progress
//! window that shows them.
//!
//! A worker thread creates a [`Job`] with [`start`], updates its counters
//! while it works and calls [`Job::finish`] at the end. The app draws every
//! job in [`window`]: quick ones never show up, anything that takes longer
//! than a moment gets a progress bar with speed, time left, Pause and
//! Cancel. A job that ends with problems stays in the window with the list
//! of errors and, where it helps, a button to retry with administrator
//! rights or to delete permanently.

use eframe::egui::{self, RichText};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Jobs that end sooner than this never show a window.
const SHOW_AFTER: Duration = Duration::from_millis(500);

pub struct Job {
    pub title: String,
    started: Instant,
    pub total_bytes: AtomicU64,
    pub done_bytes: AtomicU64,
    pub total_items: AtomicU64,
    pub done_items: AtomicU64,
    /// Still counting what there is to do.
    pub scanning: AtomicBool,
    current: Mutex<String>,
    cancel: AtomicBool,
    paused: AtomicBool,
    end: Mutex<Option<JobEnd>>,
}

/// How a job ended.
pub struct JobEnd {
    pub message: String,
    pub errors: Vec<String>,
    /// Something the user can do about the errors.
    pub retry: Option<Retry>,
}

/// Follow-up actions offered for a job that ended with problems.
#[derive(Clone, Debug)]
pub enum Retry {
    /// Run the failed items again through Windows' own copy engine, which
    /// asks for administrator rights where needed (like Explorer).
    Admin(crate::shell::AdminOp),
    /// Items on a drive without a Recycle Bin (network shares): delete them
    /// for good, after a second click to confirm.
    DeletePermanently(Vec<PathBuf>),
}

impl Job {
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Blocks while the job is paused; returns false if it was cancelled.
    pub fn checkpoint(&self) -> bool {
        while self.paused.load(Ordering::Relaxed) && !self.cancelled() {
            std::thread::sleep(Duration::from_millis(100));
        }
        !self.cancelled()
    }

    pub fn set_current(&self, s: impl Into<String>) {
        *self.current.lock().unwrap() = s.into();
    }

    pub fn add_total(&self, bytes: u64, items: u64) {
        self.total_bytes.fetch_add(bytes, Ordering::Relaxed);
        self.total_items.fetch_add(items, Ordering::Relaxed);
    }

    pub fn add_done(&self, bytes: u64, items: u64) {
        self.done_bytes.fetch_add(bytes, Ordering::Relaxed);
        self.done_items.fetch_add(items, Ordering::Relaxed);
    }

    /// Marks the job as done. Without errors it leaves the window; with
    /// errors it stays until closed. The message also goes to the status bar.
    pub fn finish(&self, end: JobEnd) {
        crate::fsutil::report(end.message.clone());
        *self.end.lock().unwrap() = Some(end);
        repaint();
    }

    fn is_finished(&self) -> bool {
        self.end.lock().unwrap().is_some()
    }
}

fn registry() -> &'static Mutex<Vec<Arc<Job>>> {
    static J: OnceLock<Mutex<Vec<Arc<Job>>>> = OnceLock::new();
    J.get_or_init(|| Mutex::new(Vec::new()))
}

fn ctx_cell() -> &'static OnceLock<egui::Context> {
    static C: OnceLock<egui::Context> = OnceLock::new();
    &C
}

/// Lets worker threads wake the UI (called once at start-up).
pub fn set_ctx(ctx: &egui::Context) {
    let _ = ctx_cell().set(ctx.clone());
}

pub fn repaint() {
    if let Some(c) = ctx_cell().get() {
        c.request_repaint();
    }
}

/// Registers a new job and returns it; the caller does the work.
pub fn start(title: impl Into<String>) -> Arc<Job> {
    let job = Arc::new(Job {
        title: title.into(),
        started: Instant::now(),
        total_bytes: AtomicU64::new(0),
        done_bytes: AtomicU64::new(0),
        total_items: AtomicU64::new(0),
        done_items: AtomicU64::new(0),
        scanning: AtomicBool::new(false),
        current: Mutex::new(String::new()),
        cancel: AtomicBool::new(false),
        paused: AtomicBool::new(false),
        end: Mutex::new(None),
    });
    registry().lock().unwrap().push(job.clone());
    if let Some(c) = ctx_cell().get() {
        c.request_repaint_after(SHOW_AFTER);
    }
    job
}

/// Draws the progress window (bottom right) if any job is worth showing.
pub fn window(ctx: &egui::Context) {
    let jobs: Vec<Arc<Job>> = {
        let mut reg = registry().lock().unwrap();
        // Finished without errors: gone.
        reg.retain(|j| {
            j.end
                .lock()
                .unwrap()
                .as_ref()
                .is_none_or(|e| !e.errors.is_empty() || e.retry.is_some())
        });
        reg.iter()
            .filter(|j| j.is_finished() || j.started.elapsed() >= SHOW_AFTER)
            .cloned()
            .collect()
    };
    if registry().lock().unwrap().iter().any(|j| !j.is_finished()) {
        ctx.request_repaint_after(Duration::from_millis(150));
    }
    if jobs.is_empty() {
        return;
    }
    let mut close: Vec<*const Job> = Vec::new();
    let mut run: Vec<Retry> = Vec::new();
    egui::Window::new("File operations")
        .id(egui::Id::unique("ff_jobs"))
        .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-12.0, -12.0))
        .collapsible(true)
        .resizable(false)
        .default_width(400.0)
        .show(ctx, |ui| {
            ui.set_width(400.0);
            for (i, job) in jobs.iter().enumerate() {
                if i > 0 {
                    ui.separator();
                }
                ui.label(RichText::new(&job.title).strong());
                let end = job.end.lock().unwrap();
                match &*end {
                    None => running_job(ui, job),
                    Some(e) => {
                        ui.label(&e.message);
                        egui::ScrollArea::vertical()
                            .id_salt(Arc::as_ptr(job))
                            .max_height(110.0)
                            .show(ui, |ui| {
                                for err in &e.errors {
                                    ui.label(RichText::new(err).small().color(ui.visuals().warn_fg_color));
                                }
                            });
                        ui.horizontal(|ui| {
                            match &e.retry {
                                Some(Retry::Admin(op)) => {
                                    if ui
                                        .button("🛡 Retry with administrator rights")
                                        .on_hover_text(
                                            "Hands the failed items to Windows' own copy engine. Windows asks for \
                                             permission where it is needed, like in Explorer.",
                                        )
                                        .clicked()
                                    {
                                        run.push(Retry::Admin(op.clone()));
                                        close.push(Arc::as_ptr(job));
                                    }
                                }
                                Some(Retry::DeletePermanently(paths)) => {
                                    let armed_id = egui::Id::unique(("ff_perm_delete", Arc::as_ptr(job)));
                                    let armed = ui.data(|d| d.get_temp::<bool>(armed_id).unwrap_or(false));
                                    let label = if armed {
                                        format!("Click again: delete {} item(s) for good", paths.len())
                                    } else {
                                        "Delete permanently…".to_string()
                                    };
                                    let b = egui::Button::new(RichText::new(label).color(ui.visuals().error_fg_color));
                                    if ui
                                        .add(b)
                                        .on_hover_text("These items can't go to a Recycle Bin. Deleting them can't be undone.")
                                        .clicked()
                                    {
                                        if armed {
                                            run.push(Retry::DeletePermanently(paths.clone()));
                                            close.push(Arc::as_ptr(job));
                                        } else {
                                            ui.data_mut(|d| d.insert_temp(armed_id, true));
                                        }
                                    }
                                }
                                None => {}
                            }
                            if ui.button("Close").clicked() {
                                close.push(Arc::as_ptr(job));
                            }
                        });
                    }
                }
            }
        });
    if !close.is_empty() {
        registry().lock().unwrap().retain(|j| !close.contains(&Arc::as_ptr(j)));
    }
    for r in run {
        match r {
            Retry::Admin(op) => crate::shell::run_admin_op(op),
            Retry::DeletePermanently(paths) => crate::fsutil::delete_permanently(paths),
        }
    }
}

fn running_job(ui: &mut egui::Ui, job: &Job) {
    let total = job.total_bytes.load(Ordering::Relaxed);
    let done = job.done_bytes.load(Ordering::Relaxed).min(total);
    let items = job.total_items.load(Ordering::Relaxed);
    let done_items = job.done_items.load(Ordering::Relaxed);
    let paused = job.paused.load(Ordering::Relaxed);
    let fmt = crate::fsutil::format_size;
    if job.scanning.load(Ordering::Relaxed) {
        ui.add(egui::ProgressBar::new(0.0).animate(true).text("Counting files…"));
        ui.label(RichText::new(format!("{items} files, {} so far", fmt(total))).small().weak());
    } else if total > 0 {
        let frac = done as f32 / total as f32;
        let text = format!("{:.0} % · {} of {}", frac * 100.0, fmt(done), fmt(total));
        ui.add(egui::ProgressBar::new(frac).animate(!paused).text(text));
        let secs = job.started.elapsed().as_secs_f64().max(0.1);
        let speed = done as f64 / secs;
        let mut line = format!("{done_items} of {items} files");
        if speed > 0.0 && !paused {
            let left = (total - done) as f64 / speed;
            line += &format!(" · {}/s · {}", fmt(speed as u64), time_left(left));
        }
        ui.label(RichText::new(line).small().weak());
    } else {
        let text = if items > 0 {
            format!("{done_items} of {items}")
        } else {
            "Working…".into()
        };
        ui.add(
            egui::ProgressBar::new(if items > 0 { done_items as f32 / items as f32 } else { 0.0 })
                .animate(!paused)
                .text(text),
        );
    }
    let current = job.current.lock().unwrap().clone();
    if !current.is_empty() {
        ui.add(egui::Label::new(RichText::new(current).small().weak()).truncate());
    }
    ui.horizontal(|ui| {
        if ui.button(if paused { "▶ Resume" } else { "⏸ Pause" }).clicked() {
            job.paused.store(!paused, Ordering::Relaxed);
        }
        if job.cancelled() {
            ui.label(RichText::new("Cancelling…").weak());
        } else if ui
            .button("Cancel")
            .on_hover_text("Stops after the current file. What is done so far stays and can be undone with Ctrl+Z.")
            .clicked()
        {
            job.cancel.store(true, Ordering::Relaxed);
        }
    });
}

fn time_left(secs: f64) -> String {
    let s = secs.round() as u64;
    match s {
        0..=4 => "a few seconds left".into(),
        5..=59 => format!("about {s} s left"),
        60..=3599 => format!("about {} min left", s.div_ceil(60)),
        _ => format!("about {} h {} min left", s / 3600, (s % 3600) / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_left_reads_naturally() {
        assert_eq!(time_left(2.0), "a few seconds left");
        assert_eq!(time_left(42.0), "about 42 s left");
        assert_eq!(time_left(61.0), "about 2 min left");
        assert_eq!(time_left(3725.0), "about 1 h 2 min left");
    }

    #[test]
    fn pause_and_cancel() {
        let job = start("test");
        assert!(job.checkpoint());
        job.cancel.store(true, Ordering::Relaxed);
        job.paused.store(true, Ordering::Relaxed);
        assert!(!job.checkpoint(), "cancel wins over pause");
        job.finish(JobEnd {
            message: "done".into(),
            errors: vec![],
            retry: None,
        });
    }
}
