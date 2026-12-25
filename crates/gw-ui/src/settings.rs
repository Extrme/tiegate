//! `ui.toml`: what the configuration UI is told about where things are.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};

use gw_core::exchange::FOLDER;
use serde::Deserialize;

/// Where the file is when the package is installed.
pub const FILE: &str = "/etc/tiegate-ui/ui.toml";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Settings {
    /// Where the pages are served, over HTTPS.
    pub listen: SocketAddr,
    /// The certificate of the pages and its key, PEM.
    pub certificate: PathBuf,
    pub key: PathBuf,
    /// The users file.
    pub users: PathBuf,
    /// The gateway's configuration.
    pub config: PathBuf,
    /// The folder the gateway takes requests through.
    pub exchange: PathBuf,
    /// The folder the earlier versions of the two files are kept in.
    pub state: PathBuf,
    /// A session ends after this many minutes without a request.
    pub session_idle_min: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 8443)),
            certificate: "ui.pem".into(),
            key: "ui.key".into(),
            users: "users.toml".into(),
            config: "/etc/tiegate/gateway.toml".into(),
            exchange: FOLDER.into(),
            state: "/var/lib/tiegate-ui".into(),
            session_idle_min: 30,
        }
    }
}

impl Settings {
    /// Reads the file at `path`. Paths in it are relative to its folder.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        let mut settings: Settings =
            toml::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))?;
        let folder = path.parent().unwrap_or(Path::new(""));
        for each in [
            &mut settings.certificate,
            &mut settings.key,
            &mut settings.users,
            &mut settings.config,
            &mut settings.exchange,
            &mut settings.state,
        ] {
            *each = folder.join(&each);
        }
        Ok(settings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_example_shows_the_defaults() {
        let example: Settings =
            toml::from_str(include_str!("../../../config/ui.example.toml")).unwrap();
        assert_eq!(format!("{example:?}"), format!("{:?}", Settings::default()));
    }
}
