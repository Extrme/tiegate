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
use tase2_client::transport::Ring;
use tokio::sync::watch;
use tokio::time::{Instant, MissedTickBehavior, interval};
use tracing::{error, info, warn};

/// How often old files are looked for.
const EXPIRE: Duration = Duration::from_secs(60);
/// What the files of captures start and end with. A partner's name has no dot,
/// so the files of one partner are told from those of every other.
const PREFIX: &str = "tiegate.";
const SUFFIX: &str = ".pcap";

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

fn is_capture(name: &str) -> bool {
    name.starts_with(PREFIX) && name.ends_with(SUFFIX)
}

/// The captures whose name starts with `start`, oldest first by name.
fn captures(directory: &Path, start: &str) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let ours = name
            .to_str()
            .is_some_and(|name| is_capture(name) && name.starts_with(start));
        if ours && entry.file_type()?.is_file() {
            found.push(entry.path());
        }
    }
    found.sort();
    Ok(found)
}

/// Removes the captures that are older than `keep` at `now`.
fn expire(directory: &Path, keep: Duration, now: SystemTime) -> io::Result<()> {
    for path in captures(directory, PREFIX)? {
        let written = fs::metadata(&path)?.modified()?;
        if now.duration_since(written).is_ok_and(|age| age >= keep) {
            fs::remove_file(&path)?;
            info!(file = %path.display(), "an old capture was removed");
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

/// Writes what `ring` holds into a new file, if it holds anything, and removes
/// what is now too many of the partner's.
fn store(settings: &Capture, partner: &str, ring: &Ring) -> io::Result<Option<PathBuf>> {
    let snapshot = ring.snapshot();
    if snapshot.is_empty() {
        return Ok(None);
    }
    let start = format!("{PREFIX}{partner}.");
    let stamp = jiff::Timestamp::now().strftime("%Y%m%dT%H%M%S%.6fZ");
    let path = settings.directory.join(format!("{start}{stamp}{SUFFIX}"));
    let mut out = BufWriter::new(create(&path)?);
    snapshot.write(&mut out)?;
    out.flush()?;
    let held = captures(&settings.directory, &start)?;
    let too_many = held.len().saturating_sub(settings.files);
    for old in held.iter().take(too_many) {
        fs::remove_file(old)?;
    }
    Ok(Some(path))
}

async fn write(settings: &Arc<Capture>, partner: &Arc<str>, ring: &Ring, cause: &str) {
    let (settings, name, ring) = (Arc::clone(settings), Arc::clone(partner), ring.clone());
    let writing = tokio::task::spawn_blocking(move || store(&settings, &name, &ring));
    match writing.await {
        Ok(Ok(Some(path))) => {
            info!(%partner, file = %path.display(), cause, "a capture was written");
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
        // For each kind of fault, when the last capture for it was written.
        let mut written: [Option<Instant>; 2] = [None; 2];
        // How much the ring had taken when a capture was last written.
        let mut shown = 0;
        loop {
            tokio::select! {
                changed = status.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    let now = status.borrow_and_update().errors;
                    let new = faults(before, now);
                    before = now;
                    let due = new.iter().zip(&written).any(|(new, at)| {
                        *new && at.is_none_or(|at| at.elapsed() >= settings.pause)
                    });
                    // Nothing new to show where no packet has come or gone.
                    let taken = ring.taken();
                    if !due || taken == shown {
                        continue;
                    }
                    shown = taken;
                    for (new, at) in new.iter().zip(&mut written) {
                        if *new {
                            *at = Some(Instant::now());
                        }
                    }
                    write(&settings, &name, &ring, "fault").await;
                }
                () = requests.next() => write(&settings, &name, &ring, "asked for").await,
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

    #[test]
    fn only_so_many_files_of_a_partner_stay_and_old_ones_go() {
        let directory = folder("captures");
        let settings = settings(&directory, 2);
        prepare(&settings).unwrap();
        let empty = Ring::new(16);
        assert_eq!(store(&settings, "north", &empty).unwrap(), None);
        // Another partner whose name starts alike, and a file of somebody else.
        let other = store(&settings, "north-2", &filled()).unwrap().unwrap();
        fs::write(directory.join("notes.pcap"), "not ours").unwrap();
        let written: Vec<_> = (0..3)
            .map(|_| store(&settings, "north", &filled()).unwrap().unwrap())
            .collect();
        assert_eq!(
            captures(&directory, "tiegate.north.").unwrap(),
            written[1..]
        );
        assert!(other.is_file());

        let now = SystemTime::now();
        expire(&directory, settings.keep, now).unwrap();
        assert_eq!(captures(&directory, PREFIX).unwrap().len(), 3);
        expire(&directory, settings.keep, now + settings.keep * 2).unwrap();
        assert_eq!(captures(&directory, PREFIX).unwrap(), [] as [PathBuf; 0]);
        assert!(directory.join("notes.pcap").is_file());
        fs::remove_dir_all(&directory).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn captures_are_for_the_gateway_alone() {
        use std::os::unix::fs::PermissionsExt;

        let directory = folder("rights");
        let settings = settings(&directory, 2);
        prepare(&settings).unwrap();
        let file = store(&settings, "north", &filled()).unwrap().unwrap();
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
