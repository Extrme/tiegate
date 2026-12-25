//! The address space. A NodeId is made from the names of a point alone, so it
//! stays when points are added, removed or listed in another order.

use std::collections::HashSet;

use gw_core::config::{Point, PointKind};
use gw_core::image::PointState;
use gw_core::point::PointId;
use opcua::nodes::{
    AccessLevel, NodeBase, NodeType, ReferenceDirection, Variable, VariableBuilder,
};
use opcua::server::SubscriptionCache;
use opcua::server::address_space::AddressSpace;
use opcua::types::{
    AttributeId, DataTypeId, DataValue, DateTime, NodeId, QualifiedName, ReferenceTypeId,
    StatusCode, VariableTypeId, Variant,
};

use crate::{diagnostics, values};

/// The namespace of the nodes. Clients ask the server for its index.
pub const NAMESPACE: &str = "urn:tiegate:points";

/// The property of each point that holds the partner's quality.
const QUALITY: &str = "Quality";

/// A name must not be able to pass for a level of the path.
pub(crate) fn escape(part: &str) -> String {
    part.replace('%', "%25").replace('/', "%2F")
}

/// The identifier of a point's NodeId, `partner/domain/name`, with `%` and
/// `/` within a name written as `%25` and `%2F`.
pub fn identifier(point: &PointId) -> String {
    format!(
        "{}/{}/{}",
        escape(point.partner()),
        escape(point.domain()),
        escape(point.name())
    )
}

/// Cannot be taken for a point, which has one `/` less.
fn quality_node(index: u16, identifier: &str) -> NodeId {
    NodeId::new(index, format!("{identifier}/{QUALITY}"))
}

/// A variable a client can read only. It has no value yet.
pub(crate) fn variable(node: &NodeId, name: &str, data_type: DataTypeId) -> Variable {
    named_variable(node, name, name, data_type)
}

/// As [`variable`], shown under another name than it is browsed by.
fn named_variable(node: &NodeId, name: &str, shown: &str, data_type: DataTypeId) -> Variable {
    let browse_name = QualifiedName::new(node.namespace, name);
    let mut variable = VariableBuilder::new(node, browse_name, shown)
        .data_type(data_type)
        .access_level(AccessLevel::CURRENT_READ)
        .user_access_level(AccessLevel::CURRENT_READ)
        .build();
    // Empty, not absent: the library drops the status of an absent value,
    // and the node would then read as good.
    let waiting = StatusCode::BadWaitingForInitialData;
    variable.set_data_value(values::data_value(
        Variant::Empty,
        waiting,
        None,
        DateTime::now(),
    ));
    variable
}

/// The folder of the partner and, for a point in a domain, that of the domain.
fn folders(point: &PointId) -> (String, Option<String>) {
    let partner = escape(point.partner());
    let domain = point.domain();
    let domain = (!domain.is_empty()).then(|| format!("{partner}/{}", escape(domain)));
    (partner, domain)
}

/// Puts the folders and variables of `points` into `space`, all in the
/// namespace with index `index`. Folders that are there already are used.
pub(crate) fn add<'a>(
    space: &mut AddressSpace,
    index: u16,
    points: impl IntoIterator<Item = &'a Point>,
) {
    // A folder has as many `/` as it lies deep, so no two nodes can collide.
    let folder = |space: &mut AddressSpace, path: &str, name: &str, parent: &NodeId| {
        let node = NodeId::new(index, path);
        if !space.node_exists(&node) {
            space.add_folder(&node, QualifiedName::new(index, name), name, parent);
        }
        node
    };

    for point in points.into_iter().filter(|point| point.mapping.opcua) {
        let id = &point.id;
        let (partner, domain) = folders(id);
        let objects = NodeId::objects_folder_id();
        let mut parent = folder(space, &partner, id.partner(), &objects);
        // What a partner holds outside of any domain lies below it directly.
        if let Some(path) = domain {
            parent = folder(space, &path, id.domain(), &parent);
        }

        let node = NodeId::new(index, identifier(id));
        let data_type = match point.kind {
            PointKind::Real => DataTypeId::Float,
            PointKind::Discrete => DataTypeId::Int32,
            PointKind::State => DataTypeId::Byte,
        };
        let shown = named_variable(&node, id.name(), point.display_name(), data_type);
        space.add_variables(vec![shown], &parent);

        let quality = quality_node(index, &identifier(id));
        let property_type = NodeId::from(VariableTypeId::PropertyType);
        space.insert(
            variable(&quality, QUALITY, DataTypeId::String),
            Some(&[
                (
                    &node,
                    &ReferenceTypeId::HasProperty,
                    ReferenceDirection::Inverse,
                ),
                (
                    &property_type,
                    &ReferenceTypeId::HasTypeDefinition,
                    ReferenceDirection::Forward,
                ),
            ]),
        );
    }
}

