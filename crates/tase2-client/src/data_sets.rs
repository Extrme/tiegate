//! Our data sets on the partner's server. After every connect, what an earlier
//! run left behind is removed and the data sets are created again. Only names
//! made of our prefix and a number are ever removed. The requests go out side by
//! side, as many as the association allows, so that a long point list is set up
//! in time.
//!
//! A data set starts with the variables TASE.2 adds to a report (which transfer
//! set sent it, when and why), as far as the partner lists them.
//!
//! **Unverified:** where an independent TASE.2 peer keeps those variables and
//! whether it expects them in this order has not been checked (T-53).

use std::fmt;

use tase2_mms::MmsError;
use tase2_mms::connection::Handle;
use tase2_mms::name_list::{NameClass, Scope};
use tase2_mms::variable::ObjectName;
use tase2_mms::variable_list::Deletion;
use tokio::task::JoinSet;
use tracing::info;

use crate::check::says_nothing_there;

/// The variables that tell about a report, in the order they are added.
pub const REPORT_VARIABLES: [&str; 3] = [
    "Transfer_Set_Name",
    "Transfer_Set_Time_Stamp",
    "DSConditions_Detected",
];

/// The most one value may take in a report: a structure of value, quality,
/// time stamp with milliseconds and change counter.
const VALUE_BYTES: usize = 40;
/// What a definition takes for a member besides the two names, however long
/// those are.
const MEMBER_BYTES: usize = 20;
/// What a message takes besides its members and the report variables.
const MESSAGE_BYTES: usize = 512;

/// What the names of our data sets begin with; a number follows. Whatever is
/// named so on the partner's server counts as ours, so two gateways that serve
/// the same partner domain need different ones.
///
/// It ends in `_`, so that no other prefix can make the same name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prefix(String);

