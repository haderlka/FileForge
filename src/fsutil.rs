//! Filesystem helpers: fast directory listing, formatting, path conversions,
//! and background file operations (copy / move / trash).

use std::cmp::Ordering;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use crate::jobs::Job;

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
    if let Some(server) = unc_server(path) {
        return list_server(&server);
    }
    if crate::zipfs::is_zip_file(path) {
        return crate::zipfs::list(path, "");
    }
    if let Some((zip, inner)) = crate::zipfs::split(path) {
        return crate::zipfs::list(&zip, &inner);
    }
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

/// Drives with their type and label. Removable drives without media can
/// take a moment, so call this off the UI thread.
pub fn drives() -> Vec<crate::shell::Drive> {
    crate::shell::drives()
}

/// `\\server` (a network computer, not one of its shares): the server name.
pub fn unc_server(p: &Path) -> Option<String> {
    let s = p.to_string_lossy();
    let rest = s.strip_prefix("\\\\").or_else(|| s.strip_prefix("//"))?;
    if rest.starts_with('?') || rest.starts_with('.') {
        return None;
    }
    let rest = rest.trim_end_matches(['\\', '/']);
    (!rest.is_empty() && !rest.contains(['\\', '/'])).then(|| rest.to_string())
}

/// The parent folder, like `Path::parent`, but the parent of a network
/// share (`\\server\share`) is the computer (`\\server`), which lists its shares.
pub fn parent_dir(p: &Path) -> Option<PathBuf> {
    if unc_server(p).is_some() {
        return None; // Rust would call "\\" the parent of "\\\\nas"
    }
    if let Some(parent) = p.parent() {
        return Some(parent.to_path_buf());
    }
    use std::path::{Component, Prefix};
    match p.components().next() {
        Some(Component::Prefix(px)) => match px.kind() {
            Prefix::UNC(server, _) | Prefix::VerbatimUNC(server, _) => Some(PathBuf::from(format!("\\\\{}", server.to_string_lossy()))),
            _ => None,
        },
        _ => None,
    }
}

/// The folders from the top down to `p` (for breadcrumbs), including the
/// network computer above a share.
pub fn ancestors(p: &Path) -> Vec<PathBuf> {
    let mut v = vec![p.to_path_buf()];
    while let Some(parent) = parent_dir(v.last().unwrap()) {
        v.push(parent);
    }
    v.reverse();
    v
}

/// Something a file view can show: a folder, a zip file or a folder inside
/// one, or a network computer. Can block on network paths.
pub fn is_folder(p: &Path) -> bool {
    p.is_dir() || crate::zipfs::is_folder(p) || unc_server(p).is_some_and(|s| crate::shell::list_shares(&s).is_ok())
}

/// Without the `\\?\` prefix (for display, the shell, and comparisons).
pub fn plain_path(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix("\\\\?\\UNC\\") {
        PathBuf::from(format!("\\\\{rest}"))
    } else if let Some(rest) = s.strip_prefix("\\\\?\\") {
        PathBuf::from(rest)
    } else {
        p.to_path_buf()
    }
}

/// With the `\\?\` prefix, so Win32 calls accept paths longer than 260
/// characters even where long paths are off. (Rust's `std::fs` does this by itself.)
pub fn long_path(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if s.starts_with("\\\\?\\") || !p.is_absolute() {
        return p.to_path_buf();
    }
    match s.strip_prefix("\\\\") {
        Some(unc) => PathBuf::from(format!("\\\\?\\UNC\\{unc}")),
        None => PathBuf::from(format!("\\\\?\\{s}")),
    }
}

