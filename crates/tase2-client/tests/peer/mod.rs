//! A partner as far as the client needs one in its own tests. It answers over
//! a pipe, and can be told what it holds. All names and values are invented.

// Each test file uses a part of it.
#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tase2_client::check::{Expected, Version};
use tase2_client::data_sets::Prefix;
use tase2_client::point::{Layout, PointKind};
use tase2_client::session::{Backoff, Mapped, Settings, Transport};
use tase2_client::transfer_sets::ReportSettings;
use tase2_mms::ServiceError;
use tase2_mms::connection::Options;
use tase2_mms::data::Data;
use tase2_mms::identify::Identity;
use tase2_mms::initiate::Limits;
use tase2_mms::link::{self, Link};
use tase2_mms::name_list::{
    NameClass, NameListPart, Scope, name_list_response, parse_name_list_request,
};
use tase2_mms::pdu::{Pdu, Service};
use tase2_mms::report::{InformationReport, report_service};
use tase2_mms::variable::{
    AccessResult, DataAccessError, ObjectName, Variables, parse_read_request, parse_write_request,
    read_response, write_response,
};
use tase2_mms::variable_list::{
    DeleteCount, define_response, delete_response, parse_define_request, parse_delete_request,
};
use tase2_osi::association::{Association, AssociationConfig, Received};
use tokio::io::DuplexStream;
use tokio::sync::mpsc;

pub const DOMAIN: &str = "TestDomain";
pub const TABLE: &str = "table-1";

/// What the partner holds; a test may change it between two connections.
#[derive(Debug, Clone)]
pub struct Holds {
    pub variables: HashMap<ObjectName, Data>,
    /// The names it lists, per scope; a domain that is not here is unknown.
    pub lists: HashMap<Option<String>, Vec<String>>,
    /// Its data sets, by domain and name.
    pub data_sets: BTreeMap<(String, String), Vec<ObjectName>>,
    /// Data sets it refuses to delete.
    pub kept: Vec<String>,
    /// Its DS transfer sets, and what was last written to each.
    pub transfer_sets: Vec<(String, Option<Data>)>,
    pub refuses_writes: bool,
    /// Transfer sets it refuses to be written, ones it does not answer for, and
    /// ones it gives a service error for when they are to stop.
    pub refuses_write_to: Vec<String>,
    pub ignores_write_to: Vec<String>,
    pub fails_stop_of: Vec<String>,
    /// What `Next_DSTransfer_Set` reads as, instead of a free one.
    pub next_is: Option<Data>,
    /// Sent ahead of the answer to the next read of a data set.
    pub before_answer: Vec<InformationReport>,
    /// Sent right after the answer to the next write.
    pub after_write: Vec<InformationReport>,
    /// Sent right after the answer to the next read of a data set.
    pub after_answer: Vec<InformationReport>,
    /// Holds these once it has answered the next read of a data set.
    pub after_read: Vec<(ObjectName, Data)>,
    /// Sent ahead of the answer to the next write that stops a transfer set.
    pub before_stop: Vec<InformationReport>,
    /// Answers the list of domains with an error.
    pub refuses_domains: bool,
    /// Leaves the read of a data set unanswered.
    pub ignores_list_reads: bool,
    /// Answers the read of a data set with an error.
    pub refuses_list_reads: bool,
    /// Whether it answers requests at all.
    pub silent: bool,
    /// Ends the association after this many requests.
    pub drop_after: Option<usize>,
    /// Takes the connection and never says a word.
    pub mute: bool,
    /// Leaves the request to end the association unanswered.
    pub ignores_conclude: bool,
    /// Answers every request for names with this.
    pub refuses_names: Option<ServiceError>,
    /// Refuses the request for the supported features as a whole.
    pub refuses_features: bool,
    /// Ends its transfer sets with the association.
    pub forgets_sets: bool,
}

pub fn version(major: i64, minor: i64) -> Data {
    Data::Structure(vec![Data::Integer(major), Data::Integer(minor)])
}

