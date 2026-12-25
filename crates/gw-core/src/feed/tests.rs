use std::time::{Duration, UNIX_EPOCH};

use tase2_client::check::Checked;
use tase2_client::point::PointData;

use super::*;
use crate::image::Availability;

fn id(domain: &str, name: &str) -> PointId {
    PointId::new("north", domain, name)
}

fn points() -> Vec<config::Point> {
    let point = |id, kind| config::Point::new(id, kind);
    vec![
        point(id("D", "power"), config::PointKind::Real),
        point(id("", "switch"), config::PointKind::State),
        point(id("D", "absent"), config::PointKind::Discrete),
        point(PointId::new("south", "D", "power"), config::PointKind::Real),
    ]
}

fn setup() -> (Feed, Arc<ProcessImage>, PartnerStatus) {
    let points = points();
    let image = ProcessImage::new(points.iter().map(|point| point.id.clone()));
    let status = PartnerStatus::new("north");
    let feed = Feed::new(&points, Arc::clone(&image), status.clone());
    (feed, image, status)
}

fn update(point: ObjectName, value: Number, flags: Option<Flags>) -> Update {
    Update {
        point,
        data: PointData {
            value,
            flags,
            time: Some(UNIX_EPOCH + Duration::from_secs(1_000)),
            counter: None,
        },
        cause: Why::Change,
    }
}

fn power(value: f32, flags: Option<Flags>) -> Update {
    let name = ObjectName::domain("D", "power");
    update(name, Number::Real(value), flags)
}

fn connect(feed: &mut Feed) {
    feed.take(Event::State(Reached::Connecting));
    feed.take(Event::State(Reached::CheckingTable));
    feed.take(Event::Checked(Checked {
        table_id: "table-1".to_owned(),
        features: None,
        missing: vec![ObjectName::domain("D", "absent")],
        offered: Vec::new(),
    }));
    feed.take(Event::State(Reached::Sync));
}

fn availability(image: &ProcessImage, point: &PointId) -> Availability {
    image.get(point).unwrap().availability
}

#[test]
fn values_reach_the_image_with_their_quality_and_the_partners_time() {
    let (mut feed, image, status) = setup();
    connect(&mut feed);
    let held = Flags {
        validity: Said::Held,
        source: Source::Entered,
        normal_value: true,
        time_invalid: false,
    };
    let unsure = Flags {
        time_invalid: true,
        ..Flags::default()
    };
    let switch = ObjectName::Vmd("switch".to_owned());
    feed.take(Event::Updates(vec![
        power(5.0, Some(held)),
        update(switch.clone(), Number::State(2), Some(unsure)),
    ]));
    feed.take(Event::State(Reached::Active));

    let last = image.get(&id("D", "power")).unwrap().last.unwrap();
    assert_eq!(last.value, Value::Real(5.0));
    assert_eq!(last.quality, quality(held));
    assert_eq!(
        last.source_time,
        Some(UNIX_EPOCH + Duration::from_secs(1_000))
    );
    let last = image.get(&id("", "switch")).unwrap().last.unwrap();
    assert_eq!(last.value, Value::State(State::new(2).unwrap()));
    // A time the partner does not vouch for is left empty.
    assert!(!last.quality.time_valid);
    assert_eq!(last.source_time, None);
    assert_eq!(
        availability(&image, &id("D", "absent")),
        Availability::NotAtPartner
    );
    assert_eq!(status.get().state, ConnectionState::Active);
    assert_eq!(status.get().table_id.as_deref(), Some("table-1"));
    assert_eq!(status.get().last_report, None);
    feed.take(Event::Reported);
    assert!(status.get().last_report.is_some());
    // The other partner's point is not touched.
    let other = PointId::new("south", "D", "power");
    assert_eq!(availability(&image, &other), Availability::Waiting);
}

