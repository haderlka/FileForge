//! Undo (Ctrl+Z) for the file operations done in FileForge.
//!
//! Every rename, new item, copy, move and delete pushes an [`Undo`] entry on
//! one app-wide stack, like Explorer. Undoing never deletes anything for
//! good: copies and new items go to the Recycle Bin, deleted items come
//! back from it, and files that a copy replaced (they were moved to the
//! Recycle Bin first) are restored.

use crate::fsutil;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

/// At most this many steps are kept.
const LIMIT: usize = 100;

#[derive(Clone, Debug)]
pub enum Undo {
    /// `from` was renamed to `to`.
    Rename { from: PathBuf, to: PathBuf },
    /// New files or folders made in FileForge.
    Created { paths: Vec<PathBuf> },
    /// A copy (or an extraction from a zip): `created` are the new items
    /// (the topmost ones; a merged folder lists what was new inside it),
    /// `replaced` the files it overwrote, which went to the Recycle Bin.
    Copy {
        created: Vec<PathBuf>,
        replaced: Vec<PathBuf>,
        at: SystemTime,
    },
    /// A move: (old place, new place) of each moved item.
    Move {
        moved: Vec<(PathBuf, PathBuf)>,
        replaced: Vec<PathBuf>,
        at: SystemTime,
    },
    /// Items moved to the Recycle Bin, with the tags their files had.
    Trash {
        paths: Vec<PathBuf>,
        tags: Vec<(PathBuf, Vec<String>)>,
        at: SystemTime,
    },
}

impl Undo {
    /// "Undo copy of 3 items", for menus and the status bar.
    pub fn label(&self) -> String {
        let n = |k: usize| if k == 1 { "1 item".to_string() } else { format!("{k} items") };
        match self {
            Undo::Rename { to, .. } => format!("Undo rename of “{}”", name(to)),
            Undo::Created { paths } => match paths.as_slice() {
                [one] => format!("Undo new “{}”", name(one)),
                _ => format!("Undo new {}", n(paths.len())),
            },
            Undo::Copy { created, .. } => format!("Undo copy of {}", n(created.len())),
            Undo::Move { moved, .. } => format!("Undo move of {}", n(moved.len())),
            Undo::Trash { paths, .. } => format!("Undo delete of {}", n(paths.len())),
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            Undo::Rename { .. } => false,
            Undo::Created { paths } | Undo::Trash { paths, .. } => paths.is_empty(),
            Undo::Copy { created, replaced, .. } => created.is_empty() && replaced.is_empty(),
            Undo::Move { moved, replaced, .. } => moved.is_empty() && replaced.is_empty(),
        }
    }
}

fn name(p: &std::path::Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

fn stack() -> &'static Mutex<Vec<Undo>> {
    static S: OnceLock<Mutex<Vec<Undo>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(Vec::new()))
}

pub fn push(u: Undo) {
    if u.is_empty() {
        return;
    }
    let mut s = stack().lock().unwrap();
    s.push(u);
    if s.len() > LIMIT {
        s.remove(0);
    }
}

/// What Ctrl+Z would undo now.
pub fn peek_label() -> Option<String> {
    stack().lock().unwrap().last().map(Undo::label)
}

/// Undoes the last step on a background thread (with a progress entry if it
/// takes long). `tags`: keep tags in step, as for the original operation.
pub fn undo_last(tags: bool) {
    let Some(u) = stack().lock().unwrap().pop() else {
        fsutil::report("Nothing to undo".into());
        return;
    };
    std::thread::spawn(move || {
        let job = crate::jobs::start(u.label());
        let (message, errors) = run(&u, tags, &job);
        job.finish(crate::jobs::JobEnd {
            message,
            errors,
            retry: None,
        });
    });
}

