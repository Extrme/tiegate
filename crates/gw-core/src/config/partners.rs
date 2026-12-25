//! The TOML file. It is walked through by hand, so that one mistake does not
//! hide the next one.
//!
//! Values are not repeated in messages: someone may have written a secret
//! where it does not belong.

use std::io::ErrorKind;
use std::net::SocketAddr;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tase2_ber::Oid;
use tase2_client::data_sets::Prefix;
use tase2_client::point::Layout;
use tase2_client::transfer_sets::ReportSettings;
use tase2_osi::association::OsiAddress;
use toml::Spanned;
use toml::de::{DeTable, DeValue};

use super::{
    Capture, Clock, Endpoint, Mqtt, OpcUa, Partner, PartnerLimits, Problems, STATE_CHANGE_LIMIT,
    Security, Tase2Version, outputs,
};

/// Longer than any certificate chain, key or revocation list is taken to be.
const LONGEST_FILE: u64 = 16 * 1024 * 1024;

/// What the file says, as far as it could be read.
#[derive(Default)]
pub(super) struct File {
    pub partners: Vec<Partner>,
    /// Every partner named, also those with mistakes.
    pub partner_names: Vec<String>,
    /// Whether that is all of them: without it, a point cannot be said to name
    /// no partner.
    pub all_named: bool,
    pub point_list: Option<PathBuf>,
    pub state_change_limit: usize,
    pub opcua: Option<OpcUa>,
    pub mqtt: Option<Mqtt>,
    pub metrics: Option<SocketAddr>,
    pub capture: Option<Capture>,
    pub clock: Option<Clock>,
}

pub(super) struct Document<'t, 'p> {
    text: &'t str,
    pub(super) folder: &'t Path,
    /// What the gateway writes is relative to this.
    pub(super) written: &'t Path,
    /// A file that may not be read is taken to be as it should be.
    pub(super) unprivileged: bool,
    problems: &'p mut Problems,
}

/// The keys of one table, to be taken one by one. What is left over at the end
/// is unknown, such as a misspelled key.
pub(super) struct Table<'a, 'i> {
    entries: &'a DeTable<'i>,
    taken: Vec<&'static str>,
    /// Where the table starts, for what is missing in it.
    line: u64,
    /// Put in front of messages, such as `partner north: `.
    context: String,
}

type Value<'a, 'i> = &'a Spanned<DeValue<'i>>;

impl<'a, 'i> Table<'a, 'i> {
    pub(super) fn take(&mut self, key: &'static str) -> Option<Value<'a, 'i>> {
        self.taken.push(key);
        self.entries
            .iter()
            .find(|(name, _)| name.get_ref() == key)
            .map(|(_, value)| value)
    }
}

impl<'t> Document<'t, '_> {
    fn line(&self, span: Range<usize>) -> u64 {
        let before = self.text.get(..span.start).unwrap_or(self.text);
        before.bytes().filter(|&byte| byte == b'\n').count() as u64 + 1
    }

    pub(super) fn wrong(&mut self, table: &Table<'_, '_>, value: Value<'_, '_>, message: &str) {
        let line = self.line(value.span());
        self.problems
            .add(Some(line), format!("{}{message}", table.context));
    }

    pub(super) fn missing(&mut self, table: &Table<'_, '_>, message: &str) {
        self.problems
            .add(Some(table.line), format!("{}{message}", table.context));
    }

    pub(super) fn finish(&mut self, table: Table<'_, '_>) {
        for (name, _) in table.entries {
            if !table.taken.iter().any(|taken| name.get_ref() == taken) {
                let line = self.line(name.span());
                let message = format!("{}unknown key {}", table.context, name.get_ref());
                self.problems.add(Some(line), message);
            }
        }
    }

    pub(super) fn table<'a, 'i>(
        &mut self,
        parent: &Table<'a, 'i>,
        key: &str,
        value: Value<'a, 'i>,
    ) -> Option<Table<'a, 'i>> {
        let DeValue::Table(entries) = value.get_ref() else {
            self.wrong(parent, value, &format!("{key} must be a table"));
            return None;
        };
        Some(Table {
            entries,
            taken: Vec::new(),
            line: self.line(value.span()),
            context: format!("{}{key}: ", parent.context),
        })
    }

    pub(super) fn string<'a, 'i>(
        &mut self,
        table: &mut Table<'a, 'i>,
        key: &'static str,
    ) -> Option<(Value<'a, 'i>, &'a str)> {
        let value = table.take(key)?;
        match value.get_ref().as_str() {
            Some(text) => Some((value, text)),
            None => {
                self.wrong(table, value, &format!("{key} must be a string"));
                None
            }
        }
    }

    /// A string that has to be there and say something.
    pub(super) fn required<'a, 'i>(
        &mut self,
        table: &mut Table<'a, 'i>,
        key: &'static str,
    ) -> Option<(Value<'a, 'i>, &'a str)> {
        let present = table.take(key).is_some();
        if !present {
            self.missing(table, &format!("{key} is missing"));
            return None;
        }
        let (value, text) = self.string(table, key)?;
        if text.is_empty() {
            self.wrong(table, value, &format!("{key} is empty"));
            return None;
        }
        Some((value, text))
    }

    /// A whole number within `range`, or `default` if the key is not there.
    pub(super) fn number(
        &mut self,
        table: &mut Table<'_, '_>,
        key: &'static str,
        range: std::ops::RangeInclusive<i64>,
        default: i64,
    ) -> i64 {
        let Some(value) = table.take(key) else {
            return default;
        };
        let number = value
            .get_ref()
            .as_integer()
            .and_then(|n| i64::from_str_radix(n.as_str(), n.radix()).ok())
            .filter(|number| range.contains(number));
        number.unwrap_or_else(|| {
            let (low, high) = (range.start(), range.end());
            let message = format!("{key} must be a whole number from {low} to {high}");
            self.wrong(table, value, &message);
            default
        })
    }
}

