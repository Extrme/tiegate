//! Which points of the list are published and on which topic: only what
//! differs from every point going to the topic made from its names.

use std::collections::{HashMap, HashSet};

use gw_core::config::Point;
use gw_core::point::PointId;

/// The points that are not published as their names say.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Routes {
    /// The own topic of a point, or `None` for one that is not published.
    other: HashMap<PointId, Option<String>>,
}

impl Routes {
    pub fn new(points: &[Point]) -> Self {
        let other = points
            .iter()
            .filter_map(|point| {
                let mapping = &point.mapping;
                let topic = match mapping.mqtt {
                    true => Some(mapping.mqtt_topic.clone()?),
                    false => None,
                };
                Some((point.id.clone(), topic))
            })
            .collect();
        Self { other }
    }

    /// The points that are not published.
    pub fn off(&self) -> HashSet<PointId> {
        let off = self.other.iter().filter(|(_, topic)| topic.is_none());
        off.map(|(point, _)| point.clone()).collect()
    }

    pub fn publishes(&self, point: &PointId) -> bool {
        !matches!(self.other.get(point), Some(None))
    }

    /// The topic the point list gives the point, if it gives one.
    pub fn own_topic(&self, point: &PointId) -> Option<&str> {
        self.other.get(point)?.as_deref()
    }
}
