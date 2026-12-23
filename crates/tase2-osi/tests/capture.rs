//! Writes the traffic of our own connections as PCAP files, for `tshark` to
//! decode (`scripts/check-pcap.sh`).
//!
//! With `TIEGATE_PCAP_DIR` set, the files are left there: the clean ones in the
//! directory itself, the deliberately damaged one in `damaged/`.

use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use tase2_ber::Oid;
use tase2_osi::association::{Association, AssociationConfig, OsiAddress, Received};
use tase2_osi::capture::{Direction, PcapWriter, Tap};
use tokio::io::DuplexStream;

// Small but complete MMS messages, so that the analyser has something real to
// decode. Initiate request and response, then an identify exchange.
const INITIATE_REQUEST: &[u8] = &[
    0xa8, 0x26, 0x80, 0x03, 0x00, 0xfd, 0xe8, 0x81, 0x01, 0x05, 0x82, 0x01, 0x05, 0x83, 0x01, 0x05,
    0xa4, 0x16, 0x80, 0x01, 0x01, 0x81, 0x03, 0x05, 0xf1, 0x00, 0x82, 0x0c, 0x03, 0xee, 0x1c, 0x00,
    0x00, 0x04, 0x08, 0x00, 0x00, 0x79, 0xef, 0x18,
];
const INITIATE_RESPONSE: &[u8] = &[
    0xa9, 0x26, 0x80, 0x03, 0x00, 0xfd, 0xe8, 0x81, 0x01, 0x05, 0x82, 0x01, 0x05, 0x83, 0x01, 0x05,
    0xa4, 0x16, 0x80, 0x01, 0x01, 0x81, 0x03, 0x05, 0xf1, 0x00, 0x82, 0x0c, 0x03, 0xee, 0x1c, 0x00,
    0x00, 0x04, 0x08, 0x00, 0x00, 0x79, 0xef, 0x18,
];
const IDENTIFY_REQUEST: &[u8] = &[0xa0, 0x05, 0x02, 0x01, 0x01, 0x82, 0x00];
const IDENTIFY_RESPONSE: &[u8] = &[
    0xa1, 0x0e, 0x02, 0x01, 0x01, 0xa2, 0x09, 0x80, 0x01, 0x41, 0x81, 0x01, 0x42, 0x82, 0x01, 0x43,
];

type Capture = Arc<Mutex<PcapWriter<Vec<u8>>>>;
type Tapped = Tap<DuplexStream, Vec<u8>>;

fn address(arc: u32, selector: u8) -> OsiAddress {
    OsiAddress {
        t_selector: vec![0, selector],
        s_selector: vec![0, selector],
        p_selector: vec![0, 0, 0, selector],
        ap_title: Some(Oid::new(&[1, 1, 999, arc]).unwrap()),
        ae_qualifier: Some(i64::from(selector)),
    }
}

fn configs() -> (AssociationConfig, AssociationConfig) {
    let caller = AssociationConfig {
        local: address(1, 1),
        remote: address(2, 2),
        ..AssociationConfig::default()
    };
    let called = AssociationConfig {
        local: address(2, 2),
        remote: address(1, 1),
        ..AssociationConfig::default()
    };
    (caller, called)
}

/// A connection whose traffic is recorded at the caller's end.
fn tapped() -> (Tapped, DuplexStream, Capture) {
    let (left, right) = tokio::io::duplex(1024);
    let capture = Arc::new(Mutex::new(PcapWriter::new(Vec::new()).unwrap()));
    let tap = Tap::new(left, Arc::clone(&capture), Direction::FromInitiator);
    (tap, right, capture)
}

