use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gw_core::image::{Availability, PointState, ProcessImage, Subscription};
use gw_core::point::{Cause, Origin, PointId, PointUpdate, Quality, State, Validity, Value};

fn point(partner: &str, number: usize) -> PointId {
    PointId::new(partner, "D", &format!("p{number}"))
}

fn good() -> Quality {
    Quality {
        validity: Validity::Valid,
        origin: Origin::Telemetered,
        normal_value: false,
        time_valid: true,
    }
}

fn update(point: PointId, value: i32) -> PointUpdate {
    PointUpdate {
        point,
        value: Value::Discrete(value),
        quality: good(),
        source_time: Some(UNIX_EPOCH + Duration::from_secs(1)),
        received_at: SystemTime::now(),
        cause: Cause::Change,
    }
}

fn value(state: &PointState) -> Option<i32> {
    match state.last.as_ref()?.value {
        Value::Discrete(value) => Some(value),
        _ => None,
    }
}

fn drain(subscription: &mut Subscription) -> Vec<PointState> {
    std::iter::from_fn(|| subscription.try_recv()).collect()
}

/// The change of a state point, which is never merged with another. `number`
/// tells the changes apart, as the time the partner gives.
fn switch(point: PointId, number: u32) -> PointUpdate {
    let bits = u8::try_from(number % 4).unwrap();
    PointUpdate {
        value: Value::State(State::new(bits).unwrap()),
        source_time: Some(UNIX_EPOCH + Duration::from_secs(number.into())),
        ..update(point, 0)
    }
}

fn number(state: &PointState) -> Option<u64> {
    let time = state.last.as_ref()?.source_time?;
    Some(time.duration_since(UNIX_EPOCH).ok()?.as_secs())
}

fn numbers(states: &[PointState]) -> Vec<(&str, Option<u64>)> {
    states
        .iter()
        .map(|state| (state.point.name(), number(state)))
        .collect()
}

#[test]
fn a_subscriber_of_one_partner_has_its_room_to_itself() {
    let image = ProcessImage::new([point("a", 1), point("b", 1)]);
    let mut subscription = image.subscribe_partner("test", "a", 2);
    assert_eq!(drain(&mut subscription).len(), 1);
    assert!(!subscription.waits_for(&point("a", 1)));

    // Far more of the other partner than there is room for.
    for turn in 0..10 {
        image.apply([switch(point("b", 1), turn)]);
    }
    assert!(!subscription.waits_for(&point("b", 1)));
    for turn in 0..3 {
        image.apply([switch(point("a", 1), turn)]);
    }
    assert!(subscription.waits_for(&point("a", 1)));
    assert_eq!(
        numbers(&drain(&mut subscription)),
        [("p1", Some(0)), ("p1", Some(1)), ("p1", Some(2))]
    );
    assert_eq!(subscription.overload().lost, 0);
}

#[test]
fn a_subscriber_gets_the_image_and_then_the_changes() {
    let image = ProcessImage::new([point("a", 1), point("a", 2)]);
    image.apply([switch(point("a", 1), 10)]);

    let mut subscription = image.subscribe("test", 100);
    let first = subscription.try_recv().unwrap();
    let second = subscription.try_recv().unwrap();
    assert_eq!((first.point.name(), number(&first)), ("p1", Some(10)));
    assert_eq!(second.availability, Availability::Waiting);
    assert_eq!(second.validity(), Validity::NotValid);

    image.apply([switch(point("a", 2), 20), switch(point("a", 1), 11)]);
    let states = drain(&mut subscription);
    assert_eq!(numbers(&states), [("p2", Some(20)), ("p1", Some(11))]);
    assert_eq!(states[0].validity(), Validity::Valid);
    assert_eq!(subscription.overload().lost, 0);
}

