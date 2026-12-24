//! An MMS application association: Session, Presentation and ACSE, nested in
//! one message each way while it is set up, then an envelope around every MMS
//! message.
//!
//! Which side opened the TCP connection does not matter. `connect` starts the
//! association, `accept` waits for the peer to start it.

use std::collections::VecDeque;
use std::io;
use std::time::Duration;

use tase2_ber::Oid;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::timeout;

use crate::acse::{Aare, Aarq, Apdu, Diagnostic, Naming, UserInformation, mms_application_context};
use crate::advice::{self, Advice, hex, value};
use crate::cotp::{CotpConfig, CotpConnection};
use crate::presentation::{
    self, ContextProposal, Pdv, RESULT_ACCEPTANCE, RESULT_PROVIDER_REJECTION,
};
use crate::session::{
    ABORT_BY_USER, ABORT_PROTOCOL_ERROR, SessionConnect, Spdu, abort_reason, refusal_reason,
};
use crate::tpkt::TpktError;
use crate::{Layer, OsiError};

/// Session refusal "rejected by the called user, with data".
const REFUSED_BY_USER: u8 = 2;
/// Session refusal "session selector unknown".
const REFUSED_SELECTOR: u8 = 129;
/// Presentation provider reason "called presentation address unknown".
const ADDRESS_UNKNOWN: i64 = 3;
/// ACSE result "rejected permanently".
const REJECTED_PERMANENT: i64 = 1;
/// How long a peer that does not read may hold up an abort.
const ABORT_TIMEOUT: Duration = Duration::from_secs(2);

/// How one end of an association is addressed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsiAddress {
    pub t_selector: Vec<u8>,
    pub s_selector: Vec<u8>,
    pub p_selector: Vec<u8>,
    pub ap_title: Option<Oid>,
    pub ae_qualifier: Option<i64>,
}

impl Default for OsiAddress {
    fn default() -> Self {
        Self {
            t_selector: vec![0, 1],
            s_selector: vec![0, 1],
            p_selector: vec![0, 0, 0, 1],
            ap_title: None,
            ae_qualifier: None,
        }
    }
}

