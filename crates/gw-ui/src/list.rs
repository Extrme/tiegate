//! The point list as the screens change it. What is not changed keeps its
//! text; a changed list is written anew, with its columns in their order.

use std::collections::{HashMap, HashSet};

use gw_core::point::PointId;

/// The columns every list has, and those of the mapping.
pub const REQUIRED: [&str; 4] = ["partner", "domain", "name", "type"];
pub const MAPPING: [&str; 4] = ["opcua", "mqtt", "opcua_name", "mqtt_topic"];
pub const TYPES: [&str; 3] = ["real", "discrete", "state"];

/// The line of `text` each row begins on, the header being the first: where
/// problems of the list are told. Blank lines count.
pub fn row_lines(text: &str) -> Vec<u64> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text).as_bytes();
    let mut reader = csv::ReaderBuilder::new()
        .trim(csv::Trim::All)
        .from_reader(text);
    let (mut from, mut line) = (0, 1);
    let starts = reader.records().filter_map(|record| {
        let byte = record.ok()?.position()?.byte();
        // What the reader found begins after the ends of lines it skips.
        let mut start = usize::try_from(byte).ok()?;
        while matches!(text.get(start), Some(b'\r' | b'\n')) {
            start += 1;
        }
        let more = text.get(from..start)?;
        line += more.iter().filter(|&&byte| byte == b'\n').count() as u64;
        from = start;
        Some(line)
    });
    starts.collect()
}

/// A point as the partner knows it: partner, domain and name.
pub type Key = (String, String, String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct List {
    header: Vec<String>,
    rows: Vec<Vec<String>>,
    windows: bool,
}

impl List {
    /// Reads a list as the gateway reads it; an empty text is a list without
    /// points. What a row holds is not judged here: the check does that.
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut reader = csv::ReaderBuilder::new()
            .trim(csv::Trim::All)
            .from_reader(text.as_bytes());
        let said = |error: csv::Error| format!("the point list cannot be read: {error}");
        let header = reader.headers().map_err(said)?;
        let mut header: Vec<String> = header.iter().map(str::to_owned).collect();
        if header.is_empty() {
            header = REQUIRED.map(str::to_owned).to_vec();
        }
        for column in REQUIRED {
            if !header.iter().any(|name| name == column) {
                return Err(format!("the point list has no column {column}"));
            }
        }
        let mut seen = HashSet::new();
        for name in &header {
            let known = REQUIRED.contains(&name.as_str()) || MAPPING.contains(&name.as_str());
            if !known || !seen.insert(name) {
                return Err(format!(
                    "the point list has an unknown or a repeated column {name}"
                ));
            }
        }
        let rows = reader
            .records()
            .map(|record| Ok(record.map_err(said)?.iter().map(str::to_owned).collect()))
            .collect::<Result<_, String>>()?;
        Ok(Self {
            header,
            rows,
            windows: text.contains("\r\n"),
        })
    }

    pub fn text(&self) -> String {
        let terminator = match self.windows {
            true => csv::Terminator::CRLF,
            false => csv::Terminator::Any(b'\n'),
        };
        let mut writer = csv::WriterBuilder::new()
            .terminator(terminator)
            .from_writer(Vec::new());
        // Writing into memory cannot fail, and every row is as wide as the
        // header.
        for row in std::iter::once(&self.header).chain(&self.rows) {
            let _ = writer.write_record(row);
        }
        let written = writer.into_inner().unwrap_or_default();
        String::from_utf8(written).unwrap_or_default()
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    fn column(&self, name: &str) -> Option<usize> {
        self.header.iter().position(|column| column == name)
    }

    pub fn has_column(&self, name: &str) -> bool {
        self.column(name).is_some()
    }

    /// The field of `row` in `column`; empty if there is none.
    pub fn get(&self, row: usize, column: &str) -> &str {
        let at = self.column(column);
        let field = at.and_then(|at| self.rows.get(row)?.get(at));
        field.map_or("", String::as_str)
    }

    /// Sets a field. A column of the mapping is added when it first holds
    /// something.
    pub fn set(&mut self, row: usize, column: &str, value: &str) {
        let at = match self.column(column) {
            Some(at) => at,
            None if value.is_empty() => return,
            None => {
                self.header.push(column.to_owned());
                for row in &mut self.rows {
                    row.push(String::new());
                }
                self.header.len() - 1
            }
        };
        if let Some(field) = self.rows.get_mut(row).and_then(|row| row.get_mut(at)) {
            value.clone_into(field);
        }
    }

    /// One more point, with nothing in it; gives its row.
    pub fn push(&mut self) -> usize {
        self.rows.push(vec![String::new(); self.header.len()]);
        self.rows.len() - 1
    }

    pub fn remove(&mut self, rows: &HashSet<usize>) {
        let mut row = 0;
        self.rows.retain(|_| {
            row += 1;
            !rows.contains(&(row - 1))
        });
    }

    pub fn key(&self, row: usize) -> Key {
        let field = |column| self.get(row, column).to_owned();
        (field("partner"), field("domain"), field("name"))
    }

    /// The row of each point.
    pub fn keys(&self) -> HashMap<Key, usize> {
        (0..self.len()).map(|row| (self.key(row), row)).collect()
    }

    /// The topic the point of `row` is published under; `None` if it is not.
    pub fn topic(&self, row: usize) -> Option<String> {
        if self.get(row, "mqtt") == "no" {
            return None;
        }
        let topic = self.get(row, "mqtt_topic");
        if !topic.is_empty() {
            return Some(topic.to_owned());
        }
        let (partner, domain, name) = self.key(row);
        Some(gw_core::topic::value(&PointId::new(
            &partner, &domain, &name,
        )))
    }

    /// The point of `row` with the topic it is published under.
    fn published(&self, row: usize) -> Option<(Key, String)> {
        Some((self.key(row), self.topic(row)?))
    }

    /// The topics on which subscribers would no longer get the point they get
    /// now, if this list gave way to `new`, sorted: nothing more, or another
    /// point.
    pub fn lost_topics(&self, new: &List) -> Vec<String> {
        let kept: HashSet<(Key, String)> = (0..new.len())
            .filter_map(|row| new.published(row))
            .collect();
        let mut lost: Vec<String> = (0..self.len())
            .filter_map(|row| self.published(row))
            .filter(|published| !kept.contains(published))
            .map(|(_, topic)| topic)
            .collect();
        lost.sort();
        lost
    }
}

/// What the domain filter takes for the points without one.
pub const WHOLE_SERVER: &str = "-";

/// Which points a screen shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    /// Part of a name, a domain or a topic, in either case of letters.
    pub search: String,
    pub partner: String,
    pub domain: String,
    pub kind: String,
    /// `opcua`, `mqtt`, `no-opcua` or `no-mqtt`.
    pub output: String,
    /// Only those the partner does not have.
    pub lacking: bool,
}

