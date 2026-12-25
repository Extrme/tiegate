//! The point list: a CSV file with the columns `partner`, `domain`, `name` and
//! `type`. An empty domain stands for what a partner holds outside of any.
//!
//! Further columns map a point to the outputs, and each may be left out:
//! `opcua` and `mqtt` (`yes` or `no`), `opcua_name` and `mqtt_topic`. An empty
//! field is as if the column were not there.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};

use csv::{ErrorKind, ReaderBuilder, StringRecord, Trim};

use super::{Mapping, Point, PointKind, Problems};
use crate::point::PointId;
use crate::topic;

/// The columns every list has, and those that may be there.
const COLUMNS: [&str; 4] = ["partner", "domain", "name", "type"];
const MAPPING: [&str; 4] = ["opcua", "mqtt", "opcua_name", "mqtt_topic"];
/// What an MQTT topic can be long, in bytes.
const LONGEST_TOPIC: usize = 65_535;
/// How long a name shown in OPC UA can be, in bytes.
const LONGEST_NAME: usize = 255;

/// The line of the file on which what the reader found at `byte` begins. The
/// reader's own count takes neither blank lines nor the end of a Windows line
/// into account.
struct Lines<'a> {
    content: &'a [u8],
    /// How far the lines have been counted, and how many there are to there:
    /// counting from the start for every point takes a long list for ever.
    counted: Cell<(usize, u64)>,
}

impl Lines<'_> {
    fn at(&self, position: &csv::Position) -> u64 {
        let mut start = usize::try_from(position.byte()).unwrap_or(usize::MAX);
        while matches!(self.content.get(start), Some(b'\r' | b'\n')) {
            start += 1;
        }
        let start = start.min(self.content.len());
        let (mut from, mut line) = self.counted.get();
        if start < from {
            (from, line) = (0, 1);
        }
        let more = self.content.get(from..start).unwrap_or_default();
        line += more.iter().filter(|&&byte| byte == b'\n').count() as u64;
        self.counted.set((start, line));
        line
    }
}

/// Where each column is; `None` for one that cannot be told.
struct Columns {
    required: [Option<usize>; 4],
    mapping: [Option<usize>; 4],
}

fn columns(header: &StringRecord, line: u64, problems: &mut Problems) -> Columns {
    for name in header {
        if !COLUMNS.contains(&name) && !MAPPING.contains(&name) {
            problems.add(Some(line), format!("unknown column {name}"));
        }
    }
    let mut at = |column: &str, needed: bool| {
        let mut found = header.iter().enumerate().filter(|(_, n)| *n == column);
        match (found.next(), found.next()) {
            (Some((at, _)), None) => Some(at),
            (None, _) => {
                if needed {
                    problems.add(Some(line), format!("column {column} is missing"));
                }
                None
            }
            (Some(_), Some(_)) => {
                problems.add(Some(line), format!("column {column} is there twice"));
                None
            }
        }
    };
    Columns {
        required: COLUMNS.map(|column| at(column, true)),
        mapping: MAPPING.map(|column| at(column, false)),
    }
}

fn switch(column: &str, text: &str, line: Option<u64>, problems: &mut Problems) -> bool {
    match text {
        "" | "yes" => true,
        "no" => false,
        _ => {
            problems.add(line, format!("{column} is yes or no"));
            true
        }
    }
}

/// What is wrong with a topic somebody wrote.
fn topic_problem(topic: &str) -> Option<&'static str> {
    if topic.contains(['+', '#']) {
        Some("mqtt_topic must not hold + or #, the wildcards of a subscription")
    } else if topic.split('/').any(str::is_empty) {
        Some("mqtt_topic has an empty level")
    } else if topic.starts_with('$') {
        Some("mqtt_topic must not begin with $, which is the broker's")
    } else if topic.chars().any(char::is_control) {
        Some("mqtt_topic must not hold control characters")
    } else if topic.len() > LONGEST_TOPIC {
        Some("mqtt_topic is longer than MQTT can carry")
    } else {
        None
    }
}

/// The mapping of the record, from the fields of the columns in [`MAPPING`].
fn mapping(fields: [&str; 4], line: Option<u64>, problems: &mut Problems) -> Mapping {
    let [opcua, mqtt, opcua_name, mqtt_topic] = fields;
    let given = |text: &str| (!text.is_empty()).then(|| text.to_owned());
    if opcua_name.len() > LONGEST_NAME || opcua_name.chars().any(char::is_control) {
        let message = "opcua_name is up to 255 bytes without control characters";
        problems.add(line, message);
    }
    if let Some(wrong) = given(mqtt_topic).as_deref().and_then(topic_problem) {
        problems.add(line, wrong);
    }
    Mapping {
        opcua: switch("opcua", opcua, line, problems),
        mqtt: switch("mqtt", mqtt, line, problems),
        opcua_name: given(opcua_name),
        mqtt_topic: given(mqtt_topic),
    }
}

