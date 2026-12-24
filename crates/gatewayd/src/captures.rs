//! Writes what a partner and we said last into a PCAP file: when something goes
//! wrong with the connection, and when a person asks with SIGUSR1. The files
//! hold partner data, so they are for the gateway's user alone and are removed
//! after a set time.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use gw_core::config::Capture;
use gw_core::status::{Errors, PartnerStatus, Status};
use tase2_client::transport::{Ring, Snapshot};
use tokio::sync::watch;
use tokio::time::{Instant, MissedTickBehavior, interval, sleep_until};
use tracing::{error, info, warn};

/// How often old files are looked for.
const EXPIRE: Duration = Duration::from_secs(60);
/// What the files of captures start and end with. A partner's name has no dot,
/// so the files of one partner are told from those of every other.
const PREFIX: &str = "tiegate.";
const SUFFIX: &str = ".pcap";
/// What a file name says the capture was written for: a fault of the
/// connection, of a message, or a person who asked.
const KINDS: [&str; 2] = ["connection", "message"];
const ASKED: &str = "asked";

/// Makes the directory the captures go to, for the gateway's user alone.
pub(crate) fn prepare(settings: &Capture) -> Result<(), String> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    let directory = &settings.directory;
    builder
        .create(directory)
        .map_err(|error| format!("capture: cannot make {}: {error}", directory.display()))
}

/// The files whose name starts with `start` and ends with `end`, oldest first
/// by name.
fn captures(directory: &Path, start: &str, end: &str) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let ours = name
            .to_str()
            .is_some_and(|name| name.starts_with(start) && name.ends_with(end));
        if ours && entry.file_type()?.is_file() {
            found.push(entry.path());
        }
    }
    found.sort();
    Ok(found)
}

/// Removes `path` if it is older than `keep` at `now`.
fn remove_if_old(path: &Path, keep: Duration, now: SystemTime) -> io::Result<()> {
    let written = fs::metadata(path)?.modified()?;
    if now.duration_since(written).is_ok_and(|age| age >= keep) {
        fs::remove_file(path)?;
        info!(file = %path.display(), "an old capture was removed");
    }
    Ok(())
}

/// Removes the captures that are older than `keep` at `now`.
fn expire(directory: &Path, keep: Duration, now: SystemTime) -> io::Result<()> {
    for path in captures(directory, PREFIX, SUFFIX)? {
        // One that cannot be removed does not keep the others.
        if let Err(error) = remove_if_old(&path, keep, now)
            && error.kind() != io::ErrorKind::NotFound
        {
            warn!(file = %path.display(), %error, "an old capture was not removed");
        }
    }
    Ok(())
}

/// Removes old captures for as long as the gateway runs.
pub(crate) async fn expiry(settings: Arc<Capture>) {
    let mut look = interval(EXPIRE);
    look.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        look.tick().await;
        let settings = Arc::clone(&settings);
        let removing = tokio::task::spawn_blocking(move || {
            expire(&settings.directory, settings.keep, SystemTime::now())
        });
        if let Ok(Err(error)) = removing.await {
            warn!(%error, "old captures were not removed");
        }
    }
}

/// A new file for the gateway's user alone.
fn create(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// Removes the oldest files of one partner and kind beyond `files`.
fn thin_out(directory: &Path, start: &str, end: &str, files: usize) -> io::Result<()> {
    let held = captures(directory, start, end)?;
    let too_many = held.len().saturating_sub(files);
    for old in held.iter().take(too_many) {
        fs::remove_file(old)?;
    }
    Ok(())
}

/// Writes `snapshot` into a new file, if there is anything in it, and removes
/// what is now too many of the partner's of this kind. Each kind is counted on
/// its own, so that many of one do not push out the others.
fn store(
    settings: &Capture,
    partner: &str,
    kind: &str,
    snapshot: &Snapshot,
) -> io::Result<Option<PathBuf>> {
    if snapshot.is_empty() {
        return Ok(None);
    }
    let start = format!("{PREFIX}{partner}.");
    let end = format!(".{kind}{SUFFIX}");
    let stamp = jiff::Timestamp::now().strftime("%Y%m%dT%H%M%S%.6fZ");
    let path = settings.directory.join(format!("{start}{stamp}{end}"));
    let mut out = BufWriter::new(create(&path)?);
    if let Err(error) = snapshot.write(&mut out).and_then(|()| out.flush()) {
        // Half a capture is not left behind; if that fails too, it expires.
        let _ = fs::remove_file(&path);
        return Err(error);
    }
    if let Err(error) = thin_out(&settings.directory, &start, &end, settings.files) {
        warn!(partner, %error, "older captures were not removed");
    }
    Ok(Some(path))
}

async fn write(
    settings: &Arc<Capture>,
    partner: &Arc<str>,
    kind: &'static str,
    snapshot: Snapshot,
) {
    let (settings, name) = (Arc::clone(settings), Arc::clone(partner));
    let writing = tokio::task::spawn_blocking(move || store(&settings, &name, kind, &snapshot));
    match writing.await {
        Ok(Ok(Some(path))) => {
            info!(%partner, file = %path.display(), kind, "a capture was written");
        }
        Ok(Ok(None)) => info!(%partner, "there is nothing to capture"),
        Ok(Err(error)) => error!(%partner, %error, "a capture was not written"),
        Err(error) => error!(%partner, %error, "a capture was not written"),
    }
}

/// Which kinds of fault there are since `before`: of the connection, and of a
/// message.
fn faults(before: Errors, now: Errors) -> [bool; 2] {
    [
        now.failed_connects > before.failed_connects
            || now.lost_connections > before.lost_connections,
        now.bad_messages > before.bad_messages,
    ]
}

/// Resolves each time a person asks for captures.
pub(crate) struct Requests {
    #[cfg(unix)]
    signal: Option<tokio::signal::unix::Signal>,
}

impl Requests {
    /// Also where there is nothing to capture: without a listener the signal
    /// would end the process.
    pub(crate) fn new() -> Self {
        Self {
            #[cfg(unix)]
            signal: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined1())
                .ok(),
        }
    }

    pub(crate) async fn next(&mut self) {
        #[cfg(unix)]
        if let Some(signal) = &mut self.signal
            && signal.recv().await.is_some()
        {
            return;
        }
        std::future::pending().await
    }
}

