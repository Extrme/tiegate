//! What the simulated partner holds: its points, the data sets a client has
//! defined and, for each association, the transfer sets and what waits to be
//! reported.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gw_core::config::{Config, PointKind as ConfigKind, Tase2Version};
use tase2_ber::BitString;
use tase2_client::point::{Flags, Layout, Number, PointData, PointKind, TimeForm, encode};
use tase2_mms::ServiceError;
use tase2_mms::data::Data;
use tase2_mms::name_list::{NameClass, Scope};
use tase2_mms::report::InformationReport;
use tase2_mms::variable::{AccessResult, DataAccessError, ObjectName, Variables, WriteResult};
use tase2_mms::variable_list::DeleteCount;
use tase2_osi::association::AssociationConfig;
use tokio::sync::Notify;
use tokio::time::Instant;

const VERSION: &str = "TASE2_Version";
const FEATURES: &str = "Supported_Features";
const TABLE_ID: &str = "Bilateral_Table_ID";
const NEXT: &str = "Next_DSTransfer_Set";
const REPORT_VARIABLES: [&str; 3] = tase2_client::data_sets::REPORT_VARIABLES;

/// How many DS transfer sets each association finds.
const TRANSFER_SETS: usize = 64;
/// Changes that may wait to be reported on one transfer set; the oldest go
/// first, and are counted.
const WAITING: usize = 100_000;
/// What a message takes besides its values.
const ENVELOPE: usize = 512;

/// Service errors, as their class and code.
const EXISTS: ServiceError = ServiceError { class: 2, code: 5 };
const UNDEFINED: ServiceError = ServiceError { class: 2, code: 1 };
const NONE_SUCH: ServiceError = ServiceError { class: 7, code: 2 };
/// Data access errors.
const DENIED: DataAccessError = DataAccessError(3);
const NON_EXISTENT: DataAccessError = DataAccessError(10);
const INVALID: DataAccessError = DataAccessError(11);

/// What the partner is.
#[derive(Debug, Clone)]
pub struct Description {
    /// The TASE.2 version it tells, as major and minor number.
    pub version: (i64, i64),
    pub table_id: String,
    /// Its domain that holds the ID of the bilateral table and the objects of
    /// TASE.2.
    pub domain: String,
    pub layout: Layout,
    pub points: Vec<(ObjectName, PointKind)>,
}

impl Description {
    /// The partner `name` of a gateway's configuration, with the association as
    /// the other side of that configuration sees it.
    pub fn from_config(config: &Config, name: &str) -> Option<(Self, AssociationConfig)> {
        let partner = config.partners.iter().find(|p| p.name == name)?;
        let points = config.points.iter();
        let points = points.filter(|point| point.id.partner() == name);
        let points = points.map(|point| {
            let at = match point.id.domain() {
                "" => ObjectName::Vmd(point.id.name().to_owned()),
                domain => ObjectName::domain(domain, point.id.name()),
            };
            let kind = match point.kind {
                ConfigKind::Real => PointKind::Real,
                ConfigKind::Discrete => PointKind::Discrete,
                ConfigKind::State => PointKind::State,
            };
            (at, kind)
        });
        let version = match partner.version {
            Tase2Version::V1996_08 => (1996, 8),
            Tase2Version::V2000_08 => (2000, 8),
        };
        let description = Self {
            version,
            table_id: partner.bilateral_table_id.clone(),
            domain: partner.domain.clone(),
            layout: partner.layout,
            points: points.collect(),
        };
        let association = AssociationConfig {
            local: partner.remote.clone(),
            remote: partner.local.clone(),
            ..AssociationConfig::default()
        };
        Some((description, association))
    }
}

/// One change that waits to be reported.
#[derive(Debug, Clone)]
struct Change {
    point: ObjectName,
    value: Data,
}

