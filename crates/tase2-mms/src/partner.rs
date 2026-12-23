//! What the partner may ask of us. TieGate offers no data: identify and
//! conclude are answered, everything else is rejected cleanly.

use tase2_ber::{Class, Reader, Tag};

use crate::RejectReason;
use crate::identify::{self, Identity};
use crate::pdu::{CONFIRMED_REQUEST, MESSAGE_DEPTH, Pdu, REJECT};

/// The answer to a PDU of the partner, or `None` if it needs none. Responses to
/// our own requests are not for this function.
pub fn answer(pdu: &Pdu, identity: &Identity) -> Option<Pdu> {
    match pdu {
        Pdu::ConfirmedRequest {
            invoke_id,
            modifiers,
            service,
        } => Some(if *modifiers {
            Pdu::Reject {
                invoke_id: Some(*invoke_id),
                reason: RejectReason::UNRECOGNIZED_MODIFIER,
            }
        } else if service.number == identify::SERVICE {
            Pdu::ConfirmedResponse {
                invoke_id: *invoke_id,
                service: identity.response(),
            }
        } else {
            Pdu::Reject {
                invoke_id: Some(*invoke_id),
                reason: RejectReason::UNRECOGNIZED_SERVICE,
            }
        }),
        Pdu::ConcludeRequest => Some(Pdu::ConcludeResponse),
        // We answer at once, so there is never anything left to cancel.
        Pdu::CancelRequest(invoke_id) => Some(Pdu::Reject {
            invoke_id: Some(*invoke_id),
            reason: RejectReason::NOTHING_TO_CANCEL,
        }),
        // Answers to a cancel, which we never send.
        Pdu::Other(6 | 7) => None,
        // A second initiate and the like.
        Pdu::InitiateRequest(_) | Pdu::Other(_) => Some(Pdu::Reject {
            invoke_id: None,
            reason: RejectReason::UNKNOWN_PDU_TYPE,
        }),
        Pdu::ConfirmedResponse { .. }
        | Pdu::ConfirmedError { .. }
        | Pdu::Unconfirmed(_)
        | Pdu::Reject { .. }
        | Pdu::InitiateResponse(_)
        | Pdu::InitiateError(_)
        | Pdu::ConcludeResponse
        | Pdu::ConcludeError(_) => None,
    }
}

/// The answer to a message that [`Pdu::decode`] cannot read, or `None` if it
/// gets none: a reject is never rejected, or two sides could go on forever. A
/// request that still shows its invoke id is rejected by that id, so the peer
/// does not wait for it.
pub fn invalid(message: &[u8]) -> Option<Pdu> {
    // The tag alone says whether it is a reject, however damaged the rest is.
    let tag = Reader::new(message).peek_tag().ok().flatten();
    if tag.is_some_and(|tag| tag.class == Class::Context && tag.number == REJECT) {
        return None;
    }
    let mut invoke_id = None;
    if let Ok(pdu) = Reader::with_max_depth(message, MESSAGE_DEPTH).read()
        && pdu.tag.class == Class::Context
        && pdu.tag.number == CONFIRMED_REQUEST
    {
        invoke_id = pdu
            .children()
            .ok()
            .and_then(|mut fields| fields.expect(Tag::INTEGER).ok()?.as_u32().ok());
    }
    Some(Pdu::Reject {
        invoke_id,
        reason: RejectReason::INVALID_PDU,
    })
}
