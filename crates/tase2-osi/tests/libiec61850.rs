//! The association against libIEC61850 running as a separate program, as
//! server and as client. Nothing of it is linked or copied; see
//! `scripts/build-libiec61850.sh`.
//!
//! The tests are ignored unless asked for, because they need that build:
//!
//! ```sh
//! scripts/build-libiec61850.sh "$HOME/libiec61850"
//! LIBIEC61850_DIR="$HOME/libiec61850" \
//!     cargo test -p tase2-osi --test libiec61850 -- --ignored
//! ```
//!
//! With `TIEGATE_PCAP_DIR` set, the traffic is left there for `tshark`.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tase2_ber::Oid;
use tase2_osi::OsiError;
use tase2_osi::association::{Association, AssociationConfig, OsiAddress, Received};
use tase2_osi::capture::{Direction, PcapWriter, Tap};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};

// MMS messages written by hand: initiate, identify and conclude. The list of
// supported services names those TieGate uses.
const INITIATE_REQUEST: &[u8] = &[
    0xa8, 0x26, 0x80, 0x03, 0x01, 0x00, 0x00, 0x81, 0x01, 0x05, 0x82, 0x01, 0x05, 0x83, 0x01, 0x08,
    0xa4, 0x16, 0x80, 0x01, 0x01, 0x81, 0x03, 0x05, 0xf1, 0x00, 0x82, 0x0c, 0x03, 0x6e, 0x1c, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x10,
];
const INITIATE_RESPONSE: &[u8] = &[
    0xa9, 0x26, 0x80, 0x03, 0x01, 0x00, 0x00, 0x81, 0x01, 0x05, 0x82, 0x01, 0x05, 0x83, 0x01, 0x08,
    0xa4, 0x16, 0x80, 0x01, 0x01, 0x81, 0x03, 0x05, 0xf1, 0x00, 0x82, 0x0c, 0x03, 0x6e, 0x1c, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x10,
];
const IDENTIFY_REQUEST: &[u8] = &[0xa0, 0x05, 0x02, 0x01, 0x01, 0x82, 0x00];
const CONCLUDE_REQUEST: &[u8] = &[0x8b, 0x00];
const CONCLUDE_RESPONSE: &[u8] = &[0x8c, 0x00];

/// Longest we wait for the other program in any one step.
const PATIENCE: Duration = Duration::from_secs(10);

type Capture = Arc<Mutex<PcapWriter<Vec<u8>>>>;
type Tapped = Tap<TcpStream, Vec<u8>>;

/// A program that is stopped when the test ends, however it ends.
struct Peer(Child);

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn example(path: &str) -> PathBuf {
    let directory = std::env::var_os("LIBIEC61850_DIR")
        .expect("LIBIEC61850_DIR is not set, see scripts/build-libiec61850.sh");
    PathBuf::from(directory).join("examples").join(path)
}

/// libIEC61850's client expects these names and selectors unless told
/// otherwise; `arc` tells which end we are.
fn address(ap_title: &[u32]) -> OsiAddress {
    OsiAddress {
        ap_title: Some(Oid::new(ap_title).unwrap()),
        ae_qualifier: Some(12),
        ..OsiAddress::default()
    }
}

fn caller_config() -> AssociationConfig {
    AssociationConfig {
        local: address(&[1, 1, 1, 999]),
        remote: address(&[1, 1, 1, 999, 1]),
        ..AssociationConfig::default()
    }
}

fn called_config() -> AssociationConfig {
    AssociationConfig {
        local: address(&[1, 1, 1, 999, 1]),
        remote: address(&[1, 1, 1, 999]),
        ..AssociationConfig::default()
    }
}

fn tapped(stream: TcpStream, outgoing: Direction) -> (Tapped, Capture) {
    let capture = Arc::new(Mutex::new(PcapWriter::new(Vec::new()).unwrap()));
    (Tap::new(stream, Arc::clone(&capture), outgoing), capture)
}

fn save(name: &str, capture: &Capture) {
    let Some(directory) = std::env::var_os("TIEGATE_PCAP_DIR") else {
        return;
    };
    let directory = PathBuf::from(directory);
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join(name), capture.lock().unwrap().get_ref()).unwrap();
}

async fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap().port()
}

/// Starts libIEC61850's example server and connects to it.
async fn server() -> (Peer, Tapped, Capture) {
    let port = free_port().await;
    let child = Command::new(example("server_example_basic_io/server_example_basic_io"))
        .arg(port.to_string())
        .stdout(Stdio::null())
        .spawn()
        .expect("the example server does not start");
    let peer = Peer(child);
    for _ in 0..100 {
        if let Ok(stream) = TcpStream::connect(("127.0.0.1", port)).await {
            let (stream, capture) = tapped(stream, Direction::FromInitiator);
            return (peer, stream, capture);
        }
        sleep(Duration::from_millis(50)).await;
    }
    panic!("the example server does not listen");
}

async fn associate(stream: Tapped) -> Association<Tapped> {
    let (association, response) = timeout(
        PATIENCE,
        Association::connect(stream, &caller_config(), INITIATE_REQUEST),
    )
    .await
    .expect("no answer")
    .expect("association");
    // An MMS initiate response.
    assert_eq!(response.first(), Some(&0xa9), "{response:02x?}");
    association
}