impl Default for Holds {
    fn default() -> Self {
        let blocks = tase2_ber::BitString::from_byte(0b1100_0000);
        let variables = HashMap::from([
            (ObjectName::Vmd("TASE2_Version".into()), version(2000, 8)),
            (
                ObjectName::Vmd("Supported_Features".into()),
                Data::BitString(blocks),
            ),
            (
                ObjectName::domain(DOMAIN, "Bilateral_Table_ID"),
                Data::VisibleString(TABLE.into()),
            ),
        ]);
        let lists = HashMap::from([
            (None, vec!["serverWide".to_owned()]),
            (
                Some(DOMAIN.to_owned()),
                vec!["first".to_owned(), "second".to_owned()],
            ),
        ]);
        Self {
            variables,
            lists,
            data_sets: BTreeMap::new(),
            kept: Vec::new(),
            transfer_sets: (1..=8).map(|n| (format!("Transfers_{n}"), None)).collect(),
            refuses_writes: false,
            refuses_write_to: Vec::new(),
            ignores_write_to: Vec::new(),
            fails_stop_of: Vec::new(),
            next_is: None,
            before_answer: Vec::new(),
            after_answer: Vec::new(),
            after_write: Vec::new(),
            after_read: Vec::new(),
            before_stop: Vec::new(),
            refuses_domains: false,
            ignores_list_reads: false,
            refuses_list_reads: false,
            silent: false,
            drop_after: None,
            mute: false,
            ignores_conclude: false,
            refuses_names: None,
            refuses_features: false,
            forgets_sets: false,
        }
    }
}

/// What the partner saw.
#[derive(Debug, Default)]
pub struct Seen {
    pub connections: usize,
    /// Associations the client concluded.
    pub concluded: usize,
    pub reads: Vec<ObjectName>,
    pub writes: usize,
}

/// The status among the fields of a transfer set.
pub fn enabled(written: &Data) -> bool {
    let Data::Structure(fields) = written else {
        panic!("{written:?}");
    };
    fields[11] == Data::Boolean(true)
}

impl Holds {
    /// The names of the transfer sets that send.
    pub fn sending(&self) -> Vec<String> {
        let sets = self.transfer_sets.iter();
        sets.filter(|(_, written)| written.as_ref().is_some_and(enabled))
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// What `Next_DSTransfer_Set` reads as: the first one that does not send,
    /// or an empty name.
    fn next_transfer_set(&self, domain: &str) -> Data {
        let sending = self.sending();
        let mut names = self.transfer_sets.iter().map(|(name, _)| name);
        let free = names.find(|name| !sending.contains(name));
        Data::Structure(vec![
            Data::Integer(1),
            Data::VisibleString(domain.into()),
            Data::VisibleString(free.cloned().unwrap_or_default()),
        ])
    }
}

pub fn mapped() -> Vec<Mapped> {
    let points = points().into_iter();
    points
        .map(|name| Mapped {
            name,
            kind: PointKind::Real,
        })
        .collect()
}

#[derive(Debug, Clone, Default)]
pub struct Peer {
    pub holds: Arc<Mutex<Holds>>,
    pub seen: Arc<Mutex<Seen>>,
    /// The far ends of connections nobody answers.
    unanswered: Arc<Mutex<Vec<DuplexStream>>>,
    /// Where reports for the current connection go.
    outbox: Arc<Mutex<Option<mpsc::UnboundedSender<InformationReport>>>>,
}

impl Peer {
    pub fn connections(&self) -> usize {
        self.seen.lock().unwrap().connections
    }

    pub fn change(&self, change: impl FnOnce(&mut Holds)) {
        change(&mut self.holds.lock().unwrap());
    }

