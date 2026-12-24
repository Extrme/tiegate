//! After a protocol error forced on a session over TLS, the capture of
//! `gatewayd run` shows the messages that led to it, readable. All names and
//! values are invented.

#[allow(dead_code)]
#[path = "../../tase2-sim/tests/common/certificates.rs"]
mod certificates;

use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use certificates::Authority;
use gw_core::config;
use tase2_client::point::Number;
use tase2_client::tls::{Material, Tls};
use tase2_mms::variable::ObjectName;
use tase2_sim::{Description, Simulator};
use tokio::time::{sleep, timeout};

const LIMIT: Duration = Duration::from_secs(30);

struct Gateway(Child);

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn prepared(partner: SocketAddr) -> PathBuf {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join("captures-run");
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
    authority.issue("127.0.0.1").write(&folder, "partner");
    let text = format!(
        "points = \"points.csv\"\n\
         [capture]\n\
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
    folder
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

/// The capture files there are, oldest first.
fn files(folder: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(folder.join("captures")) else {
        return Vec::new();
    };
    let mut files: Vec<_> = entries.map(|entry| entry.unwrap().path()).collect();
    files.sort();
    files
}

/// Who sent each packet of a capture, and what it carries.
fn packets(pcap: &[u8]) -> Vec<(bool, &[u8])> {
    let mut rest = &pcap[24..];
    let mut packets = Vec::new();
    while !rest.is_empty() {
        let length = u32::from_le_bytes(rest[8..12].try_into().unwrap()) as usize;
        let (packet, after) = rest[16..].split_at(length);
        // The source port of the partner, which we called.
        let from_partner = packet[20..22] == 102_u16.to_be_bytes();
        packets.push((from_partner, &packet[40..]));
        rest = after;
    }
    packets
}

/// The first capture written that is not among `before`, once it is whole.
async fn new_file(folder: &Path, before: usize) -> PathBuf {
    let waiting = async {
        loop {
            if let Some(file) = files(folder).get(before) {
                return file.clone();
            }
            sleep(Duration::from_millis(100)).await;
        }
    };
    let file = timeout(LIMIT, waiting).await.expect("a capture");
    sleep(Duration::from_millis(200)).await;
    file
}

/// Waits until the log of the gateway says `what`.
async fn logged(log: &Path, what: &str) {
    let waiting = async {
        while !std::fs::read_to_string(log).unwrap().contains(what) {
            sleep(Duration::from_millis(100)).await;
        }
    };
    timeout(LIMIT, waiting).await.expect(what);
}

#[tokio::test]
async fn a_forced_protocol_error_leaves_the_messages_that_led_to_it() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let partner = listener.local_addr().unwrap();
    drop(listener);
    let folder = prepared(partner);
    let simulator = simulator(&folder);
    simulator.listen(&partner.to_string()).await.unwrap();
    let log = folder.join("log.txt");
    let gateway = Gateway(
        Command::new(env!("CARGO_BIN_EXE_gatewayd"))
            .args(["run", "--log-format", "json", "--config"])
            .arg(folder.join("gateway.toml"))
            .stderr(Stdio::from(std::fs::File::create(&log).unwrap()))
            .spawn()
            .unwrap(),
    );
    let sending = async {
        while simulator.sending() == 0 {
            sleep(Duration::from_millis(100)).await;
        }
    };
    timeout(LIMIT, sending).await.expect("reports are started");
    // The setup is over once the reports arrive and the data sets are read.
    sleep(Duration::from_millis(500)).await;
    assert_eq!(files(&folder), [] as [PathBuf; 0], "nothing is wrong yet");

    // The next thing the partner says is no TPKT packet.
    simulator.damage(0);
    let point = ObjectName::Domain {
        domain: "PARTNER_1".to_owned(),
        item: "voltage".to_owned(),
    };
    assert!(simulator.set(&point, Number::Real(21.5)));

    let written = std::fs::read(new_file(&folder, 0).await).unwrap();
    let packets = packets(&written);
    // Readable although it went over TLS: from the connect request on, whole
    // TPKT packets, up to the one that broke.
    let (from_partner, first) = packets[0];
    assert!(!from_partner);
    assert_eq!(
        (first[0], first[5]),
        (3, 0xe0),
        "a connect request: {first:?}"
    );
    let broken = packets
        .iter()
        .position(|(from_partner, data)| *from_partner && data[0] == !3)
        .expect("the damaged message is there");
    assert!(broken > 4, "what led to it comes before: {broken}");
    for (_, data) in &packets[..broken] {
        let length = u16::from_be_bytes([data[2], data[3]]);
        assert_eq!((data[0], usize::from(length)), (3, data.len()));
    }
    logged(&log, "a capture was written").await;

    // A person asks for one, once the session is back.
    #[cfg(unix)]
    {
        sleep(Duration::from_secs(3)).await;
        let asked = Command::new("kill")
            .args(["-USR1", &gateway.0.id().to_string()])
            .status()
            .unwrap();
        assert!(asked.success());
        let waiting = async {
            loop {
                let is_asked = |file: &&PathBuf| file.to_str().unwrap().ends_with(".asked.pcap");
                if let Some(file) = files(&folder).iter().find(is_asked) {
                    return file.clone();
                }
                sleep(Duration::from_millis(100)).await;
            }
        };
        let file = timeout(LIMIT, waiting)
            .await
            .expect("the capture asked for");
        sleep(Duration::from_millis(200)).await;
        let asked = std::fs::read(file).unwrap();
        assert!(!self::packets(&asked).is_empty());
    }
    drop(gateway);
}
