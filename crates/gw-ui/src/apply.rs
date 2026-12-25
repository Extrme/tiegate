//! The way from an edited configuration to the running gateway: check it as
//! the gateway would, show what differs, keep the old files, replace them and
//! have the gateway take them over. Where it does not, the old files go back.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gw_core::config::{self, Problem, Texts};
use gw_core::exchange::{self, Exchange, Files, Outcome, Reply, Request};
use similar::{ChangeTag, TextDiff};
use tracing::{info, warn};

use crate::draft::{self, Draft};
use crate::edit;
use crate::versions::Versions;

/// The list a configuration without one is given.
const LIST: &str = "points.csv";
/// What a new list holds: the columns every list has.
const EMPTY_LIST: &str = "partner,domain,name,type\n";
/// How long the gateway is waited for to check, and to take over: a partner
/// that is set up anew may take some of its setup_timeout_s to say goodbye.
const CHECK_PATIENCE: Duration = Duration::from_secs(30);
const RELOAD_PATIENCE: Duration = Duration::from_secs(180);
/// The most changed lines of a file that go into the log.
const LOGGED_CONFIG: usize = 100;
const LOGGED_POINTS: usize = 20;

/// What would be applied.
#[derive(Debug, Clone)]
pub struct Proposal {
    /// What the files hold.
    pub disk: Files,
    /// What they are to hold.
    pub new: Files,
    /// The time of the version that is rolled back to, if it is one.
    pub restored: Option<u64>,
}

pub enum Proposed {
    /// Somebody else has changed the files since the draft was begun: from
    /// `base` to `disk`.
    Overtaken {
        base: Files,
        disk: Files,
    },
    Ready(Proposal),
}

/// What applying would write: the draft, or else the files as they are.
pub fn propose(path: &Path, draft: Option<Draft>) -> Result<Proposed, String> {
    let disk = draft::on_disk(path)?;
    let Some(draft) = draft else {
        return Ok(Proposed::Ready(Proposal {
            new: disk.clone(),
            disk,
            restored: None,
        }));
    };
    if draft.stale(&disk) {
        return Ok(Proposed::Overtaken {
            base: draft.base,
            disk,
        });
    }
    let config = edit::with_point_list(&draft.files.config, LIST)?;
    // A list the draft does not change stays as it is now.
    let mut points = if draft.files.points == draft.base.points {
        disk.points.clone()
    } else {
        draft.files.points
    };
    if points.is_empty() {
        EMPTY_LIST.clone_into(&mut points);
    }
    Ok(Proposed::Ready(Proposal {
        new: Files { config, points },
        disk,
        restored: draft.restored,
    }))
}

/// What a check has found.
#[derive(Debug, Default)]
pub struct Checked {
    /// With one of these it cannot be applied.
    pub errors: Vec<Problem>,
    /// What else there is to say about single lines.
    pub remarks: Vec<Problem>,
    /// What would be rebuilt, and warnings.
    pub messages: Vec<String>,
    /// Checked by the running gateway, which also reads the certificates and
    /// keys.
    pub by_gateway: bool,
}

/// Checks `new` with the code of `gatewayd check`: by the gateway if it runs.
pub async fn check(exchange: &Exchange, path: &Path, new: &Files) -> Result<Checked, String> {
    if !exchange.alive() {
        let texts = Texts {
            points: config::point_list(path, &new.config).map(|_| new.points.clone().into_bytes()),
            config: new.config.clone(),
        };
        return Ok(match config::load_texts_unprivileged(path, &texts) {
            Ok(config) => Checked {
                messages: config.warnings(),
                remarks: config.remarks,
                ..Checked::default()
            },
            Err(errors) => Checked {
                errors,
                ..Checked::default()
            },
        });
    }
    let request = Request::Check { files: new.clone() };
    let reply = exchange.request(&request, CHECK_PATIENCE).await;
    let reply = reply.map_err(|error| unwritable(&error))?;
    let reply = reply.ok_or("the gateway has not answered; see its log")?;
    let checked = Checked {
        by_gateway: true,
        messages: reply.messages,
        ..Checked::default()
    };
    match reply.outcome {
        Outcome::Passed => Ok(Checked {
            remarks: reply.problems,
            ..checked
        }),
        Outcome::Refused => Ok(Checked {
            errors: reply.problems,
            ..checked
        }),
        _ => Err(checked.messages.join("; ")),
    }
}

