//! Keeps the connection to one partner: opens it, checks the partner and tries
//! again when it fails. A partner with the wrong table ID or version is left
//! alone until a person releases the connection.

use std::collections::HashSet;
use std::future::Future;
use std::hash::{BuildHasher, RandomState};
use std::io;
use std::time::Duration;

use tase2_mms::MmsError;
use tase2_mms::connection::{self, Connection, Handle, Options};
use tase2_mms::initiate::{LARGEST_MESSAGE, Limits};
use tase2_mms::link;
use tase2_mms::report::InformationReport;
use tase2_mms::variable::ObjectName;
use tase2_osi::association::{Association, AssociationConfig};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior, interval, sleep, sleep_until, timeout, timeout_at};
use tracing::{Instrument, error, info, info_span, warn};

use crate::check::{CheckError, Checked, Expected, Refusal, check};
use crate::data_sets::{DataSet, DataSetError, Prefix, set_up};
use crate::point::{Layout, PointKind};
use crate::reports::{Points, ReportError, Taken, Update};
use crate::tls::{Change, Replaced};
use crate::transfer_sets::{self, ReportSettings, TransferSet, TransferSetError};

/// Events that may wait to be read before the session waits for its reader.
const EVENTS: usize = 64;
/// How often an open connection is asked whether reports were lost.
const LOOK_FOR_LOSSES: Duration = Duration::from_secs(1);
/// How often what a partner sends wrongly is logged.
const COMPLAINTS: Duration = Duration::from_secs(10);

/// Updates that are held back until every data set is read; past this many
/// they are told early rather than piling up.
const HELD: usize = 20_000;

/// Opens the byte stream to the partner, however the two sides are set up.
pub trait Transport: Send + 'static {
    type Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static;

    /// Connects, or waits for the partner to connect. Whatever limits the time
    /// of it belongs in here.
    fn open(&mut self) -> impl Future<Output = io::Result<Self::Stream>> + Send;

    /// Whether the partner opens the stream and then also asks for the
    /// association, and we wait for both.
    fn called_by_partner(&self) -> bool {
        false
    }

    /// Tells when the stream last opened should give way to a new one, because
    /// the certificates it was made with were replaced.
    fn replaced(&self) -> Replaced {
        Replaced::never()
    }
}

/// How long to wait before connecting again: the first time, then twice as long
/// after each further failure, up to the longest. Once a connection has been
/// active it starts over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backoff {
    pub first: Duration,
    pub longest: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            first: Duration::from_secs(1),
            longest: Duration::from_secs(60),
        }
    }
}

/// Between three quarters of `step` and all of it, by chance, so that
/// connections that were lost together do not all come back at once.
fn jittered(step: Duration) -> Duration {
    // Every `RandomState` hashes differently.
    let chance = RandomState::new().hash_one(0_u8) % 1001;
    step - step / 4 * u32::try_from(chance).unwrap_or_default() / 1000
}

/// A point of the mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mapped {
    pub name: ObjectName,
    pub kind: PointKind,
}

/// What a session needs to know of its partner.
#[derive(Debug, Clone)]
pub struct Settings {
    /// Our name of the partner, for logs.
    pub partner: String,
    pub expected: Expected,
    /// The points of the mapping.
    pub points: Vec<Mapped>,
    /// What the names of our data sets begin with.
    pub prefix: Prefix,
    pub reports: ReportSettings,
    /// How the partner lays out the types of its points.
    pub layout: Layout,
    pub association: AssociationConfig,
    pub limits: Limits,
    pub options: Options,
    /// For everything from the open stream until the data is set up.
    pub setup_timeout: Duration,
    /// The waits after failed attempts and lost connections. A partner that
    /// calls us is waited for again after the first wait.
    pub backoff: Backoff,
    /// Whether our data sets are removed again when a connection is given up:
    /// after a failed attempt and when the reader goes away. Otherwise they
    /// stay until the next connection replaces them.
    pub remove_data_sets: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Disconnected,
    Connecting,
    CheckingTable,
    /// Setting up data sets and transfer sets.
    TransferSets,
    /// Reading every data set once. What is read and reported by now counts
    /// as current with [`State::Active`].
    Sync,
    Active,
    /// Refused for good until a person releases it.
    Locked,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    State(State),
    /// The bilateral table ID has been read and is the expected one. Left out
    /// if the reader has no room.
    TableId(String),
    Checked(Checked),
    /// The data sets now on the partner's server.
    DataSets(Vec<DataSet>),
    /// A report has arrived, whether or not it says anything new.
    Reported,
    /// New values, in the order they came.
    Updates(Vec<Update>),
    /// The partner now gives no usable value for these points; the last one no
    /// longer stands.
    NoValue(Vec<ObjectName>),
    /// Something the partner sent could not be taken.
    BadMessage(String),
    /// This many reports are gone: they found no room, could not be read, or
    /// came for data sets that were not set up in the end.
    Lost(u64),
    /// Raised once, when the connection is locked.
    Alarm(Refusal),
    /// An attempt failed or a connection ended; it will be tried again.
    Failed(String),
}