impl Filter {
    pub fn from(fields: &HashMap<String, String>) -> Self {
        let field = |name: &str| fields.get(name).cloned().unwrap_or_default();
        Self {
            search: field("search"),
            partner: field("partner"),
            domain: field("domain"),
            kind: field("kind"),
            output: field("output"),
            lacking: field("lacking") == "yes",
        }
    }

    /// The rows of `list` it lets through; `lacking` are the points the
    /// partners do not have.
    pub fn rows(&self, list: &List, lacking: &HashSet<Key>) -> Vec<usize> {
        let search = self.search.to_lowercase();
        let fits = |wanted: &str, found: &str| wanted.is_empty() || wanted == found;
        (0..list.len())
            .filter(|&row| {
                let output = match self.output.as_str() {
                    "opcua" => list.get(row, "opcua") != "no",
                    "no-opcua" => list.get(row, "opcua") == "no",
                    "mqtt" => list.get(row, "mqtt") != "no",
                    "no-mqtt" => list.get(row, "mqtt") == "no",
                    _ => true,
                };
                let domain = match self.domain.as_str() {
                    WHOLE_SERVER => list.get(row, "domain").is_empty(),
                    wanted => fits(wanted, list.get(row, "domain")),
                };
                let holds = |text: &str| text.to_lowercase().contains(&search);
                output
                    && domain
                    && fits(&self.partner, list.get(row, "partner"))
                    && fits(&self.kind, list.get(row, "type"))
                    && (!self.lacking || lacking.contains(&list.key(row)))
                    && (search.is_empty()
                        || ["name", "domain", "opcua_name"]
                            .iter()
                            .any(|column| holds(list.get(row, column)))
                        // As the table shows it, also where it is made from
                        // the names.
                        || list.topic(row).is_some_and(|topic| holds(&topic)))
            })
            .collect()
    }
}

