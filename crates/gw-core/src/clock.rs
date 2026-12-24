//! Clocks. TASE.2 does not synchronise them, so a partner's timestamps are held
//! against when they arrived, and our own clock against an NTP server. Times are
//! judged, never changed.

pub mod ntp;

use std::time::Duration;

use tokio::sync::watch;
use tokio::time::{Instant, MissedTickBehavior, interval};
use tracing::{info, warn};

use crate::config::Clock;
use crate::point::{Cause, PointUpdate, Timestamp};

/// How long the server has to answer.
const NTP_WAIT: Duration = Duration::from_secs(5);
/// Questions without an answer in a row before it is said that our clock cannot
/// be checked.
const UNANSWERED: u32 = 3;

/// What is known of the gateway's own clock.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Own {
    /// How far ahead of the server it was at its last answer.
    pub offset_us: Option<i64>,
    /// That was further than tolerated.
    pub off: bool,
    pub answered: Option<Instant>,
}

/// Holds our clock against the server of `settings` for as long as anybody
/// wants to know.
pub async fn watch_own(settings: Clock, told: watch::Sender<Own>) {
    let mut look = interval(settings.every);
    look.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut unanswered = 0;
    loop {
        look.tick().await;
        let server = settings.server.as_str();
        match ntp::ask(server, NTP_WAIT).await {
            Ok(offset_us) => {
                if unanswered >= UNANSWERED {
                    info!(server, "the gateway's clock can be checked again");
                }
                unanswered = 0;
                let off = u128::from(offset_us.unsigned_abs()) > settings.max_offset.as_micros();
                let offset_ms = offset_us / 1_000;
                if off && !told.borrow().off {
                    warn!(
                        offset_ms,
                        "the gateway's clock is off: partner times are judged against it"
                    );
                } else if !off && told.borrow().off {
                    info!(offset_ms, "the gateway's clock is right again");
                }
                told.send_replace(Own {
                    offset_us: Some(offset_us),
                    off,
                    answered: Some(Instant::now()),
                });
            }
            Err(error) => {
                unanswered += 1;
                if unanswered == UNANSWERED {
                    warn!(server, %error, "the gateway's clock cannot be checked");
                }
            }
        }
        if told.is_closed() {
            return;
        }
    }
}

/// Reports in a row with times that cannot be right before the partner is said
/// to be off: one of them may be a change of quality only, with an old time.
const IN_A_ROW: u32 = 3;

/// How far `time` is after `from`, in milliseconds; negative if before.
fn millis_after(time: Timestamp, from: Timestamp) -> i64 {
    let millis = |span: Duration| i64::try_from(span.as_millis()).unwrap_or(i64::MAX);
    match time.duration_since(from) {
        Ok(after) => millis(after),
        Err(before) => -millis(before.duration()),
    }
}

/// What a report says about the partner's times.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Judgement {
    /// The newest time of a change minus when it arrived, in milliseconds; none
    /// without a change with a time.
    pub offset_ms: Option<i64>,
    /// Values with a time further ahead than tolerated.
    pub future: u64,
    /// Whether the partner's times are off; `None` while this does not say.
    pub off: Option<bool>,
}

/// Judges what one partner reports.
///
/// A time ahead of its arrival is wrong whatever the value. An old time is not:
/// a value may not have changed for days. So being behind is judged by the
/// newest time among the changes of a report, which should be about now.
#[derive(Debug, Clone)]
pub struct Judge {
    ahead_ms: i64,
    /// Also what a report may lie at the partner before it is sent.
    behind_ms: i64,
    off_in_a_row: u32,
}

impl Judge {
    /// `tolerance` either way; `held_back` is how long the partner may collect
    /// changes before it reports them.
    pub fn new(tolerance: Duration, held_back: Duration) -> Self {
        let millis = |span: Duration| i64::try_from(span.as_millis()).unwrap_or(i64::MAX);
        Self {
            ahead_ms: millis(tolerance),
            behind_ms: millis(tolerance.saturating_add(held_back)),
            off_in_a_row: 0,
        }
    }