/// What there is to know about one kind of fault of a partner.
#[derive(Default)]
struct Fault {
    /// When the latest capture for it was written.
    written: Option<Instant>,
    /// How much the ring had taken when its latest capture was taken.
    shown: u64,
    /// What a fault during the pause left, to be written when that ends.
    held: Option<Snapshot>,
}

/// Writes the captures of one partner, following it from this call on.
pub(crate) fn watch(
    settings: Arc<Capture>,
    partner: &PartnerStatus,
    ring: Ring,
    mut requests: Requests,
) -> impl Future<Output = ()> + Send + 'static {
    let name: Arc<str> = partner.partner().into();
    let mut status: watch::Receiver<Status> = partner.follow();
    let mut before = status.borrow().errors;
    async move {
        let mut kinds: [Fault; 2] = Default::default();
        loop {
            // When the first capture that is held back is due.
            let due = kinds.iter().filter_map(|fault| {
                let written = fault.written.filter(|_| fault.held.is_some())?;
                Some(written + settings.pause)
            });
            let due = due.min();
            tokio::select! {
                changed = status.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    let now = status.borrow_and_update().errors;
                    let new = faults(before, now);
                    before = now;
                    for ((kind, fault), new) in KINDS.into_iter().zip(&mut kinds).zip(new) {
                        // Nothing new to show where nothing has come or gone.
                        let taken = ring.taken();
                        if !new || taken == fault.shown {
                            continue;
                        }
                        fault.shown = taken;
                        // Taken now: later the ring may hold other things.
                        let snapshot = ring.snapshot();
                        if fault.written.is_none_or(|at| at.elapsed() >= settings.pause) {
                            fault.written = Some(Instant::now());
                            fault.held = None;
                            write(&settings, &name, kind, snapshot).await;
                        } else if fault.held.replace(snapshot).is_none() {
                            info!(
                                partner = %name,
                                kind,
                                "a further fault: its capture is written when the pause ends"
                            );
                        }
                    }
                }
                () = sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => {
                    for (kind, fault) in KINDS.into_iter().zip(&mut kinds) {
                        if fault.written.is_none_or(|at| at.elapsed() >= settings.pause)
                            && let Some(snapshot) = fault.held.take()
                        {
                            fault.written = Some(Instant::now());
                            write(&settings, &name, kind, snapshot).await;
                        }
                    }
                }
                () = requests.next() => write(&settings, &name, ASKED, ring.snapshot()).await,
            }
        }
    }
}