fn unwritable(error: &std::io::Error) -> String {
    warn!(%error, "the request cannot be written");
    "the request cannot be written to the exchange folder".to_owned()
}

/// What `write` has replaced: the file, what it held and what it holds now.
struct Written(Vec<(PathBuf, Option<String>, String)>);

impl Written {
    /// Puts back what was there, where nobody has written since.
    fn put_back(&self) -> Result<(), String> {
        for (path, before, after) in self.0.iter().rev() {
            // A file there was none before is left: nothing names it.
            let Some(before) = before else {
                continue;
            };
            if std::fs::read_to_string(path).is_ok_and(|now| now == *after) {
                replace(path, before)?;
            }
        }
        Ok(())
    }
}

fn replace(path: &Path, text: &str) -> Result<(), String> {
    exchange::replace_followed(path, text.as_bytes())
        .map_err(|error| format!("{} cannot be written: {error}", path.display()))
}

/// Writes what of `new` differs from the files, the list before the file that
/// names it.
fn write(path: &Path, new: &Files) -> Result<Written, String> {
    let mut written = Written(Vec::new());
    let list = config::point_list(path, &new.config).map(|list| (list, &new.points));
    let config = (path.to_owned(), &new.config);
    for (path, text) in list.into_iter().chain([config]) {
        let before = match std::fs::read_to_string(&path) {
            Ok(before) => Some(before),
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(format!("{} cannot be read: {error}", path.display())),
        };
        if before.as_ref() == Some(text) {
            continue;
        }
        if let Err(error) = replace(&path, text) {
            written.put_back()?;
            return Err(error);
        }
        written.0.push((path, before, text.clone()));
    }
    Ok(written)
}

/// How an apply ended.
pub enum Done {
    /// The gateway runs the new files.
    Applied(Reply),
    /// The files are written; the gateway does not run.
    Saved,
    /// The files are written; the gateway has not said what it made of them.
    Unanswered,
    /// The gateway did not take them, and the old files are back.
    Refused(Reply),
}

/// Replaces the files by those of `proposal`, which has passed the check, and
/// has the gateway take them over.
pub async fn apply(
    exchange: &Exchange,
    path: &Path,
    versions: &Versions,
    user: &str,
    proposal: &Proposal,
) -> Result<Done, String> {
    let alive = exchange.alive();
    let running = exchange.running().map(|running| running.files);
    // What gives way: the files, or, where somebody has written them already,
    // what the gateway runs.
    let old = match &running {
        Some(running) if proposal.disk == proposal.new => running,
        _ => &proposal.disk,
    };
    let kept = if old.config.is_empty() || *old == proposal.new {
        None
    } else {
        let kept = versions.keep(old, user);
        Some(kept.map_err(|error| format!("the old files cannot be kept: {error}"))?)
    };
    let forget = || kept.iter().for_each(|id| versions.remove(id));
    let written = write(path, &proposal.new).inspect_err(|_| forget())?;
    let done = if alive {
        let request = Request::Reload {
            expected: Some(proposal.new.clone()),
        };
        match exchange.request(&request, RELOAD_PATIENCE).await {
            Ok(Some(reply)) => match reply.outcome {
                Outcome::Applied | Outcome::Unchanged => Done::Applied(reply),
                _ => Done::Refused(reply),
            },
            // It may still be at it, or have done it and not said so.
            Ok(None) => Done::Unanswered,
            Err(error) => {
                written.put_back()?;
                forget();
                return Err(unwritable(&error));
            }
        }
    } else {
        Done::Saved
    };
    let what = match (&done, proposal.restored) {
        (Done::Refused(_), _) => {
            written.put_back()?;
            forget();
            warn!(
                user,
                "the gateway did not take the configuration over; the old files are back"
            );
            return Ok(done);
        }
        (_, Some(_)) => "rolled back to an earlier configuration",
        _ => "applied a configuration",
    };
    let taken = match done {
        Done::Applied(_) => "taken over",
        Done::Saved => "saved; the gateway does not run",
        _ => "saved; the gateway has not answered",
    };
    info!(
        user,
        gateway = taken,
        version_of = proposal.restored.map(crate::versions::when),
        "{what}"
    );
    log_differences(user, old, &proposal.new);
    versions.prune();
    Ok(done)
}

