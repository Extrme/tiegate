//! What a point is, and the one type a change of its value travels in.

use std::fmt;
use std::sync::Arc;
use std::time::SystemTime;

/// A point in time, UTC.
pub type Timestamp = SystemTime;

/// The name of a point: the partner it comes from, its domain there and its
/// name in that domain. Outputs derive their names from it, so it does not
/// depend on the place of the point in any list.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PointId(Arc<Parts>);

#[derive(PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Parts {
    partner: Box<str>,
    domain: Box<str>,
    name: Box<str>,
}

impl PointId {
    pub fn new(partner: &str, domain: &str, name: &str) -> Self {
        PointId(Arc::new(Parts {
            partner: partner.into(),
            domain: domain.into(),
            name: name.into(),
        }))
    }

    pub fn partner(&self) -> &str {
        &self.0.partner
    }

    /// Empty for what the partner holds outside of any domain.
    pub fn domain(&self) -> &str {
        &self.0.domain
    }

    pub fn name(&self) -> &str {
        &self.0.name
    }
}

impl fmt::Display for PointId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}/{}", self.partner(), self.domain(), self.name())
    }
}

impl fmt::Debug for PointId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// The two bits of a state point. What a combination means is agreed with the
/// partner, so it is passed on as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct State(u8);

impl State {
    /// `None` for a number that does not fit into two bits.
    pub fn new(bits: u8) -> Option<Self> {
        (bits <= 3).then_some(State(bits))
    }

    pub fn bits(self) -> u8 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Value {
    Real(f32),
    Discrete(i32),
    State(State),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Validity {
    Valid,
    Held,
    Suspect,
    NotValid,
}

/// Where a value comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Telemetered,
    Calculated,
    Entered,
    Estimated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quality {
    pub validity: Validity,
    pub origin: Origin,
    /// The partner's normal value flag; its meaning is agreed with the
    /// partner.
    pub normal_value: bool,
    /// Whether the partner vouches for its time stamp.
    pub time_valid: bool,
}

/// Why a value arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// We asked for it.
    Read,
    /// A report sent at intervals.
    Interval,
    /// A report that repeats everything from time to time.
    Integrity,
    /// A report of a change.
    Change,
}

/// A value of a point, as received.
#[derive(Debug, Clone, PartialEq)]
pub struct PointUpdate {
    pub point: PointId,
    pub value: Value,
    pub quality: Quality,
    /// The partner's time. Empty if it sends none or does not vouch for it;
    /// never the time of receipt.
    pub source_time: Option<Timestamp>,
    pub received_at: Timestamp,
    pub cause: Cause,
}
