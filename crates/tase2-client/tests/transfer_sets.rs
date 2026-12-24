//! Starting and stopping the transfer sets that send our data sets.

mod peer;

use std::time::Duration;

use peer::{DOMAIN, Peer, enabled, settings};
use tase2_ber::BitString;
use tase2_client::point::PointKind;
use tase2_client::session::{Event, Mapped, Session, Settings, State, start};
use tase2_client::transfer_sets::ReportSettings;
use tase2_mms::data::Data;
use tase2_mms::variable::ObjectName;
use tokio::time::timeout;

async fn next(session: &mut Session) -> Event {
    let event = timeout(Duration::from_secs(3600), session.events.recv()).await;
    event.expect("an event in time").expect("a running session")
}

async fn active(peer: &Peer, settings: Settings) -> Session {
    let mut session = start(peer.clone(), settings);
    loop {
        match next(&mut session).await {
            Event::State(State::Active) => return session,
            Event::Failed(reason) => panic!("{reason}"),
            _ => {}
        }
    }
}

async fn end(session: Session) {
    let Session { events, task, .. } = session;
    drop(events);
    task.await.unwrap();
}

async fn failure(peer: &Peer, settings: Settings) -> String {
    let mut session = start(peer.clone(), settings);
    loop {
        match next(&mut session).await {
            Event::Failed(reason) => return reason,
            Event::State(State::Active) => panic!("set up"),
            _ => {}
        }
    }
}

fn written(peer: &Peer, name: &str) -> Data {
    let holds = peer.holds.lock().unwrap();
    let mut sets = holds.transfer_sets.iter();
    let (_, written) = sets.find(|(set, _)| set == name).unwrap();
    written.clone().unwrap()
}

/// The 13 fields as expected for a data set.
fn fields(data_set: &str, all_changes: bool, status: bool) -> Data {
    let mut conditions = BitString::zeros(5);
    conditions.set(1, true);
    conditions.set(2, true);
    Data::Structure(vec![
        Data::Structure(vec![
            Data::Integer(1),
            Data::VisibleString(DOMAIN.into()),
            Data::VisibleString(data_set.into()),
        ]),
        Data::Integer(0),
        Data::Integer(0),
        Data::Integer(60),
        Data::Integer(1),
        Data::Integer(300),
        Data::BitString(conditions),
        Data::Boolean(false),
        Data::Boolean(false),
        Data::Boolean(true),
        Data::Boolean(all_changes),
        Data::Boolean(status),
        Data::Integer(0),
    ])
}

/// One state point and one measured value.
fn mixed() -> Settings {
    let mut settings = settings();
    settings.points = [("first", PointKind::State), ("second", PointKind::Real)]
        .map(|(item, kind)| Mapped {
            name: ObjectName::domain(DOMAIN, item),
            kind,
        })
        .to_vec();
    settings
}

#[tokio::test(start_paused = true)]
async fn every_data_set_gets_a_transfer_set_with_the_thirteen_fields() {
    let peer = Peer::default();
    let session = active(&peer, mixed()).await;
    // The measured values first, then the state points with every change.
    assert_eq!(
        written(&peer, "Transfers_1"),
        fields("TieGate_1", false, true)
    );
    assert_eq!(
        written(&peer, "Transfers_2"),
        fields("TieGate_2", true, true)
    );
    let holds = peer.holds.lock().unwrap().clone();
    assert_eq!(holds.sending(), ["Transfers_1", "Transfers_2"]);
    let members = |name: &str| holds.data_sets[&(DOMAIN.to_owned(), name.to_owned())].clone();
    assert_eq!(members("TieGate_1"), [ObjectName::domain(DOMAIN, "second")]);
    assert_eq!(members("TieGate_2"), [ObjectName::domain(DOMAIN, "first")]);
    assert_eq!(peer.seen.lock().unwrap().writes, 2);
    end(session).await;
}

#[tokio::test(start_paused = true)]
async fn ending_the_session_stops_them() {
    let peer = Peer::default();
    let session = active(&peer, mixed()).await;
    end(session).await;
    assert_eq!(peer.holds.lock().unwrap().sending(), Vec::<String>::new());
    assert!(!enabled(&written(&peer, "Transfers_2")));
    assert_eq!(
        written(&peer, "Transfers_1"),
        fields("TieGate_1", false, false)
    );
    assert_eq!(peer.seen.lock().unwrap().concluded, 1);
}

#[tokio::test(start_paused = true)]
async fn the_times_are_settings() {
    let peer = Peer::default();
    let mut settings = settings();
    settings.reports = ReportSettings {
        interval: Duration::from_secs(10),
        time_limit: Duration::from_secs(20),
        buffer_time: Duration::from_secs(2),
        integrity: Duration::ZERO,
    };
    let session = active(&peer, settings).await;
    let Data::Structure(fields) = written(&peer, "Transfers_1") else {
        panic!("no structure");
    };
    let seconds = [2, 3, 4, 5].map(|at| fields[at].clone());
    assert_eq!(seconds, [10, 20, 2, 0].map(Data::Integer));
    // An interval is asked for, integrity checks are not.
    let mut conditions = BitString::zeros(5);
    conditions.set(0, true);
    conditions.set(2, true);
    assert_eq!(fields[6], Data::BitString(conditions));
    end(session).await;
}

#[tokio::test(start_paused = true)]
async fn a_partner_without_a_free_transfer_set_fails_the_attempt() {
    let peer = Peer::default();
    peer.change(|holds| holds.transfer_sets.truncate(1));
    let reason = failure(&peer, mixed()).await;
    assert!(reason.contains("no free transfer set"), "{reason}");
    assert_eq!(peer.seen.lock().unwrap().concluded, 1);
}

#[tokio::test(start_paused = true)]
async fn a_refused_write_fails_the_attempt() {
    let peer = Peer::default();
    peer.change(|holds| holds.refuses_writes = true);
    let reason = failure(&peer, settings()).await;
    assert!(reason.contains("Transfers_1: access error 3"), "{reason}");
}
