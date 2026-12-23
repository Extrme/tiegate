//! MMS PDUs as a peer may send them, and our answers to them. What is read and
//! written again has to read the same.
#![no_main]

use libfuzzer_sys::fuzz_target;
use tase2_mms::identify::Identity;
use tase2_mms::initiate::Limits;
use tase2_mms::partner;
use tase2_mms::pdu::Pdu;

fuzz_target!(|data: &[u8]| {
    let _ = partner::invalid(data);
    let Ok(pdu) = Pdu::decode(data) else {
        return;
    };
    let identity = Identity {
        vendor: "v".to_owned(),
        model: "m".to_owned(),
        revision: "r".to_owned(),
    };
    if let Some(answer) = partner::answer(&pdu, &identity) {
        assert!(Pdu::decode(&answer.encode()).is_ok());
    }
    match &pdu {
        Pdu::InitiateRequest(request) => {
            let _ = request.answer(&Limits::default());
        }
        Pdu::InitiateResponse(response) => {
            let limits = Limits::default();
            let _ = tase2_mms::initiate::Initiate::propose(&limits).agree(response, &limits);
        }
        Pdu::ConfirmedResponse { service, .. } => {
            let _ = Identity::from_response(service);
        }
        _ => {}
    }
    // Modifiers and unknown kinds of PDU are read but not written again.
    if !matches!(
        pdu,
        Pdu::Other(_)
            | Pdu::ConfirmedRequest {
                modifiers: true,
                ..
            }
    ) {
        assert_eq!(Pdu::decode(&pdu.encode()).ok(), Some(pdu));
    }
});
