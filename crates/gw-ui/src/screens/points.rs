//! The screens of the point list. All they show of the files and of the
//! partners goes through [`escape`].

use std::collections::{HashMap, HashSet};
use std::fmt::Write;

use crate::form;
use crate::list::{Bulk, Comparison, Filter, Key, List, TYPES, WHOLE_SERVER};
use crate::pages::{self, Viewer, escape};
use crate::screens::digest;

/// The most points one page shows, and the most that can be ticked on it.
pub const PAGE: usize = 1000;
/// The most names of a partner offered on one page.
const OFFERED: usize = 2000;
/// How many lost topics a warning names.
const NAMED: usize = 20;

fn options(out: &mut String, chosen: &str, options: &[(&str, &str)]) {
    for (value, said) in options {
        let selected = if *value == chosen { " selected" } else { "" };
        let (value, said) = (escape(value), escape(said));
        let _ = write!(out, "<option value=\"{value}\"{selected}>{said}</option>");
    }
}

/// A `<select>` of `name` with `choices`, each its value and what it shows.
fn select(out: &mut String, label: &str, name: &str, chosen: &str, choices: &[(&str, &str)]) {
    let _ = write!(out, "<label>{label} <select name=\"{name}\">");
    options(out, chosen, choices);
    out.push_str("</select></label>\n");
}

fn input(out: &mut String, label: &str, name: &str, value: &str) {
    let value = escape(value);
    let _ = writeln!(
        out,
        "<label>{label} <input name=\"{name}\" value=\"{value}\"></label>"
    );
}

fn hidden(out: &mut String, name: &str, value: &str) {
    let (name, value) = (escape(name), escape(value));
    let _ = writeln!(
        out,
        "<input type=\"hidden\" name=\"{name}\" value=\"{value}\">"
    );
}

/// The start of a form that changes the list shown as `version`.
fn form_to(out: &mut String, action: &str, version: &str, viewer: &Viewer) {
    let _ = writeln!(
        out,
        "<form method=\"post\" action=\"{action}\">{}",
        viewer.csrf_field()
    );
    hidden(out, "version", version);
}

/// What the list screen shows.
pub struct Shown<'a> {
    pub list: &'a List,
    pub filter: &'a Filter,
    /// The rows the filter lets through.
    pub rows: &'a [usize],
    /// Counted from 0.
    pub page: usize,
    pub lacking: &'a HashSet<Key>,
    pub partners: &'a [String],
    /// The partners whose names are known.
    pub named: &'a [String],
    pub version: &'a str,
}

