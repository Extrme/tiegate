//! A partner whose clock is five minutes off and an NTP server that says ours
//! is off: both show in the metrics of `gatewayd run`, without reading the log.
//! All names and values are invented.

#[allow(dead_code)]
#[path = "../../tase2-sim/tests/common/certificates.rs"]
mod certificates;

use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use certificates::Authority;
use gw_core::config;
use tase2_client::point::{Flags, Number, PointData};
use tase2_client::tls::{Material, Tls};
use tase2_mms::variable::ObjectName;
use tase2_sim::{Description, Simulator};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::time::{sleep, timeout};

const LIMIT: Duration = Duration::from_secs(30);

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

fn prepared(partner: SocketAddr, metrics: SocketAddr, ntp: SocketAddr) -> PathBuf {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join("clock");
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
         [metrics]\n\
         listen = \"{metrics}\"\n\
         [clock]\n\
         ntp_server = \"{ntp}\"\n\
         poll_s = 1\n\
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

/// Answers as an NTP server whose clock is `ahead` of this host's.
async fn serve_time(socket: UdpSocket, ahead: Duration) {
    let mut question = [0; 128];
    loop {
        let (_, from) = socket.recv_from(&mut question).await.unwrap();
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap() + ahead;
        // Seconds since 1900 and their fraction.
        let seconds = now.as_secs() + 2_208_988_800;
        let fraction = (u64::from(now.subsec_nanos()) << 32) / 1_000_000_000;
        let stamp = ((seconds << 32) | fraction).to_be_bytes();
        let mut reply = [0; 48];
        reply[0] = 0x24;
        reply[1] = 2;
        reply[24..32].copy_from_slice(&question[40..48]);
        reply[32..40].copy_from_slice(&stamp);
        reply[40..48].copy_from_slice(&stamp);
        socket.send_to(&reply, from).await.unwrap();
    }
}

/// The figure named `series` on the metrics, once `wanted` holds of it.
async fn figure_when(address: SocketAddr, series: &str, wanted: impl Fn(f64) -> bool) -> f64 {
    let waiting = async {
        loop {
            if let Ok(mut stream) = TcpStream::connect(address).await {
                let request = b"GET /metrics HTTP/1.1\r\nHost: gateway\r\n\r\n";
                let mut page = String::new();
                if stream.write_all(request).await.is_ok()
                    && stream.read_to_string(&mut page).await.is_ok()
                {
                    let value = page.lines().find_map(|line| {
                        let rest = line.strip_prefix(series)?.strip_prefix(' ')?;
                        rest.parse().ok()
                    });
                    if let Some(value) = value.filter(|value| wanted(*value)) {
                        return value;
                    }
                }
            }
            sleep(Duration::from_millis(100)).await;
        }
    };
    timeout(LIMIT, waiting).await.expect(series)
}

#[tokio::test]
async fn a_clock_that_is_off_raises_an_alarm() {
    let (partner, metrics) = (free(), free());
    let ntp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let folder = prepared(partner, metrics, ntp.local_addr().unwrap());
    let serving = tokio::spawn(serve_time(ntp, Duration::from_secs(20)));
    let simulator = simulator(&folder);
    simulator.listen(&partner.to_string()).await.unwrap();
    let _gateway = Gateway(
        Command::new(env!("CARGO_BIN_EXE_gatewayd"))
            .args(["run", "--config"])
            .arg(folder.join("gateway.toml"))
            .spawn()
            .unwrap(),
    );

    // Our own clock is twenty seconds behind the server's.
    let own = figure_when(metrics, "tiegate_clock_off", |off| off == 1.0).await;
    assert_eq!(own, 1.0);
    let offset = figure_when(metrics, "tiegate_clock_offset_seconds", |_| true).await;
    assert!((-21.0..-19.0).contains(&offset), "{offset}");

    let active = "tiegate_partner_state{partner=\"north\",state=\"ACTIVE\"}";
    figure_when(metrics, active, |is| is == 1.0).await;
    let alarm = "tiegate_partner_time_implausible{partner=\"north\"}";
    assert_eq!(figure_when(metrics, alarm, |_| true).await, 0.0);
    // The partner's clock is five minutes behind.
    let point = ObjectName::Domain {
        domain: "PARTNER_1".to_owned(),
        item: "voltage".to_owned(),
    };
    for value in 1..=3_u8 {
        let data = PointData {
            value: Number::Real(f32::from(value)),
            flags: Some(Flags::default()),
            // Each its own, also where times are written to the second.
            time: Some(SystemTime::now() - Duration::from_secs(303 - u64::from(value))),
            counter: None,
        };
        assert!(simulator.set_data(&point, data));
        // A report each.
        let reports = "tiegate_partner_reports_total{partner=\"north\"}";
        figure_when(metrics, reports, |count| count >= f64::from(value)).await;
    }
    figure_when(metrics, alarm, |is| is == 1.0).await;
    let series = "tiegate_partner_time_offset_seconds{partner=\"north\"}";
    let offset = figure_when(metrics, series, |_| true).await;
    assert!((-310.0..-290.0).contains(&offset), "{offset}");
    serving.abort();
}