impl OsiAddress {
    fn naming(&self) -> Naming {
        Naming {
            ap_title: self.ap_title.clone(),
            ae_qualifier: self.ae_qualifier,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssociationConfig {
    pub local: OsiAddress,
    pub remote: OsiAddress,
    /// Largest transport packet we propose or accept.
    pub tpdu_size: usize,
    /// Largest message of the application we accept, not counting what the
    /// layers around it add.
    pub max_message: usize,
    /// Context numbers we propose when we start the association. When the peer
    /// starts it, its numbers are used.
    pub acse_context: i64,
    pub mms_context: i64,
}

impl Default for AssociationConfig {
    fn default() -> Self {
        Self {
            local: OsiAddress::default(),
            remote: OsiAddress::default(),
            tpdu_size: 8192,
            max_message: 64 * 1024,
            acse_context: 1,
            mms_context: 3,
        }
    }
}

/// Room in a transport message for what session, presentation and ACSE put
/// around a message of the application.
const ENVELOPE: usize = 512;

impl AssociationConfig {
    fn cotp(&self) -> CotpConfig {
        CotpConfig {
            local_tsap: self.local.t_selector.clone(),
            remote_tsap: self.remote.t_selector.clone(),
            tpdu_size: self.tpdu_size,
            max_tsdu: self.max_message.saturating_add(ENVELOPE),
        }
    }
}

/// What arrives on an open association.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Received {
    /// An MMS message.
    Data(Vec<u8>),
    /// The peer wants to release the association.
    ReleaseRequest,
    /// The peer confirms our release.
    ReleaseResponse,
    /// The peer aborted the association.
    Abort { detail: String },
}

#[derive(Debug)]
pub struct Association<S> {
    cotp: CotpConnection<S>,
    acse_context: i64,
    mms_context: i64,
    /// Further messages from the same packet.
    queued: VecDeque<Vec<u8>>,
    /// We are releasing, or the association is gone: no more data goes out.
    closing: bool,
}

/// An association the peer has asked for and that is not answered yet.
#[derive(Debug)]
pub struct Incoming<S> {
    association: Association<S>,
    local: OsiAddress,
    results: Vec<i64>,
    request: Vec<u8>,
    caller: Naming,
    max_message: usize,
}

/// What a readable association request holds.
struct Request {
    acse_context: i64,
    mms_context: i64,
    results: Vec<i64>,
    aarq: Aarq,
    mms: Vec<u8>,
}

/// Why a request is turned down before it reaches ACSE.
enum Rejection {
    Unreadable(OsiError),
    /// The session refusal reason to answer with, and why.
    Session(u8, String),
    Presentation(presentation::Reject, String),
}

impl From<OsiError> for Rejection {
    fn from(error: OsiError) -> Self {
        Rejection::Unreadable(error)
    }
}

fn refused(layer: Layer, reason: impl Into<String>) -> OsiError {
    OsiError::Refused {
        layer,
        reason: reason.into(),
    }
}

impl<S> Association<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn new(cotp: CotpConnection<S>, acse_context: i64, mms_context: i64) -> Self {
        Self {
            cotp,
            acse_context,
            mms_context,
            queued: VecDeque::new(),
            closing: false,
        }
    }

    /// Starts an association, carrying the MMS initiate request `request`.
    /// Returns the association and the peer's MMS answer.
    pub async fn connect(
        stream: S,
        config: &AssociationConfig,
        request: &[u8],
    ) -> Result<(Self, Vec<u8>), OsiError> {
        if config.acse_context == config.mms_context {
            return Err(OsiError::protocol(
                Layer::Presentation,
                "acse_context and mms_context have to differ",
            ));
        }
        let mut transport = None;
        let cotp = CotpConnection::connect_noting(stream, &config.cotp(), &mut transport)
            .await
            .map_err(|error| match error {
                OsiError::Refused { layer, reason } => {
                    advice::refused(layer, &reason, advice::for_transport(transport), config)
                }
                other => cut_off(other, Layer::Cotp, advice::for_transport(None), config),
            })?;
        let mut association = Self::new(cotp, config.acse_context, config.mms_context);

        let aarq = Apdu::Associate(Aarq {
            application_context: mms_application_context(),
            calling: config.local.naming(),
            called: config.remote.naming(),
            user_information: Some(UserInformation {
                context: config.mms_context,
                data: request.to_vec(),
            }),
        });
        let proposal = |id, abstract_syntax| ContextProposal {
            id,
            abstract_syntax,
            transfer_syntaxes: vec![presentation::ber_transfer_syntax()],
        };
        let connect = presentation::Connect {
            calling_selector: Some(config.local.p_selector.clone()),
            called_selector: Some(config.remote.p_selector.clone()),
            contexts: vec![
                proposal(config.acse_context, presentation::acse_abstract_syntax()),
                proposal(config.mms_context, presentation::mms_abstract_syntax()),
            ],
            user_data: vec![Pdv {
                context: config.acse_context,
                data: aarq.encode(),
            }],
        };
        let spdu = Spdu::Connect(SessionConnect {
            calling_selector: Some(config.local.s_selector.clone()),
            called_selector: Some(config.remote.s_selector.clone()),
            user_data: connect.encode(),
            ..SessionConnect::default()
        });
        // From here on the peer has accepted our T selector. If it breaks off
        // without a reason, anything above that may be the cause.
        let broken_off = |error| cut_off(error, Layer::Session, advice::after_transport(), config);
        association.send_spdu(&spdu).await.map_err(broken_off)?;

        let reply = match association.recv_spdu().await {
            Ok(reply) => reply,
            Err(error) => {
                if is_unreadable(&error) {
                    association.give_up(ABORT_PROTOCOL_ERROR).await;
                }
                return Err(broken_off(error));
            }
        };
        match reply {
            Spdu::Accept(accept) => {
                let answer = match accept.unsupported() {
                    Some(code) => Err(refused(
                        Layer::Session,
                        format!(
                            "we cannot use the session the peer accepted: {} (no setting to change)",
                            refusal_reason(Some(code))
                        ),
                    )),
                    None => association.read_accept(config, &connect.contexts, &accept.user_data),
                };
                match answer {
                    Ok(answer) => Ok((association, answer)),
                    Err(error) => {
                        let flags = if is_unreadable(&error) {
                            ABORT_PROTOCOL_ERROR
                        } else {
                            ABORT_BY_USER
                        };
                        association.give_up(flags).await;
                        Err(error)
                    }
                }
            }
            Spdu::Refuse { reason, user_data } => {
                Err(refusal(config, &connect.contexts, reason, &user_data))
            }
            Spdu::Abort { flags, user_data } => Err(broken_off(OsiError::Aborted {
                layer: Layer::Session,
                detail: abort_detail(flags, &user_data),
            })),
            _ => {
                association.give_up(ABORT_PROTOCOL_ERROR).await;
                Err(OsiError::protocol(
                    Layer::Session,
                    "expected accept or refuse",
                ))
            }
        }
    }

    /// The MMS answer inside an accepting response.
    fn read_accept(
        &self,
        config: &AssociationConfig,
        proposed: &[ContextProposal],
        user_data: &[u8],
    ) -> Result<Vec<u8>, OsiError> {
        let accept = presentation::Accept::decode(user_data)?;
        check_contexts(config, proposed, &accept.results)?;
        let pdv = accept
            .user_data
            .iter()
            .find(|pdv| pdv.context == self.acse_context)
            .ok_or_else(|| OsiError::protocol(Layer::Presentation, "no ACSE answer"))?;
        let Apdu::AssociateResult(result) = Apdu::decode(&pdv.data)? else {
            return Err(OsiError::protocol(
                Layer::Acse,
                "expected an association response",
            ));
        };
        if result.result != 0 {
            return Err(acse_refusal(config, result));
        }
        if result.application_context != mms_application_context() {
            return Err(OsiError::protocol(
                Layer::Acse,
                "response with another application context",
            ));
        }
        if let Some(mismatch) = responder_mismatch(&config.remote, &result.responding) {
            return Err(refused(Layer::Acse, mismatch));
        }
        result
            .user_information
            .filter(|information| information.context == self.mms_context)
            .map(|information| information.data)
            .ok_or_else(|| OsiError::protocol(Layer::Acse, "response without an MMS answer"))
    }

    /// Waits for the peer to start an association. A request that cannot be
    /// taken is answered on the layer it concerns.
    pub async fn accept(stream: S, config: &AssociationConfig) -> Result<Incoming<S>, OsiError> {
        let cotp = CotpConnection::accept(stream, &config.cotp()).await?;
        let mut association = Self::new(cotp, 0, 0);
        let spdu = association.recv_spdu().await;
        let request = match spdu
            .map_err(Rejection::from)
            .and_then(|spdu| read_request(spdu, &config.local))
        {
            Ok(request) => request,
            Err(rejection) => return Err(association.reject(rejection).await),
        };
        association.acse_context = request.acse_context;
        association.mms_context = request.mms_context;

        let mismatch = if request.aarq.application_context != mms_application_context() {
            Some((
                Diagnostic::CONTEXT_NOT_SUPPORTED,
                format!(
                    "it sent {}; no setting to change",
                    request.aarq.application_context
                ),
            ))
        } else {
            naming_mismatch(
                &config.local,
                &config.remote,
                &request.aarq.called,
                &request.aarq.calling,
            )
        };
        let incoming = Incoming {
            association,
            local: config.local.clone(),
            results: request.results,
            request: request.mms,
            caller: request.aarq.calling,
            max_message: config.max_message,
        };
        match mismatch {
            Some((diagnostic, detail)) => {
                // The peer may be gone already; the reason still counts.
                let _ = incoming.refuse(diagnostic, None).await;
                Err(refused(
                    Layer::Acse,
                    format!("{} ({detail})", diagnostic.describe()),
                ))
            }
            None => Ok(incoming),
        }
    }

    /// Answers a request that is turned down and returns why. A failure to
    /// send the answer is not reported in place of the reason.
    async fn reject(mut self, rejection: Rejection) -> OsiError {
        match rejection {
            Rejection::Unreadable(error) => {
                if is_unreadable(&error) {
                    self.give_up(ABORT_PROTOCOL_ERROR).await;
                }
                error
            }
            Rejection::Session(code, reason) => {
                let refuse = Spdu::Refuse {
                    reason: Some(code),
                    user_data: Vec::new(),
                };
                let _ = self.send_spdu(&refuse).await;
                refused(Layer::Session, reason)
            }
            Rejection::Presentation(reject, reason) => {
                let _ = self.refuse_presentation(&reject).await;
                refused(Layer::Presentation, reason)
            }
        }
    }

    async fn refuse_presentation(&mut self, reject: &presentation::Reject) -> Result<(), OsiError> {
        self.send_spdu(&Spdu::Refuse {
            reason: Some(REFUSED_BY_USER),
            user_data: reject.encode(),
        })
        .await
    }

    /// Sends one MMS message.
    ///
    /// Not cancel safe: see [`CotpConnection::send`]. Fails once we have asked
    /// for or confirmed a release, or the association has ended.
    pub async fn send(&mut self, message: &[u8]) -> Result<(), OsiError> {
        let spdu = self.data_spdu(message)?;
        self.send_spdu(&spdu).await
    }

    /// Puts one MMS message in line without waiting. It is written while
    /// [`recv`](Self::recv) waits, or by the next [`send`](Self::send): a peer
    /// that is slow to read does not stop us from reading. The caller bounds
    /// what piles up, see [`unsent`](Self::unsent).
    pub fn queue(&mut self, message: &[u8]) -> Result<(), OsiError> {
        let spdu = self.data_spdu(message)?;
        self.cotp.queue(&spdu.encode()?)
    }

    /// Bytes of queued messages that are not written yet.
    pub fn unsent(&self) -> usize {
        self.cotp.unsent()
    }

    fn data_spdu(&self, message: &[u8]) -> Result<Spdu, OsiError> {
        if self.closing {
            return Err(OsiError::protocol(
                Layer::Session,
                "the association is being released or has ended",
            ));
        }
        Ok(Spdu::Data(envelope(self.mms_context, message)))
    }

    /// Receives the next message or event. A closed connection is
    /// [`OsiError::Closed`].
    ///
    /// Cancel safe. After a protocol error the caller should [`abort`].
    ///
    /// [`abort`]: Association::abort
    pub async fn recv(&mut self) -> Result<Received, OsiError> {
        loop {
            if let Some(message) = self.queued.pop_front() {
                return Ok(Received::Data(message));
            }
            match self.recv_spdu().await? {
                Spdu::Data(data) => {
                    for pdv in presentation::decode_data(&data)? {
                        if pdv.context != self.mms_context {
                            return Err(OsiError::protocol(
                                Layer::Presentation,
                                "data in a context that is not the MMS context",
                            ));
                        }
                        self.queued.push_back(pdv.data);
                    }
                }
                Spdu::Finish { user_data } => {
                    self.expect_acse(&user_data, |apdu| {
                        matches!(apdu, Apdu::ReleaseRequest { .. })
                    })?;
                    return Ok(Received::ReleaseRequest);
                }
                Spdu::Disconnect { user_data } => {
                    self.expect_acse(&user_data, |apdu| {
                        matches!(apdu, Apdu::ReleaseResponse { .. })
                    })?;
                    self.closing = true;
                    return Ok(Received::ReleaseResponse);
                }
                Spdu::Abort { flags, user_data } => {
                    self.closing = true;
                    return Ok(Received::Abort {
                        detail: abort_detail(flags, &user_data),
                    });
                }
                Spdu::Refuse { reason, .. } => {
                    return Err(refused(Layer::Session, refusal_reason(reason)));
                }
                Spdu::Connect(_) | Spdu::Accept(_) | Spdu::AbortAccept => {
                    return Err(OsiError::protocol(
                        Layer::Session,
                        "unexpected SPDU on an open session",
                    ));
                }
            }
        }
    }

    /// Asks the peer to release the association. The answer arrives as
    /// [`Received::ReleaseResponse`].
    pub async fn release_request(&mut self) -> Result<(), OsiError> {
        let apdu = Apdu::ReleaseRequest { reason: 0 };
        let user_data = envelope(self.acse_context, &apdu.encode());
        self.closing = true;
        self.send_spdu(&Spdu::Finish { user_data }).await
    }

    /// Confirms a release the peer asked for.
    pub async fn release_response(&mut self) -> Result<(), OsiError> {
        let apdu = Apdu::ReleaseResponse { reason: 0 };
        let user_data = envelope(self.acse_context, &apdu.encode());
        self.closing = true;
        self.send_spdu(&Spdu::Disconnect { user_data }).await
    }

    /// Aborts the association and closes the connection.
    pub async fn abort(mut self) {
        let apdu = Apdu::Abort { source: 0 };
        let user_data = presentation::encode_user_abort(&[Pdv {
            context: self.acse_context,
            data: apdu.encode(),
        }]);
        let abort = Spdu::Abort {
            flags: ABORT_BY_USER,
            user_data,
        };
        let _ = timeout(ABORT_TIMEOUT, self.send_spdu(&abort)).await;
        let _ = timeout(ABORT_TIMEOUT, self.close()).await;
    }

    /// Closes the connection, after a release or an abort by the peer.
    pub async fn close(self) {
        self.cotp.close().await;
    }

    /// Tells the peer that the setup is over, without any user data.
    async fn give_up(&mut self, flags: u8) {
        let abort = Spdu::Abort {
            flags,
            user_data: Vec::new(),
        };
        let _ = timeout(ABORT_TIMEOUT, self.send_spdu(&abort)).await;
    }

    /// The ACSE PDU of a finish or disconnect. A peer that sends none at all is
    /// taken to mean a normal release.
    fn expect_acse(
        &self,
        user_data: &[u8],
        wanted: impl Fn(&Apdu) -> bool,
    ) -> Result<(), OsiError> {
        if user_data.is_empty() {
            return Ok(());
        }
        let pdvs = presentation::decode_data(user_data)?;
        let pdv = pdvs
            .iter()
            .find(|pdv| pdv.context == self.acse_context)
            .ok_or_else(|| OsiError::protocol(Layer::Acse, "release without an ACSE PDU"))?;
        if wanted(&Apdu::decode(&pdv.data)?) {
            Ok(())
        } else {
            Err(OsiError::protocol(Layer::Acse, "unexpected ACSE PDU"))
        }
    }

    async fn send_spdu(&mut self, spdu: &Spdu) -> Result<(), OsiError> {
        self.cotp.send(&spdu.encode()?).await
    }

    async fn recv_spdu(&mut self) -> Result<Spdu, OsiError> {
        let message = self.cotp.recv().await?.ok_or(OsiError::Closed)?;
        Spdu::decode(&message)
    }
}

impl<S> Incoming<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    /// The MMS initiate request of the peer.
    pub fn request(&self) -> &[u8] {
        &self.request
    }