async fn next(association: &mut Association<Tapped>) -> Result<Received, OsiError> {
    timeout(PATIENCE, association.recv())
        .await
        .expect("silence")
}

#[tokio::test]
#[ignore = "needs libIEC61850"]
async fn their_server_accepts_data_and_a_release() {
    let (_peer, stream, capture) = server().await;
    let mut association = associate(stream).await;

    association.send(IDENTIFY_REQUEST).await.unwrap();
    let Received::Data(answer) = next(&mut association).await.unwrap() else {
        panic!("no identify answer");
    };
    // A confirmed response to invoke id 1, carrying an identify answer.
    assert_eq!(answer.first(), Some(&0xa1), "{answer:02x?}");
    assert!(
        answer
            .windows(4)
            .any(|part| part == [0x02, 0x01, 0x01, 0xa2]),
        "{answer:02x?}"
    );

    association.send(CONCLUDE_REQUEST).await.unwrap();
    assert_eq!(
        next(&mut association).await.unwrap(),
        Received::Data(CONCLUDE_RESPONSE.to_vec())
    );
    association.release_request().await.unwrap();
    assert_eq!(
        next(&mut association).await.unwrap(),
        Received::ReleaseResponse
    );
    association.close().await;
    save("libiec61850-server.pcap", &capture);
}

#[tokio::test]
#[ignore = "needs libIEC61850"]
async fn their_server_takes_an_abort() {
    let (mut peer, stream, capture) = server().await;
    associate(stream).await.abort().await;
    save("libiec61850-server-abort.pcap", &capture);

    // The server is still there for the next association.
    sleep(Duration::from_millis(200)).await;
    assert!(peer.0.try_wait().unwrap().is_none(), "the server ended");
}

/// Runs libIEC61850's command line client against `serve`, which gets the
/// accepted TCP connection. Returns what the client printed.
async fn client<F>(serve: impl FnOnce(TcpStream) -> F) -> (bool, String)
where
    F: Future<Output = ()>,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut peer = Peer(
        Command::new(example("mms_utility/mms_utility"))
            .args(["-h", "127.0.0.1", "-p", &port.to_string(), "-i"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("mms_utility does not start"),
    );
    let (stream, _) = timeout(PATIENCE, listener.accept())
        .await
        .expect("mms_utility does not connect")
        .unwrap();
    timeout(PATIENCE, serve(stream))
        .await
        .expect("mms_utility stopped talking");

    let mut status = None;
    for _ in 0..200 {
        status = peer.0.try_wait().unwrap();
        if status.is_some() {
            break;
        }
        sleep(Duration::from_millis(50)).await;
    }
    let status = status.expect("mms_utility does not end");
    let mut output = String::new();
    if let Some(mut stdout) = peer.0.stdout.take() {
        std::io::Read::read_to_string(&mut stdout, &mut output).unwrap();
    }
    (status.success(), output)
}

#[tokio::test]
#[ignore = "needs libIEC61850"]
async fn their_client_associates_with_us_and_gets_an_identity() {
    let (_, output) = client(|stream| async move {
        let (stream, capture) = tapped(stream, Direction::FromResponder);
        let incoming = Association::accept(stream, &called_config())
            .await
            .expect("their association request");
        assert_eq!(incoming.request().first(), Some(&0xa8));
        let mut association = incoming.accept(INITIATE_RESPONSE).await.unwrap();

        // Until the client is done: answer identify and a conclude.
        loop {
            match association.recv().await {
                Ok(Received::Data(message)) if message == CONCLUDE_REQUEST => {
                    association.send(CONCLUDE_RESPONSE).await.unwrap();
                }
                Ok(Received::Data(message)) => {
                    // A confirmed request: its invoke id, then identify.
                    let [0xa0, _, 0x02, 0x01, invoke, 0x82, 0x00] = message[..] else {
                        panic!("unexpected request {message:02x?}");
                    };
                    // Vendor "Tie", model "Gate", revision "1".
                    let mut answer = vec![0xa1, 0x13, 0x02, 0x01, invoke, 0xa2, 0x0e];
                    answer.extend_from_slice(b"\x80\x03Tie\x81\x04Gate\x82\x011");
                    association.send(&answer).await.unwrap();
                }
                Ok(Received::ReleaseRequest) => {
                    association.release_response().await.unwrap();
                }
                Ok(Received::Abort { .. }) | Err(OsiError::Closed) => break,
                other => panic!("{other:?}"),
            }
        }
        save("libiec61850-client.pcap", &capture);
    })
    .await;
    for expected in ["Tie", "Gate"] {
        assert!(output.contains(expected), "{output}");
    }
}

#[tokio::test]
#[ignore = "needs libIEC61850"]
async fn their_client_understands_a_refusal() {
    let (success, output) = client(|stream| async move {
        let mut config = called_config();
        config.local.ap_title = Some(Oid::new(&[1, 1, 999, 7]).unwrap());
        let (stream, capture) = tapped(stream, Direction::FromResponder);
        assert!(Association::accept(stream, &config).await.is_err());
        save("libiec61850-client-refused.pcap", &capture);
    })
    .await;
    assert!(!success, "{output}");
    assert!(!output.contains("Gate"), "{output}");
}