/// A transfer set that sends.
#[derive(Debug)]
struct Sending {
    data_set: ObjectName,
    members: Vec<ObjectName>,
    points: HashSet<ObjectName>,
    /// Sends the whole set this often.
    interval: Option<Duration>,
    integrity: Option<Duration>,
    /// Asked to report what changes.
    on_change: bool,
    /// How long changes are collected.
    buffer: Duration,
    /// Every change is sent, not only the latest value of a point.
    all_changes: bool,
    next_interval: Option<Instant>,
    next_integrity: Option<Instant>,
    changes: VecDeque<Change>,
    /// Where the latest change of a point is, while only the latest counts.
    latest: HashMap<ObjectName, usize>,
    /// When the changes are to be sent.
    due: Option<Instant>,
}

impl Sending {
    /// `false` if an older change had to make room.
    fn take_up(&mut self, change: Change, now: Instant) -> bool {
        if !self.all_changes {
            if let Some(waiting) = self
                .latest
                .get(&change.point)
                .and_then(|&at| self.changes.get_mut(at))
            {
                *waiting = change;
                return true;
            }
            self.latest.insert(change.point.clone(), self.changes.len());
        }
        let full = self.changes.len() >= WAITING;
        if full {
            self.changes.pop_front();
            self.latest.clear();
        }
        self.changes.push_back(change);
        self.due.get_or_insert(now + self.buffer);
        !full
    }

    fn next(&self) -> Option<Instant> {
        [self.due, self.next_interval, self.next_integrity]
            .into_iter()
            .flatten()
            .min()
    }
}

/// What one association has of the partner.
#[derive(Debug)]
struct Session {
    /// The transfer sets by name; those that do not send are `None`.
    sets: Vec<(String, Option<Sending>)>,
    /// Wakes the task of the association.
    wake: Arc<Notify>,
}

#[derive(Debug, Clone, Copy)]
struct Point {
    kind: PointKind,
    data: PointData,
}

/// A value that changes while a client reads the data set that holds it.
#[derive(Debug, Clone)]
pub(crate) struct OnRead {
    pub(crate) point: ObjectName,
    pub(crate) value: Number,
    /// The report of it goes ahead of the answer, which still has the old
    /// value; otherwise it follows.
    pub(crate) ahead: bool,
}

#[derive(Debug)]
pub(crate) struct Model {
    pub(crate) description: Description,
    on_read: Vec<OnRead>,
    points: HashMap<ObjectName, Point>,
    /// By domain and name. They outlive the association that defined them.
    data_sets: BTreeMap<(String, String), Vec<ObjectName>>,
    sessions: BTreeMap<u64, Session>,
    opened: u64,
    /// Changes that were never reported because too many waited.
    pub(crate) lost: u64,
}

fn seconds_since_epoch() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| i64::try_from(since.as_secs()).unwrap_or(0))
}

fn structure_name(domain: &str, item: &str) -> Data {
    Data::Structure(vec![
        Data::Integer(1),
        Data::VisibleString(domain.to_owned()),
        Data::VisibleString(item.to_owned()),
    ])
}

fn conditions(bit: Option<usize>) -> Data {
    let mut bits = BitString::zeros(5);
    if let Some(bit) = bit {
        bits.set(bit, true);
    }
    Data::BitString(bits)
}

/// The domain of a name, empty for the whole server, and its item.
fn place(name: &ObjectName) -> (&str, &str) {
    match name {
        ObjectName::Vmd(item) | ObjectName::Association(item) => ("", item),
        ObjectName::Domain { domain, item } => (domain, item),
    }
}

/// The fields of a DS transfer set as they are written.
struct Written<'a> {
    domain: &'a str,
    data_set: &'a str,
    interval: Duration,
    buffer: Duration,
    integrity: Duration,
    conditions: [bool; 3],
    by_exception: bool,
    all_changes: bool,
    enabled: bool,
}

