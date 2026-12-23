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
//! With `TIEGATE_PCAP_DIR` set, the traffic is left there for `tshark`, with the
//! expected layers in `captures/interop/`. The test of their client releasing
//! leaves none: `tshark` 4.2 cannot decode one of the requests that client
//! sends.

use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tase2_ber::Oid;
use tase2_osi::association::{Association, AssociationConfig, OsiAddress, Received};
use tase2_osi::capture::{Direction, PcapWriter, Tap};
use tase2_osi::{Layer, OsiError};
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

/// The names libIEC61850's client uses unless told otherwise. Its selectors are
/// our defaults.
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

/// libIEC61850's example server.
struct Server {
    peer: Peer,
    port: u16,
}

impl Server {
    async fn start() -> Self {
        let port = free_port().await;
        let child = Command::new(example("server_example_basic_io/server_example_basic_io"))
            .arg(port.to_string())
            .stdout(Stdio::null())
            .spawn()
            .expect("the example server does not start");
        Self {
            peer: Peer(child),
            port,
        }
    }

    async fn connect(&self) -> (Tapped, Capture) {
        for _ in 0..100 {
            if let Ok(stream) = TcpStream::connect(("127.0.0.1", self.port)).await {
                return tapped(stream, Direction::FromInitiator);
            }
            sleep(Duration::from_millis(50)).await;
        }
        panic!("the example server does not listen");
    }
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

async fn identify_conclude_and_release(mut association: Association<Tapped>) {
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
}

#[tokio::test]
#[ignore = "needs libIEC61850"]
async fn their_server_accepts_data_and_a_release() {
    let server = Server::start().await;
    let (stream, capture) = server.connect().await;
    identify_conclude_and_release(associate(stream).await).await;
    save("libiec61850-server.pcap", &capture);
}

#[tokio::test]
#[ignore = "needs libIEC61850"]
async fn their_server_takes_an_abort() {
    let mut server = Server::start().await;
    let (stream, capture) = server.connect().await;
    associate(stream).await.abort().await;
    save("libiec61850-server-abort.pcap", &capture);

    // The server is still there for the next association.
    assert!(
        server.peer.0.try_wait().unwrap().is_none(),
        "the server ended"
    );
    let (stream, _) = server.connect().await;
    identify_conclude_and_release(associate(stream).await).await;
}

/// Runs a client program of libIEC61850 against `serve`, which gets the
/// accepted TCP connection. Returns how it ended and what it printed.
async fn client<F>(
    program: &str,
    arguments: impl FnOnce(u16) -> Vec<String>,
    serve: impl FnOnce(TcpStream) -> F,
) -> (ExitStatus, String)
where
    F: Future<Output = ()>,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut peer = Peer(
        Command::new(example(program))
            .args(arguments(port))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("the client does not start"),
    );
    // Drained while the client runs, so that it can never block on a full pipe.
    let mut stdout = peer.0.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut output = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stdout, &mut output);
        String::from_utf8_lossy(&output).into_owned()
    });
    let (stream, _) = timeout(PATIENCE, listener.accept())
        .await
        .expect("the client does not connect")
        .unwrap();
    timeout(3 * PATIENCE, serve(stream))
        .await
        .expect("the client stopped talking");

    for _ in 0..200 {
        if let Some(status) = peer.0.try_wait().unwrap() {
            return (status, reader.join().unwrap());
        }
        sleep(Duration::from_millis(50)).await;
    }
    panic!("the client does not end");
}

/// `mms_utility` asking for our identity.
fn identify_arguments(port: u16) -> Vec<String> {
    ["-h", "127.0.0.1", "-p", &port.to_string(), "-i"]
        .map(str::to_owned)
        .to_vec()
}

/// The invoke id of a confirmed request, as encoded.
fn invoke_id(request: &[u8]) -> &[u8] {
    let [0xa0, _, 0x02, length, rest @ ..] = request else {
        panic!("not a confirmed request: {request:02x?}");
    };
    &rest[..usize::from(*length)]
}

