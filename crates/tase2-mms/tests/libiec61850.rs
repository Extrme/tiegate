//! The MMS services against libIEC61850's example server, running as a separate
//! program. Ignored unless asked for; see `scripts/build-libiec61850.sh`.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use tase2_ber::Oid;
use tase2_mms::identify::{self, Identity};
use tase2_mms::initiate::{Limits, service};
use tase2_mms::link::{self, Link};
use tase2_mms::pdu::Pdu;
use tase2_osi::association::{AssociationConfig, OsiAddress, Received};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};

/// Longest we wait for the server in any one step.
const PATIENCE: Duration = Duration::from_secs(10);

/// A server that is stopped when the test ends, however it ends.
struct Server {
    process: Child,
    port: u16,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Server {
    async fn start() -> Self {
        let directory = std::env::var_os("LIBIEC61850_DIR")
            .expect("LIBIEC61850_DIR is not set, see scripts/build-libiec61850.sh");
        let program = PathBuf::from(directory)
            .join("examples/server_example_basic_io/server_example_basic_io");
        let port = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let process = Command::new(program)
            .arg(port.to_string())
            .stdout(Stdio::null())
            .spawn()
            .expect("the example server does not start");
        Self { process, port }
    }

    async fn associate(&self) -> Link<TcpStream> {
        let mut stream = None;
        for _ in 0..100 {
            if let Ok(connected) = TcpStream::connect(("127.0.0.1", self.port)).await {
                stream = Some(connected);
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
        let address = |ap_title: &[u32]| OsiAddress {
            ap_title: Some(Oid::new(ap_title).unwrap()),
            ae_qualifier: Some(12),
            ..OsiAddress::default()
        };
        let config = AssociationConfig {
            local: address(&[1, 1, 1, 999]),
            remote: address(&[1, 1, 1, 999, 1]),
            ..AssociationConfig::default()
        };
        timeout(
            PATIENCE,
            link::connect(
                stream.expect("the example server does not listen"),
                &config,
                &Limits::default(),
            ),
        )
        .await
        .expect("no answer")
        .expect("association")
    }
}

async fn exchange(link: &mut Link<TcpStream>, request: Pdu) -> Pdu {
    link.association.send(&request.encode()).await.unwrap();
    let received = timeout(PATIENCE, link.association.recv())
        .await
        .expect("silence")
        .unwrap();
    let Received::Data(answer) = received else {
        panic!("{received:?}");
    };
    Pdu::decode(&answer).unwrap()
}

#[tokio::test]
#[ignore = "needs libIEC61850"]
async fn their_server_is_associated_identified_and_concluded() {
    let server = Server::start().await;
    let mut link = server.associate().await;
    let agreed = &link.negotiated;
    assert!((1..=5).contains(&agreed.max_outstanding), "{agreed:?}");
    assert!(agreed.max_message <= 64 * 1024, "{agreed:?}");
    assert!(agreed.peer_services.get(service::READ), "{agreed:?}");

    let request = Pdu::ConfirmedRequest {
        invoke_id: 300,
        modifiers: false,
        service: identify::request(),
    };
    let Pdu::ConfirmedResponse { invoke_id, service } = exchange(&mut link, request).await else {
        panic!("no identify answer");
    };
    assert_eq!(invoke_id, 300);
    let identity = Identity::from_response(&service).unwrap();
    assert!(!identity.vendor.is_empty(), "{identity:?}");

    assert_eq!(
        exchange(&mut link, Pdu::ConcludeRequest).await,
        Pdu::ConcludeResponse
    );
    link.association.release_request().await.unwrap();
    assert_eq!(
        timeout(PATIENCE, link.association.recv())
            .await
            .expect("silence")
            .unwrap(),
        Received::ReleaseResponse
    );
}
