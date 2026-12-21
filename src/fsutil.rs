//! Filesystem helpers: fast directory listing, formatting, path conversions,
//! and background file operations (copy / move / trash).

use std::cmp::Ordering;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub lower: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub hidden: bool,
    pub ext: String,
}

impl Entry {
    pub fn icon(&self) -> &'static str {
        if self.is_dir {
            return "📁";
        }
        match self.ext.as_str() {
            "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "ico" | "svg" | "tif" | "tiff" => "🖼",
            "mp3" | "wav" | "flac" | "ogg" | "m4a" | "aac" => "🎵",
            "mp4" | "mkv" | "avi" | "mov" | "webm" | "wmv" => "🎞",
            "zip" | "7z" | "rar" | "tar" | "gz" | "xz" | "bz2" | "zst" => "📦",
            "exe" | "msi" | "bat" | "cmd" | "ps1" | "com" => "⚙",
            "pdf" => "📕",
            "rs" | "py" | "js" | "ts" | "tsx" | "jsx" | "c" | "cpp" | "h" | "hpp" | "cs" | "java" | "go" | "rb" | "php" | "sh" | "lua"
            | "kt" | "swift" => "📝",
            "txt" | "md" | "log" | "json" | "toml" | "yaml" | "yml" | "xml" | "ini" | "cfg" | "csv" | "html" | "css" => "📃",
            "lnk" | "url" => "🔗",
            _ => "📄",
        }
    }
}

/// Lists a directory. On Windows `DirEntry::metadata` is served from the
/// FindNextFile data, so this costs no extra syscall per entry.
pub fn list_dir(path: &Path) -> io::Result<Vec<Entry>> {
    let rd = fs::read_dir(path)?;
    let mut out = Vec::with_capacity(256);
    for de in rd.flatten() {
        let name = de.file_name().to_string_lossy().into_owned();
        let md = de.metadata().ok();
        let (is_dir, size, modified, hidden) = match &md {
            Some(m) => {
                let mut is_dir = m.is_dir();
                if m.file_type().is_symlink() {
                    // Junctions / symlinks to dirs: follow to classify.
                    is_dir = fs::metadata(de.path()).map(|t| t.is_dir()).unwrap_or(false);
                }
                (is_dir, if is_dir { 0 } else { m.len() }, m.modified().ok(), is_hidden(m, &name))
            }
            None => (false, 0, None, name.starts_with('.')),
        };
        let ext = if is_dir {
            String::new()
        } else {
            Path::new(&name)
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_default()
        };
        out.push(Entry {
            lower: name.to_lowercase(),
            name,
            is_dir,
            size,
            modified,
            hidden,
            ext,
        });
    }
    Ok(out)
}

#[cfg(windows)]
fn is_hidden(m: &fs::Metadata, _name: &str) -> bool {
    use std::os::windows::fs::MetadataExt;
    const HIDDEN: u32 = 0x2;
    const SYSTEM: u32 = 0x4;
    m.file_attributes() & (HIDDEN | SYSTEM) != 0
}

#[cfg(not(windows))]
fn is_hidden(_m: &fs::Metadata, name: &str) -> bool {
    name.starts_with('.')
}

/// "Natural" comparison: file2 < file10.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut ai, mut bi) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (ai.peek().copied(), bi.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let mut na = String::new();
                while let Some(c) = ai.peek().copied().filter(|c| c.is_ascii_digit()) {
                    na.push(c);
                    ai.next();
                }
                let mut nb = String::new();
                while let Some(c) = bi.peek().copied().filter(|c| c.is_ascii_digit()) {
                    nb.push(c);
                    bi.next();
                }
                let ta = na.trim_start_matches('0');
                let tb = nb.trim_start_matches('0');
                let o = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                if o != Ordering::Equal {
                    return o;
                }
            }
            (Some(x), Some(y)) => {
                if x != y {
                    return x.cmp(&y);
                }
                ai.next();
                bi.next();
            }
        }
    }
}

pub fn format_size(n: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if v < 10.0 {
        format!("{v:.1} {}", U[i])
    } else {
        format!("{v:.0} {}", U[i])
    }
}

