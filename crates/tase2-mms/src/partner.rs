//! What the partner may ask of us. TieGate offers no data: identify and
//! conclude are answered, everything else is rejected cleanly.

use crate::RejectReason;
use crate::identify::{self, Identity};
use crate::pdu::Pdu;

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
        // A second initiate, a cancel and the like.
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

/// The answer to a message that cannot be read at all.
pub fn invalid() -> Pdu {
    Pdu::Reject {
        invoke_id: None,
        reason: RejectReason::INVALID_PDU,
    }
}
