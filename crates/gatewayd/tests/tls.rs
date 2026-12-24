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
use tase2_client::tls::Tls;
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
         tls = {{ certificate = \"gateway.pem\", key = \"gateway.key\", ca = \"ca.pem\" }}\n\
         {reached}\n"
    );
    std::fs::write(folder.join("gateway.toml"), text).unwrap();
}

fn simulator(folder: &Path) -> Simulator {
    let config = config::load(&folder.join("gateway.toml")).unwrap();
    let (description, association) = Description::from_config(&config, "north").unwrap();
    let file = |name: &str| folder.join(name);
    let (certificate, key) = (file("partner.pem"), file("partner.key"));
    let tls = Tls::load(&certificate, &key, &file("ca.pem"), LIMIT).unwrap();
    Simulator::new(description, association).with_tls(tls)
}

/// An address nobody listens at just now.
fn free() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap()
}

/// Until the gateway has had the partner start sending.
async fn served(folder: &Path, simulator: &Simulator) {
    let _gateway = Gateway(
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
}

fn folder(test: &str) -> std::path::PathBuf {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(test);
    std::fs::create_dir_all(&folder).unwrap();
    let points = "partner,domain,name,type\nnorth,PARTNER_1,voltage,real\n";
    std::fs::write(folder.join("points.csv"), points).unwrap();
    let authority = Authority::new();
    authority.write_ca(&folder, "ca.pem");
    authority.issue("127.0.0.1").write(&folder, "gateway");
    authority.issue("127.0.0.1").write(&folder, "partner");
    folder
}

#[tokio::test]
async fn a_partner_is_dialled_over_tls() {
    let folder = folder("tls-dialled");
    write_configuration(&folder, "connect = \"127.0.0.1:102\"");
    let simulator = simulator(&folder);
    let address = simulator.listen("127.0.0.1:0").await.unwrap();
    write_configuration(&folder, &format!("connect = \"{address}\""));
    served(&folder, &simulator).await;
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
