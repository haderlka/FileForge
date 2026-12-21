//! Browsing .zip files like folders (read-only).
//!
//! A path that runs through a .zip file, like `C:\Downloads\photos.zip\2024\a.jpg`,
//! names an entry inside the archive. File views list such folders, files
//! inside can be opened (they are extracted to a temporary folder first) and
//! copied or dragged out, which extracts them. Nothing inside a zip is ever
//! changed: renames, deletes, new items and pasting into a zip are refused.
//!
//! Entry names are checked before anything is written: names that are
//! absolute or climb out with `..` are skipped, so an archive can't write
//! outside the destination folder.

use crate::fsutil::Entry;
use crate::jobs::Job;
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

type Archive = zip::ZipArchive<io::BufReader<fs::File>>;

fn has_zip_ext(p: &Path) -> bool {
    p.extension().is_some_and(|e| e.eq_ignore_ascii_case("zip"))
}

/// `p` is a .zip file on disk (not a path inside one).
pub fn is_zip_file(p: &Path) -> bool {
    has_zip_ext(p) && p.is_file()
}

/// For a path strictly inside a zip: (the zip file, the entry path inside it
/// with `/` separators). Only ancestors ending in `.zip` are checked on disk,
/// so ordinary paths cost nothing.
pub fn split(p: &Path) -> Option<(PathBuf, String)> {
    let ancestors: Vec<&Path> = p.ancestors().collect();
    // Outermost first: the first .zip file on the way down is the archive.
    for a in ancestors.iter().rev().skip(1) {
        if a == &p {
            break;
        }
        if has_zip_ext(a) && a.is_file() {
            let inner = p.strip_prefix(a).ok()?;
            let parts: Vec<String> = inner
                .components()
                .filter_map(|c| match c {
                    Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                    _ => None,
                })
                .collect();
            if parts.is_empty() {
                return None;
            }
            return Some((a.to_path_buf(), parts.join("/")));
        }
    }
    None
}

/// `p` is inside a zip file (so it is read-only).
pub fn is_inside(p: &Path) -> bool {
    split(p).is_some()
}

/// `p` is a zip file or a folder inside one, i.e. something a file view can show.
pub fn is_folder(p: &Path) -> bool {
    if is_zip_file(p) {
        return true;
    }
    match split(p) {
        Some((zip, inner)) => open(&zip).is_ok_and(|mut a| entries(&mut a).any(|(n, _)| n.starts_with(&format!("{inner}/")))),
        None => false,
    }
}

fn open(zip: &Path) -> io::Result<Archive> {
    let f = fs::File::open(zip)?;
    zip::ZipArchive::new(io::BufReader::new(f)).map_err(to_io)
}

fn to_io(e: zip::result::ZipError) -> io::Error {
    match e {
        zip::result::ZipError::Io(e) => e,
        e => io::Error::new(io::ErrorKind::InvalidData, format!("zip file: {e}")),
    }
}

/// Safe entry name: `/` separators, no leading `/`, nothing absolute or with
/// `..`. None for names that would escape the destination.
fn clean_name(raw: &str) -> Option<String> {
    let n = raw.replace('\\', "/");
    let n = n.trim_start_matches('/');
    let mut parts = Vec::new();
    for part in n.split('/') {
        match part {
            "" | "." => continue,
            ".." => return None,
            p if p.contains(':') => return None, // drive letters, ADS
            p => parts.push(p),
        }
    }
    let joined = parts.join("/");
    let dir_marker = n.ends_with('/') && !joined.is_empty();
    Some(if dir_marker { format!("{joined}/") } else { joined })
}

/// (clean name, index) of every usable entry. Folder entries end in `/`.
fn entries(a: &mut Archive) -> impl Iterator<Item = (String, usize)> + '_ {
    let names: Vec<(String, usize)> = (0..a.len())
        .filter_map(|i| {
            let raw = a.name_for_index(i)?.ok()?.into_owned();
            clean_name(&raw).filter(|n| !n.is_empty()).map(|n| (n, i))
        })
        .collect();
    names.into_iter()
}

