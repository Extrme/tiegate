//! Reports of the partner as they reach the reader of a session.

mod peer;

use std::collections::HashMap;
use std::time::Duration;

use peer::{DOMAIN, Peer, points, settings};
use tase2_ber::BitString;
use tase2_client::point::{Number, PointKind};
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

/// The last value of each point that was told before the session was active.
async fn synchronised(session: &mut Session) -> HashMap<ObjectName, Number> {
    let mut values = HashMap::new();
    loop {
        match next(session).await {
            Event::Updates(updates) => {
                values.extend(updates.iter().map(|u| (u.point.clone(), u.data.value)));
            }
            Event::State(State::Active) => return values,
            Event::Failed(reason) => panic!("{reason}"),
            _ => {}
        }
    }
}

fn each(point: &ObjectName, value: Data) -> InformationReport {
    InformationReport {
        variables: Variables::Each(vec![point.clone()]),
        results: vec![Ok(value)],
    }
}

fn float(value: f32) -> Data {
    Data::Float(Float::Single(value))
}

#[tokio::test(start_paused = true)]
async fn a_report_that_comes_during_the_read_wins_over_its_answer() {
    let peer = Peer::default();
    let [first, second, third] = points().try_into().unwrap();
    peer.change(|holds| {
        for point in [&first, &second, &third] {
            holds.variables.insert(point.clone(), float(1.0));
        }
        // It changes while the read is on its way, and the answer is older.
        holds.before_answer = vec![each(&second, float(2.0))];
    });
    let mut session = start(peer.clone(), settings());
    let values = synchronised(&mut session).await;
    let expected = HashMap::from([
        (first, Number::Real(1.0)),
        (second, Number::Real(2.0)),
        (third, Number::Real(1.0)),
    ]);
    assert_eq!(values, expected);
}

