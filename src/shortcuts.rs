//! Configurable keyboard shortcuts.
//!
//! Stored next to the other settings in `%APPDATA%\FileForge\config\shortcuts.json`
//! as a readable map of action -> list of key combos, e.g.
//!
//! ```json
//! { "new_tab": ["Ctrl+T"], "up": ["Backspace", "Alt+Up"] }
//! ```
//!
//! The file is created with the defaults on first start, can be edited by
//! hand (changes are picked up while the app runs) or in the app via
//! Settings → Keyboard Shortcuts. Actions missing from the file keep
//! their default; an empty list disables an action.
//!
//! Copy / cut / paste (Ctrl+C/X/V) and arrow-key navigation are fixed.

use eframe::egui::{self, Key, Modifiers};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::SystemTime;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub enum Action {
    // App-wide
    NewTab,
    CloseTab,
    NewTerminal,
    NewSearch,
    Layout1,
    Layout2,
    Layout3,
    Layout4,
    OpenSettings,
    // File view
    Open,
    Back,
    Forward,
    Up,
    Refresh,
    Rename,
    Delete,
    SelectAll,
    EditPath,
    NewFolder,
    EditTags,
    CopyToLinked,
    MoveToLinked,
    Undo,
}

impl Action {
    pub const ALL: [Action; 23] = [
        Action::NewTab,
        Action::CloseTab,
        Action::NewTerminal,
        Action::NewSearch,
        Action::Layout1,
        Action::Layout2,
        Action::Layout3,
        Action::Layout4,
        Action::OpenSettings,
        Action::Open,
        Action::Back,
        Action::Forward,
        Action::Up,
        Action::Refresh,
        Action::Rename,
        Action::Delete,
        Action::SelectAll,
        Action::EditPath,
        Action::NewFolder,
        Action::EditTags,
        Action::CopyToLinked,
        Action::MoveToLinked,
        Action::Undo,
    ];

