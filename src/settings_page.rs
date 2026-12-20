//! The Settings page. Modelled on VS Code's settings editor: it opens as a
//! tab (Ctrl+, or FileForge ▾ → Settings), has a search box on top, a table
//! of contents on the left and one scrolling list of settings on the right.
//! Every setting shows "Section: Title", a description and its control; a
//! bar on the left marks settings that differ from the default, with a
//! button to reset them. Changes apply immediately and are saved with the
//! rest of the state.

use crate::config::{Config, Settings, Theme};
use crate::meta;
use crate::plugin::{View, ViewCtx};
use crate::shortcuts::{Action, Shortcuts};
use eframe::egui::{self, RichText};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Section {
    Appearance,
    Sidebar,
    Files,
    Tags,
    Terminal,
    Startup,
    KeyboardShortcuts,
    NewFileTypes,
}

impl Section {
    const ALL: [Section; 8] = [
        Section::Appearance,
        Section::Sidebar,
        Section::Files,
        Section::Tags,
        Section::Terminal,
        Section::Startup,
        Section::KeyboardShortcuts,
        Section::NewFileTypes,
    ];

    fn title(self) -> &'static str {
        match self {
            Section::Appearance => "Appearance",
            Section::Sidebar => "Sidebar",
            Section::Files => "Files",
            Section::Tags => "Tags",
            Section::Terminal => "Terminal",
            Section::Startup => "Startup",
            Section::KeyboardShortcuts => "Keyboard Shortcuts",
            Section::NewFileTypes => "New File Types",
        }
    }
}

/// One entry of the list. The control is drawn by `SettingsPage::control`.
struct Item {
    id: &'static str,
    section: Section,
    title: &'static str,
    desc: &'static str,
    /// Extra words the search should find it by.
    keywords: &'static str,
}

const ITEMS: &[Item] = &[
    Item {
        id: "theme",
        section: Section::Appearance,
        title: "Color Theme",
        desc: "Dark, light, or follow the Windows setting.",
        keywords: "dark light mode colors",
    },
    Item {
        id: "show_sidebar",
        section: Section::Sidebar,
        title: "Visible",
        desc: "Show the sidebar with favorites, recent folders and drives.",
        keywords: "panel left",
    },
    Item {
        id: "show_favorites",
        section: Section::Sidebar,
        title: "Favorites",
        desc: "Show your pinned folders. Click ☆ in a folder view to pin its folder.",
        keywords: "star pinned",
    },
    Item {
        id: "show_recent",
        section: Section::Sidebar,
        title: "Recent Folders",
        desc: "Show the folders you visited last.",
        keywords: "history",
    },
    Item {
        id: "recent_count",
        section: Section::Sidebar,
        title: "Recent Folders: Count",
        desc: "How many recent folders to show.",
        keywords: "number history",
    },
    Item {
        id: "show_frequent",
        section: Section::Sidebar,
        title: "Frequent Folders",
        desc: "Show the folders you visit most often.",
        keywords: "history frecency",
    },
    Item {
        id: "frequent_count",
        section: Section::Sidebar,
        title: "Frequent Folders: Count",
        desc: "How many frequent folders to show.",
        keywords: "number history",
    },
    Item {
        id: "show_this_pc",
        section: Section::Sidebar,
        title: "This PC",
        desc: "Show your user folders (Desktop, Documents, Downloads, …) and drives.",
        keywords: "drives home",
    },
    Item {
        id: "show_tags",
        section: Section::Sidebar,
        title: "Tags",
        desc: "Show your tags; click one to find everything with it in the current folder and its subfolders. Only while tags are enabled.",
        keywords: "labels",
    },
    Item {
        id: "clear_history",
        section: Section::Sidebar,
        title: "History",
        desc: "Forget all visited folders (empties Recent and Frequent).",
        keywords: "clear privacy recent frequent",
    },
    Item {
        id: "show_hidden",
        section: Section::Files,
        title: "Show Hidden Files",
        desc: "Show hidden and system files and folders (shown dimmed).",
        keywords: "system dot",
    },
    Item {
        id: "tags_enabled",
        section: Section::Tags,
        title: "Enable Tags",
        desc: "Tag files and folders: right-click → Tags…, and type #tag in a folder view's filter box.",
        keywords: "labels fileforge.json metadata",
    },
    Item {
        id: "tags_refresh",
        section: Section::Tags,
        title: "Sidebar Tag List",
        desc: "Rebuild the tag list in the sidebar from the tags used in a folder and its subfolders (your user folder by default).",
        keywords: "refresh update scan sidebar",
    },
    Item {
        id: "tags_rename",
        section: Section::Tags,
        title: "Rename Tag",
        desc: "Rename a tag on all files and folders in a folder and its subfolders (your user folder by default).",
        keywords: "change edit",
    },
    Item {
        id: "tags_clean",
        section: Section::Tags,
        title: "Delete Tag Files",
        desc: "Delete every .fileforge.json in a folder and all its subfolders. The tags stored in them are lost.",
        keywords: "remove clean fileforge.json metadata",
    },
    Item {
        id: "default_shell",
        section: Section::Terminal,
        title: "Default Shell",
        desc: "The shell new terminals start with.",
        keywords: "powershell cmd bash console",
    },
    Item {
        id: "restore_session",
        section: Section::Startup,
        title: "Restore Session",
        desc: "Reopen the views, tabs and folders of the last session on start.",
        keywords: "layout tabs",
    },
    Item {
        id: "shortcuts",
        section: Section::KeyboardShortcuts,
        title: "Key Bindings",
        desc: "Click + and press the keys. Copy, cut, paste (Ctrl+C/X/V) and the arrow keys are fixed.",
        keywords: "keyboard shortcuts hotkeys keys",
    },
    Item {
        id: "new_types",
        section: Section::NewFileTypes,
        title: "New ▸ Menu",
        desc: "The file types under New ▸ in a folder's right-click menu.",
        keywords: "new file template create menu",
    },
];

