//! The address space. A NodeId is made from the names of a point alone, so it
//! stays when points are added, removed or listed in another order.

use std::collections::HashSet;

use gw_core::config::{Point, PointKind};
use gw_core::point::PointId;
use opcua::nodes::{AccessLevel, VariableBuilder};
use opcua::server::address_space::AddressSpace;
use opcua::types::{DataTypeId, DataValue, DateTime, NodeId, QualifiedName, StatusCode, Variant};

/// The namespace of the nodes. Clients ask the server for its index.
pub const NAMESPACE: &str = "urn:tiegate:points";

/// A name must not be able to pass for a level of the path.
fn escape(part: &str) -> String {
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

    for point in points {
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
        let name = QualifiedName::new(index, id.name());
        let mut variable = VariableBuilder::new(&node, name, id.name())
            .data_type(data_type)
            .access_level(AccessLevel::CURRENT_READ)
            .user_access_level(AccessLevel::CURRENT_READ)
            .build();
        // Empty, not absent: the library drops the status of an absent value,
        // and the node would then read as good.
        variable.set_data_value(DataValue {
            value: Some(Variant::Empty),
            status: Some(StatusCode::BadWaitingForInitialData),
            source_timestamp: None,
            source_picoseconds: None,
            server_timestamp: Some(DateTime::now()),
            server_picoseconds: None,
        });
        space.add_variables(vec![variable], &parent);
    }
}
