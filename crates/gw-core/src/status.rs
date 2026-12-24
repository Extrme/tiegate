//! What there is to say about the connection to each partner, for operators.
//! The client writes it, both outputs can follow it. Unlike the values of
//! points, a status that is overtaken before it was read is gone.

use std::sync::Arc;

use tokio::sync::watch;

use crate::point::Timestamp;

/// How far a connection to a partner has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConnectionState {
    #[default]
    Disconnected,
    Connecting,
    CheckingTable,
    TransferSets,
    Sync,
    Active,
    /// Refused for good until a person releases it.
    Locked,
}

impl ConnectionState {
    pub fn name(self) -> &'static str {
        match self {
            ConnectionState::Disconnected => "DISCONNECTED",
            ConnectionState::Connecting => "CONNECTING",
            ConnectionState::CheckingTable => "CHECKING_TABLE",
            ConnectionState::TransferSets => "TRANSFER_SETS",
            ConnectionState::Sync => "SYNC",
            ConnectionState::Active => "ACTIVE",
            ConnectionState::Locked => "LOCKED",
        }
    }
}

/// What has gone wrong since the start.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Errors {
    /// Attempts that did not get as far as [`ConnectionState::Active`].
    pub failed_connects: u64,
    /// Ends of a connection that was active.
    pub lost_connections: u64,
    /// Messages of the partner that could not be read or did not fit.
    pub bad_messages: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    pub state: ConnectionState,
    /// When the last report arrived, by our clock.
    pub last_report: Option<Timestamp>,
    /// Reports taken since the start.
    pub reports: u64,
    /// The bilateral table ID as read from the partner the last time, whether
    /// or not it was the expected one.
    pub table_id: Option<String>,
    pub errors: Errors,
    /// The partner's timestamps cannot be right: its clock or ours is off.
    /// Stays until a report shows that they are right again.
    pub time_implausible: bool,
    /// The newest time of a change in the latest report minus when it arrived.
    pub time_offset_ms: Option<i64>,
    /// Values taken with a time further ahead than tolerated.
    pub future_times: u64,
}

/// The status of one partner. Clones write and show the same one. Whoever runs
/// the client of a partner sets [`ConnectionState::Disconnected`] when that
/// client ends for whatever reason: a follower cannot tell while a clone is
/// still around.
#[derive(Debug, Clone)]
pub struct PartnerStatus {
    partner: Arc<str>,
    sender: Arc<watch::Sender<Status>>,
}

impl PartnerStatus {
    /// Disconnected, and nothing known yet.
    pub fn new(partner: &str) -> Self {
        Self {
            partner: partner.into(),
            sender: Arc::new(watch::Sender::new(Status::default())),
        }
    }

    pub fn partner(&self) -> &str {
        &self.partner
    }

    /// Changes the status. Followers hear of it if anything is different.
    pub fn change(&self, change: impl FnOnce(&mut Status)) {
        self.sender.send_if_modified(|status| {
            let before = status.clone();
            change(status);
            *status != before
        });
    }

    pub fn get(&self) -> Status {
        self.sender.borrow().clone()
    }

    /// The status from now on. Ends when the last [`PartnerStatus`] is gone.
    pub fn follow(&self) -> watch::Receiver<Status> {
        self.sender.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn followers_hear_of_changes_only() {
        let status = PartnerStatus::new("a");
        let mut follower = status.follow();
        status.change(|status| status.state = ConnectionState::Disconnected);
        assert!(!follower.has_changed().unwrap());
        status
            .clone()
            .change(|status| status.errors.failed_connects += 1);
        assert!(follower.has_changed().unwrap());
        assert_eq!(follower.borrow_and_update().errors.failed_connects, 1);
        assert_eq!(status.get().errors.failed_connects, 1);
        drop(status);
        assert!(follower.has_changed().is_err());
    }
}
