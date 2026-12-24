//! What `gatewayd run` shows of itself: a disconnect, a full buffer and an
//! expiring certificate in the metrics, and a log that says which partner and
//! association each line of a session is about. All names and values are
//! invented.

#[allow(dead_code)]
#[path = "../../tase2-sim/tests/common/certificates.rs"]
mod certificates;

use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use certificates::Authority;
use gw_core::config;
use serde_json::Value;
use tase2_client::point::Number;
use tase2_client::tls::{Material, Tls};
use tase2_mms::variable::ObjectName;
use tase2_sim::{Description, Simulator};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

const LIMIT: Duration = Duration::from_secs(30);
const POINTS: usize = 400;
const DAY: f64 = 86_400.0;

struct Gateway(Child);

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// An address nobody listens at just now.
fn free() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap()
}

/// A configuration whose broker is not there, with a certificate of ours that
/// ends next year.
fn prepared() -> std::path::PathBuf {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join("metrics");
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let mut points = "partner,domain,name,type\n".to_owned();
    for number in 0..POINTS {
        points.push_str(&format!("north,PARTNER_1,switch{number},state\n"));
    }
    std::fs::write(folder.join("points.csv"), points).unwrap();
    let authority = Authority::new();
    authority.write_ca(&folder, "ca.pem");
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let year = 1970 + i32::try_from(since.as_secs() / 31_556_952).unwrap();
    let ours = authority.issue_between("127.0.0.1", 2020, year + 1);
    ours.write(&folder, "gateway");
    authority.issue("127.0.0.1").write(&folder, "partner");
    folder
}

fn write_configuration(folder: &Path, partner: SocketAddr, metrics: SocketAddr) {
    let broker = free().port();
    let text = format!(
        "points = \"points.csv\"\n\
         [mqtt]\n\
         host = \"127.0.0.1\"\n\
         port = {broker}\n\
         ca = \"ca.pem\"\n\
         certificate = \"gateway.pem\"\n\
         key = \"gateway.key\"\n\
         buffer_limit_mb = 1\n\
         [metrics]\n\
         listen = \"{metrics}\"\n\
         [[partner]]\n\
         name = \"north\"\n\
         tase2_version = \"2000-08\"\n\
         bilateral_table_id = \"TABLE_1\"\n\
         domain = \"PARTNER_1\"\n\
         tls = {{ certificate = \"gateway.pem\", key = \"gateway.key\", ca = \"ca.pem\" }}\n\
         connect = \"{partner}\"\n\
         [partner.reports]\n\
         buffer_time_s = 0\n"
    );
    std::fs::write(folder.join("gateway.toml"), text).unwrap();
}

fn simulator(folder: &Path) -> Simulator {
    let config = config::load(&folder.join("gateway.toml")).unwrap();
    let (description, association) = Description::from_config(&config, "north").unwrap();
    let material = Material {
        certificate: folder.join("partner.pem"),
        key: folder.join("partner.key"),
        ca: folder.join("ca.pem"),
        crl: None,
        partner_name: None,
    };
    let tls = Tls::load(material, LIMIT).unwrap();
    Simulator::new(description, association).with_tls(tls)
}

/// The whole answer to `request`, if anybody answers.
async fn asked(address: SocketAddr, request: &str) -> Option<String> {
    let mut stream = TcpStream::connect(address).await.ok()?;
    let request = format!("{request} HTTP/1.1\r\nHost: gateway\r\n\r\n");
    stream.write_all(request.as_bytes()).await.ok()?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.ok()?;
    Some(answer)
}

/// The figure named `series`, with its labels, on `page`.
fn figure(page: &str, series: &str) -> Option<f64> {
    let line = page.lines().find(|line| {
        line.strip_prefix(series)
            .is_some_and(|l| l.starts_with(' '))
    })?;
    line.rsplit(' ').next()?.parse().ok()
}