/// `None` unless `value` is all 13 fields, each of its type.
fn written(value: &Data) -> Option<Written<'_>> {
    let Data::Structure(fields) = value else {
        return None;
    };
    let [
        Data::Structure(name),
        Data::Integer(_start),
        Data::Integer(interval),
        Data::Integer(_time_limit),
        Data::Integer(buffer),
        Data::Integer(integrity),
        Data::BitString(conditions),
        Data::Boolean(_block),
        Data::Boolean(_critical),
        Data::Boolean(by_exception),
        Data::Boolean(all_changes),
        Data::Boolean(enabled),
        Data::Integer(_event),
    ] = fields.as_slice()
    else {
        return None;
    };
    let [
        Data::Integer(_scope),
        Data::VisibleString(domain),
        Data::VisibleString(data_set),
    ] = name.as_slice()
    else {
        return None;
    };
    let seconds = |seconds: &i64| u64::try_from(*seconds).ok().map(Duration::from_secs);
    Some(Written {
        domain,
        data_set,
        interval: seconds(interval)?,
        buffer: seconds(buffer)?,
        integrity: seconds(integrity)?,
        conditions: (conditions.len() == 5).then(|| [0, 1, 2].map(|bit| conditions.get(bit)))?,
        by_exception: *by_exception,
        all_changes: *all_changes,
        enabled: *enabled,
    })
}

impl Model {
    pub(crate) fn new(description: Description) -> Self {
        let now = SystemTime::now();
        let initial = |kind| PointData {
            value: match kind {
                PointKind::Real => Number::Real(0.0),
                PointKind::Discrete => Number::Discrete(0),
                PointKind::State => Number::State(1),
            },
            flags: Some(Flags::default()),
            time: Some(now),
            counter: None,
        };
        let points = description.points.iter();
        let points = points
            .map(|(name, kind)| {
                let data = initial(*kind);
                (name.clone(), Point { kind: *kind, data })
            })
            .collect();
        Self {
            description,
            on_read: Vec::new(),
            points,
            data_sets: BTreeMap::new(),
            sessions: BTreeMap::new(),
            opened: 0,
            lost: 0,
        }
    }

    fn value(&self, point: &Point) -> Data {
        encode(&point.data, TimeForm::Milliseconds, self.description.layout)
    }

    pub(crate) fn kind(&self, name: &ObjectName) -> Option<PointKind> {
        self.points.get(name).map(|point| point.kind)
    }

    pub(crate) fn data(&self, name: &ObjectName) -> Option<PointData> {
        self.points.get(name).map(|point| point.data)
    }

    /// Gives a point a value, now and with the quality it has.
    pub(crate) fn set_value(&mut self, name: &ObjectName, value: Number) -> bool {
        let fits = matches!(
            (self.kind(name), value),
            (Some(PointKind::Real), Number::Real(_))
                | (Some(PointKind::Discrete), Number::Discrete(_))
                | (Some(PointKind::State), Number::State(0..=3))
        );
        let Some(mut data) = self.data(name).filter(|_| fits) else {
            return false;
        };
        data.value = value;
        data.time = Some(SystemTime::now());
        self.set(name, data)
    }

    pub(crate) fn change_on_read(&mut self, change: OnRead) {
        self.on_read.push(change);
    }

    /// What is to change now that `list` is read; each once.
    pub(crate) fn take_on_read(&mut self, list: &ObjectName) -> Vec<OnRead> {
        let (domain, item) = place(list);
        let key = (domain.to_owned(), item.to_owned());
        let Some(members) = self.data_sets.get(&key) else {
            return Vec::new();
        };
        let (taken, left) = std::mem::take(&mut self.on_read)
            .into_iter()
            .partition(|change| members.contains(&change.point));
        self.on_read = left;
        taken
    }

    /// Changes a point and puts the change in line wherever it is reported.
    pub(crate) fn set(&mut self, name: &ObjectName, data: PointData) -> bool {
        let Some(point) = self.points.get_mut(name) else {
            return false;
        };
        point.data = data;
        let value = encode(&data, TimeForm::Milliseconds, self.description.layout);
        let now = Instant::now();
        for session in self.sessions.values_mut() {
            let sets = session.sets.iter_mut();
            for sending in sets.filter_map(|(_, sending)| sending.as_mut()) {
                if sending.on_change && sending.points.contains(name) {
                    let change = Change {
                        point: name.clone(),
                        value: value.clone(),
                    };
                    if !sending.take_up(change, now) {
                        self.lost += 1;
                    }
                    session.wake.notify_one();
                }
            }
        }
        true
    }