async fn accept(stream: Tapped) -> Association<Tapped> {
    let incoming = Association::accept(stream, &called_config())
        .await
        .expect("their association request");
    assert_eq!(incoming.request().first(), Some(&0xa8));
    incoming.accept(INITIATE_RESPONSE).await.unwrap()
}

/// `mms_utility` closes the connection after the answer: it neither concludes
/// nor releases.
#[tokio::test]
#[ignore = "needs libIEC61850"]
async fn their_client_associates_with_us_and_gets_an_identity() {
    let (status, output) = client(
        "mms_utility/mms_utility",
        identify_arguments,
        |stream| async move {
            let (stream, capture) = tapped(stream, Direction::FromResponder);
            let mut association = accept(stream).await;
            loop {
                match association.recv().await {
                    Ok(Received::Data(request)) => {
                        let id = invoke_id(&request);
                        assert!(request.ends_with(&[0x82, 0x00]), "{request:02x?}");
                        // Vendor "Tie", model "Gate", revision "1".
                        let identity = b"\xa2\x0e\x80\x03Tie\x81\x04Gate\x82\x011";
                        let length = 2 + id.len() + identity.len();
                        let mut answer = vec![0xa1, length as u8, 0x02, id.len() as u8];
                        answer.extend_from_slice(id);
                        answer.extend_from_slice(identity);
                        association.send(&answer).await.unwrap();
                    }
                    Err(OsiError::Closed) => break,
                    other => panic!("{other:?}"),
                }
            }
            save("libiec61850-client.pcap", &capture);
        },
    )
    .await;
    assert!(status.success(), "{output}");
    for expected in ["Tie", "Gate"] {
        assert!(output.contains(expected), "{output}");
    }
}

/// The asynchronous example client reads all kinds of things, which we reject,
/// and then concludes and releases.
#[tokio::test]
#[ignore = "needs libIEC61850"]
async fn their_client_releases_the_association() {
    let arguments = |port: u16| vec!["127.0.0.1".to_owned(), port.to_string()];
    client(
        "iec61850_client_example_async/client_example_async",
        arguments,
        |stream| async move {
            let (stream, _) = tapped(stream, Direction::FromResponder);
            let mut association = accept(stream).await;
            let mut released = false;
            loop {
                match association.recv().await {
                    Ok(Received::Data(request)) if request == CONCLUDE_REQUEST => {
                        association.send(CONCLUDE_RESPONSE).await.unwrap();
                    }
                    Ok(Received::Data(request)) => {
                        // A reject: the service is not one we offer.
                        let id = invoke_id(&request);
                        let mut answer = vec![0xa4, 5 + id.len() as u8, 0x80, id.len() as u8];
                        answer.extend_from_slice(id);
                        answer.extend_from_slice(&[0x81, 0x01, 0x01]);
                        association.send(&answer).await.unwrap();
                    }
                    Ok(Received::ReleaseRequest) => {
                        association.release_response().await.unwrap();
                        released = true;
                    }
                    Err(OsiError::Closed) => break,
                    other => panic!("{other:?}"),
                }
            }
            assert!(released, "the client closed without releasing");
        },
    )
    .await;
}

#[tokio::test]
#[ignore = "needs libIEC61850"]
async fn their_client_is_refused_over_a_wrong_ap_title() {
    let (status, output) = client(
        "mms_utility/mms_utility",
        identify_arguments,
        |stream| async move {
            let mut config = called_config();
            config.local.ap_title = Some(Oid::new(&[1, 1, 999, 7]).unwrap());
            let (stream, capture) = tapped(stream, Direction::FromResponder);
            let error = Association::accept(stream, &config).await.unwrap_err();
            let OsiError::Refused {
                layer: Layer::Acse,
                reason,
            } = &error
            else {
                panic!("{error}");
            };
            assert!(reason.contains("called AP title"), "{reason}");
            // That the refusal went out shows in the expected layers.
            save("libiec61850-client-refused.pcap", &capture);
        },
    )
    .await;
    assert!(!status.success(), "{output}");
}
