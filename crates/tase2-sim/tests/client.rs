//! The client of the gateway against the simulator. All names and values are
//! invented. A test that is green here says nothing about another TASE.2
//! implementation.

mod common;

use std::time::Duration;

use common::{LIMIT, active, dial, next, point, points, setup, until};
use tase2_client::point::{Number, PointData, Validity};
use tase2_client::reports::{Cause, Update};
use tase2_client::session::{Event, State};
use tase2_mms::variable::ObjectName;
use tokio::net::TcpListener;
use tokio::time::{sleep, timeout};

fn mixed() -> Vec<String> {
    let mut list = points("real", 3, "real");
    list.extend(points("count", 2, "discrete"));
    list.extend(points("switch", 2, "state"));
    list.push(",serverWide,real".to_owned());
    list
}

/// Reports without waiting, so that the tests are quick.
const AT_ONCE: &str = "[partner.reports]\nbuffer_time_s = 0\n";

fn of<'a>(updates: &'a [Update], name: &ObjectName) -> Vec<&'a PointData> {
    let ours = updates.iter().filter(|update| update.point == *name);
    ours.map(|update| &update.data).collect()
}

/// Also what waits behind a full queue of events, which dropping the session
/// would lose.
#[tokio::test]
async fn a_session_asked_to_stop_tells_every_change_and_then_ends() {
    const CHANGES: u8 = 60;
    let more = format!("connect = \"127.0.0.1:102\"\n{AT_ONCE}");
    let setup = setup("stop", &more, &mixed());
    let (simulator, mut session, _) = setup.dialling().await;
    active(&mut session).await;

    let states: Vec<u8> = (0..CHANGES).map(|change| 2 - change % 2).collect();
    for &state in &states {
        assert!(simulator.set(&point("switch0"), Number::State(state)));
        // A report of its own, most of the time.
        sleep(Duration::from_millis(3)).await;
    }
    sleep(Duration::from_millis(200)).await;
    session.stop();

    let mut told = Vec::new();
    let mut last = None;
    while let Some(event) = timeout(LIMIT, session.events.recv())
        .await
        .expect("in time")
    {
        match event {
            Event::Updates(updates) => {
                let values = of(&updates, &point("switch0"));
                told.extend(values.iter().map(|data| data.value));
            }
            Event::State(state) => last = Some(state),
            Event::Failed(reason) => panic!("{reason}"),
            Event::Lost(reports) => panic!("{reports} reports lost"),
            _ => {}
        }
    }
    let states: Vec<_> = states.into_iter().map(Number::State).collect();
    assert_eq!(told, states);
    assert_eq!(last, Some(State::Disconnected));
    assert_eq!(simulator.sending(), 0);
}

/// Between two attempts, too.
#[tokio::test]
async fn a_session_without_a_partner_stops_when_asked() {
    let more = format!("connect = \"127.0.0.1:102\"\n{AT_ONCE}");
    let setup = setup("stop-waiting", &more, &mixed());
    // Nobody listens there.
    let free = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = free.local_addr().unwrap();
    drop(free);
    let mut session = dial(address, setup.settings());
    next(&mut session, |event| {
        matches!(event, Event::Failed(_)).then_some(())
    })
    .await;
    session.stop();
    let ended = async { while session.events.recv().await.is_some() {} };
    timeout(Duration::from_millis(500), ended)
        .await
        .expect("at once");
}

#[tokio::test]
async fn the_client_gets_active_and_receives_changed_values() {
    let more = format!("connect = \"127.0.0.1:102\"\n{AT_ONCE}");
    let setup = setup("changes", &more, &mixed());
    let (simulator, mut session, _) = setup.dialling().await;
    let first = active(&mut session).await;
    assert_eq!(first.len(), 8, "{first:?}");
    assert!(first.iter().all(|update| update.cause == Cause::Read));
    assert!(simulator.sending() >= 2);

    let server_wide = ObjectName::Vmd("serverWide".into());
    assert!(simulator.set(&point("real1"), Number::Real(42.5)));
    assert!(simulator.set(&point("count0"), Number::Discrete(-7)));
    assert!(simulator.set(&server_wide, Number::Real(3.0)));
    let mut seen = Vec::new();
    while of(&seen, &point("count0")).is_empty()
        || of(&seen, &point("real1")).is_empty()
        || of(&seen, &server_wide).is_empty()
    {
        seen.extend(until(&mut session, |_| true).await);
    }
    assert!(seen.iter().all(|update| update.cause == Cause::Change));
    assert_eq!(seen.len(), 3, "only what changed: {seen:?}");
    assert_eq!(of(&seen, &point("real1"))[0].value, Number::Real(42.5));
    assert_eq!(of(&seen, &point("count0"))[0].value, Number::Discrete(-7));

    // Quality and time go with the value.
    let mut data = simulator.data(&point("real2")).unwrap();
    let flags = data.flags.as_mut().unwrap();
    (flags.validity, flags.time_invalid) = (Validity::Suspect, true);
    data.counter = Some(5);
    assert!(simulator.set_data(&point("real2"), data));
    let seen = until(&mut session, |update| update.point == point("real2")).await;
    let got = of(&seen, &point("real2"))[0];
    assert_eq!(got.flags, data.flags);
    assert_eq!(got.counter, Some(5));
    let millis = |data: &PointData| {
        let since = data.time.unwrap().duration_since(std::time::UNIX_EPOCH);
        since.unwrap().as_millis()
    };
    assert_eq!(millis(got), millis(&data));

    assert!(!simulator.set(&point("real0"), Number::State(1)));
    assert!(!simulator.set(&point("nothing"), Number::Real(0.0)));
}

