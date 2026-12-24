//! The associations of the simulated partner, over TCP or any other stream.

use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use tase2_client::point::{Number, PointData, PointKind};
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

use crate::model::{Description, Model};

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
    /// Counts the times all connections were cut.
    cut: watch::Sender<u64>,
}

impl Shared {
    fn model(&self) -> MutexGuard<'_, Model> {
        self.model.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The simulated partner. Its connections end with the last clone.
#[derive(Debug, Clone)]
pub struct Simulator {
    shared: Arc<Shared>,
    tasks: Arc<Mutex<JoinSet<()>>>,
}

impl Simulator {
    /// `association` names this side as `local` and the client as `remote`.
    pub fn new(description: Description, association: AssociationConfig) -> Self {
        Self {
            shared: Arc::new(Shared {
                model: Mutex::new(Model::new(description)),
                association,
                limits: Limits::default(),
                cut: watch::Sender::new(0),
            }),
            tasks: Arc::default(),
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
        self.spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                match listener.accept().await {
                    Ok((stream, from)) => {
                        info!(%from, "a client has connected");
                        // Small reports must not wait for one another.
                        let _ = stream.set_nodelay(true);
                        connections.spawn(accepted(Arc::clone(&shared), stream));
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
        self.spawn(async move {
            loop {
                match TcpStream::connect(address.as_str()).await {
                    Ok(stream) => {
                        let _ = stream.set_nodelay(true);
                        calling(Arc::clone(&shared), stream).await;
                    }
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
        let mut model = self.shared.model();
        let fits = matches!(
            (model.kind(point), value),
            (Some(PointKind::Real), Number::Real(_))
                | (Some(PointKind::Discrete), Number::Discrete(_))
                | (Some(PointKind::State), Number::State(0..=3))
        );
        let Some(mut data) = model.data(point).filter(|_| fits) else {
            return false;
        };
        data.value = value;
        data.time = Some(SystemTime::now());
        model.set(point, data)
    }

    /// Gives a point everything a value carries, as it is.
    pub fn set_data(&self, point: &ObjectName, data: PointData) -> bool {
        self.shared.model().set(point, data)
    }

    pub fn data(&self, point: &ObjectName) -> Option<PointData> {
        self.shared.model().data(point)
    }

    pub fn kind(&self, point: &ObjectName) -> Option<PointKind> {
        self.shared.model().kind(point)
    }

    /// How many transfer sets send.
    pub fn sending(&self) -> usize {
        self.shared.model().sending()
    }

    /// Changes that were never reported because too many waited.
    pub fn lost_changes(&self) -> u64 {
        self.shared.model().lost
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
    loop {
        let due = shared.model().next_due(held.session);
        tokio::select! {
            () = wake.notified() => {}
            () = until(due) => {
                let reports = shared.model().reports(held.session, max_message);
                for report in reports {
                    let report = Pdu::Unconfirmed(report_service(&report));
                    if link.association.send(&report.encode()).await.is_err() {
                        return;
                    }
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
                let Some(answer) = answer(shared, held.session, max_message, &message) else {
                    continue;
                };
                if link.association.send(&answer.encode()).await.is_err() {
                    return;
                }
            }
        }
    }
}

fn answer(shared: &Shared, session: u64, max_message: usize, message: &[u8]) -> Option<Pdu> {
    let pdu = match Pdu::decode(message) {
        Ok(pdu) => pdu,
        Err(_) => return partner::invalid(message),
    };
    match &pdu {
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
            Some(match request(shared, session, max_message, service) {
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
    }
}

/// The answer to one of the services the model has a say in.
fn request(
    shared: &Shared,
    session: u64,
    max_message: usize,
    service: &Service,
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
            let results = shared.model().read(session, &variables);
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