pub fn format_time(t: Option<SystemTime>) -> String {
    match t {
        Some(t) => {
            let dt: chrono::DateTime<chrono::Local> = t.into();
            dt.format("%Y-%m-%d %H:%M").to_string()
        }
        None => String::new(),
    }
}

/// Available drive roots (C:\, D:\ ...). Can block on dead network drives, so
/// call this off the UI thread.
pub fn drives() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        (b'A'..=b'Z')
            .map(|c| PathBuf::from(format!("{}:\\", c as char)))
            .filter(|p| fs::metadata(p).is_ok())
            .collect()
    }
    #[cfg(not(windows))]
    {
        vec![PathBuf::from("/")]
    }
}

pub fn home_dir() -> PathBuf {
    directories::UserDirs::new()
        .map(|d| d.home_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from("C:\\"))
}

/// Turns user input from the address bar into a path: trims quotes, expands
/// `~` and `%VAR%`, and accepts Git-Bash style `/c/Users`.
pub fn expand_input(s: &str) -> PathBuf {
    let s = s.trim().trim_matches('"');
    let mut out = String::new();
    let mut rest = s;
    if let Some(r) = rest.strip_prefix('~') {
        out.push_str(&home_dir().to_string_lossy());
        rest = r;
    }
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('%') {
            let var = &after[..end];
            if !var.is_empty()
                && let Ok(v) = std::env::var(var)
            {
                out.push_str(&v);
                rest = &after[end + 1..];
                continue;
            }
        }
        out.push('%');
        rest = after;
    }
    out.push_str(rest);
    from_posix(&out)
}

/// `/c/Users/x` or `/mnt/c/Users/x` -> `C:\Users\x`; `file://` URLs are decoded.
pub fn from_posix(s: &str) -> PathBuf {
    let mut s = s.to_string();
    if let Some(rest) = s.strip_prefix("file://") {
        // file://host/path
        let path = match rest.find('/') {
            Some(i) => &rest[i..],
            None => "",
        };
        s = percent_decode(path);
    }
    let b = s.as_bytes();
    // "/C:/..." (URL form)
    if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        s = s[1..].to_string();
    }
    let st = s.strip_prefix("/mnt").unwrap_or(&s).to_string();
    let b = st.as_bytes();
    if b.len() >= 2 && b[0] == b'/' && b[1].is_ascii_alphabetic() && (b.len() == 2 || b[2] == b'/') {
        let drive = (b[1] as char).to_ascii_uppercase();
        let tail = if b.len() > 2 { &st[3..] } else { "" };
        return PathBuf::from(format!("{drive}:\\{}", tail.replace('/', "\\")));
    }
    if cfg!(windows) && s.len() >= 2 && s.as_bytes()[1] == b':' {
        let mut p = s.replace('/', "\\");
        if p.len() == 2 {
            p.push('\\');
        }
        return PathBuf::from(p);
    }
    PathBuf::from(s)
}

/// `C:\Users\x` -> `/c/Users/x` (Git Bash / MSYS form).
pub fn to_posix(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    let b = s.as_bytes();
    if b.len() >= 2 && b[1] == b':' {
        let drive = (b[0] as char).to_ascii_lowercase();
        return format!("/{drive}{}", &s[2..]);
    }
    s
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).ok();
            if let Some(v) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Walks up until an existing directory is found (used when the current
/// folder is deleted or renamed outside the app).
pub fn nearest_existing(p: &Path) -> PathBuf {
    let mut cur = Some(p);
    while let Some(c) = cur {
        if c.is_dir() {
            return c.to_path_buf();
        }
        cur = c.parent();
    }
    home_dir()
}

pub fn same_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        let s = p.to_string_lossy().replace('/', "\\").to_lowercase();
        let t = s.trim_end_matches('\\').to_string();
        if t.ends_with(':') { format!("{t}\\") } else { t }
    };
    norm(a) == norm(b)
}

// ---------------------------------------------------------------------------
// In-app file clipboard + background operations
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct FileClip {
    pub paths: Vec<PathBuf>,
    pub cut: bool,
}

