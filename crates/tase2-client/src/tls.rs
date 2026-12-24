//! TLS below TPKT: both sides show a certificate and check the other's against
//! the authority named for the partner, its revocation lists and the name the
//! partner's has to carry.
//!
//! Who opens the TCP connection is the TLS client, whichever side later asks for
//! the association. TLS 1.2 and 1.3 are offered, without session resumption, so
//! every connection checks the certificates anew.
//!
//! An authority whose own certificate is not valid at the time of a handshake
//! vouches for nobody. A certificate that ends while its connection is held
//! does not end that connection; it is warned about ahead.
//!
//! The files can be replaced while the gateway runs, see [`Tls::reload`].

use std::fmt;
use std::future::pending;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, ready};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::timeout;
use tokio_rustls::rustls::client::danger::ServerCertVerifier;
use tokio_rustls::rustls::client::{Resumption, WebPkiServerVerifier, verify_server_name};
use tokio_rustls::rustls::crypto::{CryptoProvider, aws_lc_rs};
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{
    CertificateDer, CertificateRevocationListDer, PrivateKeyDer, ServerName, UnixTime,
};
use tokio_rustls::rustls::server::{
    NoServerSessionStorage, ParsedCertificate, WebPkiClientVerifier,
};
use tokio_rustls::rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio_rustls::{TlsAcceptor, TlsConnector, TlsStream};
use x509_cert::Certificate;
use x509_cert::crl::CertificateList;
use x509_cert::der::Decode;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// Why the files of a partner cannot be used. Never says what a key holds.
#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    #[error("{}: {reason}", path.display())]
    File { path: PathBuf, reason: String },
    #[error("certificate and key cannot be used: {0}")]
    Unusable(String),
    #[error("{0} cannot be the name in a certificate")]
    Name(String),
}

/// The files and the name that say who we are and whom we take.
#[derive(Debug, Clone)]
pub struct Material {
    /// Our certificate in PEM, with any intermediate after it.
    pub certificate: PathBuf,
    pub key: PathBuf,
    /// What signs the partner's certificate.
    pub ca: PathBuf,
    /// Revocation lists in PEM, one of every authority in the partner's chain.
    pub crl: Option<PathBuf>,
    /// The name the partner's certificate has to carry. Without one, a partner
    /// we dial has to carry the host we dial, and any certificate of the
    /// authority is taken from a caller.
    pub partner_name: Option<String>,
}

/// What the files held when they were read.
#[derive(Clone, PartialEq, Eq)]
struct Contents {
    certificate: Vec<u8>,
    key: Vec<u8>,
    ca: Vec<u8>,
    crl: Option<Vec<u8>>,
}

/// Something with a date after which it does not do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dated {
    OurCertificate,
    AuthorityCertificate,
    /// As last shown to us.
    PartnerCertificate,
    /// When the next one of its authority was due.
    RevocationList,
}

impl fmt::Display for Dated {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Dated::OurCertificate => "our certificate",
            Dated::AuthorityCertificate => "an authority's certificate",
            Dated::PartnerCertificate => "the partner's certificate",
            Dated::RevocationList => "a revocation list",
        })
    }
}

/// What a partner's certificate is judged by.
struct Trust {
    authorities: Vec<CertificateDer<'static>>,
    lists: Vec<CertificateRevocationListDer<'static>>,
}

/// The files as loaded.
struct Loaded {
    connector: TlsConnector,
    acceptor: TlsAcceptor,
    contents: Contents,
    trust: Trust,
    /// Until when each is good.
    dates: Vec<(Dated, SystemTime)>,
    /// From when each is good.
    starts: Vec<(Dated, SystemTime)>,
    /// Whose dates cannot be read.
    unreadable: Vec<Dated>,
    /// Counts the replacements.
    generation: u64,
    /// Counts those of our certificate, our key and the authorities.
    identity: u64,
}

