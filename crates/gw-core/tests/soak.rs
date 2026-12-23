//! The load target for a long time: 5,000 points and 500 changes a second,
//! with two subscribers, one of which hardly reads. The changes have to arrive
//! at that rate and the memory of the process must not grow. Run with a
//! release build on Linux:
//!
//! ```text
//! TIEGATE_SOAK_SECONDS=3600 cargo test --release -p gw-core --test soak -- --ignored --nocapture
//! ```

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use gw_core::image::{Availability, ProcessImage};
use gw_core::point::Cause;
use gw_core::synthetic::{self, Disconnect, Settings, Synthetic};
use tokio::time::Instant;

const RATE: u32 = 500;
const CONNECTED: Duration = Duration::from_secs(55);
const LOST: Duration = Duration::from_secs(5);

/// Memory held by the process, in kilobytes.
fn resident() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").expect("this test needs Linux");
    let line = status.lines().find(|line| line.starts_with("VmRSS:"));
    line.and_then(|line| line.split_whitespace().nth(1)?.parse().ok())
        .expect("no resident size")
}

fn average(samples: &[u64]) -> u64 {
    samples.iter().sum::<u64>() / samples.len().max(1) as u64
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "takes as long as TIEGATE_SOAK_SECONDS says"]
async fn the_load_target_does_not_grow_memory() {
    let seconds: u64 = std::env::var("TIEGATE_SOAK_SECONDS")
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or(150);
    assert!(seconds >= 150, "too short to lose the partner and measure");
    let points = synthetic::points("load", 5_000);
    let image = ProcessImage::new(points.iter().map(|p| p.id.clone()));
    let source = Synthetic::new(
        points,
        Settings {
            seed: 1,
            changes_per_second: RATE,
            disconnect: Some(Disconnect {
                every: CONNECTED,
                lasting: LOST,
            }),
        },
    );

    let mut reading = image.subscribe("reading", 10_000);
    let changes = Arc::new(AtomicU64::new(0));
    let count = Arc::clone(&changes);
    let reader = tokio::spawn(async move {
        while let Some(state) = reading.recv().await {
            let change = state.availability == Availability::Current
                && state.last.is_some_and(|u| u.cause == Cause::Change);
            if change {
                count.fetch_add(1, Ordering::Relaxed);
            }
        }
        reading.overload()
    });
    let mut stuck = image.subscribe("stuck", 10_000);
    let start = Instant::now();
    let running = tokio::spawn(source.run(Arc::clone(&image)));

    // Let the queues reach their size first.
    let warm_up = (seconds / 6).clamp(70, 300);
    tokio::time::sleep(Duration::from_secs(warm_up)).await;
    let mut samples = Vec::new();
    for passed in (warm_up..seconds).step_by(10) {
        tokio::time::sleep(Duration::from_secs(10.min(seconds - passed))).await;
        samples.push(resident());
    }
    assert!(!running.is_finished(), "the source stopped");
    let elapsed = start.elapsed();
    running.abort();
    let changes = changes.load(Ordering::Relaxed);

    // The time the partner was there, give or take the last loss.
    let cycle = (CONNECTED + LOST).as_secs_f64();
    let share = CONNECTED.as_secs_f64() / cycle;
    let expected = f64::from(RATE) * elapsed.as_secs_f64() * share;
    let tail = (samples.len() / 6).max(1);
    let early = average(&samples[..tail]);
    let late = average(&samples[samples.len() - tail..]);

    // The reader is done once the image is gone.
    drop(image);
    let reader = reader.await.unwrap();
    let held = stuck.overload();
    println!(
        "{changes} changes read of {expected:.0} expected; reader {reader:?}; \
         stuck {held:?}; resident {early} kB early, {late} kB late, {} kB at most",
        samples.iter().max().copied().unwrap_or(0),
    );
    // A change that was replaced before the reader got to it has arrived too.
    let arrived = changes + reader.replaced;
    assert!(arrived as f64 > expected * 0.97, "{arrived} of {expected}");
    assert_eq!(reader.lost, 0);
    // What the stuck subscriber holds is bounded by points and limit.
    assert!(held.waiting <= 15_000, "{held:?}");
    assert!(stuck.try_recv().is_some());
    assert!(late < early + 2_000, "{early} kB grew to {late} kB");
}