#[tokio::test(start_paused = true)]
async fn a_report_from_before_a_read_does_not_hold_back_its_newer_answer() {
    // It comes while the data set ahead of its own is read, or right after.
    for during in [true, false] {
        let peer = Peer::default();
        let [first, second, third] = points().try_into().unwrap();
        let state = |byte| Data::BitString(BitString::from_byte(byte));
        peer.change(|holds| {
            holds.variables.insert(first.clone(), float(1.0));
            holds.variables.insert(second.clone(), float(1.0));
            holds.variables.insert(third.clone(), state(0b1000_0000));
            let older = vec![each(&third, state(0b0100_0000))];
            match during {
                true => holds.before_answer = older,
                false => holds.after_answer = older,
            }
        });
        let mut settings = settings();
        // State points have a data set of their own, read second.
        settings.points[2].kind = PointKind::State;
        let mut session = start(peer.clone(), settings);
        let values = synchronised(&mut session).await;
        assert_eq!(values[&third], Number::State(2), "during: {during}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_report_from_before_the_first_read_does_not_hold_back_its_answer() {
    let peer = Peer::default();
    let [_, second, _] = points().try_into().unwrap();
    peer.change(|holds| {
        holds.variables.insert(second.clone(), float(2.0));
        // The transfer set reports before the data set is read.
        holds.after_write = vec![each(&second, float(1.0))];
    });
    let mut session = start(peer.clone(), settings());
    let values = synchronised(&mut session).await;
    assert_eq!(values[&second], Number::Real(2.0));
}

#[tokio::test(start_paused = true)]
async fn a_read_that_fails_ends_the_attempt_and_loses_no_report() {
    let peer = Peer::default();
    let [_, second, _] = points().try_into().unwrap();
    peer.change(|holds| {
        holds.refuses_list_reads = true;
        holds.before_answer = vec![each(&second, float(2.0))];
    });
    let mut session = start(peer.clone(), settings());
    let mut told = Vec::new();
    let reason = loop {
        match next(&mut session).await {
            Event::Updates(updates) => told.extend(brief(&updates)),
            Event::State(State::Active) => panic!("active without its values"),
            Event::Failed(reason) => break reason,
            _ => {}
        }
    };
    assert!(
        reason.starts_with("the data set TestDomain/TieGate_1 was not read"),
        "{reason}"
    );
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(peer.holds.lock().unwrap().sending(), Vec::<String>::new());
}

/// Two names and one value: nothing that can be decoded.
fn garbled() -> InformationReport {
    InformationReport {
        variables: Variables::Each(points()[..2].to_vec()),
        results: vec![Ok(float(1.0))],
    }
}

/// Everything told until the attempt has failed or the session is active.
async fn outcome(session: &mut Session) -> Vec<Event> {
    let mut told = Vec::new();
    loop {
        let event = next(session).await;
        let done = matches!(event, Event::State(State::Active | State::Disconnected));
        told.push(event);
        if done {
            return told;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_report_lost_during_the_read_has_it_read_again() {
    let peer = Peer::default();
    let [_, second, _] = points().try_into().unwrap();
    peer.change(|holds| {
        holds.variables.insert(second.clone(), float(1.0));
        // It changes, and the report that says so cannot be read.
        holds.before_answer = vec![garbled()];
        holds.after_read = vec![(second.clone(), float(2.0))];
    });
    let mut session = start(peer.clone(), settings());
    let told = outcome(&mut session).await;
    assert!(told.contains(&Event::State(State::Sync)), "{told:?}");
    assert!(told.contains(&Event::Lost(1)), "{told:?}");
    assert_eq!(told.last(), Some(&Event::State(State::Active)), "{told:?}");
    let last = told.iter().rev().find_map(|event| match event {
        Event::Updates(updates) => updates.iter().rev().find(|u| u.point == second),
        _ => None,
    });
    assert_eq!(last.map(|u| u.data.value), Some(Number::Real(2.0)));
}

#[tokio::test(start_paused = true)]
async fn what_is_lost_or_told_while_an_attempt_fails_is_not_dropped() {
    let peer = Peer::default();
    let [_, second, _] = points().try_into().unwrap();
    peer.change(|holds| {
        holds.refuses_list_reads = true;
        holds.before_answer = vec![garbled()];
        holds.before_stop = vec![each(&second, float(2.0))];
    });
    let mut session = start(peer.clone(), settings());
    let told = outcome(&mut session).await;
    assert!(told.contains(&Event::Lost(1)), "{told:?}");
    let updates = told.iter().filter_map(|event| match event {
        Event::Updates(updates) => Some(brief(updates)),
        _ => None,
    });
    assert_eq!(updates.flatten().count(), 1, "{told:?}");
}

#[tokio::test(start_paused = true)]
async fn a_read_that_is_never_answered_ends_with_the_setup_time() {
    let peer = Peer::default();
    peer.change(|holds| holds.ignores_list_reads = true);
    let mut settings = settings();
    settings.setup_timeout = Duration::from_secs(5);
    let mut session = start(peer.clone(), settings);
    let reason = loop {
        if let Event::Failed(reason) = next(&mut session).await {
            break reason;
        }
    };
    assert!(reason.contains("did not end in time"), "{reason}");

    // Nobody reads any more while a read is waited for.
    let peer = Peer::default();
    peer.change(|holds| holds.ignores_list_reads = true);
    let mut session = start(peer.clone(), self::settings());
    while next(&mut session).await != Event::State(State::Sync) {}
    let Session { events, task, .. } = session;
    drop(events);
    task.await.unwrap();
    assert_eq!(peer.holds.lock().unwrap().sending(), Vec::<String>::new());
}

#[tokio::test(start_paused = true)]
async fn a_reader_that_is_slow_is_not_taken_for_a_slow_partner() {
    let peer = Peer::default();
    peer.change(|holds| {
        // More complaints than the reader has room for.
        let unknown = InformationReport {
            variables: Variables::List(ObjectName::domain(DOMAIN, "Other")),
            results: vec![Ok(float(1.0))],
        };
        holds.before_answer = vec![unknown; 100];
    });
    let mut settings = settings();
    // A second data set, asked for only after the reader is back.
    settings.points[2].kind = PointKind::State;
    let waited = settings.setup_timeout * 2;
    let mut session = start(peer.clone(), settings);
    while next(&mut session).await != Event::State(State::Sync) {}
    sleep(waited).await;
    let told = outcome(&mut session).await;
    assert_eq!(told.last(), Some(&Event::State(State::Active)), "{told:?}");
}

#[tokio::test(start_paused = true)]
async fn a_value_that_cannot_be_read_still_outdates_the_answer() {
    let peer = Peer::default();
    let [_, second, _] = points().try_into().unwrap();
    peer.change(|holds| {
        holds.variables.insert(second.clone(), float(1.0));
        holds.before_answer = vec![each(&second, Data::Boolean(true))];
    });
    let mut session = start(peer.clone(), settings());
    let values = synchronised(&mut session).await;
    assert_eq!(values.get(&second), None);
}

/// What is told next about the values.
async fn word(session: &mut Session) -> Event {
    loop {
        match next(session).await {
            event @ (Event::Updates(_) | Event::NoValue(_)) => return event,
            Event::Failed(reason) => panic!("{reason}"),
            _ => {}
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_point_the_partner_gives_no_value_for_is_told() {
    let peer = Peer::default();
    let [first, second, third] = points().try_into().unwrap();
    peer.change(|holds| {
        for point in [&first, &second, &third] {
            holds.variables.insert(point.clone(), float(1.0));
        }
    });
    let mut session = active(&peer).await;
    let refused = |point: &ObjectName| InformationReport {
        variables: Variables::Each(vec![point.clone()]),
        results: vec![Err(DataAccessError(10))],
    };
    // In a report of a whole data set it may mean that nothing changed.
    let mut whole = report([1.0, 2.0, 1.0]);
    whole.results[0] = Err(DataAccessError(10));
    peer.report(whole);
    assert!(matches!(word(&mut session).await, Event::Updates(u) if u.len() == 1));

    peer.report(refused(&second));
    assert_eq!(
        word(&mut session).await,
        Event::NoValue(vec![second.clone()])
    );
    peer.report(each(&third, Data::Boolean(true)));
    assert_eq!(word(&mut session).await, Event::NoValue(vec![third]));
    // The next value is told, also the same as the last one.
    peer.report(each(&second, float(2.0)));
    assert!(matches!(word(&mut session).await, Event::Updates(u) if u.len() == 1));
}

#[tokio::test(start_paused = true)]
async fn a_read_without_a_value_is_told_after_what_was_reported_before_it() {
    let peer = Peer::default();
    let [first, second, third] = points().try_into().unwrap();
    peer.change(|holds| {
        holds.variables.insert(first.clone(), float(1.0));
        holds.variables.insert(third.clone(), float(1.0));
        // Sent with the start of the reports, so before anything is read.
        holds.after_write = vec![each(&second, float(5.0))];
    });
    let mut session = start(peer.clone(), settings());
    let told = outcome(&mut session).await;
    // The read after that report has no value: that is the latest word.
    let reported = told.iter().position(|event| {
        matches!(event, Event::Updates(updates) if updates.iter().any(|u| u.point == second))
    });
    let none = told
        .iter()
        .position(|event| *event == Event::NoValue(vec![second.clone()]));
    assert!(reported.is_some() && reported < none, "{told:?}");
    assert!(told.contains(&Event::TableId("table-1".into())), "{told:?}");
    assert!(told.contains(&Event::Reported), "{told:?}");

    // Reported after the read was asked for, the value stands.
    peer.hang_up();
    peer.change(|holds| {
        holds.variables.remove(&second);
        holds.forgets_sets = true;
        holds.after_answer = vec![each(&second, float(6.0))];
    });
    while next(&mut session).await != Event::State(State::Disconnected) {}
    let told = outcome(&mut session).await;
    let last = told.iter().rev().find(|event| match event {
        Event::Updates(updates) => updates.iter().any(|u| u.point == second),
        Event::NoValue(points) => points.contains(&second),
        _ => false,
    });
    assert!(matches!(last, Some(Event::Updates(_))), "{told:?}");
}

#[tokio::test(start_paused = true)]
async fn nothing_waits_for_the_goodbye_to_a_partner_that_failed_to_be_read() {
    let peer = Peer::default();
    peer.change(|holds| {
        holds.ignores_list_reads = true;
        holds.ignores_conclude = true;
    });
    let mut settings = settings();
    settings.setup_timeout = Duration::from_secs(5);
    let began = Instant::now();
    let mut session = start(peer.clone(), settings);
    while !matches!(next(&mut session).await, Event::Failed(_)) {}
    assert!(
        began.elapsed() < Duration::from_secs(6),
        "{:?}",
        began.elapsed()
    );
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
