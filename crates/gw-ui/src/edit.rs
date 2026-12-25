//! Changes `gateway.toml` as the forms say, and nothing else in it: comments,
//! the order and what the forms do not know stay, and a setting nobody has
//! changed is not touched.

use std::collections::HashMap;

use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table, TableLike, Value};

use crate::schema::{Field, Group, Kind};

/// What the fields of a form are named by: `f.` and the key.
pub const PREFIX: &str = "f.";

/// The file, parsed. What is wrong with its syntax is said otherwise.
pub fn parse(text: &str) -> Result<DocumentMut, String> {
    text.parse().map_err(|error: toml_edit::TomlError| {
        format!("the file cannot be read as TOML: {}", error.message())
    })
}

/// The file as changed, with the ends of lines it had.
pub fn written(document: &DocumentMut, before: &str) -> String {
    let text = document.to_string();
    match before.contains("\r\n") {
        true => text.replace("\r\n", "\n").replace('\n', "\r\n"),
        false => text,
    }
}

fn item<'a>(table: &'a dyn TableLike, key: &str) -> Option<&'a Item> {
    match key.split_once('.') {
        Some((inner, key)) => table.get(inner)?.as_table_like()?.get(key),
        None => table.get(key),
    }
}

/// What the field of `key` shows: empty if the file does not hold it. A key
/// written where a path belongs is not shown.
pub fn shown(table: &dyn TableLike, key: &str) -> String {
    let Some(item) = item(table, key) else {
        return String::new();
    };
    let text = match item.as_value() {
        Some(Value::String(text)) => text.value().clone(),
        Some(Value::Integer(number)) => number.value().to_string(),
        Some(Value::Boolean(switch)) => switch.value().to_string(),
        Some(Value::Array(array)) if array.iter().all(Value::is_str) => {
            let lines: Vec<_> = array.iter().filter_map(Value::as_str).collect();
            lines.join("\n")
        }
        _ => item.to_string().trim().to_owned(),
    };
    match text.contains("PRIVATE KEY") {
        true => String::new(),
        false => text,
    }
}

/// The value to write for what was typed into the field, or why it cannot be.
fn value(field: &Field, typed: &str) -> Result<Value, String> {
    if typed.contains("PRIVATE KEY") {
        return Err(format!(
            "{}: give the path of the file, not what it holds",
            field.label
        ));
    }
    match field.kind {
        Kind::Number => typed
            .parse::<i64>()
            .map(Value::from)
            .map_err(|_| format!("{} must be a whole number", field.label)),
        Kind::Switch => typed
            .parse::<bool>()
            .map(Value::from)
            .map_err(|_| format!("{} is true or false", field.label)),
        Kind::List => {
            let lines = typed.lines().map(str::trim).filter(|line| !line.is_empty());
            Ok(Value::Array(lines.collect::<Array>()))
        }
        Kind::Text | Kind::Choice(_) => Ok(Value::from(typed)),
    }
}

/// Puts `new` at `key`, keeping what surrounds the old value, a comment among
/// it.
fn put(table: &mut dyn TableLike, key: &str, mut new: Value) {
    if let Some(old) = table.get_mut(key).and_then(Item::as_value_mut) {
        *new.decor_mut() = old.decor().clone();
        *old = new;
        return;
    }
    table.insert(key, Item::Value(new));
}

/// Sets one field of `table` to what was typed. `false` if it is as it was.
fn set(table: &mut dyn TableLike, field: &Field, typed: &str) -> Result<bool, String> {
    let typed = typed.replace("\r\n", "\n");
    if typed == shown(table, field.key) {
        return Ok(false);
    }
    let typed = typed.trim();
    let (inner, key) = match field.key.split_once('.') {
        Some((inner, key)) => (Some(inner), key),
        None => (None, field.key),
    };
    let Some(inner) = inner else {
        if typed.is_empty() {
            return Ok(table.remove(key).is_some());
        }
        put(table, key, value(field, typed)?);
        return Ok(true);
    };
    if typed.is_empty() {
        let Some(holding) = table.get_mut(inner).and_then(Item::as_table_like_mut) else {
            return Ok(false);
        };
        let removed = holding.remove(key).is_some();
        if removed && holding.is_empty() {
            table.remove(inner);
        }
        return Ok(removed);
    }
    let new = value(field, typed)?;
    if !table.contains_key(inner) {
        table.insert(inner, Item::Table(Table::new()));
    }
    let holding = table.get_mut(inner).and_then(Item::as_table_like_mut);
    let holding = holding.ok_or_else(|| format!("{inner} is not a table in the file"))?;
    put(holding, key, new);
    Ok(true)
}