/// A short, readable reason for a failed file operation (Windows error codes
/// that come up with permissions, network shares and long paths).
pub fn describe_error(e: &io::Error) -> String {
    let text = match e.raw_os_error() {
        Some(5) => "access denied: your account has no permission for this item",
        Some(32 | 33) => "the file is in use by another program",
        Some(3) => "the folder doesn't exist (or the path is too long)",
        Some(19) => "the disk is write-protected",
        Some(21) => "the drive is not ready",
        Some(39 | 112) => "there is not enough space on the disk",
        Some(51 | 53) => "network path not found: is the computer switched on and reachable?",
        Some(59 | 64) => "the network connection was lost",
        Some(67) => "the network share was not found: check its name",
        Some(86 | 1326) => "wrong user name or password for this network share",
        Some(1219) => "you are already connected to this server with another user name",
        Some(1222) => "the network is not available",
        Some(1272) => "Windows blocks guest access to this share (sign in with a user account)",
        Some(206 | 111) => "the path is too long: turn on long paths in Windows (LongPathsEnabled) and try again",
        Some(1235) => "cancelled",
        _ => return e.to_string(),
    };
    text.to_string()
}

fn is_denied(e: &io::Error) -> bool {
    e.raw_os_error() == Some(5)
}

/// The shares of a network computer as folder entries.
fn list_server(server: &str) -> io::Result<Vec<Entry>> {
    Ok(crate::shell::list_shares(server)?
        .into_iter()
        .map(|(name, hidden)| Entry {
            lower: name.to_lowercase(),
            name,
            is_dir: true,
            size: 0,
            modified: None,
            hidden,
            ext: String::new(),
        })
        .collect())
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
    let mut cur = Some(p.to_path_buf());
    while let Some(c) = cur {
        if is_folder(&c) {
            return c;
        }
        cur = parent_dir(&c);
    }
    home_dir()
}

pub fn same_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        let s = plain_path(p).to_string_lossy().replace('/', "\\").to_lowercase();
        let t = s.trim_end_matches('\\').to_string();
        if t.ends_with(':') { format!("{t}\\") } else { t }
    };
    norm(a) == norm(b)
}

/// Like [`same_path`], but asks the file system when the texts differ: a folder
/// can be reached by its short name (`C:\Users\RUNNER~1`), a mapped drive or a
/// link. Slower, so only for the few candidates of an operation.
fn same_folder(a: &Path, b: &Path) -> bool {
    same_path(a, b) || matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(a), Ok(b)) if same_path(&a, &b))
}

// ---------------------------------------------------------------------------
// Background operations
// ---------------------------------------------------------------------------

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

/// What to do when an item with the same name is already in the destination.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Conflict {
    /// Overwrite files; folders are merged (files inside are overwritten).
    /// The overwritten files go to the Recycle Bin first, so undo can bring them back.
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

fn items_label(n: usize) -> String {
    if n == 1 { "1 item".into() } else { format!("{n} items") }
}

fn display_name(p: &Path) -> String {
    p.file_name()
        .map_or_else(|| p.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned())
}

fn cancelled_error() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "cancelled")
}

/// Adds the size and count of every file under `p` to the job's totals.
fn count_into(p: &Path, job: &Job) {
    let Ok(md) = fs::symlink_metadata(p) else { return };
    if md.is_dir() {
        if let Ok(rd) = fs::read_dir(p) {
            for e in rd.flatten() {
                if job.cancelled() {
                    return;
                }
                count_into(&e.path(), job);
            }
        }
    } else {
        job.add_total(md.len(), 1);
    }
}

/// Files under `target` that copying `src` there would overwrite.
fn would_overwrite(src: &Path, target: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    fn walk(src: &Path, target: &Path, out: &mut Vec<PathBuf>) {
        match fs::symlink_metadata(src) {
            Ok(md) if md.is_dir() => {
                if target.is_dir()
                    && let Ok(rd) = fs::read_dir(src)
                {
                    for e in rd.flatten() {
                        walk(&e.path(), &target.join(e.file_name()), out);
                    }
                }
            }
            Ok(_) if target.is_file() => out.push(target.to_path_buf()),
            _ => {}
        }
    }
    walk(src, target, &mut out);
    out
}

