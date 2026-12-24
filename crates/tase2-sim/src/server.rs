//! The associations of the simulated partner, over TCP or any other stream.

use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tase2_client::point::{Number, PointData, PointKind};
use tase2_client::tls::{Stream, Tls};
use tase2_mms::identify::Identity;
use tase2_mms::initiate::Limits;
use tase2_mms::link::{self, Link};
use tase2_mms::name_list::{NameListPart, name_list_response, parse_name_list_request};
use tase2_mms::pdu::{Pdu, Service};
use tase2_mms::report::report_service;
use tase2_mms::variable::{
    ObjectName, Variables, parse_read_request, parse_write_request, read_response, write_response,
};
use tase2_mms::variable_list::{
    define_response, delete_response, parse_define_request, parse_delete_request,
};
use tase2_mms::{MmsError, RejectReason, ServiceError, partner};
use tase2_osi::association::{Association, AssociationConfig, Received};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, sleep_until};
use tracing::{debug, info, warn};

use crate::faults::{Faults, Wire};
use crate::model::{Description, Model, OnRead};

const GET_NAME_LIST: u32 = 1;
const READ: u32 = 4;
const WRITE: u32 = 5;
const DEFINE_LIST: u32 = 11;
const DELETE_LIST: u32 = 13;

/// What a name list takes besides its names.
const ENVELOPE: usize = 256;

/// The wait before calling again.
const CALL_AGAIN: Duration = Duration::from_secs(1);

#[derive(Debug)]
struct Shared {
    model: Mutex<Model>,
    association: AssociationConfig,
    limits: Limits,
    faults: Mutex<Faults>,
    /// Counts the times all connections were cut.
    cut: watch::Sender<u64>,
    /// From where the next bytes of each connection are damaged.
    damage: watch::Sender<usize>,
    /// Connections there have been.
    connections: AtomicUsize,
}

impl Shared {
    fn model(&self) -> MutexGuard<'_, Model> {
        self.model.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn faults(&self) -> Faults {
        let faults = self.faults.lock().unwrap_or_else(PoisonError::into_inner);
        faults.clone()
    }
}

/// The simulated partner. Its connections end with the last clone.
#[derive(Debug, Clone)]
pub struct Simulator {
    shared: Arc<Shared>,
    tasks: Arc<Mutex<JoinSet<()>>>,
    /// On the TCP connections it opens and accepts itself.
    tls: Option<Tls>,
}

/// A connection with TLS on it, if the simulator uses any. The TCP client is
/// the TLS client: `to` is where we connected to, `None` if we were called.
async fn secured(stream: TcpStream, tls: Option<Tls>, to: Option<&str>) -> io::Result<Stream> {
    // Small reports must not wait for one another.
    let _ = stream.set_nodelay(true);
    match (tls, to) {
        (Some(tls), Some(address)) => tls.connect(stream, address).await,
        (Some(tls), None) => tls.accept(stream).await,
        (None, _) => Ok(Stream::Plain(stream)),
    }
}

impl Simulator {
    /// Uses TLS on every connection made with [`listen`](Self::listen) or
    /// [`call`](Self::call) from now on.
    pub fn with_tls(mut self, tls: Tls) -> Self {
        self.tls = Some(tls);
        self
    }