pub fn clipboard() -> &'static Mutex<Option<FileClip>> {
    static C: OnceLock<Mutex<Option<FileClip>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(None))
}

/// Picks a free name in `dir` like Explorer ("x - Copy", "x - Copy (2)").
pub fn unique_target(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let p = Path::new(name);
    let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    for i in 1.. {
        let n = if i == 1 {
            format!("{stem} - Copy{ext}")
        } else {
            format!("{stem} - Copy ({i}){ext}")
        };
        let c = dir.join(n);
        if !c.exists() {
            return c;
        }
    }
    unreachable!()
}

/// A free name in `dir` based on `name`: "x.txt", "x (2).txt", ...
pub fn unique_new_name(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let p = Path::new(name);
    let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    (2..).map(|i| dir.join(format!("{stem} ({i}){ext}"))).find(|p| !p.exists()).unwrap()
}

/// Creates a new file of type `t` in `dir` (its text, or a copy of its
/// template file); never overwrites anything.
pub fn create_new_file(dir: &Path, t: &crate::config::NewFileType) -> io::Result<PathBuf> {
    if let Some(problem) = t.problem() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("“{}”: {problem}", t.label)));
    }
    let p = unique_new_name(dir, t.file_name.trim());
    let mut f = fs::OpenOptions::new().write(true).create_new(true).open(&p)?;
    match t.template.as_ref().filter(|t| !t.as_os_str().is_empty()) {
        Some(template) => {
            io::copy(&mut fs::File::open(template)?, &mut f)?;
        }
        None => io::Write::write_all(&mut f, t.content.as_bytes())?,
    }
    Ok(p)
}

pub fn unique_new_folder(dir: &Path) -> PathBuf {
    let base = dir.join("New folder");
    if !base.exists() {
        return base;
    }
    (2..).map(|i| dir.join(format!("New folder ({i})"))).find(|p| !p.exists()).unwrap()
}

fn copy_recursive(src: &Path, dst: &Path) -> io::Result<()> {
    let md = fs::symlink_metadata(src)?;
    if md.is_dir() {
        fs::create_dir_all(dst)?;
        for e in fs::read_dir(src)? {
            let e = e?;
            copy_recursive(&e.path(), &dst.join(e.file_name()))?;
        }
    } else {
        fs::copy(src, dst)?;
    }
    Ok(())
}

/// What to do when an item with the same name is already in the destination.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Conflict {
    /// Overwrite files; folders are merged (files inside are overwritten).
    Replace,
    /// Copy or move under a free name ("x - Copy.txt").
    KeepBoth,
    /// Leave those items where they are.
    Skip,
}

/// The names in `paths` that already exist in `dest_dir` and would need a
/// [`Conflict`] decision. Copies into their own folder always get a new
/// name, and moves into their own folder do nothing, so those don't count.
pub fn conflicts(paths: &[PathBuf], dest_dir: &Path) -> Vec<String> {
    paths
        .iter()
        .filter(|src| !src.parent().is_some_and(|p| same_path(p, dest_dir)))
        .filter_map(|src| src.file_name())
        .filter(|name| dest_dir.join(name).exists())
        .map(|name| name.to_string_lossy().into_owned())
        .collect()
}

/// Copies or moves `paths` into `dest_dir` on a background thread.
/// `done` is called with a status message when finished. With `tags`, the
/// tags of copied/moved files go along (see `meta`). Name clashes are
/// handled as `choices` says for each name (see [`conflicts`]); a clash
/// without a choice keeps both.
pub fn paste_into(
    paths: Vec<PathBuf>,
    dest_dir: PathBuf,
    cut: bool,
    tags: bool,
    choices: std::collections::HashMap<String, Conflict>,
    done: impl FnOnce(String) + Send + 'static,
) {
    std::thread::spawn(move || {
        let (msg, _) = transfer_now(&paths, &dest_dir, cut, tags, &choices);
        done(msg);
    });
}