    /// The largest message the association will be able to receive.
    pub fn max_message(&self) -> usize {
        self.max_message
    }

    /// The AP title and AE qualifier the peer named itself with.
    pub fn caller(&self) -> &Naming {
        &self.caller
    }

    /// Accepts the association, carrying the MMS initiate response.
    pub async fn accept(mut self, response: &[u8]) -> Result<Association<S>, OsiError> {
        let answer = self.answer(0, Diagnostic::NONE, Some(response));
        let accept = presentation::Accept {
            responding_selector: Some(self.local.p_selector.clone()),
            results: self.results.clone(),
            user_data: vec![answer],
        };
        let spdu = Spdu::Accept(SessionConnect {
            called_selector: Some(self.local.s_selector.clone()),
            user_data: accept.encode(),
            ..SessionConnect::default()
        });
        self.association.send_spdu(&spdu).await?;
        Ok(self.association)
    }

    /// Refuses the association. `response` is the MMS answer to send along, if
    /// MMS is the reason.
    pub async fn refuse(
        mut self,
        diagnostic: Diagnostic,
        response: Option<&[u8]>,
    ) -> Result<(), OsiError> {
        let answer = self.answer(REJECTED_PERMANENT, diagnostic, response);
        let reject = presentation::Reject {
            results: self.results.clone(),
            user_data: vec![answer],
            provider_reason: None,
        };
        self.association.refuse_presentation(&reject).await?;
        self.association.close().await;
        Ok(())
    }

