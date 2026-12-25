//! What is checked after connecting, before anything is set up: the TASE.2
//! version, what the partner supports, the ID of the bilateral table and
//! whether the partner has the points of the mapping.
//!
//! **Unverified:** the names, scopes and types of the three variables have not
//! yet been checked against an independent TASE.2 peer (T-53).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;

use tase2_mms::connection::Handle;
use tase2_mms::data::Data;
use tase2_mms::name_list::{NameClass, Scope};
use tase2_mms::variable::ObjectName;
use tase2_mms::{MmsError, ServiceError};

use crate::data_sets::REPORT_VARIABLES;
use crate::transfer_sets;

const VERSION: &str = "TASE2_Version";
const FEATURES: &str = "Supported_Features";
const TABLE_ID: &str = "Bilateral_Table_ID";

/// Longer IDs are cut where they are reported. TASE.2 allows 32 characters.
const SHOWN: usize = 64;

/// The edition of TASE.2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Version {
    V1996_08,
    V2000_08,
}

impl Version {
    /// The major and minor number as the partner tells them.
    pub fn numbers(self) -> (i64, i64) {
        match self {
            Version::V1996_08 => (1996, 8),
            Version::V2000_08 => (2000, 8),
        }
    }
}

/// What the configuration says about the partner.
#[derive(Debug, Clone)]
pub struct Expected {
    pub version: Version,
    pub table_id: String,
    /// The partner's domain that holds the ID of the bilateral table.
    pub domain: String,
}

/// The conformance blocks a partner says it supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Features(u16);

impl Features {
    /// The blocks the client needs: data sets and reports on change.
    pub const NEEDED: [u8; 2] = [1, 2];

    /// Whether block `number`, counted from 1, is among them.
    pub fn has(self, number: u8) -> bool {
        match number {
            1..=16 => self.0 & (1 << (number - 1)) != 0,
            _ => false,
        }
    }

    fn missing(self) -> Vec<u8> {
        let needed = Self::NEEDED.into_iter();
        needed.filter(|&block| !self.has(block)).collect()
    }
}

/// Why a connection is refused for good.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("the partner's bilateral table ID is {found:?}, not the configured one")]
    WrongTable { found: String },
    #[error("the partner speaks TASE.2 version {major}-{minor:02}, not the configured one")]
    WrongVersion { major: i64, minor: i64 },
}

