//! What the screens of the point list are asked. Behind the same rules as
//! everything else: see the module above.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use gw_core::config::Texts;
use gw_core::exchange::{Exchange, Files, PartnerNames};
use hyper::StatusCode;

use super::{Answer, App, SignedIn, html, not_done, not_found, redirect};
use crate::draft;
use crate::edit;
use crate::list::{self, Bulk, Filter, Key, List, TYPES};
use crate::pages;
use crate::screens;
use crate::screens::points::{self as screen, PAGE};

/// The most problems of points one page names.
const PROBLEMS: usize = 20;
const OUT_OF_DATE: &str = "The page was out of date. Go back, reload it and try again.";

/// What the screens work on: the configuration and the list as the user sees
/// them, and what the gateway has read of the partners.
struct State {
    /// The files on disk.
    disk: Files,
    /// The draft of the user, or the files.
    files: Files,
    note: String,
    list: List,
    partners: Vec<String>,
    names: Vec<PartnerNames>,
}

impl State {
    fn read(app: &App, user: &SignedIn) -> Result<Self, String> {
        let disk = draft::on_disk(&app.settings.config)?;
        let draft = app.drafts.get(&user.name).filter(|_| user.edits());
        let (files, note) = match draft {
            Some(draft) => {
                let note = screens::draft_note(draft.stale(&disk), &user.viewer());
                (draft.files, note)
            }
            None => (disk.clone(), String::new()),
        };
        let list = List::parse(&files.points)?;
        let document = edit::parse(&files.config);
        let partners = document.ok().map(|document| {
            let partners = edit::partners(&document).into_iter().flatten();
            partners.map(|p| edit::shown(p, "name")).collect()
        });
        Ok(Self {
            disk,
            files,
            note,
            list,
            partners: partners.unwrap_or_default(),
            names: Exchange::new(&app.settings.exchange).names(),
        })
    }

    /// The points of the list the partners do not have: those the gateway
    /// found missing, and those added since that a partner does not list.
    fn lacking(&self) -> HashSet<Key> {
        let mut lacking = HashSet::new();
        for names in &self.names {
            let key = |domain: &str, name: &str| {
                (names.partner.clone(), domain.to_owned(), name.to_owned())
            };
            let missing = names.missing.iter();
            lacking.extend(missing.map(|(domain, name)| key(domain, name)));
            let offered: HashSet<_> = names.offered.iter().collect();
            // Only of a domain whose names are known can it be told.
            let read: HashSet<&str> = names.offered.iter().map(|(d, _)| d.as_str()).collect();
            for row in 0..self.list.len() {
                let (partner, domain, name) = self.list.key(row);
                if partner == names.partner
                    && read.contains(domain.as_str())
                    && !offered.contains(&(domain, name))
                {
                    lacking.insert(self.list.key(row));
                }
            }
        }
        lacking
    }

    /// Names the list a form is made from.
    fn version(&self) -> String {
        screens::version(&self.files.points)
    }
}

fn page(user: &SignedIn, title: &str, note: &str, content: &str) -> Answer {
    let viewer = user.viewer();
    let content = format!("{note}{content}");
    html(StatusCode::OK, pages::page(title, Some(&viewer), &content))
}

fn complaint(user: &SignedIn, status: StatusCode, why: &str) -> Answer {
    not_done(user, status, &[why.to_owned()])
}

