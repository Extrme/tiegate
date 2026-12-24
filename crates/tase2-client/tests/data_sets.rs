//! Our data sets on the partner's server.

mod peer;

use std::time::Duration;

use peer::{DOMAIN, Peer, points, settings};
use tase2_ber::BitString;
use tase2_client::data_sets::{DataSet, Prefix, REPORT_VARIABLES, split};
use tase2_client::point::PointKind;
use tase2_client::session::{Event, Mapped, Session, Settings, start};
use tase2_mms::data::{Data, Float};
use tase2_mms::pdu::Pdu;
use tase2_mms::report::{InformationReport, report_service};
use tase2_mms::variable::{ObjectName, Variables};
use tase2_mms::variable_list::define_request;
use tokio::time::timeout;

async fn next(session: &mut Session) -> Event {
    let event = timeout(Duration::from_secs(3600), session.events.recv()).await;
    event.expect("an event in time").expect("a running session")
}

/// Connects, waits for the data sets and ends the session.
async fn run_once(peer: &Peer, settings: Settings) -> Vec<DataSet> {
    let mut session = start(peer.clone(), settings);
    let data_sets = loop {
        match next(&mut session).await {
            Event::DataSets(data_sets) => break data_sets,
            Event::Failed(reason) => panic!("{reason}"),
            _ => {}
        }
    };
    let Session { events, task, .. } = session;
    drop(events);
    task.await.unwrap();
    data_sets
}

fn names_on(peer: &Peer) -> Vec<String> {
    let holds = peer.holds.lock().unwrap();
    holds
        .data_sets
        .keys()
        .map(|(_, name)| name.clone())
        .collect()
}

/// A partner with data sets of others, one of them outside our domain.
fn with_foreign_data_sets() -> Peer {
    let peer = Peer::default();
    peer.change(|holds| {
        for (domain, name) in [(DOMAIN, "OtherClient_1"), ("Elsewhere", "TieGate_9")] {
            holds
                .data_sets
                .insert((domain.into(), name.into()), points());
        }
    });
    peer
}

#[tokio::test(start_paused = true)]
async fn ten_restarts_leave_exactly_the_configured_data_sets() {
    let peer = with_foreign_data_sets();
    peer.change(|holds| {
        // What an earlier run with other settings left behind.
        let left = (DOMAIN.to_owned(), "TieGate_7".to_owned());
        holds.data_sets.insert(left, points());
    });
    for _ in 0..10 {
        let created = run_once(&peer, settings()).await;
        assert_eq!(created.len(), 1);
        assert_eq!(created[0].points, points());
        assert!(created[0].report_variables.is_empty());
        // The set in the other domain sorts first.
        assert_eq!(names_on(&peer), ["TieGate_9", "OtherClient_1", "TieGate_1"]);
    }
    assert_eq!(peer.connections(), 10);
}

#[tokio::test(start_paused = true)]
async fn the_report_variables_the_partner_lists_come_first() {
    let peer = Peer::default();
    let [set_name, time_stamp, conditions] = REPORT_VARIABLES;
    peer.change(|holds| {
        let domain = holds.lists.get_mut(&Some(DOMAIN.into())).unwrap();
        domain.push(conditions.into());
        domain.push(set_name.into());
        holds.lists.get_mut(&None).unwrap().push(time_stamp.into());
    });
    let created = run_once(&peer, settings()).await;
    let expected = [
        ObjectName::domain(DOMAIN, set_name),
        ObjectName::Vmd(time_stamp.into()),
        ObjectName::domain(DOMAIN, conditions),
    ];
    assert_eq!(created[0].report_variables, expected);
    let holds = peer.holds.lock().unwrap();
    let members = &holds.data_sets[&(DOMAIN.to_owned(), "TieGate_1".to_owned())];
    let mut all = expected.to_vec();
    all.extend(points());
    assert_eq!(*members, all);
}