/// The work of [`paste_into`], on the calling thread. Returns the status
/// message and the number of items done.
fn transfer_now(
    paths: &[PathBuf],
    dest_dir: &Path,
    cut: bool,
    tags: bool,
    choices: &std::collections::HashMap<String, Conflict>,
) -> (String, usize) {
    let mut ok = 0;
    let mut skipped = 0;
    let mut errors = Vec::new();
    for src in paths {
        let Some(name) = src.file_name() else { continue };
        let name = name.to_string_lossy();
        if cut && src.parent().is_some_and(|p| same_path(p, dest_dir)) {
            continue; // moving into the same folder is a no-op
        }
        if src.is_dir() && dest_dir.starts_with(src) {
            errors.push(format!("{name}: cannot paste a folder into itself"));
            continue;
        }
        let is_file = !src.is_dir();
        let same_folder = src.parent().is_some_and(|p| same_path(p, dest_dir));
        let existing = dest_dir.join(&*name);
        let target = if same_folder || !existing.exists() {
            unique_target(dest_dir, &name)
        } else {
            match choices.get(&*name).copied().unwrap_or(Conflict::KeepBoth) {
                Conflict::Skip => {
                    skipped += 1;
                    continue;
                }
                Conflict::KeepBoth => unique_target(dest_dir, &name),
                Conflict::Replace => {
                    if existing.is_dir() == is_file {
                        let kind = if is_file { "folder" } else { "file" };
                        errors.push(format!("{name}: a {kind} with this name is already there"));
                        continue;
                    }
                    if tags
                        && is_file
                        && let Err(e) = crate::meta::remove_entries(dest_dir, &[name.to_string()])
                    {
                        errors.push(format!("{name}: tags of the replaced file not removed: {e}"));
                    }
                    existing
                }
            }
        };
        let res = if cut {
            fs::rename(src, &target).or_else(|_| {
                copy_recursive(src, &target)?;
                if src.is_dir() {
                    fs::remove_dir_all(src)
                } else {
                    fs::remove_file(src)
                }
            })
        } else {
            copy_recursive(src, &target)
        };
        match res {
            Ok(()) => {
                ok += 1;
                if tags
                    && is_file
                    && let Err(e) = crate::meta::transfer_entry(src, &target, cut)
                {
                    errors.push(format!("{name}: tags not carried over: {e}"));
                }
            }
            Err(e) => errors.push(format!("{name}: {e}")),
        }
    }
    let verb = if cut { "Moved" } else { "Copied" };
    let mut msg = format!("{verb} {ok} item(s)");
    if skipped > 0 {
        msg += &format!(", skipped {skipped}");
    }
    if !errors.is_empty() {
        msg += &format!(", {} failed: {}", errors.len(), errors.join("; "));
    }
    (msg, ok)
}

/// Moves `paths` to the Recycle Bin. With `tags`, the tag entries of deleted
/// files are removed too (a folder's own tags go to the bin with it).
pub fn trash_paths(paths: Vec<PathBuf>, tags: bool, done: impl FnOnce(String) + Send + 'static) {
    std::thread::spawn(move || {
        let n = paths.len();
        let files: Vec<PathBuf> = paths.iter().filter(|p| !p.is_dir()).cloned().collect();
        let msg = match trash::delete_all(&paths) {
            Ok(()) => {
                if tags {
                    let mut by_dir: std::collections::BTreeMap<PathBuf, Vec<String>> = Default::default();
                    for f in &files {
                        if let (Some(d), Some(name)) = (f.parent(), f.file_name()) {
                            by_dir.entry(d.to_path_buf()).or_default().push(name.to_string_lossy().into_owned());
                        }
                    }
                    for (d, names) in by_dir {
                        if let Err(e) = crate::meta::remove_entries(&d, &names) {
                            report(format!("Could not update tags in {}: {e}", d.display()));
                        }
                    }
                }
                format!("Moved {n} item(s) to the Recycle Bin")
            }
            Err(e) => format!("Delete failed: {e}"),
        };
        done(msg);
    });
}

// ---------------------------------------------------------------------------
// Opening files with their default app
// ---------------------------------------------------------------------------

/// Errors from background work, shown in the status bar by the app.
pub fn report(msg: String) {
    reports().lock().unwrap().push(msg);
}

