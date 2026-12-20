//! Per-folder metadata: one hidden `.fileforge.json` in every folder that has
//! something to remember (today: tags). Only used when tags are enabled in the
//! settings.
//!
//! Why per folder: whatever folder you copy, zip or back up carries the data of
//! its own items with it, at every level. A file's data lives in the file of
//! the folder it is in; a folder's own data lives in its own file (`"self"`),
//! so backing up that folder keeps its tags too.
//!
//! ```json
//! {
//!   "version": 1,
//!   "self": { "tags": ["project"] },
//!   "entries": {
//!     "invoice.pdf": { "tags": ["tax", "paid"], "size": 48213, "modified": 1730542440 }
//!   }
//! }
//! ```
//!
//! `size` and `modified` (Unix seconds) are a fingerprint: when a file was
//! renamed outside FileForge, its entry is re-attached to the one untagged file
//! with the same fingerprint. Fields this version doesn't know are kept as they
//! are, so newer versions can add more without older ones destroying it.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

pub const FILE_NAME: &str = ".fileforge.json";

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct ItemMeta {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified: Option<u64>,
    /// Fields written by newer versions; kept untouched.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl ItemMeta {
    /// Nothing worth keeping (a fingerprint alone isn't).
    pub fn is_empty(&self) -> bool {
        self.tags.is_empty() && self.extra.is_empty()
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct FolderMeta {
    #[serde(default = "current_version")]
    pub version: u32,
    /// The folder's own data.
    #[serde(rename = "self", default, skip_serializing_if = "ItemMeta::is_empty")]
    pub own: ItemMeta,
    /// Data of the files in this folder, by file name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub entries: BTreeMap<String, ItemMeta>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

fn current_version() -> u32 {
    1
}

impl Default for FolderMeta {
    fn default() -> Self {
        Self {
            version: current_version(),
            own: ItemMeta::default(),
            entries: BTreeMap::new(),
            extra: serde_json::Map::new(),
        }
    }
}

impl FolderMeta {
    pub fn is_empty(&self) -> bool {
        self.own.is_empty() && self.entries.values().all(ItemMeta::is_empty) && self.extra.is_empty()
    }

    /// Entry of `name`; Windows names are case-insensitive, so fall back to that.
    pub fn get(&self, name: &str) -> Option<&ItemMeta> {
        self.entries
            .get(name)
            .or_else(|| self.entries.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v))
    }

    fn key_of(&self, name: &str) -> Option<String> {
        if self.entries.contains_key(name) {
            return Some(name.to_string());
        }
        self.entries.keys().find(|k| k.eq_ignore_ascii_case(name)).cloned()
    }

    pub fn tags(&self, name: &str) -> &[String] {
        self.get(name).map_or(&[], |m| m.tags.as_slice())
    }

    /// Removes and returns the entry of `name`.
    pub fn take(&mut self, name: &str) -> Option<ItemMeta> {
        let key = self.key_of(name)?;
        self.entries.remove(&key)
    }

    fn entry_mut(&mut self, name: &str) -> &mut ItemMeta {
        let key = self.key_of(name).unwrap_or_else(|| name.to_string());
        self.entries.entry(key).or_default()
    }

    /// Drops entries that hold nothing anymore.
    fn prune(&mut self) {
        self.entries.retain(|_, m| !m.is_empty());
    }

    /// Fixes up entries after changes made outside FileForge. `listing` is
    /// (name, is_dir, size, modified) of everything in the folder. Returns true
    /// if something changed.
    ///
    /// * An entry whose file is gone moves to the one untagged file with the
    ///   same size and modified time (= the file was renamed elsewhere).
    /// * Entries whose file is still there get their fingerprint refreshed.
    /// * Entries that match nothing are kept: the file may come back.
    pub fn reconcile(&mut self, listing: &[(String, bool, u64, Option<u64>)]) -> bool {
        let exists = |name: &str| listing.iter().any(|(n, ..)| n.eq_ignore_ascii_case(name));
        let mut changed = false;
        let orphans: Vec<String> = self.entries.keys().filter(|k| !exists(k)).cloned().collect();
        for old in orphans {
            let Some(m) = self.entries.get(&old) else { continue };
            let (Some(size), Some(modified)) = (m.size, m.modified) else {
                continue;
            };
            let mut candidates = listing
                .iter()
                .filter(|(n, is_dir, s, t)| !*is_dir && *s == size && *t == Some(modified) && self.key_of(n).is_none() && n != FILE_NAME);
            if let (Some((new, ..)), None) = (candidates.next(), candidates.next()) {
                let new = new.clone();
                let m = self.entries.remove(&old).unwrap();
                self.entries.insert(new, m);
                changed = true;
            }
        }
        for (name, is_dir, size, modified) in listing {
            if *is_dir {
                continue;
            }
            if let Some(key) = self.key_of(name) {
                let m = self.entries.get_mut(&key).unwrap();
                if m.size != Some(*size) || m.modified != *modified {
                    m.size = Some(*size);
                    m.modified = *modified;
                    changed = true;
                }
            }
        }
        changed
    }
}

/// Unix seconds, as stored in the fingerprint.
pub fn unix_secs(t: Option<SystemTime>) -> Option<u64> {
    t.and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs())
}

fn fingerprint(path: &Path) -> (Option<u64>, Option<u64>) {
    match std::fs::metadata(path) {
        Ok(m) if m.is_file() => (Some(m.len()), unix_secs(m.modified().ok())),
        _ => (None, None),
    }
}

pub fn file_in(dir: &Path) -> PathBuf {
    dir.join(FILE_NAME)
}

/// Reads the metadata of `dir`. A missing file is empty metadata; a file that
/// can't be read or parsed is an error (and is then never overwritten).
pub fn load(dir: &Path) -> io::Result<FolderMeta> {
    match std::fs::read(file_in(dir)) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{}: {e}", file_in(dir).display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(FolderMeta::default()),
        Err(e) => Err(e),
    }
}