pub(super) fn get(
    app: &App,
    user: &SignedIn,
    path: &[&str],
    query: &HashMap<String, String>,
) -> Answer {
    let state = match State::read(app, user) {
        Ok(state) => state,
        Err(error) => return complaint(user, StatusCode::OK, &error),
    };
    let viewer = user.viewer();
    let version = state.version();
    match path {
        [] => {
            let filter = Filter::from(query);
            let lacking = state.lacking();
            let rows = filter.rows(&state.list, &lacking);
            let asked = query.get("page").and_then(|page| page.parse().ok());
            let last = rows.len().saturating_sub(1) / PAGE;
            let named: Vec<_> = state.names.iter().map(|n| n.partner.clone()).collect();
            let shown = screen::Shown {
                list: &state.list,
                filter: &filter,
                rows: &rows,
                page: asked.unwrap_or(0).min(last),
                lacking: &lacking,
                partners: &state.partners,
                named: &named,
                version: &version,
            };
            let content = screen::list(&shown, &viewer);
            page(user, "Points", &state.note, &content)
        }
        ["import"] if user.edits() => {
            let content = screen::import(&version, &viewer);
            page(user, "Add points from a file", &state.note, &content)
        }
        ["names"] if user.edits() => {
            let partner = query.get("partner").map_or("", String::as_str);
            let search = query.get("search").map_or("", String::as_str);
            let (offered, left_out) = offered(&state, partner, search);
            let content = screen::names(partner, &offered, left_out, search, &version, &viewer);
            page(user, "Add points from names", &state.note, &content)
        }
        [row] => match row.parse() {
            Ok(row) if row < state.list.len() => {
                let lacking = state.lacking().contains(&state.list.key(row));
                let content = screen::point(
                    &state.list,
                    row,
                    &state.partners,
                    lacking,
                    &version,
                    &viewer,
                );
                page(user, "Point", &state.note, &content)
            }
            _ => not_found(user),
        },
        _ => not_found(user),
    }
}

/// Whether the gateway takes `name` for a part of a point. A partner can list
/// whatever it likes.
fn usable(name: &str) -> bool {
    name.len() <= 255 && name.bytes().all(|b| b.is_ascii_graphic())
}

/// The names `partner` lists that are no points of the list yet and hold
/// `search`, and how many more cannot be points.
fn offered(state: &State, partner: &str, search: &str) -> (Vec<(String, String)>, usize) {
    let there = state.list.keys();
    let search = search.to_lowercase();
    let names = state.names.iter().find(|names| names.partner == partner);
    let found = names
        .into_iter()
        .flat_map(|names| &names.offered)
        .filter(|(domain, name)| {
            let key = (partner.to_owned(), domain.clone(), name.clone());
            !there.contains_key(&key) && name.to_lowercase().contains(&search)
        });
    let (usable, not): (Vec<_>, Vec<_>) = found
        .cloned()
        .partition(|(domain, name)| usable(domain) && !name.is_empty() && usable(name));
    (usable, not.len())
}

/// What the gateway would say is wrong with the list `points` under `config`,
/// each with the point it is about. The configuration's own problems are not
/// among them.
fn wrong(path: &Path, config: &str, points: &str) -> Vec<(Option<Key>, String)> {
    let Ok(config) = edit::with_point_list(config, "points.csv") else {
        return Vec::new();
    };
    let texts = Texts {
        config,
        points: Some(points.as_bytes().to_vec()),
    };
    let Err(problems) = gw_core::config::load_texts(path, &texts, None) else {
        return Vec::new();
    };
    let list = List::parse(points).ok();
    let of_list = problems.into_iter().filter(|problem| problem.file != path);
    of_list
        .map(|problem| {
            // The header is line 1.
            let row = problem.line.and_then(|line| line.checked_sub(2));
            let row = row.and_then(|row| usize::try_from(row).ok());
            let list = list.as_ref();
            let key = row.and_then(|row| list.filter(|l| row < l.len()).map(|l| l.key(row)));
            // Which other line it is about moves with every change.
            let message = problem.message.split(" on line ").next();
            (key, message.unwrap_or_default().to_owned())
        })
        .collect()
}

/// The problems `new` would bring, said by point; none that are there already.
fn refused_points(app: &App, state: &State, new: &List) -> Vec<String> {
    let path = &app.settings.config;
    let after = wrong(path, &state.files.config, &new.text());
    if after.is_empty() {
        return Vec::new();
    }
    let before = wrong(path, &state.files.config, &state.files.points);
    let before: HashSet<_> = before.into_iter().collect();
    let new = after
        .into_iter()
        .filter(|problem| !before.contains(problem));
    let said = new.map(|(key, message)| match key {
        Some((partner, domain, name)) => format!("{partner} {domain} {name}: {message}"),
        None => message,
    });
    said.take(PROBLEMS).collect()
}

