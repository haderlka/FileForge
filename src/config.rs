//! Persistent app state. Everything lives in ONE file:
//! `%APPDATA%\FileForge\config\state.json` — nothing is ever written into the
//! folders you browse.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default)]
pub struct Visit {
    pub count: u32,
    pub last: u64,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub favorites: Vec<PathBuf>,
    pub visits: HashMap<PathBuf, Visit>,
    pub show_hidden: bool,
    pub default_shell: Option<String>,
    /// Serialized `DockState<SavedTab>`.
    pub layout: Option<serde_json::Value>,
    pub window: Option<WindowState>,
    pub settings: Settings,
}

/// Main window placement, restored on the next start.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct WindowState {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub maximized: bool,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Theme {
    System,
    Dark,
    Light,
}

/// An entry of the right-click "New ▸" menu.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct NewFileType {
    /// Menu text, e.g. "Text document".
    pub label: String,
    /// Name of the created file, e.g. "New Text Document.txt" (made unique).
    pub file_name: String,
    /// Initial text of the file (ignored when `template` is set).
    pub content: String,
    /// Optional file to copy instead, e.g. an empty Word document you saved
    /// yourself. Lets the menu create any file type.
    pub template: Option<PathBuf>,
}

impl NewFileType {
    fn new(label: &str, file_name: &str, content: &str) -> Self {
        Self {
            label: label.into(),
            file_name: file_name.into(),
            content: content.into(),
            template: None,
        }
    }

    /// The built-in list.
    pub fn defaults() -> Vec<Self> {
        vec![
            Self::new("Text document", "New Text Document.txt", ""),
            Self::new("Markdown", "New Markdown.md", "# Title\n"),
            Self::new("JSON", "New JSON.json", "{\n}\n"),
            Self::new("YAML", "New YAML.yaml", ""),
            Self::new("CSV", "New CSV.csv", ""),
            Self::new("XML", "New XML.xml", "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"),
            Self::new(
                "HTML page",
                "New Page.html",
                "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n  <meta charset=\"utf-8\">\n  <title></title>\n</head>\n<body>\n\n</body>\n</html>\n",
            ),
            Self::new("CSS", "New Stylesheet.css", ""),
            Self::new("JavaScript", "New Script.js", ""),
            Self::new("Python", "New Script.py", ""),
            Self::new("PowerShell", "New Script.ps1", ""),
            Self::new("Batch file", "New Batch.bat", "@echo off\r\n"),
        ]
    }

    /// Why this entry can't be used, if it can't.
    pub fn problem(&self) -> Option<String> {
        let name = self.file_name.trim();
        if self.label.trim().is_empty() {
            return Some("needs a menu label".into());
        }
        if name.is_empty() {
            return Some("needs a file name".into());
        }
        if let Some(c) = name.chars().find(|c| r#"<>:"/\|?*"#.contains(*c) || c.is_control()) {
            return Some(format!("file name can't contain {c:?}"));
        }
        if name.ends_with('.') || name.ends_with(' ') {
            return Some("file name can't end with a dot or space".into());
        }
        if let Some(t) = &self.template
            && !t.as_os_str().is_empty()
            && !t.is_file()
        {
            return Some("template file not found".into());
        }
        None
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub restore_session: bool,
    pub show_sidebar: bool,
    pub show_favorites: bool,
    pub show_recent: bool,
    pub show_frequent: bool,
    pub show_this_pc: bool,
    pub recent_count: usize,
    pub frequent_count: usize,
    pub sidebar_width: f32,
    pub theme: Theme,
    /// The right-click "New ▸" menu, editable in the settings.
    pub new_file_types: Vec<NewFileType>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            restore_session: true,
            show_sidebar: true,
            show_favorites: true,
            show_recent: true,
            show_frequent: true,
            show_this_pc: true,
            recent_count: 10,
            frequent_count: 10,
            sidebar_width: 190.0,
            theme: Theme::System,
            new_file_types: NewFileType::defaults(),
        }
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

impl Config {
    /// `%APPDATA%\FileForge\config\state.json`, or inside `FILEFORGE_CONFIG_DIR`
    /// when set (portable use, or a throwaway profile for testing).
    pub fn file() -> Option<PathBuf> {
        if let Some(dir) = std::env::var_os("FILEFORGE_CONFIG_DIR").filter(|d| !d.is_empty()) {
            return Some(PathBuf::from(dir).join("state.json"));
        }
        directories::ProjectDirs::from("", "", "FileForge").map(|d| d.config_dir().join("state.json"))
    }