    /// Starts what belongs to one association.
    pub(crate) fn open(&mut self, wake: Arc<Notify>) -> u64 {
        self.opened += 1;
        let sets = (1..=TRANSFER_SETS)
            .map(|number| (format!("Transfers_{number}"), None))
            .collect();
        self.sessions.insert(self.opened, Session { sets, wake });
        self.opened
    }

    /// The association is gone, and its transfer sets with it.
    pub(crate) fn close(&mut self, session: u64) {
        self.sessions.remove(&session);
    }

    /// How many transfer sets send, over all associations.
    pub(crate) fn sending(&self) -> usize {
        let sessions = self.sessions.values();
        sessions
            .map(|s| s.sets.iter().filter(|(_, set)| set.is_some()).count())
            .sum()
    }

    fn next_free(&self, session: u64) -> Data {
        let free = self.sessions.get(&session).and_then(|session| {
            let mut sets = session.sets.iter();
            sets.find(|(_, sending)| sending.is_none())
        });
        let name = free.map_or("", |(name, _)| name);
        structure_name(&self.description.domain, name)
    }

    fn variable(&self, session: u64, name: &ObjectName) -> AccessResult {
        if let Some(point) = self.points.get(name) {
            return Ok(self.value(point));
        }
        // Nothing here is known to one association only.
        if matches!(name, ObjectName::Association(_)) {
            return Err(NON_EXISTENT);
        }
        let (domain, item) = place(name);
        let ours = domain == self.description.domain;
        match item {
            VERSION if domain.is_empty() => {
                let (major, minor) = self.description.version;
                Ok(Data::Structure(vec![
                    Data::Integer(major),
                    Data::Integer(minor),
                ]))
            }
            // Blocks 1 and 2: data sets and reports on change.
            FEATURES if domain.is_empty() => Ok(Data::BitString(BitString::from_byte(0b1100_0000))),
            TABLE_ID if ours => Ok(Data::VisibleString(self.description.table_id.clone())),
            NEXT if ours => Ok(self.next_free(session)),
            "Transfer_Set_Name" if ours => Ok(structure_name(domain, "")),
            "Transfer_Set_Time_Stamp" if ours => Ok(Data::Integer(seconds_since_epoch())),
            "DSConditions_Detected" if ours => Ok(conditions(None)),
            _ => Err(NON_EXISTENT),
        }
    }

    pub(crate) fn read(
        &self,
        session: u64,
        variables: &Variables,
    ) -> Result<Vec<AccessResult>, ServiceError> {
        let names = match variables {
            Variables::Each(names) => names,
            Variables::List(list) => {
                let (domain, item) = place(list);
                let key = (domain.to_owned(), item.to_owned());
                self.data_sets.get(&key).ok_or(UNDEFINED)?
            }
        };
        Ok(names
            .iter()
            .map(|name| self.variable(session, name))
            .collect())
    }

    /// Writes a transfer set; nothing else can be written. All its fields have
    /// to be there, a set that sends is stopped before it is set up anew, and
    /// only reporting by exception is offered.
    pub(crate) fn write(&mut self, session: u64, name: &ObjectName, value: &Data) -> WriteResult {
        let (domain, item) = place(name);
        if domain != self.description.domain {
            return Err(DENIED);
        }
        let written = written(value).ok_or(INVALID)?;
        let sending = if written.enabled {
            if !written.by_exception {
                return Err(INVALID);
            }
            let key = (written.domain.to_owned(), written.data_set.to_owned());
            let members = self.data_sets.get(&key).ok_or(NON_EXISTENT)?.clone();
            let [interval, integrity, on_change] = written.conditions;
            let every = |period: Duration, asked| (asked && !period.is_zero()).then_some(period);
            let interval = every(written.interval, interval);
            let integrity = every(written.integrity, integrity);
            let now = Instant::now();
            Some(Sending {
                data_set: ObjectName::domain(written.domain, written.data_set),
                points: members
                    .iter()
                    .filter(|member| self.points.contains_key(member))
                    .cloned()
                    .collect(),
                members,
                interval,
                integrity,
                on_change,
                buffer: written.buffer,
                all_changes: written.all_changes,
                next_interval: interval.map(|every| now + every),
                next_integrity: integrity.map(|every| now + every),
                changes: VecDeque::new(),
                latest: HashMap::new(),
                due: None,
            })
        } else {
            None
        };
        let session = self.sessions.get_mut(&session).ok_or(DENIED)?;
        let mut sets = session.sets.iter_mut();
        let (_, set) = sets.find(|(set, _)| set == item).ok_or(NON_EXISTENT)?;
        if sending.is_some() && set.is_some() {
            return Err(DENIED);
        }
        *set = sending;
        session.wake.notify_one();
        Ok(())
    }