/// Things the page asks the app to do.
pub enum Request {
    ApplyTheme(Theme),
    TagTool(crate::app::TagToolKind),
    OpenSettingsFolder,
    CleanMeta(PathBuf),
}

/// What the page may read and change while it draws.
pub struct Env<'a> {
    pub config: &'a mut Config,
    pub shortcuts: &'a mut Shortcuts,
    /// (label, id) of every terminal shell.
    pub shells: &'a [(String, Option<String>)],
    /// Folder of the last active folder view (default for "Delete Tag Files").
    pub active_dir: &'a Path,
    pub requests: &'a mut Vec<Request>,
}

#[derive(Default)]
pub struct SettingsPage {
    search: String,
    focus_search: bool,
    /// Scroll to this section on the next frame.
    jump_to: Option<Section>,
    /// Section at the top of the list (highlighted in the contents).
    current: Option<Section>,
    clean_dir: String,
    /// Tag chosen under "Rename Tag".
    rename_tag: String,
    pub shortcut_editor: crate::shortcuts::Editor,
    new_types: crate::new_types_editor::Editor,
    /// Set while drawing; lets the app notice when the page isn't visible.
    pub drawn: bool,
}

impl SettingsPage {
    /// Called when the page is opened (again).
    pub fn reveal(&mut self, section: Option<Section>) {
        self.jump_to = section;
        if section.is_none() {
            self.focus_search = true;
        }
    }

