//! Clocks. TASE.2 does not synchronise them, so a partner's timestamps are held
//! against when they arrived, and our own clock against an NTP server. Times are
//! judged, never changed.

pub mod ntp;

use std::collections::HashMap;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::{Instant, MissedTickBehavior, interval};
use tracing::{info, warn};

use crate::config::Clock;
use crate::point::{Cause, PointId, PointUpdate, Timestamp, Value};

/// How long the server has to answer.
const NTP_WAIT: Duration = Duration::from_secs(5);
/// Questions without an answer in a row before it is said that our clock cannot
/// be checked.
const UNANSWERED: u32 = 3;
/// How long a server that refused is left alone.
const REFUSED_PAUSE: Duration = Duration::from_secs(3600);

/// What is known of the gateway's own clock.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Own {
    /// How far ahead of the server it was at its last answer.
    pub offset_us: Option<i64>,
    /// That was further than tolerated.
    pub off: bool,
    pub answered: Option<Instant>,
    /// Questions since the start that got no usable answer.
    pub unanswered: u64,
}

/// Whether the clock is off, going by one answer. The offset is uncertain by
/// half of the time the answer was under way; where that decides it, `was`
/// stays.
fn is_off(sample: ntp::Sample, tolerated: Duration, was: bool) -> bool {
    let apart = u128::from(sample.offset_us.unsigned_abs());
    let unsure = u128::from(sample.delay_us / 2);
    if apart > tolerated.as_micros() + unsure {
        true
    } else {
        was && apart > tolerated.as_micros()
    }
}

/// Holds our clock against the server of `settings` until the task is ended.
pub async fn watch_own(settings: Clock, told: watch::Sender<Own>) {
    let mut look = interval(settings.every);
    look.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut in_a_row = 0;
    loop {
        look.tick().await;
        let server = settings.server.as_str();
        match ntp::ask(server, NTP_WAIT).await {
            Ok(sample) => {
                if in_a_row >= UNANSWERED {
                    info!(server, "the gateway's clock can be checked again");
                }
                in_a_row = 0;
                let was = told.borrow().off;
                let off = is_off(sample, settings.max_offset, was);
                let offset_ms = sample.offset_us / 1_000;
                if off && !was {
                    warn!(
                        offset_ms,
                        "the gateway's clock is off: partner times are judged against it"
                    );
                } else if was && !off {
                    info!(offset_ms, "the gateway's clock is right again");
                }
                told.send_modify(|own| {
                    own.offset_us = Some(sample.offset_us);
                    own.off = off;
                    own.answered = Some(Instant::now());
                });
            }
            Err(error) => {
                in_a_row += 1;
                if in_a_row == UNANSWERED {
                    warn!(server, %error, "the gateway's clock cannot be checked");
                }
                told.send_modify(|own| own.unanswered += 1);
                if matches!(error, ntp::NtpError::Refused) {
                    look.reset_after(REFUSED_PAUSE.max(settings.every));
                }
            }
        }
    }
}

