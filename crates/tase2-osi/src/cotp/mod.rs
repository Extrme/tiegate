//! COTP class 0 over TPKT, as caller and as called side (ITU-T X.224, RFC 1006).
//!
//! Who opened the TCP connection does not matter here: [`CotpConnection`] works
//! on any byte stream, and the caller of `connect` or `accept` decides the role.

mod tpdu;

use std::future::poll_fn;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use bytes::{Buf, Bytes, BytesMut};
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio_util::codec::{Encoder, Framed};

use crate::advice::hex;
use crate::tpkt::TpktCodec;
use crate::{Layer, OsiError};

pub use tpdu::{ConnectTpdu, Tpdu};
use tpdu::{DATA_HEADER_LEN, MAX_TPDU_SIZE, MAX_TSAP_LEN, MIN_TPDU_SIZE, usable_size};

/// Reason "address unknown" of a disconnect request.
const REASON_ADDRESS_UNKNOWN: u8 = 3;
/// Reason "not specified" of a disconnect request.
const REASON_NOT_SPECIFIED: u8 = 0;
/// Reason "connection negotiation failed" of a disconnect request.
const REASON_NEGOTIATION_FAILED: u8 = 130;
/// Our reference for the only connection on a TCP stream.
const LOCAL_REF: u16 = 1;

/// Addresses and limits of one side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CotpConfig {
    /// Our T selector.
    pub local_tsap: Vec<u8>,
    /// The T selector we call. [`CotpConnection::accept`] does not check who
    /// calls; the names are checked when the association is set up.
    pub remote_tsap: Vec<u8>,
    /// Largest TPDU we propose or accept, rounded down to a power of two.
    pub tpdu_size: usize,
    /// Largest reassembled message (TSDU) we accept.
    pub max_tsdu: usize,
}

impl Default for CotpConfig {
    fn default() -> Self {
        Self {
            local_tsap: vec![0, 1],
            remote_tsap: vec![0, 1],
            tpdu_size: MAX_TPDU_SIZE,
            max_tsdu: 64 * 1024,
        }
    }
}

/// How the peer turned a connection request down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// With a disconnect request and this reason.
    Disconnect(u8),
    /// With an error TPDU: something in the request is not valid for it.
    Invalid,
}

/// An open transport connection that carries whole messages.
pub struct CotpConnection<S> {
    framed: Framed<S, TpktCodec>,
    tpdu_size: usize,
    max_tsdu: usize,
    /// Segments of the message that is being received.
    partial: BytesMut,
    /// Frames of queued messages that are not written yet.
    outbox: BytesMut,
    /// Written, but not flushed.
    unflushed: bool,
    /// Message boundaries are lost in this direction: after a failed receive,
    /// or a send that did not finish. The other direction stays usable, so
    /// that a peer can still be told why.
    receive_broken: bool,
    send_broken: bool,
}

impl<S> std::fmt::Debug for CotpConnection<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CotpConnection")
            .field("tpdu_size", &self.tpdu_size)
            .field("max_tsdu", &self.max_tsdu)
            .finish_non_exhaustive()
    }
}