struct Shared {
    material: Material,
    /// The partner's name, if the material gives one.
    partner: Option<ServerName<'static>>,
    handshake: Duration,
    current: watch::Sender<Arc<Loaded>>,
    /// Files that differ from those in use, seen once.
    seen: Mutex<Option<Contents>>,
    /// Until when the partner's certificate is good, once shown; `None` within
    /// where that cannot be read.
    partner_until: Mutex<Option<Option<SystemTime>>>,
}

/// What we show a partner and what we accept from them. Clones share it, and a
/// replacement reaches them all.
#[derive(Clone)]
pub struct Tls {
    shared: Arc<Shared>,
}

impl fmt::Debug for Tls {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tls").finish_non_exhaustive()
    }
}

/// What a partner showed, kept to judge it again.
struct Shown {
    chain: Vec<CertificateDer<'static>>,
    /// The name it has to carry where we dialled it; `None` where it called.
    dialled: Option<ServerName<'static>>,
}

/// Whether what the partner showed holds, with the authorities that are valid
/// now and the lists in use.
fn vouched(trust: &Trust, shown: &Shown) -> Result<(), String> {
    let now = SystemTime::now();
    let mut roots = RootCertStore::empty();
    for authority in &trust.authorities {
        let valid = validity(authority).is_none_or(|(from, until)| from <= now && now <= until);
        if valid {
            let added = roots.add(authority.clone());
            added.map_err(|error| error.to_string())?;
        }
    }
    if roots.is_empty() {
        return Err("no authority's certificate is valid now".to_owned());
    }
    let (leaf, intermediates) = shown
        .chain
        .split_first()
        .ok_or("no certificate was shown")?;
    let (roots, provider) = (Arc::new(roots), provider());
    let unbuilt = |error: tokio_rustls::rustls::server::VerifierBuilderError| error.to_string();
    let judged = match &shown.dialled {
        None => WebPkiClientVerifier::builder_with_provider(roots, provider)
            .with_crls(trust.lists.clone())
            .build()
            .map_err(unbuilt)?
            .verify_client_cert(leaf, intermediates, UnixTime::now())
            .map(drop),
        Some(name) => WebPkiServerVerifier::builder_with_provider(roots, provider)
            .with_crls(trust.lists.clone())
            .build()
            .map_err(unbuilt)?
            .verify_server_cert(leaf, intermediates, name, &[], UnixTime::now())
            .map(drop),
    };
    judged
        .map_err(|error| format!("no authority that is valid now vouches for the partner: {error}"))
}

/// What became of the certificates a connection was made with.
#[derive(Debug, PartialEq, Eq)]
pub enum Change {
    /// Ours or the authorities are others now; the partner still holds.
    Replaced,
    /// The partner's certificate does not hold any more.
    Distrusted(String),
}

#[derive(Clone)]
struct Made {
    current: watch::Receiver<Arc<Loaded>>,
    generation: u64,
    identity: u64,
    shown: Arc<Shown>,
}

impl Made {
    /// Whether the connection has to go, now that `loaded` is in use. Lists that
    /// leave the partner as it was are no reason.
    fn change(&self, loaded: &Loaded) -> Option<Change> {
        if loaded.generation == self.generation {
            return None;
        }
        match vouched(&loaded.trust, &self.shown) {
            Err(reason) => Some(Change::Distrusted(reason)),
            Ok(()) => (loaded.identity != self.identity).then_some(Change::Replaced),
        }
    }
}

/// Tells when a connection has to go because of what became of the certificates
/// it was made with.
#[derive(Clone)]
pub struct Replaced(Option<Made>);

impl fmt::Debug for Replaced {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Replaced").finish_non_exhaustive()
    }
}

impl Replaced {
    /// For a connection without certificates.
    pub fn never() -> Self {
        Replaced(None)
    }

    pub fn is_now(&self) -> bool {
        let changed = |made: &Made| {
            let loaded = Arc::clone(&made.current.borrow());
            made.change(&loaded).is_some()
        };
        self.0.as_ref().is_some_and(changed)
    }

