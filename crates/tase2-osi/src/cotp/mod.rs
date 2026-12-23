//! COTP class 0 over TPKT, as caller and as called side (ITU-T X.224, RFC 1006).
//!
//! Who opened the TCP connection does not matter here: [`CotpConnection`] works
//! on any byte stream, and the caller of `connect` or `accept` decides the role.

mod tpdu;

use bytes::{Bytes, BytesMut};
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio_util::codec::Framed;

use crate::tpkt::TpktCodec;
use crate::{Layer, OsiError};

pub use tpdu::{ConnectTpdu, Tpdu};
use tpdu::{DATA_HEADER_LEN, MAX_TPDU_SIZE, MIN_TPDU_SIZE};

/// Reason "address unknown" of a disconnect request.
const REASON_ADDRESS_UNKNOWN: u8 = 3;
/// Reason "not specified" of a disconnect request.
const REASON_NOT_SPECIFIED: u8 = 0;
/// Our reference for the only connection on a TCP stream.
const LOCAL_REF: u16 = 1;

/// Addresses and limits of one side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CotpConfig {
    /// Our T selector.
    pub local_tsap: Vec<u8>,
    /// The T selector of the peer.
    pub remote_tsap: Vec<u8>,
    /// Largest TPDU we propose or accept.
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

/// An open transport connection that carries whole messages.
pub struct CotpConnection<S> {
    framed: Framed<S, TpktCodec>,
    tpdu_size: usize,
    max_tsdu: usize,
    /// Segments of the message that is being received.
    partial: BytesMut,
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
        }
    }

    /// Sends a connection request and waits for the confirmation.
    pub async fn connect(stream: S, config: &CotpConfig) -> Result<Self, OsiError> {
        let mut connection = Self::new(stream, config);
        let proposed = config.tpdu_size.clamp(MIN_TPDU_SIZE, MAX_TPDU_SIZE);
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
            Tpdu::DisconnectRequest { reason } => Err(OsiError::Refused {
                layer: Layer::Cotp,
                reason: disconnect_reason(reason).to_owned(),
            }),
            _ => Err(OsiError::protocol(
                Layer::Cotp,
                "expected a connection confirm",
            )),
        }
    }

    /// Waits for a connection request and confirms it.
    ///
    /// The request is refused if it calls another T selector than ours.
    pub async fn accept(stream: S, config: &CotpConfig) -> Result<Self, OsiError> {
        let mut connection = Self::new(stream, config);
        let packet = connection.next_packet().await?.ok_or(OsiError::Closed)?;
        let Tpdu::ConnectRequest(request) = Tpdu::decode(&packet)? else {
            return Err(OsiError::protocol(
                Layer::Cotp,
                "expected a connection request",
            ));
        };
        if let Some(called) = &request.called_tsap
            && *called != config.local_tsap
        {
            let refusal = Tpdu::DisconnectRequest {
                reason: REASON_ADDRESS_UNKNOWN,
            };
            connection.send_tpdu(&refusal).await?;
            return Err(OsiError::Refused {
                layer: Layer::Cotp,
                reason: "the peer called a T selector we do not have".to_owned(),
            });
        }
        let size = request
            .tpdu_size
            .unwrap_or(MIN_TPDU_SIZE)
            .min(config.tpdu_size)
            .clamp(MIN_TPDU_SIZE, MAX_TPDU_SIZE);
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

    /// Sends one message, split into as many data TPDUs as it needs.
    pub async fn send(&mut self, message: &[u8]) -> Result<(), OsiError> {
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
            self.framed.feed(&packet[..]).await?;
            if rest.is_empty() {
                break;
            }
        }
        SinkExt::<&[u8]>::flush(&mut self.framed).await?;
        Ok(())
    }

    /// Receives the next message. `None` means the peer closed the connection
    /// between two messages.
    ///
    /// Cancel safe: segments received so far are kept for the next call.
    pub async fn recv(&mut self) -> Result<Option<Bytes>, OsiError> {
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
                Tpdu::DisconnectRequest { reason } => {
                    return Err(OsiError::Aborted {
                        layer: Layer::Cotp,
                        detail: disconnect_reason(reason).to_owned(),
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
        let _ = self.framed.get_mut().shutdown().await;
    }

    /// Refuses a connection that was opened but is not wanted.
    pub async fn disconnect(mut self) {
        let refusal = Tpdu::DisconnectRequest {
            reason: REASON_NOT_SPECIFIED,
        };
        let _ = self.send_tpdu(&refusal).await;
        self.close().await;
    }

    async fn send_tpdu(&mut self, tpdu: &Tpdu<'_>) -> Result<(), OsiError> {
        let packet = tpdu.encode();
        self.framed.send(&packet[..]).await?;
        Ok(())
    }

    async fn next_packet(&mut self) -> Result<Option<Bytes>, OsiError> {
        self.framed.next().await.transpose().map_err(OsiError::from)
    }
}

fn disconnect_reason(reason: u8) -> &'static str {
    match reason {
        0 => "reason not specified",
        1 => "congestion at the called TSAP",
        2 => "no session entity attached to the called TSAP",
        3 => "called address unknown",
        _ => "other reason",
    }
}
