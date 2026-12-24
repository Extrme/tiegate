//! What the partner's values say about the points: each value of a report or of
//! a read is put to its point, with the reason it was sent. A value that says
//! nothing new is left out, such as in a repeated report or in an integrity
//! report that finds nothing to correct.
//!
//! A state change is never left out where the report tells that this point
//! changed: one that names only what changed, or one with a single point. There
//! a value is told even if it shows what was last seen, with one exception: the
//! report was sent twice, which only a value that pins its change down can show,
//! with a change counter or with a time finer than a second that the partner
//! vouches for. A time of whole seconds may be that of a change and back, so
//! such a partner's repeats are told again. A report of a whole data set does
//! not tell which of its members changed, so a state point that shows the same
//! value, quality, time and counter as before is taken not to have.
//!
//! **Open:** how a partner sends unchanged values when it reports by exception
//! is not settled (it needs the standard or an independent TASE.2 peer, T-53).
//! Both ways that fit the client are taken: a report that names only what
//! changed, and one of the whole data set, from which what is unchanged is
//! dropped here. A value given as an access error gives no update; it is
//! counted. Where it cannot mean "unchanged" (a read, an integrity report, a
//! report that names what it holds), the point is told to have no value.
//!
//! **Unverified:** that `DSConditions_Detected` has the bits of the conditions
//! a transfer set is asked for.

use std::collections::{HashMap, HashSet};
use std::time::UNIX_EPOCH;

use tase2_mms::data::Data;
use tase2_mms::report::InformationReport;
use tase2_mms::variable::{AccessResult, ObjectName, Variables};

use crate::data_sets::{DataSet, REPORT_VARIABLES};
use crate::point::{Layout, Number, PointData, PointKind, decode};

const CONDITIONS: &str = "DSConditions_Detected";

/// Why a value was sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// We asked for it.
    Read,
    Interval,
    Integrity,
    Change,
}

/// What the partner says about one point.
#[derive(Debug, Clone, PartialEq)]
pub struct Update {
    pub point: ObjectName,
    pub data: PointData,
    pub cause: Cause,
}

/// A report or answer that cannot be put to points at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ReportError {
    #[error("values for no data set of ours")]
    UnknownDataSet,
    #[error("{got} values for a data set of {expected} members")]
    WrongCount { expected: usize, got: usize },
    #[error("{got} values for {expected} names")]
    Unmatched { expected: usize, got: usize },
}

/// What came of one report or read.
#[derive(Debug, Default, PartialEq)]
pub struct Taken {
    pub updates: Vec<Update>,
    /// Values that are none of a point of their kind.
    pub unreadable: usize,
    /// Points the partner gave an access error for instead of a value.
    pub refused: usize,
    /// Names in a report that are neither points of the mapping nor report
    /// variables.
    pub unknown: usize,
    /// Points the partner now gives no usable value for: one that cannot be
    /// read, or an access error where that cannot mean "unchanged".
    pub gone: Vec<ObjectName>,
    /// Every point the message had something new for, changed or not: a value,
    /// also one that cannot be read, or word that there is none.
    pub points: Vec<ObjectName>,
}

/// The name without its scope.
fn item(name: &ObjectName) -> &str {
    match name {
        ObjectName::Vmd(item) | ObjectName::Association(item) => item,
        ObjectName::Domain { item, .. } => item,
    }
}

/// Whether two values of a point say the same, also where a number is none.
fn same(one: &PointData, other: &PointData) -> bool {
    let value = match (one.value, other.value) {
        (Number::Real(one), Number::Real(other)) => one.to_bits() == other.to_bits(),
        (one, other) => one == other,
    };
    value && one.flags == other.flags && one.time == other.time && one.counter == other.counter
}

/// Whether a value that shows all that was last seen can only be the same
/// report again: it has a change counter, or a time finer than a second that
/// the partner vouches for.
fn pinned(data: &PointData) -> bool {
    let fine = data.time.is_some_and(|time| {
        let since = time.duration_since(UNIX_EPOCH);
        since.is_ok_and(|since| since.subsec_nanos() != 0)
    });
    let vouched = data.flags.is_none_or(|flags| !flags.time_invalid);
    data.counter.is_some() || (fine && vouched)
}

/// Why a report was sent. Without word from the partner, a change.
fn cause(conditions: Option<&Data>) -> Cause {
    let Some(Data::BitString(bits)) = conditions else {
        return Cause::Change;
    };
    let has = |bit| bit < bits.len() && bits.get(bit);
    if has(2) {
        Cause::Change
    } else if has(1) {
        Cause::Integrity
    } else if has(0) {
        Cause::Interval
    } else {
        Cause::Change
    }
}

/// The points of one connection and what is known of them.
#[derive(Debug)]
pub struct Points {
    kinds: HashMap<ObjectName, PointKind>,
    /// The members of each data set, in order.
    data_sets: HashMap<ObjectName, Vec<ObjectName>>,
    last: HashMap<ObjectName, PointData>,
    layout: Layout,
}

