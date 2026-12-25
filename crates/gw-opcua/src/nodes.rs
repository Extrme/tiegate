//! The address space. A NodeId is made from the names of a point alone, so it
//! stays when points are added, removed or listed in another order.

use std::collections::HashSet;

use gw_core::config::{Point, PointKind};
use gw_core::image::PointState;
use gw_core::point::PointId;
use opcua::nodes::{AccessLevel, NodeType, ReferenceDirection, Variable, VariableBuilder};
use opcua::server::SubscriptionCache;
use opcua::server::address_space::AddressSpace;
use opcua::types::{
    AttributeId, DataTypeId, DataValue, DateTime, NodeId, QualifiedName, ReferenceTypeId,
    StatusCode, VariableTypeId, Variant,
};

use crate::values;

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

/// Puts the folders and variables of `points` into `space`, all in the
/// namespace with index `index`.
pub(crate) fn add(space: &mut AddressSpace, index: u16, points: &[Point]) {
    // A folder has as many `/` as it lies deep, so no two nodes can collide.
    let mut folders = HashSet::new();
    let mut folder = |space: &mut AddressSpace, path: String, name: &str, parent: &NodeId| {
        let node = NodeId::new(index, path.as_str());
        if folders.insert(path) {
            space.add_folder(&node, QualifiedName::new(index, name), name, parent);
        }
        node
    };

    for point in points.iter().filter(|point| point.mapping.opcua) {
        let id = &point.id;
        let partner = escape(id.partner());
        let objects = NodeId::objects_folder_id();
        let mut parent = folder(space, partner.clone(), id.partner(), &objects);
        // What a partner holds outside of any domain lies below it directly.
        if !id.domain().is_empty() {
            let path = format!("{partner}/{}", escape(id.domain()));
            parent = folder(space, path, id.domain(), &parent);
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