/// What can be done to many points at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bulk {
    /// Switches an output on or off.
    Output(&'static str, bool),
    Type(&'static str),
    Remove,
}

impl Bulk {
    pub const ALL: [(&'static str, &'static str, Bulk); 8] = [
        ("opcua-on", "OPC UA on", Bulk::Output("opcua", true)),
        ("opcua-off", "OPC UA off", Bulk::Output("opcua", false)),
        ("mqtt-on", "MQTT on", Bulk::Output("mqtt", true)),
        ("mqtt-off", "MQTT off", Bulk::Output("mqtt", false)),
        ("type-real", "Type real", Bulk::Type("real")),
        ("type-discrete", "Type discrete", Bulk::Type("discrete")),
        ("type-state", "Type state", Bulk::Type("state")),
        ("remove", "Remove from the list", Bulk::Remove),
    ];

    pub fn named(name: &str) -> Option<Self> {
        let found = Self::ALL.iter().find(|(key, _, _)| *key == name);
        found.map(|(_, _, bulk)| *bulk)
    }

    pub fn apply(self, list: &mut List, rows: &HashSet<usize>) {
        match self {
            Bulk::Output(column, on) => {
                for &row in rows {
                    // What is on already is not touched.
                    match (on, list.get(row, column) == "no") {
                        (true, true) => list.set(row, column, "yes"),
                        (false, false) => list.set(row, column, "no"),
                        _ => {}
                    }
                }
            }
            Bulk::Type(kind) => {
                for &row in rows {
                    list.set(row, "type", kind);
                }
            }
            Bulk::Remove => list.remove(rows),
        }
    }
}

/// How the rows of an imported list stand to those there are.
#[derive(Debug, Default)]
pub struct Comparison {
    /// Rows of the imported list with points not there yet.
    pub new: Vec<usize>,
    /// Rows that say the same as what is there.
    pub same: usize,
    /// Rows of the imported list with a point that came before in it.
    pub repeated: Vec<usize>,
    /// Rows of the list and of the imported one that differ, with the columns
    /// that do.
    pub differing: Vec<(usize, usize, Vec<&'static str>)>,
}

/// Holds `imported` against `list`. A column the imported list does not have
/// says nothing about the point.
pub fn compare(list: &List, imported: &List) -> Comparison {
    let there = list.keys();
    let mut seen = HashSet::new();
    let mut found = Comparison::default();
    for row in 0..imported.len() {
        let key = imported.key(row);
        // Of a point that comes twice the first counts.
        if !seen.insert(key.clone()) {
            found.repeated.push(row);
            continue;
        }
        let Some(&old) = there.get(&key) else {
            found.new.push(row);
            continue;
        };
        let differs: Vec<_> = REQUIRED[3..]
            .iter()
            .chain(&MAPPING)
            .copied()
            .filter(|column| imported.has_column(column))
            .filter(|column| {
                // An empty field of a switch means yes.
                let plain = |value: &str| match (*column, value) {
                    ("opcua" | "mqtt", "") => "yes".to_owned(),
                    _ => value.to_owned(),
                };
                plain(list.get(old, column)) != plain(imported.get(row, column))
            })
            .collect();
        match differs.is_empty() {
            true => found.same += 1,
            false => found.differing.push((old, row, differs)),
        }
    }
    found
}

/// Takes into `list` the new points of `imported`, and of those that differ the
/// ones at `chosen` rows of the imported list.
pub fn import(list: &mut List, imported: &List, chosen: impl Fn(usize) -> bool) {
    let compared = compare(list, imported);
    let columns: Vec<_> = REQUIRED
        .iter()
        .chain(&MAPPING)
        .filter(|column| imported.has_column(column))
        .collect();
    for (old, row, _) in compared.differing {
        if chosen(row) {
            for column in &columns {
                list.set(old, column, imported.get(row, column));
            }
        }
    }
    for row in compared.new {
        let new = list.push();
        for column in &columns {
            list.set(new, column, imported.get(row, column));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = "\
partner,domain,name,type,mqtt
north,D,voltage,real,
north,D,current,real,no
south,,breaker,state,
";

    #[test]
    fn rows_are_found_by_their_line() {
        let text =
            "partner,domain,name,type\r\n\r\nn,D,a,real\r\n\n\nn,D,\"b\nc\",real\nn,D,d,real\n";
        assert_eq!(row_lines(text), [3, 6, 8]);
    }

    #[test]
    fn a_list_is_read_and_written_as_it_was() {
        assert_eq!(List::parse(LIST).unwrap().text(), LIST);
        let windows = LIST.replace('\n', "\r\n");
        assert_eq!(List::parse(&windows).unwrap().text(), windows);
        let empty = List::parse("").unwrap();
        assert!(empty.is_empty());
        assert_eq!(empty.text(), "partner,domain,name,type\n");
        for wrong in [
            "partner,name\n",
            "partner,domain,name,type,colour\n",
            "a,b\n1\n",
        ] {
            assert!(List::parse(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn many_points_are_changed_at_once() {
        let mut list = List::parse(LIST).unwrap();
        let filter = Filter {
            partner: "north".to_owned(),
            search: "VOLT".to_owned(),
            ..Filter::default()
        };
        assert_eq!(filter.rows(&list, &HashSet::new()), [0]);
        let all = (0..3).collect();
        let before = list.clone();
        Bulk::Output("mqtt", true).apply(&mut list, &all);
        assert_eq!(list.get(1, "mqtt"), "yes");
        assert_eq!(list.get(0, "mqtt"), "");
        Bulk::Output("opcua", false).apply(&mut list, &all);
        assert!(
            list.text()
                .starts_with("partner,domain,name,type,mqtt,opcua\n")
        );
        assert!(before.lost_topics(&list).is_empty());
        Bulk::Output("mqtt", false).apply(&mut list, &all);
        assert_eq!(before.lost_topics(&list).len(), 2);
        Bulk::Remove.apply(&mut list, &[0, 2].into());
        assert_eq!(list.len(), 1);
        assert_eq!(list.key(0).2, "current");
    }

    #[test]
    fn a_changed_name_or_topic_loses_the_old_topic() {
        let list = List::parse(LIST).unwrap();
        let mut new = list.clone();
        new.set(0, "mqtt_topic", "site/voltage");
        assert_eq!(list.lost_topics(&new), ["tase2/v1/north/D/voltage"]);
        let mut new = list.clone();
        new.set(1, "name", "other");
        assert!(list.lost_topics(&new).is_empty(), "it was not published");

        // Two points that swap their topics keep both, and not their own.
        let mut before = list.clone();
        before.set(0, "mqtt_topic", "site/a");
        before.set(2, "mqtt_topic", "site/b");
        let mut new = before.clone();
        new.set(0, "mqtt_topic", "site/b");
        new.set(2, "mqtt_topic", "site/a");
        assert_eq!(before.lost_topics(&new), ["site/a", "site/b"]);
    }

    #[test]
    fn a_search_finds_a_topic_as_it_is_shown() {
        let list = List::parse(LIST).unwrap();
        let found = |search: &str, domain: &str| {
            let filter = Filter {
                search: search.to_owned(),
                domain: domain.to_owned(),
                ..Filter::default()
            };
            filter.rows(&list, &HashSet::new())
        };
        assert_eq!(found("v1/north", ""), [0]);
        assert_eq!(found("", WHOLE_SERVER), [2]);
    }

    #[test]
    fn an_import_shows_what_differs_and_takes_what_is_chosen() {
        let mut list = List::parse(LIST).unwrap();
        let imported = List::parse(
            "partner,domain,name,type,mqtt\n\
             north,D,voltage,real,yes\n\
             north,D,current,discrete,no\n\
             south,,breaker,real,\n\
             north,D,power,real,\n",
        )
        .unwrap();
        let compared = compare(&list, &imported);
        assert_eq!(compared.new, [3]);
        assert_eq!(compared.same, 1);
        assert_eq!(compared.differing.len(), 2);
        import(&mut list, &imported, |row| row == 1);
        assert_eq!(list.get(1, "type"), "discrete");
        assert_eq!(list.get(2, "type"), "state");
        assert_eq!(list.get(3, "name"), "power");
        assert_eq!(list.len(), 4);
    }
}