/// Copies one file with progress, pause and cancel (CopyFileExW on Windows:
/// keeps attributes and dates like Explorer, and accepts long paths).
#[cfg(windows)]
fn copy_file(src: &Path, dst: &Path, job: &Job) -> io::Result<()> {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        COPYFILE_FLAGS, COPYPROGRESSROUTINE_PROGRESS, CopyFileExW, LPPROGRESS_ROUTINE_CALLBACK_REASON, PROGRESS_CANCEL, PROGRESS_CONTINUE,
    };
    use windows::core::HSTRING;
    struct Ctx<'a> {
        job: &'a Job,
        last: u64,
    }
    unsafe extern "system" fn progress(
        _total: i64,
        transferred: i64,
        _stream_size: i64,
        _stream_transferred: i64,
        _stream: u32,
        _reason: LPPROGRESS_ROUTINE_CALLBACK_REASON,
        _src: HANDLE,
        _dst: HANDLE,
        data: *const core::ffi::c_void,
    ) -> COPYPROGRESSROUTINE_PROGRESS {
        // SAFETY: `data` is the Ctx below, alive for the whole call.
        let ctx = unsafe { &mut *(data as *mut Ctx) };
        let t = transferred.max(0) as u64;
        ctx.job.add_done(t.saturating_sub(ctx.last), 0);
        ctx.last = t;
        if ctx.job.checkpoint() { PROGRESS_CONTINUE } else { PROGRESS_CANCEL }
    }
    let mut ctx = Ctx { job, last: 0 };
    let (s, d) = (HSTRING::from(long_path(src).as_os_str()), HSTRING::from(long_path(dst).as_os_str()));
    let res = unsafe {
        CopyFileExW(
            &s,
            &d,
            Some(progress),
            Some(&mut ctx as *mut Ctx as *const core::ffi::c_void),
            None,
            COPYFILE_FLAGS(0),
        )
    };
    res.map_err(|e| {
        let code = (e.code().0 as u32) & 0xFFFF;
        if code == 1235 {
            cancelled_error()
        } else {
            io::Error::from_raw_os_error(code as i32)
        }
    })
}

#[cfg(not(windows))]
fn copy_file(src: &Path, dst: &Path, job: &Job) -> io::Result<()> {
    if !job.checkpoint() {
        return Err(cancelled_error());
    }
    let n = fs::copy(src, dst)?;
    job.add_done(n, 0);
    Ok(())
}

/// Copies a file or folder tree. The topmost items that didn't exist
/// before go to `created` (a merged folder lists what was new inside it).
fn copy_tree(src: &Path, dst: &Path, job: &Job, created: &mut Vec<PathBuf>) -> io::Result<()> {
    fn rec(src: &Path, dst: &Path, job: &Job, created: &mut Vec<PathBuf>, record: bool) -> io::Result<()> {
        if !job.checkpoint() {
            return Err(cancelled_error());
        }
        let md = fs::symlink_metadata(src)?;
        if md.is_dir() {
            let existed = dst.is_dir();
            if !existed {
                fs::create_dir_all(dst)?;
                if record {
                    created.push(dst.to_path_buf());
                }
            }
            for e in fs::read_dir(src)? {
                let e = e?;
                rec(&e.path(), &dst.join(e.file_name()), job, created, record && existed)?;
            }
        } else {
            let new = !dst.exists();
            job.set_current(display_name(src));
            copy_file(src, dst, job)?;
            if record && new {
                created.push(dst.to_path_buf());
            }
            job.add_done(0, 1);
        }
        Ok(())
    }
    rec(src, dst, job, created, true)
}

/// Copies or moves `paths` into `dest_dir` on a background thread, with an
/// entry in the progress window. `done` is called with a status message
/// when finished. With `tags`, the tags of copied/moved files go along (see
/// `meta`). Name clashes are handled as `choices` says for each name (see
/// [`conflicts`]); a clash without a choice keeps both. The operation can
/// be undone (see `undo`).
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

