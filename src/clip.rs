//! Files on the system clipboard, so Copy, Cut and Paste work with Explorer
//! and other apps.
//!
//! On Windows, files are put there as `CF_HDROP` plus "Preferred DropEffect"
//! (copy or cut), exactly like Explorer does. Items inside zip files don't
//! exist for other apps, so those are only remembered here. On other systems
//! the clipboard holds the paths as text.

use eframe::egui;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Clone, Debug, PartialEq)]
pub struct FileClip {
    pub paths: Vec<PathBuf>,
    pub cut: bool,
    /// Which clipboard content this came from, see [`clear_after_move`].
    stamp: u32,
}

/// Items only FileForge can paste; valid while the clipboard is unchanged.
static OWN: Mutex<Option<FileClip>> = Mutex::new(None);

fn paths_as_text(paths: &[PathBuf]) -> String {
    paths.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>().join("\n")
}

/// Existing absolute paths in `text`, one per line (e.g. from "Copy as path").
fn paths_from_text(text: &str) -> Vec<PathBuf> {
    text.lines()
        .map(|l| PathBuf::from(l.trim().trim_matches('"')))
        .filter(|p| p.is_absolute() && p.exists())
        .collect()
}

/// What a text field or terminal gets when files are pasted into it. Several
/// paths go on one line: a line break would run a command in a terminal.
#[cfg_attr(not(windows), allow(dead_code))]
fn paths_for_text_field(paths: &[PathBuf]) -> String {
    match paths {
        [one] => one.to_string_lossy().into_owned(),
        many => many.iter().map(|p| format!("\"{}\"", p.display())).collect::<Vec<_>>().join(" "),
    }
}

#[cfg(windows)]
pub use imp::{can_paste, clear_after_move, get, set, translate_keys};

#[cfg(windows)]
mod imp {
    use super::*;
    use std::time::Duration;
    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
    use windows::Win32::System::DataExchange::*;
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
    use windows::core::{Result, w};

    const CF_UNICODETEXT: u32 = 13;
    const CF_HDROP: u32 = 15;
    const DROPEFFECT_COPY: u32 = 1;
    const DROPEFFECT_MOVE: u32 = 2;
    /// Size of the `DROPFILES` header in front of the file names.
    const DROPFILES_LEN: u32 = 20;