/// A running session. Dropping it concludes the association and ends it, and
/// what has not been read by then is gone; [`Session::stop`] loses nothing.
#[derive(Debug)]
pub struct Session {
    pub events: mpsc::Receiver<Event>,
    release: mpsc::Sender<()>,
    end: watch::Sender<bool>,
    /// Ends with what could not be taken back from the partner, if anything.
    pub task: JoinHandle<Option<String>>,
}

impl Session {
    /// Releases a locked connection, so that it is tried again. Without a lock
    /// it does nothing.
    pub fn release(&self) {
        // One that already waits is as good.
        let _ = self.release.try_send(());
    }

    /// Asks the session to end. The partner is told to stop sending, what it
    /// has reported until then is told, then that the connection is over, and
    /// `events` ends. Read it to the end.
    pub fn stop(&self) {
        let _ = self.end.send(true);
    }
}

/// Resolves once the session is asked to stop; never if nobody can ask.
async fn asked(ending: &mut watch::Receiver<bool>) {
    if ending.wait_for(|&ending| ending).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Nobody reads the events any more.
struct Stopped;

/// What the reading has brought and is not told yet.
#[derive(Default)]
struct Held {
    updates: Vec<Update>,
    /// The points of which the latest word is that there is no value.
    gone: HashSet<ObjectName>,
}

/// A connection that is set up.
struct Open {
    connection: Connection,
    checked: Checked,
    data_sets: Vec<DataSet>,
    /// What sends them.
    transfer_sets: Vec<TransferSet>,
    /// When the whole setup, reading the data sets included, has to be done.
    deadline: Instant,
}

/// Why an open connection is given up by us.
enum GivenUp {
    Stopped,
    /// The data sets could not be read, or we were asked to stop.
    Sync(String),
    /// To connect anew with the certificates now in use.
    Replaced,
}

impl From<Stopped> for GivenUp {
    fn from(_: Stopped) -> Self {
        GivenUp::Stopped
    }
}

struct Driver<T> {
    transport: T,
    settings: Settings,
    events: mpsc::Sender<Event>,
    release: mpsc::Receiver<()>,
    /// Whether the session is asked to stop.
    ending: watch::Receiver<bool>,
    /// When the last complaint about the partner was logged.
    logged: Option<Instant>,
    /// How long telling the reader has taken since the connection was open.
    waited: Duration,
    /// Whether the latest connection got as far as [`State::Active`].
    was_active: bool,
    /// Whether data sets of ours may be on the partner's server.
    remains: bool,
    /// Whether a transfer set could not be stopped.
    unstopped: bool,
    /// Why the connection is locked from the start, if it is.
    locked_from_start: Option<Refusal>,
}

#[derive(Debug, thiserror::Error)]
enum Attempt {
    #[error("layer=TCP {0}")]
    Open(#[from] io::Error),
    #[error("the setup did not end in time")]
    Slow,
    #[error(
        "the setup did not end in time, with {0} transfer sets started; \
         setup_timeout_s may be too short for this partner"
    )]
    SlowSetup(usize),
    #[error(transparent)]
    Check(#[from] CheckError),
    #[error(transparent)]
    DataSets(#[from] DataSetError),
    #[error(transparent)]
    TransferSets(#[from] TransferSetError),
}

impl From<MmsError> for Attempt {
    fn from(error: MmsError) -> Self {
        Attempt::Check(error.into())
    }
}

/// Everything between the open association and the first data. Every transfer
/// set that may be sending is in `started`, also when this fails or is given
/// up half way.
async fn prepare(
    handle: &Handle,
    settings: &Settings,
    events: &mpsc::Sender<Event>,
    started: &mut Vec<TransferSet>,
    // Set once the partner has passed the check and its data sets are touched.
    touched: &mut bool,
) -> Result<(Checked, Vec<DataSet>), Attempt> {
    let names: Vec<ObjectName> = settings.points.iter().map(|p| p.name.clone()).collect();
    let checked = check(handle, &settings.expected, &names).await?;
    // Told now: what follows may fail, and the reader is not waited for.
    let _ = events.try_send(Event::TableId(checked.table_id.clone()));
    let _ = events.try_send(Event::State(State::TransferSets));
    let missing: HashSet<&ObjectName> = checked.missing.iter().collect();
    // State points apart from the rest.
    let listed = |states: bool| -> Vec<ObjectName> {
        let points = settings.points.iter();
        points
            .filter(|point| (point.kind == PointKind::State) == states)
            .filter(|point| !missing.contains(&point.name))
            .map(|point| point.name.clone())
            .collect()
    };
    let (values, states) = (listed(false), listed(true));
    let domain = &settings.expected.domain;
    *touched = true;
    let data_sets = set_up(handle, domain, &settings.prefix, &values, &states).await?;
    for data_set in &data_sets {
        let set = transfer_sets::take(handle, domain, data_set).await?;
        let point = settings.points.iter().any(|point| point.name == set.name);
        let list = data_sets.iter().any(|data_set| data_set.name == set.name);
        // One handed out twice would lose the data set it sends now.
        let taken = started.iter().any(|other| other.name == set.name);
        if point || list || taken {
            let name = match &set.name {
                ObjectName::Vmd(item) | ObjectName::Association(item) => item,
                ObjectName::Domain { item, .. } => item,
            };
            return Err(TransferSetError::NotOne(name.clone()).into());
        }
        started.push(set.clone());
        let written = transfer_sets::start(handle, &set, &settings.reports).await;
        if let Err(TransferSetError::Refused { .. }) = written {
            started.pop();
        }
        written?;
    }
    Ok((checked, data_sets))
}

/// Ends the reports before the association goes, and says whether all were
/// ended. A partner that does not answer is not asked about the others.
async fn stop(handle: &Handle, sets: &[TransferSet], reports: &ReportSettings) -> bool {
    let mut all = true;
    for set in sets {
        match transfer_sets::stop(handle, set, reports).await {
            Ok(()) => continue,
            Err(TransferSetError::Refused { name, code }) => {
                warn!(%name, code, "a transfer set was not stopped");
            }
            // It answered; the others may still be stopped.
            Err(TransferSetError::Mms(error @ (MmsError::Service(_) | MmsError::Rejected(_)))) => {
                warn!(%error, "a transfer set was not stopped")
            }
            Err(error) => {
                warn!(%error, "the transfer sets were not stopped");
                return false;
            }
        }
        all = false;
    }
    all
}

/// Sets up the association over `stream`: asks for it, or takes the one the
/// partner asks for if it was the partner that called.
pub async fn associate<S>(
    stream: S,
    called_by_partner: bool,
    settings: &Settings,
) -> Result<Connection, MmsError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let link = if called_by_partner {
        accept(stream, &settings.association, &settings.limits).await?
    } else {
        link::connect(stream, &settings.association, &settings.limits).await?
    };
    Ok(connection::spawn(link, settings.options.clone()))
}

/// Takes the association a partner asks for.
async fn accept<S>(
    stream: S,
    config: &AssociationConfig,
    limits: &Limits,
) -> Result<link::Link<S>, MmsError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let config = AssociationConfig {
        max_message: limits.max_message.min(LARGEST_MESSAGE),
        ..config.clone()
    };
    let incoming = Association::accept(stream, &config).await?;
    link::accept(incoming, limits).await
}

/// Says goodbye and sees to it that the association is gone before anything
/// else is tried. A partner that does not answer is cut off after `wait`.
async fn goodbye<R>(handle: &Handle, mut task: JoinHandle<R>, wait: Duration) {
    if task.is_finished() {
        return;
    }
    let saying = async {
        // How it goes does not matter, only that it ends.
        let _ = handle.conclude().await;
        let _ = (&mut task).await;
    };
    if timeout(wait, saying).await.is_err() {
        task.abort();
        let _ = task.await;
    }
}

impl<T: Transport> Driver<T> {
    async fn tell(&mut self, event: Event) -> Result<(), Stopped> {
        let since = Instant::now();
        let told = self.events.send(event).await;
        // A reader that is slow is not the partner's fault.
        self.waited += since.elapsed();
        told.map_err(|_| Stopped)
    }

    /// Connects, checks and sets up.
    async fn attempt(&mut self) -> Result<Result<Open, Attempt>, Stopped> {
        self.tell(Event::State(State::Connecting)).await?;
        let opening = self.transport.open();
        let opened = Self::unless_stopped(&self.events, &mut self.ending, opening).await?;
        let stream = match opened {
            Ok(stream) => stream,
            Err(error) => return Ok(Err(error.into())),
        };
        let called = self.transport.called_by_partner();
        let Self {
            settings,
            events,
            ending,
            ..
        } = self;
        let deadline = Instant::now() + settings.setup_timeout;
        let associated = timeout_at(deadline, associate(stream, called, settings));
        let connection = match Self::unless_stopped(events, ending, associated).await? {
            Ok(Ok(connection)) => connection,
            Ok(Err(error)) => return Ok(Err(error.into())),
            Err(_) => return Ok(Err(Attempt::Slow)),
        };
        // A reader that is slow is not the partner's fault; this does not wait
        // for it.
        let _ = events.try_send(Event::State(State::CheckingTable));
        let mut started = Vec::new();
        let mut touched = false;
        let handle = &connection.handle;
        let preparing = prepare(handle, settings, events, &mut started, &mut touched);
        let preparing = timeout_at(deadline, preparing);
        let prepared = Self::unless_stopped(events, ending, preparing).await;
        self.remains |= touched;
        let error = match prepared {
            Ok(Ok(Ok((checked, data_sets)))) => {
                return Ok(Ok(Open {
                    connection,
                    checked,
                    data_sets,
                    transfer_sets: started,
                    deadline,
                }));
            }
            Ok(Ok(Err(error))) => Some(error),
            Ok(Err(_)) => Some(Attempt::SlowSetup(started.len())),
            Err(Stopped) => None,
        };
        // The verdict stands; how the goodbye goes does not change it.
        let (handle, reports) = self.end(connection, &started, touched).await;
        // Without the data sets set up, what was reported cannot be taken.
        let dropped = handle.lost_reports() + reports.len() as u64;
        if dropped > 0 {
            error!(partner = %self.settings.partner, dropped, "reports were lost");
            self.tell(Event::Lost(dropped)).await?;
        }
        error.map(Err).ok_or(Stopped)
    }

    /// Takes back what was set up at the partner: stops what may be sending
    /// and, if the settings say so, removes our data sets. `ours` says that
    /// this partner has been checked and its data sets touched.
    async fn withdraw(&mut self, handle: &Handle, sending: &[TransferSet], ours: bool) {
        let settings = &self.settings;
        let wait = settings.setup_timeout;
        let stopping = stop(handle, sending, &settings.reports);
        // A partner that drags this out is cut off with the association.
        if !matches!(timeout(wait, stopping).await, Ok(true)) {
            self.unstopped = true;
        }
        if !(ours && settings.remove_data_sets) {
            return;
        }
        let domain = &settings.expected.domain;
        let removing = crate::data_sets::remove(handle, domain, &settings.prefix);
        match timeout(wait, removing).await {
            Ok(Ok(())) => self.remains = false,
            Ok(Err(error)) => warn!(%error, "the data sets were not removed"),
            Err(_) => warn!("the data sets were not removed in time"),
        }
    }

    /// Takes back what was set up and closes the association. Gives back what
    /// is left of it, with the reports that nobody has read.
    async fn end(
        &mut self,
        connection: Connection,
        sending: &[TransferSet],
        ours: bool,
    ) -> (Handle, mpsc::Receiver<InformationReport>) {
        let Connection {
            handle,
            reports,
            task,
        } = connection;
        if !task.is_finished() {
            self.withdraw(&handle, sending, ours).await;
            goodbye(&handle, task, self.settings.setup_timeout).await;
        }
        (handle, reports)
    }

    /// What could not be taken back from the partner.
    fn left(&self) -> Option<String> {
        let mut left = Vec::new();
        if self.unstopped {
            left.push("a transfer set may not have been stopped".to_owned());
        }
        if self.settings.remove_data_sets && self.remains {
            let prefix = &self.settings.prefix;
            left.push(format!("data sets named {prefix}… may remain"));
        }
        (!left.is_empty()).then(|| left.join("; "))
    }

    fn points(&self, data_sets: &[DataSet]) -> Points {
        let mapped = self.settings.points.iter();
        let kinds = mapped.map(|point| (point.name.clone(), point.kind));
        Points::new(kinds, data_sets, self.settings.layout)
    }

    /// Tells what a report says.
    async fn take(
        &mut self,
        points: &mut Points,
        report: &InformationReport,
    ) -> Result<(), Stopped> {
        self.tell(Event::Reported).await?;
        match points.report(report) {
            Ok(taken) => self.deliver(taken).await,
            Err(error) => self.complain(error.to_string()).await,
        }
    }

    /// Tells of something the partner sent that could not be taken. A partner
    /// that keeps at it fills no log.
    async fn complain(&mut self, what: String) -> Result<(), Stopped> {
        if self.logged.is_none_or(|at| at.elapsed() >= COMPLAINTS) {
            self.logged = Some(Instant::now());
            let partner = &self.settings.partner;
            warn!(%partner, %what, "the partner sent what cannot be taken");
        }
        self.tell(Event::BadMessage(what)).await
    }

    async fn deliver(&mut self, taken: Taken) -> Result<(), Stopped> {
        let complaints = [
            (taken.unreadable, "values cannot be read"),
            (taken.refused, "points came without a value"),
            (taken.unknown, "values are for no point of the mapping"),
        ];
        for (count, what) in complaints {
            if count > 0 {
                self.complain(format!("{count} {what}")).await?;
            }
        }
        if !taken.updates.is_empty() {
            self.tell(Event::Updates(taken.updates)).await?;
        }
        if !taken.gone.is_empty() {
            self.tell(Event::NoValue(taken.gone)).await?;
        }
        Ok(())
    }

    /// Reports that found no room or could not be read, and may have held state
    /// changes.
    async fn count_lost(
        &mut self,
        handle: &Handle,
        points: &mut Points,
        before: &mut u64,
    ) -> Result<(), Stopped> {
        let now = handle.lost_reports();
        if now == *before {
            return Ok(());
        }
        let more = now.saturating_sub(*before);
        *before = now;
        // A point may have changed and changed back unseen.
        points.forget();
        error!(partner = %self.settings.partner, more, "reports were lost");
        self.tell(Event::Lost(more)).await
    }

    /// Keeps what a message brings for later, and gives the points it had
    /// something new for.
    async fn keep(
        &mut self,
        taken: Result<Taken, ReportError>,
        held: &mut Held,
    ) -> Result<Vec<ObjectName>, Stopped> {
        let mut taken = match taken {
            Ok(taken) => taken,
            Err(error) => {
                self.complain(error.to_string()).await?;
                return Ok(Vec::new());
            }
        };
        for update in &taken.updates {
            held.gone.remove(&update.point);
        }
        held.gone.extend(std::mem::take(&mut taken.gone));
        held.updates.append(&mut taken.updates);
        let named = std::mem::take(&mut taken.points);
        self.deliver(taken).await?;
        if held.updates.len() > HELD {
            self.tell(Event::Updates(std::mem::take(&mut held.updates)))
                .await?;
        }
        Ok(named)
    }

    /// Keeps what a report that arrived during the reading says.
    async fn heard(
        &mut self,
        points: &mut Points,
        report: &InformationReport,
        held: &mut Held,
    ) -> Result<Vec<ObjectName>, Stopped> {
        self.tell(Event::Reported).await?;
        self.keep(points.report(report), held).await
    }

    /// Reads every data set until that has gone without a report being lost:
    /// a lost one may have been newer than what was read. Updates are told at
    /// the end, also when this fails.
    async fn synchronise(
        &mut self,
        connection: &mut Connection,
        points: &mut Points,
        data_sets: &[DataSet],
        lost: &mut u64,
        deadline: Instant,
    ) -> Result<(), GivenUp> {
        let mut held = Held::default();
        // What was lost before anything is read, the reading makes good.
        self.count_lost(&connection.handle, points, lost).await?;
        let failed = loop {
            let before = *lost;
            let reading = self.read_all(connection, points, data_sets, &mut held, deadline);
            let failed = reading.await?;
            self.count_lost(&connection.handle, points, lost).await?;
            if failed.is_some() || *lost == before {
                break failed;
            }
        };
        if !held.updates.is_empty() {
            self.tell(Event::Updates(held.updates)).await?;
        }
        if !held.gone.is_empty() {
            let gone = held.gone.into_iter().collect();
            self.tell(Event::NoValue(gone)).await?;
        }
        failed.map_or(Ok(()), |reason| Err(GivenUp::Sync(reason)))
    }

    /// Reads every data set once, and says why if one could not be read. A
    /// report that arrives after the read of a data set was asked for has the
    /// newer value of each point it names.
    async fn read_all(
        &mut self,
        connection: &mut Connection,
        points: &mut Points,
        data_sets: &[DataSet],
        held: &mut Held,
        deadline: Instant,
    ) -> Result<Option<String>, GivenUp> {
        for data_set in data_sets {
            // What waits already was sent before this read is asked for.
            for _ in 0..connection.reports.len() {
                if let Ok(report) = connection.reports.try_recv() {
                    self.heard(points, &report, held).await?;
                }
            }
            let handle = connection.handle.clone();
            let reading = handle.read_list(&data_set.name);
            tokio::pin!(reading);
            let mut newer = HashSet::new();
            let results = loop {
                tokio::select! {
                    biased;
                    () = self.events.closed() => return Err(GivenUp::Stopped),
                    () = asked(&mut self.ending) => return Ok(Some("asked to stop".to_owned())),
                    results = &mut reading => break Some(results),
                    () = sleep_until(deadline + self.waited) => break None,
                    Some(report) = connection.reports.recv() => {
                        newer.extend(self.heard(points, &report, held).await?);
                    }
                }
            };
            // Reports that came ahead of the answer wait here.
            for _ in 0..connection.reports.len() {
                if let Ok(report) = connection.reports.try_recv() {
                    newer.extend(self.heard(points, &report, held).await?);
                }
            }
            let name = &data_set.name;
            let taken = match results {
                Some(Ok(results)) => points
                    .read(name, &results, &newer)
                    .map_err(|error| error.to_string()),
                Some(Err(error)) => Err(error.to_string()),
                None => Err("the setup did not end in time; setup_timeout_s may be \
                             too short for this partner"
                    .to_owned()),
            };
            match taken {
                Ok(taken) => {
                    self.keep(Ok(taken), held).await?;
                }
                Err(error) => {
                    let reason = format!("the data set {name} was not read: {error}");
                    return Ok(Some(reason));
                }
            }
        }
        Ok(None)
    }

    /// Holds an open connection until it ends.
    async fn hold(&mut self, open: Open) -> Result<(), Stopped> {
        let Open {
            mut connection,
            checked,
            data_sets,
            transfer_sets,
            deadline,
        } = open;
        let mut points = self.points(&data_sets);
        let mut lost = 0;
        self.waited = Duration::ZERO;
        let held = self.listen(
            &mut connection,
            &mut points,
            &mut lost,
            checked,
            data_sets,
            deadline,
        );
        match held.await {
            Ok(()) => Ok(()),
            // Nobody reads any more: the partner is told to stop sending.
            Err(GivenUp::Stopped) => {
                self.end(connection, &transfer_sets, true).await;
                Err(Stopped)
            }
            Err(why @ (GivenUp::Sync(_) | GivenUp::Replaced)) => {
                // Ending of our own accord is no failure of the partner's.
                let asked = *self.ending.borrow();
                let failure = match why {
                    GivenUp::Sync(reason) if !asked => Some(reason),
                    _ => None,
                };
                let partner = &self.settings.partner;
                match &failure {
                    Some(reason) => warn!(%partner, %reason, "connecting failed"),
                    None => info!(%partner, "ending the connection"),
                }
                let Connection {
                    handle,
                    mut reports,
                    task,
                } = connection;
                let wait = self.settings.setup_timeout;
                if !task.is_finished() {
                    self.withdraw(&handle, &transfer_sets, true).await;
                }
                // What the partner reported until it stopped still counts, and
                // then nothing of it stands, however long the goodbye takes.
                let told = async {
                    self.count_lost(&handle, &mut points, &mut lost).await?;
                    while let Ok(report) = reports.try_recv() {
                        self.take(&mut points, &report).await?;
                    }
                    self.tell(match failure {
                        None => Event::State(State::Disconnected),
                        Some(reason) => Event::Failed(reason),
                    })
                    .await
                };
                let told = told.await;
                goodbye(&handle, task, wait).await;
                told?;
                // What arrived after that cannot be taken any more.
                let late = handle.lost_reports().saturating_sub(lost) + reports.len() as u64;
                if late > 0 {
                    error!(partner = %self.settings.partner, late, "reports were lost");
                    self.tell(Event::Lost(late)).await?;
                }
                Ok(())
            }
        }
    }

    /// Tells what the connection brings until it ends.
    async fn listen(
        &mut self,
        connection: &mut Connection,
        points: &mut Points,
        lost: &mut u64,
        checked: Checked,
        data_sets: Vec<DataSet>,
        deadline: Instant,
    ) -> Result<(), GivenUp> {
        let partner = self.settings.partner.clone();
        if !checked.missing.is_empty() {
            let count = checked.missing.len();
            warn!(%partner, count, "the partner lacks points of the mapping");
        }
        let blocks = checked.missing_blocks();
        if !blocks.is_empty() {
            warn!(%partner, ?blocks, "the partner does not list blocks the client needs");
        }
        self.tell(Event::Checked(checked)).await?;
        self.tell(Event::DataSets(data_sets.clone())).await?;
        self.tell(Event::State(State::Sync)).await?;
        self.synchronise(connection, points, &data_sets, lost, deadline)
            .await?;
        self.was_active = true;
        self.tell(Event::State(State::Active)).await?;
        // A loss puts nothing into the queue that would wake us.
        let mut look = interval(LOOK_FOR_LOSSES);
        look.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut replaced = self.transport.replaced();
        let ended = loop {
            tokio::select! {
                biased;
                () = self.events.closed() => return Err(GivenUp::Stopped),
                () = asked(&mut self.ending) => {
                    return Err(GivenUp::Sync("asked to stop".to_owned()));
                }
                change = replaced.wait() => match change {
                    Change::Replaced => {
                        info!(%partner, "the certificates were replaced, connecting anew");
                        return Err(GivenUp::Replaced);
                    }
                    Change::Distrusted(reason) => {
                        // Nothing more is said to it, and nothing more of it
                        // is taken.
                        warn!(%partner, %reason, "the partner is not trusted any more");
                        connection.task.abort();
                        self.tell(Event::Failed(reason)).await?;
                        return Ok(());
                    }
                },
                _ = look.tick() => {
                    self.count_lost(&connection.handle, points, lost).await?;
                }
                ended = &mut connection.task => break ended,
                Some(report) = connection.reports.recv() => {
                    self.count_lost(&connection.handle, points, lost).await?;
                    self.take(points, &report).await?;
                }
            }
        };
        // What arrived before the end still counts.
        self.count_lost(&connection.handle, points, lost).await?;
        while let Ok(report) = connection.reports.try_recv() {
            self.take(points, &report).await?;
        }
        let reason = match ended {
            Ok(Ok(())) => "the partner ended the association".to_owned(),
            Ok(Err(error)) => error.to_string(),
            // The task of the connection has failed itself, which is a fault
            // of ours and no lost line.
            Err(error) => {
                error!(%partner, %error, "the connection task failed");
                error.to_string()
            }
        };
        info!(%partner, %reason, "the connection ended");
        self.tell(Event::Failed(reason)).await?;
        Ok(())
    }

    /// Runs `work` unless the reader goes away or the session is asked to stop.
    async fn unless_stopped<R>(
        events: &mpsc::Sender<Event>,
        ending: &mut watch::Receiver<bool>,
        work: impl Future<Output = R>,
    ) -> Result<R, Stopped> {
        tokio::select! {
            () = events.closed() => Err(Stopped),
            () = asked(ending) => Err(Stopped),
            result = work => Ok(result),
        }
    }

    /// Waits for a person.
    async fn locked(&mut self, refusal: Refusal) -> Result<(), Stopped> {
        warn!(partner = %self.settings.partner, %refusal, "the connection is locked");
        // Room for both first: whoever releases without having been able to see
        // the lock must not open it, however slow the reader is.
        let room = self.events.reserve_many(2).await.map_err(|_| Stopped)?;
        while self.release.try_recv().is_ok() {}
        let events = [Event::State(State::Locked), Event::Alarm(refusal)];
        for (place, event) in room.zip(events) {
            place.send(event);
        }
        let released = async {
            match self.release.recv().await {
                Some(()) => {}
                // Nobody can release it any more.
                None => std::future::pending().await,
            }
        };
        Self::unless_stopped(&self.events, &mut self.ending, released).await?;
        info!(partner = %self.settings.partner, "the lock was released");
        Ok(())
    }

    async fn run(&mut self) -> Result<(), Stopped> {
        let backoff = self.settings.backoff;
        let mut step = backoff.first;
        // Numbers the attempts, so that the lines of one are told from those
        // of the next.
        let mut association: u64 = 0;
        if let Some(refusal) = self.locked_from_start.take() {
            self.locked(refusal).await?;
        }
        loop {
            self.was_active = false;
            association += 1;
            let partner = self.settings.partner.clone();
            let span = info_span!("association", %partner, association);
            if self.associate().instrument(span).await? {
                // A lock was released: at once.
                continue;
            }
            self.tell(Event::State(State::Disconnected)).await?;
            if self.was_active || self.transport.called_by_partner() {
                step = backoff.first;
            }
            let wait = sleep(jittered(step));
            Self::unless_stopped(&self.events, &mut self.ending, wait).await?;
            step = step.saturating_mul(2).min(backoff.longest);
        }
    }

    /// One attempt, and the connection for as long as it holds. `true` when
    /// the partner was locked and has been released.
    async fn associate(&mut self) -> Result<bool, Stopped> {
        match self.attempt().await? {
            Ok(open) => self.hold(open).await?,
            Err(Attempt::Check(CheckError::Refused(refusal))) => {
                self.locked(refusal).await?;
                return Ok(true);
            }
            Err(error) => {
                warn!(partner = %self.settings.partner, %error, "connecting failed");
                self.tell(Event::Failed(error.to_string())).await?;
            }
        }
        Ok(false)
    }
}

/// Starts to keep the connection to a partner.
pub fn start<T: Transport>(transport: T, settings: Settings) -> Session {
    spawn(transport, settings, None)
}

/// Like [`start`], for a partner whose connection was locked when the session
/// before this one ended: nothing is opened until a person releases it.
pub fn start_locked<T: Transport>(transport: T, settings: Settings, refusal: Refusal) -> Session {
    spawn(transport, settings, Some(refusal))
}

fn spawn<T: Transport>(transport: T, settings: Settings, locked: Option<Refusal>) -> Session {
    let (event_sender, events) = mpsc::channel(EVENTS);
    let (release, released) = mpsc::channel(1);
    let (end, ending) = watch::channel(false);
    let mut driver = Driver {
        transport,
        settings,
        events: event_sender,
        release: released,
        ending,
        logged: None,
        waited: Duration::ZERO,
        was_active: false,
        remains: false,
        unstopped: false,
        locked_from_start: locked,
    };
    let task = tokio::spawn(async move {
        let _ = driver.run().await;
        driver.left()
    });
    Session {
        events,
        release,
        end,
        task,
    }
}