fn to_system_time(d: zip::DateTime) -> Option<SystemTime> {
    use chrono::TimeZone;
    let naive = chrono::NaiveDate::from_ymd_opt(d.year().into(), d.month().into(), d.day().into())?.and_hms_opt(
        d.hour().into(),
        d.minute().into(),
        d.second().into(),
    )?;
    // Zip times are local time without a zone, like Explorer shows them.
    chrono::Local.from_local_datetime(&naive).earliest().map(SystemTime::from)
}

/// Lists one folder of a zip file: `inner` = "" for the top, or "a/b".
pub fn list(zip: &Path, inner: &str) -> io::Result<Vec<Entry>> {
    let mut a = open(zip)?;
    let prefix = if inner.is_empty() { String::new() } else { format!("{inner}/") };
    let mut out: BTreeMap<String, Entry> = BTreeMap::new();
    let mut found = inner.is_empty();
    for (name, i) in entries(&mut a).collect::<Vec<_>>() {
        let Some(rest) = name.strip_prefix(&prefix) else { continue };
        found = true;
        if rest.is_empty() {
            continue; // the folder itself
        }
        let (first, below) = match rest.split_once('/') {
            Some((f, b)) => (f, Some(b)),
            None => (rest, None),
        };
        let is_dir = below.is_some();
        let data = a.by_index_raw(i).map_err(to_io)?;
        let modified = data.last_modified().and_then(to_system_time);
        let size = if is_dir { 0 } else { data.size() };
        drop(data);
        let entry = out.entry(first.to_string()).or_insert_with(|| Entry {
            name: first.to_string(),
            lower: first.to_lowercase(),
            is_dir,
            size,
            modified: None,
            hidden: false,
            ext: if is_dir {
                String::new()
            } else {
                Path::new(first)
                    .extension()
                    .map(|e| e.to_string_lossy().to_lowercase())
                    .unwrap_or_default()
            },
        });
        // A folder's own entry ("a/") carries its date; implicit ones have none.
        if below == Some("") || !is_dir {
            entry.modified = modified;
        }
    }
    if !found {
        return Err(io::Error::new(io::ErrorKind::NotFound, format!("“{inner}” is not in the zip file")));
    }
    Ok(out.into_values().collect())
}

/// What `src` (a path inside a zip) holds: (bytes, files).
pub fn total_size(src: &Path) -> io::Result<(u64, u64)> {
    let (zip, inner) = split(src).ok_or_else(|| io::Error::other("not inside a zip file"))?;
    let mut a = open(&zip)?;
    let mut bytes = 0;
    let mut files = 0;
    for (name, i) in entries(&mut a).collect::<Vec<_>>() {
        if (name == inner || name.starts_with(&format!("{inner}/"))) && !name.ends_with('/') {
            bytes += a.by_index_raw(i).map_err(to_io)?.size();
            files += 1;
        }
    }
    Ok((bytes, files))
}

/// The files under `dst` that extracting `src` there would overwrite.
pub fn would_overwrite(src: &Path, dst: &Path) -> Vec<PathBuf> {
    let Some((zip, inner)) = split(src) else { return Vec::new() };
    let Ok(mut a) = open(&zip) else { return Vec::new() };
    entries(&mut a)
        .filter(|(n, _)| !n.ends_with('/'))
        .filter_map(|(n, _)| {
            if n == inner {
                Some(dst.to_path_buf())
            } else {
                n.strip_prefix(&format!("{inner}/")).map(|rest| dst.join(rest.replace('/', "\\")))
            }
        })
        .filter(|p| p.is_file())
        .collect()
}