pub fn take_reports() -> Vec<String> {
    std::mem::take(&mut *reports().lock().unwrap())
}

fn reports() -> &'static Mutex<Vec<String>> {
    static R: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(Vec::new()))
}

/// Opens a file with its default application, exactly like double-clicking
/// it in Explorer (ShellExecuteW). Runs on a short-lived worker thread because
/// some handlers (network paths, DDE-based apps) can block for a moment; the
/// UI never waits.
pub fn shell_open(path: &Path, ctx: &eframe::egui::Context) {
    let path = path.to_path_buf();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        if let Err(e) = shell_open_blocking(&path) {
            report(format!("Could not open {}: {e}", path.display()));
            ctx.request_repaint();
        }
    });
}

#[cfg(windows)]
fn shell_open_blocking(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    type Hwnd = isize;
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ShellExecuteW(hwnd: Hwnd, op: *const u16, file: *const u16, params: *const u16, dir: *const u16, show: i32) -> isize;
    }
    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoInitializeEx(reserved: *const core::ffi::c_void, coinit: u32) -> i32;
        fn CoUninitialize();
    }
    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const COINIT_DISABLE_OLE1DDE: u32 = 0x4;
    const SW_SHOWNORMAL: i32 = 1;

    let wide = |s: &std::ffi::OsStr| s.encode_wide().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let file = wide(path.as_os_str());
    let dir = path.parent().map(|p| wide(p.as_os_str()));
    // Some shell handlers need COM; Microsoft recommends this init for ShellExecute.
    let hr = unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
    let code = unsafe {
        ShellExecuteW(
            0,
            std::ptr::null(),
            file.as_ptr(),
            std::ptr::null(),
            dir.as_ref().map_or(std::ptr::null(), |d| d.as_ptr()),
            SW_SHOWNORMAL,
        )
    };
    if hr >= 0 {
        unsafe { CoUninitialize() };
    }
    // Per the docs, values > 32 mean success.
    if code > 32 {
        Ok(())
    } else {
        Err(match code {
            2 | 3 => io::Error::new(io::ErrorKind::NotFound, "file not found"),
            5 => io::Error::new(io::ErrorKind::PermissionDenied, "access denied"),
            31 => io::Error::other("no application is associated with this file type"),
            _ => io::Error::other(format!("ShellExecute error {code}")),
        })
    }
}