    pub(crate) fn define(
        &mut self,
        name: &ObjectName,
        members: Vec<ObjectName>,
    ) -> Result<(), ServiceError> {
        if matches!(name, ObjectName::Association(_)) {
            return Err(UNDEFINED);
        }
        let (domain, item) = place(name);
        let key = (domain.to_owned(), item.to_owned());
        if self.data_sets.contains_key(&key) {
            return Err(EXISTS);
        }
        // Any variable we would answer a read of; the session does not matter.
        if members
            .iter()
            .any(|member| self.variable(0, member).is_err())
        {
            return Err(UNDEFINED);
        }
        self.data_sets.insert(key, members);
        Ok(())
    }

    pub(crate) fn delete(&mut self, names: &[ObjectName]) -> DeleteCount {
        let mut count = DeleteCount {
            matched: 0,
            deleted: 0,
        };
        for name in names {
            let (domain, item) = place(name);
            let key = (domain.to_owned(), item.to_owned());
            if !self.data_sets.contains_key(&key) {
                continue;
            }
            count.matched += 1;
            // One that is being sent stays. **Unverified:** that partners do so.
            if !self.sends(name) {
                self.data_sets.remove(&key);
                count.deleted += 1;
            }
        }
        count
    }

    /// Whether a transfer set sends the data set.
    fn sends(&self, data_set: &ObjectName) -> bool {
        let sets = self.sessions.values().flat_map(|session| &session.sets);
        sets.filter_map(|(_, sending)| sending.as_ref())
            .any(|sending| sending.data_set == *data_set)
    }

    fn domains(&self) -> BTreeSet<&str> {
        let points = self.points.keys().map(|name| place(name).0);
        let mut domains: BTreeSet<&str> = points.filter(|domain| !domain.is_empty()).collect();
        domains.insert(&self.description.domain);
        domains
    }

    /// The names of a class in a scope, sorted.
    pub(crate) fn names(
        &self,
        class: NameClass,
        scope: &Scope,
    ) -> Result<Vec<String>, ServiceError> {
        let domain = match scope {
            Scope::Vmd => "",
            Scope::Domain(domain) => domain,
            Scope::Association => return Ok(Vec::new()),
        };
        if class == NameClass::Domains {
            return Ok(self.domains().into_iter().map(str::to_owned).collect());
        }
        if !domain.is_empty() && !self.domains().contains(domain) {
            return Err(NONE_SUCH);
        }
        if class == NameClass::VariableLists {
            let sets = self.data_sets.keys();
            let sets = sets.filter(|(of, _)| of == domain);
            return Ok(sets.map(|(_, name)| name.clone()).collect());
        }
        let points = self.points.keys().map(place);
        let points = points.filter(|(of, _)| *of == domain);
        let mut names: Vec<String> = points.map(|(_, item)| item.to_owned()).collect();
        if domain.is_empty() {
            names.extend([VERSION, FEATURES].map(str::to_owned));
        }
        if domain == self.description.domain {
            names.extend([TABLE_ID, NEXT].map(str::to_owned));
            names.extend(REPORT_VARIABLES.map(str::to_owned));
            names.extend((1..=TRANSFER_SETS).map(|number| format!("Transfers_{number}")));
        }
        names.sort();
        Ok(names)
    }