/// Extracts `src` (a file or folder inside a zip) to `dst`. Each topmost
/// item that didn't exist before is passed to `created` (for undo). Honours
/// pause/cancel and reports bytes to `job`.
pub fn extract(src: &Path, dst: &Path, job: &Job, created: &mut dyn FnMut(PathBuf)) -> io::Result<()> {
    let (zip, inner) = split(src).ok_or_else(|| io::Error::other("not inside a zip file"))?;
    let mut a = open(&zip)?;
    let list: Vec<(String, usize)> = entries(&mut a).collect();
    let prefix = format!("{inner}/");
    let mut any = false;
    let mut recorded: Vec<PathBuf> = Vec::new();
    let mut note = |p: &Path, created: &mut dyn FnMut(PathBuf)| {
        // The topmost new path on the way from `dst` down to `p`.
        let mut cur = dst.to_path_buf();
        let rel: Vec<_> = p.strip_prefix(dst).map(|r| r.components().collect()).unwrap_or_default();
        if !cur.exists() {
            if !recorded.contains(&cur) {
                recorded.push(cur.clone());
                created(cur);
            }
            return;
        }
        for c in rel {
            cur.push(c);
            if !cur.exists() {
                if !recorded.iter().any(|r| cur.starts_with(r)) {
                    recorded.push(cur.clone());
                    created(cur);
                }
                return;
            }
        }
    };
    for (name, i) in list {
        let rel = if name == inner || name == prefix {
            ""
        } else if let Some(r) = name.strip_prefix(&prefix) {
            r
        } else {
            continue;
        };
        any = true;
        if !job.checkpoint() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let rel_path: PathBuf = rel.trim_end_matches('/').split('/').filter(|s| !s.is_empty()).collect();
        // (`join` of an empty path would add a trailing backslash.)
        let out = if rel_path.as_os_str().is_empty() {
            dst.to_path_buf()
        } else {
            dst.join(&rel_path)
        };
        if name.ends_with('/') {
            note(&out, created);
            fs::create_dir_all(&out)?;
            continue;
        }
        note(&out, created);
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent)?;
        }
        job.set_current(
            rel_path
                .file_name()
                .map_or_else(|| name.clone(), |n| n.to_string_lossy().into_owned()),
        );
        let mut file = a.by_index(i).map_err(to_io)?;
        let modified = file.last_modified().and_then(to_system_time);
        let mut f = fs::File::create(&out)?;
        if let Err(e) = copy_with_progress(&mut file, &mut f, job) {
            drop(f);
            let _ = fs::remove_file(&out);
            return Err(e);
        }
        if let Some(m) = modified {
            let _ = f.set_modified(m);
        }
        job.add_done(0, 1);
    }
    if !any {
        return Err(io::Error::new(io::ErrorKind::NotFound, format!("“{inner}” is not in the zip file")));
    }
    Ok(())
}

fn copy_with_progress(r: &mut impl Read, w: &mut impl io::Write, job: &Job) -> io::Result<()> {
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = match r.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        w.write_all(&buf[..n])?;
        job.add_done(n as u64, 0);
        if !job.checkpoint() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
    }
}