    /// `association` names this side as `local` and the client as `remote`.
    pub fn new(description: Description, association: AssociationConfig) -> Self {
        Self {
            shared: Arc::new(Shared {
                model: Mutex::new(Model::new(description)),
                association,
                limits: Limits::default(),
                faults: Mutex::default(),
                cut: watch::Sender::new(0),
                damage: watch::Sender::new(0),
                connections: AtomicUsize::new(0),
            }),
            tasks: Arc::default(),
            tls: None,
        }
    }

    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        tasks.spawn(task);
    }

    /// Accepts connections at `address` and says where it listens.
    pub async fn listen(&self, address: &str) -> io::Result<SocketAddr> {
        let listener = TcpListener::bind(address).await?;
        let local = listener.local_addr()?;
        let shared = Arc::clone(&self.shared);
        let tls = self.tls.clone();
        self.spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                match listener.accept().await {
                    Ok((stream, from)) => {
                        info!(%from, "a client has connected");
                        let shared = Arc::clone(&shared);
                        let securing = secured(stream, tls.clone(), None);
                        connections.spawn(async move {
                            match securing.await {
                                Ok(stream) => accepted(shared, stream).await,
                                Err(error) => warn!(%from, %error, "a client was refused"),
                            }
                        });
                    }
                    Err(error) => {
                        warn!(%error, "a connection was not accepted");
                        sleep(CALL_AGAIN).await;
                    }
                }
                // Those that have ended.
                while connections.try_join_next().is_some() {}
            }
        });
        Ok(local)
    }

    /// Connects to a client that listens at `address`, again and again.
    pub fn call(&self, address: String) {
        let shared = Arc::clone(&self.shared);
        let tls = self.tls.clone();
        self.spawn(async move {
            loop {
                match TcpStream::connect(address.as_str()).await {
                    Ok(stream) => match secured(stream, tls.clone(), Some(&address)).await {
                        Ok(stream) => calling(Arc::clone(&shared), stream).await,
                        Err(error) => warn!(%error, %address, "the client was not taken"),
                    },
                    Err(error) => debug!(%error, %address, "the client does not answer"),
                }
                sleep(CALL_AGAIN).await;
            }
        });
    }

    /// Serves a stream on which the client asks for the association.
    pub fn accept<S>(&self, stream: S)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        self.spawn(accepted(Arc::clone(&self.shared), stream));
    }

    /// Serves a stream on which we ask for the association.
    pub fn associate<S>(&self, stream: S)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        self.spawn(calling(Arc::clone(&self.shared), stream));
    }

    /// Gives a point a value, now and with the quality it has. `false` if there
    /// is no such point or the value is not of its kind.
    pub fn set(&self, point: &ObjectName, value: Number) -> bool {
        self.shared.model().set_value(point, value)
    }

    /// Gives a point everything a value carries, as it is.
    pub fn set_data(&self, point: &ObjectName, data: PointData) -> bool {
        self.shared.model().set(point, data)
    }

    /// Changes a point once while a client reads the data set that holds it.
    /// The report of it goes `ahead` of the answer, which still has the old
    /// value, or follows the answer.
    pub fn change_on_read(&self, point: &ObjectName, value: Number, ahead: bool) {
        self.shared.model().change_on_read(OnRead {
            point: point.clone(),
            value,
            ahead,
        });
    }

    pub fn data(&self, point: &ObjectName) -> Option<PointData> {
        self.shared.model().data(point)
    }

    pub fn kind(&self, point: &ObjectName) -> Option<PointKind> {
        self.shared.model().kind(point)
    }

    /// The table ID the partner tells from now on.
    pub fn set_table_id(&self, table_id: &str) {
        self.shared.model().description.table_id = table_id.to_owned();
    }

    /// What goes wrong from now on; the default for nothing.
    pub fn set_faults(&self, faults: Faults) {
        let mut set = self
            .shared
            .faults
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *set = faults;
    }

    /// Damages what each connection there is sends next: every byte from
    /// `from` on is inverted.
    pub fn damage(&self, from: usize) {
        self.shared.damage.send_replace(from);
    }

    /// How many transfer sets send.
    pub fn sending(&self) -> usize {
        self.shared.model().sending()
    }

    /// Changes that were never reported because too many waited.
    pub fn lost_changes(&self) -> u64 {
        self.shared.model().lost
    }

    /// How many connections there have been.
    pub fn connections(&self) -> usize {
        self.shared.connections.load(Ordering::Relaxed)
    }

    /// Ends every connection that there is, without a word.
    pub fn cut(&self) {
        self.shared.cut.send_modify(|times| *times += 1);
    }
}

