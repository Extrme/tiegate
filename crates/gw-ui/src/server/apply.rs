//! What the screens to check, apply and roll back are asked. Behind the same
//! rules as everything else: see the module above.

use std::path::PathBuf;
use std::sync::Arc;

use gw_core::exchange::{Exchange, Outcome, Reply};
use hyper::StatusCode;
use tracing::{info, warn};

use super::{Answer, App, SignedIn, html, not_done, not_found, redirect};
use crate::apply::{self, Done, Proposal, Proposed};
use crate::draft;
use crate::pages::{self, escape};
use crate::screens::apply::{self as screen, Fields};

const OUT_OF_DATE: &str = "The page was out of date. Go back, reload it and try again.";

fn page(user: &SignedIn, status: StatusCode, title: &str, content: &str) -> Answer {
    let viewer = user.viewer();
    html(status, pages::page(title, Some(&viewer), content))
}

fn complaint(user: &SignedIn, status: StatusCode, why: &str) -> Answer {
    not_done(user, status, &[why.to_owned()])
}

/// The check of what would be applied, and what it would change.
pub(super) async fn show(app: &App, user: &SignedIn) -> Answer {
    let proposed = apply::propose(&app.settings.config, app.drafts.get(&user.name));
    let proposal = match proposed {
        Ok(Proposed::Ready(proposal)) => proposal,
        Ok(Proposed::Overtaken { base, disk }) => {
            let content = screen::overtaken(&base, &disk, &user.viewer());
            return page(user, StatusCode::CONFLICT, "Not to be applied", &content);
        }
        Err(error) => return complaint(user, StatusCode::OK, &error),
    };
    checked_page(app, user, &proposal, StatusCode::OK).await
}

async fn checked_page(
    app: &App,
    user: &SignedIn,
    proposal: &Proposal,
    status: StatusCode,
) -> Answer {
    let exchange = Exchange::new(&app.settings.exchange);
    let path = &app.settings.config;
    let checked = match apply::check(&exchange, path, &proposal.new).await {
        Ok(checked) => checked,
        Err(error) => return complaint(user, StatusCode::BAD_GATEWAY, &error),
    };
    let alive = exchange.alive();
    let running = exchange.running().filter(|_| alive);
    let from = running.map_or_else(|| proposal.disk.clone(), |running| running.files);
    let fields = Fields::new(path, &proposal.new);
    let content = screen::proposal(proposal, &from, &checked, alive, &fields, &user.viewer());
    page(user, status, "Check and apply", &content)
}

/// Applies what the page showed. It goes on to the end also when the browser
/// does not wait for it: half done, the old files would not come back.
pub(super) async fn post(app: &Arc<App>, user: &SignedIn, version: String) -> Answer {
    let task = tokio::spawn(run(Arc::clone(app), user.clone(), version));
    task.await.unwrap_or_else(|error| {
        warn!(%error, "applying failed");
        let why = "Applying failed; see the log and the overview.";
        complaint(user, StatusCode::INTERNAL_SERVER_ERROR, why)
    })
}

