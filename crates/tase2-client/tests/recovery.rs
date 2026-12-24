//! A session finds its way back by itself, however the connection is set up and
//! wherever it was lost.

mod peer;

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use peer::{Calling, DOMAIN, Peer, points, settings};
use tase2_client::point::{Number, PointKind};
use tase2_client::session::{Backoff, Event, Mapped, Session, State, Transport, start};
use tase2_client::transport::{Dial, Listen};
use tase2_mms::data::{Data, Float};
use tase2_mms::variable::ObjectName;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Instant, sleep, timeout};

async fn next(session: &mut Session) -> Event {
    let event = timeout(Duration::from_secs(3600), session.events.recv()).await;
    event.expect("an event in time").expect("a running session")
}

/// The values told up to the session being active.
async fn until_active(session: &mut Session) -> HashMap<ObjectName, Number> {
    let mut values = HashMap::new();
    loop {
        match next(session).await {
            Event::Updates(updates) => {
                values.extend(updates.iter().map(|u| (u.point.clone(), u.data.value)));
            }
            Event::State(State::Active) => return values,
            _ => {}
        }
    }
}

fn holding(peer: &Peer, value: f32) -> HashMap<ObjectName, Number> {
    peer.change(|holds| {
        for point in points() {
            let value = Data::Float(Float::Single(value));
            holds.variables.insert(point, value);
        }
    });
    let number = Number::Real(value);
    points().into_iter().map(|point| (point, number)).collect()
}

/// A partner that cannot be reached, and when that was tried.
#[derive(Clone, Default)]
struct Unreachable(Arc<Mutex<Vec<Instant>>>);

impl Transport for Unreachable {
    type Stream = DuplexStream;

    async fn open(&mut self) -> io::Result<DuplexStream> {
        self.0.lock().unwrap().push(Instant::now());
        Err(io::ErrorKind::ConnectionRefused.into())
    }
}

#[tokio::test(start_paused = true)]
async fn the_wait_doubles_up_to_the_longest_with_a_share_left_to_chance() {
    let transport = Unreachable::default();
    let mut settings = settings();
    settings.backoff = Backoff::default();
    let mut session = start(transport.clone(), settings);
    let mut failed = 0;
    while failed < 10 {
        if let Event::Failed(_) = next(&mut session).await {
            failed += 1;
        }
    }
    let tried = transport.0.lock().unwrap().clone();
    let steps = [1, 2, 4, 8, 16, 32, 60, 60, 60];
    let mut share = Vec::new();
    for (pair, step) in tried.windows(2).zip(steps) {
        let waited = pair[1] - pair[0];
        let step = Duration::from_secs(step);
        // The clock of the tests goes in whole milliseconds.
        let slack = Duration::from_millis(2);
        assert!(waited + slack >= step / 4 * 3, "{waited:?} of {step:?}");
        assert!(waited <= step + slack, "{waited:?} of {step:?}");
        share.push(waited.as_secs_f64() / step.as_secs_f64());
    }
    share.dedup_by(|one, other| (*one - *other).abs() < 0.001);
    assert!(share.len() > 1, "no chance in it: {share:?}");
}

#[tokio::test(start_paused = true)]
async fn after_a_connection_was_active_the_wait_starts_over() {
    let peer = Peer::default();
    peer.change(|holds| holds.refuses_names = Some(tase2_mms::ServiceError { class: 3, code: 0 }));
    let mut settings = settings();
    settings.backoff = Backoff::default();
    let mut session = start(peer.clone(), settings);
    for _ in 0..4 {
        while !matches!(next(&mut session).await, Event::Failed(_)) {}
    }
    peer.change(|holds| holds.refuses_names = None);
    until_active(&mut session).await;
    // Every attempt after the loss fails.
    peer.change(|holds| holds.refuses_names = Some(tase2_mms::ServiceError { class: 3, code: 0 }));
    peer.hang_up();
    while !matches!(next(&mut session).await, Event::State(State::Disconnected)) {}
    let lost = Instant::now();
    while !matches!(next(&mut session).await, Event::State(State::Connecting)) {}
    assert!(lost.elapsed() <= Duration::from_millis(1002));
    // And grows again from there.
    failures(&mut session, 3).await;
    let failed = Instant::now();
    while !matches!(next(&mut session).await, Event::State(State::Connecting)) {}
    assert!(failed.elapsed() >= Duration::from_millis(2998));
}

