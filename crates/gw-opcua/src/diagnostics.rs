//! Nodes that show operators how the connection to a partner stands, under
//! `partner/%status`. No name of a domain or point can be written like this,
//! since `%` within a name is written as `%25`.

use gw_core::status::Status;
use opcua::nodes::NodeType;
use opcua::server::SubscriptionCache;
use opcua::server::address_space::AddressSpace;
use opcua::types::{
    AttributeId, DataTypeId, DataValue, DateTime, NodeId, QualifiedName, StatusCode, Variant,
};

use crate::nodes::{escape, variable};
use crate::values::{data_value, date_time};

/// The folder of a partner's status, below its own folder.
pub(crate) const FOLDER: &str = "%status";

/// Each node of a partner's status: its name, type and what it holds. Empty for
/// what is not known yet.
fn fields(status: &Status) -> [(&'static str, DataTypeId, Variant); 7] {
    let last_report = status.last_report.map(date_time);
    let table_id = status.table_id.as_deref();
    let errors = status.errors;
    [
        ("State", DataTypeId::String, status.state.name().into()),
        (
            "LastReport",
            DataTypeId::DateTime,
            last_report.map_or(Variant::Empty, Variant::from),
        ),
        (
            "TableId",
            DataTypeId::String,
            table_id.map_or(Variant::Empty, Variant::from),
        ),
        (
            "FailedConnects",
            DataTypeId::UInt64,
            errors.failed_connects.into(),
        ),
        (
            "LostConnections",
            DataTypeId::UInt64,
            errors.lost_connections.into(),
        ),
        (
            "BadMessages",
            DataTypeId::UInt64,
            errors.bad_messages.into(),
        ),
        (
            "TimeImplausible",
            DataTypeId::Boolean,
            status.time_implausible.into(),
        ),
    ]
}

fn node(index: u16, partner: &str, name: &str) -> NodeId {
    NodeId::new(index, format!("{}/{FOLDER}/{name}", escape(partner)))
}

/// Without a source time, which would make the library hold back what follows
/// too closely (docs/opcua.md).
fn value(value: Variant) -> DataValue {
    let status = match value {
        Variant::Empty => StatusCode::BadWaitingForInitialData,
        _ => StatusCode::Good,
    };
    data_value(value, status, None, DateTime::now())
}

/// Puts the nodes of `partner` into `space`, if they are not there yet. They
/// hold nothing until [`publish`] writes them.
pub(crate) fn add(space: &mut AddressSpace, index: u16, partner: &str) {
    let parent = NodeId::new(index, escape(partner));
    // Partners without points have no folder yet.
    if !space.node_exists(&parent) {
        let name = QualifiedName::new(index, partner);
        space.add_folder(&parent, name, partner, &NodeId::objects_folder_id());
    }
    let folder = NodeId::new(index, format!("{}/{FOLDER}", escape(partner)));
    if space.node_exists(&folder) {
        return;
    }
    // By browse path, too, no point must be taken for it.
    let name = QualifiedName::new(index, FOLDER);
    space.add_folder(&folder, name, "Status", &parent);
    for (name, data_type, _) in fields(&Status::default()) {
        let id = node(index, partner, name);
        space.add_variables(vec![variable(&id, name, data_type)], &folder);
    }
}

/// Takes the nodes of `partner`'s status out of `space`, and its folder if it
/// holds nothing else.
pub(crate) fn remove(space: &mut AddressSpace, index: u16, partner: &str) {
    for (name, _, _) in fields(&Status::default()) {
        space.delete(&node(index, partner, name), true);
    }
    let folder = NodeId::new(index, format!("{}/{FOLDER}", escape(partner)));
    space.delete(&folder, true);
}

/// Writes what differs between `before` and `after`, or everything without a
/// `before`, and reports it.
pub(crate) fn publish(
    space: &mut AddressSpace,
    subscriptions: &SubscriptionCache,
    index: u16,
    partner: &str,
    before: Option<&Status>,
    after: &Status,
) {
    let before = before.map(fields);
    let mut changes = Vec::new();
    for (field, (name, _, held)) in fields(after).into_iter().enumerate() {
        if before.as_ref().is_some_and(|was| was[field].2 == held) {
            continue;
        }
        changes.push((value(held), node(index, partner, name)));
    }
    write(space, subscriptions, changes);
}

/// Nobody writes the status any more: what the nodes hold, `last`, is kept and
/// marked as not to be relied on.
pub(crate) fn abandoned(
    space: &mut AddressSpace,
    subscriptions: &SubscriptionCache,
    index: u16,
    partner: &str,
    last: &Status,
) {
    let changes = fields(last).into_iter().map(|(name, _, held)| {
        let status = StatusCode::BadNoCommunication;
        let value = data_value(held, status, None, DateTime::now());
        (value, node(index, partner, name))
    });
    write(space, subscriptions, changes.collect());
}

fn write(
    space: &mut AddressSpace,
    subscriptions: &SubscriptionCache,
    mut changes: Vec<(DataValue, NodeId)>,
) {
    changes.retain(|(value, node)| {
        let Some(NodeType::Variable(variable)) = space.find_mut(node) else {
            return false;
        };
        variable.set_data_value(value.clone());
        true
    });
    let changes = changes.iter();
    subscriptions
        .notify_data_change(changes.map(|(value, node)| (value.clone(), node, AttributeId::Value)));
}