#[test]
fn a_lost_partner_invalidates_all_its_points_and_keeps_their_values() {
    let image = ProcessImage::new([point("a", 1), point("a", 2), point("b", 1)]);
    image.apply([
        update(point("a", 1), 10),
        update(point("a", 2), 20),
        update(point("b", 1), 30),
    ]);
    let mut subscription = image.subscribe("test", 100);
    drain(&mut subscription);

    image.disconnected("a");
    let states = drain(&mut subscription);
    assert_eq!(states.len(), 2);
    for (state, expected) in states.iter().zip([10, 20]) {
        assert_eq!(state.availability, Availability::Disconnected);
        assert_eq!(state.validity(), Validity::NotValid);
        assert_eq!(value(state), Some(expected));
        // What the partner said about the value is not rewritten.
        assert_eq!(state.last.as_ref().unwrap().quality, good());
    }
    let other = image.get(&point("b", 1)).unwrap();
    assert_eq!(other.validity(), Validity::Valid);

    // Saying it again changes nothing.
    image.disconnected("a");
    assert!(drain(&mut subscription).is_empty());

    // A value of the lost connection that arrives late is not taken.
    assert_eq!(image.apply([update(point("a", 1), 11)]), 1);
    assert!(!image.not_at_partner(&point("a", 1)));
    assert_eq!(value(&image.get(&point("a", 1)).unwrap()), Some(10));

    image.connected("a");
    assert!(drain(&mut subscription).is_empty());
    assert_eq!(image.apply([update(point("a", 1), 12)]), 0);
    assert_eq!(drain(&mut subscription)[0].validity(), Validity::Valid);
}

#[test]
fn a_change_of_availability_says_when() {
    let image = ProcessImage::new([point("a", 1), point("a", 2)]);
    let first = update(point("a", 1), 1);
    image.apply([first.clone(), update(point("a", 2), 2)]);
    // A further value changes nothing about since when the point is current.
    image.apply([update(point("a", 1), 3)]);
    assert_eq!(image.get(&point("a", 1)).unwrap().since, first.received_at);

    let before = SystemTime::now();
    image.disconnected("a");
    let one = image.get(&point("a", 1)).unwrap().since;
    let two = image.get(&point("a", 2)).unwrap().since;
    assert!(one >= before);
    assert_eq!(one, two);
}

#[test]
fn a_time_the_partner_does_not_vouch_for_is_left_out() {
    let image = ProcessImage::new([point("a", 1)]);
    let mut doubtful = update(point("a", 1), 1);
    doubtful.quality.time_valid = false;
    image.apply([doubtful]);
    let state = image.get(&point("a", 1)).unwrap();
    assert_eq!(state.last.unwrap().source_time, None);
}

#[test]
fn what_was_merged_away_is_told_by_output_and_partner() {
    let image = ProcessImage::new([point("a", 1), point("b", 1)]);
    let _all = image.subscribe("all", 0);
    let _one = image.subscribe_partner("one", "b", 0);
    assert_eq!(image.merged(), []);
    image.apply([update(point("a", 1), 1)]);
    image.apply([update(point("a", 1), 2)]);
    image.apply([switch(point("b", 1), 0)]);
    image.apply([switch(point("b", 1), 1)]);
    let told: Vec<_> = image
        .merged()
        .into_iter()
        .map(|m| (m.output, m.partner, m.replaced, m.lost))
        .collect();
    let row = |output: &str, partner: &str, replaced, lost| {
        (output.to_owned(), partner.to_owned(), replaced, lost)
    };
    assert_eq!(
        told,
        [
            row("all", "a", 2, 0),
            row("all", "b", 1, 1),
            row("one", "b", 1, 1),
        ]
    );
}

#[test]
fn points_outside_the_image_are_counted_not_taken_in() {
    let image = ProcessImage::new([point("a", 1)]);
    let unknown = image.apply([update(point("a", 2), 1), update(point("a", 1), 1)]);
    assert_eq!(unknown, 1);
    assert_eq!(image.len(), 1);
    assert!(!image.not_at_partner(&point("a", 2)));
    assert!(image.not_at_partner(&point("a", 1)));
    let state = image.get(&point("a", 1)).unwrap();
    assert_eq!(state.availability, Availability::NotAtPartner);
}

#[test]
fn a_newer_measured_value_takes_the_place_of_the_waiting_one() {
    let image = ProcessImage::new([point("a", 1), point("a", 2)]);
    let mut subscription = image.subscribe("test", 100);
    drain(&mut subscription);
    for round in 0..50 {
        image.apply([update(point("a", 1), round), update(point("a", 2), -round)]);
    }
    let overload = subscription.overload();
    assert_eq!(
        (overload.waiting, overload.replaced, overload.lost),
        (2, 98, 0)
    );
    let values: Vec<_> = drain(&mut subscription).iter().map(value).collect();
    assert_eq!(values, [Some(49), Some(-49)]);
}

