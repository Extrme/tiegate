//! The configuration of the gateway: a TOML file with the partners and a CSV
//! file with the points. [`load`] reads both and either gives a configuration
//! that can be started or every problem it found. `gatewayd check` and the
//! start of the gateway both go through it.
//!
//! Private keys and passwords are named by path, never written into the
//! files.

mod outputs;
mod partners;
mod plan;
mod points;

use std::fmt;
use std::net::SocketAddr;
use std::num::{NonZeroU16, NonZeroU32};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tase2_client::data_sets::Prefix;
use tase2_client::point::Layout;
use tase2_client::transfer_sets::ReportSettings;
use tase2_osi::association::OsiAddress;

use crate::point::PointId;

pub use plan::{Change, Plan};

#[derive(Debug, Clone)]
pub struct Config {
    pub partners: Vec<Partner>,
    pub points: Vec<Point>,
    /// How many state changes may wait for an output beyond one per point;
    /// what goes past it is lost and counted.
    pub state_change_limit: usize,
    /// The OPC UA server, if there is to be one.
    pub opcua: Option<OpcUa>,
    /// The MQTT broker to publish to, if any.
    pub mqtt: Option<Mqtt>,
    /// Where the metrics are served, if they are.
    pub metrics: Option<SocketAddr>,
    /// Whether the latest messages are kept and written as captures.
    pub capture: Option<Capture>,
    /// What the gateway's own clock is held against, if it is.
    pub clock: Option<Clock>,
    /// What is allowed in the point list and is likely not meant.
    pub remarks: Vec<Problem>,
}

/// The NTP server the gateway's clock is held against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clock {
    /// Host and port.
    pub server: String,
    /// Further off than this is an alarm.
    pub max_offset: Duration,
    /// How often the server is asked.
    pub every: Duration,
}

