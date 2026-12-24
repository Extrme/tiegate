//! `gatewayd run` speaks TLS to its partner, whoever opens the connection. The
//! partner is the simulator, which takes nothing else.

#[allow(dead_code)]
#[path = "../../tase2-sim/tests/common/certificates.rs"]
mod certificates;

use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use certificates::Authority;
use gw_core::config;
use tase2_client::tls::{Material, Tls};
use tase2_sim::{Description, Simulator};
use tokio::time::{sleep, timeout};

const LIMIT: Duration = Duration::from_secs(20);

struct Gateway(Child);

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `reached` is the line that says who connects to whom.
fn write_configuration(folder: &Path, reached: &str) {
    let text = format!(
        "points = \"points.csv\"\n\
         [[partner]]\n\
         name = \"north\"\n\
         tase2_version = \"2000-08\"\n\
         bilateral_table_id = \"TABLE_1\"\n\
         domain = \"PARTNER_1\"\n\
         tls = {{ certificate = \"gateway.pem\", key = \"gateway.key\", ca = \"ca.pem\", \
         partner_name = \"127.0.0.1\", reload_s = 1 }}\n\
         {reached}\n"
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

/// An address nobody listens at just now.
fn free() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap()
}

/// Until the gateway has had the partner start sending; it runs on until what
/// this returns is dropped.
async fn served(folder: &Path, simulator: &Simulator) -> Gateway {
    let gateway = Gateway(
        Command::new(env!("CARGO_BIN_EXE_gatewayd"))
            .args(["run", "--config"])
            .arg(folder.join("gateway.toml"))
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let sending = async {
        while simulator.sending() == 0 {
            sleep(Duration::from_millis(20)).await;
        }
    };
    timeout(LIMIT, sending)
        .await
        .expect("the gateway gets through");
    gateway
}

fn folder_and_authority(test: &str) -> (std::path::PathBuf, Authority) {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(test);
    std::fs::create_dir_all(&folder).unwrap();
    let points = "partner,domain,name,type\nnorth,PARTNER_1,voltage,real\n";
    std::fs::write(folder.join("points.csv"), points).unwrap();
    let authority = Authority::new();
    authority.write_ca(&folder, "ca.pem");
    authority.issue("127.0.0.1").write(&folder, "gateway");
    authority.issue("127.0.0.1").write(&folder, "partner");
    (folder, authority)
}

fn folder(test: &str) -> std::path::PathBuf {
    folder_and_authority(test).0
}

#[tokio::test]
async fn a_partner_is_dialled_over_tls() {
    let folder = folder("tls-dialled");
    write_configuration(&folder, "connect = \"127.0.0.1:102\"");
    let simulator = simulator(&folder);
    let address = simulator.listen("127.0.0.1:0").await.unwrap();
    write_configuration(&folder, &format!("connect = \"{address}\""));
    let _gateway = served(&folder, &simulator).await;
}

/// The running gateway notices new files by itself and connects anew.
#[tokio::test]
async fn replaced_certificates_are_taken_without_a_restart() {
    let (folder, authority) = folder_and_authority("tls-replaced");
    write_configuration(&folder, "connect = \"127.0.0.1:102\"");
    let simulator = simulator(&folder);
    let address = simulator.listen("127.0.0.1:0").await.unwrap();
    write_configuration(&folder, &format!("connect = \"{address}\""));
    let _gateway = served(&folder, &simulator).await;
    assert_eq!(simulator.connections(), 1);

    authority.issue("127.0.0.1").write(&folder, "gateway");
    let anew = async {
        while simulator.connections() < 2 || simulator.sending() == 0 {
            sleep(Duration::from_millis(50)).await;
        }
    };
    timeout(LIMIT, anew).await.expect("connected anew");
    // Once, not again and again.
    sleep(Duration::from_secs(4)).await;
    assert_eq!(simulator.connections(), 2);
}

#[tokio::test]
async fn a_partner_that_calls_is_taken_over_tls() {
    let folder = folder("tls-calling");
    let address = free();
    write_configuration(&folder, &format!("listen = \"{address}\""));
    let simulator = simulator(&folder);
    simulator.call(address.to_string());
    served(&folder, &simulator).await;
}
