//! What the client does when the partner or the line fails: one test for each
//! fault the simulator can inject. All names and values are invented.

mod common;

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use common::{LIMIT, Setup, active, next, point, points, setup};
use gw_core::feed::Feed;
use gw_core::image::{Availability, PointState, ProcessImage, Subscription};
use gw_core::point::{State as Switch, Value};
use gw_core::status::PartnerStatus;
use tase2_client::point::Number;
use tase2_client::session::{Event, Session, Settings, State};
use tase2_sim::{Faults, Simulator};
use tokio::time::{Instant, timeout};

/// The values the list has: all are told again after every connection.
const POINTS: usize = 5;

fn invented(test: &str) -> Setup {
    let mut list = points("real", 3, "real");
    list.extend(points("switch", 2, "state"));
    let more = "connect = \"127.0.0.1:102\"\n[partner.reports]\nbuffer_time_s = 0\n";
    setup(test, more, &list)
}

/// As [`hasty`], but with a keepalive that does not fire within the test, so
/// that only the request timeout can find a missing answer.
fn patient(setup: &Setup) -> Settings {
    let mut settings = hasty(setup);
    settings.options.keepalive = Duration::from_secs(30);
    settings
}

/// Waits that are short, so that the faults are quick to show.
fn hasty(setup: &Setup) -> Settings {
    let mut settings = setup.settings();
    settings.backoff.first = Duration::from_millis(20);
    settings.backoff.longest = Duration::from_millis(20);
    settings.options.request_timeout = Duration::from_millis(500);
    settings.options.keepalive = Duration::from_millis(500);
    settings.setup_timeout = Duration::from_secs(5);
    settings
}

async fn started(setup: &Setup) -> (Simulator, Session) {
    let simulator = setup.simulator();
    let address = simulator.listen("127.0.0.1:0").await.unwrap();
    (simulator, setup.dial(address, hasty(setup)))
}

/// The reason of a failure, which is never a panic in the client.
fn sane(reason: String) -> String {
    assert!(!reason.contains("panic"), "{reason}");
    reason
}

async fn failed(session: &mut Session) -> String {
    next(session, |event| match event {
        Event::Failed(reason) => Some(sane(reason)),
        _ => None,
    })
    .await
}

/// After a fault is taken away: active again, with every value read anew, also
/// one that has changed in the meantime.
async fn recovered(simulator: &Simulator, session: &mut Session) {
    static CHANGES: AtomicU32 = AtomicU32::new(1);
    let changed = Number::Real(CHANGES.fetch_add(1, Ordering::Relaxed) as f32);
    assert!(simulator.set(&point("real2"), changed));
    simulator.set_faults(Faults::default());
    let mut told = HashSet::new();
    let (mut active, mut arrived) = (false, false);
    next(session, |event| {
        match event {
            Event::Updates(updates) => {
                for update in updates {
                    arrived |= update.data.value == changed;
                    told.insert(update.point);
                }
            }
            // Attempts that had begun before the fault was gone may still fail.
            Event::State(State::Disconnected) => {
                told.clear();
                (active, arrived) = (false, false);
            }
            Event::State(State::Active) => active = true,
            Event::Failed(reason) => drop(sane(reason)),
            _ => {}
        }
        // The change may still be on its way as a report.
        (active && arrived).then_some(())
    })
    .await;
    assert_eq!(told.len(), POINTS);
}

/// Cuts the connection and injects `fault(n)` for n = 0, 1, … until the
/// client gets through despite it, so that every step of the way has failed
/// once. Gives the states in which it failed, with the reasons.
async fn at_every_request(
    simulator: &Simulator,
    session: &mut Session,
    fault: impl Fn(usize) -> Faults,
) -> Vec<(State, String)> {
    let mut failed_in = Vec::new();
    for requests in 0.. {
        assert!(requests < 100, "the client never gets through");
        simulator.set_faults(fault(requests));
        simulator.cut();
        failed(session).await;
        let mut reached = State::Connecting;
        let through = next(session, |event| match event {
            Event::State(State::Disconnected) => None,
            Event::State(State::Active) => Some(None),
            Event::State(state) => {
                reached = state;
                None
            }
            Event::Failed(reason) => Some(Some(sane(reason))),
            _ => None,
        })
        .await;
        let Some(reason) = through else {
            break;
        };
        failed_in.push((reached, reason));
        recovered(simulator, session).await;
    }
    failed_in
}

fn assert_every_step(failed_in: &[(State, String)]) {
    for state in [State::CheckingTable, State::TransferSets, State::Sync] {
        let failed = failed_in.iter().any(|(reached, _)| *reached == state);
        assert!(failed, "{state:?}: {failed_in:?}");
    }
}

/// What the client says when the request timeout has ended the wait.
fn assert_timed_out(reason: &str) {
    assert!(reason.contains("no answer in time"), "{reason}");
}