#[tokio::test]
async fn every_change_of_a_state_point_arrives() {
    let more = "connect = \"127.0.0.1:102\"\n[partner.reports]\nbuffer_time_s = 1\n";
    let setup = setup("states", more, &mixed());
    let (simulator, mut session, _) = setup.dialling().await;
    active(&mut session).await;

    // Within the time the changes are collected.
    for state in [2, 1, 2] {
        assert!(simulator.set(&point("switch0"), Number::State(state)));
    }
    for value in [1.0, 2.0] {
        assert!(simulator.set(&point("real0"), Number::Real(value)));
    }
    let mut seen = Vec::new();
    while of(&seen, &point("switch0")).len() < 3 || of(&seen, &point("real0")).is_empty() {
        seen.extend(until(&mut session, |_| true).await);
    }
    let states: Vec<_> = of(&seen, &point("switch0"))
        .iter()
        .map(|data| data.value)
        .collect();
    assert_eq!(states, [2, 1, 2].map(Number::State));
    // Of a measured value only the latest.
    let reals = of(&seen, &point("real0"));
    assert_eq!(reals.len(), 1, "{seen:?}");
    assert_eq!(reals[0].value, Number::Real(2.0));
}

#[tokio::test]
async fn it_also_calls_a_client_that_listens() {
    let more = format!(
        "listen = \"127.0.0.1:1102\"\n{AT_ONCE}\
         [partner.local]\nap_title = \"1.3.9999.1\"\nae_qualifier = 1\n\
         [partner.remote]\nap_title = \"1.3.9999.2\"\nae_qualifier = 2\n"
    );
    let setup = setup("called", &more, &mixed());
    let (simulator, mut session) = setup.called().await;
    assert_eq!(active(&mut session).await.len(), 8);
    assert!(simulator.set(&point("real0"), Number::Real(9.0)));
    let seen = until(&mut session, |update| update.point == point("real0")).await;
    assert_eq!(of(&seen, &point("real0"))[0].value, Number::Real(9.0));

    // It calls again after it was cut off.
    simulator.cut();
    next(&mut session, |event| {
        (event == Event::State(State::Disconnected)).then_some(())
    })
    .await;
    assert_eq!(active(&mut session).await.len(), 8);
}

/// Long lists, in small messages: the names come in parts, the points in several
/// data sets and many changes in several reports.
#[tokio::test]
async fn a_long_list_goes_through_small_messages() {
    let more =
        format!("connect = \"127.0.0.1:102\"\n{AT_ONCE}[partner.limits]\nmax_message = 2048\n");
    let mut list = points("measured_value_", 600, "real");
    list.extend(points("switch_position_", 200, "state"));
    let setup = setup("long", &more, &list);
    let (simulator, mut session, _) = setup.dialling().await;
    assert_eq!(active(&mut session).await.len(), 800);
    assert!(simulator.sending() > 8, "{}", simulator.sending());

    for number in 0..600_u16 {
        let name = point(&format!("measured_value_{number}"));
        assert!(simulator.set(&name, Number::Real(f32::from(number) + 0.5)));
    }
    let mut seen = std::collections::HashSet::new();
    let all = async {
        while seen.len() < 600 {
            let updates = until(&mut session, |_| true).await;
            seen.extend(updates.into_iter().map(|update| update.point));
        }
    };
    timeout(LIMIT, all).await.unwrap();
}

#[tokio::test]
async fn a_partner_of_another_table_locks_the_client() {
    let setup = setup("table", "connect = \"127.0.0.1:102\"\n", &mixed());
    let other = common::setup("table-other", "connect = \"127.0.0.1:102\"\n", &mixed());
    let simulator = {
        let (mut description, association) =
            tase2_sim::Description::from_config(&other.config, "centre").unwrap();
        description.table_id = "table-2".to_owned();
        tase2_sim::Simulator::new(description, association)
    };
    let address = simulator.listen("127.0.0.1:0").await.unwrap();
    let dial = tase2_client::transport::Dial {
        address: address.to_string(),
        timeout: LIMIT,
    };
    let mut session = tase2_client::session::start(dial, setup.settings());
    next(&mut session, |event| {
        (event == Event::State(State::Locked)).then_some(())
    })
    .await;
    assert_eq!(simulator.sending(), 0);
}
