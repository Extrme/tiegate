//! Feeds the process image and the partner status from the client of one
//! partner, and tells that client what the configuration says of the partner.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tase2_client::check::{Expected, Refusal, Version};
use tase2_client::point::{Flags, Number, Source, Validity as Said};
use tase2_client::reports::{Cause as Why, Update};
use tase2_client::session::{Backoff, Event, Mapped, Settings, State as Reached};
use tase2_client::tls::{Material, Tls, TlsError};
use tase2_mms::connection::Options;
use tase2_mms::initiate::Limits;
use tase2_mms::variable::ObjectName;
use tase2_osi::association::AssociationConfig;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::clock::Judge;
use crate::config::{self, Partner, PartnerLimits, Security, Tase2Version};
use crate::image::ProcessImage;
use crate::point::{
    Cause, Origin, PointId, PointUpdate, Quality, State, Timestamp, Validity, Value,
};
use crate::status::{ConnectionState, PartnerStatus};

/// The name a point has at its partner; an empty domain means none.
fn name_at_partner(point: &PointId) -> ObjectName {
    match point.domain() {
        "" => ObjectName::Vmd(point.name().to_owned()),
        domain => ObjectName::domain(domain, point.name()),
    }
}

/// The points of the list that are this partner's.
fn of_partner<'a>(
    partner: &'a str,
    points: &'a [config::Point],
) -> impl Iterator<Item = &'a config::Point> {
    points
        .iter()
        .filter(move |point| point.id.partner() == partner)
}

/// The TLS of the connections to `partner`, from the files the configuration
/// names; `None` where it switches TLS off.
pub fn tls(partner: &Partner) -> Result<Option<Tls>, TlsError> {
    match &partner.security {
        Security::Plain => Ok(None),
        Security::Tls {
            certificate,
            key,
            ca,
            crl,
            partner_name,
            ..
        } => {
            let material = Material {
                certificate: certificate.clone(),
                key: key.clone(),
                ca: ca.clone(),
                crl: crl.clone(),
                partner_name: partner_name.clone(),
            };
            Tls::load(material, partner.limits.connect_timeout).map(Some)
        }
    }
}

/// What the client of `partner` is to do, from the configuration.
pub fn settings(partner: &Partner, points: &[config::Point]) -> Settings {
    let version = match partner.version {
        Tase2Version::V1996_08 => Version::V1996_08,
        Tase2Version::V2000_08 => Version::V2000_08,
    };
    let kind = |kind| match kind {
        config::PointKind::Real => tase2_client::point::PointKind::Real,
        config::PointKind::Discrete => tase2_client::point::PointKind::Discrete,
        config::PointKind::State => tase2_client::point::PointKind::State,
    };
    let limits = &partner.limits;
    Settings {
        partner: partner.name.clone(),
        expected: Expected {
            version,
            table_id: partner.bilateral_table_id.clone(),
            domain: partner.domain.clone(),
        },
        points: of_partner(&partner.name, points)
            .map(|point| Mapped {
                name: name_at_partner(&point.id),
                kind: kind(point.kind),
            })
            .collect(),
        prefix: partner.data_set_prefix.clone(),
        reports: partner.reports,
        layout: partner.layout,
        association: AssociationConfig {
            local: partner.local.clone(),
            remote: partner.remote.clone(),
            ..AssociationConfig::default()
        },
        limits: Limits {
            max_message: limits.max_message,
            max_outstanding: limits.max_outstanding,
            ..Limits::default()
        },
        options: Options {
            request_timeout: limits.request_timeout,
            keepalive: limits.keepalive,
            ..Options::default()
        },
        setup_timeout: limits.setup_timeout,
        backoff: Backoff {
            first: limits.backoff_first,
            longest: limits.backoff_longest,
        },
        // The next connection replaces them; a partner that is gone cannot be
        // asked to.
        remove_data_sets: false,
    }
}

fn quality(flags: Flags) -> Quality {
    Quality {
        validity: match flags.validity {
            Said::Valid => Validity::Valid,
            Said::Held => Validity::Held,
            Said::Suspect => Validity::Suspect,
            Said::NotValid => Validity::NotValid,
        },
        origin: match flags.source {
            Source::Telemetered => Origin::Telemetered,
            Source::Calculated => Origin::Calculated,
            Source::Entered => Origin::Entered,
            Source::Estimated => Origin::Estimated,
        },
        normal_value: flags.normal_value,
        time_valid: !flags.time_invalid,
    }
}

/// What the client of one partner tells, taken into the image and the status.
#[derive(Debug)]
pub struct Feed {
    partner: String,
    points: HashMap<ObjectName, PointId>,
    image: Arc<ProcessImage>,
    status: PartnerStatus,
    /// Whether the connection is active.
    active: bool,
    judge: Judge,
}

impl Feed {
    /// For the partner of `status`.
    pub fn new(points: &[config::Point], image: Arc<ProcessImage>, status: PartnerStatus) -> Self {
        let partner = status.partner().to_owned();
        let points = of_partner(&partner, points)
            .map(|point| (name_at_partner(&point.id), point.id.clone()))
            .collect();
        Self {
            partner,
            points,
            image,
            status,
            active: false,
            judge: Judge::new(PartnerLimits::default().time_tolerance, Duration::ZERO),
        }
    }