/// Reports in a row before the partner's times are said to be off, or right
/// again: one report may be chance, and an alarm must not come and go with it.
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
/// newest time among the changes of a report, which should be about now. A
/// report that says of a point the same value and time again has changed its
/// quality only, and that time says nothing about the clock.
#[derive(Debug, Clone)]
pub struct Judge {
    ahead_ms: i64,
    /// Also what a report may lie at the partner before it is sent.
    behind_ms: i64,
    off_in_a_row: u32,
    right_in_a_row: u32,
    /// What was last said of each point.
    last: HashMap<PointId, (Value, Timestamp)>,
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
            right_in_a_row: 0,
            last: HashMap::new(),
        }
    }

    /// What the values of one report say. Until the connection is `live`, what
    /// comes may have waited: then only a time ahead counts, and at once.
    pub fn judge(&mut self, updates: &[PointUpdate], live: bool) -> Judgement {
        let mut judgement = Judgement::default();
        for update in updates {
            let Some(time) = update.source_time else {
                continue;
            };
            let after = millis_after(time, update.received_at);
            if after > self.ahead_ms {
                judgement.future += 1;
            }
            let said = (update.value, time);
            let before = self.last.insert(update.point.clone(), said);
            if live && update.cause == Cause::Change && before != Some(said) {
                judgement.offset_ms = judgement.offset_ms.max(Some(after));
            }
        }
        let behind = judgement
            .offset_ms
            .is_some_and(|after| after < -self.behind_ms);
        if judgement.future > 0 || behind {
            self.right_in_a_row = 0;
            self.off_in_a_row = self.off_in_a_row.saturating_add(1);
            judgement.off = (!live || self.off_in_a_row >= IN_A_ROW).then_some(true);
        } else if judgement.offset_ms.is_some() {
            self.off_in_a_row = 0;
            self.right_in_a_row = self.right_in_a_row.saturating_add(1);
            judgement.off = (self.right_in_a_row >= IN_A_ROW).then_some(false);
        }
        judgement
    }

    /// A new connection: what was seen on the last one does not count towards
    /// three in a row.
    pub fn reset(&mut self) {
        self.off_in_a_row = 0;
        self.right_in_a_row = 0;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use tokio::net::UdpSocket;
    use tokio::time::timeout;

    use super::*;
    use crate::point::{Origin, Quality, Validity};

    const NOW: u64 = 1_000_000;

    /// A new value each time.
    fn update(seconds_off: i64, cause: Cause) -> PointUpdate {
        static NEXT: AtomicU16 = AtomicU16::new(0);
        let value = f32::from(NEXT.fetch_add(1, Ordering::Relaxed));
        let received_at = UNIX_EPOCH + Duration::from_secs(NOW);
        let time = UNIX_EPOCH + Duration::from_secs(NOW.checked_add_signed(seconds_off).unwrap());
        PointUpdate {
            point: PointId::new("north", "D", "p"),
            value: Value::Real(value),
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

    fn said(judge: &mut Judge, seconds_off: i64) -> Judgement {
        judge.judge(&[update(seconds_off, Cause::Change)], true)
    }

    #[test]
    fn five_minutes_off_either_way_is_said_after_three_reports() {
        for off in [-300, 300] {
            let mut judge = judge();
            for told in [None, None, Some(true), Some(true)] {
                let judgement = said(&mut judge, off);
                assert_eq!(judgement.off, told, "{off}");
                assert_eq!(judgement.offset_ms, Some(off * 1_000));
                assert_eq!(judgement.future, u64::from(off > 0));
            }
            // Right again just as slowly.
            for told in [None, None, Some(false)] {
                assert_eq!(said(&mut judge, -1).off, told);
            }
            assert_eq!(said(&mut judge, off).off, None, "counted anew");
        }
    }

    #[test]
    fn old_times_are_right_for_what_has_not_changed() {
        let mut judge = judge();
        for round in 0..5 {
            // Read, or sent with the rest: says nothing.
            let old = [update(-86_400, Cause::Read), update(-300, Cause::Integrity)];
            assert_eq!(judge.judge(&old, true), Judgement::default());
            // Next to a change of now.
            let report = [update(-86_400, Cause::Change), update(-2, Cause::Change)];
            let told = judge.judge(&report, true).off;
            assert_eq!(told, (round >= 2).then_some(false));
        }
    }

    /// A telemetry that comes and goes leaves value and time as they were.
    #[test]
    fn a_change_of_quality_only_says_nothing_about_the_clock() {
        let mut judge = judge();
        let mut read = update(-86_400, Cause::Read);
        judge.judge(std::slice::from_ref(&read), false);
        read.cause = Cause::Change;
        for validity in [Validity::NotValid, Validity::Valid, Validity::NotValid] {
            read.quality.validity = validity;
            let judgement = judge.judge(std::slice::from_ref(&read), true);
            assert_eq!(judgement, Judgement::default());
        }
        // A new value with that old time is another matter.
        for told in [None, None, Some(true)] {
            assert_eq!(said(&mut judge, -86_400).off, told);
        }
    }

    #[test]
    fn what_the_partner_may_hold_back_and_what_is_tolerated_is_right() {
        let mut judge = judge();
        for off in [-70, 60, 0] {
            assert!(said(&mut judge, off).off != Some(true), "{off}");
        }
        for off in [-71, 61] {
            assert_eq!(said(&mut judge, off).off, None, "{off}");
        }
    }

    #[test]
    fn until_the_connection_is_up_only_a_time_ahead_counts_and_at_once() {
        let mut judge = judge();
        let waited = judge.judge(&[update(-300, Cause::Change)], false);
        assert_eq!(waited, Judgement::default());
        let ahead = judge.judge(&[update(61, Cause::Read)], false);
        assert_eq!((ahead.future, ahead.off), (1, Some(true)));
        let right = judge.judge(&[update(0, Cause::Read)], false);
        assert_eq!(right, Judgement::default());
    }

    #[test]
    fn a_new_connection_starts_counting_anew() {
        let mut judge = judge();
        said(&mut judge, -300);
        said(&mut judge, -300);
        judge.reset();
        assert_eq!(said(&mut judge, -300).off, None);
    }

    #[test]
    fn what_the_way_to_the_server_may_explain_does_not_decide() {
        let tolerated = Duration::from_secs(1);
        let sample = |offset_us, delay_us| ntp::Sample {
            offset_us,
            delay_us,
        };
        // One way of 2.5 s: the clock may well be right.
        assert!(!is_off(sample(1_250_000, 2_500_000), tolerated, false));
        assert!(is_off(sample(1_250_000, 2_500_000), tolerated, true));
        assert!(is_off(sample(-20_000_000, 2_500_000), tolerated, false));
        assert!(is_off(sample(1_250_000, 1_000), tolerated, false));
        assert!(!is_off(sample(900_000, 2_500_000), tolerated, true));
    }

    #[tokio::test]
    async fn our_clock_is_watched_until_it_is_right_again_or_nobody_answers() {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let settings = Clock {
            server: server.local_addr().unwrap().to_string(),
            max_offset: Duration::from_secs(10),
            every: Duration::from_millis(10),
        };
        let ahead = Arc::new(AtomicU64::new(60));
        let serving = tokio::spawn({
            let ahead = Arc::clone(&ahead);
            async move {
                let mut question = [0; 128];
                loop {
                    let (_, from) = server.recv_from(&mut question).await.unwrap();
                    let seconds = ahead.load(Ordering::Relaxed);
                    let now = SystemTime::now() + Duration::from_secs(seconds);
                    let mut reply = ntp::tests::answer(&question, now, now);
                    // No seconds stands for a server that does not know itself.
                    if seconds == 0 {
                        reply[1] = 16;
                    }
                    server.send_to(&reply, from).await.unwrap();
                }
            }
        });
        let (told, mut own) = watch::channel(Own::default());
        let watching = tokio::spawn(watch_own(settings, told));
        let limit = Duration::from_secs(20);
        let off = timeout(limit, own.wait_for(|own| own.off)).await;
        let offset_us = off.unwrap().unwrap().offset_us.unwrap();
        assert!((-61_000_000..-59_000_000).contains(&offset_us));

        ahead.store(1, Ordering::Relaxed);
        let right = own.wait_for(|own| !own.off && own.unanswered == 0);
        timeout(limit, right).await.unwrap().unwrap();

        ahead.store(0, Ordering::Relaxed);
        let lost = own.wait_for(|own| own.unanswered >= u64::from(UNANSWERED));
        assert!(
            timeout(limit, lost)
                .await
                .unwrap()
                .unwrap()
                .answered
                .is_some()
        );
        watching.abort();
        serving.abort();
    }
}
