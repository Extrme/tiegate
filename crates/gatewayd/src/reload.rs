//! Takes another configuration while the gateway runs. It is asked by files in
//! the exchange folder, by the configuration UI or by `gatewayd reload`.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use gw_core::config::{self, Plan, Problem};
use gw_core::exchange::{
    BEAT, Exchange, Files, Id, Outcome, PartnerNames, RejectedList, Reply, Request,
};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior, interval};
use tracing::{error, info, warn};

use crate::check;
use crate::clients;
use crate::gateway::{Failure, Gateway, Said};
use crate::metrics::Reloads;

/// How long `gatewayd reload` waits: a partner that is set up anew may take
/// some of its setup_timeout_s to say goodbye.
const PATIENCE: Duration = Duration::from_secs(180);
/// How often the refused client certificates are looked at.
const LIST_EVERY: Duration = Duration::from_secs(5);
/// How many problems of a refused configuration go into the log.
const LOGGED: usize = 20;

fn reply(outcome: Outcome, message: &str) -> Reply {
    Reply {
        outcome,
        problems: Vec::new(),
        messages: vec![message.to_owned()],
    }
}

fn refused(problems: Vec<Problem>) -> Reply {
    Reply {
        outcome: Outcome::Refused,
        problems,
        messages: Vec::new(),
    }
}

/// Where the running gateway takes its requests.
pub(crate) struct Desk {
    exchange: Exchange,
    /// The configuration file the gateway was started with.
    path: PathBuf,
    reloads: Arc<Reloads>,
    beat: JoinHandle<()>,
    said: Said,
    /// Set once the process is asked to end.
    stopping: watch::Receiver<bool>,
    /// The refused client certificates as last written to the folder, and when
    /// they were last looked at.
    rejected: Option<RejectedList>,
    looked: Option<Instant>,
    /// Which state of the partners' names is in the folder.
    named: Option<u64>,
    /// The names that were in the folder at the start.
    kept: Option<Vec<PartnerNames>>,
}