#[test]
fn state_changes_are_all_kept_up_to_the_limit_and_counted_beyond_it() {
    let image = ProcessImage::new([point("a", 1), point("a", 2)]);
    image.apply([switch(point("a", 1), 0), switch(point("a", 2), 0)]);
    let mut blocked = image.subscribe("blocked", 100);
    let mut working = image.subscribe("working", 100);
    drain(&mut working);

    // The other output gets every change as it happens.
    for round in 1..=50 {
        image.apply([switch(point("a", 1), round), switch(point("a", 2), round)]);
        let states = drain(&mut working);
        let expected = Some(u64::from(round));
        assert_eq!(numbers(&states), [("p1", expected), ("p2", expected)]);
    }
    // 100 changes beyond the two of the image: all of them.
    let overload = blocked.overload();
    assert_eq!((overload.waiting, overload.lost), (102, 0));
    // A state sent again as it was is no change.
    image.apply([switch(point("a", 1), 50)]);
    assert_eq!(blocked.overload().waiting, 102);

    // Beyond the limit nothing grows, and every loss is counted.
    for round in 51..=1000 {
        image.apply([switch(point("a", 1), round)]);
    }
    let overload = blocked.overload();
    assert_eq!((overload.waiting, overload.lost), (102, 950));
    let states = drain(&mut blocked);
    let of_first: Vec<_> = states
        .iter()
        .filter(|state| state.point == point("a", 1))
        .filter_map(number)
        .collect();
    // Every change up to the limit, in order, and in the end the latest.
    let mut expected: Vec<u64> = (0..50).collect();
    expected.push(1000);
    assert_eq!(of_first, expected);
}

#[test]
fn a_state_point_keeps_every_change_of_availability() {
    let image = ProcessImage::new([point("a", 1)]);
    image.apply([switch(point("a", 1), 1)]);
    let mut subscription = image.subscribe("test", 100);
    image.disconnected("a");
    image.connected("a");
    image.apply([switch(point("a", 1), 1)]);

    let seen: Vec<_> = drain(&mut subscription)
        .iter()
        .map(|state| state.availability)
        .collect();
    let expected = [
        Availability::Current,
        Availability::Disconnected,
        Availability::Current,
    ];
    assert_eq!(seen, expected);
}

#[test]
fn a_lost_partner_takes_no_room_for_measured_points() {
    let points = [point("a", 0), point("a", 1), point("a", 2)];
    let image = ProcessImage::new(points.clone());
    let [state, one, two] = points;
    image.apply([
        switch(state.clone(), 0),
        update(one.clone(), 1),
        update(two.clone(), 1),
    ]);
    let mut subscription = image.subscribe("test", 4);
    image.disconnected("a");
    image.connected("a");
    image.apply([
        switch(state.clone(), 0),
        update(one.clone(), 2),
        update(two.clone(), 2),
    ]);
    // The state point was lost and came back; two more changes still fit.
    image.apply([switch(state.clone(), 1), switch(state.clone(), 2)]);
    let overload = subscription.overload();
    assert_eq!((overload.waiting, overload.lost), (7, 0));
    let states = drain(&mut subscription);
    let measured: Vec<_> = states
        .iter()
        .filter(|s| s.point != state)
        .map(|s| (s.availability, value(s)))
        .collect();
    assert_eq!(measured, [(Availability::Current, Some(2)); 2]);
}

#[test]
fn a_repeated_state_leaves_the_waiting_change_as_it_was() {
    let image = ProcessImage::new([point("a", 1)]);
    let mut subscription = image.subscribe("test", 100);
    drain(&mut subscription);
    let change = PointUpdate {
        received_at: UNIX_EPOCH + Duration::from_secs(100),
        source_time: None,
        ..switch(point("a", 1), 1)
    };
    let again = PointUpdate {
        cause: Cause::Integrity,
        received_at: UNIX_EPOCH + Duration::from_secs(1900),
        ..change.clone()
    };
    image.apply([change.clone()]);
    image.apply([again]);
    let states = drain(&mut subscription);
    assert_eq!(states.len(), 1);
    assert_eq!(states[0].last.as_ref(), Some(&change));
    assert_eq!(subscription.overload().replaced, 1);
}

