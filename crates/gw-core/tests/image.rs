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

#[test]
fn a_subscriber_gets_the_image_and_then_the_changes() {
    let image = ProcessImage::new([point("a", 1), point("a", 2)]);
    image.apply([update(point("a", 1), 10)]);

    let mut subscription = image.subscribe(100);
    image.apply([update(point("a", 2), 20), update(point("a", 1), 11)]);

    let states = drain(&mut subscription);
    let seen: Vec<_> = states
        .iter()
        .map(|state| (state.point.name().to_owned(), value(state)))
        .collect();
    let expected = [
        ("p1", Some(10)),
        ("p2", None),
        ("p2", Some(20)),
        ("p1", Some(11)),
    ]
    .map(|(name, value)| (name.to_owned(), value));
    assert_eq!(seen, expected);
    assert_eq!(states[1].availability, Availability::Waiting);
    assert_eq!(states[1].validity(), Validity::NotValid);
    assert_eq!(states[2].validity(), Validity::Valid);
    assert_eq!(subscription.lost(), 0);
}

#[test]
fn a_lost_partner_invalidates_all_its_points_and_keeps_their_values() {
    let image = ProcessImage::new([point("a", 1), point("a", 2), point("b", 1)]);
    image.apply([
        update(point("a", 1), 10),
        update(point("a", 2), 20),
        update(point("b", 1), 30),
    ]);
    let mut subscription = image.subscribe(100);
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
fn beyond_the_capacity_the_latest_of_each_point_still_arrives() {
    let image = ProcessImage::new([point("a", 1)]);
    let mut subscription = image.subscribe(3);
    for value in 0..10 {
        image.apply([update(point("a", 1), value)]);
    }
    assert_eq!(subscription.lost(), 6);
    let values: Vec<_> = drain(&mut subscription).iter().map(value).collect();
    // The image at the start, three changes, and the latest.
    assert_eq!(values, [None, Some(0), Some(1), Some(2), Some(9)]);
}

#[test]
fn a_subscriber_that_is_behind_still_learns_that_a_partner_is_lost() {
    let points = [point("a", 1), point("a", 2), point("a", 3)];
    let image = ProcessImage::new(points.clone());
    let mut subscription = image.subscribe(2);
    image.apply(points.clone().map(|point| update(point, 1)));
    image.disconnected("a");

    let mut last = std::collections::HashMap::new();
    for state in drain(&mut subscription) {
        last.insert(state.point.clone(), state.validity());
    }
    for point in points {
        assert_eq!(last[&point], Validity::NotValid, "{point}");
    }
}

#[test]
fn a_state_has_two_bits() {
    assert_eq!(State::new(3).map(State::bits), Some(3));
    assert_eq!(State::new(4), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_subscription_in_the_middle_of_changes_has_no_gap() {
    const LAST: i32 = 20_000;
    let image = ProcessImage::new([point("a", 1)]);
    let writing = {
        let image = Arc::clone(&image);
        std::thread::spawn(move || {
            for value in 0..=LAST {
                image.apply([update(point("a", 1), value)]);
            }
        })
    };
    while image.get(&point("a", 1)).unwrap().last.is_none() {
        std::thread::yield_now();
    }
    let mut subscription = image.subscribe(LAST as usize + 1);
    let mut expected = value(&subscription.recv().await.unwrap()).unwrap();
    while expected < LAST {
        let next = value(&subscription.recv().await.unwrap()).unwrap();
        expected += 1;
        assert_eq!(next, expected);
    }
    writing.join().unwrap();
}

#[tokio::test]
async fn a_subscription_ends_with_the_image() {
    let image = ProcessImage::new([point("a", 1)]);
    let mut subscription = image.subscribe(10);
    assert!(subscription.recv().await.is_some());
    let waiting = tokio::spawn(async move { subscription.recv().await });
    tokio::task::yield_now().await;
    drop(image);
    assert_eq!(waiting.await.unwrap(), None);
}
