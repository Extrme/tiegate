//! The task of an association against a peer we script message by message. The
//! clock is paused, so times are exact and tests do not wait.

use std::time::Duration;

use tase2_mms::connection::{self, Connection, Handle, Options};
use tase2_mms::data::Data;
use tase2_mms::identify::{self, Identity};
use tase2_mms::initiate::Limits;
use tase2_mms::link::{self, Link};
use tase2_mms::pdu::{Pdu, Service};
use tase2_mms::report::{InformationReport, report_service};
use tase2_mms::variable::{ObjectName, Variables};
use tase2_mms::{MmsError, RejectReason, ServiceError};
use tase2_osi::association::{Association, AssociationConfig, Received};
use tokio::io::DuplexStream;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};

const SECOND: Duration = Duration::from_secs(1);

/// A connection of ours and, on the other side, the bare link of the peer.
async fn open(peer_limits: Limits, options: Options) -> (Connection, Link<DuplexStream>) {
    open_over(1 << 20, peer_limits, options).await
}

/// The same over a pipe that holds `room` bytes.
async fn open_over(
    room: usize,
    peer_limits: Limits,
    options: Options,
) -> (Connection, Link<DuplexStream>) {
    let (left, right) = tokio::io::duplex(room);
    let config = AssociationConfig::default();
    let answer = async {
        let incoming = Association::accept(right, &config).await.unwrap();
        link::accept(incoming, &peer_limits).await.unwrap()
    };
    let limits = Limits::default();
    let (ours, peer) = tokio::join!(link::connect(left, &config, &limits), answer);
    (connection::spawn(ours.unwrap(), options), peer)
}

async fn next(peer: &mut Link<DuplexStream>) -> Pdu {
    match peer.association.recv().await.unwrap() {
        Received::Data(message) => Pdu::decode(&message).unwrap(),
        other => panic!("{other:?}"),
    }
}

async fn send(peer: &mut Link<DuplexStream>, pdu: Pdu) {
    peer.association.send(&pdu.encode()).await.unwrap();
}

/// A read request that can be told apart by `mark`.
fn marked(mark: u8) -> Service {
    Service::primitive(4, vec![mark])
}

/// The invoke id and mark of the next request the peer gets.
async fn request(peer: &mut Link<DuplexStream>) -> (u32, u8) {
    let Pdu::ConfirmedRequest {
        invoke_id, service, ..
    } = next(peer).await
    else {
        panic!("not a request");
    };
    (invoke_id, service.content[0])
}

async fn answer(peer: &mut Link<DuplexStream>, (invoke_id, mark): (u32, u8)) {
    let service = marked(mark);
    send(peer, Pdu::ConfirmedResponse { invoke_id, service }).await;
}

/// A report that can be told apart by `mark`.
fn report(mark: i64) -> InformationReport {
    InformationReport {
        variables: Variables::List(ObjectName::Vmd("set".into())),
        results: vec![Ok(Data::Integer(mark))],
    }
}

fn unconfirmed(report: &InformationReport) -> Pdu {
    Pdu::Unconfirmed(report_service(report))
}

fn ask(handle: &Handle, mark: u8) -> JoinHandle<Result<Service, MmsError>> {
    let handle = handle.clone();
    tokio::spawn(async move { handle.request(marked(mark)).await })
}

#[tokio::test(start_paused = true)]
async fn reordered_late_and_missing_answers_reach_nobody_else() {
    let (connection, mut peer) = open(Limits::default(), Options::default()).await;
    let callers: Vec<_> = (0..5).map(|mark| ask(&connection.handle, mark)).collect();
    let mut requests = Vec::new();
    for _ in 0..5 {
        requests.push(request(&mut peer).await);
    }
    requests.sort_by_key(|&(_, mark)| mark);

    for mark in [3, 1, 4] {
        answer(&mut peer, requests[mark]).await;
    }
    // An invoke id nobody has used.
    answer(&mut peer, (9999, 9)).await;
    // Request 0 is never answered, request 2 too late.
    sleep(11 * SECOND).await;
    answer(&mut peer, requests[2]).await;

    for (mark, caller) in callers.into_iter().enumerate() {
        let result = timeout(SECOND, caller).await.expect("hanging").unwrap();
        if mark == 0 || mark == 2 {
            assert!(
                matches!(result, Err(MmsError::Timeout)),
                "{mark}: {result:?}"
            );
        } else {
            assert_eq!(result.unwrap(), marked(mark as u8), "{mark}");
        }
    }

    // And the association goes on.
    let caller = ask(&connection.handle, 7);
    let asked = request(&mut peer).await;
    answer(&mut peer, asked).await;
    assert_eq!(caller.await.unwrap().unwrap(), marked(7));
}