/// Extracts one file from a zip to FileForge's temporary folder (to open or
/// preview it) and returns where it is. Reuses an earlier copy if the zip
/// hasn't changed.
pub fn extract_to_temp(src: &Path) -> io::Result<PathBuf> {
    use std::hash::{Hash, Hasher};
    let (zip, inner) = split(src).ok_or_else(|| io::Error::other("not inside a zip file"))?;
    let stamp = fs::metadata(&zip)?.modified().ok();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    zip.to_string_lossy().to_lowercase().hash(&mut h);
    stamp.hash(&mut h);
    let base = std::env::temp_dir()
        .join("FileForge")
        .join("zip")
        .join(format!("{:016x}", h.finish()));
    let out = base.join(inner.replace('/', "\\"));
    if out.is_file() {
        return Ok(out);
    }
    let job = crate::jobs::start(format!("Extracting “{}”", src.file_name().unwrap_or_default().to_string_lossy()));
    let res = extract(src, &out, &job, &mut |_| {});
    job.finish(crate::jobs::JobEnd {
        message: match &res {
            Ok(()) => format!("Extracted {} to open it", out.file_name().unwrap_or_default().to_string_lossy()),
            Err(e) => format!("Could not extract: {e}"),
        },
        errors: Vec::new(),
        retry: None,
    });
    res.map(|()| out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Writes a small stored (uncompressed) zip by hand, so tests need no
    /// zip writer: entries are (name, content); names ending in `/` are folders.
    pub fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
        fn crc32(data: &[u8]) -> u32 {
            let mut c = !0u32;
            for &b in data {
                c ^= b as u32;
                for _ in 0..8 {
                    c = if c & 1 != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 };
                }
            }
            !c
        }
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data) in entries {
            let offset = out.len() as u32;
            let crc = crc32(data);
            let (time, date) = (0x6000u16, 0x5821u16); // 2024-01-01 12:00
            let header = |sig: u32, central_dir: bool| {
                let mut h = Vec::new();
                h.extend(sig.to_le_bytes());
                if central_dir {
                    h.extend(20u16.to_le_bytes());
                }
                h.extend(20u16.to_le_bytes());
                h.extend(0u16.to_le_bytes()); // flags
                h.extend(0u16.to_le_bytes()); // stored
                h.extend(time.to_le_bytes());
                h.extend(date.to_le_bytes());
                h.extend(crc.to_le_bytes());
                h.extend((data.len() as u32).to_le_bytes());
                h.extend((data.len() as u32).to_le_bytes());
                h.extend((name.len() as u16).to_le_bytes());
                h.extend(0u16.to_le_bytes());
                if central_dir {
                    h.extend([0u8; 6]); // comment len, disk, internal attrs
                    h.extend(0u32.to_le_bytes()); // external attrs
                    h.extend(offset.to_le_bytes());
                }
                h.extend(name.as_bytes());
                h
            };
            out.extend(header(0x0403_4b50, false));
            out.extend(*data);
            central.extend(header(0x0201_4b50, true));
        }
        let cd_offset = out.len() as u32;
        out.extend(&central);
        out.extend(0x0605_4b50u32.to_le_bytes());
        out.extend([0u8; 4]);
        out.extend((entries.len() as u16).to_le_bytes());
        out.extend((entries.len() as u16).to_le_bytes());
        out.extend((central.len() as u32).to_le_bytes());
        out.extend(cd_offset.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        fs::write(path, out).unwrap();
    }

    #[test]
    fn browse_and_extract() {
        let root = std::env::temp_dir().join(format!("ff_zip_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let zip = root.join("Photos.ZIP");
        write_zip(
            &zip,
            &[
                ("readme.txt", b"hello"),
                ("2024/", b""),
                ("2024/a.jpg", b"aaaa"),
                ("2024/deep/b.jpg", b"bb"),
                ("../evil.txt", b"no"),
                ("C:/abs.txt", b"no"),
            ],
        );
        assert!(is_zip_file(&zip) && is_folder(&zip));
        assert_eq!(split(&zip), None, "the zip file itself is not inside a zip");
        assert_eq!(split(&zip.join("2024").join("a.jpg")), Some((zip.clone(), "2024/a.jpg".into())));
        assert!(is_folder(&zip.join("2024").join("deep")));
        assert!(!is_folder(&zip.join("readme.txt")));

        let top = list(&zip, "").unwrap();
        let names: Vec<(&str, bool)> = top.iter().map(|e| (e.name.as_str(), e.is_dir)).collect();
        assert_eq!(names, [("2024", true), ("readme.txt", false)], "unsafe names are left out");
        assert_eq!(top[1].size, 5);
        assert!(top[1].modified.is_some());
        let sub = list(&zip, "2024").unwrap();
        assert_eq!(sub.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["a.jpg", "deep"]);
        assert!(list(&zip, "nope").is_err());

        assert_eq!(total_size(&zip.join("2024")).unwrap(), (6, 2));
        let job = crate::jobs::start("test");
        let dst = root.join("out");
        let mut created = Vec::new();
        extract(&zip.join("2024"), &dst, &job, &mut |p| created.push(p)).unwrap();
        assert_eq!(fs::read(dst.join("deep").join("b.jpg")).unwrap(), b"bb");
        assert_eq!(created, std::slice::from_ref(&dst));
        assert_eq!(would_overwrite(&zip.join("2024"), &dst).len(), 2);

        // Into an existing folder: only what is new counts as created.
        fs::remove_file(dst.join("a.jpg")).unwrap();
        let mut created = Vec::new();
        extract(&zip.join("2024"), &dst, &job, &mut |p| created.push(p)).unwrap();
        assert_eq!(created, [dst.join("a.jpg")]);

        let tmp = extract_to_temp(&zip.join("readme.txt")).unwrap();
        assert_eq!(fs::read(&tmp).unwrap(), b"hello");
        assert!(!root.join("evil.txt").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn unsafe_names_are_refused() {
        assert_eq!(clean_name("a\\b.txt").as_deref(), Some("a/b.txt"));
        assert_eq!(clean_name("/abs/x").as_deref(), Some("abs/x"));
        assert_eq!(clean_name("dir/").as_deref(), Some("dir/"));
        assert_eq!(clean_name("a/../../x"), None);
        assert_eq!(clean_name("C:/x"), None);
        assert_eq!(clean_name("file.txt:stream"), None);
    }
}
