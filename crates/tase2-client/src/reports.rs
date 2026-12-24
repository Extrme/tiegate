//! What the partner's values say about the points: each value of a report or of
//! a read is put to its point, with the reason it was sent. A value that says
//! nothing new is left out, such as in a repeated report or in an integrity
//! report that finds nothing to correct.
//!
//! **Open:** how a partner sends unchanged values when it reports by exception
//! is not settled (it needs the standard or an independent TASE.2 peer, T-53).
//! Both ways that fit the client are taken: a report that names only what
//! changed, and one of the whole data set, from which what is unchanged is
//! dropped here. A value given as an access error says nothing.
//!
//! **Unverified:** that `DSConditions_Detected` has the bits of the conditions
//! a transfer set is asked for.

use std::collections::{HashMap, HashSet};

use tase2_mms::data::Data;
use tase2_mms::report::InformationReport;
use tase2_mms::variable::{AccessResult, ObjectName, Variables};

use crate::data_sets::DataSet;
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
}

/// What came of one report or read.
#[derive(Debug, Default, PartialEq)]
pub struct Taken {
    pub updates: Vec<Update>,
    /// Values that are none of a point of their kind.
    pub unreadable: usize,
    /// Every point the message had a value for, changed or not.
    pub points: Vec<ObjectName>,
}

/// Whether two values of a point say the same, also where a number is none.
fn same(one: &PointData, other: &PointData) -> bool {
    let value = match (one.value, other.value) {
        (Number::Real(one), Number::Real(other)) => one.to_bits() == other.to_bits(),
        (one, other) => one == other,
    };
    value && one.flags == other.flags && one.time == other.time && one.counter == other.counter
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

    /// The names and values of a message, in step.
    fn take<'a>(
        &mut self,
        values: impl Iterator<Item = (&'a ObjectName, &'a AccessResult)> + Clone,
        cause_of_all: Option<Cause>,
        skip: &HashSet<ObjectName>,
    ) -> Taken {
        let conditions = values.clone().find_map(|(name, result)| {
            let item = match name {
                ObjectName::Vmd(item) | ObjectName::Association(item) => item,
                ObjectName::Domain { item, .. } => item,
            };
            (item == CONDITIONS).then(|| result.as_ref().ok()).flatten()
        });
        let cause = cause_of_all.unwrap_or_else(|| cause(conditions));
        let mut taken = Taken::default();
        for (name, result) in values {
            let Some(&kind) = self.kinds.get(name) else {
                continue;
            };
            if skip.contains(name) {
                continue;
            }
            let Ok(value) = result else {
                continue;
            };
            let Ok(data) = decode(kind, value, self.layout) else {
                taken.unreadable += 1;
                continue;
            };
            taken.points.push(name.clone());
            if self.last.get(name).is_some_and(|last| same(last, &data)) {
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
                self.take(members.iter().zip(results), None, &none)
            }
            Variables::Each(names) => {
                if names.len() != results.len() {
                    return Err(ReportError::WrongCount {
                        expected: names.len(),
                        got: results.len(),
                    });
                }
                self.take(names.iter().zip(results), None, &none)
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
        Ok(self.take(members.iter().zip(results), Some(Cause::Read), newer))
    }
}

#[cfg(test)]
mod tests;