#[tokio::test(start_paused = true)]
async fn no_more_requests_are_open_than_agreed() {
    let two = Limits {
        max_outstanding: 2,
        ..Limits::default()
    };
    let (connection, mut peer) = open(two, Options::default()).await;
    let callers: Vec<_> = (0..5).map(|mark| ask(&connection.handle, mark)).collect();

    let mut answered = 0;
    while answered < 5 {
        let mut open = vec![request(&mut peer).await];
        if answered < 4 {
            open.push(request(&mut peer).await);
        }
        assert!(
            timeout(SECOND, peer.association.recv()).await.is_err(),
            "more than two requests"
        );
        for asked in open {
            answer(&mut peer, asked).await;
            answered += 1;
        }
    }
    for (mark, caller) in callers.into_iter().enumerate() {
        assert_eq!(caller.await.unwrap().unwrap(), marked(mark as u8));
    }
}

#[tokio::test(start_paused = true)]
async fn the_end_of_the_connection_fails_every_caller_at_once() {
    let two = Limits {
        max_outstanding: 2,
        ..Limits::default()
    };
    let (connection, mut peer) = open(two, Options::default()).await;
    // Two go out, three still wait their turn.
    let callers: Vec<_> = (0..5).map(|mark| ask(&connection.handle, mark)).collect();
    request(&mut peer).await;
    request(&mut peer).await;

    let lost = Instant::now();
    drop(peer);
    for caller in callers {
        let result = caller.await.unwrap();
        assert!(matches!(result, Err(MmsError::Ended(_))), "{result:?}");
    }
    assert_eq!(lost.elapsed(), Duration::ZERO);
    assert!(connection.task.await.unwrap().is_err());
    let after = connection.handle.request(marked(0)).await;
    assert!(matches!(after, Err(MmsError::Ended(_))), "{after:?}");
}

#[tokio::test(start_paused = true)]
async fn identify_is_the_sign_of_life() {
    let (connection, mut peer) = open(Limits::default(), Options::default()).await;
    let start = Instant::now();
    for round in 1..=3 {
        let Pdu::ConfirmedRequest {
            invoke_id, service, ..
        } = next(&mut peer).await
        else {
            panic!("no identify");
        };
        assert_eq!(service, identify::request());
        assert_eq!(start.elapsed(), round * 30 * SECOND);
        let identity = Identity {
            vendor: "peer".to_owned(),
            model: "peer".to_owned(),
            revision: "1".to_owned(),
        };
        let service = identity.response();
        send(&mut peer, Pdu::ConfirmedResponse { invoke_id, service }).await;
    }

    // The next one stays unanswered: the connection is given up.
    next(&mut peer).await;
    let result = connection.task.await.unwrap();
    assert!(matches!(result, Err(MmsError::Ended(_))), "{result:?}");
    assert_eq!(start.elapsed(), 130 * SECOND);
    assert!(matches!(
        peer.association.recv().await.unwrap(),
        Received::Abort { .. }
    ));
}