    fn read(&self, service: &Service) -> Result<Service, ServiceError> {
        let holds = self.holds.lock().unwrap();
        let names = match parse_read_request(service).unwrap() {
            Variables::Each(names) => names,
            Variables::List(_) if holds.refuses_list_reads => {
                return Err(ServiceError { class: 7, code: 3 });
            }
            Variables::List(ObjectName::Domain { domain, item }) => {
                holds.data_sets[&(domain, item)].clone()
            }
            list => panic!("{list:?} was read"),
        };
        let features = ObjectName::Vmd("Supported_Features".into());
        if holds.refuses_features && names.contains(&features) {
            return Err(ServiceError { class: 2, code: 0 });
        }
        let results: Vec<AccessResult> = names
            .iter()
            .map(|name| {
                let value = match name {
                    ObjectName::Domain { domain, item } if item == "Next_DSTransfer_Set" => {
                        let chosen = holds.next_is.clone();
                        Some(chosen.unwrap_or_else(|| holds.next_transfer_set(domain)))
                    }
                    _ => holds.variables.get(name).cloned(),
                };
                value.ok_or(DataAccessError(10))
            })
            .collect();
        self.seen.lock().unwrap().reads.extend(names);
        Ok(read_response(&results))
    }

    /// `None` for a request that stays without an answer.
    fn write(&self, service: &Service) -> Option<Result<Service, ServiceError>> {
        let (Variables::Each(names), mut values) = parse_write_request(service).unwrap() else {
            panic!("a list was written");
        };
        let mut holds = self.holds.lock().unwrap();
        let (Some(name), Some(value)) = (names.first(), values.pop()) else {
            panic!("nothing was written");
        };
        assert_eq!(names.len(), 1);
        let ObjectName::Domain { item, .. } = name else {
            panic!("{name:?} was written");
        };
        if holds.ignores_write_to.contains(item) {
            return None;
        }
        if holds.fails_stop_of.contains(item) && !enabled(&value) {
            return Some(Err(ServiceError { class: 3, code: 0 }));
        }
        if holds.refuses_writes || holds.refuses_write_to.contains(item) {
            return Some(Ok(write_response(&[Err(DataAccessError(3))])));
        }
        let mut sets = holds.transfer_sets.iter_mut();
        let (_, written) = sets.find(|(set, _)| set == item).expect("a transfer set");
        *written = Some(value);
        self.seen.lock().unwrap().writes += 1;
        Some(Ok(write_response(&[Ok(())])))
    }

    fn names(&self, service: &Service) -> Result<Service, ServiceError> {
        let request = parse_name_list_request(service).unwrap();
        let domain = match request.scope {
            Scope::Domain(domain) => Some(domain),
            _ => None,
        };
        let holds = self.holds.lock().unwrap();
        if let Some(error) = holds.refuses_names {
            return Err(error);
        }
        if request.class == NameClass::Domains && holds.refuses_domains {
            return Err(ServiceError { class: 7, code: 3 });
        }
        let names: Option<Vec<String>> = if request.class == NameClass::Domains {
            let mut domains: Vec<String> = holds.lists.keys().flatten().cloned().collect();
            domains.sort();
            Some(domains)
        } else if request.class == NameClass::VariableLists {
            let in_domain = holds
                .data_sets
                .keys()
                .filter(|(of, _)| domain.as_ref() == Some(of));
            Some(in_domain.map(|(_, name)| name.clone()).collect())
        } else {
            holds.lists.get(&domain).cloned()
        };
        match names {
            Some(names) => Ok(name_list_response(&NameListPart {
                names,
                more_follows: false,
            })),
            None => Err(ServiceError { class: 7, code: 2 }),
        }
    }

    fn define(&self, service: &Service) -> Result<Service, ServiceError> {
        let (name, members) = parse_define_request(service).unwrap();
        let ObjectName::Domain { domain, item } = name else {
            panic!("a data set outside a domain");
        };
        let mut holds = self.holds.lock().unwrap();
        let key = (domain, item);
        if holds.data_sets.contains_key(&key) {
            return Err(ServiceError { class: 2, code: 5 });
        }
        holds.data_sets.insert(key, members);
        Ok(define_response())
    }

