//! The screens to check, apply and roll back. All they show of the files, of
//! the versions and of what the gateway says goes through [`escape`].

use std::fmt::Write;
use std::path::Path;

use gw_core::config::Problem;
use gw_core::exchange::Files;

use crate::apply::{self, Checked, Proposal};
use crate::edit;
use crate::list;
use crate::pages::{self, Viewer, escape};
use crate::screens::digest;
use crate::versions::{Version, when};

/// The most changed and surrounding lines one file shows.
const SHOWN: usize = 500;

/// Where the problems of a configuration lead to.
pub struct Fields<'a> {
    /// The path of the configuration file, and what it would hold.
    path: &'a Path,
    config: &'a str,
    /// The line each point of the list begins on.
    rows: Vec<u64>,
}

impl<'a> Fields<'a> {
    pub fn new(path: &'a Path, files: &'a Files) -> Self {
        Self {
            path,
            config: &files.config,
            rows: list::row_lines(&files.points),
        }
    }

    /// The page and field `problem` is about, if it can be told.
    pub fn link(&self, problem: &Problem) -> Option<String> {
        if problem.file.file_name() != self.path.file_name() {
            let row = problem
                .line
                .and_then(|line| self.rows.binary_search(&line).ok());
            return Some(match row {
                Some(row) => format!("/points/{row}"),
                None => "/points".to_owned(),
            });
        }
        match problem.line {
            Some(line) => self.field_at(line, missing(&problem.message)),
            None => self.named_in(&problem.message),
        }
    }

    /// The field the line `line` of the configuration sets, or, at the head of
    /// a table, the field `missing` of that table.
    fn field_at(&self, line: u64, missing: Option<&str>) -> Option<String> {
        let line = usize::try_from(line).ok()?;
        let mut partners = 0_usize;
        let mut section = "";
        let mut key = None;
        for text in self.config.lines().take(line) {
            let text = text.trim();
            key = None;
            if let Some(header) = text.strip_prefix('[') {
                let header = header.trim_start_matches('[').split(']').next();
                section = header.unwrap_or_default().trim();
                partners += usize::from(section == "partner" && text.starts_with("[["));
            } else if let Some((name, _)) = text.split_once('=') {
                key = Some(name.trim());
            }
        }
        let (table, inner) = section.split_once('.').unwrap_or((section, ""));
        let field = key.or(missing).map(|key| match inner {
            "" => key.to_owned(),
            inner => format!("{inner}.{key}"),
        });
        match table {
            "partner" => {
                let page = format!("/partners/{}", partners.checked_sub(1)?);
                Some(match field {
                    Some(field) => format!("{page}#f.{field}"),
                    None => page,
                })
            }
            "opcua" | "mqtt" => Some(match field {
                Some(field) => format!("/outputs#{table}.f.{field}"),
                None => "/outputs".to_owned(),
            }),
            _ => None,
        }
    }

    /// The page of what a problem without a line begins by naming.
    fn named_in(&self, message: &str) -> Option<String> {
        if message.starts_with("mqtt:") || message.starts_with("opcua:") {
            return Some("/outputs".to_owned());
        }
        let named = message.strip_prefix("partner ")?;
        let document = edit::parse(self.config).ok()?;
        let index = edit::partners(&document)?.iter().position(|partner| {
            let name = edit::shown(partner, "name");
            named
                .strip_prefix(&name)
                .is_some_and(|rest| rest.starts_with(':'))
        })?;
        Some(format!("/partners/{index}"))
    }

    /// The problems, each with where it is mended.
    pub fn list(&self, class: &str, problems: &[Problem]) -> String {
        if problems.is_empty() {
            return String::new();
        }
        let mut out = format!("<ul class=\"{}\">\n", escape(class));
        for problem in problems.iter().take(SHOWN) {
            let text = escape(&problem.to_string());
            let _ = match self.link(problem) {
                Some(to) => writeln!(out, "<li><a href=\"{}\">{text}</a></li>", escape(&to)),
                None => writeln!(out, "<li>{text}</li>"),
            };
        }
        if problems.len() > SHOWN {
            let _ = writeln!(out, "<li>and {} more</li>", problems.len() - SHOWN);
        }
        out.push_str("</ul>\n");
        out
    }
}

/// The key `message` says is missing, if it names one.
fn missing(message: &str) -> Option<&str> {
    let (before, _) = message.split_once(" is missing")?;
    let key = before.rsplit(' ').next()?;
    let plain = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_';
    (!key.is_empty() && key.bytes().all(plain)).then_some(key)
}