#[tokio::test(start_paused = true)]
async fn points_the_partner_lacks_are_left_out() {
    let peer = Peer::default();
    peer.change(|holds| {
        holds
            .lists
            .insert(Some(DOMAIN.into()), vec!["second".into()]);
    });
    let created = run_once(&peer, settings()).await;
    assert_eq!(
        created[0].points,
        [
            ObjectName::domain(DOMAIN, "second"),
            ObjectName::Vmd("serverWide".into()),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn a_data_set_the_partner_keeps_fails_the_attempt() {
    let peer = Peer::default();
    peer.change(|holds| {
        let left = (DOMAIN.to_owned(), "TieGate_1".to_owned());
        holds.data_sets.insert(left, points());
        holds.kept.push("TieGate_1".into());
    });
    let mut session = start(peer.clone(), settings());
    let reason = loop {
        match next(&mut session).await {
            Event::Failed(reason) => break reason,
            Event::DataSets(_) => panic!("set up"),
            _ => {}
        }
    };
    assert!(reason.contains("keeps the data set TieGate_1"), "{reason}");
    assert_eq!(peer.seen.lock().unwrap().concluded, 1);
}

#[tokio::test(start_paused = true)]
async fn another_prefix_leaves_ours_alone() {
    let peer = Peer::default();
    run_once(&peer, settings()).await;
    let mut other = settings();
    other.prefix = Prefix::new("Second_").unwrap();
    run_once(&peer, other).await;
    assert_eq!(names_on(&peer), ["Second_1", "TieGate_1"]);
}

/// Names a partner might well hold that are not ours, though they look it.
const NOT_OURS: [&str; 5] = [
    "My_TieGate_1",
    "tiegate_1",
    "TieGate_",
    "TieGate_B_1",
    "TieGate_2x",
];

#[tokio::test(start_paused = true)]
async fn many_points_in_small_messages_survive_restarts() {
    let names: Vec<String> = (0..100).map(|n| format!("p{n:02}")).collect();
    let mapped: Vec<ObjectName> = names
        .iter()
        .map(|name| ObjectName::domain(DOMAIN, name))
        .collect();
    let peer = Peer::default();
    peer.change(|holds| {
        let mut listed = names.clone();
        listed.extend(REPORT_VARIABLES.map(str::to_owned));
        holds.lists.insert(Some(DOMAIN.into()), listed);
        holds.transfer_sets = (1..=40).map(|n| (format!("T_{n}"), None)).collect();
        // More leftovers than the run will create, and what only looks ours.
        let left = (1..=30).map(|n| format!("TieGate_{n}"));
        for name in left.chain(NOT_OURS.map(str::to_owned)) {
            holds
                .data_sets
                .insert((DOMAIN.into(), name), mapped.clone());
        }
    });
    let mut small = settings();
    small.points = mapped
        .iter()
        .map(|name| Mapped {
            name: name.clone(),
            kind: PointKind::Real,
        })
        .collect();
    small.limits.max_message = 1024;
    for _ in 0..3 {
        let created = run_once(&peer, small.clone()).await;
        assert!(created.len() > 5, "{}", created.len());
        let held: Vec<ObjectName> = created.iter().flat_map(|set| set.points.clone()).collect();
        assert_eq!(held, mapped);
        let mut expected: Vec<String> = (1..=created.len())
            .map(|n| format!("TieGate_{n}"))
            .chain(NOT_OURS.map(str::to_owned))
            .collect();
        expected.sort();
        let mut there = names_on(&peer);
        there.sort();
        assert_eq!(there, expected);
    }
}

#[test]
fn a_prefix_too_short_to_tell_our_data_sets_apart_is_refused() {
    for wrong in [
        "",
        "T",
        "TG",
        "1abc",
        "a b c",
        "abcdefghijklmnopq",
        "Ti-Gate",
        "TieGate",
        "TieGate_2",
    ] {
        assert_eq!(Prefix::new(wrong), None, "{wrong:?}");
    }
    assert_eq!(Prefix::default(), Prefix::new("TieGate_").unwrap());
}

/// The largest value a report may hold for one point.
fn largest_value() -> Data {
    Data::Structure(vec![
        Data::Float(Float::Single(1.0)),
        Data::Structure(vec![Data::Integer(i64::from(u32::MAX)), Data::Integer(999)]),
        Data::BitString(BitString::from_byte(0xff)),
        Data::Unsigned(u64::from(u32::MAX)),
    ])
}

fn many(count: usize, width: usize) -> Vec<ObjectName> {
    (0..count)
        .map(|n| ObjectName::domain("ADomainOfSomeLength", format!("point{n:0width$}")))
        .collect()
}

#[test]
fn every_data_set_and_its_report_fit_into_a_message() {
    for (width, max_message) in [(4, 1024), (4, 8192), (27, 8192), (27, 65536)] {
        let points = many(3000, width);
        let groups = split(&points, max_message);
        assert_eq!(groups.concat(), points);
        for group in groups {
            let set = ObjectName::domain("ADomainOfSomeLength", "TieGate_12345678");
            let definition = Pdu::ConfirmedRequest {
                invoke_id: u32::MAX,
                modifiers: false,
                service: define_request(&set, group),
            };
            assert!(definition.encode().len() <= max_message);
            let report = InformationReport {
                variables: Variables::List(set),
                results: vec![Ok(largest_value()); group.len()],
            };
            let report = Pdu::Unconfirmed(report_service(&report));
            assert!(report.encode().len() <= max_message);
        }
    }
}

#[test]
fn a_message_size_below_one_point_still_makes_progress() {
    let points = many(3, 4);
    assert_eq!(split(&points, 100).len(), 3);
    assert!(split(&[], 100).is_empty());
}