    fn answer(&self, result: i64, diagnostic: Diagnostic, response: Option<&[u8]>) -> Pdv {
        let apdu = Apdu::AssociateResult(Aare {
            application_context: mms_application_context(),
            result,
            diagnostic,
            responding: self.local.naming(),
            user_information: response.map(|data| UserInformation {
                context: self.association.mms_context,
                data: data.to_vec(),
            }),
        });
        Pdv {
            context: self.association.acse_context,
            data: apdu.encode(),
        }
    }
}

fn envelope(context: i64, message: &[u8]) -> Vec<u8> {
    presentation::encode_data(&[Pdv {
        context,
        data: message.to_vec(),
    }])
}

/// Takes a connect apart, down to the MMS initiate request.
fn read_request(spdu: Spdu, local: &OsiAddress) -> Result<Request, Rejection> {
    let Spdu::Connect(session) = spdu else {
        return Err(OsiError::protocol(Layer::Session, "expected a connect").into());
    };
    if session
        .called_selector
        .as_ref()
        .is_some_and(|called| *called != local.s_selector)
    {
        let called = session.called_selector.unwrap_or_default();
        return Err(Rejection::Session(
            REFUSED_SELECTOR,
            format!(
                "the peer called a session selector we do not have (it sent {}, local.s_selector={})",
                hex(&called),
                hex(&local.s_selector)
            ),
        ));
    }
    if let Some(code) = session.unsupported() {
        return Err(Rejection::Session(
            code,
            format!(
                "we turned down the peer's session request: {} (no setting to change)",
                refusal_reason(Some(code))
            ),
        ));
    }

    let connect = presentation::Connect::decode(&session.user_data)?;
    if connect
        .called_selector
        .as_ref()
        .is_some_and(|called| *called != local.p_selector)
    {
        let reject = presentation::Reject {
            provider_reason: Some(ADDRESS_UNKNOWN),
            ..presentation::Reject::default()
        };
        let called = connect.called_selector.unwrap_or_default();
        return Err(Rejection::Presentation(
            reject,
            format!(
                "the peer called a presentation selector we do not have (it sent {}, local.p_selector={})",
                hex(&called),
                hex(&local.p_selector)
            ),
        ));
    }

    let acse_syntax = presentation::acse_abstract_syntax();
    let mms_syntax = presentation::mms_abstract_syntax();
    let ber = presentation::ber_transfer_syntax();
    let mut acse = None;
    let mut mms = None;
    let results: Vec<i64> = connect
        .contexts
        .iter()
        .map(|context| {
            let found = if context.abstract_syntax == acse_syntax {
                &mut acse
            } else if context.abstract_syntax == mms_syntax {
                &mut mms
            } else {
                return RESULT_PROVIDER_REJECTION;
            };
            if found.is_none() && context.transfer_syntaxes.contains(&ber) {
                *found = Some(context.id);
                RESULT_ACCEPTANCE
            } else {
                RESULT_PROVIDER_REJECTION
            }
        })
        .collect();
    let (Some(acse_context), Some(mms_context)) = (acse, mms) else {
        let reject = presentation::Reject {
            results,
            ..presentation::Reject::default()
        };
        return Err(Rejection::Presentation(
            reject,
            "the peer did not propose both ACSE and MMS with BER (no setting to change)".to_owned(),
        ));
    };

    let pdv = connect
        .user_data
        .iter()
        .find(|pdv| pdv.context == acse_context)
        .ok_or_else(|| OsiError::protocol(Layer::Presentation, "no ACSE request"))?;
    let Apdu::Associate(aarq) = Apdu::decode(&pdv.data)? else {
        return Err(OsiError::protocol(Layer::Acse, "expected an association request").into());
    };
    let mms = aarq
        .user_information
        .as_ref()
        .filter(|information| information.context == mms_context)
        .map(|information| information.data.clone())
        .ok_or_else(|| OsiError::protocol(Layer::Acse, "request without MMS initiate"))?;

    Ok(Request {
        acse_context,
        mms_context,
        results,
        aarq,
        mms,
    })
}