/// Sets the fields of `groups` to what the form holds of them; a field the
/// form does not hold stays. Every complaint is collected.
fn apply(
    table: &mut dyn TableLike,
    groups: &[Group],
    form: &HashMap<String, String>,
) -> Result<bool, Vec<String>> {
    let mut changed = false;
    let mut complaints = Vec::new();
    for field in groups.iter().flat_map(|group| group.fields) {
        let Some(typed) = form.get(&format!("{PREFIX}{}", field.key)) else {
            continue;
        };
        match set(table, field, typed) {
            Ok(done) => changed |= done,
            Err(complaint) => complaints.push(complaint),
        }
    }
    match complaints.is_empty() {
        true => Ok(changed),
        false => Err(complaints),
    }
}

/// The `[[partner]]` tables, if the file has them written so.
pub fn partners(document: &DocumentMut) -> Option<&ArrayOfTables> {
    document.get("partner")?.as_array_of_tables()
}

/// Whether the partner is reached without TLS.
pub fn without_tls(partner: &Table) -> bool {
    shown(partner, "insecure_without_tls") == "true" || !partner.contains_key("tls")
}

/// The file with partner `index` as the form says; as it was if nothing
/// differs.
pub fn partner(
    text: &str,
    index: usize,
    groups: &[Group],
    form: &HashMap<String, String>,
) -> Result<String, Vec<String>> {
    let mut document = parse(text).map_err(|error| vec![error])?;
    let partners = document.get_mut("partner");
    let partner = partners
        .and_then(Item::as_array_of_tables_mut)
        .and_then(|partners| partners.get_mut(index));
    let partner = partner.ok_or_else(|| vec!["there is no such partner".to_owned()])?;
    match apply(partner, groups, form)? {
        true => Ok(written(&document, text)),
        false => Ok(text.to_owned()),
    }
}

/// The file with one more partner, `name`, and the number it has.
pub fn add_partner(text: &str, name: &str) -> Result<(String, usize), String> {
    let mut document = parse(text)?;
    let partners = document
        .entry("partner")
        .or_insert(Item::ArrayOfTables(ArrayOfTables::new()))
        .as_array_of_tables_mut()
        .ok_or("the partners are not written as [[partner]]: change the file by hand")?;
    let mut partner = Table::new();
    partner.insert("name", Item::Value(Value::from(name)));
    partners.push(partner);
    let number = partners.len() - 1;
    Ok((written(&document, text), number))
}

pub fn remove_partner(text: &str, index: usize) -> Result<String, String> {
    let mut document = parse(text)?;
    let partners = document
        .get_mut("partner")
        .and_then(Item::as_array_of_tables_mut)
        .filter(|partners| index < partners.len())
        .ok_or("there is no such partner")?;
    partners.remove(index);
    Ok(written(&document, text))
}

/// The file with the output `name` as the form says: `present` of the form
/// says whether there is one at all.
pub fn output(
    text: &str,
    name: &str,
    groups: &[Group],
    form: &HashMap<String, String>,
) -> Result<String, Vec<String>> {
    let mut document = parse(text).map_err(|error| vec![error])?;
    let wanted = form.get(&format!("{name}.present")).map(String::as_str) == Some("yes");
    if !wanted {
        return Ok(match document.remove(name) {
            Some(_) => written(&document, text),
            None => text.to_owned(),
        });
    }
    let new = !document.contains_key(name);
    if new {
        document.insert(name, Item::Table(Table::new()));
    }
    let table = document.get_mut(name).and_then(Item::as_table_like_mut);
    let table = table.ok_or_else(|| vec![format!("{name} is not a table in the file")])?;
    // The two outputs have keys of the same names.
    let prefix = format!("{name}.{PREFIX}");
    let form: HashMap<_, _> = form
        .iter()
        .filter_map(|(key, value)| {
            let key = key.strip_prefix(&prefix)?;
            Some((format!("{PREFIX}{key}"), value.clone()))
        })
        .collect();
    match apply(table, groups, &form)? || new {
        true => Ok(written(&document, text)),
        false => Ok(text.to_owned()),
    }
}

