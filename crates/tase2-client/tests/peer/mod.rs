//! A partner as far as the client needs one in its own tests. It answers over
//! a pipe, and can be told what it holds. All names and values are invented.

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tase2_client::check::{Expected, Version};
use tase2_client::session::{Settings, Transport};
use tase2_mms::ServiceError;
use tase2_mms::connection::Options;
use tase2_mms::data::Data;
use tase2_mms::identify::Identity;
use tase2_mms::initiate::Limits;
use tase2_mms::link::{self, Link};
use tase2_mms::name_list::{NameListPart, Scope, name_list_response, parse_name_list_request};
use tase2_mms::pdu::{Pdu, Service};
use tase2_mms::variable::{
    AccessResult, DataAccessError, ObjectName, Variables, parse_read_request, read_response,
};
use tase2_osi::association::{Association, AssociationConfig, Received};
use tokio::io::DuplexStream;

pub const DOMAIN: &str = "TestDomain";
pub const TABLE: &str = "table-1";

/// What the partner holds; a test may change it between two connections.
#[derive(Debug, Clone)]
pub struct Holds {
    pub variables: HashMap<ObjectName, Data>,
    /// The names it lists, per scope; a domain that is not here is unknown.
    pub lists: HashMap<Option<String>, Vec<String>>,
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
            silent: false,
            drop_after: None,
            mute: false,
            ignores_conclude: false,
            refuses_names: None,
            refuses_features: false,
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
}

#[derive(Debug, Clone, Default)]
pub struct Peer {
    pub holds: Arc<Mutex<Holds>>,
    pub seen: Arc<Mutex<Seen>>,
    /// The far ends of connections nobody answers.
    unanswered: Arc<Mutex<Vec<DuplexStream>>>,
}

impl Peer {
    pub fn connections(&self) -> usize {
        self.seen.lock().unwrap().connections
    }

    pub fn change(&self, change: impl FnOnce(&mut Holds)) {
        change(&mut self.holds.lock().unwrap());
    }

    fn read(&self, service: &Service) -> Result<Service, ServiceError> {
        let Variables::Each(names) = parse_read_request(service).unwrap() else {
            panic!("a list was read");
        };
        let holds = self.holds.lock().unwrap();
        let features = ObjectName::Vmd("Supported_Features".into());
        if holds.refuses_features && names.contains(&features) {
            return Err(ServiceError { class: 2, code: 0 });
        }
        let results: Vec<AccessResult> = names
            .iter()
            .map(|name| {
                let value = holds.variables.get(name).cloned();
                value.ok_or(DataAccessError(10))
            })
            .collect();
        self.seen.lock().unwrap().reads.extend(names);
        Ok(read_response(&results))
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
        match holds.lists.get(&domain) {
            Some(names) => Ok(name_list_response(&NameListPart {
                names: names.clone(),
                more_follows: false,
            })),
            None => Err(ServiceError { class: 7, code: 2 }),
        }
    }

    async fn serve(self, mut link: Link<DuplexStream>) {
        let mut requests = 0;
        loop {
            let message = match link.association.recv().await {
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
                    let answer = match service.number {
                        1 => self.names(&service),
                        2 => Ok(Identity {
                            vendor: "test".into(),
                            model: "test".into(),
                            revision: "1".into(),
                        }
                        .response()),
                        4 => self.read(&service),
                        other => panic!("service {other}"),
                    };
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
        tokio::spawn(async move {
            let config = AssociationConfig::default();
            let Ok(incoming) = Association::accept(theirs, &config).await else {
                return;
            };
            let Ok(link) = link::accept(incoming, &Limits::default()).await else {
                return;
            };
            peer.serve(link).await;
        });
        ours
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
        points: points(),
        association: AssociationConfig::default(),
        limits: Limits::default(),
        options: Options::default(),
        setup_timeout: Duration::from_secs(10),
        retry: Duration::from_secs(5),
    }
}
