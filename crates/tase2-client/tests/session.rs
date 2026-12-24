//! Connecting, checking the partner and the lock. The clock is paused, so tests
//! do not wait.

mod peer;

use std::time::Duration;

use peer::{DOMAIN, Peer, TABLE, settings, version};
use tase2_client::check::{Checked, Refusal};
use tase2_client::session::{Event, Session, State, start};
use tase2_mms::ServiceError;
use tase2_mms::data::Data;
use tase2_mms::variable::ObjectName;
use tokio::time::{Instant, sleep, timeout};

const HOUR: Duration = Duration::from_secs(3600);

async fn next(session: &mut Session) -> Event {
    let event = timeout(HOUR, session.events.recv()).await;
    event.expect("an event in time").expect("a running session")
}

/// The events up to and including `last`.
async fn until(session: &mut Session, last: &Event) -> Vec<Event> {
    let mut events = Vec::new();
    loop {
        events.push(next(session).await);
        if events.last() == Some(last) {
            return events;
        }
    }
}

/// The events of the next hour.
async fn an_hour_of(session: &mut Session) -> Vec<Event> {
    let mut events = Vec::new();
    let _ = timeout(HOUR, async {
        while let Some(event) = session.events.recv().await {
            events.push(event);
        }
    })
    .await;
    events
}

