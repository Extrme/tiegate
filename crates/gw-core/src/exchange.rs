//! The folder `gatewayd` and the configuration UI talk through. They run as
//! different users of the system, and the gateway listens to nobody: the UI
//! puts a request there as a file, and the gateway answers with another one.
//! Only the users of one group may read and write in the folder.
//!
//! Every file is written whole under another name and then renamed, so that
//! nobody reads half of one.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::config::Problem;

/// Where the folder is when the package is installed.
pub const FOLDER: &str = "/var/lib/tiegate-exchange";

/// How often the gateway writes that it is there.
pub const BEAT: Duration = Duration::from_secs(2);
/// Without a sign for this long, the gateway is taken not to run.
const SILENT: Duration = Duration::from_secs(10);
/// Nothing longer is read.
const LARGEST: u64 = 32 * 1024 * 1024;

const NAMES: &str = "names.json";
const REJECTED: &str = "rejected.json";
const RUNNING: &str = "running.json";
const ALIVE: &str = "alive.json";

/// What is asked of the gateway.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Request {
    /// Take over the files as they are now. With `expected`, only if they hold
    /// exactly that: else somebody has changed them in between.
    Reload { expected: Option<Files> },
    /// Say what is wrong with these texts, as a reload would, and change
    /// nothing.
    Check { files: Files },
    /// Trust the certificate of an OPC UA client that was refused: the file
    /// `file` of the rejected ones, if its thumbprint is still `thumbprint`.
    Approve { file: String, thumbprint: String },
}

/// What a partner listed when it was last connected to. A name is its domain,
/// empty for one of the whole server, and the name itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartnerNames {
    pub partner: String,
    /// What it lists; not all of it has to be a point.
    pub offered: Vec<(String, String)>,
    /// The points of the list it does not have.
    pub missing: Vec<(String, String)>,
}

/// The certificate of an OPC UA client that the server has refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rejected {
    /// The name of its file in the folder of the rejected ones.
    pub file: String,
    /// Who it says it is; anybody can write anything there.
    pub subject: String,
    /// The SHA-1 of the certificate in hex, as OPC UA names it.
    pub thumbprint: String,
}

/// The refused client certificates.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedList {
    /// The newest first.
    pub certificates: Vec<Rejected>,
    /// The server keeps no more: a new client's certificate is not kept until
    /// some are removed.
    pub full: bool,
}

/// The texts of the two files of a configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Files {
    pub config: String,
    pub points: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The gateway runs the new configuration.
    Applied,
    /// Nothing differs from what runs.
    Unchanged,
    /// The configuration has problems; nothing was changed.
    Refused,
    /// It passed the check and could not be applied; the old one runs on.
    Failed,
    /// Nothing is wrong with what was to be checked.
    Passed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    pub outcome: Outcome,
    /// Why it was refused, with file and line where there are any.
    pub problems: Vec<Problem>,
    /// What was or would be rebuilt, and what else there is to say.
    pub messages: Vec<String>,
}

/// The files the gateway runs with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Running {
    pub files: Files,
    /// Seconds since 1970 when they were taken over.
    pub since: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct Alive {
    /// Seconds since 1970.
    at: u64,
}

/// Names a request and its reply.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Id(String);

impl Id {
    fn new() -> Self {
        static NUMBER: AtomicU64 = AtomicU64::new(0);
        let now = since_1970(SystemTime::now()).as_nanos();
        let number = NUMBER.fetch_add(1, Ordering::Relaxed);
        Id(format!("{now:024}-{}-{number}", std::process::id()))
    }

    /// Only what [`Id::new`] makes: it goes into the name of a file.
    fn parse(text: &str) -> Option<Self> {
        let plain = |b: u8| b.is_ascii_digit() || b == b'-';
        (!text.is_empty() && text.len() <= 64 && text.bytes().all(plain))
            .then(|| Id(text.to_owned()))
    }
}

fn since_1970(time: SystemTime) -> Duration {
    time.duration_since(UNIX_EPOCH).unwrap_or_default()
}

#[derive(Debug, Clone)]
pub struct Exchange {
    folder: PathBuf,
}

/// Writes `content` to `path` as a whole, readable by the group.
pub fn replace(path: &Path, content: &[u8], mode: u32) -> io::Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let new = path.with_file_name(format!(".{name}.{}", Id::new().0));
    let written = write_new(&new, content, mode).and_then(|()| fs::rename(&new, path));
    if written.is_err() {
        let _ = fs::remove_file(&new);
    }
    written
}