    /// Judges the partner's timestamps by `judge` instead of the default.
    pub fn judging(mut self, judge: Judge) -> Self {
        self.judge = judge;
        self
    }

    /// What the values of a report say about the partner's clock. Only looks:
    /// no time is changed.
    fn judge(&mut self, updates: &[PointUpdate]) {
        let judgement = self.judge.judge(updates);
        let was = self.status.get().time_implausible;
        self.status.change(|status| {
            status.time_offset_ms = judgement.offset_ms.or(status.time_offset_ms);
            status.future_times += judgement.future;
            status.time_implausible = judgement.off.unwrap_or(status.time_implausible);
        });
        let partner = &self.partner;
        match judgement.off {
            Some(true) if !was => {
                let offset_ms = judgement.offset_ms;
                warn!(
                    %partner,
                    offset_ms,
                    "the partner's times cannot be right: check its clock and ours"
                );
            }
            Some(false) if was => info!(%partner, "the partner's times are plausible again"),
            _ => {}
        }
    }

    /// Takes in everything until the session ends; then nothing of the partner
    /// stands any more, as also when this is given up.
    pub async fn follow(mut self, events: &mut mpsc::Receiver<Event>) {
        while let Some(event) = events.recv().await {
            self.take(event);
        }
    }

    fn lost(&mut self) {
        self.active = false;
        self.image.disconnected(&self.partner);
    }

    fn update(&self, update: Update, received_at: Timestamp) -> Option<PointUpdate> {
        let value = match update.data.value {
            Number::Real(value) => Value::Real(value),
            Number::Discrete(value) => Value::Discrete(value),
            Number::State(bits) => Value::State(State::new(bits)?),
        };
        // A type without quality says nothing against its value.
        let quality = quality(update.data.flags.unwrap_or_default());
        Some(PointUpdate {
            point: self.points.get(&update.point)?.clone(),
            value,
            quality,
            source_time: update.data.time.filter(|_| quality.time_valid),
            received_at,
            cause: match update.cause {
                Why::Read => Cause::Read,
                Why::Interval => Cause::Interval,
                Why::Integrity => Cause::Integrity,
                Why::Change => Cause::Change,
            },
        })
    }

    pub fn take(&mut self, event: Event) {
        match event {
            Event::State(reached) => {
                let state = match reached {
                    Reached::Disconnected => ConnectionState::Disconnected,
                    Reached::Connecting => ConnectionState::Connecting,
                    Reached::CheckingTable => ConnectionState::CheckingTable,
                    Reached::TransferSets => ConnectionState::TransferSets,
                    Reached::Sync => ConnectionState::Sync,
                    Reached::Active => ConnectionState::Active,
                    Reached::Locked => ConnectionState::Locked,
                };
                match reached {
                    Reached::Active => {
                        self.active = true;
                        self.judge.reset();
                    }
                    Reached::Disconnected => self.lost(),
                    // A locked connection is not told to have failed.
                    Reached::Locked => {
                        self.lost();
                        self.status
                            .change(|status| status.errors.failed_connects += 1);
                    }
                    _ => {}
                }
                self.status.change(|status| status.state = state);
            }
            Event::Checked(checked) => {
                self.image.connected(&self.partner);
                for name in &checked.missing {
                    if let Some(point) = self.points.get(name) {
                        self.image.not_at_partner(point);
                    }
                }
                self.status
                    .change(|status| status.table_id = Some(checked.table_id));
            }
            Event::Alarm(Refusal::WrongTable { found }) => {
                self.status.change(|status| status.table_id = Some(found));
            }
            Event::Alarm(Refusal::WrongVersion { .. }) | Event::DataSets(_) => {}
            Event::TableId(table_id) => {
                self.status
                    .change(|status| status.table_id = Some(table_id));
            }
            Event::NoValue(names) => {
                for point in names.iter().filter_map(|name| self.points.get(name)) {
                    self.image.no_value(point);
                }
            }
            Event::Reported => {
                let now = Timestamp::now();
                self.status.change(|status| {
                    status.last_report = Some(now);
                    status.reports += 1;
                });
            }
            Event::Updates(updates) => {
                let now = Timestamp::now();
                let count = updates.len();
                let updates: Vec<_> = updates
                    .into_iter()
                    .filter_map(|update| self.update(update, now))
                    .collect();
                // What is told during the setup may have waited for its end.
                if self.active {
                    self.judge(&updates);
                }
                let refused = count - updates.len() + self.image.apply(updates);
                if refused > 0 {
                    let partner = &self.partner;
                    warn!(%partner, refused, "values were not taken into the image");
                }
            }
            Event::BadMessage(_) => {
                self.status.change(|status| status.errors.bad_messages += 1);
            }
            Event::Lost(reports) => {
                self.status
                    .change(|status| status.errors.bad_messages += reports);
            }
            Event::Failed(_) => {
                let active = self.active;
                self.status.change(|status| match active {
                    true => status.errors.lost_connections += 1,
                    false => status.errors.failed_connects += 1,
                });
                self.lost();
            }
        }
    }
}

/// Without what feeds it, nothing of the partner stands.
impl Drop for Feed {
    fn drop(&mut self) {
        self.lost();
        self.status
            .change(|status| status.state = ConnectionState::Disconnected);
    }
}

#[cfg(test)]
mod tests;