/// Writes the metadata of `dir` as a hidden file (atomically: temp file, then
/// rename), or deletes the file when nothing is left in it.
fn save(dir: &Path, meta: &FolderMeta) -> io::Result<()> {
    let target = file_in(dir);
    if meta.is_empty() {
        return match std::fs::remove_file(&target) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    let bytes = serde_json::to_vec_pretty(meta).map_err(io::Error::other)?;
    let tmp = dir.join(format!("{FILE_NAME}.tmp"));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
        opts.attributes(FILE_ATTRIBUTE_HIDDEN);
    }
    let _ = std::fs::remove_file(&tmp); // a leftover hidden temp file can't be truncated
    let res = (|| {
        let mut f = opts.open(&tmp)?;
        io::Write::write_all(&mut f, &bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, &target)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Every read-modify-write goes through here, so the UI and background copy
/// jobs never lose each other's changes. `f` returns whether it changed
/// anything; only then is the file written.
pub fn update<R>(dir: &Path, f: impl FnOnce(&mut FolderMeta) -> (bool, R)) -> io::Result<R> {
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut meta = load(dir)?;
    let (changed, r) = f(&mut meta);
    if changed {
        meta.prune();
        save(dir, &meta)?;
    }
    Ok(r)
}

/// Clean tag list: trimmed, no empties, no duplicates (case-insensitive),
/// first spelling wins.
pub fn normalize(tags: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in tags {
        let t = t.split_whitespace().collect::<Vec<_>>().join(" ");
        if !t.is_empty() && !out.iter().any(|o| o.eq_ignore_ascii_case(&t)) {
            out.push(t);
        }
    }
    out
}

/// Tags of a file or folder at `path`.
pub fn tags_of(path: &Path, is_dir: bool) -> io::Result<Vec<String>> {
    if is_dir {
        return Ok(load(path)?.own.tags);
    }
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Ok(Vec::new());
    };
    Ok(load(dir)?.tags(&name.to_string_lossy()).to_vec())
}

/// Changes the tags of a file or folder: `edit` gets the current list.
pub fn edit_tags(path: &Path, is_dir: bool, edit: impl FnOnce(&mut Vec<String>)) -> io::Result<()> {
    if is_dir {
        return update(path, |m| {
            let before = m.own.tags.clone();
            edit(&mut m.own.tags);
            m.own.tags = normalize(std::mem::take(&mut m.own.tags));
            (m.own.tags != before, ())
        });
    }
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Ok(());
    };
    let name = name.to_string_lossy();
    if name == FILE_NAME {
        return Ok(());
    }
    let (size, modified) = fingerprint(path);
    update(dir, |m| {
        let e = m.entry_mut(&name);
        let before = e.tags.clone();
        edit(&mut e.tags);
        e.tags = normalize(std::mem::take(&mut e.tags));
        e.size = size;
        e.modified = modified;
        (e.tags != before, ())
    })
}

/// A file was renamed inside its folder. Folders carry their own data.
pub fn rename_entry(dir: &Path, old: &str, new: &str) -> io::Result<()> {
    update(dir, |m| match m.take(old) {
        Some(e) => {
            m.entries.insert(new.to_string(), e);
            (true, ())
        }
        None => (false, ()),
    })
}

/// A file was copied or moved from `src` to `dst` (full paths). For folders
/// there is nothing to do: their file moves with them.
pub fn transfer_entry(src: &Path, dst: &Path, is_move: bool) -> io::Result<()> {
    let (Some(src_dir), Some(src_name), Some(dst_dir), Some(dst_name)) = (src.parent(), src.file_name(), dst.parent(), dst.file_name())
    else {
        return Ok(());
    };
    let src_name = src_name.to_string_lossy();
    let entry = if is_move {
        update(src_dir, |m| {
            let e = m.take(&src_name);
            (e.is_some(), e)
        })?
    } else {
        load(src_dir)?.get(&src_name).cloned()
    };
    let Some(mut entry) = entry else { return Ok(()) };
    let (size, modified) = fingerprint(dst);
    entry.size = size;
    entry.modified = modified;
    let dst_name = dst_name.to_string_lossy().into_owned();
    update(dst_dir, |m| {
        m.entries.insert(dst_name, entry);
        (true, ())
    })
}

/// Files were deleted from `dir`: forget their entries.
pub fn remove_entries(dir: &Path, names: &[String]) -> io::Result<()> {
    update(dir, |m| {
        let n = m.entries.len();
        for name in names {
            m.take(name);
        }
        (m.entries.len() != n, ())
    })
}

/// Every `.fileforge.json` in `root` and below.
pub fn find_all(root: &Path) -> Vec<PathBuf> {
    find_all_cancellable(root, &std::sync::atomic::AtomicBool::new(false))
}

/// Like [`find_all`], on all CPU cores; stops early when `cancel` is set.
/// Doesn't follow symlinks or junctions (no loops, nothing outside `root`).
pub fn find_all_cancellable(root: &Path, cancel: &std::sync::atomic::AtomicBool) -> Vec<PathBuf> {
    use std::sync::atomic::Ordering;
    let found = Mutex::new(Vec::new());
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(12);
    ignore::WalkBuilder::new(root)
        .standard_filters(false)
        .follow_links(false)
        .threads(threads)
        .build_parallel()
        .run(|| {
            Box::new(|res| {
                if cancel.load(Ordering::Relaxed) {
                    return ignore::WalkState::Quit;
                }
                if let Ok(e) = res
                    && e.file_name() == FILE_NAME
                    && e.file_type().is_some_and(|t| t.is_file())
                {
                    found.lock().unwrap_or_else(|e| e.into_inner()).push(e.into_path());
                }
                ignore::WalkState::Continue
            })
        });
    let mut out = found.into_inner().unwrap_or_else(|e| e.into_inner());
    out.sort();
    out
}

/// All tags in the given `.fileforge.json` files, sorted, no duplicates.
pub fn collect_tags(files: &[PathBuf]) -> Vec<String> {
    let mut all: Vec<String> = Vec::new();
    for f in files {
        if let Some(dir) = f.parent()
            && let Ok(m) = load(dir)
        {
            all.extend(m.own.tags.iter().cloned());
            all.extend(m.entries.values().flat_map(|e| e.tags.iter().cloned()));
        }
    }
    let mut v = normalize(all);
    v.sort_by_key(|t| t.to_lowercase());
    v
}

/// How many items (files and folders) in `files` carry `tag`, and the files
/// that mention it.
pub fn count_tag(files: &[PathBuf], tag: &str) -> (usize, Vec<PathBuf>) {
    let has = |tags: &[String]| tags.iter().any(|t| t.eq_ignore_ascii_case(tag));
    let mut items = 0;
    let mut hit_files = Vec::new();
    for f in files {
        let Some(dir) = f.parent() else { continue };
        let Ok(m) = load(dir) else { continue };
        let n = usize::from(has(&m.own.tags)) + m.entries.values().filter(|e| has(&e.tags)).count();
        if n > 0 {
            items += n;
            hit_files.push(f.clone());
        }
    }
    (items, hit_files)
}

impl FolderMeta {
    /// Renames `old` to `new` (ignoring case) on this folder and its files.
    /// An item that already has `new` keeps it once. Returns the number of
    /// items changed.
    pub fn rename_tag(&mut self, old: &str, new: &str) -> usize {
        let rename = |tags: &mut Vec<String>| {
            if !tags.iter().any(|t| t.eq_ignore_ascii_case(old)) {
                return false;
            }
            let renamed = tags
                .iter()
                .map(|t| if t.eq_ignore_ascii_case(old) { new.to_string() } else { t.clone() });
            *tags = normalize(renamed.collect::<Vec<_>>());
            true
        };
        usize::from(rename(&mut self.own.tags)) + self.entries.values_mut().map(|e| usize::from(rename(&mut e.tags))).sum::<usize>()
    }
}

/// Renames a tag in the given `.fileforge.json` files. Returns the number of
/// items changed and the errors of files that couldn't be updated.
pub fn rename_tag_in(files: &[PathBuf], old: &str, new: &str) -> (usize, Vec<String>) {
    let new = new.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut changed = 0;
    let mut errors = Vec::new();
    for f in files {
        let Some(dir) = f.parent() else { continue };
        match update(dir, |m| {
            let n = m.rename_tag(old, &new);
            (n > 0, n)
        }) {
            Ok(n) => changed += n,
            Err(e) => errors.push(format!("{}: {e}", f.display())),
        }
    }
    (changed, errors)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ff_meta_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn unknown_fields_survive_a_rewrite() {
        let dir = temp_dir("extra");
        fs::write(
            file_in(&dir),
            r#"{"version":1,"colors":{"a":1},"entries":{"a.txt":{"tags":["x"],"rating":5}}}"#,
        )
        .unwrap();
        fs::write(dir.join("a.txt"), "hi").unwrap();
        edit_tags(&dir.join("a.txt"), false, |t| t.push("y".into())).unwrap();
        let m = load(&dir).unwrap();
        assert_eq!(m.tags("a.txt"), ["x", "y"]);
        assert_eq!(m.get("a.txt").unwrap().extra["rating"], 5);
        assert!(m.extra.contains_key("colors"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn file_is_hidden_rewritable_and_removed_when_empty() {
        let dir = temp_dir("hidden");
        let f = dir.join("a.txt");
        fs::write(&f, "hi").unwrap();
        edit_tags(&f, false, |t| t.push("one".into())).unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            assert_ne!(fs::metadata(file_in(&dir)).unwrap().file_attributes() & 0x2, 0, "hidden");
        }
        // Overwriting the existing hidden file works.
        edit_tags(&f, false, |t| t.push("two".into())).unwrap();
        assert_eq!(tags_of(&f, false).unwrap(), ["one", "two"]);
        assert!(!dir.join(format!("{FILE_NAME}.tmp")).exists());
        edit_tags(&f, false, Vec::clear).unwrap();
        assert!(!file_in(&dir).exists(), "deleted once empty");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn folder_tags_live_inside_the_folder() {
        let dir = temp_dir("own");
        let sub = dir.join("Project");
        fs::create_dir(&sub).unwrap();
        edit_tags(&sub, true, |t| t.extend(["work".to_string(), " Work ".to_string()])).unwrap();
        assert_eq!(tags_of(&sub, true).unwrap(), ["work"]);
        assert!(file_in(&sub).exists() && !file_in(&dir).exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rename_move_copy_delete_keep_entries_in_step() {
        let root = temp_dir("ops");
        let (a, b) = (root.join("a"), root.join("b"));
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("x.txt"), "x").unwrap();
        edit_tags(&a.join("x.txt"), false, |t| t.push("t".into())).unwrap();

        fs::rename(a.join("x.txt"), a.join("y.txt")).unwrap();
        rename_entry(&a, "x.txt", "y.txt").unwrap();
        assert_eq!(tags_of(&a.join("y.txt"), false).unwrap(), ["t"]);

        fs::copy(a.join("y.txt"), b.join("y.txt")).unwrap();
        transfer_entry(&a.join("y.txt"), &b.join("y.txt"), false).unwrap();
        assert_eq!(tags_of(&b.join("y.txt"), false).unwrap(), ["t"]);
        assert_eq!(tags_of(&a.join("y.txt"), false).unwrap(), ["t"], "copy keeps the source");

        fs::rename(b.join("y.txt"), a.join("z.txt")).unwrap();
        transfer_entry(&b.join("y.txt"), &a.join("z.txt"), true).unwrap();
        assert!(!file_in(&b).exists(), "moved away: b's file is gone");
        assert_eq!(tags_of(&a.join("z.txt"), false).unwrap(), ["t"]);

        remove_entries(&a, &["y.txt".into(), "z.txt".into()]).unwrap();
        assert!(!file_in(&a).exists());
        assert_eq!(find_all(&root), Vec::<PathBuf>::new());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn reconcile_reattaches_renamed_files() {
        let mut m = FolderMeta::default();
        m.entries.insert(
            "old.pdf".into(),
            ItemMeta {
                tags: vec!["tax".into()],
                size: Some(10),
                modified: Some(100),
                ..Default::default()
            },
        );
        m.entries.insert(
            "gone.txt".into(),
            ItemMeta {
                tags: vec!["keep".into()],
                size: Some(1),
                modified: Some(1),
                ..Default::default()
            },
        );
        let listing = vec![
            ("new.pdf".to_string(), false, 10, Some(100)),
            ("other.pdf".to_string(), false, 11, Some(100)),
        ];
        assert!(m.reconcile(&listing));
        assert_eq!(m.tags("new.pdf"), ["tax"]);
        assert_eq!(m.tags("gone.txt"), ["keep"], "unmatched entries are kept");
        assert!(!m.reconcile(&listing), "stable");

        // Two candidates with the same fingerprint: ambiguous, leave it alone.
        let mut m2 = FolderMeta::default();
        m2.entries.insert(
            "a".into(),
            ItemMeta {
                tags: vec!["x".into()],
                size: Some(5),
                modified: Some(5),
                ..Default::default()
            },
        );
        let twins = vec![("b".to_string(), false, 5, Some(5)), ("c".to_string(), false, 5, Some(5))];
        assert!(!m2.reconcile(&twins));
        assert_eq!(m2.tags("a"), ["x"]);
    }

    #[test]
    fn find_all_walks_subfolders() {
        let root = temp_dir("find");
        let deep = root.join("1").join("2");
        fs::create_dir_all(&deep).unwrap();
        for d in [&root, &deep] {
            edit_tags(d, true, |t| t.push("x".into())).unwrap();
        }
        let mut want = vec![file_in(&root), file_in(&deep)];
        want.sort();
        assert_eq!(find_all(&root), want);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn collect_count_and_rename_tags() {
        let root = temp_dir("rename");
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(root.join("a.txt"), "").unwrap();
        fs::write(sub.join("b.txt"), "").unwrap();
        edit_tags(&root.join("a.txt"), false, |t| t.extend(["Tax".to_string(), "2025".to_string()])).unwrap();
        edit_tags(&sub.join("b.txt"), false, |t| t.extend(["tax".to_string(), "Taxes".to_string()])).unwrap();
        edit_tags(&sub, true, |t| t.push("work".into())).unwrap();

        let files = find_all(&root);
        assert_eq!(files.len(), 2);
        assert_eq!(collect_tags(&files), ["2025", "Tax", "Taxes", "work"]);
        assert_eq!(count_tag(&files, "TAX").0, 2);

        // Renaming into a tag an item already has keeps it once.
        let (n, errors) = rename_tag_in(&count_tag(&files, "tax").1, "tax", "Taxes");
        assert_eq!((n, errors.len()), (2, 0));
        assert_eq!(tags_of(&root.join("a.txt"), false).unwrap(), ["Taxes", "2025"]);
        assert_eq!(tags_of(&sub.join("b.txt"), false).unwrap(), ["Taxes"]);
        assert_eq!(collect_tags(&files), ["2025", "Taxes", "work"]);

        // A case-only rename works too.
        rename_tag_in(&files, "work", "Work");
        assert_eq!(tags_of(&sub, true).unwrap(), ["Work"]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn corrupt_file_is_never_overwritten() {
        let dir = temp_dir("corrupt");
        fs::write(file_in(&dir), "{ not json").unwrap();
        fs::write(dir.join("a.txt"), "").unwrap();
        assert!(edit_tags(&dir.join("a.txt"), false, |t| t.push("x".into())).is_err());
        assert_eq!(fs::read_to_string(file_in(&dir)).unwrap(), "{ not json");
        fs::remove_dir_all(&dir).unwrap();
    }
}