/// The metrics once `wanted` holds of them.
async fn metrics_when(address: SocketAddr, what: &str, wanted: impl Fn(&str) -> bool) -> String {
    let waiting = async {
        loop {
            if let Some(page) = asked(address, "GET /metrics").await
                && wanted(&page)
            {
                return page;
            }
            sleep(Duration::from_millis(100)).await;
        }
    };
    timeout(LIMIT, waiting).await.expect(what)
}

/// Every line of a JSON log.
fn objects(log: &str) -> Vec<Value> {
    log.lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|_| panic!("{line}")))
        .collect()
}

/// For a partner that calls, the log is what tells why it does not get in.
#[tokio::test]
async fn a_refused_caller_is_logged_with_the_partner_it_was_taken_for() {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join("refused-caller");
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("points.csv"),
        "partner,domain,name,type\nnorth,PARTNER_1,voltage,real\n",
    )
    .unwrap();
    let authority = Authority::new();
    authority.write_ca(&folder, "ca.pem");
    authority.issue("127.0.0.1").write(&folder, "gateway");
    let address = free();
    let text = format!(
        "points = \"points.csv\"\n\
         [[partner]]\n\
         name = \"north\"\n\
         tase2_version = \"2000-08\"\n\
         bilateral_table_id = \"TABLE_1\"\n\
         domain = \"PARTNER_1\"\n\
         tls = {{ certificate = \"gateway.pem\", key = \"gateway.key\", ca = \"ca.pem\", \
         partner_name = \"127.0.0.1\" }}\n\
         listen = \"{address}\"\n"
    );
    std::fs::write(folder.join("gateway.toml"), text).unwrap();
    let log = folder.join("log.jsonl");
    let _gateway = Gateway(
        Command::new(env!("CARGO_BIN_EXE_gatewayd"))
            .args(["run", "--log-format", "json", "--config"])
            .arg(folder.join("gateway.toml"))
            .stderr(Stdio::from(std::fs::File::create(&log).unwrap()))
            .spawn()
            .unwrap(),
    );
    let refused = async {
        loop {
            if let Ok(mut caller) = TcpStream::connect(address).await {
                let _ = caller.write_all(b"not TLS at all\r\n\r\n").await;
                let mut rest = Vec::new();
                let _ = caller.read_to_end(&mut rest).await;
            }
            let written = std::fs::read_to_string(&log).unwrap();
            // Whole lines only: the last may be half written.
            let whole = written.rsplit_once('\n').map_or("", |(whole, _)| whole);
            let lines = objects(whole);
            if let Some(line) = lines
                .into_iter()
                .find(|line| line["fields"]["message"] == "a caller was refused")
            {
                return line;
            }
            sleep(Duration::from_millis(100)).await;
        }
    };
    let line = timeout(LIMIT, refused).await.expect("refused and said");
    assert_eq!(line["span"]["partner"], "north", "{line}");
}