    /// Resolves once the connection has to go; never if nothing can change.
    pub async fn wait(&mut self) -> Change {
        let Some(made) = &mut self.0 else {
            return pending().await;
        };
        loop {
            let loaded = Arc::clone(&made.current.borrow_and_update());
            if let Some(change) = made.change(&loaded) {
                return change;
            }
            // Judged, and need not be judged again.
            made.generation = loaded.generation;
            if made.current.changed().await.is_err() {
                return pending().await;
            }
        }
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

fn read(material: &Material) -> Result<Contents, TlsError> {
    let read = |path: &PathBuf| std::fs::read(path).map_err(|e| file(path, e.to_string()));
    Ok(Contents {
        certificate: read(&material.certificate)?,
        key: read(&material.key)?,
        ca: read(&material.ca)?,
        crl: material.crl.as_ref().map(read).transpose()?,
    })
}

/// Everything of one kind in a PEM file, at least one.
fn all<T: PemObject>(path: &Path, content: &[u8], what: &str) -> Result<Vec<T>, TlsError> {
    let wrong = |_| file(path, format!("no {what} in PEM form can be read from it"));
    let found: Vec<T> = T::pem_slice_iter(content)
        .collect::<Result<_, _>>()
        .map_err(wrong)?;
    if found.is_empty() {
        return Err(file(path, format!("it holds no {what}")));
    }
    Ok(found)
}

fn provider() -> Arc<CryptoProvider> {
    Arc::new(aws_lc_rs::default_provider())
}

/// From when until when a certificate is good.
fn validity(certificate: &[u8]) -> Option<(SystemTime, SystemTime)> {
    let certificate = Certificate::from_der(certificate).ok()?;
    let validity = certificate.tbs_certificate().validity();
    let from = UNIX_EPOCH.checked_add(validity.not_before.to_unix_duration())?;
    let until = UNIX_EPOCH.checked_add(validity.not_after.to_unix_duration())?;
    Some((from, until))
}

/// When the first of the certificates in a file ends, PEM or DER: for those
/// that are not a partner's, so that their end is seen coming too.
pub fn ends(path: &Path) -> Option<SystemTime> {
    let content = std::fs::read(path).ok()?;
    let pem: Vec<_> = CertificateDer::pem_slice_iter(&content)
        .filter_map(Result::ok)
        .collect();
    if pem.is_empty() {
        return validity(&content).map(|(_, until)| until);
    }
    let ends = pem.iter().filter_map(|der| validity(der));
    ends.map(|(_, until)| until).min()
}

/// Which authority a revocation list is of, as rustls reads it.
fn issuer(list: &[u8]) -> Result<Vec<u8>, webpki::Error> {
    let list = webpki::BorrowedCertRevocationList::from_der(list)?;
    Ok(webpki::CertRevocationList::Borrowed(list).issuer().to_vec())
}

/// When the next list of the same authority is due.
fn next_update(list: &[u8]) -> Option<SystemTime> {
    let list = CertificateList::<x509_cert::certificate::Rfc5280>::from_der(list).ok()?;
    let due = list.tbs_cert_list.next_update?;
    UNIX_EPOCH.checked_add(due.to_unix_duration())
}

fn build(
    material: &Material,
    contents: Contents,
    generation: u64,
    identity: u64,
) -> Result<Loaded, TlsError> {
    let chain: Vec<CertificateDer<'static>> =
        all(&material.certificate, &contents.certificate, "certificate")?;
    let private = PrivateKeyDer::from_pem_slice(&contents.key).map_err(|_| {
        file(
            &material.key,
            "no private key in PEM form can be read from it",
        )
    })?;
    let authorities: Vec<CertificateDer<'static>> = all(&material.ca, &contents.ca, "certificate")?;
    let lists: Vec<CertificateRevocationListDer<'static>> = match (&material.crl, &contents.crl) {
        (Some(path), Some(content)) => all(path, content, "revocation list")?,
        _ => Vec::new(),
    };

    // Of lists of one authority only the first would be looked at.
    if let Some(path) = &material.crl {
        let mut issuers = Vec::new();
        for list in &lists {
            let issuer = issuer(list).map_err(|error| file(path, format!("{error:?}")))?;
            if issuers.contains(&issuer) {
                return Err(file(path, "it holds two lists of the same authority"));
            }
            issuers.push(issuer);
        }
    }

    let (mut dates, mut starts, mut unreadable) = (Vec::new(), Vec::new(), Vec::new());
    let ours = chain.iter().map(|der| (Dated::OurCertificate, der));
    let theirs = authorities
        .iter()
        .map(|der| (Dated::AuthorityCertificate, der));
    for (what, der) in ours.chain(theirs) {
        match validity(der) {
            Some((from, until)) => {
                starts.push((what, from));
                dates.push((what, until));
            }
            None => unreadable.push(what),
        }
    }
    let due = lists.iter().filter_map(|der| next_update(der));
    dates.extend(due.map(|at| (Dated::RevocationList, at)));

    let mut roots = RootCertStore::empty();
    for authority in &authorities {
        roots
            .add(authority.clone())
            .map_err(|error| file(&material.ca, format!("not an authority: {error}")))?;
    }
    let roots = Arc::new(roots);
    let provider = provider();

    // A list that cannot be used is the only thing the two can fail on.
    let list = |error| match &material.crl {
        Some(path) => file(path, format!("{error}")),
        None => unusable(error),
    };
    let callers =
        WebPkiClientVerifier::builder_with_provider(Arc::clone(&roots), Arc::clone(&provider))
            .with_crls(lists.clone())
            .build()
            .map_err(list)?;
    let called = WebPkiServerVerifier::builder_with_provider(roots, Arc::clone(&provider))
        .with_crls(lists.clone())
        .build()
        .map_err(list)?;

    let mut server = ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .map_err(unusable)?
        .with_client_cert_verifier(callers)
        .with_single_cert(chain.clone(), private.clone_key())
        .map_err(unusable)?;
    server.session_storage = Arc::new(NoServerSessionStorage {});
    server.send_tls13_tickets = 0;

    let mut client = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(unusable)?
        .with_webpki_verifier(called)
        .with_client_auth_cert(chain, private)
        .map_err(unusable)?;
    client.resumption = Resumption::disabled();

    Ok(Loaded {
        connector: TlsConnector::from(Arc::new(client)),
        acceptor: TlsAcceptor::from(Arc::new(server)),
        contents,
        trust: Trust { authorities, lists },
        dates,
        starts,
        unreadable,
        generation,
        identity,
    })
}

/// Whether every certificate of ours is good now, as far as that can be read.
fn ours_is_valid(loaded: &Loaded) -> bool {
    let now = SystemTime::now();
    let ours = |(what, _): &&(Dated, SystemTime)| *what == Dated::OurCertificate;
    loaded
        .starts
        .iter()
        .filter(ours)
        .all(|(_, from)| *from <= now)
        && loaded
            .dates
            .iter()
            .filter(ours)
            .all(|(_, until)| now <= *until)
}

impl Tls {
    /// A handshake that takes longer than `handshake` is given up.
    pub fn load(material: Material, handshake: Duration) -> Result<Self, TlsError> {
        let partner = match &material.partner_name {
            Some(name) => {
                Some(ServerName::try_from(name.clone()).map_err(|_| TlsError::Name(name.clone()))?)
            }
            None => None,
        };
        let loaded = build(&material, read(&material)?, 0, 0)?;
        Ok(Self {
            shared: Arc::new(Shared {
                material,
                partner,
                handshake,
                current: watch::Sender::new(Arc::new(loaded)),
                seen: Mutex::default(),
                partner_until: Mutex::default(),
            }),
        })
    }