/// What differs between two states of the files.
pub fn differences(old: &Files, new: &Files) -> String {
    let mut out = String::new();
    for (title, old, new) in [
        ("gateway.toml", &old.config, &new.config),
        ("Point list", &old.points, &new.points),
    ] {
        if old == new {
            continue;
        }
        let _ = writeln!(out, "<h3>{title}</h3>");
        if apply::holds_a_key(old, new) {
            out.push_str("<p>Not shown: a private key is written into this file.</p>\n");
            continue;
        }
        let groups = apply::differences(old, new);
        if groups.is_empty() {
            out.push_str("<p>Only the ends of lines differ.</p>\n");
            continue;
        }
        let all: usize = groups.iter().map(Vec::len).sum();
        let mut left = SHOWN;
        out.push_str("<pre class=\"diff\">");
        for (place, group) in groups.iter().enumerate() {
            if place > 0 && left > 0 {
                out.push_str("…\n");
            }
            for (sign, line) in group.iter().take(left) {
                let class = match sign {
                    '-' => "gone",
                    '+' => "new",
                    _ => "same",
                };
                let line = escape(line);
                let _ = writeln!(out, "<span class=\"{class}\">{sign} {line}</span>");
            }
            left = left.saturating_sub(group.len());
        }
        out.push_str("</pre>\n");
        if all > SHOWN {
            let _ = writeln!(out, "<p>and {} more lines</p>", all - SHOWN);
        }
    }
    out
}

/// What the form to apply was made from.
pub fn version(proposal: &Proposal) -> String {
    let Proposal { disk, new, .. } = proposal;
    digest(&[&disk.config, &disk.points, &new.config, &new.points])
}

/// The check and what would change, and the button where it can be done.
/// `from` is what gives way: what runs, or else what the files hold.
pub fn proposal(
    proposal: &Proposal,
    from: &Files,
    checked: &Checked,
    alive: bool,
    fields: &Fields,
    viewer: &Viewer,
) -> String {
    let mut out = String::new();
    if let Some(at) = proposal.restored {
        let _ = writeln!(
            out,
            "<p class=\"warning\">This rolls back to the configuration that was replaced at {}.</p>",
            when(at)
        );
    }
    if !alive {
        out.push_str(
            "<p class=\"warning\">The gateway does not run: applying saves the files, and \
             nothing takes effect until it starts. Certificates and keys are checked by the \
             gateway only.</p>\n",
        );
    }
    let changes = differences(from, &proposal.new);
    if !checked.errors.is_empty() {
        out.push_str("<h2>This cannot be applied</h2>\n");
        out.push_str(&fields.list("error", &checked.errors));
    }
    if !checked.messages.is_empty() {
        out.push_str("<h2>What the gateway would do</h2>\n");
        out.push_str(&pages::list("messages", &checked.messages));
    }
    out.push_str(&fields.list("warning", &checked.remarks));
    // The files may differ from what runs, after an edit by hand.
    let written = proposal.new != proposal.disk;
    if !changes.is_empty() {
        out.push_str("<h2>What changes</h2>\n");
        out.push_str(&changes);
    } else if written {
        out.push_str("<h2>What changes in the files</h2>\n<p>The gateway runs this already.</p>\n");
        out.push_str(&differences(&proposal.disk, &proposal.new));
    } else {
        out.push_str("<p>Nothing differs from what there is.</p>\n");
    }
    if checked.errors.is_empty() && (written || !changes.is_empty()) {
        let _ = writeln!(
            out,
            "<form method=\"post\" action=\"/apply\" data-busy=\"Waiting for the gateway…\">{}\
             <input type=\"hidden\" name=\"version\" value=\"{}\">\
             <button>Apply</button></form>",
            viewer.csrf_field(),
            version(proposal)
        );
    }
    out
}

/// Somebody else has changed the files since the draft was begun.
pub fn overtaken(base: &Files, disk: &Files, viewer: &Viewer) -> String {
    let mut out = String::from(
        "<p class=\"error\">The files were changed by hand or by somebody else since you began. \
         Your changes are not written over theirs: discard yours and make them again.</p>\n",
    );
    let _ = writeln!(
        out,
        "<form method=\"post\" action=\"/draft/discard\">{}\
         <button>Discard my changes</button></form>\n<h2>What was changed since</h2>",
        viewer.csrf_field()
    );
    out.push_str(&differences(base, disk));
    out
}