/// One item of a copy or move, after the name clash was decided.
struct Planned {
    src: PathBuf,
    target: PathBuf,
    /// Extracted from a zip file (always a copy).
    from_zip: bool,
    is_dir: bool,
    replace: bool,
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
    let at = SystemTime::now();
    let verb_ing = if cut { "Moving" } else { "Copying" };
    let job = crate::jobs::start(format!("{verb_ing} {} to “{}”", items_label(paths.len()), display_name(dest_dir)));
    let mut ok = 0;
    let mut skipped = 0;
    let mut errors = Vec::new();
    let mut denied: Vec<(PathBuf, PathBuf)> = Vec::new();

    if crate::zipfs::is_inside(dest_dir) || crate::zipfs::is_zip_file(dest_dir) || unc_server(dest_dir).is_some() {
        let msg = "Nothing copied: you can't put items into a zip file or a network computer's share list".to_string();
        job.finish(crate::jobs::JobEnd {
            message: msg.clone(),
            errors: Vec::new(),
            retry: None,
        });
        return (msg, 0);
    }

    // 1. Decide each item's target.
    let mut plans = Vec::new();
    for src in paths {
        let Some(name) = src.file_name() else { continue };
        let name = name.to_string_lossy();
        let from_zip = crate::zipfs::is_inside(src);
        if cut && !from_zip && src.parent().is_some_and(|p| same_path(p, dest_dir)) {
            continue; // moving into the same folder is a no-op
        }
        let is_dir = if from_zip { crate::zipfs::is_folder(src) } else { src.is_dir() };
        if is_dir && dest_dir.starts_with(src) {
            errors.push(format!("{name}: cannot paste a folder into itself"));
            continue;
        }
        let same_folder = src.parent().is_some_and(|p| same_path(p, dest_dir));
        let existing = dest_dir.join(&*name);
        let mut replace = false;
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
                    if existing.is_dir() != is_dir {
                        let kind = if is_dir { "file" } else { "folder" };
                        errors.push(format!("{name}: a {kind} with this name is already there"));
                        continue;
                    }
                    if tags
                        && !is_dir
                        && let Err(e) = crate::meta::remove_entries(dest_dir, &[name.to_string()])
                    {
                        errors.push(format!("{name}: tags of the replaced file not removed: {e}"));
                    }
                    replace = true;
                    existing
                }
            }
        };
        plans.push(Planned {
            src: src.clone(),
            target,
            from_zip,
            is_dir,
            replace,
        });
    }

    // 2. Files that would be overwritten go to the Recycle Bin first.
    let overwrite: Vec<PathBuf> = plans
        .iter()
        .filter(|p| p.replace)
        .flat_map(|p| {
            if p.from_zip {
                crate::zipfs::would_overwrite(&p.src, &p.target)
            } else {
                would_overwrite(&p.src, &p.target)
            }
        })
        .collect();
    let mut replaced = Vec::new();
    if !overwrite.is_empty() {
        job.set_current(format!("Moving {} replaced file(s) to the Recycle Bin", overwrite.len()));
        let _ = trash::delete_all(&overwrite);
        replaced = overwrite.iter().filter(|p| !p.exists()).cloned().collect();
        let lost = overwrite.len() - replaced.len();
        if lost > 0 {
            errors.push(format!(
                "{lost} replaced file(s) could not go to the Recycle Bin and were overwritten for good"
            ));
        }
    }

    // 3. Moves within one drive are a rename.
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut created: Vec<PathBuf> = Vec::new();
    let mut to_copy = Vec::new();
    for p in plans {
        if cut && !p.from_zip && !p.target.exists() {
            match fs::rename(&p.src, &p.target) {
                Ok(()) => {
                    ok += 1;
                    job.add_done(0, 0);
                    if tags
                        && !p.is_dir
                        && let Err(e) = crate::meta::transfer_entry(&p.src, &p.target, true)
                    {
                        errors.push(format!("{}: tags not carried over: {e}", display_name(&p.src)));
                    }
                    moved.push((p.src, p.target));
                    continue;
                }
                Err(e) if is_denied(&e) => {
                    errors.push(format!("{}: {}", display_name(&p.src), describe_error(&e)));
                    denied.push((p.src, p.target));
                    continue;
                }
                Err(_) => {} // another drive, or a folder to merge: copy, then delete
            }
        }
        to_copy.push(p);
    }

    // 4. Count what there is to copy, then copy it.
    if !to_copy.is_empty() {
        job.scanning.store(true, std::sync::atomic::Ordering::Relaxed);
        for p in &to_copy {
            if p.from_zip {
                if let Ok((bytes, files)) = crate::zipfs::total_size(&p.src) {
                    job.add_total(bytes, files);
                }
            } else {
                count_into(&p.src, &job);
            }
        }
        job.scanning.store(false, std::sync::atomic::Ordering::Relaxed);
    }
    let mut cancelled = false;
    for p in to_copy {
        if !job.checkpoint() {
            cancelled = true;
            break;
        }
        let name = display_name(&p.src);
        let mut new_items = Vec::new();
        let res = if p.from_zip {
            crate::zipfs::extract(&p.src, &p.target, &job, &mut |c| new_items.push(c))
        } else {
            copy_tree(&p.src, &p.target, &job, &mut new_items)
        };
        match res {
            Ok(()) => {
                ok += 1;
                if cut && !p.from_zip {
                    let removed = if p.is_dir {
                        fs::remove_dir_all(&p.src)
                    } else {
                        fs::remove_file(&p.src)
                    };
                    if let Err(e) = removed {
                        errors.push(format!(
                            "{name}: copied, but the original could not be removed: {}",
                            describe_error(&e)
                        ));
                    }
                    // Each new item came from the same place under the source.
                    for c in new_items {
                        let rel = c.strip_prefix(&p.target).map(Path::to_path_buf).unwrap_or_default();
                        let from = if rel.as_os_str().is_empty() {
                            p.src.clone()
                        } else {
                            p.src.join(rel)
                        };
                        moved.push((from, c));
                    }
                } else {
                    created.extend(new_items);
                }
                if tags
                    && !p.is_dir
                    && !p.from_zip
                    && let Err(e) = crate::meta::transfer_entry(&p.src, &p.target, cut)
                {
                    errors.push(format!("{name}: tags not carried over: {e}"));
                }
            }
            Err(e) => {
                created.extend(new_items); // a partial copy; undo removes it
                if e.kind() == io::ErrorKind::Interrupted {
                    cancelled = true;
                    break;
                }
                if is_denied(&e) {
                    denied.push((p.src.clone(), p.target.clone()));
                }
                errors.push(format!("{name}: {}", describe_error(&e)));
            }
        }
    }

    // 5. Undo, message, follow-up.
    crate::undo::push(crate::undo::Undo::Copy {
        created,
        replaced: if cut { Vec::new() } else { replaced.clone() },
        at,
    });
    if cut {
        crate::undo::push(crate::undo::Undo::Move { moved, replaced, at });
    }
    let verb = if cut { "Moved" } else { "Copied" };
    let mut msg = format!("{verb} {ok} item(s)");
    if skipped > 0 {
        msg += &format!(", skipped {skipped}");
    }
    if cancelled {
        msg += ", then cancelled (Ctrl+Z undoes what was done)";
    }
    if !errors.is_empty() {
        msg += &format!(", {} problem(s): {}", errors.len(), errors.join("; "));
    }
    let retry = (!denied.is_empty()).then_some(crate::jobs::Retry::Admin(if cut {
        crate::shell::AdminOp::Move(denied)
    } else {
        crate::shell::AdminOp::Copy(denied)
    }));
    job.finish(crate::jobs::JobEnd {
        message: msg.clone(),
        errors,
        retry,
    });
    (msg, ok)
}