/// Finds the most specific reason inside a session refusal.
fn refusal(
    config: &AssociationConfig,
    proposed: &[ContextProposal],
    reason: Option<u8>,
    user_data: &[u8],
) -> OsiError {
    if let Ok(reject) = presentation::Reject::decode(user_data) {
        let answer = reject
            .user_data
            .iter()
            .find_map(|pdv| match Apdu::decode(&pdv.data) {
                Ok(Apdu::AssociateResult(result)) => Some(result),
                _ => None,
            });
        if let Some(result) = answer {
            return acse_refusal(config, result);
        }
        if let Some(reason) = reject.provider_reason {
            return advice::refused(
                Layer::Presentation,
                presentation::provider_reason(reason),
                advice::for_presentation(reason),
                config,
            );
        }
        // Only a rejected context counts. A result list that does not fit the
        // request must not hide that this is a refusal.
        if let Err(error @ OsiError::Refused { .. }) =
            check_contexts(config, proposed, &reject.results)
        {
            return error;
        }
    }
    advice::refused(
        Layer::Session,
        refusal_reason(reason),
        advice::for_session(reason),
        config,
    )
}

/// A refusal by ACSE, keeping the MMS answer if the peer sent one along.
fn acse_refusal(config: &AssociationConfig, result: Aare) -> OsiError {
    let advice = match result.diagnostic {
        // Without a reason of its own, ACSE only passes on what MMS answered.
        Diagnostic::User(0 | 1) if result.user_information.is_some() => {
            Advice::Nothing("the MMS answer sent along says more")
        }
        diagnostic => advice::for_acse(diagnostic),
    };
    let reason = advice::explain(result.diagnostic.describe(), advice, config);
    match result.user_information {
        Some(information) => OsiError::Rejected {
            reason,
            response: information.data,
        },
        None => refused(Layer::Acse, reason),
    }
}

