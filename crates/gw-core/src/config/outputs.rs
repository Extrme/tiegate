//! The tables `[opcua]`, `[mqtt]`, `[metrics]`, `[capture]` and `[clock]`:
//! what the gateway publishes to, what operators look at and what it holds
//! itself against. Each may be left out.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::{NonZeroU16, NonZeroU32};
use std::path::PathBuf;
use std::time::Duration;

use super::partners::{Document, Table, connectable, pem};
use super::{Capture, Clock, Mqtt, OpcUa};

const OPC_UA_PORT: u16 = 4840;
const METRICS_PORT: u16 = 9464;
const NTP_PORT: u16 = 123;
const MQTT_PORT: i64 = 8883;
const BUFFER_MB: i64 = 512;

/// Where the users' certificates are; each has to be a file that is there.
fn users(document: &mut Document<'_, '_>, table: &mut Table<'_, '_>) -> Vec<PathBuf> {
    let Some(value) = table.take("users") else {
        document.missing(table, "users is missing: without one, nobody can log in");
        return Vec::new();
    };
    let listed = value.get_ref().as_array().filter(|list| !list.is_empty());
    let paths: Option<Vec<PathBuf>> = listed.and_then(|list| {
        list.iter()
            .map(|entry| Some(document.folder.join(entry.get_ref().as_str()?)))
            .collect()
    });
    let Some(paths) = paths else {
        document.wrong(table, value, "users is a list of certificate files");
        return Vec::new();
    };
    for path in &paths {
        let hidden = document.unprivileged
            && std::fs::metadata(path)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied);
        if !path.is_file() && !hidden {
            let message = format!("users: {} is not a file", path.display());
            document.wrong(table, value, &message);
        }
    }
    paths
}

pub(super) fn opcua(document: &mut Document<'_, '_>, top: &mut Table<'_, '_>) -> Option<OpcUa> {
    let value = top.take("opcua")?;
    let mut table = document.table(top, "opcua", value)?;
    let mut listen = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), OPC_UA_PORT);
    if let Some((value, text)) = document.string(&mut table, "listen") {
        match text.parse() {
            Ok(address) => listen = address,
            Err(_) => document.wrong(&table, value, "listen must be an IP address and a port"),
        }
    }
    let host = document.required(&mut table, "host").map(|(value, host)| {
        // The server takes a name or an IPv4 address.
        if host.contains(':') || host.contains(char::is_whitespace) {
            document.wrong(&table, value, "host is a name or an IPv4 address");
        }
        host.to_owned()
    });
    let pki = document.string(&mut table, "pki");
    let pki = pki.map_or("pki", |(_, path)| path);
    let pki = document.written.join(pki);
    let users = users(document, &mut table);
    document.finish(table);
    Some(OpcUa {
        listen,
        host: host?,
        pki,
        users,
    })
}

pub(super) fn metrics(
    document: &mut Document<'_, '_>,
    top: &mut Table<'_, '_>,
) -> Option<SocketAddr> {
    let value = top.take("metrics")?;
    let mut table = document.table(top, "metrics", value)?;
    // Only for this host unless said otherwise: nobody is asked who they are.
    let mut listen = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), METRICS_PORT);
    if let Some((value, text)) = document.string(&mut table, "listen") {
        match text.parse() {
            Ok(address) => listen = address,
            Err(_) => document.wrong(&table, value, "listen must be an IP address and a port"),
        }
    }
    document.finish(table);
    Some(listen)
}

pub(super) fn capture(document: &mut Document<'_, '_>, top: &mut Table<'_, '_>) -> Option<Capture> {
    let value = top.take("capture")?;
    let mut table = document.table(top, "capture", value)?;
    let directory = document.string(&mut table, "directory");
    let directory = directory.map_or("captures", |(_, path)| path);
    let directory = document.written.join(directory);
    let hours = document.number(&mut table, "keep_hours", 1..=8_760, 72);
    let kilobytes = document.number(&mut table, "buffer_kb", 64..=1_048_576, 4_096);
    let files = document.number(&mut table, "files", 1..=1_000, 20);
    let pause = document.number(&mut table, "pause_s", 0..=86_400, 600);
    document.finish(table);
    Some(Capture {
        directory,
        keep: Duration::from_secs(hours.unsigned_abs() * 3_600),
        buffer: usize::try_from(kilobytes.unsigned_abs() * 1024).ok()?,
        files: usize::try_from(files).ok()?,
        pause: Duration::from_secs(pause.unsigned_abs()),
    })
}

/// A server without a port is asked on that of NTP.
fn with_port(server: &str) -> String {
    if let Ok(address) = server.parse::<IpAddr>() {
        return SocketAddr::new(address, NTP_PORT).to_string();
    }
    let ported = server
        .rsplit_once(':')
        .is_some_and(|(_, port)| port.parse::<u16>().is_ok());
    match ported {
        true => server.to_owned(),
        false => format!("{server}:{NTP_PORT}"),
    }
}

pub(super) fn clock(document: &mut Document<'_, '_>, top: &mut Table<'_, '_>) -> Option<Clock> {
    let value = top.take("clock")?;
    let mut table = document.table(top, "clock", value)?;
    let server = document.required(&mut table, "ntp_server");
    let server = server.map(|(value, server)| {
        let asked = with_port(server);
        if !connectable(&asked) {
            document.wrong(
                &table,
                value,
                "ntp_server is a host, with a port or without",
            );
        }
        asked
    });
    let offset = document.number(&mut table, "max_offset_ms", 10..=3_600_000, 1_000);
    let every = document.number(&mut table, "poll_s", 1..=86_400, 64);
    document.finish(table);
    Some(Clock {
        server: server?,
        max_offset: Duration::from_millis(offset.unsigned_abs()),
        every: Duration::from_secs(every.unsigned_abs()),
    })
}

pub(super) fn mqtt(document: &mut Document<'_, '_>, top: &mut Table<'_, '_>) -> Option<Mqtt> {
    let value = top.take("mqtt")?;
    let mut table = document.table(top, "mqtt", value)?;
    let host = document.required(&mut table, "host");
    let host = host.map(|(_, host)| host.to_owned());
    let port = document.number(&mut table, "port", 1..=65535, MQTT_PORT);
    let client_id = document.string(&mut table, "client_id");
    let client_id = client_id.map_or("tiegate", |(_, id)| id).to_owned();
    let ca = pem(document, &mut table, "ca", "CERTIFICATE-----");
    let certificate = pem(document, &mut table, "certificate", "CERTIFICATE-----");
    let key = pem(document, &mut table, "key", "PRIVATE KEY-----");
    let buffer = document.string(&mut table, "buffer");
    let buffer = buffer.map_or("buffer.redb", |(_, path)| path);
    let buffer = document.written.join(buffer);
    let megabytes = document.number(&mut table, "buffer_limit_mb", 1..=1_000_000, BUFFER_MB);
    let rate = document.number(&mut table, "replay_per_second", 1..=1_000_000, 1_000);
    let unanswered = document.number(&mut table, "replay_unanswered", 1..=65535, 16);
    document.finish(table);
    let rate = u32::try_from(rate).ok().and_then(NonZeroU32::new);
    let unanswered = u16::try_from(unanswered).ok().and_then(NonZeroU16::new);
    Some(Mqtt {
        host: host?,
        port: u16::try_from(port).ok()?,
        client_id,
        ca: ca?,
        certificate: certificate?,
        key: key?,
        buffer,
        buffer_limit: megabytes.unsigned_abs() * 1024 * 1024,
        replay_per_second: rate?,
        replay_unanswered: unanswered?,
    })
}