/// Takes the nodes of `points` out of `space` and tells who follows them that
/// they are gone.
pub(crate) fn remove(
    space: &mut AddressSpace,
    subscriptions: &SubscriptionCache,
    index: u16,
    points: &[PointId],
) {
    let now = DateTime::now();
    let nodes: Vec<NodeId> = points
        .iter()
        .flat_map(|point| {
            let identifier = identifier(point);
            let quality = quality_node(index, &identifier);
            [NodeId::new(index, identifier), quality]
        })
        .collect();
    let gone = values::data_value(Variant::Empty, StatusCode::BadNodeIdUnknown, None, now);
    let changes = nodes.iter();
    subscriptions.notify_data_change(changes.map(|node| (gone.clone(), node, AttributeId::Value)));
    for node in &nodes {
        space.delete(node, true);
    }
}

/// Removes the folders that held points `before` and hold none of `after`. The
/// folder of a partner whose status is shown stays.
pub(crate) fn prune<'a>(
    space: &mut AddressSpace,
    index: u16,
    before: impl IntoIterator<Item = &'a PointId>,
    after: impl IntoIterator<Item = &'a PointId>,
) {
    let mut held = HashSet::new();
    for point in after {
        let (partner, domain) = folders(point);
        held.insert(partner);
        held.extend(domain);
    }
    for point in before {
        let (partner, domain) = folders(point);
        if let Some(domain) = domain
            && !held.contains(&domain)
        {
            space.delete(&NodeId::new(index, domain.as_str()), true);
        }
        let status = NodeId::new(index, format!("{partner}/{}", diagnostics::FOLDER));
        if !held.contains(&partner) && !space.node_exists(&status) {
            space.delete(&NodeId::new(index, partner.as_str()), true);
        }
    }
}

/// Shows the point under another name.
pub(crate) fn rename(space: &mut AddressSpace, index: u16, point: &Point) {
    let node = NodeId::new(index, identifier(&point.id));
    if let Some(NodeType::Variable(variable)) = space.find_mut(&node) {
        variable.set_display_name(point.display_name().into());
    }
}

/// Writes `states` into the nodes in one step and then reports every one of
/// them to who follows its node, so that no change within the step is merged.
/// A point without a node is passed over.
pub(crate) fn publish(
    space: &mut AddressSpace,
    subscriptions: &SubscriptionCache,
    index: u16,
    states: &[PointState],
) {
    let now = DateTime::now();
    let mut changes: Vec<(DataValue, NodeId)> = Vec::with_capacity(states.len() * 2);
    for state in states {
        let identifier = identifier(&state.point);
        let quality = quality_node(index, &identifier);
        let nodes = [
            (NodeId::new(index, identifier), values::value(state, now)),
            (quality, values::quality(state, now)),
        ];
        for (node, value) in nodes {
            let Some(NodeType::Variable(variable)) = space.find_mut(&node) else {
                continue;
            };
            variable.set_data_value(value.clone());
            changes.push((value, node));
        }
    }
    let changes = changes.iter();
    subscriptions
        .notify_data_change(changes.map(|(value, node)| (value.clone(), node, AttributeId::Value)));
}