pub(super) fn read(
    text: &str,
    folder: &Path,
    written: &Path,
    unprivileged: bool,
    points_needed: bool,
    problems: &mut Problems,
) -> File {
    let (root, errors) = DeTable::parse_recoverable(text);
    let mut document = Document {
        text,
        folder,
        written,
        unprivileged,
        problems,
    };
    let mut file = File::default();
    if !errors.is_empty() {
        // What was read of a damaged file cannot be judged.
        for error in errors {
            let line = error.span().map(|span| document.line(span));
            document.problems.add(line, error.message());
        }
        return file;
    }

    let mut top = Table {
        entries: root.get_ref(),
        taken: Vec::new(),
        line: 1,
        context: String::new(),
    };
    let points = match points_needed {
        true => document.required(&mut top, "points"),
        false => document.string(&mut top, "points"),
    };
    file.point_list = points.map(|(_, path)| PathBuf::from(path));
    file.state_change_limit = queues(&mut document, &mut top);
    file.opcua = outputs::opcua(&mut document, &mut top);
    file.mqtt = outputs::mqtt(&mut document, &mut top);
    file.metrics = outputs::metrics(&mut document, &mut top);
    file.capture = outputs::capture(&mut document, &mut top);
    file.clock = outputs::clock(&mut document, &mut top);

    match top.take("partner") {
        None => document.missing(&top, "there is no [[partner]]"),
        Some(value) => match value.get_ref() {
            DeValue::Array(entries) if !entries.is_empty() => {
                for entry in entries {
                    let Some(table) = document.table(&top, "partner", entry) else {
                        continue;
                    };
                    let names = &mut file.partner_names;
                    if let Some(partner) = partner(&mut document, table, names, &file.partners) {
                        file.partners.push(partner);
                    }
                }
                file.all_named = file.partner_names.len() == entries.len();
            }
            _ => document.wrong(&top, value, "partners are written as [[partner]]"),
        },
    }
    document.finish(top);
    file
}

/// The limit of the queues of the outputs.
fn queues(document: &mut Document<'_, '_>, top: &mut Table<'_, '_>) -> usize {
    let mut limit = STATE_CHANGE_LIMIT;
    if let Some(value) = top.take("queues")
        && let Some(mut table) = document.table(top, "queues", value)
    {
        let default = i64::try_from(limit).unwrap_or(i64::MAX);
        let set = document.number(&mut table, "state_changes", 0..=10_000_000, default);
        limit = usize::try_from(set).unwrap_or(limit);
        document.finish(table);
    }
    limit
}

