//! What the partners list, as each connection's check finds it: for the
//! configuration UI, which adds points from it and marks those a partner
//! lacks. No second connection is opened for it.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use gw_core::config::Partner;
use gw_core::exchange::PartnerNames;
use tase2_client::check::Checked;
use tase2_mms::variable::ObjectName;

#[derive(Default)]
struct Held {
    /// Rises with every change.
    version: u64,
    partners: BTreeMap<String, PartnerNames>,
}

#[derive(Default)]
pub(crate) struct Names(Mutex<Held>);

/// The domain, empty for a name of the whole server, and the name.
fn split(name: &ObjectName) -> (String, String) {
    match name {
        ObjectName::Vmd(item) | ObjectName::Association(item) => (String::new(), item.clone()),
        ObjectName::Domain { domain, item } => (domain.clone(), item.clone()),
    }
}

impl Names {
    fn held(&self) -> MutexGuard<'_, Held> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What was known before the gateway was started, until a partner is
    /// checked again.
    pub(crate) fn seed(&self, known: Vec<PartnerNames>) {
        let mut held = self.held();
        for names in known {
            held.partners.entry(names.partner.clone()).or_insert(names);
        }
        held.version += 1;
    }

    /// What a check of `partner` has found.
    pub(crate) fn note(&self, partner: &str, checked: &Checked) {
        let found = PartnerNames {
            partner: partner.to_owned(),
            offered: checked.offered.iter().map(split).collect(),
            missing: checked.missing.iter().map(split).collect(),
        };
        let mut held = self.held();
        if held.partners.get(partner) != Some(&found) {
            held.partners.insert(partner.to_owned(), found);
            held.version += 1;
        }
    }

    /// The version, and what is known of the `configured` partners, if it has
    /// changed since `seen`.
    pub(crate) fn newer(
        &self,
        seen: Option<u64>,
        configured: &[Partner],
    ) -> Option<(u64, Vec<PartnerNames>)> {
        let held = self.held();
        if seen == Some(held.version) {
            return None;
        }
        let known = configured
            .iter()
            .filter_map(|partner| held.partners.get(&partner.name).cloned());
        Some((held.version, known.collect()))
    }
}
