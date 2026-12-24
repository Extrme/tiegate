//! TLS below TPKT: both sides show a certificate and check the other's against
//! the authority named for the partner.
//!
//! Who opens the TCP connection is the TLS client, whichever side later asks for
//! the association. TLS 1.2 and 1.3 are offered, without session resumption, so
//! every connection checks the certificates anew.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::rustls::client::Resumption;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio_rustls::rustls::server::{NoServerSessionStorage, WebPkiClientVerifier};
use tokio_rustls::rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio_rustls::{TlsAcceptor, TlsConnector, TlsStream};

/// Why the files of a partner cannot be used. Never says what a key holds.
#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    #[error("{}: {reason}", path.display())]
    File { path: PathBuf, reason: String },
    #[error("certificate and key cannot be used: {0}")]
    Unusable(String),
}

/// What we show a partner and what we accept from them.
#[derive(Clone)]
pub struct Tls {
    connector: TlsConnector,
    acceptor: TlsAcceptor,
    handshake: Duration,
}

impl fmt::Debug for Tls {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tls").finish_non_exhaustive()
    }
}

fn file(path: &Path, reason: impl Into<String>) -> TlsError {
    TlsError::File {
        path: path.to_owned(),
        reason: reason.into(),
    }
}

fn unusable(error: impl fmt::Display) -> TlsError {
    TlsError::Unusable(error.to_string())
}

/// The certificates of a PEM file, at least one.
fn certificates(path: &Path) -> Result<Vec<CertificateDer<'static>>, TlsError> {
    let wrong = |_| file(path, "no certificates in PEM form can be read from it");
    let found: Vec<_> = CertificateDer::pem_file_iter(path)
        .map_err(wrong)?
        .collect::<Result<_, _>>()
        .map_err(wrong)?;
    if found.is_empty() {
        return Err(file(path, "it holds no certificate"));
    }
    Ok(found)
}

impl Tls {
    /// From PEM files: our certificate, with the chain to its authority if there
    /// is one, its key, and the authorities that sign the partner's. A handshake
    /// that takes longer than `handshake` is given up.
    pub fn load(
        certificate: &Path,
        key: &Path,
        ca: &Path,
        handshake: Duration,
    ) -> Result<Self, TlsError> {
        let chain = certificates(certificate)?;
        let private = PrivateKeyDer::from_pem_file(key)
            .map_err(|_| file(key, "no private key in PEM form can be read from it"))?;
        let mut roots = RootCertStore::empty();
        for authority in certificates(ca)? {
            roots
                .add(authority)
                .map_err(|error| file(ca, format!("not an authority: {error}")))?;
        }
        let roots = Arc::new(roots);
        let provider = Arc::new(aws_lc_rs::default_provider());

        let verifier =
            WebPkiClientVerifier::builder_with_provider(Arc::clone(&roots), Arc::clone(&provider))
                .build()
                .map_err(unusable)?;
        let mut server = ServerConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()
            .map_err(unusable)?
            .with_client_cert_verifier(verifier)
            .with_single_cert(chain.clone(), private.clone_key())
            .map_err(unusable)?;
        server.session_storage = Arc::new(NoServerSessionStorage {});
        server.send_tls13_tickets = 0;

        let mut client = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(unusable)?
            .with_root_certificates(roots)
            .with_client_auth_cert(chain, private)
            .map_err(unusable)?;
        client.resumption = Resumption::disabled();

        Ok(Self {
            connector: TlsConnector::from(Arc::new(client)),
            acceptor: TlsAcceptor::from(Arc::new(server)),
            handshake,
        })
    }

    /// As the side that opened the connection to `address` (host and port). The
    /// partner's certificate has to carry that host.
    pub async fn connect(&self, stream: TcpStream, address: &str) -> io::Result<Stream> {
        let host = address.rsplit_once(':').map_or(address, |(host, _)| host);
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let name = ServerName::try_from(host.to_owned()).map_err(|_| {
            let reason = format!("TLS: {host} cannot be the name in a certificate");
            io::Error::new(io::ErrorKind::InvalidInput, reason)
        })?;
        let connecting = self.connector.connect(name, stream);
        let secured = self.within(connecting).await?;
        Ok(Stream::Tls(Box::new(secured.into())))
    }

    /// As the side that was called. The caller has to show a certificate of the
    /// authority.
    pub async fn accept(&self, stream: TcpStream) -> io::Result<Stream> {
        let secured = self.within(self.acceptor.accept(stream)).await?;
        Ok(Stream::Tls(Box::new(secured.into())))
    }

    /// As [`accept`](Self::accept), and waits for the caller to say something,
    /// all within the time of the handshake. Nothing of it is taken.
    pub(crate) async fn accept_speaking(&self, stream: TcpStream) -> io::Result<Stream> {
        let speaking = async {
            let mut secured = self.acceptor.accept(stream).await?;
            if secured.fill_buf().await?.is_empty() {
                let reason = "the caller hung up without a word";
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, reason));
            }
            Ok(secured)
        };
        let secured = self.within(speaking).await?;
        Ok(Stream::Tls(Box::new(secured.into())))
    }

    async fn within<T>(&self, work: impl Future<Output = io::Result<T>>) -> io::Result<T> {
        let Ok(done) = timeout(self.handshake, work).await else {
            let seconds = self.handshake.as_secs();
            let reason = format!("TLS: not done within {seconds} s");
            return Err(io::Error::new(io::ErrorKind::TimedOut, reason));
        };
        done.map_err(of_tls)
    }
}

/// Says that an error is one of TLS, so that nothing else is blamed for it.
fn of_tls(error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("TLS: {error}"))
}

/// A connection to a partner, with or without TLS.
#[derive(Debug)]
pub enum Stream {
    /// Only where the configuration says so.
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl Stream {
    /// The TCP connection below, for what it says about itself.
    pub fn tcp(&self) -> &TcpStream {
        match self {
            Stream::Plain(stream) => stream,
            Stream::Tls(stream) => stream.get_ref().0,
        }
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(stream) => Pin::new(stream).poll_read(context, buffer),
            // A partner that closes without saying so in TLS has closed, as
            // over TCP alone. What cuts a message short is found by its
            // length, above.
            Stream::Tls(stream) => match ready!(Pin::new(stream).poll_read(context, buffer)) {
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Poll::Ready(Ok(())),
                done => Poll::Ready(done.map_err(of_tls)),
            },
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Stream::Plain(stream) => Pin::new(stream).poll_write(context, bytes),
            Stream::Tls(stream) => Pin::new(stream).poll_write(context, bytes).map_err(of_tls),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(stream) => Pin::new(stream).poll_flush(context),
            Stream::Tls(stream) => Pin::new(stream).poll_flush(context).map_err(of_tls),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(stream) => Pin::new(stream).poll_shutdown(context),
            Stream::Tls(stream) => Pin::new(stream).poll_shutdown(context),
        }
    }
}