#[tokio::test]
async fn a_disconnect_in_any_state_is_followed_by_a_new_synchronised_connection() {
    let setup = invented("cut");
    let (simulator, mut session) = started(&setup).await;
    active(&mut session).await;

    // While connecting: no connection gets an association.
    simulator.set_faults(Faults {
        refuse: true,
        ..Faults::default()
    });
    simulator.cut();
    failed(&mut session).await;
    failed(&mut session).await;
    recovered(&simulator, &mut session).await;

    let failed_in = at_every_request(&simulator, &mut session, |requests| Faults {
        cut_after: Some(requests),
        ..Faults::default()
    })
    .await;
    assert_every_step(&failed_in);

    // While active.
    recovered_after_cut(&simulator, &mut session).await;
}

async fn recovered_after_cut(simulator: &Simulator, session: &mut Session) {
    simulator.set_faults(Faults::default());
    simulator.cut();
    failed(session).await;
    recovered(simulator, session).await;
}

#[tokio::test]
async fn a_missing_answer_runs_into_a_timeout() {
    let setup = invented("silent");
    let simulator = setup.simulator();
    let address = simulator.listen("127.0.0.1:0").await.unwrap();
    let mut session = setup.dial(address, patient(&setup));
    active(&mut session).await;

    let failed_in = at_every_request(&simulator, &mut session, |requests| Faults {
        silent_after: Some(requests),
        ..Faults::default()
    })
    .await;
    assert_every_step(&failed_in);
    for (_, reason) in &failed_in {
        assert_timed_out(reason);
    }
}

/// While active nothing is asked for, so the keepalive has to find it out.
#[tokio::test]
async fn a_partner_that_falls_silent_is_found_by_the_keepalive() {
    let setup = invented("silent-active");
    let (simulator, mut session) = started(&setup).await;
    active(&mut session).await;

    simulator.set_faults(Faults {
        silent_after: Some(0),
        ..Faults::default()
    });
    let asked = Instant::now();
    failed(&mut session).await;
    assert!(asked.elapsed() < Duration::from_secs(5));
    recovered(&simulator, &mut session).await;
}

#[tokio::test]
async fn a_slow_answer_runs_into_a_timeout() {
    let setup = invented("slow");
    let simulator = setup.simulator();
    let address = simulator.listen("127.0.0.1:0").await.unwrap();
    let mut session = setup.dial(address, patient(&setup));
    active(&mut session).await;

    simulator.set_faults(Faults {
        delay: Duration::from_secs(2),
        ..Faults::default()
    });
    simulator.cut();
    failed(&mut session).await;
    // The next attempt is answered too late.
    let asked = Instant::now();
    assert_timed_out(&failed(&mut session).await);
    assert!(asked.elapsed() < Duration::from_secs(2));
    recovered(&simulator, &mut session).await;
}

#[tokio::test]
async fn a_wrong_table_id_locks_the_connection_with_one_alarm() {
    let setup = invented("table-id");
    let (simulator, mut session) = started(&setup).await;
    active(&mut session).await;

    simulator.set_table_id("another");
    simulator.cut();
    let mut alarms = 0;
    next(&mut session, |event| match event {
        Event::Alarm(_) => {
            alarms += 1;
            None
        }
        Event::State(State::Locked) => Some(()),
        _ => None,
    })
    .await;
    let connections = simulator.connections();
    // Many times the backoff: nothing is tried again.
    while let Ok(event) = timeout(Duration::from_millis(500), session.events.recv()).await {
        let event = event.expect("the session runs");
        alarms += usize::from(matches!(event, Event::Alarm(_)));
    }
    assert_eq!(alarms, 1);
    assert_eq!(simulator.connections(), connections);
    assert_eq!(simulator.sending(), 0);
}

#[tokio::test]
async fn damaged_bytes_end_the_connection_cleanly() {
    let setup = invented("damage");
    let (simulator, mut session) = started(&setup).await;
    active(&mut session).await;

    // From the start of the packet on: its frame, the transport header and the
    // session, presentation and MMS headers.
    for from in [0, 4, 5, 6, 7, 9] {
        simulator.damage(from);
        assert!(simulator.set(&point("real0"), Number::Real(from as f32)));
        failed(&mut session).await;
        recovered(&simulator, &mut session).await;
    }

    // Further in, the damage may be found or may only spoil a value; either
    // way the client goes on. A report lost in a cut off packet shows with
    // the keepalive at the latest.
    for from in (10..90).step_by(7) {
        simulator.damage(from);
        assert!(simulator.set(&point("real1"), Number::Real(from as f32)));
        let broke = next(&mut session, |event| match event {
            Event::Failed(reason) => Some(!sane(reason).is_empty()),
            Event::Updates(_) | Event::BadMessage(_) | Event::Lost(_) => Some(false),
            _ => None,
        })
        .await;
        if broke {
            recovered(&simulator, &mut session).await;
        } else {
            // Whatever it was, the next connection starts clean.
            recovered_after_cut(&simulator, &mut session).await;
        }
    }
}