impl Prefix {
    /// From 3 to 16 letters, digits and `_`, beginning with a letter and ending
    /// in `_`.
    pub fn new(prefix: &str) -> Option<Self> {
        let fits = (3..=16).contains(&prefix.len())
            && prefix.starts_with(|c: char| c.is_ascii_alphabetic())
            && prefix.ends_with('_')
            && prefix
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_');
        fits.then(|| Self(prefix.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether `name` is one of a data set of ours.
    fn made(&self, name: &str) -> bool {
        name.strip_prefix(&self.0)
            .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
    }
}

impl Default for Prefix {
    fn default() -> Self {
        Self("TieGate_".to_owned())
    }
}

impl fmt::Display for Prefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A data set as created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataSet {
    pub name: ObjectName,
    /// The report variables it starts with.
    pub report_variables: Vec<ObjectName>,
    /// The points that follow, in the order their values come in.
    pub points: Vec<ObjectName>,
    /// The points are state points, whose every change counts.
    pub states: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum DataSetError {
    #[error("the partner keeps the data set {name}, which an earlier run left behind")]
    Kept { name: String },
    #[error("the data set {name}: {source}")]
    List { name: String, source: MmsError },
    #[error(transparent)]
    Mms(#[from] MmsError),
}

/// What a message takes for a point, whether it carries names or values.
fn cost(point: &ObjectName) -> usize {
    let names = match point {
        ObjectName::Vmd(item) | ObjectName::Association(item) => item.len(),
        ObjectName::Domain { domain, item } => domain.len() + item.len(),
    };
    VALUE_BYTES.max(names + MEMBER_BYTES)
}

/// The points in groups whose definition, and whose report, fit into a message
/// of `max_message` bytes.
pub fn split(points: &[ObjectName], max_message: usize) -> Vec<&[ObjectName]> {
    let room = max_message.saturating_sub(MESSAGE_BYTES);
    let mut groups = Vec::new();
    let mut rest = points;
    while !rest.is_empty() {
        let mut used = 0;
        let fitting = rest
            .iter()
            .take_while(|point| {
                used += cost(point);
                used <= room
            })
            .count();
        // One that does not fit alone is left for the partner to refuse.
        let (group, after) = rest.split_at(fitting.max(1));
        groups.push(group);
        rest = after;
    }
    groups
}

/// The report variables the partner lists, in its domain or for the whole
/// server.
async fn report_variables(handle: &Handle, domain: &str) -> Result<Vec<ObjectName>, MmsError> {
    // A scope the partner does not list holds none of them.
    let listed = |scope| async {
        match handle.name_list(NameClass::Variables, scope).await {
            Err(MmsError::Service(error)) if says_nothing_there(error) => Ok(Vec::new()),
            answer => answer,
        }
    };
    let in_domain = listed(Scope::Domain(domain.to_owned())).await?;
    let server_wide = listed(Scope::Vmd).await?;
    let found = |name: &str| {
        if in_domain.iter().any(|listed| listed == name) {
            Some(ObjectName::domain(domain, name))
        } else {
            let listed = server_wide.iter().any(|listed| listed == name);
            listed.then(|| ObjectName::Vmd(name.to_owned()))
        }
    };
    Ok(REPORT_VARIABLES.into_iter().filter_map(found).collect())
}

/// Waits for all of `requests` and stops at the first that fails; the others
/// are then given up.
async fn all(mut requests: JoinSet<Result<(), DataSetError>>) -> Result<(), DataSetError> {
    while let Some(done) = requests.join_next().await {
        done.map_err(|error| MmsError::Ended(error.to_string()))??;
    }
    Ok(())
}

/// Removes the data sets of `domain` that are named as ours.
async fn remove_ours(handle: &Handle, domain: &str, prefix: &Prefix) -> Result<(), DataSetError> {
    let scope = Scope::Domain(domain.to_owned());
    let listed = handle.name_list(NameClass::VariableLists, scope).await?;
    let mut removals = JoinSet::new();
    for name in listed.into_iter().filter(|name| prefix.made(name)) {
        let handle = handle.clone();
        let list = ObjectName::domain(domain, &name);
        removals.spawn(async move {
            match handle.delete_list(&list).await {
                Ok(Deletion::Deleted | Deletion::NotFound) => Ok(()),
                Ok(Deletion::NotDeletable) => Err(DataSetError::Kept { name }),
                Err(source) => Err(DataSetError::List { name, source }),
            }
        });
    }
    all(removals).await
}

/// Replaces our data sets in `domain` by ones that hold `values` and `states`.
/// State points have data sets of their own, because each of their changes is
/// to be reported.
pub async fn set_up(
    handle: &Handle,
    domain: &str,
    prefix: &Prefix,
    values: &[ObjectName],
    states: &[ObjectName],
) -> Result<Vec<DataSet>, DataSetError> {
    remove_ours(handle, domain, prefix).await?;
    if values.is_empty() && states.is_empty() {
        return Ok(Vec::new());
    }
    let report_variables = report_variables(handle, domain).await?;
    // What the report variables and a long domain take beside the points.
    let beside: usize = report_variables.iter().map(cost).sum::<usize>() + 2 * domain.len();
    let room = handle.max_message().saturating_sub(beside);
    let mut groups = Vec::new();
    for (points, states) in [(values, false), (states, true)] {
        let parts = split(points, room);
        groups.extend(parts.into_iter().map(|part| (part, states)));
    }
    let mut data_sets = Vec::new();
    let mut definitions = JoinSet::new();
    for (number, (group, states)) in (1..).zip(groups) {
        let item = format!("{prefix}{number}");
        let name = ObjectName::domain(domain, &item);
        let members: Vec<ObjectName> = report_variables.iter().chain(group).cloned().collect();
        let (handle, list) = (handle.clone(), name.clone());
        definitions.spawn(async move {
            let defined = handle.define_list(&list, &members).await;
            defined.map_err(|source| DataSetError::List { name: item, source })
        });
        data_sets.push(DataSet {
            name,
            report_variables: report_variables.clone(),
            points: group.to_vec(),
            states,
        });
    }
    all(definitions).await?;
    info!(count = data_sets.len(), "data sets created");
    Ok(data_sets)
}
