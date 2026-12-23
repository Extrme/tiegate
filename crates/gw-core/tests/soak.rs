//! The load target for a long time: 5,000 points and 500 changes a second,
//! with two subscribers, one of which hardly reads. The memory of the process
//! must not grow. Run with a release build on Linux:
//!
//! ```text
//! TIEGATE_SOAK_SECONDS=3600 cargo test --release -p gw-core --test soak -- --ignored --nocapture
//! ```

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use gw_core::image::ProcessImage;
use gw_core::synthetic::{self, Disconnect, Settings, Synthetic};

/// Memory held by the process, in kilobytes. Linux only.
fn resident() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with("VmRSS:"))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "takes as long as TIEGATE_SOAK_SECONDS says"]
async fn the_load_target_does_not_grow_memory() {
    let seconds: u64 = std::env::var("TIEGATE_SOAK_SECONDS")
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or(60);
    let points = synthetic::points("load", 5_000);
    let image = ProcessImage::new(points.iter().map(|p| p.id.clone()));
    let source = Synthetic::new(
        points,
        Settings {
            seed: 1,
            changes_per_second: 500,
            disconnect: Some(Disconnect {
                every: Duration::from_secs(60),
                lasting: Duration::from_secs(5),
            }),
        },
    );

    let mut reading = image.subscribe(10_000);
    let read = Arc::new(AtomicU64::new(0));
    let count = Arc::clone(&read);
    tokio::spawn(async move {
        while reading.recv().await.is_some() {
            count.fetch_add(1, Ordering::Relaxed);
        }
    });
    let mut stuck = image.subscribe(10_000);
    let running = tokio::spawn(source.run(Arc::clone(&image)));

    // Let the queues reach their size first.
    let warm_up = (seconds / 6).clamp(1, 300);
    tokio::time::sleep(Duration::from_secs(warm_up)).await;
    let before = resident();
    let mut largest = before;
    for passed in (warm_up..seconds).step_by(10) {
        tokio::time::sleep(Duration::from_secs(10.min(seconds - passed))).await;
        largest = largest.max(resident());
    }
    running.abort();

    let read = read.load(Ordering::Relaxed);
    println!(
        "read {read}, lost by the stuck subscriber {}, resident {before:?} kB at the start, \
         {largest:?} kB at most",
        stuck.lost()
    );
    assert!(read >= seconds * 450, "{read}");
    assert!(stuck.try_recv().is_some());
    if let (Some(before), Some(largest)) = (before, largest) {
        assert!(
            largest < before + 20_000,
            "{before} kB grew to {largest} kB"
        );
    }
}
