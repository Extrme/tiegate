//! The screens of the configuration: partners, outputs and the OPC UA
//! clients. All they show of the files goes through [`escape`].

use std::fmt::Write;
use std::hash::{DefaultHasher, Hash, Hasher};

use gw_core::exchange::RejectedList;
use toml_edit::{DocumentMut, Item, TableLike};

use crate::edit::{self, PREFIX};
use crate::pages::{Viewer, escape};
use crate::schema::{Field, Group, Kind, MQTT, OPCUA, PARTNER};

pub mod points;

const WITHOUT_TLS: &str = "Without TLS: nothing is encrypted and nobody is authenticated.";

/// Names the text a form was made from: saving a form made from another one
/// is refused.
pub fn version(config: &str) -> String {
    digest(config)
}

/// Names what a form was made from that is no text.
pub fn digest(of: &(impl Hash + ?Sized)) -> String {
    let mut hasher = DefaultHasher::new();
    of.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// What an editor has not yet written, and what to do with it.
pub fn draft_note(stale: bool, viewer: &Viewer) -> String {
    let csrf = viewer.csrf_field();
    let (class, said, write) = match stale {
        true => (
            "error",
            "The files were changed since you began: your changes cannot be written.",
            String::new(),
        ),
        false => (
            "warning",
            "You have changes that are not written to the files yet.",
            format!(
                "<form method=\"post\" action=\"/draft/write\">{csrf}\
                 <button>Write them</button></form>"
            ),
        ),
    };
    format!(
        "<div class=\"draft\"><p class=\"{class}\">{said}</p>{write}\
         <form method=\"post\" action=\"/draft/discard\">{csrf}\
         <button data-confirm=\"Discard your changes?\">Discard them</button></form></div>\n"
    )
}

fn choice(out: &mut String, name: &str, value: &str, default: &str, options: &[&str]) {
    let none = match default {
        "" => "not set".to_owned(),
        default => format!("default ({default})"),
    };
    let _ = write!(
        out,
        "<select name=\"{name}\"><option value=\"\">{none}</option>"
    );
    // What the file holds and is none of them stays as it is.
    let other = Some(value).filter(|value| !value.is_empty() && !options.contains(value));
    for option in options.iter().copied().chain(other) {
        let chosen = if option == value { " selected" } else { "" };
        let option = escape(option);
        let _ = write!(out, "<option value=\"{option}\"{chosen}>{option}</option>");
    }
    out.push_str("</select>");
}

fn control(out: &mut String, field: &Field, value: &str, name: &str) {
    let name = escape(name);
    let label = escape(field.label);
    let default = escape(field.default);
    let _ = write!(out, "<label>{label} ");
    match field.kind {
        Kind::Switch => choice(out, &name, value, field.default, &["true", "false"]),
        Kind::Choice(options) => choice(out, &name, value, field.default, options),
        // The first newline of a textarea is not part of it.
        Kind::List | Kind::Text | Kind::Number
            if field.kind == Kind::List || value.contains(['\n', '\r']) =>
        {
            let value = escape(value);
            let _ = write!(
                out,
                "<textarea name=\"{name}\" rows=\"3\">\n{value}</textarea>"
            );
        }
        _ => {
            let value = escape(value);
            let _ = write!(
                out,
                "<input name=\"{name}\" value=\"{value}\" placeholder=\"{default}\">"
            );
        }
    }
    out.push_str("</label>\n");
}

/// The fields of `groups` as `table` has them.
fn fields(out: &mut String, groups: &[Group], table: Option<&dyn TableLike>, prefix: &str) {
    for group in groups {
        let title = escape(group.title);
        let (open, close) = match group.folded {
            true => ("details><summary", "details"),
            false => ("fieldset><legend", "fieldset"),
        };
        let end = if group.folded { "summary" } else { "legend" };
        let _ = writeln!(out, "<{open}>{title}</{end}>");
        for field in group.fields {
            let value = table.map_or_else(String::new, |table| edit::shown(table, field.key));
            control(out, field, &value, &format!("{prefix}{}", field.key));
        }
        let _ = writeln!(out, "</{close}>");
    }
}

/// A form around `inside` that saves to `action`; a viewer's can be read only.
fn form(action: &str, version: &str, viewer: &Viewer, inside: &str) -> String {
    let (disabled, button) = match viewer.edits() {
        true => ("", "<button>Save</button>\n"),
        false => (" disabled", ""),
    };
    format!(
        "<form method=\"post\" action=\"{action}\" class=\"settings\">\n{csrf}\
         <input type=\"hidden\" name=\"version\" value=\"{version}\">\n\
         <fieldset class=\"all\"{disabled}>\n{inside}</fieldset>\n{button}</form>\n",
        csrf = viewer.csrf_field(),
    )
}

pub fn partners(document: &DocumentMut, viewer: &Viewer) -> String {
    let mut out = String::from("<table>\n<tr><th>Partner</th><th>Address</th><th></th></tr>\n");
    let partners = edit::partners(document);
    for (index, partner) in partners.into_iter().flatten().enumerate() {
        let name = edit::shown(partner, "name");
        let name = match name.is_empty() {
            true => "(no name)".to_owned(),
            false => escape(&name),
        };
        let connect = edit::shown(partner, "connect");
        let address = match connect.is_empty() {
            true => format!("they call {}", edit::shown(partner, "listen")),
            false => connect,
        };
        let warning = match edit::without_tls(partner) {
            true => format!("<span class=\"warning\">{WITHOUT_TLS}</span>"),
            false => String::new(),
        };
        let _ = writeln!(
            out,
            "<tr><td><a href=\"/partners/{index}\">{name}</a></td><td>{}</td>\
             <td>{warning}</td></tr>",
            escape(&address)
        );
    }
    out.push_str("</table>\n");
    if partners.is_none() && document.contains_key("partner") {
        out.push_str(
            "<p class=\"error\">The partners are not written as [[partner]]: change the \
             file by hand.</p>\n",
        );
    } else if viewer.edits() {
        let _ = writeln!(
            out,
            "<h2>Add a partner</h2>\n<form method=\"post\" action=\"/partners\">{}\
             <label>Our name for it <input name=\"name\" required \
             pattern=\"[A-Za-z0-9_\\-]+\"></label><button>Add</button></form>",
            viewer.csrf_field()
        );
    }
    out
}

/// The form of partner `index`; `None` if there is none.
pub fn partner(
    document: &DocumentMut,
    index: usize,
    version: &str,
    viewer: &Viewer,
) -> Option<String> {
    let partner = edit::partners(document)?.get(index)?;
    let mut out = String::new();
    if edit::without_tls(partner) {
        let _ = writeln!(out, "<p class=\"warning\">{WITHOUT_TLS}</p>");
    }
    let mut inside = String::new();
    fields(&mut inside, PARTNER, Some(partner), PREFIX);
    out.push_str(&form(
        &format!("/partners/{index}"),
        version,
        viewer,
        &inside,
    ));
    if viewer.edits() {
        let _ = writeln!(
            out,
            "<form method=\"post\" action=\"/partners/{index}/remove\">{}\
             <input type=\"hidden\" name=\"version\" value=\"{version}\">\
             <button data-confirm=\"Remove this partner?\">Remove this partner</button>\
             </form>",
            viewer.csrf_field()
        );
    }
    Some(out)
}

pub fn outputs(document: &DocumentMut, version: &str, viewer: &Viewer) -> String {
    let mut out = String::new();
    for (name, title, groups) in [
        ("opcua", "OPC UA server", OPCUA),
        ("mqtt", "MQTT broker", MQTT),
    ] {
        let table = document.get(name).and_then(Item::as_table_like);
        let mut inside = format!("<label>{title} <select name=\"{name}.present\">");
        for (value, said, chosen) in [
            ("yes", "on", table.is_some()),
            ("no", "off", table.is_none()),
        ] {
            let chosen = if chosen { " selected" } else { "" };
            let _ = write!(inside, "<option value=\"{value}\"{chosen}>{said}</option>");
        }
        inside.push_str("</select></label>\n");
        fields(&mut inside, groups, table, &format!("{name}.{PREFIX}"));
        let _ = writeln!(out, "<h2>{title}</h2>");
        out.push_str(&form(&format!("/outputs/{name}"), version, viewer, &inside));
    }
    out
}

/// The client certificates the OPC UA server has refused.
pub fn clients(rejected: &RejectedList, alive: bool, viewer: &Viewer) -> String {
    if !alive {
        return "<p class=\"error\">The gateway does not run: what it has refused is not \
                known.</p>\n"
            .to_owned();
    }
    let mut out = String::new();
    if rejected.full {
        out.push_str(
            "<p class=\"warning\">The server keeps no more refused certificates: that of a new \
             client does not appear here until <code>rejected</code> in the folder of the \
             server's certificates has been emptied.</p>\n",
        );
    }
    if rejected.certificates.is_empty() {
        out.push_str("<p>No client certificate has been refused.</p>\n");
        return out;
    }
    out.push_str(
        "<p>Before you trust one, check its thumbprint with whoever runs the client: \
         anybody can write any name into a certificate.</p>\n\
         <table>\n<tr><th>Says it is</th><th>Thumbprint (SHA-1)</th><th></th></tr>\n",
    );
    for each in &rejected.certificates {
        let button = match viewer.edits() {
            true => format!(
                "<form method=\"post\" action=\"/clients/approve\">{}\
                 <input type=\"hidden\" name=\"file\" value=\"{}\">\
                 <input type=\"hidden\" name=\"thumbprint\" value=\"{}\">\
                 <button data-confirm=\"Let this client in?\">Trust</button></form>",
                viewer.csrf_field(),
                escape(&each.file),
                escape(&each.thumbprint)
            ),
            false => String::new(),
        };
        let _ = writeln!(
            out,
            "<tr><td>{}</td><td><code>{}</code></td><td>{button}</td></tr>",
            escape(&each.subject),
            escape(&each.thumbprint)
        );
    }
    out.push_str("</table>\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::users::Role;

    #[test]
    fn what_the_file_holds_stays_text_on_the_screens() {
        let file = "[[partner]]\nname = \"<script>\"\ndomain = \"\\\"><b>\"\n\
                    tase2_version = \"<i>\"\n[mqtt]\nhost = \"<u>\"\n";
        let document = edit::parse(file).unwrap();
        let viewer = Viewer {
            name: "vera",
            role: Role::Viewer,
            csrf: "token",
        };
        let shown = [
            partners(&document, &viewer),
            partner(&document, 0, "v", &viewer).unwrap(),
            outputs(&document, "v", &viewer),
        ]
        .concat();
        for tag in ["<script>", "<b>", "<i>", "<u>"] {
            assert!(!shown.contains(tag), "{tag}");
        }
        // Nothing to save with.
        assert!(!shown.contains("<button>Save"));
        assert!(shown.contains("<fieldset class=\"all\" disabled>"));
    }
}
