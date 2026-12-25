//! What operators can watch without reading the log: `GET /metrics`, in the
//! text form Prometheus reads. A caller is not asked who they are, so this is
//! served to this host only unless the configuration says otherwise. It names
//! partners and says how they stand, never a point or a value.

use std::convert::Infallible;
use std::fmt::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use gw_core::clock::Own;
use gw_core::image::ProcessImage;
use gw_core::status::{ConnectionState, PartnerStatus};
use gw_mqtt::{Buffer, Discarded};
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::header::{ALLOW, CONTENT_TYPE};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tase2_client::tls::{Dated, Tls, ends};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, watch};
use tokio::time::{sleep, timeout};

/// How many may ask at the same time, how long one may take, and how long the
/// page waits for what is on disk.
const CALLERS: usize = 8;
const PATIENCE: Duration = Duration::from_secs(10);
const DISK_PATIENCE: Duration = Duration::from_secs(2);

const STATES: [ConnectionState; 7] = [
    ConnectionState::Disconnected,
    ConnectionState::Connecting,
    ConnectionState::CheckingTable,
    ConnectionState::TransferSets,
    ConnectionState::Sync,
    ConnectionState::Active,
    ConnectionState::Locked,
];

/// What there is to know of one partner.
pub(crate) struct Partner {
    pub(crate) status: PartnerStatus,
    pub(crate) tls: Option<Tls>,
    /// Messages the broker has refused, where there is one.
    pub(crate) refused: Option<Arc<AtomicU64>>,
}

/// A certificate of an output, and the file it is in.
pub(crate) struct Certificate {
    pub(crate) output: &'static str,
    /// `own` or `authority`.
    pub(crate) of: &'static str,
    pub(crate) file: PathBuf,
}

/// Where the figures come from.
pub(crate) struct Sources {
    pub(crate) partners: Vec<Partner>,
    pub(crate) image: Arc<ProcessImage>,
    pub(crate) buffer: Option<Arc<Buffer>>,
    /// The outputs there are, by the names they follow the image with.
    pub(crate) outputs: Vec<&'static str>,
    pub(crate) certificates: Vec<Certificate>,
    /// What is known of our own clock, where it is checked.
    pub(crate) clock: Option<watch::Receiver<Own>>,
    pub(crate) reloads: Arc<Reloads>,
}

/// What has come of the requests to take another configuration.
#[derive(Default)]
pub(crate) struct Reloads {
    applied: AtomicU64,
    refused: AtomicU64,
    failed: AtomicU64,
    /// The last one that could have been applied was not.
    failing: AtomicBool,
}

impl Reloads {
    pub(crate) fn applied(&self) {
        self.applied.fetch_add(1, Ordering::Relaxed);
        self.failing.store(false, Ordering::Relaxed);
    }

    /// Nothing differs from what runs: whatever failed is not asked for any
    /// more.
    pub(crate) fn settled(&self) {
        self.failing.store(false, Ordering::Relaxed);
    }

    pub(crate) fn refused(&self) {
        self.refused.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn failed(&self) {
        self.failed.fetch_add(1, Ordering::Relaxed);
        self.failing.store(true, Ordering::Relaxed);
    }
}

/// What has to be read from disk, which may take as long as a disk takes.
#[derive(Default)]
struct Disk {
    /// Per partner, in their order: what waits, and what has been given up.
    buffer: Vec<Option<(u64, Discarded)>>,
    /// Per certificate of an output, when it ends.
    certificates: Vec<Option<SystemTime>>,
}

fn disk(sources: &Sources) -> Disk {
    let buffer = sources.buffer.iter().flat_map(|buffer| {
        sources.partners.iter().map(|partner| {
            let name = partner.status.partner();
            let read = buffer
                .used(name)
                .and_then(|bytes| Ok((bytes, buffer.discarded(name)?)));
            read.ok()
        })
    });
    let certificates = sources.certificates.iter().map(|each| ends(&each.file));
    Disk {
        buffer: buffer.collect(),
        certificates: certificates.collect(),
    }
}

/// One family of figures, written in the order Prometheus wants them.
struct Family {
    text: String,
    name: &'static str,
}

impl Family {
    fn new(name: &'static str, kind: &str, help: &str) -> Self {
        let text = format!("# HELP {name} {help}\n# TYPE {name} {kind}\n");
        Self { text, name }
    }

