//! DS transfer sets: the objects on the partner's server that send a data set
//! as reports. A free one is asked for and configured with one write of all
//! its fields.
//!
//! **Unverified:** the order and types of the fields follow the MIT-licensed
//! `rusty-iccp` (version 0.9.2). Neither they nor the answer of
//! `Next_DSTransfer_Set` have been checked against IEC 60870-6-503 or an
//! independent TASE.2 peer (T-53).

use std::time::Duration;

use tase2_ber::BitString;
use tase2_mms::MmsError;
use tase2_mms::connection::Handle;
use tase2_mms::data::Data;
use tase2_mms::variable::ObjectName;

use crate::data_sets::DataSet;

const NEXT: &str = "Next_DSTransfer_Set";

/// How a name says that it belongs to a domain.
const DOMAIN_SPECIFIC: i64 = 1;

/// The conditions on which a transfer set sends, as bits of
/// `DSConditions`: bit 0 is the first.
const INTERVAL: usize = 0;
const INTEGRITY: usize = 1;
const CHANGE: usize = 2;
const CONDITIONS: usize = 5;

/// When reports are sent. The times are in whole seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportSettings {
    /// Sends the whole set this often; zero for not at all.
    pub interval: Duration,
    /// How old a report may become before the partner gives it up.
    pub time_limit: Duration,
    /// How long changes are collected before they are sent.
    pub buffer_time: Duration,
    /// Sends the whole set this often as a safeguard against lost changes; zero
    /// for not at all.
    pub integrity: Duration,
}

impl Default for ReportSettings {
    fn default() -> Self {
        Self {
            interval: Duration::ZERO,
            time_limit: Duration::from_secs(60),
            buffer_time: Duration::from_secs(1),
            integrity: Duration::from_secs(300),
        }
    }
}

/// A transfer set that sends one of our data sets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferSet {
    pub name: ObjectName,
    pub data_set: ObjectName,
    /// Every change is sent, not only the latest value.
    pub all_changes: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum TransferSetError {
    #[error("the partner has no free transfer set")]
    NoneFree,
    #[error("Next_DSTransfer_Set cannot be read: {0}")]
    Unreadable(String),
    #[error("the partner refused the transfer set {name}: access error {code}")]
    Refused { name: String, code: i64 },
    #[error(transparent)]
    Mms(#[from] MmsError),
}

fn seconds(time: Duration) -> Data {
    Data::Integer(i64::try_from(time.as_secs()).unwrap_or(i64::MAX))
}

fn data_set_name(name: &ObjectName) -> Data {
    let (scope, domain, item) = match name {
        ObjectName::Domain { domain, item } => (DOMAIN_SPECIFIC, domain.as_str(), item),
        ObjectName::Vmd(item) | ObjectName::Association(item) => (0, "", item),
    };
    Data::Structure(vec![
        Data::Integer(scope),
        Data::VisibleString(domain.to_owned()),
        Data::VisibleString(item.clone()),
    ])
}

/// The 13 fields, in their order.
fn fields(set: &TransferSet, settings: &ReportSettings, enabled: bool) -> Data {
    let mut conditions = BitString::zeros(CONDITIONS);
    conditions.set(INTERVAL, !settings.interval.is_zero());
    conditions.set(INTEGRITY, !settings.integrity.is_zero());
    conditions.set(CHANGE, true);
    Data::Structure(vec![
        data_set_name(&set.data_set),
        // Start time: at once.
        Data::Integer(0),
        seconds(settings.interval),
        seconds(settings.time_limit),
        seconds(settings.buffer_time),
        seconds(settings.integrity),
        Data::BitString(conditions),
        // Block data.
        Data::Boolean(false),
        // Critical: no confirmation of reports.
        Data::Boolean(false),
        // Report by exception.
        Data::Boolean(true),
        Data::Boolean(set.all_changes),
        // Status.
        Data::Boolean(enabled),
        // Event code.
        Data::Integer(0),
    ])
}

/// The name of a free transfer set.
async fn next(handle: &Handle, domain: &str) -> Result<ObjectName, TransferSetError> {
    let at = ObjectName::domain(domain, NEXT);
    let answer = handle.read(&[at]).await?.into_iter().next();
    let unreadable = |reason: String| TransferSetError::Unreadable(reason);
    let data = match answer {
        Some(Ok(data)) => data,
        Some(Err(error)) => return Err(unreadable(format!("access error {}", error.0))),
        None => return Err(unreadable("the answer holds no value".to_owned())),
    };
    let name = match &data {
        Data::Structure(parts) => match parts.as_slice() {
            [_, Data::VisibleString(domain), Data::VisibleString(item)] => Some((domain, item)),
            _ => None,
        },
        _ => None,
    };
    match name {
        Some((_, item)) if item.is_empty() => Err(TransferSetError::NoneFree),
        Some((domain, item)) if domain.is_empty() => Ok(ObjectName::Vmd(item.clone())),
        Some((domain, item)) => Ok(ObjectName::domain(domain, item)),
        None => Err(unreadable(
            "it is not the name of a transfer set".to_owned(),
        )),
    }
}

async fn write(
    handle: &Handle,
    set: &TransferSet,
    settings: &ReportSettings,
    enabled: bool,
) -> Result<(), TransferSetError> {
    let value = fields(set, settings, enabled);
    handle.write(&set.name, value).await?.map_err(|error| {
        let name = match &set.name {
            ObjectName::Vmd(item) | ObjectName::Association(item) => item,
            ObjectName::Domain { item, .. } => item,
        };
        TransferSetError::Refused {
            name: name.clone(),
            code: error.0,
        }
    })
}

/// Takes a free transfer set of `domain` and starts it for `data_set`.
pub async fn start(
    handle: &Handle,
    domain: &str,
    data_set: &DataSet,
    settings: &ReportSettings,
) -> Result<TransferSet, TransferSetError> {
    let set = TransferSet {
        name: next(handle, domain).await?,
        data_set: data_set.name.clone(),
        all_changes: data_set.states,
    };
    write(handle, &set, settings, true).await?;
    Ok(set)
}

/// Ends the reports of `set`.
pub async fn stop(
    handle: &Handle,
    set: &TransferSet,
    settings: &ReportSettings,
) -> Result<(), TransferSetError> {
    write(handle, set, settings, false).await
}
