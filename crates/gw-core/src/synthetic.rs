//! A source of invented values for the configured points, so that the outputs
//! can be built and put under load without a partner. The same seed gives the
//! same changes in the same order. Which of them fall into the time a partner
//! is lost, and are refused, depends on the clock.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::{Instant, MissedTickBehavior, interval};

use crate::config::{Point, PointKind};
use crate::image::ProcessImage;
use crate::point::{
    Cause, Origin, PointId, PointUpdate, Quality, State, Timestamp, Validity, Value,
};

/// How often values are handed to the image.
const TICK: Duration = Duration::from_millis(100);

/// Every validity, origin and pair of flags.
pub const QUALITIES: usize = 64;

#[derive(Debug, Clone)]
pub struct Settings {
    pub seed: u64,
    pub changes_per_second: u32,
    /// Lose one partner after another now and then.
    pub disconnect: Option<Disconnect>,
}

#[derive(Debug, Clone, Copy)]
pub struct Disconnect {
    /// How long everyone is connected before the next partner is lost.
    pub every: Duration,
    pub lasting: Duration,
}

/// Points of all kinds in turn, for a given partner.
pub fn points(partner: &str, count: usize) -> Vec<Point> {
    (0..count)
        .map(|number| {
            let kind = match number % 3 {
                0 => PointKind::Real,
                1 => PointKind::Discrete,
                _ => PointKind::State,
            };
            let id = PointId::new(partner, "SYNTHETIC", &format!("point{number:05}"));
            Point::new(id, kind)
        })
        .collect()
}

#[derive(Debug)]
pub struct Synthetic {
    points: Vec<Point>,
    /// What each point stands at, once it has a value.
    current: Vec<Option<(Value, Quality)>>,
    settings: Settings,
    random: u64,
    /// Values made so far, which also chooses the next quality.
    made: u64,
}

/// The quality of the given number: all of them in turn.
pub fn quality(number: u64) -> Quality {
    let validity = match number % 4 {
        0 => Validity::Valid,
        1 => Validity::Held,
        2 => Validity::Suspect,
        _ => Validity::NotValid,
    };
    let origin = match number / 4 % 4 {
        0 => Origin::Telemetered,
        1 => Origin::Calculated,
        2 => Origin::Entered,
        _ => Origin::Estimated,
    };
    Quality {
        validity,
        origin,
        normal_value: number / 16 % 2 == 1,
        time_valid: (number / 32).is_multiple_of(2),
    }
}

impl Synthetic {
    pub fn new(points: Vec<Point>, settings: Settings) -> Self {
        let random = settings.seed;
        Self {
            current: vec![None; points.len()],
            points,
            settings,
            random,
            made: 0,
        }
    }

    /// The next random number (SplitMix64).
    fn random(&mut self) -> u64 {
        self.random = self.random.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.random;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Gives the point at `at` a new value and quality.
    fn advance(&mut self, at: usize) -> Option<()> {
        let random = self.random();
        // Small numbers, so that they are easy to recognise.
        let small = u16::try_from(random % 10_000).unwrap_or(0);
        let value = match self.points.get(at)?.kind {
            PointKind::Real => Value::Real(f32::from(small) / 10.0),
            PointKind::Discrete => Value::Discrete(i32::from(small % 100)),
            PointKind::State => {
                State::new(u8::try_from(random % 4).unwrap_or(0)).map(Value::State)?
            }
        };
        let quality = quality(self.made);
        self.made += 1;
        *self.current.get_mut(at)? = Some((value, quality));
        Some(())
    }

    fn update(&self, at: usize, cause: Cause, now: Timestamp) -> Option<PointUpdate> {
        let (value, quality) = (*self.current.get(at)?)?;
        Some(PointUpdate {
            point: self.points.get(at)?.id.clone(),
            value,
            quality,
            source_time: quality.time_valid.then_some(now),
            received_at: now,
            cause,
        })
    }

    /// The current value of every point, as after connecting. A point gets its
    /// first one here; later calls make nothing new, so that the sequence of
    /// changes does not depend on when a partner happens to come back.
    pub fn everything(&mut self, now: Timestamp) -> Vec<PointUpdate> {
        (0..self.points.len())
            .filter_map(|at| {
                if self.current.get(at)?.is_none() {
                    self.advance(at)?;
                }
                self.update(at, Cause::Read, now)
            })
            .collect()
    }

    /// Changes of `count` points chosen at random.
    pub fn changes(&mut self, count: usize, now: Timestamp) -> Vec<PointUpdate> {
        let points = self.points.len() as u64;
        if points == 0 {
            return Vec::new();
        }
        (0..count)
            .filter_map(|_| {
                let at = usize::try_from(self.random() % points).ok()?;
                self.advance(at)?;
                self.update(at, Cause::Change, now)
            })
            .collect()
    }

    /// Feeds `image` until the future is dropped.
    pub async fn run(mut self, image: Arc<ProcessImage>) {
        let partners: Vec<String> = {
            let names: BTreeSet<_> = self.points.iter().map(|p| p.id.partner()).collect();
            names.into_iter().map(str::to_owned).collect()
        };
        let rate = u128::from(self.settings.changes_per_second);
        image.apply(self.everything(Timestamp::now()));

        let start = Instant::now();
        let mut ticks = interval(TICK);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut made = 0_u128;
        let mut lost = 0;
        let mut next_loss = self.settings.disconnect.map(|d| start + d.every);
        let mut back: Option<(Instant, &str)> = None;
        loop {
            ticks.tick().await;
            let now = Instant::now();
            if let Some((when, partner)) = back
                && now >= when
            {
                back = None;
                image.connected(partner);
                // As after a new connection, everything arrives again.
                let again = self.everything(Timestamp::now());
                image.apply(again.into_iter().filter(|u| u.point.partner() == partner));
                // Counted from here, so that everyone is connected in between.
                next_loss = self.settings.disconnect.map(|d| now + d.every);
            }
            if let Some(disconnect) = self.settings.disconnect
                && next_loss.is_some_and(|when| now >= when)
                && back.is_none()
                && let Some(partner) = partners.get(lost % partners.len().max(1))
            {
                lost += 1;
                image.disconnected(partner);
                back = Some((now + disconnect.lasting, partner));
            }

            let due = now.duration_since(start).as_millis() * rate / 1000;
            // After a stall, at most a second's worth is made up for.
            let count = due.saturating_sub(made).min(rate);
            made = due;
            let count = usize::try_from(count).unwrap_or(usize::MAX);
            // Values of a lost partner are made and then refused.
            image.apply(self.changes(count, Timestamp::now()));
        }
    }
}
