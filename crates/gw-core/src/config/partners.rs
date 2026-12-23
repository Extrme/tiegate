//! The TOML file. It is walked through by hand, so that one mistake does not
//! hide the next one.
//!
//! Values are not repeated in messages: someone may have written a secret
//! where it does not belong.

use std::net::SocketAddr;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tase2_ber::Oid;
use tase2_osi::association::OsiAddress;
use toml::Spanned;
use toml::de::{DeTable, DeValue};

use super::{Endpoint, Partner, PartnerLimits, Problems, Security, Tase2Version};

/// What the file says, as far as it could be read.
#[derive(Default)]
pub(super) struct File {
    pub partners: Vec<Partner>,
    /// Every partner named, also those with mistakes.
    pub partner_names: Vec<String>,
    pub point_list: Option<PathBuf>,
}

struct Document<'t, 'p> {
    text: &'t str,
    folder: &'t Path,
    problems: &'p mut Problems,
}

/// The keys of one table, to be taken one by one. What is left over at the end
/// is unknown, such as a misspelled key.
struct Table<'a, 'i> {
    entries: &'a DeTable<'i>,
    taken: Vec<&'static str>,
    /// Where the table starts, for what is missing in it.
    line: u64,
    /// Put in front of messages, such as `partner north: `.
    context: String,
}

type Value<'a, 'i> = &'a Spanned<DeValue<'i>>;

impl<'a, 'i> Table<'a, 'i> {
    fn take(&mut self, key: &'static str) -> Option<Value<'a, 'i>> {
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

    fn wrong(&mut self, table: &Table<'_, '_>, value: Value<'_, '_>, message: &str) {
        let line = self.line(value.span());
        self.problems
            .add(Some(line), format!("{}{message}", table.context));
    }

    fn missing(&mut self, table: &Table<'_, '_>, message: &str) {
        self.problems
            .add(Some(table.line), format!("{}{message}", table.context));
    }

    fn finish(&mut self, table: Table<'_, '_>) {
        for (name, _) in table.entries {
            if !table.taken.iter().any(|taken| name.get_ref() == taken) {
                let line = self.line(name.span());
                let message = format!("{}unknown key {}", table.context, name.get_ref());
                self.problems.add(Some(line), message);
            }
        }
    }

    fn table<'a, 'i>(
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

    fn string<'a, 'i>(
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
    fn required<'a, 'i>(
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
    fn number(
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

pub(super) fn read(text: &str, folder: &Path, problems: &mut Problems) -> File {
    let (root, errors) = DeTable::parse_recoverable(text);
    let mut document = Document {
        text,
        folder,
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
    file.point_list = document
        .required(&mut top, "points")
        .map(|(_, path)| PathBuf::from(path));

    match top.take("partner") {
        None => document.missing(&top, "there is no [[partner]]"),
        Some(value) => match value.get_ref() {
            DeValue::Array(entries) if !entries.is_empty() => {
                for entry in entries {
                    let Some(table) = document.table(&top, "partner", entry) else {
                        continue;
                    };
                    if let Some(partner) = partner(&mut document, table, &mut file.partner_names) {
                        file.partners.push(partner);
                    }
                }
            }
            _ => document.wrong(&top, value, "partners are written as [[partner]]"),
        },
    }
    document.finish(top);
    file
}

fn partner(
    document: &mut Document<'_, '_>,
    mut table: Table<'_, '_>,
    names: &mut Vec<String>,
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
    let bilateral_table_id = document
        .required(&mut table, "bilateral_table_id")
        .map(|(_, id)| id.to_owned());
    let endpoint = endpoint(document, &mut table);
    let local = address(document, &mut table, "local");
    let remote = address(document, &mut table, "remote");
    let security = security(document, &mut table);
    let limits = limits(document, &mut table);
    document.finish(table);

    let partner = Partner {
        name,
        version: version?,
        bilateral_table_id: bilateral_table_id?,
        endpoint: endpoint?,
        local,
        remote,
        security: security?,
        limits,
    };
    (document.problems.found.len() == before).then_some(partner)
}

fn endpoint(document: &mut Document<'_, '_>, table: &mut Table<'_, '_>) -> Option<Endpoint> {
    let connect = document.string(table, "connect");
    let listen = document.string(table, "listen");
    match (connect, listen) {
        (Some((value, text)), None) => {
            let port = text.rsplit_once(':').and_then(|(host, port)| {
                let port: u16 = port.parse().ok()?;
                (!host.is_empty() && !host.contains(char::is_whitespace) && port > 0)
                    .then_some(port)
            });
            if port.is_none() {
                document.wrong(table, value, "connect must be host:port");
            }
            port.map(|_| Endpoint::Connect(text.to_owned()))
        }
        (None, Some((value, text))) => {
            let address: Option<SocketAddr> = text.parse().ok();
            if address.is_none() {
                document.wrong(table, value, "listen must be an IP address and a port");
            }
            address.map(Endpoint::Listen)
        }
        _ => {
            document.missing(table, "exactly one of connect and listen is needed");
            None
        }
    }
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
    match (partner.take("tls"), plain.unwrap_or(false)) {
        (None, true) => Some(Security::Plain),
        (None, false) => {
            let message = "[partner.tls] is missing; without TLS, \
                           insecure_without_tls = true has to say so";
            document.missing(partner, message);
            None
        }
        (Some(value), true) => {
            let message = "both TLS and insecure_without_tls are set";
            document.wrong(partner, value, message);
            None
        }
        (Some(value), false) => {
            let mut table = document.table(partner, "tls", value)?;
            let certificate = pem(document, &mut table, "certificate", "CERTIFICATE-----");
            let key = pem(document, &mut table, "key", "PRIVATE KEY-----");
            let ca = pem(document, &mut table, "ca", "CERTIFICATE-----");
            document.finish(table);
            Some(Security::Tls {
                certificate: certificate?,
                key: key?,
                ca: ca?,
            })
        }
    }
}

/// The path of a PEM file that is there and holds what it should.
fn pem(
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
    match std::fs::read(&path) {
        Ok(content) if String::from_utf8_lossy(&content).contains(marker) => Some(path),
        Ok(_) => {
            let message = format!("{key}: {} is no PEM file of that kind", path.display());
            document.wrong(table, value, &message);
            None
        }
        Err(error) => {
            let message = format!("{key}: {} cannot be read: {error}", path.display());
            document.wrong(table, value, &message);
            None
        }
    }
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