impl Desk {
    /// Says that the gateway is there and runs `files`.
    pub(crate) fn open(
        folder: &Path,
        path: &Path,
        files: &Files,
        reloads: Arc<Reloads>,
        stopping: watch::Receiver<bool>,
    ) -> Self {
        let exchange = Exchange::new(folder);
        let kept = Some(exchange.names());
        // Who asked before this start is not to think the answer is to now.
        for (id, _) in exchange.take_requests().unwrap_or_default() {
            let message = "the gateway was started anew; ask again";
            answer(&exchange, &id, &reply(Outcome::Failed, message));
        }
        if let Err(error) = exchange.set_running(files).and_then(|()| exchange.beat()) {
            warn!(folder = %folder.display(), %error, "the exchange folder cannot be written");
        }
        // Also while a reload takes its time.
        let beating = exchange.clone();
        let beat = tokio::spawn(async move {
            let mut beat = interval(BEAT);
            beat.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                beat.tick().await;
                // That it cannot be written is said where requests are read.
                let _ = beating.beat();
                beating.prune();
            }
        });
        Self {
            exchange,
            path: path.to_owned(),
            reloads,
            beat,
            said: Said::default(),
            stopping,
            rejected: None,
            looked: None,
            named: None,
            kept,
        }
    }

    /// Writes the refused client certificates to the folder when they are
    /// others than before.
    fn list_rejected(&mut self, gateway: &Gateway) {
        self.looked = Some(Instant::now());
        let opcua = gateway.config().opcua.as_ref();
        let found = opcua.map_or_else(RejectedList::default, |opcua| clients::rejected(&opcua.pki));
        if self.rejected.as_ref() != Some(&found) && self.exchange.set_rejected(&found).is_ok() {
            self.rejected = Some(found);
        }
    }

    /// Writes what the partners list to the folder when it has changed.
    fn list_names(&mut self, gateway: &Gateway) {
        // Or a start would forget what an unreachable partner had listed.
        if let Some(kept) = self.kept.take() {
            gateway.names().seed(kept);
        }
        let found = gateway
            .names()
            .newer(self.named, &gateway.config().partners);
        if let Some((version, names)) = found
            && self.exchange.set_names(&names).is_ok()
        {
            self.named = Some(version);
        }
    }

    fn approve(&self, gateway: &Gateway, file: &str, thumbprint: &str) -> Reply {
        let Some(opcua) = &gateway.config().opcua else {
            return reply(Outcome::Refused, "there is no OPC UA server");
        };
        match clients::approve(&opcua.pki, file, thumbprint) {
            Ok(subject) => {
                info!(
                    subject,
                    thumbprint, "an OPC UA client certificate is trusted"
                );
                reply(Outcome::Applied, "the client's certificate is trusted now")
            }
            Err(reason) => reply(Outcome::Refused, reason),
        }
    }

    /// Takes the requests that wait, one after another. An error means that the
    /// gateway cannot go on.
    pub(crate) async fn serve(&mut self, gateway: &mut Gateway) -> Result<(), String> {
        if self.looked.is_none_or(|at| at.elapsed() >= LIST_EVERY) {
            self.list_rejected(gateway);
        }
        self.list_names(gateway);
        let requests = match self.exchange.take_requests() {
            Ok(requests) => requests,
            Err(error) => {
                let folder = self.exchange.folder().display();
                let complaint = format!("requests cannot be read from {folder}: {error}");
                for complaint in self.said.news(vec![complaint]) {
                    warn!("{complaint}");
                }
                return Ok(());
            }
        };
        for (id, request) in requests {
            if *self.stopping.borrow() {
                let ending = reply(Outcome::Failed, "the gateway is ending");
                answer(&self.exchange, &id, &ending);
                continue;
            }
            let (answered, broken) = match request {
                Some(Request::Reload { expected }) => {
                    let reloaded = self.reload(gateway, expected).await;
                    // Partners may have gone.
                    self.named = None;
                    reloaded
                }
                Some(Request::Check { files }) => (self.check(gateway, files), None),
                Some(Request::Approve { file, thumbprint }) => {
                    let approved = self.approve(gateway, &file, &thumbprint);
                    // Before the answer, so that the list is right once it is
                    // there.
                    self.list_rejected(gateway);
                    (approved, None)
                }
                None => (reply(Outcome::Failed, "the request cannot be read"), None),
            };
            answer(&self.exchange, &id, &answered);
            if let Some(reason) = broken {
                return Err(reason);
            }
        }
        Ok(())
    }

    /// What a reload of `files` would say and do, without doing it.
    fn check(&self, gateway: &Gateway, files: Files) -> Reply {
        let texts = check::texts_of(&self.path, files);
        match check::judge(&self.path, &texts) {
            Ok(judged) => {
                let plan = Plan::between(gateway.config(), &judged.config);
                let mut messages = plan.describe();
                messages.extend(judged.warnings.iter().map(worded));
                Reply {
                    outcome: Outcome::Passed,
                    problems: judged.config.remarks,
                    messages,
                }
            }
            Err(problems) => refused(problems),
        }
    }

    /// Takes over what the files hold now. The second value is why the gateway
    /// cannot go on, if it cannot.
    async fn reload(
        &self,
        gateway: &mut Gateway,
        expected: Option<Files>,
    ) -> (Reply, Option<String>) {
        info!("asked to take over the configuration");
        let texts = match config::read_texts(&self.path) {
            Ok(texts) => texts,
            Err(problems) => return (self.turned_down(problems), None),
        };
        let files = check::files_of(&texts);
        if expected.is_some_and(|expected| expected != files) {
            let message = "the files were changed in between; nothing was taken over";
            warn!("{message}");
            self.reloads.refused();
            return (reply(Outcome::Refused, message), None);
        }
        let judged = match check::judge(&self.path, &texts) {
            Ok(judged) => judged,
            Err(problems) => return (self.turned_down(problems), None),
        };
        for warning in &judged.warnings {
            warn!("{}", worded(warning));
        }
        let remarks = judged.config.remarks.clone();
        match gateway.apply(judged.config).await {
            Ok(applied) => {
                if let Err(error) = self.exchange.set_running(&files) {
                    warn!(%error, "what runs is not noted in the exchange folder");
                }
                let mut messages = applied.plan.describe();
                for partner in &applied.locked {
                    let message = format!(
                        "partner {partner} stays locked until a person releases it (SIGHUP)"
                    );
                    messages.push(message);
                }
                for message in &messages {
                    info!("{message}");
                }
                let outcome = if applied.plan.is_empty() {
                    info!("nothing differs from what runs");
                    self.reloads.settled();
                    Outcome::Unchanged
                } else {
                    info!("the configuration was taken over");
                    self.reloads.applied();
                    Outcome::Applied
                };
                messages.extend(judged.warnings.iter().map(worded));
                let reply = Reply {
                    outcome,
                    problems: remarks,
                    messages,
                };
                (reply, None)
            }
            Err(Failure::Kept(reason)) => {
                error!(%reason, "the configuration could not be applied; the old one runs on");
                self.reloads.failed();
                (reply(Outcome::Failed, &reason), None)
            }
            Err(Failure::Broken(reason)) => {
                error!(%reason, "the configuration could not be applied");
                self.reloads.failed();
                (reply(Outcome::Failed, &reason), Some(reason))
            }
        }
    }

    fn turned_down(&self, problems: Vec<Problem>) -> Reply {
        for problem in problems.iter().take(LOGGED) {
            error!("{problem}");
        }
        error!(
            problems = problems.len(),
            "the configuration was not taken; nothing was changed"
        );
        self.reloads.refused();
        refused(problems)
    }

    /// Nobody is to wait for the gateway from here on.
    pub(crate) async fn close(self) {
        self.beat.abort();
        let _ = self.beat.await;
        self.exchange.leave();
    }
}