    /// Key used in shortcuts.json.
    pub fn id(self) -> &'static str {
        match self {
            Action::NewTab => "new_tab",
            Action::CloseTab => "close_tab",
            Action::NewTerminal => "new_terminal",
            Action::NewSearch => "new_search",
            Action::Layout1 => "layout_1",
            Action::Layout2 => "layout_2",
            Action::Layout3 => "layout_3",
            Action::Layout4 => "layout_4",
            Action::OpenSettings => "open_settings",
            Action::Open => "open",
            Action::Back => "back",
            Action::Forward => "forward",
            Action::Up => "up",
            Action::Refresh => "refresh",
            Action::Rename => "rename",
            Action::Delete => "delete",
            Action::SelectAll => "select_all",
            Action::EditPath => "edit_path",
            Action::NewFolder => "new_folder",
            Action::EditTags => "edit_tags",
            Action::CopyToLinked => "copy_to_linked_view",
            Action::MoveToLinked => "move_to_linked_view",
            Action::Undo => "undo",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Action::NewTab => "New file tab",
            Action::CloseTab => "Close tab",
            Action::NewTerminal => "New terminal",
            Action::NewSearch => "New search",
            Action::Layout1 => "Layout: 1 pane",
            Action::Layout2 => "Layout: 2 panes",
            Action::Layout3 => "Layout: 3 panes",
            Action::Layout4 => "Layout: 4 panes",
            Action::OpenSettings => "Open settings",
            Action::Open => "Open selected item",
            Action::Back => "Back",
            Action::Forward => "Forward",
            Action::Up => "Parent folder",
            Action::Refresh => "Refresh",
            Action::Rename => "Rename",
            Action::Delete => "Delete (Recycle Bin)",
            Action::SelectAll => "Select all",
            Action::EditPath => "Edit path",
            Action::NewFolder => "New folder",
            Action::EditTags => "Tags of selected items",
            Action::CopyToLinked => "Copy to linked folder view",
            Action::MoveToLinked => "Move to linked folder view",
            Action::Undo => "Undo last file operation",
        }
    }

    pub fn is_global(self) -> bool {
        matches!(
            self,
            Action::NewTab
                | Action::CloseTab
                | Action::NewTerminal
                | Action::NewSearch
                | Action::Layout1
                | Action::Layout2
                | Action::Layout3
                | Action::Layout4
                | Action::OpenSettings
        )
    }

    fn defaults(self) -> &'static [&'static str] {
        match self {
            Action::NewTab => &["Ctrl+T"],
            Action::CloseTab => &["Ctrl+W"],
            Action::NewTerminal => &["Ctrl+`"],
            Action::NewSearch => &["Ctrl+Shift+F"],
            Action::Layout1 => &["Ctrl+Alt+1"],
            Action::Layout2 => &["Ctrl+Alt+2"],
            Action::Layout3 => &["Ctrl+Alt+3"],
            Action::Layout4 => &["Ctrl+Alt+4"],
            Action::OpenSettings => &["Ctrl+,"],
            Action::Open => &["Enter"],
            Action::Back => &["Alt+Left"],
            Action::Forward => &["Alt+Right"],
            Action::Up => &["Backspace", "Alt+Up"],
            Action::Refresh => &["F5"],
            Action::Rename => &["F2"],
            Action::Delete => &["Delete"],
            Action::SelectAll => &["Ctrl+A"],
            Action::EditPath => &["Ctrl+L"],
            Action::NewFolder => &["Ctrl+Shift+N"],
            Action::EditTags => &["Ctrl+Shift+T"],
            Action::CopyToLinked => &["Ctrl+Shift+C"],
            Action::MoveToLinked => &["Ctrl+Shift+M"],
            Action::Undo => &["Ctrl+Z"],
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Combo {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub key: Key,
}

impl Combo {
    pub fn parse(s: &str) -> Option<Combo> {
        let mut c = Combo {
            ctrl: false,
            shift: false,
            alt: false,
            key: Key::A,
        };
        let parts: Vec<&str> = s.split('+').map(str::trim).collect();
        // "Ctrl++" style is not supported; a trailing empty part means a bad string.
        let (key, mods) = parts.split_last()?;
        for m in mods {
            match m.to_ascii_lowercase().as_str() {
                "ctrl" | "control" | "cmd" => c.ctrl = true,
                "shift" => c.shift = true,
                "alt" => c.alt = true,
                _ => return None,
            }
        }
        c.key = Key::from_name(key).or_else(|| Key::from_name(&key.to_ascii_uppercase()))?;
        Some(c)
    }

    /// Shift/Ctrl/Alt/Win pressed on their own: never a shortcut by themselves.
    pub fn is_modifier_key(key: Key) -> bool {
        matches!(
            key,
            Key::ShiftLeft
                | Key::ShiftRight
                | Key::ControlLeft
                | Key::ControlRight
                | Key::AltLeft
                | Key::AltRight
                | Key::SuperLeft
                | Key::SuperRight
        )
    }

    pub fn from_event(key: Key, m: Modifiers) -> Combo {
        Combo {
            ctrl: m.ctrl || m.command,
            shift: m.shift,
            alt: m.alt,
            key,
        }
    }

    /// Ctrl+Shift combos never collide with typing or with terminal control
    /// keys, so they also work while a text field or terminal has focus.
    /// (Ctrl+Alt doesn't qualify: on many layouts that is AltGr, used for
    /// typing characters like @ { } \.)
    pub fn is_strong(&self) -> bool {
        self.ctrl && self.shift
    }
}

impl std::fmt::Display for Combo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.ctrl {
            f.write_str("Ctrl+")?;
        }
        if self.shift {
            f.write_str("Shift+")?;
        }
        if self.alt {
            f.write_str("Alt+")?;
        }
        f.write_str(match self.key {
            Key::Backtick => "`",
            Key::Comma => ",",
            k => k.name(),
        })
    }
}

pub struct Shortcuts {
    map: BTreeMap<Action, Vec<Combo>>,
    file_mtime: Option<SystemTime>,
    /// Entries in the file that could not be understood (shown in the editor).
    pub problems: Vec<String>,
}

impl Default for Shortcuts {
    fn default() -> Self {
        let map = Action::ALL
            .iter()
            .map(|&a| (a, a.defaults().iter().filter_map(|s| Combo::parse(s)).collect()))
            .collect();
        Self {
            map,
            file_mtime: None,
            problems: Vec::new(),
        }
    }
}

impl Shortcuts {
    pub fn file() -> Option<PathBuf> {
        crate::config::Config::file().map(|f| f.with_file_name("shortcuts.json"))
    }

    /// Loads the file, or creates it with the defaults if it doesn't exist yet.
    pub fn load() -> Self {
        let mut s = Self::default();
        let Some(path) = Self::file() else { return s };
        match std::fs::read_to_string(&path) {
            Ok(text) => s.apply_json(&text),
            Err(_) => s.save(),
        }
        s.file_mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        s
    }