fn partner(
    document: &mut Document<'_, '_>,
    mut table: Table<'_, '_>,
    names: &mut Vec<String>,
    others: &[Partner],
) -> Option<Partner> {
    let before = document.problems.found.len();

    let name = match document.required(&mut table, "name") {
        Some((value, name)) => {
            let plain = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
            if !name.chars().all(plain) {
                document.wrong(&table, value, "name may hold letters, digits, _ and - only");
            } else if names.iter().any(|other| other == name) {
                document.wrong(&table, value, "name is used by another partner");
            }
            table.context = format!("partner {name}: ");
            names.push(name.to_owned());
            name.to_owned()
        }
        None => String::new(),
    };

    let version =
        document
            .required(&mut table, "tase2_version")
            .and_then(|(value, text)| match text {
                "1996-08" => Some(Tase2Version::V1996_08),
                "2000-08" => Some(Tase2Version::V2000_08),
                _ => {
                    document.wrong(&table, value, "tase2_version is 1996-08 or 2000-08");
                    None
                }
            });
    // A wrong ID locks the connection, so a slip of the keys is caught here.
    let bilateral_table_id = document
        .required(&mut table, "bilateral_table_id")
        .and_then(|(value, id)| {
            let printable = id.bytes().all(|b| (0x20..0x7f).contains(&b));
            if printable && id.trim() == id {
                Some(id.to_owned())
            } else {
                let message = "bilateral_table_id is printable ASCII \
                                   without spaces around it";
                document.wrong(&table, value, message);
                None
            }
        });
    let domain = document
        .required(&mut table, "domain")
        .and_then(|(value, domain)| {
            let visible = domain.len() <= 255 && domain.bytes().all(|b| (0x21..0x7f).contains(&b));
            if visible {
                Some(domain.to_owned())
            } else {
                let message = "domain is up to 255 printable ASCII characters \
                               without spaces";
                document.wrong(&table, value, message);
                None
            }
        });
    let data_set_prefix = match document.string(&mut table, "data_set_prefix") {
        Some((value, text)) => Prefix::new(text).unwrap_or_else(|| {
            let message = "data_set_prefix is 3 to 16 letters, digits and _, \
                           beginning with a letter and ending in _";
            document.wrong(&table, value, message);
            Prefix::default()
        }),
        None => Prefix::default(),
    };
    let endpoint = endpoint(document, &mut table);
    let local = address(document, &mut table, "local");
    let remote = address(document, &mut table, "remote");
    let security = security(document, &mut table);
    // A caller has no host we could compare its certificate with.
    let nameless = matches!(
        security,
        Some(Security::Tls {
            partner_name: None,
            ..
        })
    );
    if nameless && matches!(endpoint, Some(Endpoint::Listen(_))) {
        let message = "a partner that calls needs partner_name in [partner.tls], \
                       the name its certificate carries";
        document.missing(&table, message);
    }
    let limits = limits(document, &mut table);
    // Two entries for one server with one prefix would remove each other's data
    // sets.
    let shares = |other: &Partner| {
        Some(&other.endpoint) == endpoint.as_ref()
            && other.remote == remote
            && Some(&other.domain) == domain.as_ref()
            && other.data_set_prefix == data_set_prefix
    };
    if let Some(other) = others.iter().find(|other| shares(other)) {
        let message = format!(
            "partner {} reaches the same server and domain; one of the two needs \
             its own data_set_prefix",
            other.name
        );
        document.missing(&table, &message);
    }
    let reports = reports(document, &mut table);
    let layout = Layout {
        discrete_time_first: table.take("discrete_time_first").is_some_and(|value| {
            let switch = value.get_ref().as_bool();
            if switch.is_none() {
                document.wrong(&table, value, "discrete_time_first must be true or false");
            }
            switch == Some(true)
        }),
    };
    document.finish(table);

    let partner = Partner {
        name,
        version: version?,
        bilateral_table_id: bilateral_table_id?,
        domain: domain?,
        data_set_prefix,
        endpoint: endpoint?,
        local,
        remote,
        security: security?,
        limits,
        reports,
        layout,
    };
    (document.problems.found.len() == before).then_some(partner)
}

/// Whether `text` is an address, or a host name with a port, that one can
/// connect to.
pub(super) fn connectable(text: &str) -> bool {
    if let Ok(address) = text.parse::<SocketAddr>() {
        return address.port() > 0;
    }
    text.rsplit_once(':').is_some_and(|(host, port)| {
        let in_name = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_');
        !host.is_empty()
            && host.bytes().all(in_name)
            && port.bytes().all(|b| b.is_ascii_digit())
            && port.parse::<u16>().is_ok_and(|port| port > 0)
    })
}