/// A setup the peer broke off without a reason code: everything it has not
/// confirmed yet may be the cause, so all of it is named.
fn cut_off(error: OsiError, layer: Layer, advice: Advice, config: &AssociationConfig) -> OsiError {
    let (layer, what) = match error {
        OsiError::Closed => (layer, "the peer closed the connection".to_owned()),
        // What the stream below could not read, such as an alert of TLS, says
        // itself what is wrong: nothing we proposed is to blame.
        OsiError::Tpkt(TpktError::Io(error)) if error.kind() == io::ErrorKind::InvalidData => {
            let detail = format!("connection setup: {error}");
            return OsiError::Aborted { layer, detail };
        }
        OsiError::Tpkt(error @ (TpktError::Io(_) | TpktError::Truncated)) => {
            (layer, error.to_string())
        }
        OsiError::Aborted { layer, detail } => (layer, detail),
        other => return other,
    };
    OsiError::Aborted {
        layer,
        detail: advice::explain(&format!("connection setup: {what}"), advice, config),
    }
}

/// Every context we proposed has to be accepted.
fn check_contexts(
    config: &AssociationConfig,
    proposed: &[ContextProposal],
    results: &[i64],
) -> Result<(), OsiError> {
    presentation::check_results(proposed, results).map_err(|error| match error {
        OsiError::Refused { layer, reason } => {
            advice::refused(layer, &reason, advice::for_context(), config)
        }
        other => other,
    })
}