    fn delete(&self, service: &Service) -> Service {
        let names = parse_delete_request(service).unwrap();
        let mut holds = self.holds.lock().unwrap();
        let mut count = DeleteCount {
            matched: 0,
            deleted: 0,
        };
        for name in names {
            let ObjectName::Domain { domain, item } = name else {
                panic!("a data set outside a domain");
            };
            let kept = holds.kept.contains(&item);
            let key = (domain, item);
            if holds.data_sets.contains_key(&key) {
                count.matched += 1;
                if !kept {
                    holds.data_sets.remove(&key);
                    count.deleted += 1;
                }
            }
        }
        delete_response(count)
    }

    /// Ends the current connection, after what was reported on it.
    pub fn hang_up(&self) {
        *self.outbox.lock().unwrap() = None;
    }

    /// Sends a report on the current connection.
    pub fn report(&self, report: InformationReport) {
        let outbox = self.outbox.lock().unwrap();
        outbox.as_ref().unwrap().send(report).unwrap();
    }

    async fn serve(
        self,
        mut link: Link<DuplexStream>,
        mut reports: mpsc::UnboundedReceiver<InformationReport>,
    ) {
        let mut requests = 0;
        let mut following = Vec::new();
        loop {
            let received = tokio::select! {
                biased;
                report = reports.recv() => {
                    // Without a sender the partner is gone.
                    let Some(report) = report else { return };
                    let report = Pdu::Unconfirmed(report_service(&report));
                    let _ = link.association.send(&report.encode()).await;
                    continue;
                }
                received = link.association.recv() => received,
            };
            let message = match received {
                Ok(Received::Data(message)) => message,
                Ok(Received::ReleaseRequest) => {
                    let _ = link.association.release_response().await;
                    return;
                }
                _ => return,
            };
            let answer = match Pdu::decode(&message).unwrap() {
                Pdu::ConcludeRequest => {
                    self.seen.lock().unwrap().concluded += 1;
                    if self.holds.lock().unwrap().ignores_conclude {
                        continue;
                    }
                    Pdu::ConcludeResponse
                }
                Pdu::ConfirmedRequest {
                    invoke_id, service, ..
                } => {
                    let (silent, drop_after) = {
                        let holds = self.holds.lock().unwrap();
                        (holds.silent, holds.drop_after)
                    };
                    requests += 1;
                    if drop_after.is_some_and(|after| requests > after) {
                        return;
                    }
                    if silent {
                        continue;
                    }
                    let reads_set = service.number == 4
                        && matches!(parse_read_request(&service), Ok(Variables::List(_)));
                    let mut ahead = Vec::new();
                    if reads_set {
                        let mut holds = self.holds.lock().unwrap();
                        ahead = std::mem::take(&mut holds.before_answer);
                        // With the answer on its way, before anything else.
                        following = std::mem::take(&mut holds.after_answer);
                    }
                    if service.number == 5 {
                        let (_, values) = parse_write_request(&service).unwrap();
                        let mut holds = self.holds.lock().unwrap();
                        if values.last().is_some_and(|written| !enabled(written)) {
                            ahead = std::mem::take(&mut holds.before_stop);
                        }
                        following = std::mem::take(&mut holds.after_write);
                    }
                    for report in ahead {
                        let report = Pdu::Unconfirmed(report_service(&report));
                        let _ = link.association.send(&report.encode()).await;
                    }
                    if reads_set && self.holds.lock().unwrap().ignores_list_reads {
                        continue;
                    }
                    let answer = match service.number {
                        1 => self.names(&service),
                        11 => self.define(&service),
                        13 => Ok(self.delete(&service)),
                        2 => Ok(Identity {
                            vendor: "test".into(),
                            model: "test".into(),
                            revision: "1".into(),
                        }
                        .response()),
                        4 => self.read(&service),
                        5 => match self.write(&service) {
                            Some(answer) => answer,
                            None => continue,
                        },
                        other => panic!("service {other}"),
                    };
                    if reads_set {
                        let mut holds = self.holds.lock().unwrap();
                        let then = std::mem::take(&mut holds.after_read);
                        holds.variables.extend(then);
                    }
                    match answer {
                        Ok(service) => Pdu::ConfirmedResponse { invoke_id, service },
                        Err(error) => Pdu::ConfirmedError { invoke_id, error },
                    }
                }
                other => panic!("{other:?}"),
            };
            if link.association.send(&answer.encode()).await.is_err() {
                return;
            }
            for report in std::mem::take(&mut following) {
                let report = Pdu::Unconfirmed(report_service(&report));
                let _ = link.association.send(&report.encode()).await;
            }
        }
    }

