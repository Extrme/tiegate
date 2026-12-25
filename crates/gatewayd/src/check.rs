//! Whether a configuration can be run: the one way to it, for checking, for
//! starting and for reloading alike. What is rejected here is never run.

use std::path::Path;

use gw_core::config::{self, Config, Mqtt, Problem, Security, Texts};
use gw_core::exchange::Files;
use gw_core::feed;

/// A configuration that can be run, and what there is to say about it.
pub(crate) struct Judged {
    pub(crate) config: Config,
    /// The partner a warning is about, if it is about one, and the warning.
    pub(crate) warnings: Vec<(Option<String>, String)>,
}

/// Judges `texts` as the files of the configuration at `path`. Nothing is
/// connected to and nothing is bound.
pub(crate) fn judge(path: &Path, texts: &Texts) -> Result<Judged, Vec<Problem>> {
    // Set by systemd for a service that may write only there.
    let state = std::env::var_os("STATE_DIRECTORY");
    let config = config::load_texts(path, texts, state.as_deref().map(Path::new))?;
    let all = config.warnings().into_iter();
    let mut warnings: Vec<_> = all.map(|text| (None, text)).collect();
    // Whether the certificate files of a partner can be used.
    let mut unusable = Vec::new();
    let mut problem = |message| {
        unusable.push(Problem {
            file: path.to_owned(),
            line: None,
            message,
        });
    };
    for partner in &config.partners {
        let name = &partner.name;
        match (feed::tls(partner), &partner.security) {
            (Err(error), _) => problem(format!("partner {name}: {error}")),
            (Ok(Some(tls)), Security::Tls { warn_before, .. }) => {
                let due = tls.warnings(*warn_before).into_iter();
                warnings.extend(due.map(|text| (Some(name.clone()), text)));
            }
            _ => {}
        }
    }
    if let Some(mqtt) = &config.mqtt
        && let Err(error) = gw_mqtt::Rumqtt::check(&link_settings(mqtt))
    {
        problem(format!("mqtt: {error}"));
    }
    if let Some(opcua) = &config.opcua
        && let Err(error) = gw_opcua::check_user_certificates(&opcua.users)
    {
        problem(format!("opcua: {error}"));
    }
    if unusable.is_empty() {
        Ok(Judged { config, warnings })
    } else {
        Err(unusable)
    }
}

/// What the MQTT link is told of the settings.
pub(crate) fn link_settings(mqtt: &Mqtt) -> gw_mqtt::Settings {
    gw_mqtt::Settings {
        host: mqtt.host.clone(),
        port: mqtt.port,
        client_id: mqtt.client_id.clone(),
        ca: mqtt.ca.clone(),
        certificate: mqtt.certificate.clone(),
        key: mqtt.key.clone(),
    }
}

/// The texts of the files, as the gateway and the configuration UI name them.
pub(crate) fn files_of(texts: &Texts) -> Files {
    let points = texts.points.as_deref().unwrap_or_default();
    Files {
        config: texts.config.clone(),
        points: String::from_utf8_lossy(points).into_owned(),
    }
}

/// `files` as they would be in the files of the configuration at `path`.
pub(crate) fn texts_of(path: &Path, files: Files) -> Texts {
    let named = config::point_list(path, &files.config);
    Texts {
        points: named.map(|_| files.points.into_bytes()),
        config: files.config,
    }
}