/// Paint the native title bar dark or light to match the app theme.
/// (Windows draws it light by default, regardless of the app's colors.)
pub fn set_title_bar_dark(window: &impl raw_window_handle::HasWindowHandle, dark: bool) {
    #[cfg(windows)]
    {
        use raw_window_handle::RawWindowHandle;
        #[link(name = "dwmapi")]
        unsafe extern "system" {
            fn DwmSetWindowAttribute(hwnd: isize, attr: u32, value: *const std::ffi::c_void, size: u32) -> i32;
        }
        const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
        let Ok(handle) = window.window_handle() else { return };
        if let RawWindowHandle::Win32(h) = handle.as_raw() {
            let value: i32 = dark.into();
            // SAFETY: valid HWND from winit; the value outlives the call.
            unsafe {
                DwmSetWindowAttribute(h.hwnd.get(), DWMWA_USE_IMMERSIVE_DARK_MODE, (&value as *const i32).cast(), 4);
            }
        }
    }
    #[cfg(not(windows))]
    let _ = (window, dark);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_clashes_replace_keep_both_or_skip() {
        let root = std::env::temp_dir().join(format!("ff_conflict_{}", std::process::id()));
        let (src, dst) = (root.join("src"), root.join("dst"));
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::create_dir_all(dst.join("sub")).unwrap();
        fs::write(src.join("a.txt"), "new").unwrap();
        fs::write(src.join("b.txt"), "b").unwrap();
        fs::write(src.join("sub").join("in.txt"), "new").unwrap();
        fs::write(dst.join("a.txt"), "old").unwrap();
        fs::write(dst.join("sub").join("other.txt"), "keep").unwrap();
        let paths = vec![src.join("a.txt"), src.join("b.txt"), src.join("sub")];
        assert_eq!(conflicts(&paths, &dst), ["a.txt", "sub"]);
        // Copies into their own folder never count as a clash.
        assert!(conflicts(&paths, &src).is_empty());

        let all = |c| conflicts(&paths, &dst).into_iter().map(|n| (n, c)).collect();
        let (_, n) = transfer_now(&paths, &dst, false, false, &all(Conflict::Skip));
        assert_eq!(n, 1);
        assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "old");

        transfer_now(&paths[..1], &dst, false, false, &all(Conflict::KeepBoth));
        assert_eq!(fs::read_to_string(dst.join("a - Copy.txt")).unwrap(), "new");
        assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "old");

        // A different choice per name.
        let mixed = [("a.txt".to_string(), Conflict::KeepBoth), ("sub".to_string(), Conflict::Skip)].into();
        transfer_now(&paths, &dst, false, false, &mixed);
        assert!(dst.join("a - Copy (2).txt").exists());
        assert!(!dst.join("sub").join("in.txt").exists());

        // Replace overwrites files and merges folders.
        let (_, n) = transfer_now(&paths, &dst, true, false, &all(Conflict::Replace));
        assert_eq!(n, 3);
        assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "new");
        assert_eq!(fs::read_to_string(dst.join("sub").join("in.txt")).unwrap(), "new");
        assert_eq!(fs::read_to_string(dst.join("sub").join("other.txt")).unwrap(), "keep");
        assert!(!src.join("a.txt").exists() && !src.join("sub").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn posix_roundtrip() {
        assert_eq!(from_posix("/c/Users/x"), PathBuf::from("C:\\Users\\x"));
        assert_eq!(from_posix("/mnt/d/a/b"), PathBuf::from("D:\\a\\b"));
        assert_eq!(
            from_posix("file://localhost/C:/Program%20Files"),
            PathBuf::from("C:\\Program Files")
        );
        assert_eq!(from_posix("file://host/c/x"), PathBuf::from("C:\\x"));
        assert_eq!(from_posix("/c"), PathBuf::from("C:\\"));
        assert_eq!(to_posix(Path::new("C:\\Users\\x")), "/c/Users/x");
    }

    #[test]
    fn new_files_never_overwrite() {
        let dir = std::env::temp_dir().join(format!("ff_newfile_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let types = crate::config::NewFileType::defaults();
        let a = create_new_file(&dir, &types[0]).unwrap();
        let b = create_new_file(&dir, &types[0]).unwrap();
        assert_eq!(a.file_name().unwrap(), "New Text Document.txt");
        assert_eq!(b.file_name().unwrap(), "New Text Document (2).txt");
        let html = create_new_file(&dir, types.iter().find(|t| t.label == "HTML page").unwrap()).unwrap();
        assert!(fs::read_to_string(html).unwrap().starts_with("<!DOCTYPE html>"));

        // A template file is copied as-is, under the configured name.
        let template = dir.join("template.bin");
        fs::write(&template, [1u8, 2, 3]).unwrap();
        let custom = crate::config::NewFileType {
            label: "Word document".into(),
            file_name: "New Document.docx".into(),
            content: String::new(),
            template: Some(template),
        };
        let doc = create_new_file(&dir, &custom).unwrap();
        assert_eq!(doc.file_name().unwrap(), "New Document.docx");
        assert_eq!(fs::read(&doc).unwrap(), [1, 2, 3]);

        // Bad names are refused, nothing is created outside `dir`.
        let bad = crate::config::NewFileType {
            label: "x".into(),
            file_name: "..\\escape.txt".into(),
            ..Default::default()
        };
        assert!(create_new_file(&dir, &bad).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn natural() {
        assert_eq!(natural_cmp("file2", "file10"), Ordering::Less);
        assert_eq!(natural_cmp("a", "b"), Ordering::Less);
        assert_eq!(natural_cmp("x01", "x1"), Ordering::Equal);
    }
}

#[cfg(not(windows))]
fn shell_open_blocking(path: &Path) -> io::Result<()> {
    std::process::Command::new("xdg-open").arg(path).spawn().map(|_| ())
}