async fn run(app: Arc<App>, user: SignedIn, version: String) -> Answer {
    // One after another, so that each sees what the one before has done.
    let _turn = app.applying.lock().await;
    let path = &app.settings.config;
    let draft = app.drafts.get(&user.name);
    let drafted = draft.as_ref().map(|draft| draft.files.clone());
    let proposal = match apply::propose(path, draft) {
        Ok(Proposed::Ready(proposal)) => proposal,
        Ok(Proposed::Overtaken { base, disk }) => {
            let content = screen::overtaken(&base, &disk, &user.viewer());
            return page(&user, StatusCode::CONFLICT, "Not applied", &content);
        }
        Err(error) => return complaint(&user, StatusCode::OK, &error),
    };
    if screen::version(&proposal) != version {
        return complaint(&user, StatusCode::CONFLICT, OUT_OF_DATE);
    }
    let exchange = Exchange::new(&app.settings.exchange);
    match apply::check(&exchange, path, &proposal.new).await {
        Ok(checked) if checked.errors.is_empty() => {}
        Ok(_) => {
            return checked_page(&app, &user, &proposal, StatusCode::UNPROCESSABLE_ENTITY).await;
        }
        Err(error) => return complaint(&user, StatusCode::BAD_GATEWAY, &error),
    }
    info!(user = user.name, "applies the configuration");
    let done = apply::apply(&exchange, path, &app.versions, &user.name, &proposal).await;
    let done = match done {
        Ok(done) => done,
        Err(error) => {
            warn!(user = user.name, %error, "the configuration was not applied");
            return complaint(&user, StatusCode::INTERNAL_SERVER_ERROR, &error);
        }
    };
    let has_draft = drafted.is_some();
    if !matches!(done, Done::Refused { .. } | Done::Overtaken)
        && let Some(drafted) = drafted
    {
        app.drafts
            .applied(&user.name, &drafted, proposal.new.clone());
    }
    let fields = Fields::new(path, &proposal.new);
    let said = |reply: &Reply| {
        let problems = fields.list("warning", &reply.problems);
        format!("{problems}{}", pages::list("messages", &reply.messages))
    };
    let back = "<p><a href=\"/\">Back to the overview</a></p>\n";
    let (status, title, content) = match done {
        Done::Applied(reply) => {
            let title = match reply.outcome {
                Outcome::Unchanged => "Saved: nothing differs from what runs",
                _ => "Applied",
            };
            let taken = "<p class=\"good\">The gateway has taken the configuration over.</p>\n";
            (StatusCode::OK, title, format!("{taken}{}", said(&reply)))
        }
        Done::Saved => {
            let text = "<p class=\"warning\">The files are saved. The gateway does not run: \
                        nothing has been applied yet. It takes them when it starts.</p>\n";
            (StatusCode::OK, "Saved, not applied", text.to_owned())
        }
        Done::Unanswered => {
            let text = "<p class=\"warning\">The files are saved. The gateway has not said \
                        whether it took them over: see the overview and its log.</p>\n";
            (
                StatusCode::GATEWAY_TIMEOUT,
                "No answer yet",
                text.to_owned(),
            )
        }
        Done::Refused {
            reply,
            written,
            left,
        } => {
            let text = refused(written, &left, has_draft);
            let problems = fields.list("error", &reply.problems);
            let messages = pages::list("messages", &reply.messages);
            let content = format!("{text}{problems}{messages}");
            (StatusCode::CONFLICT, "Not applied", content)
        }
        Done::Overtaken => {
            let text = "<p class=\"error\">The files were changed while this was being checked. \
                        Nothing was written. <a href=\"/apply\">Check again</a>.</p>\n";
            (StatusCode::CONFLICT, "Not applied", text.to_owned())
        }
    };
    page(&user, status, title, &format!("{content}{back}"))
}

/// What is to be said when the gateway has not taken the files.
fn refused(written: bool, left: &[PathBuf], has_draft: bool) -> String {
    let mut text = String::from(
        "<p class=\"error\">The gateway did not take the configuration over. It runs as before. ",
    );
    if !written {
        text.push_str(
            "Nothing was written: the files hold this already, and the gateway would read them \
             when it starts. What it runs is under <a href=\"/versions\">Versions</a>.",
        );
    } else if left.is_empty() {
        text.push_str("The old files are back.");
    } else {
        let left: Vec<_> = left.iter().map(|path| path.display().to_string()).collect();
        text.push_str("Not all old files are back. Left as it is, having been changed since: ");
        text.push_str(&escape(&left.join(", ")));
        text.push_str(". The old files are under <a href=\"/versions\">Versions</a>.");
    }
    if has_draft {
        text.push_str(" Your changes are still here.");
    }
    text.push_str("</p>\n");
    text
}

/// The list of the earlier versions, or one of them.
pub(super) fn versions(app: &App, user: &SignedIn, path: &[&str]) -> Answer {
    match path {
        [] => {
            let ids = match app.versions.ids() {
                Ok(ids) => ids,
                Err(error) => {
                    warn!(%error, "the earlier versions cannot be read");
                    let why = "The earlier versions cannot be read; see the log.";
                    return complaint(user, StatusCode::INTERNAL_SERVER_ERROR, why);
                }
            };
            let kept: Vec<_> = ids
                .into_iter()
                .filter_map(|id| app.versions.get(&id).map(|version| (id, version)))
                .collect();
            page(user, StatusCode::OK, "Versions", &screen::versions(&kept))
        }
        [id] => {
            let Some(version) = app.versions.get(id) else {
                return not_found(user);
            };
            let disk = match draft::on_disk(&app.settings.config) {
                Ok(disk) => disk,
                Err(error) => return complaint(user, StatusCode::OK, &error),
            };
            let content = screen::one_version(id, &version, &disk, &user.viewer());
            page(user, StatusCode::OK, "Version", &content)
        }
        _ => not_found(user),
    }
}

/// Makes the version `id` the draft of the user, to be checked and applied as
/// any other.
pub(super) fn restore(app: &App, user: &SignedIn, id: &str) -> Answer {
    let Some(version) = app.versions.get(id) else {
        return not_found(user);
    };
    match draft::on_disk(&app.settings.config) {
        Ok(disk) => {
            app.drafts
                .restore(&user.name, disk, version.files, version.at);
            redirect("/apply")
        }
        Err(error) => complaint(user, StatusCode::INTERNAL_SERVER_ERROR, &error),
    }
}