fn endpoint(document: &mut Document<'_, '_>, table: &mut Table<'_, '_>) -> Option<Endpoint> {
    let given = [table.take("connect"), table.take("listen")];
    if given.iter().flatten().count() != 1 {
        document.missing(table, "exactly one of connect and listen is needed");
        return None;
    }
    if let Some((value, text)) = document.string(table, "connect") {
        if !connectable(text) {
            document.wrong(table, value, "connect must be host:port");
            return None;
        }
        return Some(Endpoint::Connect(text.to_owned()));
    }
    let (value, text) = document.string(table, "listen")?;
    let address = text.parse::<SocketAddr>().ok().filter(|a| a.port() > 0);
    if address.is_none() {
        document.wrong(table, value, "listen must be an IP address and a port");
    }
    address.map(Endpoint::Listen)
}

/// Selectors are written in hex.
fn hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2)
        || text.len() > 32
        || !text.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
        .collect()
}

fn address(
    document: &mut Document<'_, '_>,
    partner: &mut Table<'_, '_>,
    key: &'static str,
) -> OsiAddress {
    let mut address = OsiAddress::default();
    let Some(value) = partner.take(key) else {
        return address;
    };
    let Some(mut table) = document.table(partner, key, value) else {
        return address;
    };
    for (key, selector) in [
        ("t_selector", &mut address.t_selector),
        ("s_selector", &mut address.s_selector),
        ("p_selector", &mut address.p_selector),
    ] {
        if let Some((value, text)) = document.string(&mut table, key) {
            match hex(text) {
                Some(bytes) => *selector = bytes,
                None => {
                    let message = format!("{key} must be up to 16 bytes in hex, such as 0001");
                    document.wrong(&table, value, &message);
                }
            }
        }
    }
    if let Some((value, text)) = document.string(&mut table, "ap_title") {
        match text.parse::<Oid>() {
            Ok(oid) => address.ap_title = Some(oid),
            Err(_) => {
                document.wrong(&table, value, "ap_title must be an object identifier");
            }
        }
    }
    if table.take("ae_qualifier").is_some() {
        let qualifier = document.number(&mut table, "ae_qualifier", 0..=i64::from(i32::MAX), 0);
        address.ae_qualifier = Some(qualifier);
    }
    document.finish(table);
    address
}

fn security(document: &mut Document<'_, '_>, partner: &mut Table<'_, '_>) -> Option<Security> {
    let plain = partner.take("insecure_without_tls").map(|value| {
        let switch = value.get_ref().as_bool();
        if switch.is_none() {
            document.wrong(partner, value, "insecure_without_tls must be true or false");
        }
        switch == Some(true)
    });
    let plain = plain.unwrap_or(false);
    let Some(value) = partner.take("tls") else {
        if !plain {
            let message = "[partner.tls] is missing; without TLS, \
                           insecure_without_tls = true has to say so";
            document.missing(partner, message);
        }
        return plain.then_some(Security::Plain);
    };
    if plain {
        let message = "both TLS and insecure_without_tls are set";
        document.wrong(partner, value, message);
    }
    // The files are checked either way, so that nothing waits for a next run.
    let mut table = document.table(partner, "tls", value)?;
    let certificate = pem(document, &mut table, "certificate", "CERTIFICATE-----");
    let key = pem(document, &mut table, "key", "PRIVATE KEY-----");
    let ca = pem(document, &mut table, "ca", "CERTIFICATE-----");
    let crl = table
        .take("crl")
        .is_some()
        .then(|| pem(document, &mut table, "crl", "X509 CRL-----"));
    let partner_name = document
        .string(&mut table, "partner_name")
        .and_then(|(value, name)| {
            let usable = !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_graphic());
            if !usable {
                document.wrong(&table, value, "partner_name is a host name or address");
            }
            usable.then(|| name.to_owned())
        });
    let days = document.number(&mut table, "expiry_warning_days", 1..=3650, 30);
    let reload = document.number(&mut table, "reload_s", 1..=86_400, 30);
    document.finish(table);
    Some(Security::Tls {
        certificate: certificate?,
        key: key?,
        ca: ca?,
        crl: match crl {
            Some(path) => Some(path?),
            None => None,
        },
        partner_name,
        warn_before: Duration::from_secs(days.unsigned_abs() * 24 * 60 * 60),
        reload_every: Duration::from_secs(reload.unsigned_abs()),
    })
}