#[tokio::test]
async fn a_disconnect_a_full_buffer_and_an_expiring_certificate_show() {
    let folder = prepared();
    let metrics = free();
    write_configuration(&folder, "127.0.0.1:102".parse().unwrap(), metrics);
    let partner = simulator(&folder);
    let address = partner.listen("127.0.0.1:0").await.unwrap();
    write_configuration(&folder, address, metrics);
    let log = folder.join("log.jsonl");
    let _gateway = Gateway(
        Command::new(env!("CARGO_BIN_EXE_gatewayd"))
            .args(["run", "--log-format", "json", "--config"])
            .arg(folder.join("gateway.toml"))
            .stderr(Stdio::from(std::fs::File::create(&log).unwrap()))
            .spawn()
            .unwrap(),
    );

    let active = "tiegate_partner_state{partner=\"north\",state=\"ACTIVE\"}";
    let page = metrics_when(metrics, "active", |page| figure(page, active) == Some(1.0)).await;
    assert!(page.starts_with("HTTP/1.1 200"), "{page}");

    // Our certificate ends within a year, the partner's long after.
    let left = |of: &str| {
        let series = format!(
            "tiegate_certificate_validity_seconds{{partner=\"north\",certificate=\"{of}\"}}"
        );
        figure(&page, &series).unwrap_or_else(|| panic!("{of}: {page}"))
    };
    assert!((0.0..367.0 * DAY).contains(&left("own")), "{page}");
    assert!(left("partner") > 10_000.0 * DAY, "{page}");
    // The outputs have certificates of their own.
    for of in ["own", "authority"] {
        let series = format!(
            "tiegate_output_certificate_validity_seconds{{output=\"mqtt\",certificate=\"{of}\"}}"
        );
        assert!(figure(&page, &series).is_some(), "{of}: {page}");
    }
    let usable = "tiegate_mqtt_buffer_usable{partner=\"north\"}";
    assert_eq!(figure(&page, usable), Some(1.0), "{page}");
    assert_eq!(figure(&page, "tiegate_mqtt_buffer_errors_total"), Some(0.0));
    assert!(!page.contains("switch"), "no point is named: {page}");

    // Changes until the buffer has to give some up.
    let labels = "{partner=\"north\"}";
    let used = format!("tiegate_mqtt_buffer_bytes{labels}");
    let limit = format!("tiegate_mqtt_buffer_limit_bytes{labels}");
    let gone = "tiegate_mqtt_discarded_total{partner=\"north\",kind=\"state\"}";
    let filling = async {
        for round in 0.. {
            for number in 0..POINTS {
                let point = ObjectName::domain("PARTNER_1", format!("switch{number}"));
                assert!(partner.set(&point, Number::State(1 + round % 2)));
            }
            sleep(Duration::from_millis(200)).await;
            let page = asked(metrics, "GET /metrics").await.unwrap();
            if figure(&page, gone) > Some(0.0) {
                return page;
            }
        }
        unreachable!()
    };
    let full = timeout(LIMIT, filling).await.expect("the buffer fills");
    assert_eq!(figure(&full, &limit), Some(1_048_576.0), "{full}");
    assert!(figure(&full, &used) > Some(1_000_000.0), "{full}");
    let age = figure(
        &full,
        &format!("tiegate_partner_last_report_age_seconds{labels}"),
    );
    assert!(age.is_some_and(|age| age < 30.0), "{full}");
    assert!(figure(&full, &format!("tiegate_partner_reports_total{labels}")) > Some(1.0));
    // Listed for the one output there is, also with nothing to count.
    let series = "tiegate_replaced_values_total{partner=\"north\",output=\"mqtt\"}";
    assert!(figure(&full, series).is_some(), "{full}");
    let lost = format!("tiegate_partner_lost_connections_total{labels}");
    assert_eq!(figure(&full, &lost), Some(0.0));

    drop(partner);
    let after = metrics_when(metrics, "disconnected", |page| {
        figure(page, active) == Some(0.0) && figure(page, &lost) == Some(1.0)
    });
    after.await;

    // Nothing but the one page, and nothing but reading it.
    let other = asked(metrics, "GET /").await.unwrap();
    assert!(other.starts_with("HTTP/1.1 404"), "{other}");
    let other = asked(metrics, "POST /metrics").await.unwrap();
    assert!(other.starts_with("HTTP/1.1 405"), "{other}");
    assert!(other.contains("allow: GET"), "{other}");

    let log = std::fs::read_to_string(log).unwrap();
    assert!(!log.contains("PRIVATE KEY"));
    assert!(!log.contains("switch"), "no point is named: {log}");
    let lines = objects(&log);
    let of_the_session = lines.iter().filter(|line| {
        let target = line["target"].as_str().unwrap_or_default();
        target.starts_with("tase2_client") || target.starts_with("tase2_mms")
    });
    let mut counted = 0;
    for line in of_the_session {
        let spans = line["spans"].as_array().expect("spans");
        let association = spans.iter().find(|span| span["name"] == "association");
        let association = association.unwrap_or_else(|| panic!("{line}"));
        assert_eq!(association["partner"], "north", "{line}");
        assert!(association["association"].as_u64() >= Some(1), "{line}");
        counted += 1;
    }
    assert!(counted > 0, "{log}");
}