/// Captures of what the partners and we said last. They hold partner data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capture {
    /// Where the files go.
    pub directory: PathBuf,
    /// A file older than this is removed.
    pub keep: Duration,
    /// How many bytes of the latest messages are held, per partner.
    pub buffer: usize,
    /// How many files of a partner there are at most.
    pub files: usize,
    /// After a capture written for a fault, faults of the same kind write none
    /// for this long.
    pub pause: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpcUa {
    pub listen: SocketAddr,
    /// The name or address clients reach the server by.
    pub host: String,
    /// The folder of the certificates.
    pub pki: PathBuf,
    /// Certificates of the users who may log in.
    pub users: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mqtt {
    pub host: String,
    pub port: u16,
    pub client_id: String,
    /// PEM files.
    pub ca: PathBuf,
    pub certificate: PathBuf,
    pub key: PathBuf,
    /// Where changes wait while the broker is away, and how many bytes of each
    /// partner it holds at most.
    pub buffer: PathBuf,
    pub buffer_limit: u64,
    pub replay_per_second: NonZeroU32,
    pub replay_unanswered: NonZeroU16,
}

/// The limit of state changes if none is set.
pub const STATE_CHANGE_LIMIT: usize = 10_000;

/// One partner control centre and what we have agreed with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Partner {
    /// Our name for it, used in the point list and in what we publish.
    pub name: String,
    pub version: Tase2Version,
    pub bilateral_table_id: String,
    /// The partner's domain that holds the ID of the bilateral table.
    pub domain: String,
    /// What the names of our data sets on the partner's server begin with.
    pub data_set_prefix: Prefix,
    /// When the partner sends reports.
    pub reports: ReportSettings,
    /// How the partner lays out the types of its points.
    pub layout: Layout,
    /// Who opens the TCP connection; it does not say who is the client.
    pub endpoint: Endpoint,
    pub local: OsiAddress,
    pub remote: OsiAddress,
    pub security: Security,
    pub limits: PartnerLimits,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tase2Version {
    V1996_08,
    V2000_08,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    /// We connect to this host and port.
    Connect(String),
    /// We wait for the partner here.
    Listen(SocketAddr),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Security {
    /// The paths of PEM files.
    Tls {
        certificate: PathBuf,
        key: PathBuf,
        ca: PathBuf,
        /// Revocation lists of the partner's authorities.
        crl: Option<PathBuf>,
        /// The name the partner's certificate has to carry; a partner that
        /// calls always has one.
        partner_name: Option<String>,
        /// A certificate that ends within this is warned about.
        warn_before: Duration,
        /// How often the files are looked at for new ones.
        reload_every: Duration,
    },
    /// Switched on by hand, and warned about at every start.
    Plain,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartnerLimits {
    pub connect_timeout: Duration,
    /// For everything from the connection to the first values.
    pub setup_timeout: Duration,
    pub request_timeout: Duration,
    pub keepalive: Duration,
    /// The first wait before connecting again; it doubles up to the longest.
    pub backoff_first: Duration,
    pub backoff_longest: Duration,
    pub max_message: usize,
    pub max_outstanding: u16,
    /// How far a timestamp of the partner may be off before it cannot be
    /// right.
    pub time_tolerance: Duration,
}

impl Default for PartnerLimits {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            setup_timeout: Duration::from_secs(10),
            request_timeout: Duration::from_secs(10),
            keepalive: Duration::from_secs(30),
            backoff_first: Duration::from_secs(1),
            backoff_longest: Duration::from_secs(60),
            max_message: 64 * 1024,
            max_outstanding: 5,
            time_tolerance: Duration::from_secs(60),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Point {
    pub id: PointId,
    pub kind: PointKind,
    pub mapping: Mapping,
}

/// How a point appears in the outputs. It selects and renames; the value and
/// its quality are the same everywhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mapping {
    /// Whether the point appears in OPC UA.
    pub opcua: bool,
    /// Whether the point is published over MQTT.
    pub mqtt: bool,
    /// The name shown in OPC UA in place of the point's own. The NodeId does
    /// not change with it.
    pub opcua_name: Option<String>,
    /// The topic in place of the one made from the names of the point.
    pub mqtt_topic: Option<String>,
}

impl Default for Mapping {
    fn default() -> Self {
        Self {
            opcua: true,
            mqtt: true,
            opcua_name: None,
            mqtt_topic: None,
        }
    }
}

impl Point {
    /// A point that appears in both outputs under its own name.
    pub fn new(id: PointId, kind: PointKind) -> Self {
        Self {
            id,
            kind,
            mapping: Mapping::default(),
        }
    }

    /// The name shown in OPC UA.
    pub fn display_name(&self) -> &str {
        self.mapping.opcua_name.as_deref().unwrap_or(self.id.name())
    }

    /// The topic of the point over MQTT, whether or not it is published.
    pub fn topic(&self) -> String {
        match &self.mapping.mqtt_topic {
            Some(topic) => topic.clone(),
            None => crate::topic::value(&self.id),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointKind {
    Real,
    Discrete,
    State,
}

impl Config {
    /// What is allowed but should be said at every start.
    pub fn warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        // Counted only: the log of the running gateway is not to hold the
        // point list. The lines are in `remarks`.
        if !self.remarks.is_empty() {
            warnings.push(format!(
                "{} point(s) are switched off for OPC UA and for MQTT; gatewayd check names them",
                self.remarks.len()
            ));
        }
        // Allowed: a partner is first connected to read what it lists.
        if self.points.is_empty() {
            warnings.push("there are no points".to_owned());
        }
        for partner in &self.partners {
            if partner.security == Security::Plain {
                warnings.push(format!(
                    "partner {}: TASE.2 runs without TLS, neither encrypted nor authenticated",
                    partner.name
                ));
            }
            // A caller is otherwise known by nothing, and one with another
            // version or table locks the connection.
            let listens = matches!(partner.endpoint, Endpoint::Listen(_));
            if listens && partner.remote.ap_title.is_none() {
                warnings.push(format!(
                    "partner {}: listen without remote.ap_title; whoever calls is taken for \
                     the partner",
                    partner.name
                ));
            }
            let reports = &partner.reports;
            if reports.buffer_time > reports.time_limit {
                warnings.push(format!(
                    "partner {}: buffer_time_s is longer than time_limit_s, so reports may \
                     be given up before they are sent",
                    partner.name
                ));
            }
            if !reports.interval.is_zero() && reports.interval < reports.buffer_time {
                warnings.push(format!(
                    "partner {}: interval_s is shorter than buffer_time_s",
                    partner.name
                ));
            }
            if !self.points.iter().any(|p| p.id.partner() == partner.name) {
                warnings.push(format!("partner {}: no points", partner.name));
            }
        }
        if self
            .metrics
            .is_some_and(|listen| !listen.ip().is_loopback())
        {
            warnings.push(
                "metrics are served to other hosts without asking who they are: partner names \
                 and states can be read there"
                    .to_owned(),
            );
        }
        warnings
    }
}

/// One thing that is wrong, and where.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Problem {
    pub file: PathBuf,
    pub line: Option<u64>,
    pub message: String,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:", self.file.display())?;
        if let Some(line) = self.line {
            write!(f, "{line}:")?;
        }
        write!(f, " {}", self.message)
    }
}

/// The problems of one file, collected while it is read.
struct Problems {
    file: PathBuf,
    found: Vec<Problem>,
}

impl Problems {
    fn new(file: &Path) -> Self {
        Self {
            file: file.to_owned(),
            found: Vec::new(),
        }
    }

    fn add(&mut self, line: Option<u64>, message: impl Into<String>) {
        self.found.push(Problem {
            file: self.file.clone(),
            line,
            message: message.into(),
        });
    }
}

/// What the files of a configuration hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Texts {
    /// The TOML file.
    pub config: String,
    /// The point list, if the TOML names one.
    pub points: Option<Vec<u8>>,
}

fn problem(file: &Path, message: String) -> Vec<Problem> {
    vec![Problem {
        file: file.to_owned(),
        line: None,
        message,
    }]
}

/// Where the point list that `config`, the text of the file at `path`, names
/// is; `None` if it names none that can be told.
pub fn point_list(path: &Path, config: &str) -> Option<PathBuf> {
    let (root, _) = toml::de::DeTable::parse_recoverable(config);
    let named = root.get_ref().iter();
    let named = named
        .filter(|(key, _)| key.get_ref() == "points")
        .find_map(|(_, value)| value.get_ref().as_str());
    named.map(|list| path.parent().unwrap_or(Path::new("")).join(list))
}

/// Reads the configuration file at `path` and the point list it names, without
/// judging what they hold.
pub fn read_texts(path: &Path) -> Result<Texts, Vec<Problem>> {
    let read = |file: &Path| {
        std::fs::read(file).map_err(|error| problem(file, format!("cannot be read: {error}")))
    };
    let config = String::from_utf8(read(path)?)
        .map_err(|_| problem(path, "is not valid UTF-8".to_owned()))?;
    let list = point_list(path, &config).map(|list| read(&list));
    match list.transpose() {
        Ok(points) => Ok(Texts { config, points }),
        // What else is wrong with the file is to be said too.
        Err(mut found) => {
            let texts = Texts {
                config,
                points: None,
            };
            if let Err(mut more) = judge(path, &texts, None, true, false) {
                more.retain(|one| one.file == path);
                found.splice(0..0, more);
            }
            Err(found)
        }
    }
}

/// Reads the configuration at `path` and the point list it names. Paths in it
/// are relative to its folder. Nothing is connected to.
pub fn load(path: &Path) -> Result<Config, Vec<Problem>> {
    judge(path, &read_texts(path)?, None, true, false)
}

/// Like [`load`], for a gateway that may not write next to its configuration:
/// what it writes (the MQTT buffer, captures, the certificate store of OPC UA)
/// is relative to `state` instead.
pub fn load_writing_to(path: &Path, state: &Path) -> Result<Config, Vec<Problem>> {
    judge(path, &read_texts(path)?, Some(state), true, false)
}

/// Like [`load`] or [`load_writing_to`], for texts that are not, or not yet,
/// in the files: `path` is where the TOML file is or would be.
pub fn load_texts(
    path: &Path,
    texts: &Texts,
    state: Option<&Path>,
) -> Result<Config, Vec<Problem>> {
    judge(path, texts, state, true, false)
}

/// Like [`load_texts`], for who may not read the gateway's keys and
/// certificates: a file it is not allowed to read is taken to be in order. The
/// gateway itself reads it when it checks or starts.
pub fn load_texts_unprivileged(path: &Path, texts: &Texts) -> Result<Config, Vec<Problem>> {
    judge(path, texts, None, true, true)
}

/// Like [`load`], but a point list need not be named: enough to reach a partner
/// before the gateway is configured.
pub fn load_profile(path: &Path) -> Result<Config, Vec<Problem>> {
    judge(path, &read_texts(path)?, None, false, false)
}

fn judge(
    path: &Path,
    texts: &Texts,
    state: Option<&Path>,
    points_needed: bool,
    unprivileged: bool,
) -> Result<Config, Vec<Problem>> {
    let mut problems = Problems::new(path);
    let folder = path.parent().unwrap_or(Path::new(""));
    let written = state.unwrap_or(folder);
    let file = partners::read(
        &texts.config,
        folder,
        written,
        unprivileged,
        points_needed,
        &mut problems,
    );
    let mut found = problems.found;

    let mut points = Vec::new();
    let mut remarks = Vec::new();
    if let Some(list) = &file.point_list {
        let path = folder.join(list);
        let mut problems = Problems::new(&path);
        let mut notes = Problems::new(&path);
        let partners = file.all_named.then_some(file.partner_names.as_slice());
        let names = &file.partner_names;
        // A list that could not be read has been said to be so already.
        if let Some(content) = &texts.points {
            points = points::read(content, partners, names, &mut problems, &mut notes);
        }
        found.append(&mut problems.found);
        remarks = notes.found;
    }

    if found.is_empty() {
        Ok(Config {
            partners: file.partners,
            points,
            state_change_limit: file.state_change_limit,
            opcua: file.opcua,
            mqtt: file.mqtt,
            metrics: file.metrics,
            capture: file.capture,
            clock: file.clock,
            remarks,
        })
    } else {
        Err(found)
    }
}