/// The path of a PEM file that is there and holds what it should.
pub(super) fn pem(
    document: &mut Document<'_, '_>,
    table: &mut Table<'_, '_>,
    key: &'static str,
    marker: &str,
) -> Option<PathBuf> {
    let (value, text) = document.required(table, key)?;
    if text.contains("-----BEGIN") {
        let message = format!("{key} must be the path of a file, not its content");
        document.wrong(table, value, &message);
        return None;
    }
    let path = document.folder.join(text);
    // What stands for the private key may be a key or a password written there
    // by mistake, so it is not repeated.
    let named = if key == "key" {
        "the file".to_owned()
    } else {
        path.display().to_string()
    };
    let problem = match read_file(&path) {
        Ok(content) => {
            let content = String::from_utf8_lossy(&content);
            let begins = content
                .lines()
                .any(|line| line.starts_with("-----BEGIN ") && line.trim_end().ends_with(marker));
            if !begins {
                "is no PEM file of that kind".to_owned()
            } else if key == "key" && content.contains("ENCRYPTED") {
                "holds an encrypted key, which is not supported".to_owned()
            } else {
                return Some(path);
            }
        }
        Err(error) if document.unprivileged && error.kind() == ErrorKind::PermissionDenied => {
            return Some(path);
        }
        Err(error) => format!("cannot be read: {error}"),
    };
    document.wrong(table, value, &format!("{key}: {named} {problem}"));
    None
}

/// The content of a file that is named as a certificate or key. Only of a
/// file, and of one that is not too long to be such a thing: a pipe would be
/// waited for, also by the running gateway that is asked about these texts.
fn read_file(path: &Path) -> std::io::Result<Vec<u8>> {
    let found = std::fs::metadata(path)?;
    if !found.is_file() || found.len() > LONGEST_FILE {
        return Err(std::io::Error::other("it is not a file, or too long"));
    }
    std::fs::read(path)
}

fn limits(document: &mut Document<'_, '_>, partner: &mut Table<'_, '_>) -> PartnerLimits {
    let mut limits = PartnerLimits::default();
    let Some(value) = partner.take("limits") else {
        return limits;
    };
    let Some(mut table) = document.table(partner, "limits", value) else {
        return limits;
    };
    for (key, limit) in [
        ("connect_timeout_s", &mut limits.connect_timeout),
        ("setup_timeout_s", &mut limits.setup_timeout),
        ("request_timeout_s", &mut limits.request_timeout),
        ("keepalive_s", &mut limits.keepalive),
        ("backoff_first_s", &mut limits.backoff_first),
        ("backoff_longest_s", &mut limits.backoff_longest),
        ("time_tolerance_s", &mut limits.time_tolerance),
    ] {
        let default = i64::try_from(limit.as_secs()).unwrap_or(1);
        let seconds = document.number(&mut table, key, 1..=3600, default);
        *limit = Duration::from_secs(seconds.unsigned_abs());
    }
    let size = document.number(&mut table, "max_message", 1024..=65536, 65536);
    limits.max_message = usize::try_from(size).unwrap_or(limits.max_message);
    let open = document.number(&mut table, "max_outstanding", 1..=100, 5);
    limits.max_outstanding = u16::try_from(open).unwrap_or(limits.max_outstanding);
    if limits.backoff_first > limits.backoff_longest {
        let message = "backoff_first_s is longer than backoff_longest_s";
        document.wrong(&table, value, message);
    }
    document.finish(table);
    limits
}

fn reports(document: &mut Document<'_, '_>, partner: &mut Table<'_, '_>) -> ReportSettings {
    let mut reports = ReportSettings::default();
    let Some(value) = partner.take("reports") else {
        return reports;
    };
    let Some(mut table) = document.table(partner, "reports", value) else {
        return reports;
    };
    for (key, lowest, time) in [
        ("interval_s", 0, &mut reports.interval),
        ("time_limit_s", 1, &mut reports.time_limit),
        ("buffer_time_s", 0, &mut reports.buffer_time),
        ("integrity_s", 0, &mut reports.integrity),
    ] {
        let default = i64::try_from(time.as_secs()).unwrap_or(1);
        let seconds = document.number(&mut table, key, lowest..=86_400, default);
        *time = Duration::from_secs(seconds.unsigned_abs());
    }
    document.finish(table);
    reports
}
