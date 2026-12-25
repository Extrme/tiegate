//! The configurations that were replaced, each the two files as they were:
//! what a roll back goes to. They hold partner data, and only the UI reads
//! them.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use gw_core::exchange::{self, Files};
use serde::{Deserialize, Serialize};

/// The most that are kept; the oldest go.
pub const KEPT: usize = 20;
/// Nothing longer is taken for a version.
const LARGEST: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Version {
    /// Seconds since 1970 when it was replaced.
    pub at: u64,
    /// Who replaced it.
    pub replaced_by: String,
    pub files: Files,
}

#[derive(Debug, Clone)]
pub struct Versions {
    folder: PathBuf,
}

/// Names a version: the nanoseconds since 1970 when it was kept, so that the
/// names sort by age.
fn is_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 24 && id.bytes().all(|b| b.is_ascii_digit())
}

impl Versions {
    pub fn new(folder: impl Into<PathBuf>) -> Self {
        Self {
            folder: folder.into(),
        }
    }

    fn path(&self, id: &str) -> PathBuf {
        self.folder.join(format!("{id}.json"))
    }

    /// Keeps `files`, which `user` is about to replace. Gives its name.
    pub fn keep(&self, files: &Files, user: &str) -> io::Result<String> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&self.folder)?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let id = format!("{:024}", now.as_nanos());
        let version = Version {
            at: now.as_secs(),
            replaced_by: user.to_owned(),
            files: files.clone(),
        };
        let content = serde_json::to_vec(&version).map_err(io::Error::other)?;
        exchange::replace(&self.path(&id), &content, 0o600)?;
        Ok(id)
    }

    /// Whether the newest version holds `files` already.
    pub fn latest_is(&self, files: &Files) -> bool {
        let newest = self.ids().ok().and_then(|ids| ids.into_iter().next());
        let newest = newest.and_then(|id| self.get(&id));
        newest.is_some_and(|version| version.files == *files)
    }

    pub fn remove(&self, id: &str) {
        if is_id(id) {
            let _ = fs::remove_file(self.path(id));
        }
    }

    /// The names, newest first.
    pub fn ids(&self) -> io::Result<Vec<String>> {
        let entries = match fs::read_dir(&self.folder) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut ids = Vec::new();
        for entry in entries {
            let name = entry?.file_name();
            let id = name.to_str().and_then(|name| name.strip_suffix(".json"));
            ids.extend(id.filter(|id| is_id(id)).map(str::to_owned));
        }
        ids.sort_by(|a, b| b.cmp(a));
        Ok(ids)
    }

    pub fn get(&self, id: &str) -> Option<Version> {
        if !is_id(id) {
            return None;
        }
        let path: &Path = &self.path(id);
        if fs::metadata(path).ok()?.len() > LARGEST {
            return None;
        }
        serde_json::from_slice(&fs::read(path).ok()?).ok()
    }

    /// Removes all but the newest [`KEPT`].
    pub fn prune(&self) {
        for id in self.ids().unwrap_or_default().iter().skip(KEPT) {
            self.remove(id);
        }
    }
}

/// `seconds` since 1970 as date and time in UTC.
pub fn when(seconds: u64) -> String {
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    // The civil date of a day number, counted from 1 March of year 0 in
    // cycles of 400 years.
    let day = days + 719_468;
    let (cycle, of_cycle) = (day / 146_097, day % 146_097);
    let year_of_cycle = (of_cycle - of_cycle / 1460 + of_cycle / 36_524 - of_cycle / 146_096) / 365;
    let of_year = of_cycle - (365 * year_of_cycle + year_of_cycle / 4 - year_of_cycle / 100);
    // Months from March.
    let month = (5 * of_year + 2) / 153;
    let date = of_year - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    let year = cycle * 400 + year_of_cycle + u64::from(month <= 2);
    let (hour, minute, second) = (rest / 3600, rest % 3600 / 60, rest % 60);
    format!("{year:04}-{month:02}-{date:02} {hour:02}:{minute:02}:{second:02} UTC")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_twenty_are_kept() {
        let folder = std::env::temp_dir().join(format!("tiegate-versions-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        let versions = Versions::new(&folder);
        assert!(versions.ids().unwrap().is_empty());
        for number in 0..KEPT + 3 {
            let files = Files {
                config: number.to_string(),
                points: "p\r\n".to_owned(),
            };
            versions.keep(&files, "anna").unwrap();
        }
        versions.prune();
        let ids = versions.ids().unwrap();
        assert_eq!(ids.len(), KEPT);
        let newest = versions.get(&ids[0]).unwrap();
        assert_eq!(newest.files.config, (KEPT + 2).to_string());
        assert_eq!(newest.files.points, "p\r\n");
        assert_eq!(versions.get(&ids[KEPT - 1]).unwrap().files.config, "3");
        assert!(versions.get("../1").is_none());
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn a_time_is_said_as_a_date() {
        assert_eq!(when(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(when(951_827_696), "2000-02-29 12:34:56 UTC");
        assert_eq!(when(1_798_761_599), "2026-12-31 23:59:59 UTC");
    }
}