    fn add(&mut self, labels: &[(&str, &str)], value: impl std::fmt::Display) {
        self.text.push_str(self.name);
        for (place, (label, value)) in labels.iter().enumerate() {
            let mark = if place == 0 { '{' } else { ',' };
            let value = value
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n");
            // Writing into a string cannot fail.
            let _ = write!(self.text, "{mark}{label}=\"{value}\"");
        }
        if !labels.is_empty() {
            self.text.push('}');
        }
        let _ = writeln!(self.text, " {value}");
    }
}

/// Seconds from now until `then`; negative once it has passed.
fn seconds_until(then: SystemTime) -> i64 {
    let now = SystemTime::now();
    let seconds = |span: Duration| i64::try_from(span.as_secs()).unwrap_or(i64::MAX);
    match then.duration_since(now) {
        Ok(left) => seconds(left),
        Err(past) => -seconds(past.duration()),
    }
}

fn kind(of: Dated) -> &'static str {
    match of {
        Dated::OurCertificate => "own",
        Dated::AuthorityCertificate => "authority",
        Dated::PartnerCertificate => "partner",
        Dated::RevocationList => "revocation_list",
    }
}

/// The figures of the connections.
fn connections(sources: &Sources) -> [Family; 6] {
    let mut state = Family::new(
        "tiegate_partner_state",
        "gauge",
        "1 for the state the connection is in",
    );
    let mut age_of = Family::new(
        "tiegate_partner_last_report_age_seconds",
        "gauge",
        "Since the last report arrived",
    );
    let mut reports = Family::new("tiegate_partner_reports_total", "counter", "Reports taken");
    let mut failed = Family::new(
        "tiegate_partner_failed_connects_total",
        "counter",
        "Attempts that did not get as far as ACTIVE",
    );
    let mut lost = Family::new(
        "tiegate_partner_lost_connections_total",
        "counter",
        "Ends of an active connection",
    );
    let mut bad = Family::new(
        "tiegate_partner_bad_messages_total",
        "counter",
        "Messages of the partner that could not be taken",
    );
    for partner in &sources.partners {
        let name = partner.status.partner();
        let status = partner.status.get();
        for each in STATES {
            let labels = [("partner", name), ("state", each.name())];
            state.add(&labels, u8::from(status.state == each));
        }
        let labels = [("partner", name)];
        if let Some(then) = status.last_report {
            let age = SystemTime::now().duration_since(then);
            age_of.add(&labels, age.unwrap_or_default().as_secs_f64());
        }
        reports.add(&labels, status.reports);
        failed.add(&labels, status.errors.failed_connects);
        lost.add(&labels, status.errors.lost_connections);
        bad.add(&labels, status.errors.bad_messages);
    }
    [state, age_of, reports, failed, lost, bad]
}

/// What overload has done, for every partner and output, also where nothing.
fn merged(sources: &Sources) -> [Family; 2] {
    let mut replaced = Family::new(
        "tiegate_replaced_values_total",
        "counter",
        "Values overtaken by newer ones before an output took them",
    );
    let mut lost = Family::new(
        "tiegate_lost_state_changes_total",
        "counter",
        "State changes an output will never get: an alarm",
    );
    let merged = sources.image.merged();
    for partner in &sources.partners {
        let name = partner.status.partner();
        for output in &sources.outputs {
            let found = merged
                .iter()
                .find(|each| each.partner == name && each.output == *output);
            let labels = [("partner", name), ("output", *output)];
            replaced.add(&labels, found.map_or(0, |each| each.replaced));
            lost.add(&labels, found.map_or(0, |each| each.lost));
        }
    }
    [replaced, lost]
}

/// The figures of the MQTT buffer, with what could be read of the disk.
fn buffer(sources: &Sources, disk: Option<&Disk>) -> [Family; 6] {
    let mut usable = Family::new(
        "tiegate_mqtt_buffer_usable",
        "gauge",
        "0 while the buffer cannot be read or written",
    );
    let mut errors = Family::new(
        "tiegate_mqtt_buffer_errors_total",
        "counter",
        "Accesses to the buffer that have failed",
    );
    let mut used = Family::new(
        "tiegate_mqtt_buffer_bytes",
        "gauge",
        "What waits for the broker",
    );
    let mut limit = Family::new(
        "tiegate_mqtt_buffer_limit_bytes",
        "gauge",
        "The most that may wait",
    );
    let mut discarded = Family::new(
        "tiegate_mqtt_discarded_total",
        "counter",
        "Records given up to stay within the limit, since the buffer was made",
    );
    let mut refused = Family::new(
        "tiegate_mqtt_refused_total",
        "counter",
        "Messages the broker has refused",
    );
    if let Some(buffer) = &sources.buffer {
        errors.add(&[], buffer.errors());
        for (place, partner) in sources.partners.iter().enumerate() {
            let name = partner.status.partner();
            let labels = [("partner", name)];
            let read = disk.and_then(|disk| *disk.buffer.get(place)?);
            usable.add(&labels, u8::from(read.is_some() && buffer.writable()));
            limit.add(&labels, buffer.limit());
            if let Some((bytes, gone)) = read {
                used.add(&labels, bytes);
                for (kind, count) in [("measured", gone.measured), ("state", gone.states)] {
                    discarded.add(&[("partner", name), ("kind", kind)], count);
                }
            }
            if let Some(count) = &partner.refused {
                refused.add(&labels, count.load(Ordering::Relaxed));
            }
        }
    }
    [usable, errors, used, limit, discarded, refused]
}