impl<S> CotpConnection<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn new(stream: S, config: &CotpConfig) -> Self {
        Self {
            framed: Framed::new(stream, TpktCodec::default()),
            // Until a size is negotiated, send the smallest.
            tpdu_size: MIN_TPDU_SIZE,
            max_tsdu: config.max_tsdu,
            partial: BytesMut::new(),
            outbox: BytesMut::new(),
            unflushed: false,
            receive_broken: false,
            send_broken: false,
        }
    }

    /// Sends a connection request and waits for the confirmation.
    pub async fn connect(stream: S, config: &CotpConfig) -> Result<Self, OsiError> {
        Self::connect_noting(stream, config, &mut None).await
    }

    /// Like [`connect`](Self::connect), also noting how the peer refused.
    pub(crate) async fn connect_noting(
        stream: S,
        config: &CotpConfig,
        refusal: &mut Option<Refusal>,
    ) -> Result<Self, OsiError> {
        check_selectors(config)?;
        let mut connection = Self::new(stream, config);
        let proposed = usable_size(config.tpdu_size);
        let request = Tpdu::ConnectRequest(ConnectTpdu {
            source_ref: LOCAL_REF,
            tpdu_size: Some(proposed),
            calling_tsap: Some(config.local_tsap.clone()),
            called_tsap: Some(config.remote_tsap.clone()),
            ..ConnectTpdu::default()
        });
        connection.send_tpdu(&request).await?;

        let packet = connection.next_packet().await?.ok_or(OsiError::Closed)?;
        match Tpdu::decode(&packet)? {
            Tpdu::ConnectConfirm(confirm) => {
                if confirm.class_option >> 4 != 0 {
                    return Err(OsiError::protocol(
                        Layer::Cotp,
                        "peer selected a class other than 0",
                    ));
                }
                connection.tpdu_size = confirm.tpdu_size.unwrap_or(MIN_TPDU_SIZE).min(proposed);
                Ok(connection)
            }
            Tpdu::DisconnectRequest { reason, .. } => {
                *refusal = Some(Refusal::Disconnect(reason));
                Err(OsiError::Refused {
                    layer: Layer::Cotp,
                    reason: disconnect_reason(reason),
                })
            }
            Tpdu::Error { cause } => {
                *refusal = Some(Refusal::Invalid);
                Err(OsiError::Refused {
                    layer: Layer::Cotp,
                    reason: format!("the peer rejected our connection request, cause {cause}"),
                })
            }
            _ => Err(OsiError::protocol(
                Layer::Cotp,
                "expected a connection confirm",
            )),
        }
    }

    /// Waits for a connection request and confirms it.
    ///
    /// Every request that is not confirmed is answered with a refusal: one that
    /// is invalid, calls another T selector than ours, or does not allow
    /// class 0.
    pub async fn accept(stream: S, config: &CotpConfig) -> Result<Self, OsiError> {
        check_selectors(config)?;
        let mut connection = Self::new(stream, config);
        let packet = connection.next_packet().await?.ok_or(OsiError::Closed)?;
        // The caller's reference, so that it can match a refusal to its
        // request even if the rest of the request cannot be read.
        let caller_ref = match packet.get(4..6) {
            Some(&[high, low]) => u16::from_be_bytes([high, low]),
            _ => 0,
        };
        let request = match Tpdu::decode(&packet) {
            Ok(Tpdu::ConnectRequest(request)) => request,
            other => {
                connection.refuse(caller_ref, REASON_NOT_SPECIFIED).await;
                return Err(other.err().unwrap_or_else(|| {
                    OsiError::protocol(Layer::Cotp, "expected a connection request")
                }));
            }
        };
        if let Some(called) = &request.called_tsap
            && *called != config.local_tsap
        {
            connection.refuse(caller_ref, REASON_ADDRESS_UNKNOWN).await;
            return Err(OsiError::Refused {
                layer: Layer::Cotp,
                reason: format!(
                    "the peer called a T selector we do not have (it sent {}, local.t_selector={})",
                    hex(called),
                    hex(&config.local_tsap)
                ),
            });
        }
        if !allows_class_0(&request) {
            connection
                .refuse(caller_ref, REASON_NEGOTIATION_FAILED)
                .await;
            return Err(OsiError::Refused {
                layer: Layer::Cotp,
                reason: "the peer does not allow class 0 (no setting to change)".to_owned(),
            });
        }
        let size = usable_size(
            request
                .tpdu_size
                .unwrap_or(MIN_TPDU_SIZE)
                .min(config.tpdu_size),
        );
        let confirm = Tpdu::ConnectConfirm(ConnectTpdu {
            destination_ref: request.source_ref,
            source_ref: LOCAL_REF,
            tpdu_size: Some(size),
            calling_tsap: request.calling_tsap,
            called_tsap: request.called_tsap,
            ..ConnectTpdu::default()
        });
        connection.send_tpdu(&confirm).await?;
        connection.tpdu_size = size;
        Ok(connection)
    }

    /// The negotiated size of one TPDU.
    pub fn tpdu_size(&self) -> usize {
        self.tpdu_size
    }

    /// Sends one message, split into as many data TPDUs as it needs, after any
    /// that are queued.
    ///
    /// Not cancel safe: if the call is dropped or fails, part of the message
    /// may be on the wire, so the connection refuses to send anything more.
    pub async fn send(&mut self, message: &[u8]) -> Result<(), OsiError> {
        check_usable(self.send_broken)?;
        self.send_broken = true;
        self.encode_segments(message)?;
        poll_fn(|context| self.poll_outbox(context)).await?;
        self.send_broken = false;
        Ok(())
    }

    /// Puts one message in line without waiting. It is written while
    /// [`recv`](Self::recv) waits, or by the next [`send`](Self::send), so a
    /// peer that is slow to read does not stop us from reading. The caller
    /// bounds what piles up, see [`unsent`](Self::unsent).
    pub fn queue(&mut self, message: &[u8]) -> Result<(), OsiError> {
        check_usable(self.send_broken)?;
        self.encode_segments(message)
    }

    /// Bytes of queued messages that are not written yet.
    pub fn unsent(&self) -> usize {
        self.outbox.len()
    }

    fn encode_segments(&mut self, message: &[u8]) -> Result<(), OsiError> {
        let chunk = self.tpdu_size.saturating_sub(DATA_HEADER_LEN).max(1);
        let mut rest = message;
        loop {
            let (data, after) = rest.split_at_checked(chunk).unwrap_or((rest, &[]));
            rest = after;
            let tpdu = Tpdu::Data {
                last: rest.is_empty(),
                data,
            };
            let packet = tpdu.encode();
            self.framed
                .codec_mut()
                .encode(&packet[..], &mut self.outbox)?;
            if rest.is_empty() {
                break;
            }
        }
        Ok(())
    }

    /// Writes as much of the queue as the stream takes; ready once all of it is
    /// written and flushed.
    fn poll_outbox(&mut self, context: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        while !self.outbox.is_empty() {
            let stream = Pin::new(self.framed.get_mut());
            let written = ready!(stream.poll_write(context, &self.outbox))?;
            if written == 0 {
                return Poll::Ready(Err(std::io::ErrorKind::WriteZero.into()));
            }
            self.outbox.advance(written);
            self.unflushed = true;
        }
        if self.unflushed {
            ready!(Pin::new(self.framed.get_mut()).poll_flush(context))?;
            self.unflushed = false;
        }
        Poll::Ready(Ok(()))
    }

    /// Receives the next message. `None` means the peer closed the connection
    /// between two messages. Queued messages are written while it waits.
    ///
    /// Cancel safe: segments received so far are kept for the next call. After
    /// an error the connection refuses to receive anything more.
    pub async fn recv(&mut self) -> Result<Option<Bytes>, OsiError> {
        check_usable(self.receive_broken)?;
        let received = self.receive_message().await;
        if received.is_err() {
            self.receive_broken = true;
        }
        received
    }

    async fn receive_message(&mut self) -> Result<Option<Bytes>, OsiError> {
        loop {
            let Some(packet) = self.next_packet().await? else {
                return if self.partial.is_empty() {
                    Ok(None)
                } else {
                    Err(OsiError::Closed)
                };
            };
            match Tpdu::decode(&packet)? {
                Tpdu::Data { last, data } => {
                    if self.partial.len().saturating_add(data.len()) > self.max_tsdu {
                        return Err(OsiError::TooLarge {
                            layer: Layer::Cotp,
                            limit: self.max_tsdu,
                        });
                    }
                    self.partial.extend_from_slice(data);
                    if last {
                        return Ok(Some(self.partial.split().freeze()));
                    }
                }
                Tpdu::DisconnectRequest { reason, .. } => {
                    return Err(OsiError::Aborted {
                        layer: Layer::Cotp,
                        detail: disconnect_reason(reason),
                    });
                }
                Tpdu::Error { cause } => {
                    return Err(OsiError::protocol(
                        Layer::Cotp,
                        format!("peer reports a rejected TPDU, cause {cause}"),
                    ));
                }
                Tpdu::ConnectRequest(_) | Tpdu::ConnectConfirm(_) => {
                    return Err(OsiError::protocol(
                        Layer::Cotp,
                        "connection setup on an open connection",
                    ));
                }
            }
        }
    }

    /// Closes the underlying stream. Class 0 has no disconnect exchange.
    pub async fn close(mut self) {
        let _ = poll_fn(|context| self.poll_outbox(context)).await;
        let _ = self.framed.get_mut().shutdown().await;
    }

    /// Answers a connection request with a refusal. The reason for refusing is
    /// what the caller reports, so a failure to send it is not.
    async fn refuse(&mut self, destination_ref: u16, reason: u8) {
        let refusal = Tpdu::DisconnectRequest {
            destination_ref,
            reason,
        };
        let _ = self.send_tpdu(&refusal).await;
    }

    async fn send_tpdu(&mut self, tpdu: &Tpdu<'_>) -> Result<(), OsiError> {
        let packet = tpdu.encode();
        self.framed.send(&packet[..]).await?;
        Ok(())
    }

    async fn next_packet(&mut self) -> Result<Option<Bytes>, OsiError> {
        poll_fn(|context| {
            // A failed write is reported by the next send; what the peer said
            // before is still worth reading.
            if let Poll::Ready(Err(_)) = self.poll_outbox(context) {
                self.send_broken = true;
                self.outbox.clear();
                self.unflushed = false;
            }
            self.framed
                .poll_next_unpin(context)
                .map(|next| next.transpose().map_err(OsiError::from))
        })
        .await
    }
}

