//! What an editor has changed and not yet written to the files: kept for each
//! user, in memory. It remembers what the files held when it was begun, so
//! that nothing somebody else has written since is overwritten.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

use gw_core::config;
use gw_core::exchange::{self, Files};

use crate::edit;

/// The list a configuration without one is given.
const LIST: &str = "points.csv";
/// What a new list holds: the columns every list has.
const EMPTY_LIST: &str = "partner,domain,name,type\n";

#[derive(Debug, Clone)]
pub struct Draft {
    /// The files as they were when it was begun.
    pub base: Files,
    /// As they are to be.
    pub files: Files,
}

impl Draft {
    /// Whether writing it would overwrite what somebody else has written since
    /// it was begun: `disk` is what the files hold now. A list it does not
    /// change is not written.
    pub fn stale(&self, disk: &Files) -> bool {
        let list_changed = self.files.points != self.base.points;
        disk.config != self.base.config || (list_changed && disk.points != self.base.points)
    }
}

#[derive(Default)]
pub struct Drafts {
    open: Mutex<HashMap<String, Draft>>,
    /// One write at a time, so that each sees what the one before wrote.
    writing: Mutex<()>,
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

/// The configuration at `path` and the point list it names, as they are.
pub fn on_disk(path: &Path) -> Result<Files, String> {
    let config = read(path)?;
    let points = config::point_list(path, &config).map(|list| read(&list));
    Ok(Files {
        points: points.transpose()?.unwrap_or_default(),
        config,
    })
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
            open.insert(user.to_owned(), Draft { base, files });
        }
        Ok(more)
    }

    pub fn discard(&self, user: &str) {
        lock(&self.open).remove(user);
    }

    /// Writes the draft of `user` to the configuration at `path` and its point
    /// list. Refused if somebody else has changed what it would overwrite.
    pub fn write(&self, user: &str, path: &Path) -> Result<(), String> {
        let _turn = lock(&self.writing);
        let draft = self.get(user).ok_or("there is nothing to write")?;
        let disk = on_disk(path)?;
        let list_changed = draft.files.points != draft.base.points;
        if draft.stale(&disk) {
            return Err(
                "the files were changed since you began; discard your changes and make them again"
                    .to_owned(),
            );
        }
        let config = edit::with_point_list(&draft.files.config, LIST)?;
        let list = config::point_list(path, &config);
        let replace = |path: &Path, text: &str| {
            exchange::replace_followed(path, text.as_bytes())
                .map_err(|error| format!("{} cannot be written: {error}", path.display()))
        };
        if let Some(list) = list {
            // There before the file that names it.
            if list_changed {
                replace(&list, &draft.files.points)?;
            } else if !list.exists() {
                replace(&list, EMPTY_LIST)?;
            }
        }
        if config != disk.config {
            replace(path, &config)?;
        }
        // What was saved while this was written stays, on top of what is in
        // the files now.
        let now = on_disk(path)?;
        let mut open = lock(&self.open);
        match open.get_mut(user) {
            Some(open) if open.files != draft.files => open.base = now,
            _ => {
                open.remove(user);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(drafts: &Drafts, disk: Files, files: Files) {
        let changed = drafts.update("anna", disk, |_| Ok::<_, ()>((files, ())));
        changed.unwrap();
    }

    #[test]
    fn a_change_of_the_list_by_hand_does_not_block_what_does_not_touch_it() {
        let file = |config: &str, points: &str| Files {
            config: config.to_owned(),
            points: points.to_owned(),
        };
        let draft = Draft {
            base: file("a", "1"),
            files: file("b", "1"),
        };
        assert!(!draft.stale(&file("a", "2")));
        assert!(draft.stale(&file("c", "1")));
        let draft = Draft {
            base: file("a", "1"),
            files: file("a", "3"),
        };
        assert!(draft.stale(&file("a", "2")));
    }

    #[test]
    fn a_draft_is_written_unless_the_files_were_changed_since() {
        let folder = std::env::temp_dir().join(format!("tiegate-draft-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("gateway.toml");
        let drafts = Drafts::default();
        assert!(drafts.write("anna", &path).is_err());

        // From nothing: the list it names is made.
        let disk = on_disk(&path).unwrap();
        let files = Files {
            config: "[[partner]]\nname = \"north\"\n".to_owned(),
            points: disk.points.clone(),
        };
        change(&drafts, disk, files);
        drafts.write("anna", &path).unwrap();
        let written = on_disk(&path).unwrap();
        assert!(written.config.starts_with("points = \"points.csv\"\n"));
        assert_eq!(written.points, EMPTY_LIST);
        assert!(drafts.get("anna").is_none());

        // Somebody else writes in between.
        let mut files = written.clone();
        files.config.push_str("domain = \"NORTH\"\n");
        change(&drafts, written.clone(), files.clone());
        std::fs::write(&path, "# by hand\n").unwrap();
        let refused = drafts.write("anna", &path).unwrap_err();
        assert!(refused.contains("changed since"), "{refused}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "# by hand\n");

        // Back to what it was begun with, there is no draft.
        change(&drafts, on_disk(&path).unwrap(), written);
        assert!(drafts.get("anna").is_none());
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