/// The file with the name of a point list, which a new one is given.
pub fn with_point_list(text: &str, name: &str) -> Result<String, String> {
    let mut document = parse(text)?;
    if document.contains_key("points") {
        return Ok(text.to_owned());
    }
    document.insert("points", Item::Value(Value::from(name)));
    Ok(written(&document, text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{MQTT, PARTNER};

    const FILE: &str = "\
# The gateway of the test.
points = \"points.csv\"   # the list

[[partner]]
name = \"north\"
# agreed on the phone
bilateral_table_id = \"TABLE_1\"  # theirs
odd_key = { kept = 1 }
insecure_without_tls = true

[partner.limits]
keepalive_s = 30   # the default, written anyway

[[partner]]
name = \"south\"
domain = \"SOUTH\"
";

    fn form(fields: &[(&str, &str)]) -> HashMap<String, String> {
        fields
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    /// The form of a partner as its page shows it.
    fn as_shown(text: &str, index: usize) -> HashMap<String, String> {
        let document = parse(text).unwrap();
        let partner = partners(&document).unwrap().get(index).unwrap();
        PARTNER
            .iter()
            .flat_map(|group| group.fields)
            .map(|field| (format!("f.{}", field.key), shown(partner, field.key)))
            .collect()
    }

    #[test]
    fn saving_without_a_change_leaves_the_file_as_it_is() {
        for text in [FILE.to_owned(), FILE.replace('\n', "\r\n")] {
            for index in [0, 1] {
                let saved = partner(&text, index, PARTNER, &as_shown(&text, index));
                assert_eq!(saved.unwrap(), text);
            }
        }
    }

    #[test]
    fn a_change_touches_only_what_was_changed() {
        let mut changed = as_shown(FILE, 0);
        changed.insert("f.bilateral_table_id".into(), "TABLE_2".into());
        let saved = partner(FILE, 0, PARTNER, &changed).unwrap();
        assert_eq!(saved, FILE.replace("TABLE_1", "TABLE_2"));

        // With the ends of lines it had.
        let windows = FILE.replace('\n', "\r\n");
        let saved = partner(&windows, 0, PARTNER, &changed).unwrap();
        assert_eq!(saved, windows.replace("TABLE_1", "TABLE_2"));
    }

    #[test]
    fn a_new_table_of_a_partner_stays_with_it() {
        let mut changed = as_shown(FILE, 0);
        changed.insert("f.tls.ca".into(), "ca.pem".into());
        changed.insert("f.reports.integrity_s".into(), "60".into());
        changed.insert("f.insecure_without_tls".into(), "".into());
        let saved = partner(FILE, 0, PARTNER, &changed).unwrap();
        let document = parse(&saved).unwrap();
        let north = partners(&document).unwrap().get(0).unwrap();
        let south = partners(&document).unwrap().get(1).unwrap();
        assert_eq!(shown(north, "tls.ca"), "ca.pem", "{saved}");
        assert_eq!(shown(north, "reports.integrity_s"), "60", "{saved}");
        assert_eq!(shown(south, "tls.ca"), "", "{saved}");
        assert!(!north.contains_key("insecure_without_tls"));
        assert!(!without_tls(north));
        assert!(saved.contains("# agreed on the phone"));
        assert!(saved.contains("odd_key = { kept = 1 }"));

        // Emptied again, the tables go.
        let mut emptied = as_shown(&saved, 0);
        emptied.insert("f.tls.ca".into(), "".into());
        emptied.insert("f.reports.integrity_s".into(), "".into());
        let saved = partner(&saved, 0, PARTNER, &emptied).unwrap();
        assert!(!saved.contains("partner.tls"), "{saved}");
        assert!(!saved.contains("partner.reports"), "{saved}");
    }

    #[test]
    fn what_cannot_be_written_is_said() {
        let wrong = form(&[
            ("f.limits.keepalive_s", "soon"),
            ("f.tls.key", "-----BEGIN PRIVATE KEY-----"),
        ]);
        let complaints = partner(FILE, 0, PARTNER, &wrong).unwrap_err();
        assert_eq!(complaints.len(), 2, "{complaints:?}");
        assert!(partner(FILE, 5, PARTNER, &wrong).is_err());
    }

    #[test]
    fn partners_and_outputs_come_and_go() {
        let (text, number) = add_partner(FILE, "east").unwrap();
        assert_eq!(number, 2);
        assert_eq!(remove_partner(&text, 2).unwrap(), FILE);

        let wanted = form(&[
            ("mqtt.present", "yes"),
            ("mqtt.f.host", "broker.example"),
            ("mqtt.f.port", ""),
        ]);
        let text = output(FILE, "mqtt", MQTT, &wanted).unwrap();
        assert!(
            text.contains("[mqtt]\nhost = \"broker.example\"\n"),
            "{text}"
        );
        assert!(!text.contains("port ="), "{text}");
        assert_eq!(output(&text, "mqtt", MQTT, &wanted).unwrap(), text);
        let gone = output(&text, "mqtt", MQTT, &form(&[])).unwrap();
        assert!(!gone.contains("[mqtt]"), "{gone}");
        assert_eq!(output(FILE, "mqtt", MQTT, &form(&[])).unwrap(), FILE);
    }

    #[test]
    fn a_new_file_gets_the_name_of_its_point_list() {
        let (text, _) = add_partner("", "north").unwrap();
        let text = with_point_list(&text, "points.csv").unwrap();
        assert!(text.starts_with("points = \"points.csv\"\n"), "{text}");
        assert_eq!(with_point_list(FILE, "other.csv").unwrap(), FILE);
    }
}