/// Moves one item back (for undo): a rename, or copy and delete across drives.
pub(crate) fn move_item(from: &Path, to: &Path, tags: bool, job: &Job) -> Result<(), String> {
    if to.exists() {
        return Err(format!("something named “{}” is there again", display_name(to)));
    }
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).map_err(|e| describe_error(&e))?;
    }
    let is_file = from.is_file();
    if fs::rename(from, to).is_err() {
        let mut created = Vec::new();
        copy_tree(from, to, job, &mut created).map_err(|e| describe_error(&e))?;
        let removed = if is_file { fs::remove_file(from) } else { fs::remove_dir_all(from) };
        removed.map_err(|e| format!("copied back, but not removed: {}", describe_error(&e)))?;
    }
    if tags && is_file {
        crate::meta::transfer_entry(from, to, true).map_err(|e| format!("tags not carried over: {e}"))?;
    }
    Ok(())
}

/// Moves `paths` to the Recycle Bin now. Returns the items that went and
/// those that didn't, with the error. With `tags`, the tag entries of
/// deleted files are removed (a folder's own tags go to the bin with it).
fn trash_items(paths: &[PathBuf], tags: bool) -> (Vec<PathBuf>, Vec<PathBuf>, Option<String>) {
    let files: Vec<&PathBuf> = paths.iter().filter(|p| !p.is_dir()).collect();
    let err = trash::delete_all(paths).err().map(|e| e.to_string());
    let (gone, left): (Vec<PathBuf>, Vec<PathBuf>) = paths.iter().cloned().partition(|p| !p.exists());
    if tags {
        let mut by_dir: std::collections::BTreeMap<PathBuf, Vec<String>> = Default::default();
        for f in files.into_iter().filter(|f| gone.contains(f)) {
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
    (gone, left, err)
}

/// [`trash_items`] for undo: an error message if anything stayed.
pub(crate) fn trash_now(paths: &[PathBuf], tags: bool) -> Result<(), String> {
    let (_, left, err) = trash_items(paths, tags);
    if left.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{} item(s) could not go to the Recycle Bin: {}",
            left.len(),
            err.unwrap_or_default()
        ))
    }
}