fn check_usable(broken: bool) -> Result<(), OsiError> {
    if broken {
        return Err(OsiError::protocol(
            Layer::Cotp,
            "connection is unusable after an earlier failure",
        ));
    }
    Ok(())
}

/// What the reason of a disconnect request means, with its number.
fn disconnect_reason(reason: u8) -> String {
    let meaning = match reason {
        0 => "reason not specified",
        1 => "congestion at the called TSAP",
        2 => "no session entity attached to the called TSAP",
        3 => "called address unknown",
        129 => "the peer is congested",
        130 => "connection negotiation failed",
        _ => "other reason",
    };
    format!("{meaning} (reason {reason})")
}

/// Whether the request prefers class 0 or 1, or names one of them as an
/// alternative. Either allows us to answer with class 0.
fn allows_class_0(request: &ConnectTpdu) -> bool {
    std::iter::once(&request.class_option)
        .chain(&request.alternative_classes)
        .any(|class| class >> 4 <= 1)
}

/// A selector that is too long would otherwise be cut off on the wire.
fn check_selectors(config: &CotpConfig) -> Result<(), OsiError> {
    if config.local_tsap.len() > MAX_TSAP_LEN || config.remote_tsap.len() > MAX_TSAP_LEN {
        return Err(OsiError::protocol(
            Layer::Cotp,
            "configured T selector is too long",
        ));
    }
    Ok(())
}
