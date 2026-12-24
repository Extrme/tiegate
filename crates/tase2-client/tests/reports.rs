//! Reports of the partner as they reach the reader of a session.

mod peer;

use std::time::Duration;

use peer::{DOMAIN, Peer, points, settings};
use tase2_client::point::Number;
use tase2_client::reports::{Cause, Update};
use tase2_client::session::{Event, Session, State, start};
use tase2_mms::data::{Data, Float};
use tase2_mms::report::InformationReport;
use tase2_mms::variable::{DataAccessError, ObjectName, Variables};
use tokio::time::{Instant, sleep, timeout};

async fn next(session: &mut Session) -> Event {
    let event = timeout(Duration::from_secs(3600), session.events.recv()).await;
    event.expect("an event in time").expect("a running session")
}

async fn active(peer: &Peer) -> Session {
    let mut session = start(peer.clone(), settings());
    loop {
        match next(&mut session).await {
            Event::State(State::Active) => return session,
            Event::Failed(reason) => panic!("{reason}"),
            _ => {}
        }
    }
}

async fn updates(session: &mut Session) -> Vec<Update> {
    loop {
        match next(session).await {
            Event::Updates(updates) => return updates,
            Event::Failed(reason) => panic!("{reason}"),
            _ => {}
        }
    }
}

fn set() -> Variables {
    Variables::List(ObjectName::domain(DOMAIN, "TieGate_1"))
}

fn report(values: [f32; 3]) -> InformationReport {
    InformationReport {
        variables: set(),
        results: values.map(|v| Ok(Data::Float(Float::Single(v)))).to_vec(),
    }
}

fn brief(updates: &[Update]) -> Vec<(ObjectName, Number, Cause)> {
    let brief = |u: &Update| (u.point.clone(), u.data.value, u.cause);
    updates.iter().map(brief).collect()
}

#[tokio::test(start_paused = true)]
async fn reports_become_updates_of_what_changed() {
    let peer = Peer::default();
    let mut session = active(&peer).await;
    peer.report(report([1.0, 2.0, 3.0]));
    assert_eq!(updates(&mut session).await.len(), 3);
    peer.report(report([1.0, 2.5, 3.0]));
    assert_eq!(
        brief(&updates(&mut session).await),
        [(
            ObjectName::domain(DOMAIN, "second"),
            Number::Real(2.5),
            Cause::Change
        )]
    );
}

#[tokio::test(start_paused = true)]
async fn a_report_that_does_not_fit_is_told_and_the_next_one_taken() {
    let peer = Peer::default();
    let mut session = active(&peer).await;
    let mut wrong = report([1.0, 2.0, 3.0]);
    wrong.results.pop();
    peer.report(wrong);
    loop {
        match next(&mut session).await {
            Event::BadMessage(message) => {
                assert_eq!(message, "2 values for a data set of 3 members");
                break;
            }
            Event::Updates(updates) => panic!("{updates:?}"),
            _ => {}
        }
    }
    peer.report(report([1.0, 2.0, 3.0]));
    assert_eq!(updates(&mut session).await.len(), 3);
}

async fn complaint(session: &mut Session) -> String {
    loop {
        match next(session).await {
            Event::BadMessage(message) => return message,
            Event::Failed(reason) => panic!("{reason}"),
            _ => {}
        }
    }
}

#[tokio::test(start_paused = true)]
async fn values_that_cannot_be_taken_are_told() {
    let peer = Peer::default();
    let mut session = active(&peer).await;
    let mut wrong = report([1.0, 2.0, 3.0]);
    wrong.results[0] = Ok(Data::Boolean(true));
    wrong.results[1] = Err(DataAccessError(10));
    peer.report(wrong);
    assert_eq!(complaint(&mut session).await, "1 values cannot be read");
    assert_eq!(
        complaint(&mut session).await,
        "1 points came without a value"
    );
    assert_eq!(updates(&mut session).await.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_report_that_cannot_be_decoded_is_told_at_once_as_lost() {
    let peer = Peer::default();
    let mut session = active(&peer).await;
    peer.report(report([1.0, 2.0, 3.0]));
    assert_eq!(updates(&mut session).await.len(), 3);
    // Two names and one value.
    peer.report(InformationReport {
        variables: Variables::Each(points()[..2].to_vec()),
        results: vec![Ok(Data::Float(Float::Single(1.0)))],
    });
    let waited = Instant::now();
    loop {
        match next(&mut session).await {
            Event::Lost(1) => break,
            event => assert!(!matches!(event, Event::Failed(_)), "{event:?}"),
        }
    }
    assert!(waited.elapsed() <= Duration::from_secs(2));
    // What may have changed unseen is told again.
    peer.report(report([1.0, 2.0, 3.0]));
    assert_eq!(updates(&mut session).await.len(), 3);
}

#[tokio::test(start_paused = true)]
async fn a_slow_reader_that_goes_away_leaves_nothing_sending() {
    let peer = Peer::default();
    let session = active(&peer).await;
    // More updates than may wait for the reader.
    for n in 0..100_u8 {
        peer.report(report([f32::from(n); 3]));
    }
    sleep(Duration::from_secs(1)).await;
    let Session { events, task, .. } = session;
    drop(events);
    task.await.unwrap();
    assert_eq!(peer.holds.lock().unwrap().sending(), Vec::<String>::new());
}

#[tokio::test(start_paused = true)]
async fn what_arrived_before_the_connection_ended_still_counts() {
    let peer = Peer::default();
    let mut session = active(&peer).await;
    // The reports are on their way when the partner is gone.
    for n in 0..5_u8 {
        peer.report(report([f32::from(n); 3]));
    }
    peer.hang_up();
    let mut taken = 0;
    loop {
        match next(&mut session).await {
            Event::Updates(updates) => taken += updates.len(),
            Event::State(State::Disconnected) => break,
            _ => {}
        }
    }
    assert_eq!(taken, 15);
}