/// Brings items deleted since about `at` back from the Recycle Bin (the
/// latest deletion of each path). Returns the problems.
pub(crate) fn restore_from_trash(paths: &[PathBuf], at: SystemTime) -> Vec<String> {
    if paths.is_empty() {
        return Vec::new();
    }
    let since = at.duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64) - 5;
    let find = |items: &[trash::TrashItem]| -> Vec<Option<trash::TrashItem>> {
        paths
            .iter()
            .map(|p| {
                let (parent, name) = (p.parent()?, p.file_name()?);
                items
                    .iter()
                    .filter(|it| it.time_deleted >= since && it.name == name && same_folder(&it.original_parent, parent))
                    .max_by_key(|it| it.time_deleted)
                    .cloned()
            })
            .collect()
    };
    // The Recycle Bin's list can lag a moment behind a deletion: look again briefly.
    let mut found = Vec::new();
    for attempt in 0..8 {
        let items = match trash::os_limited::list() {
            Ok(i) => i,
            Err(e) => return vec![format!("Recycle Bin can't be read: {e}")],
        };
        found = find(&items);
        if found.iter().all(Option::is_some) || attempt == 7 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    let mut chosen = Vec::new();
    let mut errors = Vec::new();
    for (p, it) in paths.iter().zip(found) {
        match it {
            Some(it) => chosen.push(it),
            None => errors.push(format!("{}: no longer in the Recycle Bin", display_name(p))),
        }
    }
    if !chosen.is_empty()
        && let Err(e) = trash::os_limited::restore_all(chosen)
    {
        errors.push(match e {
            trash::Error::RestoreCollision { path, .. } => {
                format!("{}: something with this name is there again", display_name(&path))
            }
            e => e.to_string(),
        });
    }
    errors
}