    fn matches(&self, item: &Item, env: &Env<'_>) -> bool {
        let q = self.search.trim().to_lowercase();
        if q.is_empty() {
            return true;
        }
        let hay = format!("{} {} {} {}", item.section.title(), item.title, item.desc, item.keywords).to_lowercase();
        if q.split_whitespace().all(|w| hay.contains(w)) {
            return true;
        }
        // The shortcut list is also found by an action's name or keys.
        item.id == "shortcuts"
            && Action::ALL.iter().any(|a| {
                a.label().to_lowercase().contains(&q) || env.shortcuts.combos(*a).iter().any(|c| c.to_string().to_lowercase().contains(&q))
            })
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, env: &mut Env<'_>) {
        self.drawn = true;
        if self.clean_dir.is_empty() {
            self.clean_dir = env.active_dir.to_string_lossy().into_owned();
        }
        let full = ui.available_rect_before_wrap();
        ui.scope_builder(egui::UiBuilder::new().max_rect(full.shrink2(egui::vec2(12.0, 8.0))), |ui| {
            // Top bar: search + settings file.
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .button("🗁 Settings folder")
                        .on_hover_text(Config::file().map(|f| f.display().to_string()).unwrap_or_default())
                        .clicked()
                    {
                        env.requests.push(Request::OpenSettingsFolder);
                    }
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut self.search)
                            .hint_text("🔍 Search settings")
                            .desired_width(ui.available_width()),
                    );
                    if self.focus_search {
                        r.request_focus();
                        self.focus_search = false;
                    }
                    if r.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        self.search.clear();
                    }
                });
            });
            ui.add_space(6.0);
            ui.separator();

            let visible: Vec<&Item> = ITEMS.iter().filter(|i| self.matches(i, env)).collect();
            let body = ui.available_rect_before_wrap();
            // Contents on the left, like VS Code; hidden when the tab is narrow.
            let toc_w = if body.width() > 640.0 { 170.0 } else { 0.0 };
            if toc_w > 0.0 {
                let toc = egui::Rect::from_min_size(body.min, egui::vec2(toc_w, body.height()));
                ui.scope_builder(egui::UiBuilder::new().max_rect(toc), |ui| {
                    ui.add_space(6.0);
                    for s in Section::ALL {
                        let any = visible.iter().any(|i| i.section == s);
                        let text = RichText::new(s.title());
                        let text = if any { text } else { text.weak() };
                        if ui
                            .add_enabled(
                                any,
                                egui::Button::selectable(self.current == Some(s), text).frame_when_inactive(false),
                            )
                            .clicked()
                        {
                            self.jump_to = Some(s);
                        }
                    }
                });
                ui.painter().vline(
                    body.min.x + toc_w + 6.0,
                    body.y_range(),
                    ui.visuals().widgets.noninteractive.bg_stroke,
                );
            }
            let list = egui::Rect::from_min_max(egui::pos2(body.min.x + toc_w + 14.0, body.min.y), body.max);
            ui.scope_builder(egui::UiBuilder::new().max_rect(list), |ui| {
                self.list(ui, env, &visible);
            });
        });
    }

    fn list(&mut self, ui: &mut egui::Ui, env: &mut Env<'_>, visible: &[&Item]) {
        if visible.is_empty() {
            ui.add_space(20.0);
            ui.label(RichText::new("No settings found").weak());
            return;
        }
        let jump = self.jump_to.take();
        let mut tops: Vec<(Section, f32)> = Vec::new();
        let out = egui::ScrollArea::vertical()
            .id_salt("settings_list")
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.set_max_width(ui.available_width().min(860.0));
                for s in Section::ALL {
                    let items: Vec<&&Item> = visible.iter().filter(|i| i.section == s).collect();
                    if items.is_empty() {
                        continue;
                    }
                    ui.add_space(10.0);
                    let h = ui.label(RichText::new(s.title()).size(20.0).strong());
                    tops.push((s, h.rect.top()));
                    if jump == Some(s) {
                        h.scroll_to_me(Some(egui::Align::TOP));
                    }
                    ui.add_space(4.0);
                    for item in items {
                        self.item(ui, env, item);
                    }
                }
                ui.add_space(ui.clip_rect().height() * 0.6); // lets the last section scroll to the top
            });
        // Current section = the last header at or above the top of the list.
        let top = out.inner_rect.top() + 24.0;
        self.current = tops.iter().rev().find(|(_, y)| *y <= top).or(tops.first()).map(|(s, _)| *s);
    }

    /// One setting: marker bar, "Section: Title", description, control.
    fn item(&mut self, ui: &mut egui::Ui, env: &mut Env<'_>, item: &Item) {
        let defaults = Settings::default();
        let modified = is_modified(item.id, env.config, &defaults);
        let r = egui::Frame::new()
            .inner_margin(egui::Margin {
                left: 12,
                right: 8,
                top: 6,
                bottom: 8,
            })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("{}: ", item.section.title())).strong().weak());
                    ui.label(RichText::new(item.title).strong());
                    if modified && ui.small_button("⟲").on_hover_text("Reset to the default").clicked() {
                        reset(item.id, env, &defaults);
                    }
                });
                self.control(ui, env, item);
            });
        let rect = r.response.rect;
        if r.response.hovered() || modified {
            let color = if modified {
                ui.visuals().selection.bg_fill
            } else {
                ui.visuals().widgets.hovered.bg_fill
            };
            ui.painter().rect_filled(
                egui::Rect::from_min_size(rect.min + egui::vec2(2.0, 4.0), egui::vec2(2.0, rect.height() - 8.0)),
                1.0,
                color,
            );
        }
    }

    fn control(&mut self, ui: &mut egui::Ui, env: &mut Env<'_>, item: &Item) {
        let st = &mut env.config.settings;
        let desc = |ui: &mut egui::Ui| {
            ui.label(RichText::new(item.desc).weak());
        };
        // Booleans: checkbox with the description next to it, like VS Code.
        let check = |ui: &mut egui::Ui, v: &mut bool| {
            ui.checkbox(v, RichText::new(item.desc).weak());
        };
        match item.id {
            "theme" => {
                desc(ui);
                let before = st.theme;
                egui::ComboBox::from_id_salt("theme")
                    .selected_text(theme_name(st.theme))
                    .show_ui(ui, |ui| {
                        for t in [Theme::System, Theme::Dark, Theme::Light] {
                            ui.selectable_value(&mut st.theme, t, theme_name(t));
                        }
                    });
                if st.theme != before {
                    env.requests.push(Request::ApplyTheme(st.theme));
                }
            }
            "show_sidebar" => check(ui, &mut st.show_sidebar),
            "show_favorites" => check(ui, &mut st.show_favorites),
            "show_recent" => check(ui, &mut st.show_recent),
            "show_frequent" => check(ui, &mut st.show_frequent),
            "show_this_pc" => check(ui, &mut st.show_this_pc),
            "show_tags" => check(ui, &mut st.show_tags),
            "recent_count" => {
                desc(ui);
                ui.add(egui::Slider::new(&mut st.recent_count, 3..=30));
            }
            "frequent_count" => {
                desc(ui);
                ui.add(egui::Slider::new(&mut st.frequent_count, 3..=30));
            }
            "clear_history" => {
                desc(ui);
                let n = env.config.visits.len();
                if ui
                    .add_enabled(n > 0, egui::Button::new(format!("Clear history ({n} folders)")))
                    .clicked()
                {
                    env.config.visits.clear();
                }
            }
            "show_hidden" => check(ui, &mut env.config.show_hidden),
            "tags_enabled" => {
                check(ui, &mut st.tags_enabled);
                ui.add_space(4.0);
                info_box(ui, |ui| {
                    ui.label(format!(
                        "ℹ Tags are saved in an additional hidden file ({}) in each folder that has tagged items.",
                        meta::FILE_NAME
                    ));
                });
            }
            "tags_refresh" => {
                desc(ui);
                if ui.button("Refresh…").clicked() {
                    env.requests.push(Request::TagTool(crate::app::TagToolKind::Refresh));
                }
            }
            "tags_rename" => {
                desc(ui);
                let tags = &env.config.known_tags;
                if !tags.iter().any(|t| t == &self.rename_tag) {
                    self.rename_tag = tags.first().cloned().unwrap_or_default();
                }
                ui.horizontal(|ui| {
                    egui::ComboBox::from_id_salt("rename_tag")
                        .selected_text(if tags.is_empty() {
                            "(no tags yet)"
                        } else {
                            self.rename_tag.as_str()
                        })
                        .show_ui(ui, |ui| {
                            for t in tags {
                                ui.selectable_value(&mut self.rename_tag, t.clone(), t);
                            }
                        });
                    if ui.add_enabled(!tags.is_empty(), egui::Button::new("Rename…")).clicked() {
                        env.requests.push(Request::TagTool(crate::app::TagToolKind::Rename {
                            old: self.rename_tag.clone(),
                            new: self.rename_tag.clone(),
                        }));
                    }
                });
            }
            "tags_clean" => {
                desc(ui);
                ui.horizontal(|ui| {
                    ui.label("Folder:");
                    if ui.button("Current folder").clicked() {
                        self.clean_dir = env.active_dir.to_string_lossy().into_owned();
                    }
                    ui.add(
                        egui::TextEdit::singleline(&mut self.clean_dir)
                            .hint_text(r"C:\path\to\folder")
                            .desired_width(ui.available_width() - 90.0),
                    );
                    let dir = crate::fsutil::expand_input(&self.clean_dir);
                    if ui
                        .add_enabled(dir.is_dir(), egui::Button::new("Delete…"))
                        .on_hover_text("Shows what will be deleted and asks first")
                        .clicked()
                    {
                        env.requests.push(Request::CleanMeta(dir));
                    }
                });
            }
            "default_shell" => {
                desc(ui);
                let current = env
                    .shells
                    .iter()
                    .find(|(_, id)| id.is_some() && *id == env.config.default_shell)
                    .or(env.shells.first())
                    .map(|(l, _)| l.clone())
                    .unwrap_or_default();
                egui::ComboBox::from_id_salt("default_shell")
                    .selected_text(current)
                    .show_ui(ui, |ui| {
                        for (label, id) in env.shells {
                            ui.selectable_value(&mut env.config.default_shell, id.clone(), label);
                        }
                    });
            }
            "restore_session" => check(ui, &mut st.restore_session),
            "shortcuts" => {
                desc(ui);
                if let Some(p) = Shortcuts::file() {
                    ui.label(RichText::new(format!("Saved in {}", p.display())).small().weak());
                }
                ui.add_space(4.0);
                // When the search matched the section itself, show every row.
                let q = self.search.trim().to_lowercase();
                let own = format!("{} {} {}", item.section.title(), item.title, item.keywords).to_lowercase();
                let filter = if q.split_whitespace().all(|w| own.contains(w)) {
                    ""
                } else {
                    q.as_str()
                };
                self.shortcut_editor.ui(ui, env.shortcuts, filter);
            }
            "new_types" => {
                desc(ui);
                ui.add_space(4.0);
                self.new_types.ui(ui, &mut env.config.settings.new_file_types);
            }
            _ => {}
        }
    }
}