/// Every topic that is published has to be that of one point only, and not
/// that of the state of a connection.
fn topics(points: &[(u64, Point)], partners: &[String], problems: &mut Problems) {
    let status: HashSet<String> = partners.iter().map(|p| topic::status(p)).collect();
    let mut taken: HashMap<String, (u64, &Point)> = HashMap::new();
    for (line, point) in points.iter().filter(|(_, point)| point.mapping.mqtt) {
        let topic = point.topic();
        if status.contains(&topic) && point.mapping.mqtt_topic.is_some() {
            let message = format!("{topic} is where the state of a connection is published");
            problems.add(Some(*line), message);
        }
        match taken.get(&topic) {
            // Two points never have the same topic from their names alone.
            Some((first, other)) => {
                let message = format!(
                    "point {} has the topic {topic}, which point {} has on line {first}",
                    point.id, other.id
                );
                problems.add(Some(*line), message);
            }
            None => {
                taken.insert(topic, (*line, point));
            }
        }
    }
}

/// A name as MMS can carry it.
fn printable(text: &str) -> bool {
    text.len() <= 255 && text.bytes().all(|b| (0x20..0x7f).contains(&b))
}

/// What is wrong with a record, without the line numbers of the reader.
fn describe(error: &csv::Error) -> String {
    match error.kind() {
        ErrorKind::UnequalLengths {
            expected_len, len, ..
        } => format!("{len} fields, where the header has {expected_len}"),
        ErrorKind::Utf8 { .. } => "not valid UTF-8".to_owned(),
        _ => error.to_string(),
    }
}

/// Reads the points. `partners` is `None` if they are not all known; `named`
/// holds those that are. What is allowed but odd goes to `remarks`.
pub(super) fn read(
    content: &[u8],
    partners: Option<&[String]>,
    named: &[String],
    problems: &mut Problems,
    remarks: &mut Problems,
) -> Vec<Point> {
    // Each with its line.
    let mut points: Vec<(u64, Point)> = Vec::new();
    let lines = Lines {
        content,
        counted: Cell::new((0, 1)),
    };
    let mut reader = ReaderBuilder::new().trim(Trim::All).from_reader(content);
    let header_line = lines.at(&csv::Position::new());
    let columns = match reader.headers() {
        Ok(header) => columns(header, header_line, problems),
        Err(error) => {
            problems.add(Some(header_line), describe(&error));
            return Vec::new();
        }
    };

    let [partner_at, domain_at, name_at, type_at] = columns.required;
    let mut first_seen = HashMap::new();
    for record in reader.records() {
        let record = match record {
            Ok(record) => record,
            Err(error) => {
                let line = error.position().map(|p| lines.at(p));
                problems.add(line, describe(&error));
                if error.is_io_error() {
                    break;
                }
                continue;
            }
        };
        let line = record.position().map(|p| lines.at(p));
        // What a column that cannot be told holds is not judged.
        let field = |at: Option<usize>| at.map(|at| record.get(at).unwrap_or_default());
        let (partner, domain, name) = (field(partner_at), field(domain_at), field(name_at));
        let before = problems.found.len();

        match partner {
            Some("") => problems.add(line, "the point names no partner"),
            Some(partner) if partners.is_some_and(|all| !all.iter().any(|p| p == partner)) => {
                problems.add(line, format!("no partner is called {partner}"));
            }
            _ => {}
        }
        if name == Some("") {
            problems.add(line, "the point has no name");
        }
        if ![domain, name].into_iter().flatten().all(printable) {
            problems.add(line, "names are up to 255 printable ASCII characters");
        }
        let kind = match field(type_at) {
            Some("real") => Some(PointKind::Real),
            Some("discrete") => Some(PointKind::Discrete),
            Some("state") => Some(PointKind::State),
            Some(other) => {
                let message = format!("unknown type {other}: real, discrete or state");
                problems.add(line, message);
                None
            }
            None => None,
        };
        let further = columns.mapping.map(|at| field(at).unwrap_or_default());
        let mapping = mapping(further, line, problems);

        let (Some(partner), Some(domain), Some(name)) = (partner, domain, name) else {
            continue;
        };
        let id = PointId::new(partner, domain, name);
        if let Some(first) = first_seen.get(&id) {
            problems.add(
                line,
                format!("point {id} is there already, on line {first}"),
            );
        } else {
            first_seen.insert(id.clone(), line.unwrap_or_default());
        }
        if let Some(kind) = kind
            && problems.found.len() == before
        {
            let line = line.unwrap_or_default();
            if !mapping.opcua && !mapping.mqtt {
                let message = format!("point {id} is switched off for OPC UA and for MQTT");
                remarks.add(Some(line), message);
            }
            points.push((line, Point { id, kind, mapping }));
        }
    }
    topics(&points, named, problems);
    points.into_iter().map(|(_, point)| point).collect()
}
