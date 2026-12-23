//! Writes the traffic of our own connections as PCAP files, for `tshark` to
//! decode (`scripts/check-pcap.sh`).
//!
//! With `TIEGATE_PCAP_DIR` set, the files are left there: the clean ones in the
//! directory itself, the deliberately damaged ones in `damaged/`. What `tshark`
//! has to see in each clean one, frame by frame, is in `captures/`.

use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use tase2_ber::Oid;
use tase2_osi::association::{Association, AssociationConfig, OsiAddress, Received};
use tase2_osi::capture::{Direction, PcapWriter, Tap};
use tokio::io::DuplexStream;

// Small but complete MMS messages, so that the analyser has something real to
// decode. Initiate request and response, then an identify exchange. The list
// of supported services names those TieGate uses: getNameList, identify, read,
// write, getVariableAccessAttributes, the three named variable list services,
// informationReport and conclude.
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
    write(name, capture.lock().unwrap().get_ref());
}

fn write(name: &str, bytes: &[u8]) {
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

/// A copy of `pcap` with one payload byte of one packet changed by `step`.
fn damaged_copy(pcap: &[u8], packet: usize, offset: usize, step: i8) -> Vec<u8> {
    /// The file header, the header of a record, and the IP and TCP headers.
    const FILE: usize = 24;
    const RECORD: usize = 16;
    const HEADERS: usize = 40;

    let mut copy = pcap.to_vec();
    let mut at = FILE;
    for _ in 0..packet {
        let length = u32::from_le_bytes(copy[at + 8..at + 12].try_into().unwrap());
        at += RECORD + length as usize;
    }
    let byte = &mut copy[at + RECORD + HEADERS + offset];
    *byte = byte.wrapping_add_signed(step);
    copy
}

/// The same exchange as in `association.pcap`, damaged in one place each. The
/// check has to object to every one of them.
#[tokio::test]
async fn damaged_messages_for_the_check_to_find() {
    let (caller_config, called_config) = configs();
    let (mut caller, mut called, capture) = establish(&caller_config, &called_config).await;
    identify(&mut caller, &mut called).await;
    caller.release_request().await.unwrap();
    assert_eq!(called.recv().await.unwrap(), Received::ReleaseRequest);
    called.release_response().await.unwrap();
    assert_eq!(caller.recv().await.unwrap(), Received::ReleaseResponse);
    let clean = capture.lock().unwrap().get_ref().clone();

    // Packet 3 is the accept: TPKT, COTP data, then the session PDU at 7.
    // Packet 4 is the identify request, with its PDV encoding tag at 18.
    for (name, packet, offset, step) in [
        ("tpkt-version", 3, 0, 1),
        ("tpkt-length", 3, 3, 1),
        ("session-length", 3, 8, -1),
        ("pdv-tag", 4, 18, 1),
    ] {
        let damaged = damaged_copy(&clean, packet, offset, step);
        write(&format!("damaged/{name}.pcap"), &damaged);
    }

    // And a data message whose presentation part claims far more than is there.
    let oversized = [
        3, 0, 0, 16, 2, 0xf0, 0x80, 0x01, 0x00, 0x01, 0x00, 0x61, 0x84, 0x7f, 0xff, 0xff,
    ];
    capture
        .lock()
        .unwrap()
        .record(Direction::FromInitiator, &oversized, SystemTime::now())
        .unwrap();
    save("damaged/presentation-length.pcap", &capture);
}
