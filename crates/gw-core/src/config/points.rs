//! The point list: a CSV file with the columns `partner`, `domain`, `name` and
//! `type`. An empty domain stands for what a partner holds outside of any.

use std::collections::HashMap;
use std::path::Path;

use csv::{ErrorKind, ReaderBuilder, StringRecord, Trim};

use super::{Point, PointKind, Problems};
use crate::point::PointId;

const COLUMNS: [&str; 4] = ["partner", "domain", "name", "type"];

/// The line of the file on which what the reader found at `byte` begins. The
/// reader's own count takes neither blank lines nor the end of a Windows line
/// into account.
struct Lines<'a> {
    content: &'a [u8],
}

impl Lines<'_> {
    fn at(&self, position: &csv::Position) -> u64 {
        let mut start = usize::try_from(position.byte()).unwrap_or(usize::MAX);
        while matches!(self.content.get(start), Some(b'\r' | b'\n')) {
            start += 1;
        }
        let before = self.content.get(..start).unwrap_or(self.content);
        before.iter().filter(|&&byte| byte == b'\n').count() as u64 + 1
    }
}

/// Where each column is; `None` for one that cannot be told.
fn columns(header: &StringRecord, line: u64, problems: &mut Problems) -> [Option<usize>; 4] {
    for name in header {
        if !COLUMNS.contains(&name) {
            problems.add(Some(line), format!("unknown column {name}"));
        }
    }
    COLUMNS.map(|column| {
        let mut found = header.iter().enumerate().filter(|(_, n)| *n == column);
        match (found.next(), found.next()) {
            (Some((at, _)), None) => Some(at),
            (None, _) => {
                problems.add(Some(line), format!("column {column} is missing"));
                None
            }
            (Some(_), Some(_)) => {
                problems.add(Some(line), format!("column {column} is there twice"));
                None
            }
        }
    })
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

/// Reads the points. `partners` is `None` if they are not all known.
pub(super) fn read(
    path: &Path,
    partners: Option<&[String]>,
    problems: &mut Problems,
) -> Vec<Point> {
    let mut points = Vec::new();
    let content = match std::fs::read(path) {
        Ok(content) => content,
        Err(error) => {
            problems.add(None, format!("cannot be read: {error}"));
            return points;
        }
    };
    let lines = Lines { content: &content };
    let mut reader = ReaderBuilder::new()
        .trim(Trim::All)
        .from_reader(content.as_slice());
    let header_line = lines.at(&csv::Position::new());
    let [partner_at, domain_at, name_at, type_at] = match reader.headers() {
        Ok(header) => columns(header, header_line, problems),
        Err(error) => {
            problems.add(Some(header_line), describe(&error));
            return points;
        }
    };

    let mut first_seen = HashMap::new();
    let mut records = 0_usize;
    for record in reader.records() {
        records += 1;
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
            points.push(Point { id, kind });
        }
    }
    if records == 0 && problems.found.is_empty() {
        problems.add(None, "there are no points");
    }
    points
}