/// Like [`replace`], for a file that somebody has set up: what a link at `path`
/// points to is replaced, there or not, and the new file keeps the mode of the
/// old one. Its group is that of its folder, where the folder passes it on.
pub fn replace_followed(path: &Path, content: &[u8]) -> io::Result<()> {
    let mut path = path.to_owned();
    // No more links than the system follows.
    for _ in 0..40 {
        let Ok(to) = fs::read_link(&path) else {
            break;
        };
        path = path.parent().unwrap_or(Path::new("")).join(to);
    }
    #[cfg(unix)]
    let mode = fs::metadata(&path).map_or(0o640, |found| {
        std::os::unix::fs::MetadataExt::mode(&found) & 0o777
    });
    #[cfg(not(unix))]
    let mode = 0o640;
    replace(&path, content, mode)
}

fn write_new(path: &Path, content: &[u8], mode: u32) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, mode);
    let mut file = options.open(path)?;
    // Whatever the mask of the process takes away.
    #[cfg(unix)]
    file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(mode))?;
    #[cfg(not(unix))]
    let _ = mode;
    file.write_all(content)?;
    file.sync_all()
}

impl Exchange {
    pub fn new(folder: impl Into<PathBuf>) -> Self {
        Self {
            folder: folder.into(),
        }
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// Writes `value` to the file `name` of the folder.
    pub fn put(&self, name: &str, value: &impl Serialize) -> io::Result<()> {
        let content = serde_json::to_vec(value).map_err(io::Error::other)?;
        replace(&self.folder.join(name), &content, 0o640)
    }

    /// What the file `name` of the folder holds; `None` if it is not there or
    /// cannot be read as that.
    pub fn get<T: DeserializeOwned>(&self, name: &str) -> Option<T> {
        let path = self.folder.join(name);
        // A link could point anywhere the reader may read.
        if !fs::symlink_metadata(&path).ok()?.is_file() {
            return None;
        }
        let mut content = Vec::new();
        let mut options = OpenOptions::new();
        options.read(true);
        // Also when it has been swapped for a link or a pipe since: neither is
        // followed or waited for.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::custom_flags(
            &mut options,
            libc::O_NOFOLLOW | libc::O_NONBLOCK,
        );
        let file = options.open(&path).ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        file.take(LARGEST).read_to_end(&mut content).ok()?;
        serde_json::from_slice(&content).ok()
    }

    pub fn remove(&self, name: &str) {
        let _ = fs::remove_file(self.folder.join(name));
    }

    /// The ids of the files `<kind>-<id>.json`, oldest first.
    fn ids(&self, kind: &str) -> io::Result<Vec<Id>> {
        let mut ids = Vec::new();
        for entry in fs::read_dir(&self.folder)? {
            let name = entry?.file_name();
            let id = name.to_str().and_then(|name| {
                Id::parse(
                    name.strip_prefix(kind)?
                        .strip_prefix('-')?
                        .strip_suffix(".json")?,
                )
            });
            ids.extend(id);
        }
        ids.sort();
        Ok(ids)
    }

    /// Asks the gateway.
    pub fn ask(&self, request: &Request) -> io::Result<Id> {
        let id = Id::new();
        self.put(&format!("request-{}.json", id.0), request)?;
        Ok(id)
    }

    /// Takes the answer to `id`, if it is there.
    pub fn answer(&self, id: &Id) -> Option<Reply> {
        let name = format!("reply-{}.json", id.0);
        let reply = self.get(&name)?;
        self.remove(&name);
        Some(reply)
    }