#[derive(Debug, thiserror::Error)]
pub enum CheckError {
    /// Trying again would not help: a person has to look.
    #[error(transparent)]
    Refused(#[from] Refusal),
    #[error("{name} of the partner cannot be read: {reason}")]
    Unreadable { name: &'static str, reason: String },
    #[error(transparent)]
    Mms(#[from] MmsError),
}

/// What a passed check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checked {
    pub table_id: String,
    /// `None` if the partner did not tell.
    pub features: Option<Features>,
    /// The points of the mapping the partner does not have.
    pub missing: Vec<ObjectName>,
    /// What the partner lists in its domain, for the whole server and in the
    /// domains of the points, but for the variables of TASE.2 the client
    /// knows. Not all of it has to be a point.
    pub offered: Vec<ObjectName>,
}

impl Checked {
    /// The needed blocks the partner does not list.
    pub fn missing_blocks(&self) -> Vec<u8> {
        self.features.map(Features::missing).unwrap_or_default()
    }
}

/// Reads one variable.
async fn read(handle: &Handle, name: &'static str, at: ObjectName) -> Result<Data, CheckError> {
    let results = handle.read(&[at]).await?;
    let unreadable = |reason: String| CheckError::Unreadable { name, reason };
    match results.into_iter().next() {
        Some(Ok(data)) => Ok(data),
        Some(Err(error)) => Err(unreadable(format!("access error {}", error.0))),
        None => Err(unreadable("the answer holds no value".to_owned())),
    }
}

fn number(data: &Data) -> Option<i64> {
    match data {
        Data::Integer(value) => Some(*value),
        Data::Unsigned(value) => i64::try_from(*value).ok(),
        _ => None,
    }
}

async fn check_version(handle: &Handle, expected: Version) -> Result<(), CheckError> {
    let data = read(handle, VERSION, ObjectName::Vmd(VERSION.to_owned())).await?;
    let numbers = match &data {
        Data::Structure(parts) => match parts.as_slice() {
            [major, minor] => number(major).zip(number(minor)),
            _ => None,
        },
        _ => None,
    };
    let Some((major, minor)) = numbers else {
        return Err(CheckError::Unreadable {
            name: VERSION,
            reason: "it is not two numbers".to_owned(),
        });
    };
    if (major, minor) == expected.numbers() {
        Ok(())
    } else {
        Err(Refusal::WrongVersion { major, minor }.into())
    }
}

async fn check_table(handle: &Handle, expected: &Expected) -> Result<String, CheckError> {
    let at = ObjectName::domain(&expected.domain, TABLE_ID);
    let data = read(handle, TABLE_ID, at).await?;
    let Data::VisibleString(found) = data else {
        return Err(CheckError::Unreadable {
            name: TABLE_ID,
            reason: "it is not a string".to_owned(),
        });
    };
    if found == expected.table_id {
        Ok(found)
    } else {
        let found = found.chars().take(SHOWN).collect();
        Err(Refusal::WrongTable { found }.into())
    }
}

async fn features(handle: &Handle) -> Result<Option<Features>, CheckError> {
    let at = ObjectName::Vmd(FEATURES.to_owned());
    match read(handle, FEATURES, at).await {
        Ok(Data::BitString(bits)) => {
            let mut blocks = 0_u16;
            for block in 0..bits.len().min(16) {
                blocks |= u16::from(bits.get(block)) << block;
            }
            Ok(Some(Features(blocks)))
        }
        // A partner may refuse the whole request instead of the one value.
        Ok(_)
        | Err(CheckError::Unreadable { .. })
        | Err(CheckError::Mms(MmsError::Service(_) | MmsError::Rejected(_))) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The domain of a point, `None` for one known to the whole server, and its
/// name.
fn place(point: &ObjectName) -> (Option<&str>, &str) {
    match point {
        ObjectName::Vmd(item) | ObjectName::Association(item) => (None, item),
        ObjectName::Domain { domain, item } => (Some(domain), item),
    }
}

/// An error of access, or "object undefined" among those of definitions: there
/// is nothing to list for us there.
pub(crate) fn says_nothing_there(error: ServiceError) -> bool {
    error.class == 7 || (error.class, error.code) == (2, 1)
}

/// The variables of TASE.2 that are no points.
fn standard(item: &str) -> bool {
    [VERSION, FEATURES, TABLE_ID, transfer_sets::NEXT].contains(&item)
        || REPORT_VARIABLES.contains(&item)
}

/// The points the partner does not list, in the order of the mapping, and what
/// it lists: in `domain`, for the whole server and in the domains of the
/// points.
async fn listed(
    handle: &Handle,
    domain: &str,
    points: &[ObjectName],
) -> Result<(Vec<ObjectName>, Vec<ObjectName>), CheckError> {
    let mut scopes: BTreeSet<Option<&str>> = points.iter().map(|point| place(point).0).collect();
    scopes.extend([None, Some(domain)]);
    let mut listed: BTreeMap<Option<&str>, HashSet<String>> = BTreeMap::new();
    let mut offered = Vec::new();
    for domain in scopes {
        let scope = domain.map_or(Scope::Vmd, |domain| Scope::Domain(domain.to_owned()));
        let mut names = match handle.name_list(NameClass::Variables, scope).await {
            Ok(names) => names,
            // Such as a domain the partner does not have. Anything else may
            // pass, and says nothing about the points.
            Err(MmsError::Service(error)) if says_nothing_there(error) => Vec::new(),
            Err(error) => return Err(error.into()),
        };
        names.sort();
        let points = names.iter().filter(|name| !standard(name));
        offered.extend(points.map(|name| match domain {
            Some(domain) => ObjectName::domain(domain, name),
            None => ObjectName::Vmd(name.clone()),
        }));
        listed.insert(domain, names.into_iter().collect());
    }
    let missing = points.iter().filter(|point| {
        let (domain, item) = place(point);
        !listed
            .get(&domain)
            .is_some_and(|names| names.contains(item))
    });
    Ok((missing.cloned().collect(), offered))
}

/// Checks the partner of `handle`. The version and the table ID come first, so
/// that nothing more is asked of a partner that is the wrong one.
pub async fn check(
    handle: &Handle,
    expected: &Expected,
    points: &[ObjectName],
) -> Result<Checked, CheckError> {
    check_version(handle, expected.version).await?;
    let table_id = check_table(handle, expected).await?;
    let features = features(handle).await?;
    let (missing, offered) = listed(handle, &expected.domain, points).await?;
    Ok(Checked {
        table_id,
        features,
        missing,
        offered,
    })
}

impl fmt::Display for Features {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let blocks: Vec<String> = (1..=16)
            .filter(|&block| self.has(block))
            .map(|block| block.to_string())
            .collect();
        f.write_str(&blocks.join(","))
    }
}