/// Says so to whoever asks for captures where none are set up.
pub(crate) async fn refuse(mut requests: Requests) {
    loop {
        requests.next().await;
        warn!("captures are not set up: there is no [capture] in the configuration");
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::SystemTime;

    use tase2_osi::capture::{Direction, Sink};
    use tokio::time::{sleep, timeout};

    use super::*;

    fn folder(test: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("tiegate-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        folder
    }

    fn settings(directory: &Path, files: usize) -> Capture {
        Capture {
            directory: directory.to_owned(),
            keep: Duration::from_secs(3_600),
            buffer: 1 << 16,
            files,
            pause: Duration::ZERO,
        }
    }

    fn filled() -> Ring {
        let ring = Ring::new(1 << 16);
        let packet = [3, 0, 0, 5, 1];
        ring.connection()
            .take(Direction::FromInitiator, &packet, SystemTime::now());
        ring
    }

    fn written(settings: &Capture, partner: &str, kind: &str) -> PathBuf {
        let stored = store(settings, partner, kind, &filled().snapshot());
        stored.unwrap().unwrap()
    }

    fn all(directory: &Path) -> Vec<PathBuf> {
        captures(directory, PREFIX, SUFFIX).unwrap()
    }

    #[test]
    fn only_so_many_files_of_a_partner_and_kind_stay_and_old_ones_go() {
        let directory = folder("captures");
        let settings = settings(&directory, 2);
        prepare(&settings).unwrap();
        let empty = Ring::new(16).snapshot();
        assert_eq!(store(&settings, "north", ASKED, &empty).unwrap(), None);
        // Another partner whose name starts alike, another kind, and a file of
        // somebody else.
        let other = written(&settings, "north-2", "connection");
        let asked = written(&settings, "north", ASKED);
        fs::write(directory.join("notes.pcap"), "not ours").unwrap();
        let faults: Vec<_> = (0..3)
            .map(|_| written(&settings, "north", "connection"))
            .collect();
        let held = captures(&directory, "tiegate.north.", ".connection.pcap");
        assert_eq!(held.unwrap(), faults[1..]);
        assert!(other.is_file() && asked.is_file());

        let now = SystemTime::now();
        expire(&directory, settings.keep, now).unwrap();
        assert_eq!(all(&directory).len(), 4);
        expire(&directory, settings.keep, now + settings.keep * 2).unwrap();
        assert_eq!(all(&directory), [] as [PathBuf; 0]);
        assert!(directory.join("notes.pcap").is_file());
        fs::remove_dir_all(&directory).unwrap();
    }

    /// The captures once there are `count`, and no more a moment later.
    async fn count(directory: &Path, count: usize) -> Vec<PathBuf> {
        let waiting = async {
            while all(directory).len() < count {
                sleep(Duration::from_millis(20)).await;
            }
        };
        timeout(Duration::from_secs(20), waiting).await.unwrap();
        sleep(Duration::from_millis(200)).await;
        let found = all(directory);
        assert_eq!(found.len(), count, "{found:?}");
        found
    }

    #[tokio::test]
    async fn a_fault_during_the_pause_is_written_when_that_ends() {
        let directory = folder("watch");
        let mut settings = settings(&directory, 20);
        settings.pause = Duration::from_secs(3);
        prepare(&settings).unwrap();
        let status = PartnerStatus::new("north");
        let ring = Ring::new(1 << 16);
        let requests = Requests::new();
        let watching = watch(Arc::new(settings), &status, ring.clone(), requests);
        let watching = tokio::spawn(watching);
        let connection = ring.connection();
        let came = |data: &[u8]| {
            connection.take(Direction::FromResponder, data, SystemTime::now());
        };

        // A packet that never gets whole counts as something to show.
        came(&[3, 0]);
        status.change(|status| status.errors.failed_connects += 1);
        count(&directory, 1).await;
        // Another fault of the connection: held back. One of a message is of
        // another kind.
        came(&[0, 9]);
        status.change(|status| status.errors.lost_connections += 1);
        sleep(Duration::from_millis(200)).await;
        status.change(|status| status.errors.bad_messages += 1);
        let found = count(&directory, 2).await;
        assert!(found[1].to_str().unwrap().ends_with(".message.pcap"));
        // What comes after the fault is not in its capture.
        came(b"later");
        let found = count(&directory, 3).await;
        let held = fs::read(&found[2]).unwrap();
        assert!(found[2].to_str().unwrap().ends_with(".connection.pcap"));
        assert!(held.ends_with(&[3, 0, 0, 9]), "{held:?}");

        let again = || {
            status.change(|status| {
                status.errors.bad_messages += 1;
                status.errors.failed_connects += 1;
            });
        };
        // Neither capture has what came since: one more of each.
        again();
        count(&directory, 5).await;
        // Nothing has come or gone since: nothing to show.
        again();
        sleep(Duration::from_secs(4)).await;
        count(&directory, 5).await;
        watching.abort();
        fs::remove_dir_all(&directory).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn captures_are_for_the_gateway_alone() {
        use std::os::unix::fs::PermissionsExt;

        let directory = folder("rights");
        let settings = settings(&directory, 2);
        prepare(&settings).unwrap();
        let file = written(&settings, "north", ASKED);
        let rights = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!((rights(&directory), rights(&file)), (0o700, 0o600));
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn a_fault_is_what_is_more_than_before() {
        let before = Errors {
            failed_connects: 1,
            lost_connections: 1,
            bad_messages: 1,
        };
        assert_eq!(faults(before, before), [false, false]);
        let failed = Errors {
            failed_connects: 2,
            ..before
        };
        assert_eq!(faults(before, failed), [true, false]);
        let bad = Errors {
            bad_messages: 3,
            ..before
        };
        assert_eq!(faults(before, bad), [false, true]);
    }
}