async fn accepted<S>(shared: Arc<Shared>, stream: S)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut cut = shared.cut.subscribe();
    shared.connections.fetch_add(1, Ordering::Relaxed);
    if shared.faults().refuse {
        return;
    }
    let stream = Wire::new(stream, shared.damage.subscribe());
    let serving = async {
        let incoming = Association::accept(stream, &shared.association).await?;
        let link = link::accept(incoming, &shared.limits).await?;
        serve(&shared, link).await;
        Ok::<_, MmsError>(())
    };
    tokio::select! {
        _ = cut.changed() => {}
        served = serving => {
            if let Err(error) = served {
                debug!(%error, "no association came of a connection");
            }
        }
    }
}

async fn calling<S>(shared: Arc<Shared>, stream: S)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut cut = shared.cut.subscribe();
    shared.connections.fetch_add(1, Ordering::Relaxed);
    if shared.faults().refuse {
        return;
    }
    let stream = Wire::new(stream, shared.damage.subscribe());
    let serving = async {
        let link = link::connect(stream, &shared.association, &shared.limits).await?;
        serve(&shared, link).await;
        Ok::<_, MmsError>(())
    };
    tokio::select! {
        _ = cut.changed() => {}
        served = serving => {
            if let Err(error) = served {
                debug!(%error, "the client took no association");
            }
        }
    }
}

/// The part of the model that belongs to one association, for as long as it
/// lasts.
struct Held<'a> {
    shared: &'a Shared,
    session: u64,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.shared.model().close(self.session);
    }
}

async fn until(due: Option<Instant>) {
    match due {
        Some(due) => sleep_until(due).await,
        None => std::future::pending().await,
    }
}

/// The answer to a message, and what goes with it.
#[derive(Default)]
struct Answer {
    pdu: Option<Pdu>,
    /// Reports that are due go ahead of the answer.
    reports_first: bool,
    /// What changes once the answer has gone.
    then: Vec<OnRead>,
}

/// Sends the reports that are due. `false` if the association is gone.
async fn report<S>(held: &Held<'_>, link: &mut Link<S>) -> bool
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let max_message = link.negotiated.max_message;
    let shared = held.shared;
    let reports = shared.model().reports(held.session, max_message);
    let times = 1 + shared.faults().repeats;
    for report in reports {
        let report = Pdu::Unconfirmed(report_service(&report)).encode();
        for _ in 0..times {
            if link.association.send(&report).await.is_err() {
                return false;
            }
        }
    }
    true
}

async fn serve<S>(shared: &Shared, mut link: Link<S>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let wake = Arc::new(Notify::new());
    let held = Held {
        shared,
        session: shared.model().open(Arc::clone(&wake)),
    };
    let max_message = link.negotiated.max_message;
    let mut requests = 0;
    loop {
        let due = shared.model().next_due(held.session);
        tokio::select! {
            () = wake.notified() => {}
            () = until(due) => {
                if !report(&held, &mut link).await {
                    return;
                }
            }
            received = link.association.recv() => {
                let message = match received {
                    Ok(Received::Data(message)) => message,
                    Ok(Received::ReleaseRequest) => {
                        let _ = link.association.release_response().await;
                        return;
                    }
                    _ => return,
                };
                // A client that does not keep to what was agreed is cut off.
                if message.len() > max_message {
                    warn!(bytes = message.len(), max_message, "a message is too large");
                    return;
                }
                let faults = shared.faults();
                if matches!(Pdu::decode(&message), Ok(Pdu::ConfirmedRequest { .. })) {
                    requests += 1;
                    if faults.cut_after.is_some_and(|after| requests > after) {
                        return;
                    }
                    if faults.silent_after.is_some_and(|after| requests > after) {
                        continue;
                    }
                    sleep(faults.delay).await;
                }
                let answer = answer(shared, held.session, max_message, &message);
                if answer.reports_first && !report(&held, &mut link).await {
                    return;
                }
                if let Some(pdu) = answer.pdu
                    && link.association.send(&pdu.encode()).await.is_err()
                {
                    return;
                }
                for change in answer.then {
                    shared.model().set_value(&change.point, change.value);
                }
            }
        }
    }
}

