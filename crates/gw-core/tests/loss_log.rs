//! The warnings about lost state changes. On its own, in one process: `tracing`
//! remembers for each call whether anyone listens, and a test that warns
//! beside this one without listening could switch the warning off for both.

use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use gw_core::image::ProcessImage;
use gw_core::point::{Cause, Origin, PointId, PointUpdate, Quality, State, Validity, Value};

/// Notes the number of losses every warning names.
struct Losses(Arc<Mutex<Vec<u64>>>);

impl tracing::Subscriber for Losses {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut Noting(&self.0));
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

struct Noting<'a>(&'a Mutex<Vec<u64>>);

impl tracing::field::Visit for Noting<'_> {
    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        if field.name() == "lost" {
            self.0.lock().unwrap().push(value);
        }
    }
    fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
}

fn switch(point: &PointId, number: u8) -> PointUpdate {
    PointUpdate {
        point: point.clone(),
        value: Value::State(State::new(number % 4).unwrap()),
        quality: Quality {
            validity: Validity::Valid,
            origin: Origin::Telemetered,
            normal_value: false,
            time_valid: true,
        },
        source_time: Some(UNIX_EPOCH),
        received_at: UNIX_EPOCH,
        cause: Cause::Change,
    }
}

#[test]
fn losses_are_logged_at_once_and_summed_up_later() {
    let noted = Arc::default();
    tracing::subscriber::with_default(Losses(Arc::clone(&noted)), || {
        let point = PointId::new("a", "D", "p");
        let image = ProcessImage::new([point.clone()]);
        let mut blocked = image.subscribe("blocked", 0);
        for number in 0..100 {
            image.apply([switch(&point, number)]);
        }
        assert_eq!(*noted.lock().unwrap(), [1]);
        while blocked.try_recv().is_some() {}
    });
    assert_eq!(*noted.lock().unwrap(), [1, 99]);
}