    fn current(&self) -> Arc<Loaded> {
        Arc::clone(&self.shared.current.borrow())
    }

    fn replaced_after(&self, loaded: &Loaded, shown: Shown) -> Replaced {
        Replaced(Some(Made {
            current: self.shared.current.subscribe(),
            generation: loaded.generation,
            identity: loaded.identity,
            shown: Arc::new(shown),
        }))
    }

    /// Reads the files again, and takes them once they differ from those in use
    /// and have been the same twice in a row, so that no half of a replacement
    /// is used. `true` when they were taken. Files that cannot be used leave
    /// those in use as they are, and so does a new certificate of ours that is
    /// not valid now; it is taken by a later call once it is.
    pub fn reload(&self) -> Result<bool, TlsError> {
        let found = read(&self.shared.material)?;
        let current = self.current();
        let mut seen = self
            .shared
            .seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if found == current.contents {
            *seen = None;
            return Ok(false);
        }
        if seen.as_ref() != Some(&found) {
            *seen = Some(found);
            return Ok(false);
        }
        let new_certificate = found.certificate != current.contents.certificate;
        let same = !new_certificate
            && found.key == current.contents.key
            && found.ca == current.contents.ca;
        let identity = current.identity + u64::from(!same);
        let generation = current.generation + 1;
        let loaded = build(&self.shared.material, found, generation, identity)?;
        if new_certificate && !ours_is_valid(&loaded) {
            return Err(unusable("our new certificate is not valid now"));
        }
        *seen = None;
        self.shared.current.send_replace(Arc::new(loaded));
        Ok(true)
    }