fn answer(shared: &Shared, session: u64, max_message: usize, message: &[u8]) -> Answer {
    let pdu = match Pdu::decode(message) {
        Ok(pdu) => pdu,
        Err(_) => {
            return Answer {
                pdu: partner::invalid(message),
                ..Answer::default()
            };
        }
    };
    let mut answer = Answer::default();
    answer.pdu = match &pdu {
        Pdu::ConfirmedRequest {
            invoke_id,
            modifiers: false,
            service,
        } if matches!(
            service.number,
            GET_NAME_LIST | READ | WRITE | DEFINE_LIST | DELETE_LIST
        ) =>
        {
            let invoke_id = *invoke_id;
            let done = request(shared, session, max_message, service, &mut answer);
            Some(match done {
                Ok(Ok(service)) => Pdu::ConfirmedResponse { invoke_id, service },
                Ok(Err(error)) => Pdu::ConfirmedError { invoke_id, error },
                Err(error) => {
                    warn!(%error, "a request of the client was not understood");
                    Pdu::Reject {
                        invoke_id: Some(invoke_id),
                        reason: RejectReason::INVALID_PDU,
                    }
                }
            })
        }
        _ => {
            let identity = Identity {
                vendor: "TieGate".into(),
                model: "tase2-sim".into(),
                revision: env!("CARGO_PKG_VERSION").into(),
            };
            partner::answer(&pdu, &identity)
        }
    };
    answer
}

/// The answer to one of the services the model has a say in.
fn request(
    shared: &Shared,
    session: u64,
    max_message: usize,
    service: &Service,
    answer: &mut Answer,
) -> Result<Result<Service, ServiceError>, MmsError> {
    Ok(match service.number {
        GET_NAME_LIST => {
            let request = parse_name_list_request(service)?;
            let names = shared.model().names(request.class, &request.scope);
            names.map(|names| {
                let after = request.continue_after.as_ref();
                let from = after.map_or(0, |after| names.partition_point(|name| name <= after));
                let mut room = max_message.saturating_sub(ENVELOPE);
                let part: Vec<String> = names
                    .iter()
                    .skip(from)
                    .take_while(|name| {
                        let fits = room >= name.len() + 2;
                        room = room.saturating_sub(name.len() + 2);
                        fits
                    })
                    .cloned()
                    .collect();
                name_list_response(&NameListPart {
                    more_follows: from + part.len() < names.len(),
                    names: part,
                })
            })
        }
        READ => {
            let variables = parse_read_request(service)?;
            let mut model = shared.model();
            let results = model.read(session, &variables);
            if let Variables::List(list) = &variables {
                // Read first, so that the answer has the old value.
                for change in model.take_on_read(list) {
                    if change.ahead {
                        model.set_value(&change.point, change.value);
                        answer.reports_first = true;
                    } else {
                        answer.then.push(change);
                    }
                }
            }
            results.map(|results| read_response(&results))
        }
        WRITE => {
            let (variables, values) = parse_write_request(service)?;
            let Variables::Each(names) = variables else {
                return Ok(Err(ServiceError { class: 7, code: 3 }));
            };
            let mut model = shared.model();
            let results: Vec<_> = names
                .iter()
                .zip(&values)
                .map(|(name, value)| model.write(session, name, value))
                .collect();
            Ok(write_response(&results))
        }
        DEFINE_LIST => {
            let (name, members) = parse_define_request(service)?;
            let defined = shared.model().define(&name, members);
            defined.map(|()| define_response())
        }
        _ => {
            let names = parse_delete_request(service)?;
            Ok(delete_response(shared.model().delete(&names)))
        }
    })
}
