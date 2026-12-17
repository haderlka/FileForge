//! Settings window for the right-click "New ▸" menu: add, edit, reorder and
//! remove file types. Changes go straight into `Settings::new_file_types` and
//! are saved with the other settings (state.json).

use crate::config::NewFileType;
use eframe::egui::{self, RichText};
use std::path::PathBuf;

#[derive(Default)]
pub struct Editor {
    pub open: bool,
    /// Row whose contents/template are being edited.
    expanded: Option<usize>,
    /// "Reset to defaults" was clicked once; the next click resets.
    confirm_reset: bool,
}

enum RowOp {
    Up(usize),
    Down(usize),
    Remove(usize),
}

impl Editor {
    pub fn show(&mut self, ctx: &egui::Context, types: &mut Vec<NewFileType>) {
        if !self.open {
            return;
        }
        let mut open = true;
        egui::Window::new("New file types")
            .open(&mut open)
            .default_width(640.0)
            .resizable(true)
            .collapsible(false)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new("These appear under New ▸ in the right-click menu of a folder view. Changes are saved automatically.")
                        .weak(),
                );
                ui.add_space(4.0);
                let mut op = None;
                egui::ScrollArea::vertical()
                    .max_height(440.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.add_space(52.0);
                            ui.add_sized([150.0, 16.0], egui::Label::new(RichText::new("Menu label").strong()));
                            ui.add_sized([190.0, 16.0], egui::Label::new(RichText::new("File name").strong()));
                            ui.label(RichText::new("Contents").strong());
                        });
                        let n = types.len();
                        for (i, t) in types.iter_mut().enumerate() {
                            let problem = t.problem();
                            ui.horizontal(|ui| {
                                if ui
                                    .add_enabled(i > 0, egui::Button::new("⏶").small())
                                    .on_hover_text("Move up")
                                    .clicked()
                                {
                                    op = Some(RowOp::Up(i));
                                }
                                if ui
                                    .add_enabled(i + 1 < n, egui::Button::new("⏷").small())
                                    .on_hover_text("Move down")
                                    .clicked()
                                {
                                    op = Some(RowOp::Down(i));
                                }
                                ui.add(egui::TextEdit::singleline(&mut t.label).desired_width(140.0));
                                ui.add(egui::TextEdit::singleline(&mut t.file_name).desired_width(180.0));
                                let has_template = t.template.as_ref().is_some_and(|p| !p.as_os_str().is_empty());
                                let summary = if has_template {
                                    "Copy of a file".to_string()
                                } else if t.content.is_empty() {
                                    "Empty".to_string()
                                } else {
                                    format!("Text, {} line(s)", t.content.lines().count().max(1))
                                };
                                let expanded = self.expanded == Some(i);
                                if ui
                                    .selectable_label(expanded, format!("{summary} ✏"))
                                    .on_hover_text("Edit contents")
                                    .clicked()
                                {
                                    self.expanded = if expanded { None } else { Some(i) };
                                }
                                if ui.button("✕").on_hover_text("Remove").clicked() {
                                    op = Some(RowOp::Remove(i));
                                }
                                if let Some(p) = &problem {
                                    ui.colored_label(ui.visuals().warn_fg_color, "⚠")
                                        .on_hover_text(format!("Not shown in the menu: {p}"));
                                }
                            });
                            if self.expanded == Some(i) {
                                contents_editor(ui, t);
                            }
                        }
                    });
                if let Some(op) = op {
                    self.apply(op, types);
                }
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("➕ Add file type").clicked() {
                        types.push(NewFileType {
                            label: "My file type".into(),
                            file_name: "New File.txt".into(),
                            ..Default::default()
                        });
                        self.expanded = Some(types.len() - 1);
                    }
                    let reset = if self.confirm_reset {
                        "Click again to reset"
                    } else {
                        "Reset to defaults"
                    };
                    let r = ui.button(reset).on_hover_text("Replace the list with the built-in file types");
                    if r.clicked() {
                        if self.confirm_reset {
                            *types = NewFileType::defaults();
                            self.expanded = None;
                        }
                        self.confirm_reset = !self.confirm_reset;
                    } else if !r.hovered() && ui.input(|i| i.pointer.any_click()) {
                        self.confirm_reset = false;
                    }
                });
            });
        if !open {
            self.open = false;
            self.expanded = None;
            self.confirm_reset = false;
        }
    }

    fn apply(&mut self, op: RowOp, types: &mut Vec<NewFileType>) {
        match op {
            RowOp::Up(i) => {
                types.swap(i, i - 1);
                self.expanded = self.expanded.map(|e| {
                    if e == i {
                        i - 1
                    } else if e == i - 1 {
                        i
                    } else {
                        e
                    }
                });
            }
            RowOp::Down(i) => {
                types.swap(i, i + 1);
                self.expanded = self.expanded.map(|e| {
                    if e == i {
                        i + 1
                    } else if e == i + 1 {
                        i
                    } else {
                        e
                    }
                });
            }
            RowOp::Remove(i) => {
                types.remove(i);
                self.expanded = match self.expanded {
                    Some(e) if e == i => None,
                    Some(e) if e > i => Some(e - 1),
                    e => e,
                };
            }
        }
    }
}

/// Text to start with, or a template file to copy.
fn contents_editor(ui: &mut egui::Ui, t: &mut NewFileType) {
    egui::Frame::group(ui.style()).show(ui, |ui| {
        let mut use_template = t.template.is_some();
        ui.horizontal(|ui| {
            ui.radio_value(&mut use_template, false, "Start with this text");
            ui.radio_value(&mut use_template, true, "Copy a template file");
        });
        if use_template && t.template.is_none() {
            t.template = Some(PathBuf::new());
        } else if !use_template {
            t.template = None;
        }
        match &mut t.template {
            Some(path) => {
                let mut s = path.to_string_lossy().into_owned();
                ui.horizontal(|ui| {
                    ui.label("Template:");
                    if ui
                        .add(
                            egui::TextEdit::singleline(&mut s)
                                .hint_text(r"C:\path\to\template.docx")
                                .desired_width(f32::INFINITY),
                        )
                        .changed()
                    {
                        *path = PathBuf::from(s.trim().trim_matches('"'));
                    }
                });
                ui.label(
                    RichText::new(
                        "Any file works, e.g. an empty Word, Excel or PowerPoint file you saved yourself. \
                         Tip: right-click it in a folder view → Copy path, then paste here.",
                    )
                    .small()
                    .weak(),
                );
            }
            None => {
                ui.add(
                    egui::TextEdit::multiline(&mut t.content)
                        .code_editor()
                        .desired_rows(6)
                        .desired_width(f32::INFINITY)
                        .hint_text("(empty file)"),
                );
            }
        }
    });
}