#[test]
fn a_blocked_output_does_not_hold_the_others_back() {
    let points: Vec<_> = (0..100).map(|number| point("a", number)).collect();
    let image = ProcessImage::new(points.clone());
    let blocked = image.subscribe("blocked", 1_000);
    let mut working = image.subscribe("working", 1_000);
    drain(&mut working);
    let started = std::time::Instant::now();
    for (round, point) in (0..5_000).zip(points.iter().cycle()) {
        image.apply([switch(point.clone(), round)]);
        let got = working.try_recv().unwrap();
        assert_eq!(number(&got), Some(u64::from(round)));
    }
    // Many times what this takes; waiting for the blocked one would not fit.
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(blocked.overload().lost > 0);
}

#[test]
fn without_room_for_further_changes_the_latest_still_arrives() {
    let points = [point("a", 1), point("a", 2), point("a", 3)];
    let image = ProcessImage::new(points.clone());
    image.apply(points.clone().map(|point| switch(point, 1)));
    let mut subscription = image.subscribe("test", 0);
    image.disconnected("a");

    let overload = subscription.overload();
    assert_eq!((overload.waiting, overload.lost), (3, 3));
    for state in drain(&mut subscription) {
        assert_eq!(state.validity(), Validity::NotValid, "{}", state.point);
    }
}

#[test]
fn a_state_has_two_bits() {
    assert_eq!(State::new(3).map(State::bits), Some(3));
    assert_eq!(State::new(4), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_subscription_in_the_middle_of_changes_has_no_gap() {
    const LAST: u32 = 20_000;
    let image = ProcessImage::new([point("a", 1)]);
    let writing = {
        let image = Arc::clone(&image);
        std::thread::spawn(move || {
            for round in 1..=LAST {
                image.apply([switch(point("a", 1), round)]);
            }
        })
    };
    while image.get(&point("a", 1)).unwrap().last.is_none() {
        std::thread::yield_now();
    }
    let mut subscription = image.subscribe("test", LAST as usize);
    let mut expected = number(&subscription.recv().await.unwrap()).unwrap();
    while expected < u64::from(LAST) {
        let next = number(&subscription.recv().await.unwrap()).unwrap();
        expected += 1;
        assert_eq!(next, expected);
    }
    writing.join().unwrap();
}

#[tokio::test]
async fn a_subscription_ends_with_the_image() {
    let image = ProcessImage::new([point("a", 1)]);
    let mut subscription = image.subscribe("test", 10);
    assert!(subscription.recv().await.is_some());
    let waiting = tokio::spawn(async move { subscription.recv().await });
    tokio::task::yield_now().await;
    drop(image);
    assert_eq!(waiting.await.unwrap(), None);
}

#[tokio::test]
async fn what_was_published_in_one_step_is_taken_in_one() {
    let points = [point("a", 1), point("a", 2)];
    let image = ProcessImage::new(points.clone());
    let mut subscription = image.subscribe("test", 10);
    assert_eq!(subscription.recv_all().await.unwrap().len(), 2);
    image.apply(points.clone().map(|point| update(point, 1)));
    image.disconnected("a");
    // Both steps, each whole: the values gave way to the loss.
    let states = subscription.recv_all().await.unwrap();
    let lost = |state: &PointState| state.availability == Availability::Disconnected;
    assert!(states.len() == 2 && states.iter().all(lost));
    drop(image);
    assert_eq!(subscription.recv_all().await, None);
}

#[tokio::test]
async fn a_point_that_is_skipped_takes_no_room_and_loses_nothing() {
    let (a, b) = (PointId::new("p", "D", "a"), PointId::new("p", "D", "b"));
    let image = ProcessImage::new([a.clone(), b.clone()]);
    let skip = [a.clone()].into_iter().collect();
    let mut subscription = image.subscribe_without("out", None, 0, skip);
    for bits in [1, 2, 3] {
        image.apply([PointUpdate {
            point: a.clone(),
            value: Value::State(State::new(bits).unwrap()),
            quality: Quality {
                validity: Validity::Valid,
                origin: Origin::Telemetered,
                normal_value: false,
                time_valid: false,
            },
            source_time: None,
            received_at: std::time::SystemTime::UNIX_EPOCH,
            cause: Cause::Change,
        }]);
    }
    assert_eq!(subscription.overload().lost, 0);
    let only = subscription.try_recv().unwrap();
    assert_eq!(only.point, b);
    assert!(subscription.try_recv().is_none());
}