/// The lines that differ, with a few around them: `-` gone, `+` new, a space
/// for one that stays. One group for each place.
pub fn differences(old: &str, new: &str) -> Vec<Vec<(char, String)>> {
    let diff = TextDiff::from_lines(old, new);
    let groups = diff.grouped_ops(2).into_iter().map(|group| {
        let changes = group.iter().flat_map(|op| diff.iter_changes(op));
        changes
            .map(|change| {
                let sign = match change.tag() {
                    ChangeTag::Delete => '-',
                    ChangeTag::Insert => '+',
                    ChangeTag::Equal => ' ',
                };
                (
                    sign,
                    change.value().trim_end_matches(['\r', '\n']).to_owned(),
                )
            })
            .collect()
    });
    groups.collect()
}

/// Whether a file with a key written into it is among the two: it is shown and
/// logged to nobody.
pub fn holds_a_key(old: &str, new: &str) -> bool {
    old.contains("PRIVATE KEY") || new.contains("PRIVATE KEY")
}

/// The changed lines that may go into the log, and how many there are. Never
/// all of a point list.
fn loggable(old: &str, new: &str, most: usize, list: bool) -> (Vec<String>, usize) {
    let changed: Vec<String> = differences(old, new)
        .into_iter()
        .flatten()
        .filter(|(sign, _)| *sign != ' ')
        .map(|(sign, line)| format!("{sign} {line}"))
        .collect();
    let count = changed.len();
    // The first line of a list names its columns.
    let points = old
        .lines()
        .count()
        .min(new.lines().count())
        .saturating_sub(1);
    let shown = match list && count.min(most) >= points {
        true => 0,
        false => count.min(most),
    };
    (changed.into_iter().take(shown).collect(), count)
}

fn log_differences(user: &str, old: &Files, new: &Files) {
    for (file, old, new, most, list) in [
        (
            "gateway.toml",
            &old.config,
            &new.config,
            LOGGED_CONFIG,
            false,
        ),
        ("point list", &old.points, &new.points, LOGGED_POINTS, true),
    ] {
        if old == new {
            continue;
        }
        if holds_a_key(old, new) {
            info!(
                user,
                file, "changed; not shown: a private key is written into it"
            );
            continue;
        }
        let (shown, count) = loggable(old, new, most, list);
        info!(user, file, lines = count, "changed lines");
        for change in &shown {
            info!(user, file, change, "changed");
        }
        if !shown.is_empty() && count > shown.len() {
            info!(user, file, "and {} more", count - shown.len());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn differences_are_the_lines_that_changed() {
        let found = differences("a\nb\nc\n", "a\r\nB\nc\n");
        let changed: Vec<_> = found.concat();
        assert!(changed.contains(&('+', "B".to_owned())));
        assert!(changed.contains(&('-', "b".to_owned())));
        assert!(differences("a\n", "a\n").is_empty());
    }

    #[test]
    fn a_whole_point_list_is_never_logged() {
        let header = "partner,domain,name,type\n";
        let list = |names: &[&str]| {
            let rows = names.iter().map(|name| format!("n,D,{name},real\n"));
            format!("{header}{}", rows.collect::<String>())
        };
        let (shown, count) = loggable(header, &list(&["a", "b"]), 20, true);
        assert!(shown.is_empty() && count == 2);
        let (shown, _) = loggable(&list(&["a"]), &list(&["z"]), 20, true);
        assert!(shown.is_empty(), "{shown:?}");
        let many: Vec<String> = (0..50).map(|n| n.to_string()).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        let mut more = many.clone();
        more.push("new");
        let (shown, _) = loggable(&list(&many), &list(&more), 20, true);
        assert_eq!(shown, ["+ n,D,new,real"]);
        let (shown, count) = loggable(header, &list(&many), 20, true);
        assert!(shown.is_empty() && count == 50);
    }
}