    /// The open clipboard, closed on drop.
    struct Open;
    impl Open {
        fn new() -> Result<Open> {
            let hwnd = HWND(crate::shell::main_window() as *mut core::ffi::c_void);
            let mut tries = 0;
            loop {
                // Another app (often a clipboard manager) may have it open for a moment.
                match unsafe { OpenClipboard(Some(hwnd)) } {
                    Ok(()) => return Ok(Open),
                    Err(e) if tries >= 10 => return Err(e),
                    Err(_) => tries += 1,
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    impl Drop for Open {
        fn drop(&mut self) {
            let _ = unsafe { CloseClipboard() };
        }
    }

    fn drop_effect_format() -> u32 {
        unsafe { RegisterClipboardFormatW(w!("Preferred DropEffect")) }
    }

    fn stamp() -> u32 {
        unsafe { GetClipboardSequenceNumber() }
    }

    /// A `DROPFILES` block: header, then the names, each ending in a zero, and
    /// one more zero at the end.
    fn drop_files(paths: &[PathBuf]) -> Vec<u8> {
        use std::os::windows::ffi::OsStrExt;
        let mut out = Vec::new();
        // pFiles, pt.x, pt.y, fNC, fWide
        for v in [DROPFILES_LEN, 0, 0, 0, 1] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        for p in paths {
            let p = crate::fsutil::plain_path(p);
            out.extend(p.as_os_str().encode_wide().chain([0]).flat_map(u16::to_le_bytes));
        }
        out.extend_from_slice(&[0, 0]);
        out
    }

    fn read_drop_files(h: HDROP) -> Vec<PathBuf> {
        use std::os::windows::ffi::OsStringExt;
        unsafe {
            (0..DragQueryFileW(h, u32::MAX, None))
                .filter_map(|i| {
                    let len = DragQueryFileW(h, i, None) as usize;
                    let mut buf = vec![0u16; len + 1];
                    let got = DragQueryFileW(h, i, Some(&mut buf)) as usize;
                    (got > 0).then(|| PathBuf::from(std::ffi::OsString::from_wide(&buf[..got])))
                })
                .collect()
        }
    }

    /// A copy of `data` in global memory, as the clipboard wants it.
    fn global(data: &[u8]) -> Result<HGLOBAL> {
        unsafe {
            let h = GlobalAlloc(GMEM_MOVEABLE, data.len())?;
            let p = GlobalLock(h) as *mut u8;
            if p.is_null() {
                let e = windows::core::Error::from_thread();
                let _ = GlobalFree(Some(h));
                return Err(e);
            }
            std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
            let _ = GlobalUnlock(h);
            Ok(h)
        }
    }

    fn put(_open: &Open, format: u32, data: &[u8]) -> Result<()> {
        let h = global(data)?;
        // On success Windows owns the memory.
        if let Err(e) = unsafe { SetClipboardData(format, Some(HANDLE(h.0))) } {
            let _ = unsafe { GlobalFree(Some(h)) };
            return Err(e);
        }
        Ok(())
    }

    fn take(_open: &Open, format: u32) -> Option<Vec<u8>> {
        unsafe {
            let h = HGLOBAL(GetClipboardData(format).ok()?.0);
            let len = GlobalSize(h);
            let p = GlobalLock(h) as *const u8;
            if p.is_null() {
                return None;
            }
            let data = std::slice::from_raw_parts(p, len).to_vec();
            let _ = GlobalUnlock(h);
            Some(data)
        }
    }

    fn take_text(open: &Open) -> Option<String> {
        let data = take(open, CF_UNICODETEXT)?;
        let wide: Vec<u16> = data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .take_while(|&c| c != 0)
            .collect();
        Some(String::from_utf16_lossy(&wide))
    }

    fn take_files(_open: &Open) -> Vec<PathBuf> {
        match unsafe { GetClipboardData(CF_HDROP) } {
            Ok(h) => read_drop_files(HDROP(h.0)),
            Err(_) => Vec::new(),
        }
    }

    /// Cut means "move" alone; Explorer's Copy says "copy or link".
    fn is_cut(effect: Option<&[u8]>) -> bool {
        let Some(&[a, b, c, d]) = effect.and_then(|e| e.get(..4)) else {
            return false;
        };
        let e = u32::from_le_bytes([a, b, c, d]);
        e & DROPEFFECT_MOVE != 0 && e & DROPEFFECT_COPY == 0
    }

    /// Puts `paths` on the clipboard for every app. Returns false if only
    /// FileForge can paste them (items inside a zip file).
    pub fn set(_ctx: &egui::Context, paths: Vec<PathBuf>, cut: bool) -> std::result::Result<bool, String> {
        let shared = !paths.iter().any(|p| crate::zipfs::is_inside(p));
        let fill = || -> Result<()> {
            let open = Open::new()?;
            unsafe { EmptyClipboard()? };
            if shared {
                put(&open, CF_HDROP, &drop_files(&paths))?;
                let effect = if cut { DROPEFFECT_MOVE } else { DROPEFFECT_COPY };
                put(&open, drop_effect_format(), &effect.to_le_bytes())
            } else {
                let text: Vec<u8> = paths_as_text(&paths).encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
                put(&open, CF_UNICODETEXT, &text)
            }
        };
        fill().map_err(|e| format!("The clipboard is not available: {}", e.message()))?;
        *OWN.lock().unwrap() = (!shared).then(|| FileClip {
            paths,
            cut,
            stamp: stamp(),
        });
        Ok(shared)
    }

    fn own() -> Option<FileClip> {
        OWN.lock().unwrap().clone().filter(|c| c.stamp == stamp())
    }

    /// The files to paste: from FileForge, Explorer or another app, or paths
    /// copied as text.
    pub fn get(_text: Option<&str>) -> Option<FileClip> {
        if let Some(c) = own() {
            return Some(c);
        }
        let open = Open::new().ok()?;
        let mut paths = take_files(&open);
        let cut = !paths.is_empty() && is_cut(take(&open, drop_effect_format()).as_deref());
        if paths.is_empty() {
            paths = paths_from_text(&take_text(&open)?);
        }
        (!paths.is_empty()).then(|| FileClip {
            paths,
            cut,
            stamp: stamp(),
        })
    }

    /// Whether the clipboard holds files (cheap, for menus).
    pub fn can_paste() -> bool {
        unsafe { IsClipboardFormatAvailable(CF_HDROP) }.is_ok() || own().is_some()
    }

    /// Cut files can be pasted once: empties the clipboard, unless something
    /// else was copied since `clip` was read.
    pub fn clear_after_move(clip: &FileClip) {
        if clip.stamp == stamp()
            && let Ok(_open) = Open::new()
        {
            let _ = unsafe { EmptyClipboard() };
        }
    }

    /// Turns Ctrl+C, X and V into egui's clipboard events. egui normally does
    /// this itself, but drops Ctrl+V when the clipboard holds files and no
    /// text (see `clipboard_shortcuts` in main.rs).
    pub fn translate_keys(events: &mut Vec<egui::Event>) {
        translate(events, || {
            let open = Open::new().ok()?;
            take_text(&open).filter(|t| !t.is_empty()).or_else(|| {
                let files = take_files(&open);
                (!files.is_empty()).then(|| paths_for_text_field(&files))
            })
        });
    }

    fn translate(events: &mut Vec<egui::Event>, clipboard_text: impl Fn() -> Option<String>) {
        use egui::{Event, Key};
        events.retain_mut(|ev| {
            let Event::Key {
                key,
                pressed: true,
                modifiers: m,
                ..
            } = *ev
            else {
                return true;
            };
            let ctrl = m.command_only();
            // The same keys as in egui-winit.
            if key == Key::Cut || (ctrl && key == Key::X) || (m.shift && key == Key::Delete) {
                *ev = Event::Cut;
            } else if key == Key::Copy || (ctrl && key == Key::C) || (m.ctrl && key == Key::Insert) {
                *ev = Event::Copy;
            } else if key == Key::Paste || (ctrl && key == Key::V) || (m.shift && key == Key::Insert) {
                match clipboard_text() {
                    Some(t) => *ev = Event::Paste(t.replace("\r\n", "\n")),
                    None => return false,
                }
            }
            true
        });
    }

    // These tests never touch the real clipboard: it belongs to the user.
    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn windows_reads_our_file_list() {
            let paths = vec![PathBuf::from(r"C:\a b\ü 文件.txt"), PathBuf::from(r"\\nas\share\x")];
            let verbatim = vec![PathBuf::from(r"\\?\C:\a b\ü 文件.txt"), PathBuf::from(r"\\?\UNC\nas\share\x")];
            for list in [&paths, &verbatim] {
                let h = global(&drop_files(list)).unwrap();
                assert_eq!(read_drop_files(HDROP(h.0)), paths);
                let _ = unsafe { GlobalFree(Some(h)) };
            }
        }

        #[test]
        fn cut_or_copy() {
            assert!(is_cut(Some(&2u32.to_le_bytes())));
            assert!(!is_cut(Some(&1u32.to_le_bytes())));
            assert!(!is_cut(Some(&5u32.to_le_bytes())), "Explorer's Copy");
            assert!(!is_cut(Some(&[2])), "too short");
            assert!(!is_cut(None));
        }

        #[test]
        fn clipboard_keys() {
            let key = |key, modifiers, pressed| egui::Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers,
            };
            let ctrl = egui::Modifiers {
                ctrl: true,
                command: true,
                ..Default::default()
            };
            let input = vec![
                key(egui::Key::C, ctrl, true),
                key(egui::Key::X, ctrl, true),
                key(egui::Key::V, ctrl, true),
                key(egui::Key::V, ctrl, false),
                key(egui::Key::V, Default::default(), true),
                key(egui::Key::C, ctrl | egui::Modifiers::SHIFT, true), // "Copy to linked view"
            ];
            let mut events = input.clone();
            translate(&mut events, || Some("a\r\nb".into()));
            assert_eq!(
                events[..3],
                [egui::Event::Copy, egui::Event::Cut, egui::Event::Paste("a\nb".into())]
            );
            assert_eq!(events[3..], input[3..]);
            let mut events = input.clone();
            translate(&mut events, || None);
            assert_eq!(events.len(), input.len() - 1, "nothing to paste");
        }
    }
}

#[cfg(not(windows))]
pub fn set(ctx: &egui::Context, paths: Vec<PathBuf>, cut: bool) -> Result<bool, String> {
    ctx.copy_text(paths_as_text(&paths));
    *OWN.lock().unwrap() = Some(FileClip { paths, cut, stamp: 0 });
    Ok(true)
}

#[cfg(not(windows))]
pub fn get(text: Option<&str>) -> Option<FileClip> {
    let own = OWN.lock().unwrap().clone();
    let Some(t) = text else { return own };
    if own.as_ref().is_some_and(|c| paths_as_text(&c.paths) == t.trim()) {
        return own;
    }
    let paths = paths_from_text(t);
    (!paths.is_empty()).then_some(FileClip {
        paths,
        cut: false,
        stamp: 0,
    })
}

#[cfg(not(windows))]
pub fn can_paste() -> bool {
    OWN.lock().unwrap().is_some()
}

#[cfg(not(windows))]
pub fn clear_after_move(_clip: &FileClip) {
    *OWN.lock().unwrap() = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_forms() {
        let two = [PathBuf::from("/a b"), PathBuf::from("/c")];
        assert_eq!(paths_for_text_field(&two), "\"/a b\" \"/c\"");
        assert_eq!(paths_for_text_field(&two[..1]), "/a b");
        let here = std::env::current_dir().unwrap();
        let text = format!("\"{}\"\nnot a path\n", here.display());
        assert_eq!(paths_from_text(&text), [here]);
    }
}