#[tokio::test(start_paused = true)]
async fn concluding_waits_for_open_requests_and_releases() {
    let (connection, mut peer) = open(Limits::default(), Options::default()).await;
    let caller = ask(&connection.handle, 1);
    let asked = request(&mut peer).await;
    let handle = connection.handle.clone();
    let concluding = tokio::spawn(async move { handle.conclude().await });
    assert!(timeout(SECOND, peer.association.recv()).await.is_err());

    answer(&mut peer, asked).await;
    assert_eq!(next(&mut peer).await, Pdu::ConcludeRequest);
    send(&mut peer, Pdu::ConcludeResponse).await;
    assert_eq!(
        peer.association.recv().await.unwrap(),
        Received::ReleaseRequest
    );
    peer.association.release_response().await.unwrap();

    assert_eq!(caller.await.unwrap().unwrap(), marked(1));
    concluding.await.unwrap().unwrap();
    connection.task.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn dropping_the_last_handle_concludes() {
    let (connection, mut peer) = open(Limits::default(), Options::default()).await;
    drop(connection.handle);
    assert_eq!(next(&mut peer).await, Pdu::ConcludeRequest);
    // A peer that does not answer is not waited for forever.
    let start = Instant::now();
    let result = connection.task.await.unwrap();
    assert!(matches!(result, Err(MmsError::Timeout)), "{result:?}");
    assert_eq!(start.elapsed(), 10 * SECOND);
}

#[tokio::test(start_paused = true)]
async fn the_peer_is_answered_and_may_end_the_association() {
    let (connection, mut peer) = open(Limits::default(), Options::default()).await;
    let ask_us = |invoke_id, service| Pdu::ConfirmedRequest {
        invoke_id,
        modifiers: false,
        service,
    };

    send(&mut peer, ask_us(1, identify::request())).await;
    let Pdu::ConfirmedResponse { service, .. } = next(&mut peer).await else {
        panic!("no identity");
    };
    assert_eq!(Identity::from_response(&service).unwrap().vendor, "TieGate");
    send(&mut peer, ask_us(2, marked(0))).await;
    assert_eq!(
        next(&mut peer).await,
        Pdu::Reject {
            invoke_id: Some(2),
            reason: RejectReason::UNRECOGNIZED_SERVICE,
        }
    );
    // Not an MMS message at all.
    peer.association.send(&[0x05, 0x00]).await.unwrap();
    assert!(matches!(
        next(&mut peer).await,
        Pdu::Reject {
            invoke_id: None,
            ..
        }
    ));

    send(&mut peer, Pdu::ConcludeRequest).await;
    assert_eq!(next(&mut peer).await, Pdu::ConcludeResponse);
    peer.association.release_request().await.unwrap();
    assert_eq!(
        peer.association.recv().await.unwrap(),
        Received::ReleaseResponse
    );
    connection.task.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn errors_and_rejects_reach_their_caller() {
    let (connection, mut peer) = open(Limits::default(), Options::default()).await;
    let caller = ask(&connection.handle, 1);
    let (invoke_id, _) = request(&mut peer).await;
    let error = ServiceError { class: 7, code: 2 };
    send(&mut peer, Pdu::ConfirmedError { invoke_id, error }).await;
    let result = caller.await.unwrap();
    assert!(matches!(result, Err(MmsError::Service(e)) if e == error));

    let caller = ask(&connection.handle, 2);
    let (invoke_id, _) = request(&mut peer).await;
    let reason = RejectReason::UNRECOGNIZED_SERVICE;
    send(
        &mut peer,
        Pdu::Reject {
            invoke_id: Some(invoke_id),
            reason,
        },
    )
    .await;
    let result = caller.await.unwrap();
    assert!(matches!(result, Err(MmsError::Rejected(r)) if r == reason));

    // More than was agreed is not even sent.
    let huge = Service::primitive(4, vec![0; 70_000]);
    let result = connection.handle.request(huge).await;
    assert!(matches!(result, Err(MmsError::Protocol(_))), "{result:?}");
}

#[tokio::test(start_paused = true)]
async fn a_send_that_has_to_wait_does_not_stop_receiving() {
    let (mut connection, mut peer) =
        open_over(8 * 1024, Limits::default(), Options::default()).await;
    let start = Instant::now();
    // Both sides write more than the pipe holds, and the peer only reads once
    // its own message is out.
    let handle = connection.handle.clone();
    let large = Service::primitive(4, vec![1; 50_000]);
    let caller = tokio::spawn(async move { handle.request(large).await });
    let mut large_report = report(2);
    large_report.results = vec![Ok(Data::OctetString(vec![2; 50_000]))];
    send(&mut peer, unconfirmed(&large_report)).await;
    let Pdu::ConfirmedRequest { invoke_id, .. } = next(&mut peer).await else {
        panic!("no request");
    };
    let service = marked(1);
    send(&mut peer, Pdu::ConfirmedResponse { invoke_id, service }).await;

    assert_eq!(caller.await.unwrap().unwrap(), marked(1));
    assert_eq!(connection.reports.recv().await.unwrap(), large_report);
    assert_eq!(start.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn a_request_given_up_keeps_its_place_until_answered() {
    let one = Limits {
        max_outstanding: 1,
        ..Limits::default()
    };
    let (connection, mut peer) = open(one, Options::default()).await;
    let first = ask(&connection.handle, 1);
    let asked = request(&mut peer).await;
    let second = ask(&connection.handle, 2);
    assert!(matches!(first.await.unwrap(), Err(MmsError::Timeout)));

    // The peer still holds the first request.
    assert!(timeout(5 * SECOND, peer.association.recv()).await.is_err());
    answer(&mut peer, asked).await;
    let asked = request(&mut peer).await;
    answer(&mut peer, asked).await;
    assert_eq!(second.await.unwrap().unwrap(), marked(2));
}

#[tokio::test(start_paused = true)]
async fn a_peer_that_answers_nothing_loses_the_association() {
    let two = Limits {
        max_outstanding: 2,
        ..Limits::default()
    };
    let (connection, mut peer) = open(two, Options::default()).await;
    let start = Instant::now();
    let callers: Vec<_> = (0..3).map(|mark| ask(&connection.handle, mark)).collect();
    request(&mut peer).await;
    request(&mut peer).await;
    assert!(connection.task.await.unwrap().is_err());
    assert_eq!(start.elapsed(), 20 * SECOND);
    for caller in callers {
        assert!(caller.await.unwrap().is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn concluding_does_not_wait_behind_queued_requests() {
    let one = Limits {
        max_outstanding: 1,
        ..Limits::default()
    };
    let (connection, mut peer) = open(one, Options::default()).await;
    let callers: Vec<_> = (0..20).map(|mark| ask(&connection.handle, mark)).collect();
    let asked = request(&mut peer).await;
    let handle = connection.handle.clone();
    let concluding = tokio::spawn(async move { handle.conclude().await });
    sleep(SECOND).await;
    answer(&mut peer, asked).await;
    assert_eq!(next(&mut peer).await, Pdu::ConcludeRequest);
    send(&mut peer, Pdu::ConcludeResponse).await;
    assert_eq!(
        peer.association.recv().await.unwrap(),
        Received::ReleaseRequest
    );
    peer.association.release_response().await.unwrap();
    concluding.await.unwrap().unwrap();

    let mut answered = 0;
    for caller in callers {
        answered += usize::from(caller.await.unwrap().is_ok());
    }
    assert_eq!(answered, 1);
}

#[tokio::test(start_paused = true)]
async fn an_answer_we_cannot_read_reaches_its_caller_at_once() {
    let (connection, mut peer) = open(Limits::default(), Options::default()).await;
    let start = Instant::now();
    let caller = ask(&connection.handle, 1);
    let (invoke_id, _) = request(&mut peer).await;
    // A response without a service.
    let broken = [0xa1, 0x03, 0x02, 0x01, invoke_id as u8];
    peer.association.send(&broken).await.unwrap();
    let result = caller.await.unwrap();
    assert!(matches!(result, Err(MmsError::Protocol(_))), "{result:?}");
    assert_eq!(start.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn reports_nobody_will_read_are_counted_as_lost() {
    let (connection, mut peer) = open(Limits::default(), Options::default()).await;
    drop(connection.reports);
    let caller = ask(&connection.handle, 1);
    let asked = request(&mut peer).await;
    send(&mut peer, unconfirmed(&report(0))).await;
    // One that cannot even be read.
    peer.association.send(&[0xa3, 0x00]).await.unwrap();
    answer(&mut peer, asked).await;
    caller.await.unwrap().unwrap();
    assert_eq!(connection.handle.lost_reports(), 2);
}

#[tokio::test(start_paused = true)]
async fn every_report_that_cannot_be_decoded_is_counted() {
    let (mut connection, mut peer) = open(Limits::default(), Options::default()).await;
    let caller = ask(&connection.handle, 1);
    let asked = request(&mut peer).await;
    let damaged: [&[u8]; 2] = [
        // Lengths left open, and a wrong one inside.
        &[
            0xa3, 0x80, 0xa0, 0x80, 0xa1, 0x05, 0x80, 0x03, b's', b'e', b't', 0xa0, 0x7f, 0x85,
            0x01, 0x05, 0x00, 0x00, 0x00, 0x00,
        ],
        // The outer length is more than there is.
        &[0xa3, 0x20, 0xa0, 0x0c],
    ];
    for message in damaged {
        peer.association.send(message).await.unwrap();
    }
    // Readable as a message, but not as a report.
    send(&mut peer, Pdu::Unconfirmed(Service::primitive(0, vec![1]))).await;
    // Another unconfirmed service is no report at all.
    send(
        &mut peer,
        Pdu::Unconfirmed(Service::primitive(1, Vec::new())),
    )
    .await;
    send(&mut peer, unconfirmed(&report(7))).await;
    answer(&mut peer, asked).await;
    // The peer also gets rejects for the damaged ones, which we ignore here.
    caller.await.unwrap().unwrap();

    assert_eq!(connection.handle.lost_reports(), 3);
    assert_eq!(connection.reports.recv().await.unwrap(), report(7));
    assert!(connection.reports.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn settings_beyond_the_clock_are_cut_short() {
    let options = Options {
        keepalive: Duration::MAX,
        request_timeout: Duration::MAX,
        ..Options::default()
    };
    let (connection, mut peer) = open(Limits::default(), options).await;
    let caller = ask(&connection.handle, 1);
    let asked = request(&mut peer).await;
    answer(&mut peer, asked).await;
    caller.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn reports_never_hold_up_answers_and_losses_are_counted() {
    let options = Options {
        report_queue: 2,
        ..Options::default()
    };
    let (mut connection, mut peer) = open(Limits::default(), options).await;
    let caller = ask(&connection.handle, 1);
    let asked = request(&mut peer).await;
    for mark in 0..100_i64 {
        send(&mut peer, unconfirmed(&report(mark))).await;
    }
    answer(&mut peer, asked).await;

    assert_eq!(caller.await.unwrap().unwrap(), marked(1));
    assert_eq!(connection.handle.lost_reports(), 98);
    for mark in 0..2 {
        assert_eq!(connection.reports.recv().await.unwrap(), report(mark));
    }
}