    fn apply_json(&mut self, text: &str) {
        self.problems.clear();
        let raw: BTreeMap<String, Vec<String>> = match serde_json::from_str(text) {
            Ok(r) => r,
            Err(e) => {
                self.problems.push(format!("shortcuts.json is not valid ({e}); using defaults"));
                return;
            }
        };
        for (id, combos) in raw {
            let Some(action) = Action::ALL.iter().copied().find(|a| a.id() == id) else {
                self.problems.push(format!("Unknown action \"{id}\""));
                continue;
            };
            let mut parsed = Vec::new();
            for c in combos {
                match Combo::parse(&c) {
                    Some(k) => parsed.push(k),
                    None => self.problems.push(format!("{id}: cannot read \"{c}\"")),
                }
            }
            self.map.insert(action, parsed);
        }
    }

    pub fn to_json(&self) -> String {
        let raw: BTreeMap<&str, Vec<String>> = self
            .map
            .iter()
            .map(|(a, cs)| (a.id(), cs.iter().map(|c| c.to_string()).collect()))
            .collect();
        serde_json::to_string_pretty(&raw).unwrap_or_default()
    }

    pub fn save(&mut self) {
        let Some(path) = Self::file() else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, self.to_json()).is_ok() && std::fs::rename(&tmp, &path).is_ok() {
            self.file_mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        }
    }

    /// Picks up hand edits to shortcuts.json while the app is running.
    pub fn reload_if_changed(&mut self) -> bool {
        let Some(path) = Self::file() else { return false };
        let mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        if mtime.is_some() && mtime != self.file_mtime {
            if let Ok(text) = std::fs::read_to_string(&path) {
                let mut fresh = Self::default();
                fresh.apply_json(&text);
                self.map = fresh.map;
                self.problems = fresh.problems;
            }
            self.file_mtime = mtime;
            return true;
        }
        false
    }

    pub fn combos(&self, a: Action) -> &[Combo] {
        self.map.get(&a).map(Vec::as_slice).unwrap_or(&[])
    }

    pub fn set(&mut self, a: Action, combos: Vec<Combo>) {
        self.map.insert(a, combos);
    }

    pub fn reset(&mut self) {
        self.map = Self::default().map;
        self.problems.clear();
    }

    /// The action bound to this key press, restricted to one scope (global or
    /// file view).
    pub fn action_for(&self, key: Key, m: Modifiers, global: bool) -> Option<Action> {
        if Combo::is_modifier_key(key) {
            return None;
        }
        let pressed = Combo::from_event(key, m);
        self.map
            .iter()
            .find(|(a, cs)| a.is_global() == global && cs.contains(&pressed))
            .map(|(a, _)| *a)
    }

    /// "Ctrl+T" style hint for tooltips/menus, or empty when unbound.
    pub fn hint(&self, a: Action) -> String {
        self.combos(a).first().map(|c| c.to_string()).unwrap_or_default()
    }

    /// Other actions in the same scope that already use this combo.
    pub fn conflicts(&self, a: Action, c: Combo) -> Vec<Action> {
        self.map
            .iter()
            .filter(|(o, cs)| **o != a && o.is_global() == a.is_global() && cs.contains(&c))
            .map(|(o, _)| *o)
            .collect()
    }
}

/// State for the "Keyboard shortcuts" editor window.
#[derive(Default)]
pub struct Editor {
    /// Action waiting for a key press to bind.
    capturing: Option<Action>,
}

impl Editor {
    /// True while a key combination is being recorded (app shortcuts pause).
    pub fn is_capturing(&self) -> bool {
        self.capturing.is_some()
    }

    pub fn cancel_capture(&mut self) {
        self.capturing = None;
    }

    /// Settings → Keyboard Shortcuts. `filter` (lowercase) limits the rows to
    /// actions whose name or keys contain it; empty shows all.
    pub fn ui(&mut self, ui: &mut egui::Ui, sc: &mut Shortcuts, filter: &str) {
        let ctx = ui.ctx().clone();
        let mut changed = false;

        // Capture the next key press (Escape cancels).
        if let Some(a) = self.capturing {
            let pressed = ctx.input(|i| {
                i.events.iter().find_map(|e| match e {
                    egui::Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } if !Combo::is_modifier_key(*key) => Some((*key, *modifiers)),
                    _ => None,
                })
            });
            if let Some((key, m)) = pressed {
                if key == Key::Escape && !m.any() {
                    self.capturing = None;
                } else {
                    let c = Combo::from_event(key, m);
                    let mut v = sc.combos(a).to_vec();
                    if !v.contains(&c) {
                        v.push(c);
                    }
                    sc.set(a, v);
                    self.capturing = None;
                    changed = true;
                }
                // Don't let the key also trigger something in the app.
                ctx.input_mut(|i| i.events.clear());
            }
        }