    /// Asks and waits for the answer. `None` if none came within `patience`;
    /// the request is then taken back.
    pub async fn request(
        &self,
        request: &Request,
        patience: Duration,
    ) -> io::Result<Option<Reply>> {
        let id = self.ask(request)?;
        let answered = async {
            loop {
                if let Some(reply) = self.answer(&id) {
                    return reply;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        let reply = tokio::time::timeout(patience, answered).await.ok();
        if reply.is_none() {
            self.remove(&format!("request-{}.json", id.0));
        }
        Ok(reply)
    }

    /// Takes the requests that wait, oldest first. `None` for one that cannot
    /// be read.
    pub fn take_requests(&self) -> io::Result<Vec<(Id, Option<Request>)>> {
        let taken = self.ids("request")?.into_iter().map(|id| {
            let name = format!("request-{}.json", id.0);
            let request = self.get(&name);
            self.remove(&name);
            (id, request)
        });
        Ok(taken.collect())
    }

    pub fn reply(&self, id: &Id, reply: &Reply) -> io::Result<()> {
        self.put(&format!("reply-{}.json", id.0), reply)
    }

    /// Removes answers that nobody has fetched within an hour, and what is left
    /// of files that were not finished.
    pub fn prune(&self) {
        let Ok(entries) = fs::read_dir(&self.folder) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let left = name.starts_with("reply-") || name.starts_with('.');
            let old = entry.metadata().and_then(|data| data.modified());
            let old = old.is_ok_and(|at| {
                at.elapsed()
                    .is_ok_and(|age| age > Duration::from_secs(3600))
            });
            if left && old {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    /// Says that these files are the ones that run.
    pub fn set_running(&self, files: &Files) -> io::Result<()> {
        let since = since_1970(SystemTime::now()).as_secs();
        let running = Running {
            files: files.clone(),
            since,
        };
        self.put(RUNNING, &running)
    }

    pub fn running(&self) -> Option<Running> {
        self.get(RUNNING)
    }

    /// Says what the partners list.
    pub fn set_names(&self, names: &[PartnerNames]) -> io::Result<()> {
        self.put(NAMES, &names)
    }

    pub fn names(&self) -> Vec<PartnerNames> {
        self.get(NAMES).unwrap_or_default()
    }

    /// Says which client certificates the OPC UA server has refused.
    pub fn set_rejected(&self, rejected: &RejectedList) -> io::Result<()> {
        self.put(REJECTED, rejected)
    }

    pub fn rejected(&self) -> RejectedList {
        self.get(REJECTED).unwrap_or_default()
    }

    /// Says that the gateway is there.
    pub fn beat(&self) -> io::Result<()> {
        let at = since_1970(SystemTime::now()).as_secs();
        self.put(ALIVE, &Alive { at })
    }

    /// The gateway has ended: nobody is to wait for it.
    pub fn leave(&self) {
        self.remove(ALIVE);
    }

    /// Whether the gateway has said lately that it is there.
    pub fn alive(&self) -> bool {
        let now = since_1970(SystemTime::now()).as_secs();
        self.get::<Alive>(ALIVE)
            .is_some_and(|alive| now.saturating_sub(alive.at) <= SILENT.as_secs())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exchange(test: &str) -> Exchange {
        let folder =
            std::env::temp_dir().join(format!("gw-exchange-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        Exchange::new(folder)
    }

    #[test]
    fn a_request_is_taken_once_and_its_answer_too() {
        let exchange = exchange("once");
        let first = exchange.ask(&Request::Reload { expected: None }).unwrap();
        let second = exchange
            .ask(&Request::Check {
                files: Files::default(),
            })
            .unwrap();
        let taken = exchange.take_requests().unwrap();
        assert_eq!(taken.len(), 2);
        assert_eq!(taken[0].0, first);
        assert_eq!(taken[0].1, Some(Request::Reload { expected: None }));
        assert_eq!(taken[1].0, second);
        assert!(exchange.take_requests().unwrap().is_empty());

        let reply = Reply {
            outcome: Outcome::Unchanged,
            problems: Vec::new(),
            messages: Vec::new(),
        };
        assert_eq!(exchange.answer(&first), None);
        exchange.reply(&first, &reply).unwrap();
        assert_eq!(exchange.answer(&first), Some(reply));
        assert_eq!(exchange.answer(&first), None);
        fs::remove_dir_all(exchange.folder()).unwrap();
    }

    #[test]
    fn what_is_not_a_request_is_not_taken_for_one() {
        let exchange = exchange("odd");
        fs::write(exchange.folder().join("request-../../x.json"), "").unwrap_err();
        fs::write(exchange.folder().join("request-a.json"), "{}").unwrap();
        fs::write(exchange.folder().join("request-1.json"), "not one").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc/hostname", exchange.folder().join("request-2.json"))
            .unwrap();
        let taken = exchange.take_requests().unwrap();
        assert!(taken.iter().all(|(_, request)| request.is_none()));
        assert_eq!(taken.len(), if cfg!(unix) { 2 } else { 1 });
        fs::remove_dir_all(exchange.folder()).unwrap();
    }

    #[test]
    fn a_gateway_is_there_as_long_as_it_says_so() {
        let exchange = exchange("alive");
        assert!(!exchange.alive());
        exchange.beat().unwrap();
        assert!(exchange.alive());
        exchange.leave();
        assert!(!exchange.alive());
        fs::remove_dir_all(exchange.folder()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_file_is_replaced_where_it_is() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let folder = exchange("linked").folder().to_owned();
        fs::create_dir(folder.join("ui")).unwrap();
        let link = folder.join("gateway.toml");
        symlink("ui/gateway.toml", &link).unwrap();
        // Not there yet, and then with a mode of its own.
        replace_followed(&link, b"one").unwrap();
        let file = folder.join("ui/gateway.toml");
        assert_eq!(fs::read(&file).unwrap(), b"one");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        replace_followed(&link, b"two").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"two");
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        fs::remove_dir_all(&folder).unwrap();
    }
}
