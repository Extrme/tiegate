//! `run`: connects the partners to the process image and the image to the
//! outputs, until asked to end. A part that ends before that ends the whole
//! process with an error, so that whatever watches over it starts it anew.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gw_core::config::Config;
use gw_core::exchange::Files;
use tokio::sync::watch;
use tokio::time::{MissedTickBehavior, interval};
use tracing::{info, warn};

use crate::captures::Requests;
use crate::gateway::{Gateway, release_requests};
use crate::metrics::Reloads;
use crate::reload::Desk;

/// How often the gateway looks whether all its parts still work.
const LOOK: Duration = Duration::from_secs(1);
/// How often requests are looked for.
const REQUESTS: Duration = Duration::from_millis(500);

/// Resolves when the process is asked to end.
async fn asked_to_end() {
    let interrupted = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let terminated = async {
            match signal(SignalKind::terminate()) {
                Ok(mut signal) => {
                    signal.recv().await;
                }
                Err(_) => std::future::pending().await,
            }
        };
        tokio::select! {
            () = interrupted => {}
            () = terminated => {}
        }
    }
    #[cfg(not(unix))]
    interrupted.await;
}

/// The configuration the gateway starts with, and where another one comes
/// from.
pub(crate) struct Start {
    pub(crate) config: Config,
    /// What its files hold.
    pub(crate) files: Files,
    /// The TOML file.
    pub(crate) path: PathBuf,
    /// The folder requests come through, if they are to be taken.
    pub(crate) exchange: Option<PathBuf>,
}

pub(crate) async fn run(start: Start) -> Result<(), String> {
    let config = &start.config;
    if config.opcua.is_none() && config.mqtt.is_none() {
        warn!("neither [opcua] nor [mqtt] is configured: values are only received");
    }
    if config.clock.is_none() {
        warn!("the gateway's own clock is not checked: there is no [clock] in the configuration");
    }
    // Listened for from here on: a signal nobody listens for ends the process.
    let mut release = release_requests();
    let _captures = Requests::new();
    // Also while a reload runs, which then ends the sooner.
    let (stop, mut stopping) = watch::channel(false);
    tokio::spawn(async move {
        asked_to_end().await;
        let _ = stop.send(true);
        // Asked a second time, it does not wait for anybody.
        asked_to_end().await;
        warn!("asked again: ending at once");
        std::process::exit(1);
    });
    let reloads = Arc::new(Reloads::default());
    let mut gateway = Gateway::start(start.config, Arc::clone(&reloads), stopping.clone()).await?;
    let mut desk = start.exchange.map(|folder| {
        let stopping = stopping.clone();
        Desk::open(&folder, &start.path, &start.files, reloads, stopping)
    });

    let mut look = interval(LOOK);
    look.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut requests = interval(REQUESTS);
    requests.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let failed = loop {
        tokio::select! {
            // The end first: sessions that were told to end are not failures.
            biased;
            _ = stopping.wait_for(|&stop| stop) => break None,
            () = release.next() => gateway.released(),
            _ = look.tick() => {
                if let Some(reason) = gateway.failed() {
                    break Some(reason);
                }
            }
            _ = requests.tick(), if desk.is_some() => {
                if let Some(desk) = &mut desk
                    && let Err(reason) = desk.serve(&mut gateway).await
                {
                    break Some(reason);
                }
            }
        }
    };
    info!("ending");
    if let Some(desk) = desk {
        desk.close().await;
    }
    gateway.stop_watching().await;
    gateway.stop().await;
    failed.map_or(Ok(()), Err)
}