        for p in &sc.problems {
            ui.colored_label(ui.visuals().warn_fg_color, p);
        }
        let shown: Vec<Action> = Action::ALL
            .into_iter()
            .filter(|a| {
                filter.is_empty()
                    || a.label().to_lowercase().contains(filter)
                    || sc.combos(*a).iter().any(|c| c.to_string().to_lowercase().contains(filter))
            })
            .collect();
        egui::Grid::new("shortcut_grid")
            .num_columns(2)
            .striped(true)
            .spacing([16.0, 4.0])
            .min_col_width(200.0)
            .show(ui, |ui| {
                let mut section = None;
                for a in shown {
                    if section != Some(a.is_global()) {
                        section = Some(a.is_global());
                        ui.label(egui::RichText::new(if a.is_global() { "Anywhere" } else { "File view" }).strong());
                        ui.end_row();
                    }
                    ui.label(a.label());
                    ui.horizontal(|ui| {
                        let mut v = sc.combos(a).to_vec();
                        let mut remove = None;
                        for (i, c) in v.iter().enumerate() {
                            let conflict = !sc.conflicts(a, *c).is_empty();
                            let mut text = egui::RichText::new(format!("{c} ✕")).monospace();
                            if conflict {
                                text = text.color(ui.visuals().warn_fg_color);
                            }
                            let r = ui.small_button(text).on_hover_text(if conflict {
                                let names: Vec<&str> = sc.conflicts(a, *c).iter().map(|o| o.label()).collect();
                                format!("Also used by: {}. Click to remove.", names.join(", "))
                            } else {
                                "Click to remove".to_string()
                            });
                            if r.clicked() {
                                remove = Some(i);
                            }
                        }
                        if let Some(i) = remove {
                            v.remove(i);
                            sc.set(a, v);
                            changed = true;
                        }
                        if self.capturing == Some(a) {
                            ui.label(egui::RichText::new("press keys… (Esc cancels)").italics());
                        } else if ui.small_button("+").on_hover_text("Add a key combination").clicked() {
                            self.capturing = Some(a);
                        }
                    });
                    ui.end_row();
                }
            });
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if ui.button("Reset all to defaults").clicked() {
                sc.reset();
                changed = true;
            }
            if ui.button("Open shortcuts.json").clicked()
                && let Some(p) = Shortcuts::file()
            {
                crate::fsutil::shell_open(&p, ui.ctx());
            }
        });
        if changed {
            sc.save();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_format() {
        for s in [
            "Ctrl+T",
            "Ctrl+Shift+F",
            "Alt+Left",
            "F5",
            "Backspace",
            "Ctrl+`",
            "Ctrl+Alt+1",
            "Ctrl+,",
        ] {
            let c = Combo::parse(s).unwrap_or_else(|| panic!("{s}"));
            assert_eq!(c.to_string(), s);
        }
        assert_eq!(Combo::parse("ctrl+t"), Combo::parse("Ctrl+T"));
        assert!(Combo::parse("Hyper+T").is_none());
        assert!(Combo::parse("Ctrl+").is_none());
        assert!(Combo::is_modifier_key(Key::ControlLeft) && !Combo::is_modifier_key(Key::T));
    }

    #[test]
    fn file_overrides_and_keeps_defaults() {
        let mut s = Shortcuts::default();
        s.apply_json(r#"{"new_tab":["Ctrl+N"],"refresh":[],"bogus":["X"],"rename":["Nope+Z"]}"#);
        assert_eq!(s.hint(Action::NewTab), "Ctrl+N");
        assert!(s.combos(Action::Refresh).is_empty()); // empty list disables
        assert_eq!(s.hint(Action::CloseTab), "Ctrl+W"); // untouched default
        assert_eq!(s.problems.len(), 2);
        let m = Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        assert_eq!(s.action_for(Key::N, m, true), Some(Action::NewTab));
        assert_eq!(s.action_for(Key::N, m, false), None);
    }

    #[test]
    fn defaults_have_no_conflicts() {
        let s = Shortcuts::default();
        for a in Action::ALL {
            for c in s.combos(a) {
                assert!(s.conflicts(a, *c).is_empty(), "{a:?} {c}");
            }
        }
    }
}