/// The certificates of the outputs.
fn outputs(sources: &Sources, disk: Option<&Disk>) -> Family {
    let mut left = Family::new(
        "tiegate_output_certificate_validity_seconds",
        "gauge",
        "Until a certificate of an output ends; negative after that",
    );
    for (place, each) in sources.certificates.iter().enumerate() {
        if let Some(until) = disk.and_then(|disk| *disk.certificates.get(place)?) {
            let labels = [("output", each.output), ("certificate", each.of)];
            left.add(&labels, seconds_until(until));
        }
    }
    left
}

fn certificates(sources: &Sources) -> Family {
    let mut left = Family::new(
        "tiegate_certificate_validity_seconds",
        "gauge",
        "Until a certificate ends or the next revocation list is due; negative after that",
    );
    for partner in &sources.partners {
        let Some(tls) = &partner.tls else {
            continue;
        };
        let dates = tls.dates();
        for of in [
            Dated::OurCertificate,
            Dated::AuthorityCertificate,
            Dated::PartnerCertificate,
            Dated::RevocationList,
        ] {
            // Of several of a kind, the one that ends first.
            let of_it = dates.iter().filter(|(what, _)| *what == of);
            let Some(first) = of_it.map(|(_, at)| *at).min() else {
                continue;
            };
            let labels = [
                ("partner", partner.status.partner()),
                ("certificate", kind(of)),
            ];
            left.add(&labels, seconds_until(first));
        }
    }
    left
}

/// What the partners' timestamps and our own clock are like.
fn clocks(sources: &Sources) -> [Family; 7] {
    let mut implausible = Family::new(
        "tiegate_partner_time_implausible",
        "gauge",
        "1 while the partner's timestamps cannot be right",
    );
    let mut offset = Family::new(
        "tiegate_partner_time_offset_seconds",
        "gauge",
        "The newest time of a change in the latest report minus when it arrived",
    );
    let mut future = Family::new(
        "tiegate_partner_future_times_total",
        "counter",
        "Values with a time further ahead than tolerated",
    );
    for partner in &sources.partners {
        let labels = [("partner", partner.status.partner())];
        let status = partner.status.get();
        implausible.add(&labels, u8::from(status.time_implausible));
        if let Some(millis) = status.time_offset_ms {
            offset.add(&labels, millis as f64 / 1_000.0);
        }
        future.add(&labels, status.future_times);
    }
    let mut own_offset = Family::new(
        "tiegate_clock_offset_seconds",
        "gauge",
        "How far the gateway's clock was ahead of the NTP server at its last answer",
    );
    let mut own_off = Family::new(
        "tiegate_clock_off",
        "gauge",
        "1 if that was further than tolerated",
    );
    let mut age = Family::new(
        "tiegate_clock_answer_age_seconds",
        "gauge",
        "Since the NTP server last answered",
    );
    // There from the start, also for a server that never answers.
    let mut unanswered = Family::new(
        "tiegate_clock_unanswered_total",
        "counter",
        "Questions to the NTP server that got no usable answer",
    );
    if let Some(clock) = &sources.clock {
        let own = *clock.borrow();
        unanswered.add(&[], own.unanswered);
        if let (Some(micros), Some(answered)) = (own.offset_us, own.answered) {
            own_offset.add(&[], micros as f64 / 1_000_000.0);
            own_off.add(&[], u8::from(own.off));
            age.add(&[], answered.elapsed().as_secs_f64());
        }
    }
    [
        implausible,
        offset,
        future,
        own_offset,
        own_off,
        age,
        unanswered,
    ]
}

/// Everything, as one page.
fn page(sources: &Sources, disk: Option<&Disk>) -> String {
    let families = connections(sources)
        .into_iter()
        .chain(merged(sources))
        .chain(buffer(sources, disk))
        .chain(clocks(sources))
        .chain([certificates(sources), outputs(sources, disk)])
        .chain(reloads(&sources.reloads));
    families.map(|family| family.text).collect()
}