    /// Every certificate and list in use, with its date.
    pub fn dates(&self) -> Vec<(Dated, SystemTime)> {
        let mut dates = self.current().dates.clone();
        let partner = self
            .shared
            .partner_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        dates.extend(partner.flatten().map(|at| (Dated::PartnerCertificate, at)));
        dates
    }

    /// What a person should see to: certificates that end within `before` or are
    /// not valid yet, dates that cannot be read, and revocation lists that are
    /// overdue.
    pub fn warnings(&self, before: Duration) -> Vec<String> {
        let now = SystemTime::now();
        let warning = |(what, at): (Dated, SystemTime)| {
            let left = at.duration_since(now).ok();
            let days = left.map(|left| left.as_secs() / DAY.as_secs());
            match (what, left) {
                (Dated::RevocationList, None) => Some(format!("{what} is overdue")),
                (Dated::RevocationList, Some(_)) => None,
                (_, None) => Some(format!("{what} has expired")),
                (_, Some(left)) if left <= before => {
                    let days = days.unwrap_or_default();
                    Some(format!("{what} expires in {days} days"))
                }
                _ => None,
            }
        };
        let mut warnings: Vec<String> = self.dates().into_iter().filter_map(warning).collect();
        let loaded = self.current();
        let early = loaded.starts.iter().filter(|(_, from)| *from > now);
        warnings.extend(early.map(|(what, _)| format!("{what} is not valid yet")));
        let partner = *self
            .shared
            .partner_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let partner = (partner == Some(None)).then_some(Dated::PartnerCertificate);
        let unreadable = loaded.unreadable.iter().copied().chain(partner);
        warnings.extend(unreadable.map(|what| format!("the expiry date of {what} cannot be read")));
        warnings
    }

