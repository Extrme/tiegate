//! Certificates replaced and revoked while a session runs. All names and values
//! are invented.

mod common;

use std::net::SocketAddr;
use std::time::Duration;

use common::{LIMIT, Setup, active, next, point, points, setup};
use tase2_client::point::Number;
use tase2_client::session::{self, Event, Session, State};
use tase2_client::tls::{Material, Tls};
use tase2_client::transport::{Dial, Listen};
use tase2_sim::Simulator;
use tokio::net::TcpListener;
use tokio::time::timeout;

fn invented(test: &str) -> Setup {
    let more = "connect = \"127.0.0.1:102\"\n[partner.reports]\nbuffer_time_s = 0\n";
    let mut list = points("real", 3, "real");
    list.extend(points("switch", 2, "state"));
    setup(test, more, &list)
}

/// A session with `tls`, and the partner it dials or that calls it.
async fn started(setup: &Setup, tls: Tls, called: bool) -> (Simulator, Session) {
    let simulator = setup.simulator();
    let mut settings = setup.settings();
    settings.backoff.first = Duration::from_millis(20);
    settings.backoff.longest = Duration::from_millis(20);
    let session = if called {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        simulator.call(address.to_string());
        session::start(Listen::new(listener, Some(tls)), settings)
    } else {
        let address: SocketAddr = simulator.listen("127.0.0.1:0").await.unwrap();
        session::start(Dial::new(address.to_string(), LIMIT, Some(tls)), settings)
    };
    (simulator, session)
}

/// What the watcher of the gateway does, until the files are taken.
fn take(tls: &Tls) {
    assert!(!tls.reload().unwrap());
    assert!(tls.reload().unwrap());
}

#[tokio::test]
async fn after_a_replacement_every_value_is_right_again_over_one_new_connection() {
    for called in [false, true] {
        let setup = invented(&format!("replaced-{called}"));
        let tls = setup.gateway_tls().unwrap();
        let (simulator, mut session) = started(&setup, tls.clone(), called).await;
        let first = active(&mut session).await;
        let before = simulator.connections();

        let (authority, _) = setup.certificates.as_ref().unwrap();
        authority.issue("127.0.0.1").write(&setup.folder, "gateway");
        take(&tls);
        // Changed while the connection is rebuilt, or just before.
        assert!(simulator.set(&point("real1"), Number::Real(7.0)));

        let mut failures = Vec::new();
        next(&mut session, |event| match event {
            Event::State(State::Disconnected) => Some(()),
            Event::Failed(reason) => {
                failures.push(reason);
                None
            }
            _ => None,
        })
        .await;
        assert_eq!(failures, [""; 0], "the old connection was ended in order");
        let updates = active(&mut session).await;
        // Every point, with what the partner holds and as good as it was.
        for name in ["real0", "real1", "real2", "switch0", "switch1"] {
            let told = updates.iter().rfind(|u| u.point == point(name));
            let told = &told.unwrap_or_else(|| panic!("{name}")).data;
            let first = first.iter().rfind(|u| u.point == point(name)).unwrap();
            let value = match name {
                "real1" => Number::Real(7.0),
                _ => first.data.value,
            };
            assert_eq!(told.value, value, "{name} {called}");
            assert_eq!(told.flags, first.data.flags, "{name} {called}");
        }
        assert_eq!(simulator.connections(), before + 1);

        // Once, not again and again.
        let again = next(&mut session, |event| {
            (event == Event::State(State::Disconnected)).then_some(())
        });
        assert!(timeout(Duration::from_secs(1), again).await.is_err());
    }
}

#[tokio::test]
async fn a_certificate_revoked_while_connected_ends_the_connection_for_good() {
    for called in [false, true] {
        let setup = invented(&format!("revoked-{called}"));
        let (authority, partner) = setup.certificates.as_ref().unwrap();
        let list = setup.folder.join("list.pem");
        std::fs::write(&list, authority.revocations(&[], 2200)).unwrap();
        let material = Material {
            crl: Some(list.clone()),
            ..setup.material("gateway")
        };
        let tls = Tls::load(material, LIMIT).unwrap();
        let (_simulator, mut session) = started(&setup, tls.clone(), called).await;
        active(&mut session).await;

        std::fs::write(&list, authority.revocations(&[partner], 2200)).unwrap();
        take(&tls);
        let reason = next(&mut session, |event| match event {
            Event::Failed(reason) => Some(reason),
            Event::State(State::Active) => panic!("taken again"),
            _ => None,
        })
        .await;
        assert!(reason.contains("Revoked"), "{reason}");
        // Nothing gets in from then on.
        let again = next(&mut session, |event| {
            (event == Event::State(State::Active)).then_some(())
        });
        assert!(timeout(Duration::from_secs(1), again).await.is_err());
    }
}