/// Moves `paths` to the Recycle Bin on a background thread (can be undone).
/// Items on drives without a Recycle Bin (network shares) are offered for
/// permanent deletion in the progress window instead; other failures can
/// be retried with administrator rights.
pub fn trash_paths(paths: Vec<PathBuf>, tags: bool, done: impl FnOnce(String) + Send + 'static) {
    std::thread::spawn(move || {
        let at = SystemTime::now();
        let job = crate::jobs::start(format!("Moving {} to the Recycle Bin", items_label(paths.len())));
        job.add_total(0, paths.len() as u64);
        let saved_tags: Vec<(PathBuf, Vec<String>)> = if tags {
            paths
                .iter()
                .filter(|p| p.is_file())
                .filter_map(|p| {
                    crate::meta::tags_of(p, false)
                        .ok()
                        .filter(|t| !t.is_empty())
                        .map(|t| (p.clone(), t))
                })
                .collect()
        } else {
            Vec::new()
        };
        let (gone, left, err) = trash_items(&paths, tags);
        job.add_done(0, gone.len() as u64);
        let mut msg = format!("Moved {} to the Recycle Bin", items_label(gone.len()));
        let mut errors = Vec::new();
        let mut retry = None;
        if !left.is_empty() {
            let (no_bin, other): (Vec<PathBuf>, Vec<PathBuf>) = left.into_iter().partition(|p| crate::shell::is_network(p));
            if !no_bin.is_empty() {
                errors.push(format!(
                    "{} on a network drive: network drives have no Recycle Bin",
                    items_label(no_bin.len())
                ));
                retry = Some(crate::jobs::Retry::DeletePermanently(no_bin));
            }
            if !other.is_empty() {
                errors.push(format!(
                    "{} could not go to the Recycle Bin: {}",
                    items_label(other.len()),
                    err.unwrap_or_default()
                ));
                if retry.is_none() {
                    retry = Some(crate::jobs::Retry::Admin(crate::shell::AdminOp::Recycle(other)));
                }
            }
            msg += &format!("; {}", errors.join("; "));
        }
        crate::undo::push(crate::undo::Undo::Trash {
            paths: gone,
            tags: saved_tags,
            at,
        });
        job.finish(crate::jobs::JobEnd {
            message: msg.clone(),
            errors,
            retry,
        });
        done(msg);
    });
}