    /// When the next report of the association is due.
    pub(crate) fn next_due(&self, session: u64) -> Option<Instant> {
        let session = self.sessions.get(&session)?;
        let sets = session.sets.iter();
        sets.filter_map(|(_, sending)| sending.as_ref()?.next())
            .min()
    }

    /// The reports that are due. Those of changes are kept within
    /// `max_message`; one of a whole data set is as large as the client made
    /// the set.
    pub(crate) fn reports(&mut self, session: u64, max_message: usize) -> Vec<InformationReport> {
        let now = Instant::now();
        let room = max_message.saturating_sub(ENVELOPE);
        let mut reports = Vec::new();
        let Some(mut held) = self.sessions.remove(&session) else {
            return reports;
        };
        for (set, sending) in &mut held.sets {
            let Some(sending) = sending else { continue };
            let whole = [sending.next_integrity, sending.next_interval]
                .into_iter()
                .flatten()
                .any(|due| due <= now);
            // A whole set shows the newest values: the changes that still wait
            // go first, or an older one would follow it.
            if whole || sending.due.is_some_and(|due| due <= now) {
                sending.due = None;
                sending.latest.clear();
                let changes = std::mem::take(&mut sending.changes);
                self.changed(set, sending, changes.into(), room, &mut reports);
            }
            // Integrity first: where both are due, it says more.
            for (due, every, bit) in [
                (&mut sending.next_integrity, sending.integrity, 1),
                (&mut sending.next_interval, sending.interval, 0),
            ] {
                if due.is_some_and(|due| due <= now) {
                    *due = every.map(|every| now + every);
                    reports.push(self.whole(set, &sending.data_set, &sending.members, bit));
                }
            }
        }
        self.sessions.insert(session, held);
        reports
    }

    /// What tells about a report, for the report variables a data set holds.
    fn about(&self, set: &str, name: &ObjectName, bit: usize) -> Option<Data> {
        match place(name).1 {
            "Transfer_Set_Name" => Some(structure_name(&self.description.domain, set)),
            "Transfer_Set_Time_Stamp" => Some(Data::Integer(seconds_since_epoch())),
            "DSConditions_Detected" => Some(conditions(Some(bit))),
            _ => None,
        }
    }

    /// The whole data set, as for integrity and interval.
    fn whole(
        &self,
        set: &str,
        data_set: &ObjectName,
        members: &[ObjectName],
        bit: usize,
    ) -> InformationReport {
        let results = members
            .iter()
            .map(|member| match self.about(set, member, bit) {
                Some(data) => Ok(data),
                None => self.variable(0, member),
            })
            .collect();
        InformationReport {
            variables: Variables::List(data_set.clone()),
            results,
        }
    }

    /// Reports of what changed, naming it. A point comes once in a report, so
    /// that every change of it can be told.
    fn changed(
        &self,
        set: &str,
        sending: &Sending,
        changes: Vec<Change>,
        room: usize,
        reports: &mut Vec<InformationReport>,
    ) {
        let cost = |name: &ObjectName| {
            let (domain, item) = place(name);
            domain.len() + item.len() + 48
        };
        let head: Vec<(ObjectName, Data)> = sending
            .members
            .iter()
            .filter(|member| !sending.points.contains(member))
            .filter_map(|member| Some((member.clone(), self.about(set, member, 2)?)))
            .collect();
        let head_size: usize = head.iter().map(|(name, _)| cost(name)).sum();
        let mut rest = changes.into_iter().peekable();
        while rest.peek().is_some() {
            let (mut names, mut results): (Vec<_>, Vec<AccessResult>) = head
                .iter()
                .map(|(name, data)| (name.clone(), Ok(data.clone())))
                .unzip();
            let mut size = head_size;
            let mut held = HashSet::new();
            while let Some(change) = rest.next_if(|change| {
                !held.contains(&change.point)
                    && (held.is_empty() || size + cost(&change.point) <= room)
            }) {
                size += cost(&change.point);
                held.insert(change.point.clone());
                names.push(change.point);
                results.push(Ok(change.value));
            }
            reports.push(InformationReport {
                variables: Variables::Each(names),
                results,
            });
        }
    }
}