fn worded((partner, text): &(Option<String>, String)) -> String {
    match partner {
        Some(partner) => format!("partner {partner}: {text}"),
        None => text.clone(),
    }
}

fn answer(exchange: &Exchange, id: &Id, reply: &Reply) {
    if let Err(error) = exchange.reply(id, reply) {
        warn!(%error, "a request was not answered");
    }
}

/// `gatewayd reload`: asks the running gateway and prints what it says.
pub(crate) async fn ask(folder: &Path) -> ExitCode {
    let exchange = Exchange::new(folder);
    let folder = folder.display();
    if !exchange.alive() {
        eprintln!(
            "the gateway does not run, or you may not read its folder: nothing has been \
             written to {folder} lately"
        );
        return ExitCode::FAILURE;
    }
    let request = Request::Reload { expected: None };
    let reply = match exchange.request(&request, PATIENCE).await {
        Ok(Some(reply)) => reply,
        Ok(None) => {
            eprintln!("the gateway has not answered; see its log");
            return ExitCode::FAILURE;
        }
        Err(error) => {
            eprintln!("the request cannot be written to {folder}: {error}");
            return ExitCode::FAILURE;
        }
    };
    for problem in &reply.problems {
        eprintln!("{problem}");
    }
    for message in &reply.messages {
        println!("{message}");
    }
    let (said, code) = match reply.outcome {
        Outcome::Applied => ("the configuration was taken over", ExitCode::SUCCESS),
        Outcome::Unchanged => ("nothing differs from what runs", ExitCode::SUCCESS),
        Outcome::Passed => ("the configuration is in order", ExitCode::SUCCESS),
        Outcome::Refused => (
            "the configuration was not taken; nothing was changed",
            ExitCode::FAILURE,
        ),
        Outcome::Failed => ("the configuration was not taken over", ExitCode::FAILURE),
    };
    println!("{said}");
    code
}