fn theme_name(t: Theme) -> &'static str {
    match t {
        Theme::System => "System",
        Theme::Dark => "Dark",
        Theme::Light => "Light",
    }
}

fn info_box(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(ui.visuals().faint_bg_color)
        .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
        .corner_radius(4.0)
        .inner_margin(10)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 6.0;
            add(ui);
        });
}

fn is_modified(id: &str, c: &Config, d: &Settings) -> bool {
    let s = &c.settings;
    match id {
        "theme" => s.theme != d.theme,
        "show_sidebar" => s.show_sidebar != d.show_sidebar,
        "show_favorites" => s.show_favorites != d.show_favorites,
        "show_recent" => s.show_recent != d.show_recent,
        "recent_count" => s.recent_count != d.recent_count,
        "show_frequent" => s.show_frequent != d.show_frequent,
        "frequent_count" => s.frequent_count != d.frequent_count,
        "show_this_pc" => s.show_this_pc != d.show_this_pc,
        "show_tags" => s.show_tags != d.show_tags,
        "show_hidden" => c.show_hidden,
        "tags_enabled" => s.tags_enabled != d.tags_enabled,
        "default_shell" => c.default_shell.is_some(),
        "restore_session" => s.restore_session != d.restore_session,
        "new_types" => s.new_file_types != d.new_file_types,
        _ => false,
    }
}