/// What the task asks for: a partner clock five minutes off raises an alarm,
/// and what is delivered keeps the partner's time.
#[test]
fn a_partner_clock_five_minutes_off_raises_an_alarm_and_changes_no_time() {
    for slow in [true, false] {
        let (mut feed, image, status) = setup();
        connect(&mut feed);
        feed.take(Event::State(Reached::Active));
        let now = Timestamp::now();
        let off = Duration::from_secs(300);
        let theirs = if slow { now - off } else { now + off };
        let report = |value| {
            let mut changed = power(value, Some(Flags::default()));
            changed.data.time = Some(theirs);
            Event::Updates(vec![changed])
        };
        feed.take(report(1.0));
        feed.take(report(2.0));
        assert!(!status.get().time_implausible, "one or two may be chance");
        feed.take(report(3.0));
        let now_says = status.get();
        assert!(now_says.time_implausible);
        let offset = now_says.time_offset_ms.unwrap();
        let expected = if slow { -300_000 } else { 300_000 };
        assert!((offset - expected).abs() < 10_000, "{offset}");
        assert_eq!(now_says.future_times, if slow { 0 } else { 3 });
        let last = image.get(&id("D", "power")).unwrap().last.unwrap();
        assert_eq!(last.source_time, Some(theirs));

        // A lost connection does not put the clock right.
        feed.take(Event::Failed("lost".to_owned()));
        assert!(status.get().time_implausible);
        connect(&mut feed);
        feed.take(Event::State(Reached::Active));
        for value in [4.0, 5.0, 6.0] {
            assert!(status.get().time_implausible);
            let mut right = power(value, Some(Flags::default()));
            right.data.time = Some(Timestamp::now());
            feed.take(Event::Updates(vec![right]));
        }
        assert!(!status.get().time_implausible);
    }
}

/// What is taken in during the setup may have waited for its end; it cannot be
/// from the future for that.
#[test]
fn before_the_connection_is_active_only_a_time_ahead_is_judged() {
    let (mut feed, _image, status) = setup();
    connect(&mut feed);
    for value in [1.0, 2.0, 3.0] {
        // The time of `update` is long ago.
        feed.take(Event::Updates(vec![power(value, Some(Flags::default()))]));
    }
    assert!(!status.get().time_implausible);
    assert_eq!(status.get().time_offset_ms, None);
    let mut ahead = power(4.0, Some(Flags::default()));
    ahead.data.time = Some(Timestamp::now() + Duration::from_secs(300));
    feed.take(Event::Updates(vec![ahead]));
    assert!(status.get().time_implausible);
    assert_eq!(status.get().future_times, 1);
}

#[test]
fn a_lost_connection_takes_every_value_with_it_until_new_ones_come() {
    let (mut feed, image, status) = setup();
    feed.take(Event::Failed("refused".to_owned()));
    assert_eq!(status.get().errors.failed_connects, 1);
    for round in 1..=2_u8 {
        connect(&mut feed);
        feed.take(Event::Updates(vec![power(f32::from(round), None)]));
        feed.take(Event::State(Reached::Active));
        let state = image.get(&id("D", "power")).unwrap();
        assert_eq!(state.availability, Availability::Current);
        assert_eq!(state.last.unwrap().value, Value::Real(round.into()));

        feed.take(Event::Failed("gone".to_owned()));
        for point in [id("D", "power"), id("", "switch"), id("D", "absent")] {
            assert_eq!(availability(&image, &point), Availability::Disconnected);
        }
        // The last value stays readable.
        let last = image.get(&id("D", "power")).unwrap().last.unwrap();
        assert_eq!(last.value, Value::Real(round.into()));
        feed.take(Event::State(Reached::Disconnected));
    }
    let errors = status.get().errors;
    assert_eq!((errors.failed_connects, errors.lost_connections), (1, 2));
}

#[test]
fn every_word_of_the_quality_and_of_the_cause_arrives() {
    let (mut feed, image, _) = setup();
    connect(&mut feed);
    let validities = [
        (Said::Valid, Validity::Valid),
        (Said::Held, Validity::Held),
        (Said::Suspect, Validity::Suspect),
        (Said::NotValid, Validity::NotValid),
    ];
    let sources = [
        (Source::Telemetered, Origin::Telemetered),
        (Source::Calculated, Origin::Calculated),
        (Source::Entered, Origin::Entered),
        (Source::Estimated, Origin::Estimated),
    ];
    let causes = [
        (Why::Read, Cause::Read),
        (Why::Interval, Cause::Interval),
        (Why::Integrity, Cause::Integrity),
        (Why::Change, Cause::Change),
    ];
    for ((said, validity), ((source, origin), (why, cause))) in
        validities.into_iter().zip(sources.into_iter().zip(causes))
    {
        let flags = Flags {
            validity: said,
            source,
            normal_value: false,
            time_invalid: false,
        };
        let mut update = power(1.0, Some(flags));
        update.cause = why;
        feed.take(Event::Updates(vec![update]));
        let last = image.get(&id("D", "power")).unwrap().last.unwrap();
        let got = (last.quality.validity, last.quality.origin, last.cause);
        assert_eq!(got, (validity, origin, cause));
    }
}