    /// A new pipe to the partner.
    pub fn accept(&self) -> DuplexStream {
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        self.seen.lock().unwrap().connections += 1;
        if self.holds.lock().unwrap().mute {
            self.unanswered.lock().unwrap().push(theirs);
            return ours;
        }
        let peer = self.clone();
        let (outbox, reports) = mpsc::unbounded_channel();
        *self.outbox.lock().unwrap() = Some(outbox);
        tokio::spawn(async move {
            let config = AssociationConfig::default();
            let Ok(incoming) = Association::accept(theirs, &config).await else {
                return;
            };
            let Ok(link) = link::accept(incoming, &Limits::default()).await else {
                return;
            };
            peer.run(link, reports).await;
        });
        ours
    }

    /// Serves one association until it ends.
    async fn run(
        self,
        link: Link<DuplexStream>,
        reports: mpsc::UnboundedReceiver<InformationReport>,
    ) {
        self.clone().serve(link, reports).await;
        let mut holds = self.holds.lock().unwrap();
        if holds.forgets_sets {
            for (_, written) in &mut holds.transfer_sets {
                *written = None;
            }
        }
    }

    /// A new pipe on which the partner is the one that asks for the
    /// association.
    pub fn call(&self) -> DuplexStream {
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        self.seen.lock().unwrap().connections += 1;
        let peer = self.clone();
        let (outbox, reports) = mpsc::unbounded_channel();
        *self.outbox.lock().unwrap() = Some(outbox);
        tokio::spawn(async move {
            let config = AssociationConfig::default();
            let Ok(link) = link::connect(theirs, &config, &Limits::default()).await else {
                return;
            };
            peer.run(link, reports).await;
        });
        ours
    }
}

/// A partner that opens the connection and asks for the association.
pub struct Calling(pub Peer);

impl Transport for Calling {
    type Stream = DuplexStream;

    async fn open(&mut self) -> io::Result<DuplexStream> {
        Ok(self.0.call())
    }

    fn called_by_partner(&self) -> bool {
        true
    }
}

impl Transport for Peer {
    type Stream = DuplexStream;

    async fn open(&mut self) -> io::Result<DuplexStream> {
        Ok(self.accept())
    }
}

/// The points of the invented mapping.
pub fn points() -> Vec<ObjectName> {
    vec![
        ObjectName::domain(DOMAIN, "first"),
        ObjectName::domain(DOMAIN, "second"),
        ObjectName::Vmd("serverWide".into()),
    ]
}

pub fn expected() -> Expected {
    Expected {
        version: Version::V2000_08,
        table_id: TABLE.into(),
        domain: DOMAIN.into(),
    }
}

pub fn settings() -> Settings {
    Settings {
        partner: "test".into(),
        expected: expected(),
        points: mapped(),
        prefix: Prefix::default(),
        reports: ReportSettings::default(),
        layout: Layout::default(),
        association: AssociationConfig::default(),
        limits: Limits::default(),
        options: Options::default(),
        setup_timeout: Duration::from_secs(10),
        backoff: Backoff {
            first: Duration::from_secs(5),
            longest: Duration::from_secs(5),
        },
        remove_data_sets: false,
    }
}