fn reset(id: &str, env: &mut Env<'_>, d: &Settings) {
    let s = &mut env.config.settings;
    match id {
        "theme" => {
            s.theme = d.theme;
            env.requests.push(Request::ApplyTheme(d.theme));
        }
        "show_sidebar" => s.show_sidebar = d.show_sidebar,
        "show_favorites" => s.show_favorites = d.show_favorites,
        "show_recent" => s.show_recent = d.show_recent,
        "recent_count" => s.recent_count = d.recent_count,
        "show_frequent" => s.show_frequent = d.show_frequent,
        "frequent_count" => s.frequent_count = d.frequent_count,
        "show_this_pc" => s.show_this_pc = d.show_this_pc,
        "show_tags" => s.show_tags = d.show_tags,
        "show_hidden" => env.config.show_hidden = false,
        "tags_enabled" => s.tags_enabled = d.tags_enabled,
        "default_shell" => env.config.default_shell = None,
        "restore_session" => s.restore_session = d.restore_session,
        "new_types" => s.new_file_types = d.new_file_types.clone(),
        _ => {}
    }
}

/// The tab that shows the page. The app draws it (it needs write access to
/// the settings); this only gives the tab its kind and title.
pub struct SettingsView;

impl View for SettingsView {
    fn kind(&self) -> &'static str {
        "settings"
    }
    fn title(&self) -> String {
        "⚙ Settings".into()
    }
    fn ui(&mut self, _ui: &mut egui::Ui, _cx: &mut ViewCtx<'_>) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_item_has_a_unique_id_and_a_section() {
        let mut ids: Vec<&str> = ITEMS.iter().map(|i| i.id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), ITEMS.len());
        for s in Section::ALL {
            assert!(ITEMS.iter().any(|i| i.section == s), "{s:?} has no settings");
        }
    }

    #[test]
    fn reset_restores_defaults() {
        let mut config = Config::default();
        let mut shortcuts = Shortcuts::default();
        let mut requests = Vec::new();
        let dir = PathBuf::from("C:\\");
        config.settings.tags_enabled = true;
        config.settings.recent_count = 25;
        config.show_hidden = true;
        let d = Settings::default();
        let mut env = Env {
            config: &mut config,
            shortcuts: &mut shortcuts,
            shells: &[],
            active_dir: &dir,
            requests: &mut requests,
        };
        for item in ITEMS {
            reset(item.id, &mut env, &d);
            assert!(!is_modified(item.id, env.config, &d), "{}", item.id);
        }
        assert_eq!(env.config.settings, d);
    }
}