    pub fn load() -> Self {
        Self::file()
            .and_then(|f| std::fs::read(f).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Atomic save (write temp file + rename) so a crash never corrupts state.
    pub fn save(&self) {
        let Some(f) = Self::file() else { return };
        if let Some(dir) = f.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let Ok(bytes) = serde_json::to_vec_pretty(self) else { return };
        let tmp = f.with_extension("json.tmp");
        if std::fs::write(&tmp, bytes).is_ok() {
            let _ = std::fs::rename(&tmp, &f);
        }
    }

    pub fn record_visit(&mut self, p: &Path) {
        let v = self.visits.entry(p.to_path_buf()).or_default();
        v.count += 1;
        v.last = now();
        if self.visits.len() > 600 {
            // Drop the least valuable entries.
            let mut all: Vec<_> = self.visits.iter().map(|(k, v)| (k.clone(), frecency(v))).collect();
            all.sort_by(|a, b| a.1.total_cmp(&b.1));
            for (k, _) in all.into_iter().take(100) {
                self.visits.remove(&k);
            }
        }
    }

    pub fn recent(&self, n: usize) -> Vec<PathBuf> {
        let mut v: Vec<_> = self.visits.iter().collect();
        v.sort_by_key(|(_, visit)| std::cmp::Reverse(visit.last));
        v.into_iter().take(n).map(|(p, _)| p.clone()).collect()
    }

    /// "Frequent" = frecency: visit count weighted by how recent the last visit was.
    pub fn frequent(&self, n: usize) -> Vec<PathBuf> {
        let mut v: Vec<_> = self.visits.iter().filter(|(_, v)| v.count >= 2).collect();
        v.sort_by(|a, b| frecency(b.1).total_cmp(&frecency(a.1)));
        v.into_iter().take(n).map(|(p, _)| p.clone()).collect()
    }

    pub fn is_favorite(&self, p: &Path) -> bool {
        self.favorites.iter().any(|f| crate::fsutil::same_path(f, p))
    }

    pub fn toggle_favorite(&mut self, p: &Path) {
        if self.is_favorite(p) {
            self.favorites.retain(|f| !crate::fsutil::same_path(f, p));
        } else {
            self.favorites.push(p.to_path_buf());
        }
    }
}

fn frecency(v: &Visit) -> f64 {
    let age_h = (now().saturating_sub(v.last)) as f64 / 3600.0;
    let w = if age_h < 4.0 {
        4.0
    } else if age_h < 24.0 {
        2.0
    } else if age_h < 24.0 * 7.0 {
        1.0
    } else {
        0.5
    };
    v.count as f64 * w
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_state_files_still_load_with_defaults() {
        // A state.json from before settings existed must keep favorites and get default settings.
        let c: Config = serde_json::from_str(r#"{"favorites":["C:\\Users"],"show_hidden":true}"#).unwrap();
        assert_eq!(c.favorites, vec![PathBuf::from("C:\\Users")]);
        assert!(c.settings.restore_session && c.settings.show_recent);
        assert_eq!(c.settings.recent_count, 10);
        assert_eq!(c.settings.new_file_types, NewFileType::defaults());
    }

    #[test]
    fn new_file_types_are_user_editable() {
        // Removing everything is respected (not refilled with defaults) ...
        let c: Config = serde_json::from_str(r#"{"settings":{"new_file_types":[]}}"#).unwrap();
        assert!(c.settings.new_file_types.is_empty());
        // ... and custom entries load, with missing fields defaulted.
        let c: Config =
            serde_json::from_str(r#"{"settings":{"new_file_types":[{"label":"Word","file_name":"New.docx","template":"C:\\t.docx"}]}}"#)
                .unwrap();
        let t = &c.settings.new_file_types[0];
        assert_eq!((t.label.as_str(), t.content.as_str()), ("Word", ""));
        assert_eq!(t.template.as_deref(), Some(std::path::Path::new("C:\\t.docx")));
        // Validation.
        let ok = NewFileType::defaults();
        assert!(ok.iter().all(|t| t.problem().is_none()));
        for bad in ["", "a/b.txt", "a:b", "x.", "con?.txt"] {
            let t = NewFileType {
                label: "x".into(),
                file_name: bad.into(),
                ..Default::default()
            };
            assert!(t.problem().is_some(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn roundtrip() {
        let mut c = Config::default();
        c.favorites.push("D:\\x".into());
        c.settings.show_frequent = false;
        c.window = Some(WindowState {
            x: 10.0,
            y: 20.0,
            width: 900.0,
            height: 700.0,
            maximized: true,
        });
        let back: Config = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(back.favorites, c.favorites);
        assert_eq!(back.settings, c.settings);
        assert_eq!(back.window, c.window);
    }
}