/// The client, feeding an image as the gateway does.
struct Gateway {
    session: Session,
    feed: Feed,
    image: Arc<ProcessImage>,
    /// What an output is given, taken as soon as it is there.
    output: Subscription,
    given: Vec<PointState>,
}

impl Gateway {
    fn new(setup: &Setup, session: Session) -> Self {
        let ids = setup.config.points.iter().map(|point| point.id.clone());
        let image = ProcessImage::new(ids);
        let status = PartnerStatus::new("centre");
        Self {
            session,
            feed: Feed::new(&setup.config.points, Arc::clone(&image), status),
            output: image.subscribe("test", 1000),
            image,
            given: Vec::new(),
        }
    }

    fn take(&mut self, event: Event) {
        self.feed.take(event);
        while let Some(state) = self.output.try_recv() {
            self.given.push(state);
        }
    }

    async fn until_active(&mut self) {
        loop {
            let event = next(&mut self.session, Some).await;
            let active = event == Event::State(State::Active);
            self.take(event);
            if active {
                break;
            }
        }
    }

    /// Takes in events until an output has been given `value` for `name`.
    async fn until_given(&mut self, name: &str, value: Value) {
        while self.given(name).last() != Some(&value) {
            let event = next(&mut self.session, Some).await;
            self.take(event);
        }
    }

    /// Takes in everything until nothing has come for a while.
    async fn settle(&mut self) {
        let quiet = Duration::from_millis(300);
        let settling = async {
            while let Ok(event) = timeout(quiet, self.session.events.recv()).await {
                self.take(event.expect("the session runs"));
            }
        };
        timeout(LIMIT, settling).await.expect("in time");
    }

    fn value(&self, name: &str) -> Value {
        let mut ids = self.output_points();
        let id = ids.find(|id| id.name() == name).expect("a point");
        let state = self.image.get(&id).expect("a point");
        assert_eq!(state.availability, Availability::Current);
        state.last.expect("a value").value
    }

    fn output_points(&self) -> impl Iterator<Item = gw_core::point::PointId> {
        let given = self.given.iter();
        given.map(|state| state.point.clone())
    }

    /// The values an output was given for a point, in order.
    fn given(&self, name: &str) -> Vec<Value> {
        let given = self.given.iter();
        let ours = given.filter(|state| state.point.name() == name);
        ours.filter_map(|state| Some(state.last.as_ref()?.value))
            .collect()
    }
}

fn switch(bits: u8) -> Value {
    Value::State(Switch::new(bits).unwrap())
}

#[tokio::test]
async fn repeated_reports_do_not_repeat_state_changes_in_the_outputs() {
    let setup = invented("repeats");
    let (simulator, session) = started(&setup).await;
    let mut gateway = Gateway::new(&setup, session);
    gateway.until_active().await;

    simulator.set_faults(Faults {
        repeats: 3,
        ..Faults::default()
    });
    for state in [2, 1] {
        // With a time finer than a second, which tells a repeat.
        let mut data = simulator.data(&point("switch0")).unwrap();
        data.value = Number::State(state);
        data.time = Some(UNIX_EPOCH + Duration::from_millis(1_000_500 + u64::from(state)));
        assert!(simulator.set_data(&point("switch0"), data));
        assert!(simulator.set(&point("real0"), Number::Real(state.into())));
        // Else the partner may put the next value in the place of this one.
        gateway.until_given("switch0", switch(state)).await;
        gateway
            .until_given("real0", Value::Real(state.into()))
            .await;
    }
    gateway.settle().await;
    assert_eq!(gateway.given("switch0"), [1, 2, 1].map(switch));
    assert_eq!(gateway.given("real0"), [0.0, 2.0, 1.0].map(Value::Real));
}

#[tokio::test]
async fn of_values_that_change_during_synchronisation_the_newest_stands() {
    for ahead in [true, false] {
        let setup = invented(if ahead { "ahead" } else { "behind" });
        let simulator = setup.simulator();
        simulator.change_on_read(&point("real0"), Number::Real(7.0), ahead);
        simulator.change_on_read(&point("switch0"), Number::State(2), ahead);
        let address = simulator.listen("127.0.0.1:0").await.unwrap();
        let mut gateway = Gateway::new(&setup, setup.dial(address, hasty(&setup)));
        gateway.until_active().await;
        gateway.settle().await;
        assert_eq!(gateway.value("real0"), Value::Real(7.0), "{ahead}");
        assert_eq!(gateway.value("switch0"), switch(2), "{ahead}");
        // Never back to what was there before.
        let given = gateway.given("real0");
        assert_eq!(given.last(), Some(&Value::Real(7.0)), "{ahead}: {given:?}");
        // A value read before the change is left out where the report of the
        // change is there in time; told after it, it never is.
        let states = gateway.given("switch0");
        let overtaken = states == [switch(2)];
        assert!(
            overtaken || (!ahead && states == [switch(1), switch(2)]),
            "{ahead}: {states:?}"
        );
        drop(simulator);
    }
}
