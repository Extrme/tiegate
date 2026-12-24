//! `watch`: what the partner reports, as the gateway would take it.

use std::io::Write;

use tase2_client::session::{Event, start};

use crate::connect::Target;
use crate::{Failure, show};

/// Writes what one event says; a lock ends the watching.
fn tell(event: Event, out: &mut dyn Write) -> Result<(), Failure> {
    match event {
        Event::State(state) => writeln!(out, "state: {}", show::state(state))?,
        Event::Checked(checked) => {
            let table = show::text(&checked.table_id);
            writeln!(out, "bilateral table \"{table}\"")?;
            for block in checked.missing_blocks() {
                writeln!(out, "warning: block {block} is needed and not listed")?;
            }
            for name in &checked.missing {
                writeln!(out, "warning: the partner lacks {}", show::name(name))?;
            }
        }
        Event::DataSets(sets) => {
            for set in sets {
                let count = set.points.len();
                writeln!(out, "data set {}: {count} points", show::name(&set.name))?;
            }
        }
        Event::TableId(_) | Event::Reported => {}
        Event::NoValue(names) => {
            for name in names {
                writeln!(out, "{}: no value", show::name(&name))?;
            }
        }
        Event::Updates(updates) => {
            for update in updates {
                let name = show::name(&update.point);
                let value = show::point(&update.data);
                writeln!(out, "{name}: {value} ({})", show::cause(update.cause))?;
            }
        }
        Event::BadMessage(reason) => writeln!(out, "bad message: {}", show::text(&reason))?,
        Event::Lost(count) => writeln!(out, "warning: {count} reports were lost")?,
        Event::Failed(reason) => writeln!(out, "failed: {}", show::text(&reason))?,
        Event::Alarm(refusal) => {
            let reason = format!("{refusal}; the profile or the partner has to be put right");
            return Err(Failure::Partner(reason));
        }
    }
    Ok(())
}

pub(crate) async fn watch(
    target: Target,
    out: &mut dyn Write,
    stop: impl Future<Output = ()>,
) -> Result<(), Failure> {
    if target.points.is_empty() {
        let reason = "watch needs points: name a point list in the profile with points = \"…\"";
        return Err(Failure::Profile(reason.to_owned()));
    }
    let reach = target.reach(out).await?;
    let mut session = start(reach, target.settings.clone());
    let mut stop = std::pin::pin!(stop);
    let told = loop {
        tokio::select! {
            () = &mut stop => break Ok(()),
            event = session.events.recv() => match event {
                Some(event) => {
                    if let Err(failure) = tell(event, out) {
                        break Err(failure);
                    }
                }
                None => break Err(Failure::Partner("the session ended".to_owned())),
            },
        }
    };
    // Without a reader the session stops the reports and removes its data
    // sets. A partner that is slow takes a while over that.
    let _ = writeln!(out, "stopping the reports and removing the data sets");
    let tase2_client::session::Session { events, task, .. } = session;
    drop(events);
    let left = task.await.unwrap_or_else(|error| Some(error.to_string()));
    match (told, left) {
        (told, None) => told,
        (Ok(()), Some(left)) => Err(Failure::Partner(format!("at the partner: {left}"))),
        (Err(failure), Some(left)) => {
            let _ = writeln!(out, "warning: at the partner: {left}");
            Err(failure)
        }
    }
}