/// Checks that something was recorded and leaves the file if asked to.
fn save(name: &str, capture: &Capture) {
    let capture = capture.lock().unwrap();
    let bytes = capture.get_ref();
    // More than the file header.
    assert!(bytes.len() > 24, "{name} is empty");
    let Some(directory) = std::env::var_os("TIEGATE_PCAP_DIR") else {
        return;
    };
    let path = std::path::Path::new(&directory).join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

async fn establish(
    caller: &AssociationConfig,
    called: &AssociationConfig,
) -> (Association<Tapped>, Association<DuplexStream>, Capture) {
    let (left, right, capture) = tapped();
    let answer = async {
        let incoming = Association::accept(right, called).await.unwrap();
        incoming.accept(INITIATE_RESPONSE).await.unwrap()
    };
    let (caller, called) =
        tokio::join!(Association::connect(left, caller, INITIATE_REQUEST), answer);
    (caller.unwrap().0, called, capture)
}

async fn identify(caller: &mut Association<Tapped>, called: &mut Association<DuplexStream>) {
    let (sent, received) = tokio::join!(caller.send(IDENTIFY_REQUEST), called.recv());
    sent.unwrap();
    assert_eq!(received.unwrap(), Received::Data(IDENTIFY_REQUEST.to_vec()));
    let (sent, received) = tokio::join!(called.send(IDENTIFY_RESPONSE), caller.recv());
    sent.unwrap();
    assert_eq!(
        received.unwrap(),
        Received::Data(IDENTIFY_RESPONSE.to_vec())
    );
}

#[tokio::test]
async fn an_association_with_data_and_release() {
    let (caller_config, called_config) = configs();
    let (mut caller, mut called, capture) = establish(&caller_config, &called_config).await;
    identify(&mut caller, &mut called).await;
    caller.release_request().await.unwrap();
    assert_eq!(called.recv().await.unwrap(), Received::ReleaseRequest);
    called.release_response().await.unwrap();
    assert_eq!(caller.recv().await.unwrap(), Received::ReleaseResponse);
    save("association.pcap", &capture);
}

#[tokio::test]
async fn an_abort_from_either_side() {
    let (caller_config, called_config) = configs();
    let (caller, mut called, capture) = establish(&caller_config, &called_config).await;
    let (_, received) = tokio::join!(caller.abort(), called.recv());
    assert!(matches!(received, Ok(Received::Abort { .. })));
    save("abort-by-caller.pcap", &capture);

    let (mut caller, called, capture) = establish(&caller_config, &called_config).await;
    let (_, received) = tokio::join!(called.abort(), caller.recv());
    assert!(matches!(received, Ok(Received::Abort { .. })));
    save("abort-by-called.pcap", &capture);
}

#[tokio::test]
async fn refusals_on_every_layer() {
    type Change = fn(&mut AssociationConfig);
    let changes: [(&str, Change); 4] = [
        ("refused-transport.pcap", |c| c.remote.t_selector = vec![9]),
        ("refused-session.pcap", |c| c.remote.s_selector = vec![9]),
        ("refused-presentation.pcap", |c| {
            c.remote.p_selector = vec![9];
        }),
        ("refused-acse.pcap", |c| {
            c.remote.ap_title = Some(Oid::new(&[1, 1, 999, 9]).unwrap());
        }),
    ];
    for (name, change) in changes {
        let (mut caller, called) = configs();
        change(&mut caller);
        let (left, right, capture) = tapped();
        let (caller, called) = tokio::join!(
            Association::connect(left, &caller, INITIATE_REQUEST),
            Association::accept(right, &called)
        );
        assert!(caller.is_err() && called.is_err(), "{name}");
        save(name, &capture);
    }
}

#[tokio::test]
async fn a_message_split_into_several_packets() {
    let (mut caller_config, mut called_config) = configs();
    caller_config.tpdu_size = 128;
    called_config.tpdu_size = 128;
    let (mut caller, mut called, capture) = establish(&caller_config, &called_config).await;

    // An identify response with a vendor name of 400 characters.
    let mut long = vec![
        0xa1, 0x82, 0x01, 0xa1, 0x02, 0x01, 0x01, 0xa2, 0x82, 0x01, 0x9a, 0x80, 0x82, 0x01, 0x90,
    ];
    long.resize(long.len() + 400, b'A');
    long.extend_from_slice(&[0x81, 0x01, 0x42, 0x82, 0x01, 0x43]);
    let (sent, received) = tokio::join!(caller.send(IDENTIFY_REQUEST), called.recv());
    sent.unwrap();
    received.unwrap();
    let (sent, received) = tokio::join!(called.send(&long), caller.recv());
    sent.unwrap();
    assert_eq!(received.unwrap(), Received::Data(long.clone()));
    save("segmented.pcap", &capture);
}

#[tokio::test]
async fn a_damaged_message_for_the_check_to_find() {
    let (caller_config, called_config) = configs();
    let (mut caller, mut called, capture) = establish(&caller_config, &called_config).await;
    identify(&mut caller, &mut called).await;
    // A data message whose presentation part claims far more than is there.
    let damaged = [
        3, 0, 0, 16, 2, 0xf0, 0x80, 0x01, 0x00, 0x01, 0x00, 0x61, 0x84, 0x7f, 0xff, 0xff,
    ];
    capture
        .lock()
        .unwrap()
        .record(Direction::FromInitiator, &damaged, SystemTime::now())
        .unwrap();
    save("damaged/damaged.pcap", &capture);
}
