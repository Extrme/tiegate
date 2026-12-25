//! What an editor has changed and not yet applied: kept for each user, in
//! memory. It remembers what the files held when it was begun, so that nothing
//! somebody else has written since is overwritten.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

use gw_core::config;
use gw_core::exchange::Files;

/// The list a configuration without one is given.
pub const LIST: &str = "points.csv";

#[derive(Debug, Clone)]
pub struct Draft {
    /// The files as they were when it was begun.
    pub base: Files,
    /// As they are to be.
    pub files: Files,
    /// The time of the earlier version this goes back to, if it is one.
    pub restored: Option<u64>,
}

impl Draft {
    /// Whether applying it would overwrite what somebody else has written since
    /// it was begun: `disk` is what the files hold now. A list it does not
    /// change is not written, but a rollback is of both files.
    pub fn stale(&self, disk: &Files) -> bool {
        let list_changed = self.restored.is_some() || self.files.points != self.base.points;
        disk.config != self.base.config || (list_changed && disk.points != self.base.points)
    }
}

#[derive(Default)]
pub struct Drafts {
    open: Mutex<HashMap<String, Draft>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The text of the file at `path`; empty if there is none.
fn read(path: &Path) -> Result<String, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(format!("{} cannot be read: {error}", path.display())),
    }
}

/// The configuration at `path` and the point list it names, as they are; where
/// it names none, the list it would be given.
pub fn on_disk(path: &Path) -> Result<Files, String> {
    let config = read(path)?;
    let list = config::point_list(path, &config);
    let points = read(&list.unwrap_or_else(|| path.with_file_name(LIST)))?;
    Ok(Files { config, points })
}

impl Drafts {
    /// The draft of `user`, if there is one.
    pub fn get(&self, user: &str) -> Option<Draft> {
        lock(&self.open).get(user).cloned()
    }

    /// Has `edit` make of the files as `user` has them what they are to be;
    /// `disk` is what they hold. Read and noted in one step, so that of two
    /// requests at once neither undoes the other. A draft that asks for no
    /// change is none.
    pub fn update<T, E>(
        &self,
        user: &str,
        disk: Files,
        edit: impl FnOnce(&Files) -> Result<(Files, T), E>,
    ) -> Result<T, E> {
        let mut open = lock(&self.open);
        let (files, more) = edit(open.get(user).map_or(&disk, |draft| &draft.files))?;
        let base = open.remove(user).map_or(disk, |draft| draft.base);
        if files != base {
            let draft = Draft {
                base,
                files,
                restored: None,
            };
            open.insert(user.to_owned(), draft);
        }
        Ok(more)
    }

    /// Has `user` want the files to be those of an earlier version, which was
    /// replaced at `at`, in place of whatever else they had changed.
    pub fn restore(&self, user: &str, disk: Files, files: Files, at: u64) {
        let mut open = lock(&self.open);
        if files == disk {
            open.remove(user);
            return;
        }
        let draft = Draft {
            base: disk,
            files,
            restored: Some(at),
        };
        open.insert(user.to_owned(), draft);
    }

    pub fn discard(&self, user: &str) {
        lock(&self.open).remove(user);
    }

    /// The draft of `user` that held `applied` is in the files, as `written`.
    /// What was saved meanwhile stays, on top of them.
    pub fn applied(&self, user: &str, applied: &Files, written: Files) {
        let mut open = lock(&self.open);
        match open.get_mut(user) {
            Some(draft) if draft.files != *applied => {
                // A list it has not changed since is the one that was written.
                if draft.files.points == applied.points {
                    draft.files.points.clone_from(&written.points);
                }
                draft.base = written;
                draft.restored = None;
            }
            _ => {
                open.remove(user);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(config: &str, points: &str) -> Files {
        Files {
            config: config.to_owned(),
            points: points.to_owned(),
        }
    }

    fn change(drafts: &Drafts, disk: Files, files: Files) {
        let changed = drafts.update("anna", disk, |_| Ok::<_, ()>((files, ())));
        changed.unwrap();
    }

    #[test]
    fn a_change_of_the_list_by_hand_does_not_block_what_does_not_touch_it() {
        let draft = |base: Files, files: Files| Draft {
            base,
            files,
            restored: None,
        };
        let of_config = draft(files("a", "1"), files("b", "1"));
        assert!(!of_config.stale(&files("a", "2")));
        assert!(of_config.stale(&files("c", "1")));
        let of_list = draft(files("a", "1"), files("a", "3"));
        assert!(of_list.stale(&files("a", "2")));
        let rollback = Draft {
            restored: Some(7),
            ..of_config
        };
        assert!(rollback.stale(&files("a", "2")));
    }

    #[test]
    fn what_was_saved_while_applying_stays() {
        let drafts = Drafts::default();
        let disk = files("a", "1");
        change(&drafts, disk.clone(), files("b", "1"));
        // Back to what it was begun with, there is no draft.
        change(&drafts, disk.clone(), disk.clone());
        assert!(drafts.get("anna").is_none());

        change(&drafts, disk.clone(), files("b", "1"));
        change(&drafts, disk.clone(), files("c", "1"));
        drafts.applied("anna", &files("b", "1"), files("b", "1"));
        let kept = drafts.get("anna").unwrap();
        assert_eq!((kept.base, kept.files), (files("b", "1"), files("c", "1")));
        drafts.applied("anna", &files("c", "1"), files("c", "1"));
        assert!(drafts.get("anna").is_none());

        // A list changed by hand, which the draft only carried along, is not
        // written back by what was saved while applying.
        change(&drafts, disk.clone(), files("b", "1"));
        change(&drafts, disk.clone(), files("c", "1"));
        drafts.applied("anna", &files("b", "1"), files("b", "2"));
        assert_eq!(drafts.get("anna").unwrap().files, files("c", "2"));
        drafts.discard("anna");

        drafts.restore("anna", disk.clone(), files("old", "1"), 7);
        assert_eq!(drafts.get("anna").unwrap().restored, Some(7));
        drafts.restore("anna", disk.clone(), disk, 7);
        assert!(drafts.get("anna").is_none());
    }
}