/// What has come of taking other configurations.
fn reloads(counted: &Reloads) -> [Family; 2] {
    let mut total = Family::new(
        "tiegate_reloads_total",
        "counter",
        "Requests to take over another configuration, by what came of them",
    );
    for (outcome, count) in [
        ("applied", &counted.applied),
        ("refused", &counted.refused),
        ("failed", &counted.failed),
    ] {
        total.add(&[("outcome", outcome)], count.load(Ordering::Relaxed));
    }
    let mut failing = Family::new(
        "tiegate_reload_failed",
        "gauge",
        "1 after a configuration that passed the check could not be applied: an alarm",
    );
    failing.add(&[], u8::from(counted.failing.load(Ordering::Relaxed)));
    [total, failing]
}

/// What is on disk, unless the disk takes too long. There is one reader at a
/// time, so that a disk that hangs holds one thread and no more, and the page
/// goes out without its figures.
async fn read(sources: &Arc<Sources>, turn: &Arc<Semaphore>) -> Option<Disk> {
    let reading = async {
        let turn = Arc::clone(turn).acquire_owned().await.ok()?;
        let sources = Arc::clone(sources);
        let reading = tokio::task::spawn_blocking(move || {
            // Given back when the reading ends, not when nobody waits for it.
            let _turn = turn;
            disk(&sources)
        });
        reading.await.ok()
    };
    timeout(DISK_PATIENCE, reading).await.ok().flatten()
}

async fn answer(
    sources: Arc<Sources>,
    turn: Arc<Semaphore>,
    request: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let reply = |status: StatusCode, body: String| {
        let mut response = Response::new(Full::new(Bytes::from(body)));
        *response.status_mut() = status;
        response
    };
    if request.uri().path() != "/metrics" {
        return Ok(reply(StatusCode::NOT_FOUND, String::new()));
    }
    if request.method() != Method::GET {
        let mut response = reply(StatusCode::METHOD_NOT_ALLOWED, String::new());
        let allow = hyper::header::HeaderValue::from_static("GET");
        response.headers_mut().insert(ALLOW, allow);
        return Ok(response);
    }
    let disk = read(&sources, &turn).await;
    let mut response = reply(StatusCode::OK, page(&sources, disk.as_ref()));
    let form = hyper::header::HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8");
    response.headers_mut().insert(CONTENT_TYPE, form);
    Ok(response)
}

/// Answers whoever asks, until dropped. More than [`CALLERS`] at once are
/// hung up on.
pub(crate) async fn serve(listener: TcpListener, told: watch::Receiver<Arc<Sources>>) {
    let room = Arc::new(Semaphore::new(CALLERS));
    let turn = Arc::new(Semaphore::new(1));
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            // Out of file handles, say: not to be tried without a pause.
            sleep(Duration::from_millis(100)).await;
            continue;
        };
        let Ok(place) = Arc::clone(&room).try_acquire_owned() else {
            continue;
        };
        let (sources, turn) = (Arc::clone(&told.borrow()), Arc::clone(&turn));
        tokio::spawn(async move {
            let service =
                service_fn(move |request| answer(Arc::clone(&sources), Arc::clone(&turn), request));
            let connection = http1::Builder::new()
                .keep_alive(false)
                .max_buf_size(8 * 1024)
                .serve_connection(TokioIo::new(stream), service);
            // What goes wrong with a caller is the caller's concern.
            let _ = timeout(PATIENCE, connection).await;
            drop(place);
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gw_core::image::ProcessImage;
    use tokio::sync::Semaphore;

    use super::{Family, Sources, page, read};

    /// A disk that hangs holds the one turn: the page goes out without what is
    /// on it, and nothing more piles up.
    #[tokio::test]
    async fn a_disk_that_does_not_answer_does_not_hold_up_the_page() {
        let sources = Arc::new(Sources {
            partners: Vec::new(),
            image: ProcessImage::new([]),
            buffer: None,
            outputs: Vec::new(),
            certificates: Vec::new(),
            clock: None,
            reloads: Arc::default(),
        });
        let turn = Arc::new(Semaphore::new(1));
        let hanging = Arc::clone(&turn).acquire_owned().await.unwrap();
        assert!(read(&sources, &turn).await.is_none());
        assert!(page(&sources, None).contains("# TYPE tiegate_partner_state gauge"));
        drop(hanging);
        assert!(read(&sources, &turn).await.is_some());
    }

    #[test]
    fn names_with_quotes_and_the_like_stay_within_their_label() {
        let mut family = Family::new("invented_total", "counter", "Invented");
        family.add(&[("partner", "a\"b\\c\nd"), ("kind", "x")], 3);
        family.add(&[], 4);
        let lines: Vec<_> = family.text.lines().collect();
        assert_eq!(
            lines,
            [
                "# HELP invented_total Invented",
                "# TYPE invented_total counter",
                "invented_total{partner=\"a\\\"b\\\\c\\nd\",kind=\"x\"} 3",
                "invented_total 4",
            ]
        );
    }
}