    /// Judges what the partner showed once the handshake is done, and keeps
    /// until when it is good.
    fn admit(
        &self,
        loaded: &Loaded,
        certificates: Option<&[CertificateDer<'_>]>,
        dialled: Option<ServerName<'static>>,
    ) -> io::Result<Shown> {
        let chain = certificates.unwrap_or_default().iter();
        let chain = chain.map(|der| der.clone().into_owned()).collect();
        let shown = Shown { chain, dialled };
        vouched(&loaded.trust, &shown)
            .map_err(|reason| io::Error::new(io::ErrorKind::InvalidData, reason))?;
        let until = shown
            .chain
            .first()
            .map(|der| validity(der).map(|(_, until)| until));
        *self
            .shared
            .partner_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = until;
        Ok(shown)
    }

    /// As the side that opened the connection to `address` (host and port). The
    /// partner's certificate has to carry its name, or else that host.
    pub async fn connect(&self, stream: TcpStream, address: &str) -> io::Result<Stream> {
        let name = match &self.shared.partner {
            Some(name) => name.clone(),
            None => {
                let host = address.rsplit_once(':').map_or(address, |(host, _)| host);
                let host = host.trim_start_matches('[').trim_end_matches(']');
                ServerName::try_from(host.to_owned()).map_err(|_| {
                    let reason = format!("TLS: {host} cannot be the name in a certificate");
                    io::Error::new(io::ErrorKind::InvalidInput, reason)
                })?
            }
        };
        let loaded = self.current();
        let connecting = async {
            let secured = loaded.connector.connect(name.clone(), stream).await?;
            let certificates = secured.get_ref().1.peer_certificates();
            let shown = self.admit(&loaded, certificates, Some(name))?;
            Ok((secured, shown))
        };
        let (secured, shown) = self.within(connecting).await?;
        Ok(Stream::Tls(
            Box::new(secured.into()),
            self.replaced_after(&loaded, shown),
        ))
    }

    /// Takes a caller's handshake, and its certificate only with the right name.
    async fn take(
        &self,
        loaded: &Loaded,
        stream: TcpStream,
    ) -> io::Result<(tokio_rustls::server::TlsStream<TcpStream>, Shown)> {
        let secured = loaded.acceptor.accept(stream).await?;
        let certificates = secured.get_ref().1.peer_certificates();
        if let Some(name) = &self.shared.partner {
            let wrong = |error| io::Error::new(io::ErrorKind::InvalidData, format!("{error}"));
            let certificate = certificates.and_then(<[_]>::first).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "no certificate was shown")
            })?;
            let certificate = ParsedCertificate::try_from(certificate).map_err(wrong)?;
            verify_server_name(&certificate, name).map_err(wrong)?;
        }
        let shown = self.admit(loaded, certificates, None)?;
        Ok((secured, shown))
    }

    /// As the side that was called. The caller has to show a certificate of the
    /// authority, with the partner's name if there is one.
    pub async fn accept(&self, stream: TcpStream) -> io::Result<Stream> {
        let loaded = self.current();
        let (secured, shown) = self.within(self.take(&loaded, stream)).await?;
        Ok(Stream::Tls(
            Box::new(secured.into()),
            self.replaced_after(&loaded, shown),
        ))
    }

    /// As [`accept`](Self::accept), and waits for the caller to say something,
    /// all within the time of the handshake. Nothing of it is taken.
    pub(crate) async fn accept_speaking(&self, stream: TcpStream) -> io::Result<Stream> {
        let loaded = self.current();
        let speaking = async {
            let (mut secured, shown) = self.take(&loaded, stream).await?;
            if secured.fill_buf().await?.is_empty() {
                let reason = "the caller hung up without a word";
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, reason));
            }
            Ok((secured, shown))
        };
        let (secured, shown) = self.within(speaking).await?;
        Ok(Stream::Tls(
            Box::new(secured.into()),
            self.replaced_after(&loaded, shown),
        ))
    }

    async fn within<T>(&self, work: impl Future<Output = io::Result<T>>) -> io::Result<T> {
        let Ok(done) = timeout(self.shared.handshake, work).await else {
            let seconds = self.shared.handshake.as_secs();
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
    Tls(Box<TlsStream<TcpStream>>, Replaced),
}

impl Stream {
    /// The TCP connection below, for what it says about itself.
    pub fn tcp(&self) -> &TcpStream {
        match self {
            Stream::Plain(stream) => stream,
            Stream::Tls(stream, _) => stream.get_ref().0,
        }
    }

    /// Tells when this connection's certificates are replaced.
    pub fn replaced(&self) -> Replaced {
        match self {
            Stream::Plain(_) => Replaced::never(),
            Stream::Tls(_, replaced) => replaced.clone(),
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
            Stream::Tls(stream, _) => match ready!(Pin::new(stream).poll_read(context, buffer)) {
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
            Stream::Tls(stream, _) => Pin::new(stream).poll_write(context, bytes).map_err(of_tls),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(stream) => Pin::new(stream).poll_flush(context),
            Stream::Tls(stream, _) => Pin::new(stream).poll_flush(context).map_err(of_tls),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(stream) => Pin::new(stream).poll_shutdown(context),
            Stream::Tls(stream, _) => Pin::new(stream).poll_shutdown(context),
        }
    }
}