fn filter_fields(filter: &Filter) -> [(&'static str, &str); 6] {
    [
        ("search", &filter.search),
        ("partner", &filter.partner),
        ("domain", &filter.domain),
        ("kind", &filter.kind),
        ("output", &filter.output),
        ("lacking", if filter.lacking { "yes" } else { "" }),
    ]
}

/// The list screen as it is filtered, at `page`.
pub fn address(filter: &Filter, page: usize) -> String {
    let number = page.to_string();
    let fields = filter_fields(filter).into_iter();
    let fields = fields.filter(|(_, value)| !value.is_empty());
    let number = (page > 0).then_some(("page", &*number));
    let query = form::encode(fields.chain(number));
    match query.is_empty() {
        true => "/points".to_owned(),
        false => format!("/points?{query}"),
    }
}

fn filters(out: &mut String, shown: &Shown) {
    let filter = shown.filter;
    out.push_str("<form method=\"get\" action=\"/points\" class=\"filter\">\n");
    input(out, "Search", "search", &filter.search);
    let mut partners = vec![("", "any")];
    partners.extend(shown.partners.iter().map(|name| (&**name, &**name)));
    select(out, "Partner", "partner", &filter.partner, &partners);
    let domain = format!("Domain ({WHOLE_SERVER} for the whole server)");
    input(out, &domain, "domain", &filter.domain);
    let mut kinds = vec![("", "any")];
    kinds.extend(TYPES.map(|kind| (kind, kind)));
    select(out, "Type", "kind", &filter.kind, &kinds);
    let outputs = [
        ("", "any"),
        ("opcua", "in OPC UA"),
        ("no-opcua", "not in OPC UA"),
        ("mqtt", "in MQTT"),
        ("no-mqtt", "not in MQTT"),
    ];
    select(out, "Output", "output", &filter.output, &outputs);
    let lacking = [("", "all"), ("yes", "only those a partner lacks")];
    let chosen = if filter.lacking { "yes" } else { "" };
    select(out, "Show", "lacking", chosen, &lacking);
    out.push_str("<button>Filter</button>\n</form>\n");
}

fn pages(out: &mut String, shown: &Shown) {
    let last = shown.rows.len().saturating_sub(1) / PAGE;
    if last == 0 {
        return;
    }
    out.push_str("<p class=\"pages\">");
    for page in 0..=last {
        let number = page + 1;
        match page == shown.page {
            true => {
                let _ = write!(out, "<strong>{number}</strong> ");
            }
            false => {
                let to = escape(&address(shown.filter, page));
                let _ = write!(out, "<a href=\"{to}\">{number}</a> ");
            }
        }
    }
    out.push_str("</p>\n");
}

fn table(out: &mut String, shown: &Shown, edits: bool) {
    let list = shown.list;
    out.push_str("<table class=\"points\">\n<tr>");
    if edits {
        out.push_str(
            "<th><input type=\"checkbox\" data-all title=\"Select all on this page\"></th>",
        );
    }
    out.push_str(
        "<th>Partner</th><th>Domain</th><th>Name</th><th>Type</th>\
         <th>OPC UA</th><th>MQTT topic</th><th></th></tr>\n",
    );
    for &row in shown.rows.iter().skip(shown.page * PAGE).take(PAGE) {
        out.push_str("<tr>");
        if edits {
            let _ = write!(out, "<td><input type=\"checkbox\" name=\"p.{row}\"></td>");
        }
        let field = |column| escape(list.get(row, column));
        let opcua = match list.get(row, "opcua") {
            "no" => "<span class=\"off\">off</span>".to_owned(),
            _ => match list.get(row, "opcua_name") {
                "" => "on".to_owned(),
                name => format!("on, as {}", escape(name)),
            },
        };
        let mqtt = list.topic(row).map_or_else(
            || "<span class=\"off\">off</span>".to_owned(),
            |topic| escape(&topic),
        );
        let lacking = match shown.lacking.contains(&list.key(row)) {
            true => "<span class=\"warning\">the partner does not have it</span>",
            false => "",
        };
        let _ = writeln!(
            out,
            "<td>{}</td><td>{}</td><td><a href=\"/points/{row}\">{}</a></td><td>{}</td>\
             <td>{opcua}</td><td>{mqtt}</td><td>{lacking}</td></tr>",
            field("partner"),
            field("domain"),
            field("name"),
            field("type"),
        );
    }
    out.push_str("</table>\n");
}

/// The fields of one point, those of row `row` of `list` or empty ones.
fn point_fields(out: &mut String, list: &List, row: Option<usize>, partners: &[String]) {
    let field = |column| row.map_or("", |row| list.get(row, column));
    let current = field("partner");
    let mut choices: Vec<_> = partners.iter().map(|name| (&**name, &**name)).collect();
    if !current.is_empty() && !partners.iter().any(|name| name == current) {
        choices.push((current, current));
    }
    select(out, "Partner", "partner", current, &choices);
    input(
        out,
        "Domain (empty: of the whole server)",
        "domain",
        field("domain"),
    );
    input(out, "Name at the partner", "name", field("name"));
    let kinds = TYPES.map(|kind| (kind, kind));
    select(out, "Type", "type", field("type"), &kinds);
    for (column, label) in [("opcua", "In OPC UA"), ("mqtt", "Published over MQTT")] {
        let chosen = if field(column) == "no" { "no" } else { "yes" };
        select(out, label, column, chosen, &[("yes", "yes"), ("no", "no")]);
    }
    input(
        out,
        "Name in OPC UA (empty: its own)",
        "opcua_name",
        field("opcua_name"),
    );
    input(
        out,
        "MQTT topic (empty: made from its names)",
        "mqtt_topic",
        field("mqtt_topic"),
    );
}

pub fn list(shown: &Shown, viewer: &Viewer) -> String {
    let mut out = String::new();
    let edits = viewer.edits();
    filters(&mut out, shown);
    let (found, all) = (shown.rows.len(), shown.list.len());
    let _ = writeln!(out, "<p>{found} of {all} points</p>");
    if edits {
        out.push_str("<p><a href=\"/points/import\">Add from a CSV file</a>");
        for partner in shown.named {
            let to = form::encode([("partner", &**partner)]);
            let _ = write!(
                out,
                " · <a href=\"/points/names?{}\">Add from the names of {}</a>",
                escape(&to),
                escape(partner)
            );
        }
        out.push_str("</p>\n");
    }
    pages(&mut out, shown);
    if !edits {
        table(&mut out, shown, false);
        return out;
    }
    form_to(&mut out, "/points/bulk", shown.version, viewer);
    for (name, value) in filter_fields(shown.filter) {
        hidden(&mut out, name, value);
    }
    hidden(&mut out, "page", &shown.page.to_string());
    // What "all that match" means, so that it cannot come to mean other points.
    hidden(&mut out, "matched", &digest(shown.rows));
    out.push_str("<div class=\"bulk\">");
    let actions: Vec<_> = Bulk::ALL
        .iter()
        .map(|(key, said, _)| (*key, *said))
        .collect();
    select(&mut out, "Change", "action", "", &actions);
    let matching = format!("all {found} that match");
    let choices = [("selected", "the ticked points"), ("matching", &*matching)];
    select(&mut out, "of", "apply", "selected", &choices);
    out.push_str("<button>Apply</button></div>\n");
    table(&mut out, shown, true);
    out.push_str("</form>\n");
    pages(&mut out, shown);
    out.push_str("<h2>Add one point</h2>\n");
    form_to(&mut out, "/points/add", shown.version, viewer);
    point_fields(&mut out, shown.list, None, shown.partners);
    out.push_str("<button>Add</button>\n</form>\n");
    out
}

pub fn point(
    list: &List,
    row: usize,
    partners: &[String],
    lacking: bool,
    version: &str,
    viewer: &Viewer,
) -> String {
    let mut out = String::from("<p><a href=\"/points\">All points</a></p>\n");
    if lacking {
        out.push_str("<p class=\"warning\">The partner does not have this point.</p>\n");
    }
    form_to(&mut out, &format!("/points/{row}"), version, viewer);
    let disabled = if viewer.edits() { "" } else { " disabled" };
    let _ = writeln!(out, "<fieldset class=\"all\"{disabled}>");
    point_fields(&mut out, list, Some(row), partners);
    out.push_str("</fieldset>\n");
    if viewer.edits() {
        out.push_str("<button>Save</button>\n</form>\n");
        form_to(&mut out, &format!("/points/{row}/remove"), version, viewer);
        out.push_str("<button>Remove this point</button>\n");
    }
    out.push_str("</form>\n");
    out
}

/// Asks before topics are lost: the form to send again, with everything it
/// held.
pub fn confirm(
    action: &str,
    fields: &HashMap<String, String>,
    lost: &[String],
    viewer: &Viewer,
) -> String {
    let mut out = format!(
        "<p class=\"warning\">{} topic(s) will stop, or carry another point: whoever \
         subscribes to them no longer gets what they got.</p>\n<ul>\n",
        lost.len()
    );
    for topic in lost.iter().take(NAMED) {
        let _ = writeln!(out, "<li><code>{}</code></li>", escape(topic));
    }
    if lost.len() > NAMED {
        out.push_str("<li>…</li>\n");
    }
    let _ = writeln!(
        out,
        "</ul>\n<form method=\"post\" action=\"{}\">{}",
        escape(action),
        viewer.csrf_field()
    );
    let mut names: Vec<_> = fields.keys().collect();
    names.sort();
    for name in names {
        if name != "csrf" && name != "confirm" {
            hidden(&mut out, name, &fields[name]);
        }
    }
    hidden(&mut out, "confirm", "yes");
    out.push_str("<button>Change them all the same</button>\n</form>\n");
    out.push_str("<p><a href=\"/points\">Leave them as they are</a></p>\n");
    out
}

pub fn import(version: &str, viewer: &Viewer) -> String {
    let mut out = String::from(
        "<p>A file like the point list, with the columns <code>partner,domain,name,type</code> \
         and any of <code>opcua,mqtt,opcua_name,mqtt_topic</code>. Before anything is \
         changed you see what differs.</p>\n",
    );
    form_to(&mut out, "/points/import", version, viewer);
    out.push_str(
        "<label>File <input type=\"file\" accept=\".csv,text/csv\" data-into=\"csv\"></label>\n\
         <label>Its content <textarea name=\"csv\" id=\"csv\" rows=\"12\" required></textarea>\
         </label>\n<button>Compare</button>\n</form>\n",
    );
    out
}

/// What an import would do, to choose from and confirm.
pub fn compared(
    list: &List,
    imported: &List,
    found: &Comparison,
    csv: &str,
    refused: &[String],
    version: &str,
    viewer: &Viewer,
) -> String {
    let mut out = format!(
        "<p>{} point(s) are new, {} are there as they are, {} differ.</p>\n",
        found.new.len(),
        found.same,
        found.differing.len()
    );
    if !found.repeated.is_empty() {
        let _ = writeln!(
            out,
            "<p class=\"warning\">{} row(s) repeat a point that comes earlier in the file and \
             are ignored:</p>",
            found.repeated.len()
        );
        let repeated = found.repeated.iter().take(NAMED).map(|&row| {
            let (partner, domain, name) = imported.key(row);
            format!("{partner} {domain} {name}")
        });
        out.push_str(&pages::list("warning", &repeated.collect::<Vec<_>>()));
    }
    if !refused.is_empty() {
        out.push_str(
            "<p class=\"error\">The gateway would refuse these. With one of them among what is \
             taken, nothing is added:</p>\n",
        );
        out.push_str(&pages::list("error", refused));
    }
    form_to(&mut out, "/points/import/apply", version, viewer);
    hidden(&mut out, "csv", csv);
    if !found.differing.is_empty() {
        let choices = [
            ("ticked", "only for the ticked ones"),
            ("all", "for all that differ"),
        ];
        select(
            &mut out,
            "Take what the file says",
            "take",
            "ticked",
            &choices,
        );
        out.push_str(
            "<table>\n<tr><th><input type=\"checkbox\" data-all></th><th>Point</th>\
             <th>Now</th><th>In the file</th></tr>\n",
        );
        for (old, row, columns) in &found.differing {
            let both = |list: &List, at: usize| {
                let fields = columns.iter().map(|column| {
                    let value = list.get(at, column);
                    format!(
                        "{column}: {}",
                        if value.is_empty() { "(empty)" } else { value }
                    )
                });
                escape(&fields.collect::<Vec<_>>().join(", "))
            };
            let (partner, domain, name) = imported.key(*row);
            let _ = writeln!(
                out,
                "<tr><td><input type=\"checkbox\" name=\"take.{row}\"></td>\
                 <td>{} {} {}</td><td>{}</td><td>{}</td></tr>",
                escape(&partner),
                escape(&domain),
                escape(&name),
                both(list, *old),
                both(imported, *row)
            );
        }
        out.push_str("</table>\n");
    }
    out.push_str("<button>Add to the list</button>\n</form>\n");
    out
}

/// The names of a partner that are not points of the list yet.
pub fn names(
    partner: &str,
    offered: &[(String, String)],
    left_out: usize,
    search: &str,
    version: &str,
    viewer: &Viewer,
) -> String {
    let mut out = String::from(
        "<p>What the partner listed when it was last connected to, without what is in the \
         point list already. Not all of it has to be a point.</p>\n\
         <form method=\"get\" action=\"/points/names\" class=\"filter\">\n",
    );
    hidden(&mut out, "partner", partner);
    input(&mut out, "Search", "search", search);
    out.push_str("<button>Filter</button>\n</form>\n");
    let _ = writeln!(out, "<p>{} name(s)</p>", offered.len());
    if left_out > 0 {
        let _ = writeln!(
            out,
            "<p class=\"warning\">{left_out} more cannot be points and are left out: a name is \
             up to 255 printable ASCII characters without spaces.</p>"
        );
    }
    form_to(&mut out, "/points/names", version, viewer);
    hidden(&mut out, "partner", partner);
    hidden(&mut out, "search", search);
    hidden(&mut out, "offered", &digest(offered));
    out.push_str("<div class=\"bulk\">");
    let kinds = TYPES.map(|kind| (kind, kind));
    select(&mut out, "Add as type", "kind", "real", &kinds);
    let all = format!("all {} that match", offered.len());
    let choices = [("ticked", "the ticked names"), ("all", &*all)];
    select(&mut out, "for", "apply", "ticked", &choices);
    out.push_str("<button>Add</button></div>\n");
    out.push_str(
        "<table>\n<tr><th><input type=\"checkbox\" data-all></th><th>Domain</th>\
         <th>Name</th></tr>\n",
    );
    for (number, (domain, name)) in offered.iter().take(OFFERED).enumerate() {
        let (domain, name) = (escape(domain), escape(name));
        let _ = writeln!(
            out,
            "<tr><td><input type=\"checkbox\" name=\"add.{number}\" value=\"{domain} {name}\">\
             </td><td>{domain}</td><td>{name}</td></tr>"
        );
    }
    out.push_str("</table>\n</form>\n");
    if offered.len() > OFFERED {
        let _ = writeln!(out, "<p>Only the first {OFFERED} are shown: search.</p>");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_search_for_a_nought_stays_in_the_address() {
        let filter = Filter {
            search: "0".to_owned(),
            ..Filter::default()
        };
        assert_eq!(address(&filter, 0), "/points?search=0");
        assert_eq!(address(&filter, 1), "/points?search=0&page=1");
    }
}