    /// What the values of one report say.
    pub fn judge(&mut self, updates: &[PointUpdate]) -> Judgement {
        let mut judgement = Judgement::default();
        for update in updates {
            let Some(time) = update.source_time else {
                continue;
            };
            let after = millis_after(time, update.received_at);
            if after > self.ahead_ms {
                judgement.future += 1;
            }
            if update.cause == Cause::Change {
                judgement.offset_ms = judgement.offset_ms.max(Some(after));
            }
        }
        let behind = judgement
            .offset_ms
            .is_some_and(|after| after < -self.behind_ms);
        if judgement.future > 0 || behind {
            self.off_in_a_row = self.off_in_a_row.saturating_add(1);
            judgement.off = (self.off_in_a_row >= IN_A_ROW).then_some(true);
        } else if judgement.offset_ms.is_some() {
            self.off_in_a_row = 0;
            judgement.off = Some(false);
        }
        judgement
    }

    /// A new connection: what was seen on the last one does not count towards
    /// three in a row.
    pub fn reset(&mut self) {
        self.off_in_a_row = 0;
    }
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use super::*;
    use crate::point::{Origin, PointId, Quality, Validity, Value};

    const NOW: u64 = 1_000_000;

    fn update(seconds_off: i64, cause: Cause) -> PointUpdate {
        let received_at = UNIX_EPOCH + Duration::from_secs(NOW);
        let time = UNIX_EPOCH + Duration::from_secs(NOW.checked_add_signed(seconds_off).unwrap());
        PointUpdate {
            point: PointId::new("north", "D", "p"),
            value: Value::Real(1.0),
            quality: Quality {
                validity: Validity::Valid,
                origin: Origin::Telemetered,
                normal_value: false,
                time_valid: true,
            },
            source_time: Some(time),
            received_at,
            cause,
        }
    }

    fn judge() -> Judge {
        Judge::new(Duration::from_secs(60), Duration::from_secs(10))
    }

    #[test]
    fn five_minutes_off_either_way_is_said_after_three_reports() {
        for off in [-300, 300] {
            let mut judge = judge();
            let report = [update(off, Cause::Change)];
            for told in [None, None, Some(true), Some(true)] {
                let judgement = judge.judge(&report);
                assert_eq!(judgement.off, told, "{off}");
                assert_eq!(judgement.offset_ms, Some(off * 1_000));
                assert_eq!(judgement.future, u64::from(off > 0));
            }
            let right = judge.judge(&[update(-1, Cause::Change)]);
            assert_eq!(right.off, Some(false));
            assert_eq!(judge.judge(&report).off, None, "counted anew");
        }
    }

    #[test]
    fn old_times_are_right_for_what_has_not_changed() {
        let mut judge = judge();
        for _ in 0..5 {
            // Read, or sent with the rest: says nothing.
            let old = [update(-86_400, Cause::Read), update(-300, Cause::Integrity)];
            assert_eq!(judge.judge(&old), Judgement::default());
            // Next to a change of now.
            let report = [update(-86_400, Cause::Change), update(-2, Cause::Change)];
            assert_eq!(judge.judge(&report).off, Some(false));
        }
    }

    #[test]
    fn what_the_partner_may_hold_back_and_what_is_tolerated_is_right() {
        let mut judge = judge();
        for off in [-70, 60, 0] {
            assert_eq!(judge.judge(&[update(off, Cause::Change)]).off, Some(false));
        }
        for off in [-71, 61] {
            assert_eq!(judge.judge(&[update(off, Cause::Change)]).off, None);
        }
        // A time ahead is wrong also where the value was only read.
        judge.reset();
        let read = [update(61, Cause::Read)];
        assert_eq!(judge.judge(&read).future, 1);
        assert_eq!(judge.judge(&read).off, None);
        assert_eq!(judge.judge(&read).off, Some(true));
    }

    #[test]
    fn a_new_connection_starts_counting_anew() {
        let mut judge = judge();
        let report = [update(-300, Cause::Change)];
        judge.judge(&report);
        judge.judge(&report);
        judge.reset();
        assert_eq!(judge.judge(&report).off, None);
    }
}