/// Puts `new` into the draft in place of the list of `state` and goes on to
/// `on`. Topics that would be lost are asked about first.
fn keep(
    app: &App,
    user: &SignedIn,
    state: State,
    new: &List,
    path: &str,
    fields: &HashMap<String, String>,
    on: &str,
) -> Answer {
    if *new == state.list {
        return redirect(on);
    }
    let mut refused = refused_points(app, &state, new);
    if !refused.is_empty() {
        refused.insert(
            0,
            "Nothing was changed: the gateway would refuse this.".to_owned(),
        );
        return not_done(user, StatusCode::UNPROCESSABLE_ENTITY, &refused);
    }
    let lost = state.list.lost_topics(new);
    if !lost.is_empty() && fields.get("confirm").map(String::as_str) != Some("yes") {
        let content = screen::confirm(path, fields, &lost, &user.viewer());
        return page(user, "Topics will be lost", &state.note, &content);
    }
    let version = state.version();
    let kept = app.drafts.update(&user.name, state.disk, |files| {
        // Another request of the same user was quicker.
        if screens::version(&files.points) != version {
            return Err(());
        }
        let files = Files {
            points: new.text(),
            config: files.config.clone(),
        };
        Ok((files, ()))
    });
    match kept {
        Ok(()) => redirect(on),
        Err(()) => complaint(user, StatusCode::CONFLICT, OUT_OF_DATE),
    }
}

/// Sets the point of `row` to what the form holds, or says what is missing.
fn fill(list: &mut List, row: usize, fields: &HashMap<String, String>) -> Result<(), String> {
    let field = |name: &str| fields.get(name).map_or("", |value| value.trim());
    let (partner, domain, name) = (field("partner"), field("domain"), field("name"));
    if partner.is_empty() || name.is_empty() {
        return Err("a point needs a partner and a name".to_owned());
    }
    if !TYPES.contains(&field("type")) {
        return Err("a point is real, discrete or state".to_owned());
    }
    let taken = list.keys();
    let key = (partner.to_owned(), domain.to_owned(), name.to_owned());
    if taken.get(&key).is_some_and(|&other| other != row) {
        return Err("that point is in the list already".to_owned());
    }
    for column in list::REQUIRED {
        list.set(row, column, field(column));
    }
    for column in ["opcua", "mqtt"] {
        match (field(column), list.get(row, column)) {
            ("no", _) => list.set(row, column, "no"),
            (_, "no") => list.set(row, column, "yes"),
            _ => {}
        }
    }
    for column in ["opcua_name", "mqtt_topic"] {
        list.set(row, column, field(column));
    }
    Ok(())
}

