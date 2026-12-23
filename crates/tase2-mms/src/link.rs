//! Opens an MMS association: the initiate exchange inside the setup of the
//! association below.

use tase2_osi::OsiError;
use tase2_osi::acse::Diagnostic;
use tase2_osi::association::{Association, AssociationConfig, Incoming};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::initiate::{Initiate, Limits, Negotiated};
use crate::pdu::Pdu;
use crate::{MmsError, ServiceError};

/// An open association and what was agreed for it.
#[derive(Debug)]
pub struct Link<S> {
    pub association: Association<S>,
    pub negotiated: Negotiated,
}

/// Starts an association. `limits.max_message` also bounds what we accept.
pub async fn connect<S>(
    stream: S,
    config: &AssociationConfig,
    limits: &Limits,
) -> Result<Link<S>, MmsError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let config = AssociationConfig {
        max_message: limits.capped().max_message,
        ..config.clone()
    };
    let proposal = Initiate::propose(limits);
    let request = Pdu::InitiateRequest(proposal.clone()).encode();
    let (association, response) = Association::connect(stream, &config, &request)
        .await
        .map_err(refusal)?;
    let negotiated = match Pdu::decode(&response) {
        Ok(Pdu::InitiateResponse(response)) => proposal.agree(&response, limits),
        Ok(_) => Err(MmsError::Protocol(
            "the association was accepted without an initiate response".to_owned(),
        )),
        Err(error) => Err(error),
    };
    match negotiated {
        Ok(negotiated) => Ok(Link {
            association,
            negotiated,
        }),
        Err(error) => {
            association.abort().await;
            Err(error)
        }
    }
}

/// Answers an association the peer asks for.
pub async fn accept<S>(incoming: Incoming<S>, limits: &Limits) -> Result<Link<S>, MmsError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // We cannot promise more than the association was set up to receive.
    let limits = Limits {
        max_message: limits.max_message.min(incoming.max_message()),
        ..*limits
    };
    let answer = match Pdu::decode(incoming.request()) {
        Ok(Pdu::InitiateRequest(request)) => request.answer(&limits),
        Ok(_) => Err(MmsError::Protocol(
            "asked for an association without an initiate request".to_owned(),
        )),
        Err(error) => Err(error),
    };
    match answer {
        Ok((response, negotiated)) => {
            let response = Pdu::InitiateResponse(response).encode();
            let association = incoming.accept(&response).await?;
            Ok(Link {
                association,
                negotiated,
            })
        }
        Err(error) => {
            let refusal = Pdu::InitiateError(ServiceError {
                class: ServiceError::INITIATE,
                code: 0,
            });
            // The peer may be gone already; our reason still counts.
            let _ = incoming
                .refuse(Diagnostic::User(1), Some(&refusal.encode()))
                .await;
            Err(error)
        }
    }
}

/// A refusal of the association that carries the reason of MMS.
fn refusal(error: OsiError) -> MmsError {
    if let OsiError::Rejected { response, .. } = &error
        && let Ok(Pdu::InitiateError(reason)) = Pdu::decode(response)
    {
        return MmsError::Refused(reason);
    }
    MmsError::Osi(error)
}