/// An error that means the peer's message could not be taken.
fn is_unreadable(error: &OsiError) -> bool {
    matches!(error, OsiError::Protocol { .. } | OsiError::TooLarge { .. })
}

/// What an abort says: the session flags, and who ACSE names as its source.
fn abort_detail(flags: u8, user_data: &[u8]) -> String {
    let source = presentation::decode_abort(user_data).ok().and_then(|pdvs| {
        pdvs.iter().find_map(|pdv| match Apdu::decode(&pdv.data) {
            Ok(Apdu::Abort { source }) => Some(source),
            _ => None,
        })
    });
    match source {
        Some(0) => format!("{} (ACSE abort by the user)", abort_reason(flags)),
        Some(_) => format!("{} (ACSE abort by the provider)", abort_reason(flags)),
        None => abort_reason(flags).to_owned(),
    }
}

/// The peer may leave its names out of its response. One it gives has to match
/// the bilateral table.
fn responder_mismatch(remote: &OsiAddress, responding: &Naming) -> Option<String> {
    if let (Some(expected), Some(got)) = (&remote.ap_title, &responding.ap_title)
        && expected != got
    {
        return Some(format!(
            "the peer answered with AP title {got}, remote.ap_title={expected}"
        ));
    }
    if let (Some(expected), Some(got)) = (remote.ae_qualifier, responding.ae_qualifier)
        && expected != got
    {
        return Some(format!(
            "the peer answered with AE qualifier {got}, remote.ae_qualifier={expected}"
        ));
    }
    None
}

