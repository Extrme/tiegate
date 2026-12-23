use std::collections::HashSet;
use std::time::{Duration, UNIX_EPOCH};

use gw_core::config::PointKind;
use gw_core::image::{Availability, ProcessImage};
use gw_core::point::{Cause, PointUpdate, Value};
use gw_core::synthetic::{self, Disconnect, QUALITIES, Settings, Synthetic};

fn settings(seed: u64) -> Settings {
    Settings {
        seed,
        changes_per_second: 500,
        disconnect: None,
    }
}

fn values(updates: &[PointUpdate]) -> Vec<(String, Value)> {
    updates
        .iter()
        .map(|u| (u.point.to_string(), u.value))
        .collect()
}

fn made(seed: u64) -> Vec<(String, Value)> {
    let mut source = Synthetic::new(synthetic::points("a", 30), settings(seed));
    let mut updates = source.everything(UNIX_EPOCH);
    updates.extend(source.changes(100, UNIX_EPOCH));
    values(&updates)
}

#[test]
fn the_same_seed_gives_the_same_values() {
    assert_eq!(made(1), made(1));
    assert_ne!(made(1), made(2));
}

#[test]
fn sending_everything_again_does_not_shift_the_changes() {
    let start = || {
        let mut source = Synthetic::new(synthetic::points("a", 30), settings(1));
        source.everything(UNIX_EPOCH);
        source
    };
    let mut steady = start();
    let mut interrupted = start();
    let mut changes = interrupted.changes(10, UNIX_EPOCH);
    let again = interrupted.everything(UNIX_EPOCH);
    // What is sent again is what the points stand at.
    let last = changes.last().unwrap();
    let repeated = again.iter().find(|u| u.point == last.point).unwrap();
    assert_eq!(repeated.value, last.value);
    changes.extend(interrupted.changes(10, UNIX_EPOCH));
    assert_eq!(values(&changes), values(&steady.changes(20, UNIX_EPOCH)));
}

#[test]
fn every_kind_of_point_and_every_quality_turns_up() {
    let points = synthetic::points("a", 100);
    let mut source = Synthetic::new(points.clone(), settings(1));
    let updates = source.everything(UNIX_EPOCH);
    assert_eq!(updates.len(), 100);
    let mut qualities = HashSet::new();
    for (point, update) in points.iter().zip(&updates) {
        assert_eq!(update.cause, Cause::Read);
        let fits = matches!(
            (point.kind, update.value),
            (PointKind::Real, Value::Real(_))
                | (PointKind::Discrete, Value::Discrete(_))
                | (PointKind::State, Value::State(_))
        );
        assert!(fits, "{:?} {:?}", point.kind, update.value);
        assert_eq!(update.source_time.is_some(), update.quality.time_valid);
        qualities.insert(format!("{:?}", update.quality));
    }
    assert_eq!(qualities.len(), QUALITIES);
}

#[tokio::test(start_paused = true)]
async fn it_keeps_to_its_rate_and_loses_a_partner_now_and_then() {
    let mut points = synthetic::points("a", 10);
    points.extend(synthetic::points("b", 10));
    let image = ProcessImage::new(points.iter().map(|p| p.id.clone()));
    let source = Synthetic::new(
        points,
        Settings {
            disconnect: Some(Disconnect {
                every: Duration::from_secs(10),
                lasting: Duration::from_secs(2),
            }),
            ..settings(1)
        },
    );
    let mut subscription = image.subscribe("test", 100_000);
    let running = tokio::spawn(source.run(std::sync::Arc::clone(&image)));

    let availability = |partner: &str| {
        let point = &synthetic::points(partner, 1)[0].id;
        image.get(point).unwrap().availability
    };
    let pause = |seconds| tokio::time::sleep(Duration::from_secs(seconds));
    // Past the first values of all points.
    tokio::time::sleep(Duration::from_millis(1)).await;
    while subscription.try_recv().is_some() {}
    let before = subscription.overload().replaced;

    pause(9).await;
    assert_eq!(availability("a"), Availability::Current);
    // Every change since is waiting or has replaced one that was.
    let replaced = subscription.overload().replaced - before;
    let mut total = usize::try_from(replaced).unwrap();
    while let Some(state) = subscription.try_recv() {
        assert_eq!(state.last.unwrap().cause, Cause::Change);
        total += 1;
    }
    // 500 a second for 9 seconds, give or take a tick.
    assert!((4400..=4550).contains(&total), "{total}");

    pause(2).await;
    assert_eq!(availability("a"), Availability::Disconnected);
    assert_eq!(availability("b"), Availability::Current);
    pause(2).await;
    assert_eq!(availability("a"), Availability::Current);
    // The next one is the other partner, ten seconds after the first is back.
    pause(10).await;
    assert_eq!(availability("b"), Availability::Disconnected);
    assert_eq!(availability("a"), Availability::Current);
    running.abort();
}