impl Points {
    pub fn new(
        points: impl IntoIterator<Item = (ObjectName, PointKind)>,
        data_sets: &[DataSet],
        layout: Layout,
    ) -> Self {
        let members = |set: &DataSet| {
            let members = set.report_variables.iter().chain(&set.points);
            (set.name.clone(), members.cloned().collect())
        };
        Self {
            kinds: points.into_iter().collect(),
            data_sets: data_sets.iter().map(members).collect(),
            last: HashMap::new(),
            layout,
        }
    }

    /// Forgets what is known of the points, so that the next value of each is
    /// told: something was lost, which may have been a change and back.
    pub fn forget(&mut self) {
        self.last.clear();
    }

    /// The names and values of a message, in step. `named` says that the
    /// message holds only what the partner chose to send, not a whole data set.
    fn take<'a>(
        &mut self,
        values: impl Iterator<Item = (&'a ObjectName, &'a AccessResult)> + Clone,
        cause_of_all: Option<Cause>,
        named: bool,
        skip: &HashSet<ObjectName>,
    ) -> Taken {
        let conditions = values.clone().find_map(|(name, result)| {
            let value = result.as_ref().ok();
            (item(name) == CONDITIONS).then_some(value).flatten()
        });
        let cause = cause_of_all.unwrap_or_else(|| cause(conditions));
        let points = values.clone();
        let points = points.filter(|(name, _)| self.kinds.contains_key(name));
        let alone = points.count() == 1;
        let mut taken = Taken::default();
        // State points this message has had a value of: a second one is told,
        // as a report is not sent twice within itself.
        let mut had = HashSet::new();
        for (name, result) in values {
            let Some(&kind) = self.kinds.get(name) else {
                if !REPORT_VARIABLES.contains(&item(name)) {
                    taken.unknown += 1;
                }
                continue;
            };
            if skip.contains(name) {
                continue;
            }
            let Ok(value) = result else {
                taken.refused += 1;
                self.last.remove(name);
                // In a report of a whole data set by exception this may be
                // how what did not change is sent; an answer to a read and an
                // integrity report hold every value.
                if named || matches!(cause, Cause::Read | Cause::Integrity) {
                    taken.gone.push(name.clone());
                    taken.points.push(name.clone());
                }
                continue;
            };
            let Ok(data) = decode(kind, value, self.layout) else {
                taken.unreadable += 1;
                self.last.remove(name);
                // There is a value, newer than what a read asked for before.
                taken.points.push(name.clone());
                taken.gone.push(name.clone());
                continue;
            };
            taken.points.push(name.clone());
            // Sent because it changed, whatever it now shows, unless it is the
            // same report again.
            let second = kind == PointKind::State && !had.insert(name);
            let changed = cause == Cause::Change
                && kind == PointKind::State
                && (named || alone)
                && (second || !pinned(&data));
            if !changed && self.last.get(name).is_some_and(|last| same(last, &data)) {
                continue;
            }
            self.last.insert(name.clone(), data);
            taken.updates.push(Update {
                point: name.clone(),
                data,
                cause,
            });
        }
        taken
    }

    fn members(&self, data_set: &ObjectName, got: usize) -> Result<Vec<ObjectName>, ReportError> {
        let members = self.data_sets.get(data_set);
        let members = members.ok_or(ReportError::UnknownDataSet)?;
        if members.len() == got {
            Ok(members.clone())
        } else {
            Err(ReportError::WrongCount {
                expected: members.len(),
                got,
            })
        }
    }

    /// Takes in a report.
    pub fn report(&mut self, report: &InformationReport) -> Result<Taken, ReportError> {
        let results = &report.results;
        let none = HashSet::new();
        Ok(match &report.variables {
            Variables::List(data_set) => {
                let members = self.members(data_set, results.len())?;
                self.take(members.iter().zip(results), None, false, &none)
            }
            Variables::Each(names) => {
                if names.len() != results.len() {
                    return Err(ReportError::Unmatched {
                        expected: names.len(),
                        got: results.len(),
                    });
                }
                // Every member named one by one is still the whole set.
                let whole = self.data_sets.values().any(|members| members == names);
                self.take(names.iter().zip(results), None, !whole, &none)
            }
        })
    }

    /// Takes in the answer to a read of `data_set`, except for the points in
    /// `newer`: a report has told something newer about them.
    pub fn read(
        &mut self,
        data_set: &ObjectName,
        results: &[AccessResult],
        newer: &HashSet<ObjectName>,
    ) -> Result<Taken, ReportError> {
        let members = self.members(data_set, results.len())?;
        let values = members.iter().zip(results);
        Ok(self.take(values, Some(Cause::Read), false, newer))
    }
}

#[cfg(test)]
mod tests;