/// Checks the names against the bilateral table. A name we do not have
/// configured is not checked. The text says what was sent and what is set.
fn naming_mismatch(
    local: &OsiAddress,
    remote: &OsiAddress,
    called: &Naming,
    calling: &Naming,
) -> Option<(Diagnostic, String)> {
    fn differs<T: PartialEq + std::fmt::Display>(
        setting: &str,
        expected: Option<&T>,
        got: Option<&T>,
    ) -> Option<String> {
        (expected.is_some() && expected != got).then(|| {
            // A name in a form we do not decode counts as absent.
            let sent = got.map_or_else(|| "none we can read".to_owned(), ToString::to_string);
            format!("it sent {sent}, {setting}={}", value(expected))
        })
    }
    let title = |setting, expected: &Option<Oid>, got: &Option<Oid>| {
        differs(setting, expected.as_ref(), got.as_ref())
    };
    let qualifier = |setting, expected: Option<i64>, got: Option<i64>| {
        differs(setting, expected.as_ref(), got.as_ref())
    };
    title("local.ap_title", &local.ap_title, &called.ap_title)
        .map(|text| (Diagnostic::CALLED_AP_TITLE_NOT_RECOGNIZED, text))
        .or_else(|| {
            qualifier(
                "local.ae_qualifier",
                local.ae_qualifier,
                called.ae_qualifier,
            )
            .map(|text| (Diagnostic::CALLED_AE_QUALIFIER_NOT_RECOGNIZED, text))
        })
        .or_else(|| {
            title("remote.ap_title", &remote.ap_title, &calling.ap_title)
                .map(|text| (Diagnostic::CALLING_AP_TITLE_NOT_RECOGNIZED, text))
        })
        .or_else(|| {
            qualifier(
                "remote.ae_qualifier",
                remote.ae_qualifier,
                calling.ae_qualifier,
            )
            .map(|text| (Diagnostic::CALLING_AE_QUALIFIER_NOT_RECOGNIZED, text))
        })
}