/// The work of [`undo_last`]: returns the status message and any errors.
pub(crate) fn run(u: &Undo, tags: bool, job: &crate::jobs::Job) -> (String, Vec<String>) {
    let mut errors = Vec::new();
    let label = u.label();
    match u {
        Undo::Rename { from, to } => {
            if from.exists() {
                errors.push(format!("“{}” exists again, so “{}” keeps its name", name(from), name(to)));
            } else if let Err(e) = std::fs::rename(to, from) {
                errors.push(format!("{}: {}", name(to), fsutil::describe_error(&e)));
            } else if tags
                && from.is_file()
                && let (Some(dir), Some(a), Some(b)) = (from.parent(), to.file_name(), from.file_name())
                && let Err(e) = crate::meta::rename_entry(dir, &a.to_string_lossy(), &b.to_string_lossy())
            {
                errors.push(format!("tags not updated: {e}"));
            }
        }
        Undo::Created { paths } => {
            errors.extend(fsutil::trash_now(paths, tags).err());
        }
        Undo::Copy { created, replaced, at } => {
            // A copy that replaced a file sits where the old one was. It goes to the
            // Recycle Bin under another name ("a (undone copy).txt"), so the two
            // can't be mixed up when the old one is brought back.
            let created: Vec<PathBuf> = created
                .iter()
                .map(|c| {
                    if !replaced.contains(c) {
                        return c.clone();
                    }
                    let (Some(dir), Some(stem)) = (c.parent(), c.file_stem()) else {
                        return c.clone();
                    };
                    let ext = c.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
                    let aside = fsutil::unique_new_name(dir, &format!("{} (undone copy){ext}", stem.to_string_lossy()));
                    match std::fs::rename(c, &aside) {
                        Ok(()) => aside,
                        Err(_) => c.clone(),
                    }
                })
                .collect();
            if !created.is_empty() {
                errors.extend(fsutil::trash_now(&created, tags).err());
            }
            errors.extend(fsutil::restore_from_trash(replaced, *at));
        }
        Undo::Move { moved, replaced, at } => {
            for (old, new) in moved.iter().rev() {
                if !job.checkpoint() {
                    errors.push("Cancelled".into());
                    break;
                }
                job.set_current(name(new));
                if let Err(e) = fsutil::move_item(new, old, tags, job) {
                    errors.push(format!("{}: {e}", name(new)));
                }
            }
            errors.extend(fsutil::restore_from_trash(replaced, *at));
        }
        Undo::Trash { paths, tags: saved, at } => {
            let problems = fsutil::restore_from_trash(paths, *at);
            if tags {
                for (p, t) in saved.iter().filter(|(p, _)| p.exists()) {
                    if let Err(e) = crate::meta::edit_tags(p, false, |tags| *tags = t.clone()) {
                        errors.push(format!("{}: tags not restored: {e}", name(p)));
                    }
                }
            }
            errors.extend(problems);
        }
    }
    let message = if errors.is_empty() {
        format!("{} — done", label.replacen("Undo", "Undid", 1))
    } else {
        format!("{label}: {} problem(s): {}", errors.len(), errors.join("; "))
    };
    (message, errors)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn labels() {
        let u = Undo::Copy {
            created: vec!["C:\\a".into(), "C:\\b".into()],
            replaced: vec![],
            at: SystemTime::now(),
        };
        assert_eq!(u.label(), "Undo copy of 2 items");
        let r = Undo::Rename {
            from: "C:\\x\\old.txt".into(),
            to: "C:\\x\\new.txt".into(),
        };
        assert_eq!(r.label(), "Undo rename of “new.txt”");
        assert!(Undo::Created { paths: vec![] }.is_empty(), "empty steps are not pushed");
    }

    #[test]
    fn undo_rename_and_move() {
        let root = std::env::temp_dir().join(format!("ff_undo_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("dst")).unwrap();
        fs::write(root.join("new.txt"), "x").unwrap();
        let job = crate::jobs::start("test");
        let (_, errors) = run(
            &Undo::Rename {
                from: root.join("old.txt"),
                to: root.join("new.txt"),
            },
            false,
            &job,
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert!(root.join("old.txt").exists() && !root.join("new.txt").exists());

        fs::rename(root.join("old.txt"), root.join("dst").join("old.txt")).unwrap();
        let (_, errors) = run(
            &Undo::Move {
                moved: vec![(root.join("old.txt"), root.join("dst").join("old.txt"))],
                replaced: vec![],
                at: SystemTime::now(),
            },
            false,
            &job,
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(fs::read_to_string(root.join("old.txt")).unwrap(), "x");
        fs::remove_dir_all(&root).unwrap();
    }
}