/// Passes over `count` failed attempts.
async fn failures(session: &mut Session, count: usize) {
    for _ in 0..count {
        while !matches!(next(session).await, Event::Failed(_)) {}
    }
}

#[tokio::test(start_paused = true)]
async fn a_partner_that_does_not_answer_while_connecting_is_tried_again() {
    let peer = Peer::default();
    let now = holding(&peer, 1.0);
    peer.change(|holds| holds.mute = true);
    let mut session = start(peer.clone(), settings());
    assert_eq!(next(&mut session).await, Event::State(State::Connecting));
    assert!(matches!(next(&mut session).await, Event::Failed(_)));
    peer.change(|holds| holds.mute = false);
    assert_eq!(until_active(&mut session).await, now);
}

#[tokio::test(start_paused = true)]
async fn lost_after_any_request_it_comes_back_with_the_values_of_now() {
    let mut reached = false;
    let mut lost_in = Vec::new();
    let mut after = 0;
    while !reached {
        let peer = Peer::default();
        holding(&peer, 1.0);
        peer.change(|holds| {
            holds.forgets_sets = true;
            holds.drop_after = Some(after);
        });
        let mut session = start(peer.clone(), settings());
        let mut state = State::Disconnected;
        loop {
            match next(&mut session).await {
                Event::State(State::Active) => {
                    // Every request has been answered: nothing left to lose.
                    reached = true;
                    break;
                }
                Event::State(State::Disconnected) => break,
                Event::State(other) => state = other,
                _ => {}
            }
        }
        if !reached {
            lost_in.push(state);
        }
        let now = holding(&peer, 2.0);
        peer.change(|holds| holds.drop_after = None);
        if reached {
            peer.hang_up();
        }
        assert_eq!(until_active(&mut session).await, now, "after {after}");
        after += 1;
    }
    for state in [State::CheckingTable, State::TransferSets, State::Sync] {
        assert!(lost_in.contains(&state), "never lost in {state:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_partner_that_calls_is_waited_for_and_read_like_any_other() {
    let peer = Peer::default();
    let now = holding(&peer, 3.0);
    peer.change(|holds| holds.forgets_sets = true);
    let mut settings = settings();
    settings.backoff = Backoff::default();
    let mut session = start(Calling(peer.clone()), settings);
    assert_eq!(until_active(&mut session).await, now);
    // However often it is lost, the next call is taken soon.
    for _ in 0..3 {
        peer.hang_up();
        while !matches!(next(&mut session).await, Event::State(State::Disconnected)) {}
        let lost = Instant::now();
        assert_eq!(until_active(&mut session).await, now);
        assert!(lost.elapsed() <= Duration::from_secs(2));
    }
    assert_eq!(peer.connections(), 4);
}

async fn listening() -> (Listen, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    (Listen::new(listener, None), address)
}

/// A call that says something.
async fn call(address: &str) -> TcpStream {
    let mut caller = TcpStream::connect(address).await.unwrap();
    caller.write_all(b"?").await.unwrap();
    caller
}

/// Long enough for what was sent over the loopback to have arrived.
async fn settle() {
    sleep(Duration::from_millis(100)).await;
}

/// The message size the client offers holds also when it is called.
#[tokio::test(start_paused = true)]
async fn a_partner_that_calls_is_given_large_data_sets() {
    let peer = Peer::default();
    let names: Vec<String> = (0..200).map(|n| format!("point{n}")).collect();
    let mut settings = settings();
    settings.points = names
        .iter()
        .map(|name| Mapped {
            name: ObjectName::domain(DOMAIN, name),
            kind: PointKind::Real,
        })
        .collect();
    peer.change(|holds| {
        holds.lists.insert(Some(DOMAIN.to_owned()), names);
    });
    let mut session = start(Calling(peer.clone()), settings);
    loop {
        match next(&mut session).await {
            Event::DataSets(sets) => {
                assert_eq!(sets.len(), 1);
                break;
            }
            Event::Failed(reason) => panic!("{reason}"),
            _ => {}
        }
    }
}

/// Sockets, not the paused clock.
#[tokio::test]
async fn dialled_and_called_over_tcp() {
    let (mut listening, address) = listening().await;
    let mut dialling = Dial {
        address,
        timeout: Duration::from_secs(5),
        tls: None,
    };
    let mut dialled = dialling.open().await.unwrap();
    dialled.write_all(b"?").await.unwrap();
    let mut called = listening.open().await.unwrap();
    let (ours, theirs) = (dialled.tcp().local_addr(), called.tcp().peer_addr());
    assert_eq!(ours.unwrap(), theirs.unwrap());
    // What it said is still to be read.
    let mut first = [0];
    called.read_exact(&mut first).await.unwrap();
    assert_eq!(&first, b"?");
    assert!(!dialling.called_by_partner());
    assert!(listening.called_by_partner());
}

#[tokio::test]
async fn silent_and_abandoned_calls_are_not_in_the_way() {
    let (mut listening, address) = listening().await;
    for _ in 0..3 {
        drop(call(&address).await);
        settle().await;
    }
    let mut silent = Vec::new();
    // More than the listener keeps waiting.
    for _ in 0..100 {
        silent.push(TcpStream::connect(&address).await.unwrap());
    }
    let caller = call(&address).await;
    settle().await;
    let taken = listening.open().await.unwrap();
    let (theirs, ours) = (taken.tcp().peer_addr(), caller.local_addr());
    assert_eq!(theirs.unwrap(), ours.unwrap());
    // Nothing else is waiting.
    let more = timeout(Duration::from_millis(200), listening.open()).await;
    assert!(more.is_err());
    // Those that made way were hung up.
    let mut nothing = [0];
    let gone = timeout(Duration::from_secs(5), silent[0].read(&mut nothing)).await;
    assert!(!matches!(gone.expect("hung up"), Ok(1..)));
}

#[tokio::test]
async fn a_partner_that_calls_over_tcp_gets_through_strangers() {
    let peer = Peer::default();
    let now = holding(&peer, 4.0);
    let (listening, address) = listening().await;
    let mut settings = settings();
    settings.backoff = Backoff {
        first: Duration::from_millis(10),
        longest: Duration::from_millis(10),
    };
    let mut session = start(listening, settings);
    let _silent = TcpStream::connect(&address).await.unwrap();
    drop(call(&address).await);
    settle().await;
    let partner = peer.clone();
    tokio::spawn(async move {
        let mut stream = TcpStream::connect(&address).await.unwrap();
        let mut behind = partner.call();
        let _ = tokio::io::copy_bidirectional(&mut stream, &mut behind).await;
    });
    let limit = Duration::from_secs(5);
    let values = timeout(limit, until_active(&mut session)).await;
    assert_eq!(values.expect("active in time"), now);
}

#[tokio::test(start_paused = true)]
async fn a_partner_that_calls_and_fails_is_not_waited_for_ever_longer() {
    let peer = Peer::default();
    peer.change(|holds| holds.refuses_names = Some(tase2_mms::ServiceError { class: 3, code: 0 }));
    let mut settings = settings();
    settings.backoff = Backoff::default();
    let mut session = start(Calling(peer.clone()), settings);
    for _ in 0..5 {
        while !matches!(next(&mut session).await, Event::Failed(_)) {}
        let failed = Instant::now();
        while !matches!(next(&mut session).await, Event::State(State::Connecting)) {}
        assert!(failed.elapsed() <= Duration::from_millis(1002));
    }
}