/// Deletes `paths` for good (only offered for drives without a Recycle Bin,
/// after the user confirmed). Can't be undone.
pub fn delete_permanently(paths: Vec<PathBuf>) {
    std::thread::spawn(move || {
        let job = crate::jobs::start(format!("Deleting {} permanently", items_label(paths.len())));
        job.add_total(0, paths.len() as u64);
        let mut errors = Vec::new();
        for p in &paths {
            job.set_current(display_name(p));
            let r = if p.is_dir() { fs::remove_dir_all(p) } else { fs::remove_file(p) };
            if let Err(e) = r {
                errors.push(format!("{}: {}", display_name(p), describe_error(&e)));
            }
            job.add_done(0, 1);
        }
        let message = format!("Deleted {} permanently", items_label(paths.len() - errors.len()));
        job.finish(crate::jobs::JobEnd {
            message,
            errors,
            retry: None,
        });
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
        purge_from_bin(&root);
        fs::remove_dir_all(&root).unwrap();
    }

    /// Empties what the tests under `root` put in the Recycle Bin.
    fn purge_from_bin(root: &Path) {
        // The bin records long names; the temp folder can be a short one.
        let root = plain_path(&fs::canonicalize(root).unwrap());
        let mine: Vec<_> = trash::os_limited::list()
            .unwrap_or_default()
            .into_iter()
            .filter(|i| plain_path(&i.original_parent).starts_with(&root))
            .collect();
        let _ = trash::os_limited::purge_all(mine);
    }

    #[test]
    fn undo_brings_back_replaced_and_deleted_files() {
        let root = std::env::temp_dir().join(format!("ff_undo_bin_{}", std::process::id()));
        check_undo_from_bin(root);
    }

    /// The Recycle Bin records long names, also for a folder opened by its
    /// short one (GitHub's runners have such a temp folder: `RUNNER~1`).
    #[cfg(windows)]
    #[test]
    fn undo_works_in_a_folder_opened_by_its_short_name() {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let long = std::env::temp_dir().join(format!("ff_undo_short_name_{}", std::process::id()));
        fs::create_dir_all(&long).unwrap();
        let wide: Vec<u16> = long.as_os_str().encode_wide().chain([0]).collect();
        let mut buf = [0u16; 1024];
        let n = unsafe { windows::Win32::Storage::FileSystem::GetShortPathNameW(windows::core::PCWSTR(wide.as_ptr()), Some(&mut buf)) };
        let short = PathBuf::from(std::ffi::OsString::from_wide(&buf[..n as usize]));
        assert!(same_folder(&short, &long));
        assert!(!same_folder(&short, &std::env::temp_dir()));
        check_undo_from_bin(short);
    }

    fn check_undo_from_bin(root: PathBuf) {
        use crate::undo::{Undo, run};
        let _ = fs::remove_dir_all(&root);
        let (src, dst) = (root.join("src"), root.join("dst"));
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::write(src.join("a.txt"), "new").unwrap();
        fs::write(dst.join("a.txt"), "old").unwrap();
        let at = SystemTime::now();
        let choices = [("a.txt".to_string(), Conflict::Replace)].into();
        transfer_now(&[src.join("a.txt")], &dst, false, false, &choices);
        assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "new");

        // Undo right away (same second): the copy leaves, the old file comes back.
        let job = crate::jobs::start("test");
        let copy = Undo::Copy {
            created: vec![dst.join("a.txt")],
            replaced: vec![dst.join("a.txt")],
            at,
        };
        let (_, errors) = run(&copy, false, &job);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "old");

        // Delete, then undo the delete.
        let at = SystemTime::now();
        let (gone, left, _) = trash_items(&[dst.join("a.txt")], false);
        assert_eq!((gone.len(), left.len()), (1, 0));
        let del = Undo::Trash {
            paths: gone,
            tags: vec![],
            at,
        };
        let (_, errors) = run(&del, false, &job);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "old");
        purge_from_bin(&root);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn network_and_long_paths() {
        assert_eq!(unc_server(Path::new("\\\\nas")).as_deref(), Some("nas"));
        assert_eq!(unc_server(Path::new("\\\\nas\\")).as_deref(), Some("nas"));
        assert_eq!(unc_server(Path::new("\\\\nas\\media")), None);
        assert_eq!(unc_server(Path::new("\\\\?\\C:\\x")), None);
        assert_eq!(parent_dir(Path::new("\\\\nas\\media\\")), Some(PathBuf::from("\\\\nas")));
        assert_eq!(parent_dir(Path::new("C:\\")), None);
        assert_eq!(
            ancestors(Path::new("\\\\nas\\media\\x")),
            [
                PathBuf::from("\\\\nas"),
                PathBuf::from("\\\\nas\\media\\"),
                PathBuf::from("\\\\nas\\media\\x")
            ]
        );
        assert_eq!(long_path(Path::new("C:\\a")), PathBuf::from("\\\\?\\C:\\a"));
        assert_eq!(long_path(Path::new("\\\\nas\\m\\a")), PathBuf::from("\\\\?\\UNC\\nas\\m\\a"));
        assert_eq!(plain_path(&long_path(Path::new("\\\\nas\\m\\a"))), PathBuf::from("\\\\nas\\m\\a"));
        assert!(same_path(Path::new("\\\\?\\C:\\Users"), Path::new("c:\\users\\")));
        assert_eq!(
            describe_error(&io::Error::from_raw_os_error(53)),
            "network path not found: is the computer switched on and reachable?"
        );

        // A path longer than 260 characters: copy works.
        let root = std::env::temp_dir().join(format!("ff_long_{}", std::process::id()));
        let deep = (0..12).fold(root.clone(), |p, i| p.join(format!("{i:02}_{}", "x".repeat(24))));
        assert!(deep.to_string_lossy().len() > 300);
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("f.txt"), "long").unwrap();
        let job = crate::jobs::start("test");
        copy_file(&deep.join("f.txt"), &deep.join("g.txt"), &job).unwrap();
        assert_eq!(fs::read_to_string(deep.join("g.txt")).unwrap(), "long");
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