/// The earlier versions, newest first, each with its name.
pub fn versions(kept: &[(String, Version)]) -> String {
    if kept.is_empty() {
        return "<p>There is no earlier version yet: one is kept each time a configuration is \
                applied.</p>\n"
            .to_owned();
    }
    let mut out = String::from(
        "<p>Each is the two files as they were until then.</p>\n\
         <table>\n<tr><th>Replaced at</th><th>By</th><th></th></tr>\n",
    );
    for (id, version) in kept {
        let _ = writeln!(
            out,
            "<tr><td>{}</td><td>{}</td><td><a href=\"/versions/{}\">Show</a></td></tr>",
            when(version.at),
            escape(&version.replaced_by),
            escape(id)
        );
    }
    out.push_str("</table>\n");
    out
}

/// One earlier version against what the files hold now.
pub fn one_version(id: &str, version: &Version, disk: &Files, viewer: &Viewer) -> String {
    let mut out = format!(
        "<p><a href=\"/versions\">All versions</a></p>\n<p>Replaced at {} by {}.</p>\n",
        when(version.at),
        escape(&version.replaced_by)
    );
    let changes = differences(disk, &version.files);
    if changes.is_empty() {
        out.push_str("<p>The files hold this now.</p>\n");
        return out;
    }
    if viewer.edits() {
        let _ = writeln!(
            out,
            "<form method=\"post\" action=\"/versions/{}/restore\">{}\
             <button data-confirm=\"Changes you have not applied are replaced. Go on?\">Roll \
             back to this</button></form>",
            escape(id),
            viewer.csrf_field()
        );
    }
    out.push_str("<h2>What rolling back would change</h2>\n");
    out.push_str(&changes);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_problem_leads_to_its_field() {
        let config = "points = \"points.csv\"\n[[partner]]\nname = \"north\"\n\
                      [[partner]]\nname = \"south\"\n[partner.tls]\nca = \"x\"\n\
                      [mqtt]\nhost = \"\"\n";
        let files = Files {
            config: config.to_owned(),
            points: "partner,domain,name,type\nn,D,a,real\n\nn,D,b,real\nn,D,c,real\n".to_owned(),
        };
        let fields = Fields::new(Path::new("/etc/tiegate/gateway.toml"), &files);
        let problem = |file: &str, line, message: &str| Problem {
            file: file.into(),
            line,
            message: message.to_owned(),
        };
        let at = |line| fields.link(&problem("/etc/tiegate/gateway.toml", Some(line), ""));
        assert_eq!(at(1), None);
        assert_eq!(at(3).unwrap(), "/partners/0#f.name");
        assert_eq!(at(4).unwrap(), "/partners/1");
        assert_eq!(at(7).unwrap(), "/partners/1#f.tls.ca");
        assert_eq!(at(9).unwrap(), "/outputs#mqtt.f.host");
        let head = |line, message| {
            let file = "/etc/tiegate/gateway.toml";
            fields.link(&problem(file, Some(line), message)).unwrap()
        };
        let domain = "partner north: domain is missing";
        assert_eq!(head(2, domain), "/partners/0#f.domain");
        assert_eq!(head(6, "ca is missing"), "/partners/1#f.tls.ca");
        assert_eq!(head(8, "host is missing"), "/outputs#mqtt.f.host");
        assert_eq!(head(2, "[partner.tls] is missing"), "/partners/0");
        let said = |message| fields.link(&problem("gateway.toml", None, message));
        assert_eq!(
            said("partner south: no certificate").unwrap(),
            "/partners/1"
        );
        assert_eq!(said("mqtt: no key").unwrap(), "/outputs");
        let row = |line| fields.link(&problem("/etc/tiegate/points.csv", Some(line), ""));
        assert_eq!(row(5).unwrap(), "/points/2");
        assert_eq!(row(1).unwrap(), "/points");
    }

    #[test]
    fn what_differs_stays_text_and_keys_are_not_shown() {
        let files = |config: &str| Files {
            config: config.to_owned(),
            points: String::new(),
        };
        let shown = differences(&files("a = 1\n"), &files("a = \"<script>\"\n"));
        assert!(!shown.contains("<script>"), "{shown}");
        assert!(shown.contains("class=\"new\""), "{shown}");
        let shown = differences(&files("a\n"), &files("-----BEGIN PRIVATE KEY-----\nMIIB\n"));
        assert!(!shown.contains("MIIB"), "{shown}");
    }
}
