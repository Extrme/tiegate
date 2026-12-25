//! What differs between the configuration that runs and another one, and with
//! that what a reload rebuilds. Only what changed is rebuilt.

use std::collections::{BTreeMap, BTreeSet};

use super::{Config, Mapping, Point, PointKind};
use crate::point::PointId;

/// What becomes of an output, or of another part there may be one of.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Change {
    #[default]
    Kept,
    Started,
    Stopped,
    /// Taken down and set up anew.
    Rebuilt,
}

impl Change {
    fn of<T: PartialEq>(old: Option<&T>, new: Option<&T>) -> Self {
        Self::by(old, new, |old, new| old != new)
    }

    fn by<T>(old: Option<&T>, new: Option<&T>, rebuild: impl Fn(&T, &T) -> bool) -> Self {
        match (old, new) {
            (None, None) => Change::Kept,
            (None, Some(_)) => Change::Started,
            (Some(_), None) => Change::Stopped,
            (Some(old), Some(new)) if rebuild(old, new) => Change::Rebuilt,
            (Some(_), Some(_)) => Change::Kept,
        }
    }
}

/// What a reload does.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    pub partners_added: Vec<String>,
    pub partners_removed: Vec<String>,
    /// Partners whose connection is set up anew: their settings or their
    /// points have changed.
    pub partners_rebuilt: Vec<String>,
    pub points_added: Vec<PointId>,
    pub points_removed: Vec<PointId>,
    /// Points that stay and appear otherwise in an output.
    pub points_remapped: Vec<PointId>,
    pub opcua: Change,
    pub mqtt: Change,
    /// The buffer of MQTT moves to another file.
    pub buffer_moved: bool,
    /// Only how much the buffer holds changes.
    pub buffer_resized: bool,
    pub metrics: Change,
    pub capture: Change,
    pub clock: Change,
    /// How many state changes may wait for an output.
    pub queues: bool,
}

/// What of a partner's points the connection to it depends on.
fn asked_of_partners(points: &[Point]) -> BTreeMap<&str, Vec<(&PointId, PointKind)>> {
    let mut partners: BTreeMap<&str, Vec<_>> = BTreeMap::new();
    for point in points {
        let asked = (&point.id, point.kind);
        partners.entry(point.id.partner()).or_default().push(asked);
    }
    // The order of the list is nothing to the partner.
    for asked in partners.values_mut() {
        asked.sort_by(|a, b| a.0.cmp(b.0));
    }
    partners
}

impl Plan {
    pub fn between(old: &Config, new: &Config) -> Self {
        let mut plan = Plan {
            metrics: Change::of(old.metrics.as_ref(), new.metrics.as_ref()),
            capture: Change::of(old.capture.as_ref(), new.capture.as_ref()),
            clock: Change::of(old.clock.as_ref(), new.clock.as_ref()),
            queues: old.state_change_limit != new.state_change_limit,
            opcua: Change::of(old.opcua.as_ref(), new.opcua.as_ref()),
            mqtt: Change::by(old.mqtt.as_ref(), new.mqtt.as_ref(), |old, new| {
                // The buffer is not part of the connection to the broker.
                let mut link = old.clone();
                link.buffer = new.buffer.clone();
                link.buffer_limit = new.buffer_limit;
                link != *new
            }),
            ..Plan::default()
        };
        if let (Some(old), Some(new)) = (&old.mqtt, &new.mqtt) {
            plan.buffer_moved = old.buffer != new.buffer;
            plan.buffer_resized = !plan.buffer_moved && old.buffer_limit != new.buffer_limit;
        }

        let before: BTreeMap<_, _> = old.partners.iter().map(|p| (&p.name, p)).collect();
        let after: BTreeMap<_, _> = new.partners.iter().map(|p| (&p.name, p)).collect();
        let (asked_before, asked_after) = (
            asked_of_partners(&old.points),
            asked_of_partners(&new.points),
        );
        for (name, partner) in &after {
            let asked = |all: &BTreeMap<&str, _>| all.get(name.as_str()).cloned();
            match before.get(name) {
                None => plan.partners_added.push((*name).clone()),
                // What is captured is wired into the connection.
                Some(was)
                    if was != partner
                        || asked(&asked_before) != asked(&asked_after)
                        || plan.capture != Change::Kept =>
                {
                    plan.partners_rebuilt.push((*name).clone());
                }
                Some(_) => {}
            }
        }
        let gone = before.keys().filter(|name| !after.contains_key(*name));
        plan.partners_removed = gone.map(|name| (*name).clone()).collect();

        let mapped = |config: &Config| -> BTreeMap<PointId, Mapping> {
            let points = config.points.iter();
            points
                .map(|point| (point.id.clone(), point.mapping.clone()))
                .collect()
        };
        let (old_points, new_points) = (mapped(old), mapped(new));
        for (id, mapping) in &new_points {
            match old_points.get(id) {
                None => plan.points_added.push(id.clone()),
                Some(was) if was != mapping => plan.points_remapped.push(id.clone()),
                Some(_) => {}
            }
        }
        let gone = old_points.keys().filter(|id| !new_points.contains_key(id));
        plan.points_removed = gone.cloned().collect();
        plan
    }

    pub fn is_empty(&self) -> bool {
        *self == Plan::default()
    }

