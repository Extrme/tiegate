//! Which points of the list are published and on which topic: only what
//! differs from every point going to the topic made from its names.

use std::collections::{HashMap, HashSet};

use gw_core::config::Point;
use gw_core::point::PointId;
use gw_core::topic;

/// Which points are published, and those of them that are not published as
/// their names say.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Routes {
    /// Every point there is; `None` where it is not said, and then every point
    /// goes by its names.
    known: Option<HashSet<PointId>>,
    /// The own topic of a point, or `None` for one that is not published.
    other: HashMap<PointId, Option<String>>,
}

impl Routes {
    /// The routes of the point list, all partners of it.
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
        let known = points.iter().map(|point| point.id.clone()).collect();
        Self {
            known: Some(known),
            other,
        }
    }

    /// The points that are not published.
    pub fn off(&self) -> HashSet<PointId> {
        let off = self.other.iter().filter(|(_, topic)| topic.is_none());
        off.map(|(point, _)| point.clone()).collect()
    }

    pub fn publishes(&self, point: &PointId) -> bool {
        match self.other.get(point) {
            Some(topic) => topic.is_some(),
            // One that has been taken out of the list is not published.
            None => self
                .known
                .as_ref()
                .is_none_or(|known| known.contains(point)),
        }
    }

    /// The topic the point list gives the point, if it gives one.
    pub fn own_topic(&self, point: &PointId) -> Option<&str> {
        self.other.get(point)?.as_deref()
    }

    /// Where the point is published, if it is.
    pub(crate) fn topic(&self, point: &PointId) -> Option<String> {
        self.publishes(point).then(|| match self.own_topic(point) {
            Some(own) => own.to_owned(),
            None => topic::value(point),
        })
    }

    /// The topics of all published points, by partner; `None` where the points
    /// are not known.
    pub(crate) fn topics(&self) -> Option<impl Iterator<Item = (&str, String)>> {
        let known = self.known.as_ref()?;
        Some(
            known
                .iter()
                .filter_map(|point| Some((point.partner(), self.topic(point)?))),
        )
    }
}