async fn checked(session: &mut Session) -> Checked {
    loop {
        match next(session).await {
            Event::Checked(checked) => return checked,
            Event::Alarm(refusal) => panic!("{refusal}"),
            Event::Failed(reason) => panic!("{reason}"),
            Event::State(_) | Event::DataSets(_) | Event::TableId(_) => {}
            event => panic!("{event:?}"),
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_partner_that_is_the_expected_one_is_connected() {
    let peer = Peer::default();
    let mut session = start(peer.clone(), settings());
    let found = checked(&mut session).await;
    assert_eq!(found.table_id, TABLE);
    assert!(found.missing.is_empty(), "{:?}", found.missing);
    assert!(found.missing_blocks().is_empty());
    until(&mut session, &Event::State(State::Active)).await;
    assert_eq!(an_hour_of(&mut session).await, []);
    assert_eq!(peer.connections(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_wrong_table_id_leads_to_one_attempt_and_one_alarm() {
    let peer = Peer::default();
    peer.change(|holds| {
        let at = ObjectName::domain(DOMAIN, "Bilateral_Table_ID");
        holds
            .variables
            .insert(at, Data::VisibleString("table-2".into()));
    });
    let mut session = start(peer.clone(), settings());
    let events = an_hour_of(&mut session).await;
    let alarm = Event::Alarm(Refusal::WrongTable {
        found: "table-2".into(),
    });
    assert_eq!(
        events,
        [
            Event::State(State::Connecting),
            Event::State(State::CheckingTable),
            Event::State(State::Locked),
            alarm,
        ]
    );
    let seen = peer.seen.lock().unwrap();
    assert_eq!((seen.connections, seen.concluded), (1, 1));
    // Nothing more was asked of the wrong partner.
    assert_eq!(seen.reads.len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_wrong_partner_that_does_not_say_goodbye_is_locked_too() {
    let peer = Peer::default();
    peer.change(|holds| {
        let at = ObjectName::domain(DOMAIN, "Bilateral_Table_ID");
        holds
            .variables
            .insert(at, Data::VisibleString("table-2".into()));
        holds.ignores_conclude = true;
    });
    let mut session = start(peer.clone(), settings());
    let events = an_hour_of(&mut session).await;
    let alarms = events.iter().filter(|e| matches!(e, Event::Alarm(_)));
    assert_eq!(alarms.count(), 1, "{events:?}");
    assert_eq!(events.len(), 4, "{events:?}");
    assert_eq!(peer.connections(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_release_before_the_lock_is_told_does_not_open_it() {
    let peer = Peer::default();
    peer.change(|holds| {
        holds
            .variables
            .remove(&ObjectName::domain(DOMAIN, "Bilateral_Table_ID"));
    });
    let mut session = start(peer.clone(), settings());
    // Nobody reads, until there is hardly any room for events left.
    sleep(Duration::from_secs(600)).await;
    let attempts = peer.connections();
    peer.change(|holds| {
        let at = ObjectName::domain(DOMAIN, "Bilateral_Table_ID");
        holds
            .variables
            .insert(at, Data::VisibleString("table-2".into()));
    });
    // Read just enough for the next attempt to run into the lock.
    while peer.connections() == attempts {
        next(&mut session).await;
        sleep(Duration::from_secs(10)).await;
    }
    session.release();
    let events = an_hour_of(&mut session).await;
    let alarms = events.iter().filter(|e| matches!(e, Event::Alarm(_)));
    assert_eq!(alarms.count(), 1, "{events:?}");
    assert_eq!(peer.connections(), attempts + 1);
}

#[tokio::test(start_paused = true)]
async fn a_wrong_version_locks_until_a_person_releases_it() {
    let peer = Peer::default();
    let at = ObjectName::Vmd("TASE2_Version".into());
    let other = at.clone();
    peer.change(|holds| {
        holds.variables.insert(other, version(1996, 8));
    });
    let mut session = start(peer.clone(), settings());
    // A release before there is a lock must not open the one to come.
    session.release();
    let alarm = Event::Alarm(Refusal::WrongVersion {
        major: 1996,
        minor: 8,
    });
    until(&mut session, &alarm).await;
    assert_eq!(an_hour_of(&mut session).await, []);
    assert_eq!(peer.connections(), 1);

    peer.change(|holds| {
        holds.variables.insert(at, version(2000, 8));
    });
    session.release();
    checked(&mut session).await;
    assert_eq!(peer.connections(), 2);
}

#[tokio::test(start_paused = true)]
async fn missing_points_are_named_and_the_others_used() {
    let peer = Peer::default();
    peer.change(|holds| {
        holds
            .lists
            .insert(Some(DOMAIN.into()), vec!["second".into()]);
        holds.lists.remove(&None);
    });
    let mut session = start(peer, settings());
    let found = checked(&mut session).await;
    assert_eq!(
        found.missing,
        [
            ObjectName::domain(DOMAIN, "first"),
            ObjectName::Vmd("serverWide".into()),
        ]
    );
    until(&mut session, &Event::State(State::Active)).await;
}

#[tokio::test(start_paused = true)]
async fn missing_blocks_are_told_and_do_not_lock() {
    let peer = Peer::default();
    peer.change(|holds| {
        let blocks = tase2_ber::BitString::from_byte(0b1000_0000);
        let at = ObjectName::Vmd("Supported_Features".into());
        holds.variables.insert(at, Data::BitString(blocks));
    });
    let mut session = start(peer.clone(), settings());
    assert_eq!(checked(&mut session).await.missing_blocks(), [2]);
    drop(session);

    peer.change(|holds| {
        holds
            .variables
            .remove(&ObjectName::Vmd("Supported_Features".into()));
    });
    let mut session = start(peer, settings());
    let found = checked(&mut session).await;
    assert_eq!((found.features, found.missing_blocks()), (None, vec![]));
}

#[tokio::test(start_paused = true)]
async fn what_cannot_be_read_is_tried_again() {
    let peer = Peer::default();
    peer.change(|holds| {
        holds
            .variables
            .remove(&ObjectName::domain(DOMAIN, "Bilateral_Table_ID"));
    });
    let mut session = start(peer.clone(), settings());
    until(&mut session, &Event::State(State::Disconnected)).await;
    until(&mut session, &Event::State(State::Disconnected)).await;
    assert_eq!(peer.connections(), 2);
    let events = an_hour_of(&mut session).await;
    assert!(!events.iter().any(|event| matches!(event, Event::Alarm(_))));
}

#[tokio::test(start_paused = true)]
async fn a_partner_that_does_not_answer_is_given_up_and_tried_again() {
    let peer = Peer::default();
    peer.change(|holds| holds.silent = true);
    let mut session = start(peer.clone(), settings());
    until(&mut session, &Event::State(State::Disconnected)).await;
    peer.change(|holds| holds.silent = false);
    checked(&mut session).await;
    assert_eq!(peer.connections(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_partner_that_never_says_a_word_is_given_up_after_the_setup_time() {
    let peer = Peer::default();
    peer.change(|holds| holds.mute = true);
    let started = Instant::now();
    let mut session = start(peer, settings());
    until(&mut session, &Event::State(State::Disconnected)).await;
    let waited = started.elapsed();
    assert!(waited >= Duration::from_secs(10), "{waited:?}");
    assert!(waited < Duration::from_secs(11), "{waited:?}");
}

#[tokio::test(start_paused = true)]
async fn names_that_cannot_be_listed_just_now_are_asked_for_again() {
    let peer = Peer::default();
    peer.change(|holds| holds.refuses_names = Some(ServiceError { class: 3, code: 0 }));
    let mut session = start(peer.clone(), settings());
    let events = until(&mut session, &Event::State(State::Disconnected)).await;
    let checked = events.iter().any(|e| matches!(e, Event::Checked(_)));
    assert!(!checked, "{events:?}");
    peer.change(|holds| holds.refuses_names = None);
    assert!(self::checked(&mut session).await.missing.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_partner_that_refuses_to_tell_its_features_is_connected() {
    let peer = Peer::default();
    peer.change(|holds| holds.refuses_features = true);
    let mut session = start(peer.clone(), settings());
    assert_eq!(checked(&mut session).await.features, None);
    assert_eq!(peer.connections(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_lost_connection_is_opened_again() {
    let peer = Peer::default();
    let mut session = start(peer.clone(), settings());
    until(&mut session, &Event::State(State::Active)).await;
    // The next request, a keepalive, ends the association.
    peer.change(|holds| holds.drop_after = Some(0));
    until(&mut session, &Event::State(State::Disconnected)).await;
    peer.change(|holds| holds.drop_after = None);
    checked(&mut session).await;
    assert_eq!(peer.connections(), 2);
}

#[tokio::test(start_paused = true)]
async fn dropping_the_session_concludes_the_association() {
    let peer = Peer::default();
    let mut session = start(peer.clone(), settings());
    until(&mut session, &Event::State(State::Active)).await;
    let Session { events, task, .. } = session;
    drop(events);
    task.await.unwrap();
    sleep(Duration::from_secs(1)).await;
    assert_eq!(peer.seen.lock().unwrap().concluded, 1);
}
