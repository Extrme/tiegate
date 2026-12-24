//! `gatewayd run` from the partner to both outputs: a short load run. Needs
//! Docker for the MQTT broker.

mod common;

use std::path::Path;

use common::{Load, run};

#[tokio::test(flavor = "multi_thread")]
async fn what_the_partner_changes_reaches_both_outputs() {
    let load = Load {
        points: 200,
        rate: 200,
        seconds: 5,
        mqtt: true,
        buffer_time_s: 1,
    };
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join("run");
    let report = run(&load, &folder).await;
    assert_eq!(report.measured + report.states, 1000);
    assert_eq!(report.lost_at_partner, 0);
    assert_eq!(report.outputs.len(), 2);
    for output in &report.outputs {
        let name = output.name;
        assert_eq!(output.states, report.states, "{name}");
        // Values that came twice within the buffer time are replaced.
        assert!(output.measured > report.measured / 2, "{name}");
        assert!(output.measured <= report.measured, "{name}");
        assert!((0..20_000).contains(&output.median_ms), "{name}");
    }
}