#[test]
fn a_point_without_a_value_no_longer_stands_until_one_comes() {
    let (mut feed, image, status) = setup();
    connect(&mut feed);
    feed.take(Event::Updates(vec![power(1.0, None)]));
    feed.take(Event::State(Reached::Active));
    let name = ObjectName::domain("D", "power");
    feed.take(Event::NoValue(vec![name]));
    let state = image.get(&id("D", "power")).unwrap();
    assert_eq!(state.availability, Availability::NoValue);
    assert_eq!(state.validity(), Validity::NotValid);
    // The last value stays readable.
    assert_eq!(state.last.unwrap().value, Value::Real(1.0));
    feed.take(Event::Updates(vec![power(2.0, None)]));
    assert_eq!(
        availability(&image, &id("D", "power")),
        Availability::Current
    );

    feed.take(Event::TableId("another".to_owned()));
    assert_eq!(status.get().table_id.as_deref(), Some("another"));
}

#[test]
fn a_feed_that_is_given_up_leaves_nothing_standing() {
    let (mut feed, image, status) = setup();
    connect(&mut feed);
    feed.take(Event::Updates(vec![power(1.0, None)]));
    feed.take(Event::State(Reached::Active));
    drop(feed);
    assert_eq!(
        availability(&image, &id("D", "power")),
        Availability::Disconnected
    );
    assert_eq!(status.get().state, ConnectionState::Disconnected);
}

#[test]
fn what_could_not_be_taken_and_a_refusal_are_told() {
    let (mut feed, image, status) = setup();
    feed.take(Event::BadMessage("no".to_owned()));
    feed.take(Event::Lost(3));
    assert_eq!(status.get().errors.bad_messages, 4);

    feed.take(Event::State(Reached::Locked));
    feed.take(Event::Alarm(Refusal::WrongTable {
        found: "other".to_owned(),
    }));
    assert_eq!(status.get().state, ConnectionState::Locked);
    assert_eq!(status.get().table_id.as_deref(), Some("other"));
    assert_eq!(status.get().errors.failed_connects, 1);
    assert_eq!(
        availability(&image, &id("D", "power")),
        Availability::Disconnected
    );
}

#[tokio::test]
async fn when_the_session_ends_nothing_of_the_partner_stands() {
    let (feed, image, status) = setup();
    let (sender, mut events) = mpsc::channel(8);
    for event in [
        Event::State(Reached::Connecting),
        Event::Checked(Checked {
            table_id: "table-1".to_owned(),
            features: None,
            missing: Vec::new(),
            offered: Vec::new(),
        }),
        Event::Updates(vec![power(1.0, None)]),
        Event::State(Reached::Active),
    ] {
        sender.send(event).await.unwrap();
    }
    drop(sender);
    feed.follow(&mut events).await;
    assert_eq!(
        availability(&image, &id("D", "power")),
        Availability::Disconnected
    );
    assert_eq!(status.get().state, ConnectionState::Disconnected);
}

#[test]
fn the_client_is_told_what_the_configuration_says() {
    let folder = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config");
    let config = config::load(&folder.join("gateway.example.toml")).unwrap();
    let partner = &config.partners[0];
    let settings = settings(partner, &config.points);
    assert_eq!(settings.partner, partner.name);
    assert_eq!(settings.expected.table_id, partner.bilateral_table_id);
    assert_eq!(
        settings.points.len(),
        of_partner(&partner.name, &config.points).count()
    );
    assert!(!settings.points.is_empty());
    assert_eq!(settings.backoff, Backoff::default());
    assert_eq!(settings.setup_timeout, partner.limits.setup_timeout);

    // Each limit goes to its own place.
    let mut partner = partner.clone();
    partner.limits.request_timeout = Duration::from_secs(3);
    partner.limits.keepalive = Duration::from_secs(4);
    partner.limits.max_message = 5000;
    partner.limits.max_outstanding = 6;
    let settings = super::settings(&partner, &config.points);
    assert_eq!(settings.options.request_timeout, Duration::from_secs(3));
    assert_eq!(settings.options.keepalive, Duration::from_secs(4));
    assert_eq!(settings.limits.max_message, 5000);
    assert_eq!(settings.limits.max_outstanding, 6);
}
