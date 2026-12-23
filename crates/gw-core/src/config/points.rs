//! The point list: a CSV file with the columns `partner`, `domain`, `name` and
//! `type`. An empty domain stands for what a partner holds outside of any.

use std::collections::HashMap;
use std::path::Path;

use csv::{ReaderBuilder, StringRecord, Trim};

use super::{Point, PointKind, Problems};
use crate::point::PointId;

const COLUMNS: [&str; 4] = ["partner", "domain", "name", "type"];

/// Where each column is, or `None` with the problem noted.
fn columns(header: &StringRecord, problems: &mut Problems) -> Option<[usize; 4]> {
    for name in header {
        if !COLUMNS.contains(&name) {
            problems.add(Some(1), format!("unknown column {name}"));
        }
    }
    let mut places = [0; 4];
    for (place, column) in places.iter_mut().zip(COLUMNS) {
        let mut found = header.iter().enumerate().filter(|(_, n)| *n == column);
        match (found.next(), found.next()) {
            (Some((at, _)), None) => *place = at,
            (None, _) => problems.add(Some(1), format!("column {column} is missing")),
            (Some(_), Some(_)) => {
                problems.add(Some(1), format!("column {column} is there twice"));
            }
        }
    }
    problems.found.is_empty().then_some(places)
}

/// A name as MMS can carry it.
fn printable(text: &str) -> bool {
    text.len() <= 255 && text.bytes().all(|b| (0x20..0x7f).contains(&b))
}

pub(super) fn read(path: &Path, partners: &[String], problems: &mut Problems) -> Vec<Point> {
    let mut points = Vec::new();
    let reader = ReaderBuilder::new().trim(Trim::All).from_path(path);
    let mut reader = match reader {
        Ok(reader) => reader,
        Err(error) => {
            problems.add(None, format!("cannot be read: {error}"));
            return points;
        }
    };
    let places = match reader.headers() {
        Ok(header) => columns(header, problems),
        Err(error) => {
            problems.add(Some(1), format!("cannot be read: {error}"));
            None
        }
    };
    let Some([partner_at, domain_at, name_at, type_at]) = places else {
        return points;
    };

    let mut first_seen = HashMap::new();
    for record in reader.records() {
        let record = match record {
            Ok(record) => record,
            Err(error) => {
                let line = error.position().map(csv::Position::line);
                problems.add(line, error.to_string());
                if error.is_io_error() {
                    break;
                }
                continue;
            }
        };
        let line = record.position().map(csv::Position::line);
        let field = |at: usize| record.get(at).unwrap_or_default();
        let (partner, domain, name) = (field(partner_at), field(domain_at), field(name_at));
        let before = problems.found.len();

        if partner.is_empty() {
            problems.add(line, "the point names no partner");
        } else if !partners.iter().any(|other| other == partner) {
            problems.add(line, format!("no partner is called {partner}"));
        }
        if name.is_empty() {
            problems.add(line, "the point has no name");
        }
        if !printable(domain) || !printable(name) {
            problems.add(line, "names are up to 255 printable ASCII characters");
        }
        let kind = match field(type_at) {
            "real" => Some(PointKind::Real),
            "discrete" => Some(PointKind::Discrete),
            "state" => Some(PointKind::State),
            other => {
                let message = format!("unknown type {other}: real, discrete or state");
                problems.add(line, message);
                None
            }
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
            points.push(Point { id, kind });
        }
    }
    if first_seen.is_empty() && problems.found.is_empty() {
        problems.add(None, "there are no points");
    }
    points
}
