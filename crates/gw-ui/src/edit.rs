//! Changes `gateway.toml` as the forms say, and nothing else in it: comments,
//! the order and what the forms do not know stay, and a setting nobody has
//! changed is not touched.

use std::collections::HashMap;

use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, RawString, Table, TableLike, Value};

use crate::schema::{Field, Group, Kind};

/// What the fields of a form are named by: `f.` and the key.
pub const PREFIX: &str = "f.";

/// The file, parsed. What is wrong with its syntax is said otherwise.
pub fn parse(text: &str) -> Result<DocumentMut, String> {
    text.parse().map_err(|error: toml_edit::TomlError| {
        format!("the file cannot be read as TOML: {}", error.message())
    })
}

/// How far ahead a line is looked for in what the file held.
const AHEAD: usize = 50;

/// The file as changed, with the ends of lines it had. Where it had both kinds,
/// a line that is as it was keeps its own.
pub fn written(document: &DocumentMut, before: &str) -> String {
    let text = document.to_string().replace("\r\n", "\n");
    let windows = before.matches("\r\n").count();
    let lines = before.matches('\n').count();
    if windows == 0 {
        return text;
    }
    if windows == lines {
        return text.replace('\n', "\r\n");
    }
    let old: Vec<&str> = before.split_inclusive('\n').collect();
    let usual = if windows * 2 > lines { "\r\n" } else { "\n" };
    let end_of = |line: &str| {
        if line.ends_with("\r\n") { "\r\n" } else { "\n" }
    };
    let mut at = 0;
    let lines = text.split_inclusive('\n').map(|line| {
        let Some(content) = line.strip_suffix('\n') else {
            return line.to_owned();
        };
        let ahead = || old[at..].iter().take(AHEAD);
        // The line as it was, or else the one that set the same.
        let setting = content.split_once('=').map(|(key, _)| key);
        let found = ahead()
            .position(|old| old.trim_end_matches(['\r', '\n']) == content)
            .or_else(|| {
                let setting = setting?;
                ahead().position(|old| old.split_once('=').is_some_and(|(key, _)| key == setting))
            });
        let end = match found {
            Some(found) => {
                at += found + 1;
                end_of(old[at - 1])
            }
            None => usual,
        };
        format!("{content}{end}")
    });
    lines.collect()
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

fn text_of(raw: Option<&RawString>) -> &str {
    raw.and_then(RawString::as_str).unwrap_or_default()
}

/// The comment lines in `raw`, each with the end of its line.
fn comments(raw: Option<&RawString>) -> String {
    let lines = text_of(raw).lines().map(str::trim);
    let comments = lines.filter(|line| line.starts_with('#'));
    comments.map(|line| format!("{line}\n")).collect()
}

/// The array `old` with the entries `lines`: an entry that stays keeps what is
/// around it, and no comment is lost.
fn list(old: &Array, lines: &[&str]) -> Array {
    // What is above each entry that stays; of one that goes, the comments
    // move on to the next.
    let mut left = String::new();
    let mut kept: Vec<(&str, Value)> = Vec::new();
    for value in old {
        let text = value.as_str().unwrap_or_default();
        let prefix = text_of(value.decor().prefix());
        if !lines.contains(&text) {
            left.push_str(&comments(value.decor().prefix()));
            left.push_str(&comments(value.decor().suffix()));
            continue;
        }
        let mut value = value.clone();
        if !left.is_empty() {
            let prefix = format!("\n{left}{}", prefix.trim_start_matches(['\r', '\n']));
            value.decor_mut().set_prefix(prefix);
            left.clear();
        }
        kept.push((text, value));
    }
    let mut new = old.clone();
    new.clear();
    let mut trailing = text_of(Some(old.trailing())).to_owned();
    // A comment behind the last entry stands before the bracket, or with the
    // entry where no comma follows it.
    if let Some(last) = old.iter().last() {
        let behind = comments(last.decor().suffix());
        if !behind.is_empty() && lines.contains(&last.as_str().unwrap_or_default()) {
            trailing = format!(" {behind}{}", trailing.trim_start_matches(['\r', '\n']));
            if let Some((_, value)) = kept.last_mut() {
                value.decor_mut().set_suffix("");
            }
        }
    }
    trailing.push_str(&left);
    // Written one entry a line, a new one gets a line of its own.
    let first = old
        .iter()
        .next()
        .map(|value| text_of(value.decor().prefix()));
    let indent = first.filter(|prefix| prefix.contains('\n'));
    let indent = indent.map(|prefix| prefix.rsplit('\n').next().unwrap_or_default());
    for line in lines {
        let at = kept.iter().position(|(text, _)| text == line);
        if let Some(at) = at {
            new.push_formatted(kept.remove(at).1);
            continue;
        }
        let mut value = Value::from(*line);
        let prefix = match indent {
            // Comments at the end stay with the entry they are behind.
            Some(indent) if trailing.contains('#') => {
                let behind = std::mem::replace(&mut trailing, "\n".to_owned());
                format!("{}\n{indent}", behind.trim_end())
            }
            Some(indent) => format!("\n{indent}"),
            None if new.is_empty() => String::new(),
            None => " ".to_owned(),
        };
        value.decor_mut().set_prefix(prefix);
        new.push_formatted(value);
    }
    new.set_trailing(trailing);
    new
}

/// Puts `new` at `key`, keeping what surrounds the old value, a comment among
/// it.
fn put(table: &mut dyn TableLike, key: &str, mut new: Value) {
    if let Some(old) = table.get_mut(key).and_then(Item::as_value_mut) {
        if let (Value::Array(old), Value::Array(new)) = (&*old, &mut new) {
            let lines: Vec<_> = new.iter().filter_map(Value::as_str).collect();
            *new = list(old, &lines);
        }
        *new.decor_mut() = old.decor().clone();
        *old = new;
        return;
    }
    table.insert(key, Item::Value(new));
}

/// Removes `key`. The comments above and behind it move above the next
/// setting of `table`; if none follows, they are given back.
fn take(table: &mut dyn TableLike, key: &str) -> Option<String> {
    let (name, item) = table.get_key_value_mut(key)?;
    let mut kept = comments(name.leaf_decor().prefix());
    if let Some(value) = item.as_value() {
        kept.push_str(&comments(value.decor().suffix()));
    }
    let after = table.iter().skip_while(|(name, _)| *name != key).skip(1);
    let next = after
        .filter(|(_, item)| item.is_value())
        .map(|(name, _)| name);
    let next = next.map(str::to_owned).next();
    table.remove(key);
    if let Some(mut name) = next.and_then(|next| table.key_mut(&next))
        && !kept.is_empty()
    {
        let decor = name.leaf_decor_mut();
        let prefix = format!("{kept}{}", text_of(decor.prefix()));
        decor.set_prefix(prefix);
        kept.clear();
    }
    Some(kept)
}

/// Puts `comments` above the header of `table`.
fn above(table: &mut Table, comments: &str) {
    if comments.is_empty() {
        return;
    }
    let prefix = text_of(table.decor().prefix());
    let prefix = match prefix.is_empty() {
        true => format!("\n{comments}"),
        false => format!("{prefix}{comments}"),
    };
    table.decor_mut().set_prefix(prefix);
}

/// Sets one field of `table` to what was typed. `false` if it is as it was.
/// Comments of a removed setting that found no other place are added to
/// `left`.
fn set(
    table: &mut dyn TableLike,
    field: &Field,
    typed: &str,
    left: &mut String,
) -> Result<bool, String> {
    let ends = |text: &str| text.replace("\r\n", "\n").replace('\r', "\n");
    let held = shown(table, field.key);
    // A browser drops the ends of lines from a field of one line.
    if ends(typed) == ends(&held) || typed == held.replace(['\r', '\n'], "") {
        return Ok(false);
    }
    let typed = typed.replace("\r\n", "\n");
    let typed = typed.trim();
    let (inner, key) = match field.key.split_once('.') {
        Some((inner, key)) => (Some(inner), key),
        None => (None, field.key),
    };
    let Some(inner) = inner else {
        if typed.is_empty() {
            let taken = take(table, key);
            left.extend(taken.iter().map(String::as_str));
            return Ok(taken.is_some());
        }
        put(table, key, value(field, typed)?);
        return Ok(true);
    };
    if typed.is_empty() {
        let Some(holding) = table.get_mut(inner).and_then(Item::as_table_like_mut) else {
            return Ok(false);
        };
        let Some(kept) = take(holding, key) else {
            return Ok(false);
        };
        let empty = holding.is_empty();
        match table.get_mut(inner).and_then(Item::as_table_mut) {
            // With nothing to say about it, an empty table goes.
            Some(holding) => {
                above(holding, &kept);
                if empty && !text_of(holding.decor().prefix()).contains('#') {
                    table.remove(inner);
                }
            }
            None if empty => {
                table.remove(inner);
            }
            None => left.push_str(&kept),
        }
        return Ok(true);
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

/// Calls `visit` with every table of the file below `table`.
fn each_table(table: &mut Table, visit: &mut dyn FnMut(&mut Table)) {
    for (_, item) in table.iter_mut() {
        match item {
            Item::Table(table) => {
                visit(table);
                each_table(table, visit);
            }
            Item::ArrayOfTables(tables) => {
                for table in tables.iter_mut() {
                    visit(table);
                    each_table(table, visit);
                }
            }
            _ => {}
        }
    }
}

/// Keeps `comments`, which were above the removed table that stood at
/// `position`: above the table that follows, or else at the end of the file.
fn keep_above(document: &mut DocumentMut, position: Option<isize>, comments: &str) {
    if !comments.contains('#') {
        return;
    }
    let mut next = None;
    each_table(document.as_table_mut(), &mut |table| {
        if let Some(at) = table.position()
            && position.is_some_and(|position| at > position)
        {
            next = Some(next.map_or(at, |next: isize| next.min(at)));
        }
    });
    let Some(next) = next else {
        let trailing = text_of(Some(document.trailing()));
        let trailing = format!("{comments}{trailing}");
        document.set_trailing(trailing);
        return;
    };
    each_table(document.as_table_mut(), &mut |table| {
        if table.position() == Some(next) {
            let prefix = format!("{comments}{}", text_of(table.decor().prefix()));
            table.decor_mut().set_prefix(prefix);
        }
    });
}

/// The position of `table` and what is above its header.
fn header(table: &Table) -> (Option<isize>, String) {
    let prefix = text_of(table.decor().prefix());
    (table.position(), prefix.to_owned())
}

/// Sets the fields of `groups` to what the form holds of them; a field the
/// form does not hold stays. Every complaint is collected. `left` gets the
/// comments that belong above the table itself.
fn apply(
    table: &mut dyn TableLike,
    groups: &[Group],
    form: &HashMap<String, String>,
    left: &mut String,
) -> Result<bool, Vec<String>> {
    let mut changed = false;
    let mut complaints = Vec::new();
    for field in groups.iter().flat_map(|group| group.fields) {
        let Some(typed) = form.get(&format!("{PREFIX}{}", field.key)) else {
            continue;
        };
        match set(table, field, typed, left) {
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
    let mut left = String::new();
    let changed = apply(partner, groups, form, &mut left)?;
    above(partner, &left);
    match changed {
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
    let (position, above) = partners.get(index).map(header).unwrap_or_default();
    partners.remove(index);
    keep_above(&mut document, position, &above);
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
    // The two outputs have keys of the same names.
    let prefix = format!("{name}.{PREFIX}");
    if !wanted {
        let filled = form
            .iter()
            .any(|(key, value)| key.starts_with(&prefix) && !value.trim().is_empty());
        if filled && !document.contains_key(name) {
            let why = "nothing was saved: it is filled in and off; switch it on";
            return Err(vec![why.to_owned()]);
        }
        let Some(item) = document.get(name) else {
            return Ok(text.to_owned());
        };
        match item.as_table().map(header) {
            Some((position, above)) => {
                document.remove(name);
                keep_above(&mut document, position, &above);
            }
            None => {
                let left = take(document.as_table_mut(), name).unwrap_or_default();
                let trailing = text_of(Some(document.trailing()));
                let trailing = format!("{left}{trailing}");
                document.set_trailing(trailing);
            }
        }
        return Ok(written(&document, text));
    }
    let new = !document.contains_key(name);
    if new {
        document.insert(name, Item::Table(Table::new()));
    }
    let table = document.get_mut(name).and_then(Item::as_table_like_mut);
    let table = table.ok_or_else(|| vec![format!("{name} is not a table in the file")])?;
    let form: HashMap<_, _> = form
        .iter()
        .filter_map(|(key, value)| {
            let key = key.strip_prefix(&prefix)?;
            Some((format!("{PREFIX}{key}"), value.clone()))
        })
        .collect();
    let mut left = String::new();
    let changed = apply(table, groups, &form, &mut left)?;
    if let Some(table) = document.get_mut(name).and_then(Item::as_table_mut) {
        above(table, &left);
    }
    match changed || new {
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
    use crate::schema::{MQTT, OPCUA, PARTNER};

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

    fn users(text: &str, typed: &str) -> String {
        let form = form(&[("opcua.present", "yes"), ("opcua.f.users", typed)]);
        output(text, "opcua", OPCUA, &form).unwrap()
    }

    #[test]
    fn comments_in_a_list_stay() {
        let file = "[opcua]\nusers = [\n  \"alice.pem\", # Alice, control room\n  \
                    # leaves in May\n  \"bob.pem\",  # night shift\n]\n";
        assert_eq!(users(file, "alice.pem\r\nbob.pem"), file);
        let added = users(file, "alice.pem\nbob.pem\ncarol.pem");
        assert_eq!(
            added,
            file.replace("# night shift\n]", "# night shift\n  \"carol.pem\",\n]")
        );
        let removed = users(file, "bob.pem");
        for comment in ["Alice, control room", "leaves in May", "night shift"] {
            assert!(removed.contains(comment), "{removed}");
        }
        assert!(!removed.contains("alice.pem"), "{removed}");
        parse(&removed).unwrap();
        // Without a comma behind the last.
        let file = "[opcua]\nusers = [\n  \"bob.pem\" # night shift\n]\n";
        let added = users(file, "bob.pem\ncarol.pem");
        assert!(added.contains("\"bob.pem\", # night shift\n"), "{added}");
        parse(&added).unwrap();
        let one = "[opcua]\nusers = [\"bob.pem\"]\n";
        assert!(users(one, "bob.pem\ncarol.pem").contains("[\"bob.pem\", \"carol.pem\"]"));
    }

    #[test]
    fn comments_above_what_is_removed_stay() {
        let file = "# TieGate of site X\n\n[mqtt]\nhost = \"a\"\n\n[opcua]\nhost = \"b\"\n";
        let gone = output(file, "mqtt", MQTT, &form(&[])).unwrap();
        assert!(gone.starts_with("# TieGate of site X\n"), "{gone}");
        assert!(!gone.contains("[mqtt]"), "{gone}");
        let last = output(&gone, "opcua", OPCUA, &form(&[])).unwrap();
        assert!(last.contains("# TieGate of site X"), "{last}");

        let file = "# TieGate of site X\n[[partner]]\nname = \"north\"\n[[partner]]\n\
                    name = \"south\"\n";
        let gone = remove_partner(file, 0).unwrap();
        assert!(gone.starts_with("# TieGate of site X\n"), "{gone}");

        // A setting gives way to another, and the last of a table goes.
        let file = "[[partner]]\nname = \"north\"\n# agreed with them on 3 May\n\
                    connect = \"192.0.2.1:102\"  # fw rule 7\ndomain = \"D\"\n\
                    [partner.limits]\n# asked for by them\nkeepalive_s = 30\n";
        let mut changed = as_shown(file, 0);
        changed.insert("f.connect".into(), "".into());
        changed.insert("f.listen".into(), "0.0.0.0:102".into());
        changed.insert("f.limits.keepalive_s".into(), "".into());
        let saved = partner(file, 0, PARTNER, &changed).unwrap();
        for comment in ["agreed with them", "fw rule 7", "asked for by them"] {
            assert!(saved.contains(comment), "{saved}");
        }
        parse(&saved).unwrap();
    }

    #[test]
    fn an_output_that_is_filled_in_but_off_is_not_taken_for_saved() {
        let filled = form(&[("mqtt.present", "no"), ("mqtt.f.host", "broker.example")]);
        let complaints = output(FILE, "mqtt", MQTT, &filled).unwrap_err();
        assert!(complaints[0].contains("switch it on"), "{complaints:?}");
    }

    #[test]
    fn odd_ends_of_lines_are_left_alone() {
        let file = "[[partner]]\nname = \"a\\r\\nb\"\ndomain = \"c\\rd\"\n";
        // As a browser sends a field of several lines, and one of one line.
        let sent = form(&[("f.name", "a\r\nb"), ("f.domain", "cd")]);
        assert_eq!(partner(file, 0, PARTNER, &sent).unwrap(), file);

        let mixed = "# one\r\n# two\n[mqtt]\nhost = \"a\"\r\nport = 1\n";
        let changed = form(&[("mqtt.present", "yes"), ("mqtt.f.host", "b")]);
        let saved = output(mixed, "mqtt", MQTT, &changed).unwrap();
        assert_eq!(saved, mixed.replace("\"a\"", "\"b\""));
    }

    #[test]
    fn a_new_file_gets_the_name_of_its_point_list() {
        let (text, _) = add_partner("", "north").unwrap();
        let text = with_point_list(&text, "points.csv").unwrap();
        assert!(text.starts_with("points = \"points.csv\"\n"), "{text}");
        assert_eq!(with_point_list(FILE, "other.csv").unwrap(), FILE);
    }
}
