//! A configuration with invented points, the simulator that plays its partner
//! and a client session of the gateway against it, over TCP. Test programs
//! whose names end in `_tls` run all of it over TLS.

// Each test file uses a part of it.
#![allow(dead_code)]

pub mod certificates;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use certificates::{Authority, Issued};
use gw_core::config::{self, Config};
use gw_core::feed;
use tase2_client::reports::Update;
use tase2_client::session::{self, Event, Session, Settings, State};
use tase2_client::tls::{Material, Tls};
use tase2_client::transport::{Dial, Listen};
use tase2_mms::variable::ObjectName;
use tase2_sim::{Description, Simulator};
use tokio::net::TcpListener;
use tokio::time::timeout;

pub const DOMAIN: &str = "TestDomain";
pub const LIMIT: Duration = Duration::from_secs(20);

pub fn over_tls() -> bool {
    env!("CARGO_CRATE_NAME").ends_with("_tls")
}

/// A configuration in a folder of its own, which goes with it.
pub struct Setup {
    pub folder: PathBuf,
    pub config: Config,
    /// Over TLS: the authority of both sides and what it issued to the partner.
    pub certificates: Option<(Authority, Issued)>,
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

/// `more` goes into the table of the partner; `points` are lines of the list
/// without the partner.
pub fn setup(test: &str, more: &str, points: &[String]) -> Setup {
    let name = format!("tase2-sim-{}-{test}", std::process::id());
    let folder = std::env::temp_dir().join(name);
    std::fs::create_dir_all(&folder).unwrap();
    let mut list = "partner,domain,name,type\n".to_owned();
    for point in points {
        list.push_str(&format!("centre,{point}\n"));
    }
    std::fs::write(folder.join("points.csv"), list).unwrap();
    let certificates = over_tls().then(|| {
        let authority = Authority::new();
        authority.write_ca(&folder, "ca.pem");
        authority.issue("127.0.0.1").write(&folder, "gateway");
        let partner = authority.issue("127.0.0.1");
        partner.write(&folder, "partner");
        (authority, partner)
    });
    let security = match certificates {
        Some(_) => {
            "tls = { certificate = \"gateway.pem\", key = \"gateway.key\", ca = \"ca.pem\", \
             partner_name = \"127.0.0.1\" }"
        }
        None => "insecure_without_tls = true",
    };
    let text = format!(
        "points = \"points.csv\"\n\
         [[partner]]\n\
         name = \"centre\"\n\
         tase2_version = \"2000-08\"\n\
         bilateral_table_id = \"table-1\"\n\
         domain = \"{DOMAIN}\"\n\
         {security}\n\
         {more}"
    );
    let path = folder.join("gateway.toml");
    std::fs::write(&path, text).unwrap();
    let config = config::load(&path).unwrap_or_else(|problems| panic!("{problems:?}"));
    Setup {
        folder,
        config,
        certificates,
    }
}

/// Lines of the point list: `count` points of a type.
pub fn points(prefix: &str, count: usize, kind: &str) -> Vec<String> {
    (0..count)
        .map(|number| format!("{DOMAIN},{prefix}{number},{kind}"))
        .collect()
}

pub fn point(name: &str) -> ObjectName {
    ObjectName::domain(DOMAIN, name)
}

impl Setup {
    pub fn settings(&self) -> Settings {
        feed::settings(&self.config.partners[0], &self.config.points)
    }

    /// The TLS of the gateway, if this test program uses any.
    pub fn gateway_tls(&self) -> Option<Tls> {
        feed::tls(&self.config.partners[0]).unwrap()
    }

    fn partner_tls(&self) -> Option<Tls> {
        over_tls().then(|| Tls::load(self.material("partner"), LIMIT).unwrap())
    }

    /// The files of one side: `gateway` or `partner`.
    pub fn material(&self, side: &str) -> Material {
        let file = |name: String| self.folder.join(name);
        Material {
            certificate: file(format!("{side}.pem")),
            key: file(format!("{side}.key")),
            ca: file("ca.pem".to_owned()),
            crl: None,
            partner_name: None,
        }
    }

    pub fn simulator(&self) -> Simulator {
        let (description, association) = Description::from_config(&self.config, "centre").unwrap();
        self.secured(Simulator::new(description, association))
    }

    /// The simulator with the partner's certificate, if TLS is used.
    pub fn secured(&self, simulator: Simulator) -> Simulator {
        match self.partner_tls() {
            Some(tls) => simulator.with_tls(tls),
            None => simulator,
        }
    }

    /// How the gateway connects to `address`.
    pub fn transport(&self, address: SocketAddr) -> Dial {
        Dial::new(address.to_string(), LIMIT, self.gateway_tls())
    }

    pub fn dial(&self, address: SocketAddr, settings: Settings) -> Session {
        session::start(self.transport(address), settings)
    }

    /// The simulator listening, and a session that connects to it.
    pub async fn dialling(&self) -> (Simulator, Session, SocketAddr) {
        let simulator = self.simulator();
        let address = simulator.listen("127.0.0.1:0").await.unwrap();
        let session = self.dial(address, self.settings());
        (simulator, session, address)
    }

    /// A session that listens, on any free port, and the simulator calling it.
    pub async fn called(&self) -> (Simulator, Session) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let listen = Listen::new(listener, self.gateway_tls());
        let session = session::start(listen, self.settings());
        let simulator = self.simulator();
        simulator.call(address.to_string());
        (simulator, session)
    }
}

/// The next event that `wanted` takes; those before it are dropped.
pub async fn next<T>(session: &mut Session, mut wanted: impl FnMut(Event) -> Option<T>) -> T {
    let waiting = async {
        loop {
            let event = session.events.recv().await.expect("the session runs");
            if let Some(found) = wanted(event) {
                return found;
            }
        }
    };
    timeout(LIMIT, waiting).await.expect("in time")
}

/// Every value until the connection is active.
pub async fn active(session: &mut Session) -> Vec<Update> {
    let mut updates = Vec::new();
    next(session, |event| match event {
        Event::Updates(more) => {
            updates.extend(more);
            None
        }
        Event::State(State::Active) => Some(()),
        Event::Failed(reason) => panic!("failed: {reason}"),
        _ => None,
    })
    .await;
    updates
}

/// The values from now until one of them is what `last` waits for.
pub async fn until(session: &mut Session, mut last: impl FnMut(&Update) -> bool) -> Vec<Update> {
    let mut updates = Vec::new();
    next(session, |event| {
        let Event::Updates(more) = event else {
            return None;
        };
        let found = more.iter().any(&mut last);
        updates.extend(more);
        found.then_some(())
    })
    .await;
    updates
}