pub(super) fn post(
    app: &App,
    user: &SignedIn,
    path: &str,
    parts: &[&str],
    fields: &HashMap<String, String>,
) -> Answer {
    let state = match State::read(app, user) {
        Ok(state) => state,
        Err(error) => return complaint(user, StatusCode::UNPROCESSABLE_ENTITY, &error),
    };
    // The rows of a form are those of the list it was made from.
    if fields.get("version") != Some(&state.version()) {
        return complaint(user, StatusCode::CONFLICT, OUT_OF_DATE);
    }
    let field = |name: &str| fields.get(name).map_or("", String::as_str);
    let mut new = state.list.clone();
    match parts {
        ["bulk"] => {
            let Some(action) = Bulk::named(field("action")) else {
                return complaint(user, StatusCode::UNPROCESSABLE_ENTITY, "choose a change");
            };
            let filter = Filter::from(fields);
            let rows: HashSet<usize> = match field("apply") {
                "matching" => {
                    let matching = filter.rows(&state.list, &state.lacking());
                    // What a partner lacks can change under the page.
                    if screens::digest(matching.as_slice()) != field("matched") {
                        return complaint(user, StatusCode::CONFLICT, OUT_OF_DATE);
                    }
                    matching.into_iter().collect()
                }
                _ => fields
                    .keys()
                    .filter_map(|key| key.strip_prefix("p.")?.parse().ok())
                    .filter(|&row| row < state.list.len())
                    .collect(),
            };
            if rows.is_empty() {
                let why = "no point is ticked";
                return complaint(user, StatusCode::UNPROCESSABLE_ENTITY, why);
            }
            action.apply(&mut new, &rows);
            let page = field("page").parse().unwrap_or(0);
            let on = screen::address(&filter, page);
            keep(app, user, state, &new, path, fields, &on)
        }
        ["add"] => {
            let row = new.push();
            match fill(&mut new, row, fields) {
                Ok(()) => keep(app, user, state, &new, path, fields, "/points"),
                Err(why) => complaint(user, StatusCode::UNPROCESSABLE_ENTITY, &why),
            }
        }
        ["import"] | ["import", "apply"] if field("csv").contains('\u{fffd}') => {
            let why = "The file is not UTF-8: save it as such and choose it again.";
            complaint(user, StatusCode::UNPROCESSABLE_ENTITY, why)
        }
        ["import"] => match List::parse(field("csv")) {
            Ok(imported) => {
                let found = list::compare(&state.list, &imported);
                let mut all = state.list.clone();
                list::import(&mut all, &imported, |_| true);
                let refused = refused_points(app, &state, &all);
                let content = screen::compared(
                    &state.list,
                    &imported,
                    &found,
                    field("csv"),
                    &refused,
                    &state.version(),
                    &user.viewer(),
                );
                page(user, "What the file would change", &state.note, &content)
            }
            Err(why) => complaint(user, StatusCode::UNPROCESSABLE_ENTITY, &why),
        },
        ["import", "apply"] => match List::parse(field("csv")) {
            Ok(imported) => {
                let all = field("take") == "all";
                list::import(&mut new, &imported, |row| {
                    all || fields.contains_key(&format!("take.{row}"))
                });
                keep(app, user, state, &new, path, fields, "/points")
            }
            Err(why) => complaint(user, StatusCode::UNPROCESSABLE_ENTITY, &why),
        },
        ["names"] => {
            let partner = field("partner");
            let kind = field("kind");
            if !TYPES.contains(&kind) {
                let why = "a point is real, discrete or state";
                return complaint(user, StatusCode::UNPROCESSABLE_ENTITY, why);
            }
            // Only what the partner lists, whatever the form says.
            let (offered, _) = offered(&state, partner, field("search"));
            let chosen: HashSet<(&str, &str)> = fields
                .iter()
                .filter(|(key, _)| key.starts_with("add."))
                .filter_map(|(_, value)| value.split_once(' '))
                .collect();
            let all = field("apply") == "all";
            if all && screens::digest(offered.as_slice()) != field("offered") {
                return complaint(user, StatusCode::CONFLICT, OUT_OF_DATE);
            }
            for (domain, name) in &offered {
                if all || chosen.contains(&(domain.as_str(), name.as_str())) {
                    let row = new.push();
                    for (column, value) in list::REQUIRED
                        .into_iter()
                        .zip([partner, domain, name, kind])
                    {
                        new.set(row, column, value);
                    }
                }
            }
            keep(app, user, state, &new, path, fields, "/points")
        }
        [row] | [row, "remove"] => {
            let row: Option<usize> = row.parse().ok().filter(|&row| row < state.list.len());
            let Some(row) = row else {
                return not_found(user);
            };
            if parts.len() == 2 {
                new.remove(&[row].into());
            } else if let Err(why) = fill(&mut new, row, fields) {
                return complaint(user, StatusCode::UNPROCESSABLE_ENTITY, &why);
            }
            keep(app, user, state, &new, path, fields, "/points")
        }
        _ => not_found(user),
    }
}