    /// What is done, one thing per line, for people.
    pub fn describe(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for (names, what) in [
            (&self.partners_added, "is connected to"),
            (&self.partners_removed, "is disconnected"),
            (&self.partners_rebuilt, "reconnects and synchronises"),
        ] {
            let names: BTreeSet<_> = names.iter().collect();
            lines.extend(names.iter().map(|name| format!("partner {name} {what}")));
        }
        for (points, what) in [
            (&self.points_added, "added"),
            (&self.points_removed, "removed"),
            (&self.points_remapped, "mapped otherwise"),
        ] {
            match points.len() {
                0 => {}
                1 => lines.push(format!("1 point is {what}")),
                count => lines.push(format!("{count} points are {what}")),
            }
        }
        let mut say = |change: Change, what: &str, rebuilt: &str| match change {
            Change::Kept => {}
            Change::Started => lines.push(format!("{what} is started")),
            Change::Stopped => lines.push(format!("{what} is stopped")),
            Change::Rebuilt => lines.push(format!("{what} {rebuilt}")),
        };
        say(
            self.opcua,
            "the OPC UA server",
            "restarts, its clients have to connect again",
        );
        say(self.mqtt, "MQTT", "connects to the broker anew");
        say(self.metrics, "serving the metrics", "starts anew");
        say(self.capture, "capturing", "starts anew");
        say(self.clock, "checking the clock", "starts anew");
        if self.buffer_moved {
            lines.push("the MQTT buffer moves to another file".to_owned());
        }
        if self.buffer_resized {
            lines.push("the limit of the MQTT buffer changes".to_owned());
        }
        if self.queues {
            lines.push("the limit of the queues of the outputs changes".to_owned());
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use super::*;
    use crate::config::{Texts, load_texts};

    fn config(partners: &[&str], points: &str, further: &str) -> Config {
        let mut toml = format!("points = \"points.csv\"\n{further}\n");
        for partner in partners {
            let (name, port) = partner.split_once(':').unwrap();
            toml.push_str(&format!(
                "[[partner]]\nname = \"{name}\"\ntase2_version = \"2000-08\"\n\
                 bilateral_table_id = \"T\"\ndomain = \"D\"\n\
                 connect = \"{name}.invalid:{port}\"\ninsecure_without_tls = true\n"
            ));
        }
        let texts = Texts {
            config: toml,
            points: Some(format!("partner,domain,name,type,mqtt_topic\n{points}").into_bytes()),
        };
        load_texts("gateway.toml".as_ref(), &texts, None).unwrap()
    }

    const POINTS: &str = "north,D,a,real,\nsouth,D,b,real,\n";

    #[test]
    fn the_same_configuration_changes_nothing() {
        let old = config(&["north:102", "south:102"], POINTS, "");
        // Also with the points listed in another order.
        let new = config(
            &["north:102", "south:102"],
            "south,D,b,real,\nnorth,D,a,real,\n",
            "",
        );
        assert!(Plan::between(&old, &new).is_empty());
    }

    #[test]
    fn a_point_added_rebuilds_its_partner_only() {
        let old = config(&["north:102", "south:102"], POINTS, "");
        let more = format!("{POINTS}north,D,c,state,\n");
        let new = config(&["north:102", "south:102"], &more, "");
        let plan = Plan::between(&old, &new);
        assert_eq!(plan.partners_rebuilt, ["north"]);
        assert_eq!(plan.points_added, [PointId::new("north", "D", "c")]);
        assert_eq!((plan.opcua, plan.mqtt), (Change::Kept, Change::Kept));
    }

    #[test]
    fn another_mapping_rebuilds_no_connection() {
        let old = config(&["north:102", "south:102"], POINTS, "");
        let moved = "north,D,a,real,plant/a\nsouth,D,b,real,\n";
        let new = config(&["north:102", "south:102"], moved, "");
        let plan = Plan::between(&old, &new);
        assert!(plan.partners_rebuilt.is_empty());
        assert_eq!(plan.points_remapped, [PointId::new("north", "D", "a")]);
    }

    #[test]
    fn partners_come_go_and_change() {
        let old = config(&["north:102", "south:102"], POINTS, "");
        let points = "north,D,a,real,\neast,D,c,real,\n";
        let new = config(&["north:103", "east:102"], points, "");
        let plan = Plan::between(&old, &new);
        assert_eq!(plan.partners_added, ["east"]);
        assert_eq!(plan.partners_removed, ["south"]);
        assert_eq!(plan.partners_rebuilt, ["north"]);
    }

    #[test]
    fn outputs_are_rebuilt_on_their_own() {
        let old = config(&["north:102"], "north,D,a,real,\n", "[metrics]\n");
        let further = "[metrics]\nlisten = \"127.0.0.1:1\"\n[queues]\nstate_changes = 5\n";
        let new = config(&["north:102"], "north,D,a,real,\n", further);
        let plan = Plan::between(&old, &new);
        assert_eq!(plan.metrics, Change::Rebuilt);
        assert!(plan.queues);
        assert!(plan.partners_rebuilt.is_empty());
        let address: SocketAddr = "127.0.0.1:1".parse().unwrap();
        assert_eq!(new.metrics, Some(address));
    }
}
